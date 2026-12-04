// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded native RGBA8 2D texture-array allocation, layer upload and sampling probes.
//!
//! This is host-authored correctness infrastructure only. It does not implement
//! translated guest texture-array shader execution.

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

use crate::compute::{check_command_status, compile_options, find_function};
use crate::sampler::MetalSampler;
use crate::{MetalError, NativeCompute};
use xenora_texture::SamplerDesc;

/// Maximum width or height accepted by this bounded fixture path.
pub const MAX_ARRAY_TEXTURE_DIMENSION: usize = 2048;
/// Maximum array layer count accepted by this bounded fixture path.
pub const MAX_ARRAY_TEXTURE_LAYERS: usize = 64;
/// Maximum independent sampling probes in one bounded dispatch.
pub const MAX_ARRAY_TEXTURE_PROBES: usize = 64;
const RGBA8_TEXEL_BYTES: usize = 4;

const ARRAY_PROBE_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void xenora_probe_texture_array(
    texture2d_array<float> source [[texture(0)]],
    device uchar4 *output [[buffer(0)]],
    constant float4 *probes [[buffer(1)]],
    sampler chosen [[sampler(0)]],
    uint index [[thread_position_in_grid]])
{
    float4 probe = probes[index];
    uint layer = uint(probe.z);
    float4 sampled = source.sample(chosen, probe.xy, layer, level(0.0f));
    float4 bytes = round(clamp(sampled, 0.0f, 1.0f) * 255.0f);
    output[index] = uchar4(bytes);
}
";

/// One normalized texture-array sample probe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArrayTextureProbe {
    pub uv: [f32; 2],
    pub layer: u32,
}

/// Validated tightly pitched RGBA8 data for one array layer.
#[derive(Clone, Copy, Debug)]
pub struct Rgba8ArrayLayer<'a> {
    /// Zero-based array layer index.
    pub layer: usize,
    /// Bytes in each row, at least `width * 4`.
    pub row_pitch: usize,
    /// Exactly `row_pitch * height` bytes.
    pub bytes: &'a [u8],
}

impl<'a> Rgba8ArrayLayer<'a> {
    /// Describe tightly packed layer bytes.
    pub fn new_packed(layer: usize, width: usize, bytes: &'a [u8]) -> Self {
        Self {
            layer,
            row_pitch: width.saturating_mul(RGBA8_TEXEL_BYTES),
            bytes,
        }
    }
}

/// Safe owned native single-level RGBA8 2D texture array.
#[derive(Debug, Clone)]
pub struct MetalRgba8TextureArray {
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    width: usize,
    height: usize,
    layers: usize,
}

impl MetalRgba8TextureArray {
    /// Allocate a shared-storage, shader-readable single-level texture array.
    pub fn allocate(
        device: &ProtocolObject<dyn MTLDevice>,
        width: usize,
        height: usize,
        layers: usize,
    ) -> Result<Self, MetalError> {
        validate_array_extent(width, height, layers)?;
        autoreleasepool(|_| {
            // SAFETY: dimensions and layer count are validated nonzero and bounded.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::RGBA8Unorm,
                    width,
                    height,
                    false,
                )
            };
            descriptor.setTextureType(MTLTextureType::Type2DArray);
            // SAFETY: layers is within the validated nonzero bound.
            unsafe { descriptor.setArrayLength(layers) };
            descriptor.setStorageMode(MTLStorageMode::Shared);
            descriptor.setUsage(MTLTextureUsage::ShaderRead);
            let texture = device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "newTextureWithDescriptor",
                        "RGBA8 texture-array allocation failed",
                    )
                })?;
            if texture.textureType() != MTLTextureType::Type2DArray
                || texture.pixelFormat() != MTLPixelFormat::RGBA8Unorm
                || texture.width() != width
                || texture.height() != height
                || texture.arrayLength() != layers
                || texture.mipmapLevelCount() != 1
            {
                return Err(MetalError::new(
                    "newTextureWithDescriptor",
                    "allocated texture is not the requested RGBA8 texture array",
                ));
            }
            Ok(Self {
                texture,
                width,
                height,
                layers,
            })
        })
    }

    /// Allocate an array and upload exactly one distinct descriptor for every layer.
    pub fn upload(
        device: &ProtocolObject<dyn MTLDevice>,
        width: usize,
        height: usize,
        layers: usize,
        uploads: &[Rgba8ArrayLayer<'_>],
    ) -> Result<Self, MetalError> {
        validate_layers(width, height, layers, uploads)?;
        let texture = Self::allocate(device, width, height, layers)?;
        for layer in uploads {
            texture.upload_layer(*layer)?;
        }
        Ok(texture)
    }

    /// Upload one complete layer after validating its extent and byte size.
    pub fn upload_layer(&self, layer: Rgba8ArrayLayer<'_>) -> Result<(), MetalError> {
        validate_layer(self.width, self.height, self.layers, &layer)?;
        autoreleasepool(|_| {
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: self.width,
                    height: self.height,
                    depth: 1,
                },
            };
            let ptr = NonNull::new(layer.bytes.as_ptr() as *mut c_void)
                .ok_or_else(|| MetalError::new("pointer", "null texture-array data pointer"))?;
            // SAFETY: validation proves the slice covers row_pitch * height
            // bytes for this complete level-zero image and validated slice.
            unsafe {
                self.texture
                    .replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                        region,
                        0,
                        layer.layer,
                        ptr,
                        layer.row_pitch,
                        layer.row_pitch * self.height,
                    );
            }
            Ok(())
        })
    }

    pub fn extent(&self) -> (usize, usize, usize) {
        (self.width, self.height, self.layers)
    }

    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }
}

