// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded native Depth32Float allocation and comparison-sampler probes.
//!
//! This is host-authored correctness infrastructure only. It does not implement
//! translated guest comparison instructions or claim shadow-mapping compatibility.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLResource,
    MTLResourceOptions, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use xenora_texture::{AddressMode, SamplerDesc};

use crate::compute::{check_command_status, compile_options, find_function};
use crate::sampler::MetalSampler;
use crate::{MetalError, NativeCompute};

/// Maximum width or height of the bounded depth fixture texture.
pub const MAX_DEPTH32_DIMENSION: usize = 2048;
/// Maximum independent comparison probes in one dispatch.
pub const MAX_DEPTH_COMPARE_PROBES: usize = 64;

const DEPTH_PROBE_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void xenora_probe_depth_compare(
    depth2d<float> source [[texture(0)]],
    device float *output [[buffer(0)]],
    constant float4 *probes [[buffer(1)]],
    sampler chosen [[sampler(0)]],
    uint index [[thread_position_in_grid]])
{
    float4 probe = probes[index];
    output[index] = source.sample_compare(chosen, probe.xy, probe.z, level(0.0f));
}
";

/// One normalized comparison probe. `reference` is compared against each
/// depth texel before filtering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepthCompareProbe {
    pub uv: [f32; 2],
    pub reference: f32,
}

/// Safe owned native single-level Depth32Float texture.
#[derive(Debug, Clone)]
pub struct MetalDepth32Texture {
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    width: usize,
    height: usize,
}

impl MetalDepth32Texture {
    /// Allocate a shared-storage, shader-readable single-level depth texture.
    pub fn allocate(
        device: &ProtocolObject<dyn MTLDevice>,
        width: usize,
        height: usize,
    ) -> Result<Self, MetalError> {
        validate_depth_extent(width, height)?;
        autoreleasepool(|_| {
            // SAFETY: dimensions were validated above and Depth32Float is a
            // standard Apple GPU depth format.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::Depth32Float,
                    width,
                    height,
                    false,
                )
            };
            descriptor.setStorageMode(MTLStorageMode::Shared);
            descriptor.setUsage(MTLTextureUsage::ShaderRead);
            let texture = device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "newTextureWithDescriptor",
                        "Depth32Float texture allocation failed",
                    )
                })?;
            if texture.textureType() != MTLTextureType::Type2D
                || texture.pixelFormat() != MTLPixelFormat::Depth32Float
                || texture.width() != width
                || texture.height() != height
                || texture.mipmapLevelCount() != 1
            {
                return Err(MetalError::new(
                    "newTextureWithDescriptor",
                    "allocated texture is not the requested Depth32Float texture",
                ));
            }
            Ok(Self {
                texture,
                width,
                height,
            })
        })
    }

    /// Allocate and upload tightly packed row-major depth values in `0.0..=1.0`.
    pub fn upload(
        device: &ProtocolObject<dyn MTLDevice>,
        width: usize,
        height: usize,
        depths: &[f32],
    ) -> Result<Self, MetalError> {
        validate_depth_pixels(width, height, depths)?;
        let texture = Self::allocate(device, width, height)?;
        autoreleasepool(|_| {
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            let ptr = NonNull::new(depths.as_ptr() as *mut c_void)
                .ok_or_else(|| MetalError::new("pointer", "null depth texture data pointer"))?;
            // SAFETY: validate_depth_pixels proves that depths covers exactly
            // width * height tightly packed f32 values for this complete region.
            unsafe {
                texture
                    .texture
                    .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        ptr,
                        width * std::mem::size_of::<f32>(),
                    );
            }
            Ok(texture)
        })
    }

    pub fn extent(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }
}

