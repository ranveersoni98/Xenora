// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in motion reprojection for two intermediate frames. This is a
//! separate compute pass: MetalFX's single midpoint cannot represent thirds.

use super::pacing::{Pictures, PresentQueue, compatible_planes, valid_motion};
use crate::compute::{compile_options, complete_command, find_function};
use crate::presentation::{TextureFrame, TextureFrameSource};
use crate::{MetalError, NativeCompute};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::*;
use std::time::{Duration, Instant};

pub struct Thirds<'a> {
    gpu: &'a NativeCompute,
    pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
}

fn error(detail: impl Into<String>) -> MetalError {
    MetalError::new("thirds reprojection", detail)
}

impl<'a> Thirds<'a> {
    pub fn new(gpu: &'a NativeCompute) -> Result<Self, MetalError> {
        let source = NSString::from_str(include_str!("thirds.metal"));
        let options = compile_options()?;
        let library = gpu
            .device()
            .newLibraryWithSource_options_error(&source, Some(&options))
            .map_err(|e| error(e.localizedDescription().to_string()))?;
        let function = find_function(&library, "xenora_thirds")?;
        let pipeline = gpu
            .device()
            .newComputePipelineStateWithFunction_error(&function)
            .map_err(|e| error(e.localizedDescription().to_string()))?;
        if pipeline.maxTotalThreadsPerThreadgroup() < 64 {
            return Err(error("8x8 group unsupported"));
        }
        Ok(Self { gpu, pipeline })
    }

    /// Run on the producer thread, after the real frames on the same queue.
    /// Supply stabilized colors, co-registered normalized R32 depths with
    /// the same convention and current-to-previous motion scaled to render
    /// pixels. Keep the real color immutable until consumed. On camera cuts
    /// flush the queue and supply only the real frame.
    pub fn enqueue(
        &self,
        queue: &mut PresentQueue<TextureFrameSource>,
        epoch: Instant,
        interval: Duration,
        previous: &TextureFrame,
        current: &TextureFrame,
    ) -> Result<(), MetalError> {
        if queue.is_full() {
            return Err(error("presentation queue full"));
        }
        let history = previous
            .temporal
            .as_ref()
            .ok_or_else(|| error("missing history"))?;
        let inputs = current
            .temporal
            .as_ref()
            .ok_or_else(|| error("missing temporal inputs"))?;
        let previous_depth = history
            .depth
            .as_ref()
            .ok_or_else(|| error("missing previous depth"))?;
        let (previous, current) = (&previous.color, &current.color);
        if inputs.reset
            || history.depth_reversed != inputs.depth_reversed
            || !valid_motion(inputs.jitter, inputs.motion_vector_scale)
        {
            return Err(error("history discontinuity or invalid motion"));
        }
        let depth = inputs
            .depth
            .as_ref()
            .ok_or_else(|| error("missing depth"))?;
        let motion = inputs
            .motion
            .as_ref()
            .ok_or_else(|| error("missing motion"))?;
        let render = (depth.0.width(), depth.0.height());
        let extent = (current.0.width(), current.0.height());
        let planes = [previous, current, previous_depth, depth, motion];
        if !compatible_planes(render, extent)
            || extent.0 > 3840
            || extent.1 > 2160
            || std::ptr::eq(&*previous.0, &*current.0)
            || std::ptr::eq(&*previous_depth.0, &*depth.0)
            || planes.iter().enumerate().any(|(i, plane)| {
                let t = &plane.0;
                let expected = match i {
                    0 | 1 => MTLPixelFormat::RGBA8Unorm,
                    2 | 3 => MTLPixelFormat::R32Float,
                    _ => MTLPixelFormat::RG16Float,
                };
                !std::ptr::eq(&*t.device(), self.gpu.device())
                    || (t.width(), t.height()) != if i < 2 { extent } else { render }
                    || t.pixelFormat() != expected
                    || t.textureType() != MTLTextureType::Type2D
                    || t.sampleCount() != 1
                    || t.isFramebufferOnly()
                    || t.storageMode() == MTLStorageMode::Memoryless
                    || !t.usage().contains(MTLTextureUsage::ShaderRead)
            })
        {
            return Err(error("incompatible color, depth or motion textures"));
        }
        let make = || {
            crate::temporal::output(self.gpu.device(), extent, MTLTextureUsage::ShaderWrite)
                .map(TextureFrameSource)
                .ok_or_else(|| error("output allocation failed"))
        };
        let first = make()?;
        let second = make()?;
        let command = self
            .gpu
            .queue()
            .commandBuffer()
            .ok_or_else(|| error("command buffer unavailable"))?;
        let encoder = command
            .computeCommandEncoder()
            .ok_or_else(|| error("encoder unavailable"))?;
        encoder.setComputePipelineState(&self.pipeline);
        let [x, y] = inputs.motion_vector_scale;
        let params = [x, y, if inputs.depth_reversed { 1. } else { 0. }, 0.];
        // SAFETY: all planes are validated above, outputs are distinct and
        // retained through completion, setBytes copies one float4 immediately.
        unsafe {
            for (index, plane) in planes.into_iter().chain([&first, &second]).enumerate() {
                encoder.setTexture_atIndex(Some(&plane.0), index);
            }
            encoder.setBytes_length_atIndex(
                std::ptr::NonNull::from(&params).cast(),
                size_of_val(&params),
                0,
            );
        }
        encoder.dispatchThreads_threadsPerThreadgroup(
            MTLSize {
                width: extent.0,
                height: extent.1,
                depth: 1,
            },
            MTLSize {
                width: 8,
                height: 8,
                depth: 1,
            },
        );
        encoder.endEncoding();
        complete_command(&command)?;
        queue
            .enqueue(
                epoch.elapsed(),
                interval,
                Pictures::Triple([first, second, current.clone()]),
            )
            .map_err(|_| error("presentation queue full"))
    }
}