impl NativeCompute {
    /// Sample a single-level RGBA8 texture array and return exact quantized
    /// bytes. This synchronous probe is intended for authored correctness
    /// fixtures, not as a guest-shader translation interface.
    pub fn probe_rgba8_texture_array(
        &self,
        texture: &MetalRgba8TextureArray,
        probes: &[ArrayTextureProbe],
    ) -> Result<Vec<[u8; 4]>, MetalError> {
        if probes.is_empty() || probes.len() > MAX_ARRAY_TEXTURE_PROBES {
            return Err(MetalError::new(
                "texture-array probe bounds",
                format!("expected 1..={MAX_ARRAY_TEXTURE_PROBES} probes"),
            ));
        }
        if probes.iter().any(|probe| {
            !probe.uv.iter().all(|value| value.is_finite())
                || probe.layer as usize >= texture.layers
        }) {
            return Err(MetalError::new(
                "texture-array probe bounds",
                "probe coordinates must be finite and layers must be in bounds",
            ));
        }
        if !std::ptr::eq(Retained::as_ptr(&texture.texture.device()), self.device()) {
            return Err(MetalError::new(
                "texture-array probe device",
                "texture array belongs to a different Metal device",
            ));
        }

        autoreleasepool(|_| {
            let options = compile_options()?;
            let source = NSString::from_str(ARRAY_PROBE_SOURCE);
            let library = self
                .device()
                .newLibraryWithSource_options_error(&source, Some(&options))
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let function = find_function(&library, "xenora_probe_texture_array")?;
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
                .map(|probe| [probe.uv[0], probe.uv[1], probe.layer as f32, 0.0])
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
                        MetalError::new(
                            "newBufferWithBytes",
                            "texture-array probe allocation failed",
                        )
                    })?
            };
            let output_len = probes.len().checked_mul(RGBA8_TEXEL_BYTES).ok_or_else(|| {
                MetalError::new("texture-array probe bounds", "output byte length overflow")
            })?;
            let output = self
                .device()
                .newBufferWithLength_options(output_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| {
                    MetalError::new(
                        "newBufferWithLength",
                        "texture-array probe output allocation failed",
                    )
                })?;
            let sampler = MetalSampler::new(self.device(), SamplerDesc::nearest_clamp())?;
            let command = self.queue().commandBuffer().ok_or_else(|| {
                MetalError::new(
                    "commandBuffer",
                    "texture-array probe command allocation failed",
                )
            })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "computeCommandEncoder",
                    "texture-array probe encoder creation failed",
                )
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: texture, sampler, input and output are live resources of
            // the exact types and sizes read or written by this bounded dispatch.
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
            Ok(bytes.as_chunks::<4>().0.to_vec())
        })
    }
}

fn validate_array_extent(width: usize, height: usize, layers: usize) -> Result<(), MetalError> {
    if !(1..=MAX_ARRAY_TEXTURE_DIMENSION).contains(&width)
        || !(1..=MAX_ARRAY_TEXTURE_DIMENSION).contains(&height)
        || !(1..=MAX_ARRAY_TEXTURE_LAYERS).contains(&layers)
    {
        return Err(MetalError::new(
            "texture-array bounds",
            format!(
                "dimensions must be 1..={MAX_ARRAY_TEXTURE_DIMENSION} and layers 1..={MAX_ARRAY_TEXTURE_LAYERS}"
            ),
        ));
    }
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(layers))
        .and_then(|pixels| pixels.checked_mul(RGBA8_TEXEL_BYTES))
        .ok_or_else(|| {
            MetalError::new("texture-array bounds", "texture-array byte size overflow")
        })?;
    Ok(())
}

fn validate_layers(
    width: usize,
    height: usize,
    layers: usize,
    uploads: &[Rgba8ArrayLayer<'_>],
) -> Result<(), MetalError> {
    validate_array_extent(width, height, layers)?;
    if uploads.len() != layers {
        return Err(MetalError::new(
            "texture-array layer",
            "exactly one upload descriptor is required for every layer",
        ));
    }
    let mut seen = vec![false; layers];
    for layer in uploads {
        validate_layer(width, height, layers, layer)?;
        if seen[layer.layer] {
            return Err(MetalError::new(
                "texture-array layer",
                "duplicate texture-array layer index",
            ));
        }
        seen[layer.layer] = true;
    }
    Ok(())
}

fn validate_layer(
    width: usize,
    height: usize,
    layers: usize,
    layer: &Rgba8ArrayLayer<'_>,
) -> Result<(), MetalError> {
    validate_array_extent(width, height, layers)?;
    if layer.layer >= layers {
        return Err(MetalError::new(
            "texture-array layer",
            "layer index is outside the texture array",
        ));
    }
    if layer.row_pitch < width * RGBA8_TEXEL_BYTES {
        return Err(MetalError::new(
            "texture-array layer",
            "row pitch is smaller than one RGBA8 layer row",
        ));
    }
    let required = layer
        .row_pitch
        .checked_mul(height)
        .ok_or_else(|| MetalError::new("texture-array layer", "layer byte size overflow"))?;
    if layer.bytes.len() != required {
        return Err(MetalError::new(
            "texture-array layer",
            "layer byte length does not match row pitch times height",
        ));
    }
    Ok(())
}