impl NativeCompute {
    /// Sample a Depth32Float texture with `sample_compare` and return one
    /// coverage value per probe. The sampler must use the same minification
    /// and magnification filter so level-zero filtering is unambiguous in a
    /// compute fixture. Border comparison is rejected as unverified.
    pub fn probe_depth32_compare(
        &self,
        texture: &MetalDepth32Texture,
        sampler_desc: &SamplerDesc,
        probes: &[DepthCompareProbe],
    ) -> Result<Vec<f32>, MetalError> {
        validate_compare_request(sampler_desc, probes)?;
        if !std::ptr::eq(Retained::as_ptr(&texture.texture.device()), self.device()) {
            return Err(MetalError::new(
                "depth compare device",
                "depth texture belongs to a different Metal device",
            ));
        }

        autoreleasepool(|_| {
            let options = compile_options()?;
            let source = NSString::from_str(DEPTH_PROBE_SOURCE);
            let library = self
                .device()
                .newLibraryWithSource_options_error(&source, Some(&options))
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let function = find_function(&library, "xenora_probe_depth_compare")?;
            let pipeline = self
                .device()
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|error| {
                    MetalError::new(
                        "newComputePipelineStateWithFunction",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let padded: Vec<[f32; 4]> = probes
                .iter()
                .map(|probe| [probe.uv[0], probe.uv[1], probe.reference, 0.0])
                .collect();
            let input_ptr = NonNull::from(padded.as_slice()).cast::<c_void>();
            // SAFETY: padded is initialized and lives until after this call;
            // Metal copies its bytes during buffer creation.
            let input = unsafe {
                self.device()
                    .newBufferWithBytes_length_options(
                        input_ptr,
                        std::mem::size_of_val(padded.as_slice()),
                        MTLResourceOptions::StorageModeShared,
                    )
                    .ok_or_else(|| {
                        MetalError::new("newBufferWithBytes", "depth probe allocation failed")
                    })?
            };
            let output_len = probes
                .len()
                .checked_mul(std::mem::size_of::<f32>())
                .ok_or_else(|| MetalError::new("depth compare bounds", "output size overflow"))?;
            let output = self
                .device()
                .newBufferWithLength_options(output_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| {
                    MetalError::new(
                        "newBufferWithLength",
                        "depth compare output allocation failed",
                    )
                })?;
            let sampler = MetalSampler::new(self.device(), *sampler_desc)?;
            let command = self.queue().commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "depth compare command allocation failed")
            })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "computeCommandEncoder",
                    "depth compare encoder creation failed",
                )
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: texture, sampler, input and output are live resources of
            // the types and sizes read or written by this bounded dispatch.
            unsafe {
                encoder.setTexture_atIndex(Some(texture.texture()), 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&input), 0, 1);
                encoder.setSamplerState_atIndex(Some(sampler.raw()), 0);
            }
            let width = probes.len();
            let group_width = pipeline.maxTotalThreadsPerThreadgroup().min(width);
            encoder.dispatchThreads_threadsPerThreadgroup(
                MTLSize {
                    width,
                    height: 1,
                    depth: 1,
                },
                MTLSize {
                    width: group_width,
                    height: 1,
                    depth: 1,
                },
            );
            encoder.endEncoding();
            command.commit();
            command.waitUntilCompleted();
            check_command_status(&command, command.status())?;

            // SAFETY: successful completion synchronized this shared buffer and
            // the bounded dispatch initialized output_len bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts(output.contents().cast::<u8>().as_ptr(), output_len)
            };
            Ok(bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|word| f32::from_le_bytes(*word))
                .collect())
        })
    }
}

fn validate_compare_request(
    sampler: &SamplerDesc,
    probes: &[DepthCompareProbe],
) -> Result<(), MetalError> {
    if probes.is_empty() || probes.len() > MAX_DEPTH_COMPARE_PROBES {
        return Err(MetalError::new(
            "depth compare bounds",
            format!("expected 1..={MAX_DEPTH_COMPARE_PROBES} probes"),
        ));
    }
    if sampler.compare.is_none() {
        return Err(MetalError::new(
            "depth compare sampler",
            "comparison probe requires a comparison function",
        ));
    }
    if sampler.min_filter != sampler.mag_filter {
        return Err(MetalError::new(
            "depth compare sampler",
            "fixture requires equal minification and magnification filters",
        ));
    }
    if sampler.explicit_mip.is_some_and(|level| level != 0) {
        return Err(MetalError::new(
            "depth compare sampler",
            "fixture samples level zero and rejects a nonzero explicit mip",
        ));
    }
    if sampler.address_u == AddressMode::ClampToBorder
        || sampler.address_v == AddressMode::ClampToBorder
    {
        return Err(MetalError::new(
            "depth compare sampler",
            "border comparison is outside the verified fixture contract",
        ));
    }
    if probes.iter().any(|probe| {
        !probe.uv.iter().all(|value| value.is_finite())
            || !probe.reference.is_finite()
            || !(0.0..=1.0).contains(&probe.reference)
    }) {
        return Err(MetalError::new(
            "depth compare bounds",
            "probe coordinates must be finite and references must be in 0.0..=1.0",
        ));
    }
    Ok(())
}

fn validate_depth_extent(width: usize, height: usize) -> Result<(), MetalError> {
    if !(1..=MAX_DEPTH32_DIMENSION).contains(&width)
        || !(1..=MAX_DEPTH32_DIMENSION).contains(&height)
    {
        return Err(MetalError::new(
            "depth texture bounds",
            format!("depth dimensions must be 1..={MAX_DEPTH32_DIMENSION}"),
        ));
    }
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(std::mem::size_of::<f32>()))
        .ok_or_else(|| MetalError::new("depth texture bounds", "depth byte size overflow"))?;
    Ok(())
}

fn validate_depth_pixels(width: usize, height: usize, depths: &[f32]) -> Result<(), MetalError> {
    validate_depth_extent(width, height)?;
    let expected = width
        .checked_mul(height)
        .ok_or_else(|| MetalError::new("depth texture bounds", "depth pixel count overflow"))?;
    if depths.len() != expected {
        return Err(MetalError::new(
            "depth texture pixels",
            "depth value count does not match texture extent",
        ));
    }
    if depths
        .iter()
        .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
    {
        return Err(MetalError::new(
            "depth texture pixels",
            "depth values must be finite and in 0.0..=1.0",
        ));
    }
    Ok(())
}
