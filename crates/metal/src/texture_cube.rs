// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded native RGBA8 cubemap allocation, face upload and sampling probes.
//!
//! This is host-authored infrastructure only. It does not implement or claim
//! translated guest cubemap shader execution.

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

/// Number of faces in one cubemap.
pub const CUBE_FACE_COUNT: usize = 6;
/// Maximum cube edge length accepted by this bounded fixture path.
pub const MAX_CUBE_SIZE: usize = 4096;
/// Maximum independent direction probes in one bounded dispatch.
pub const MAX_CUBE_PROBES: usize = 64;
const RGBA8_TEXEL_BYTES: usize = 4;

const CUBE_PROBE_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void xenora_probe_cube(
    texturecube<float> source [[texture(0)]],
    device uchar4 *output [[buffer(0)]],
    constant float3 *directions [[buffer(1)]],
    sampler chosen [[sampler(0)]],
    uint index [[thread_position_in_grid]])
{
    float3 direction = directions[index];
    float4 sampled = source.sample(chosen, direction, level(0.0f));
    float4 bytes = round(clamp(sampled, 0.0f, 1.0f) * 255.0f);
    output[index] = uchar4(bytes);
}
";

/// Validated tightly packed RGBA8 data for one cubemap face.
#[derive(Clone, Copy, Debug)]
pub struct Rgba8CubeFace<'a> {
    /// Face index in Metal cubemap slice order 0 through 5.
    pub face: usize,
    /// Bytes in each row, at least `size * 4`.
    pub row_pitch: usize,
    /// At least `row_pitch * size` bytes.
    pub bytes: &'a [u8],
}

impl<'a> Rgba8CubeFace<'a> {
    /// Describe tightly packed face bytes.
    pub fn new_packed(face: usize, size: usize, bytes: &'a [u8]) -> Self {
        Self {
            face,
            row_pitch: size.saturating_mul(RGBA8_TEXEL_BYTES),
            bytes,
        }
    }
}

/// Safe owned native RGBA8 cubemap texture.
#[derive(Debug, Clone)]
pub struct MetalRgba8CubeTexture {
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    size: usize,
}

impl MetalRgba8CubeTexture {
    /// Allocate a shared-storage RGBA8 cubemap with one mip level.
    pub fn allocate(
        device: &ProtocolObject<dyn MTLDevice>,
        size: usize,
    ) -> Result<Self, MetalError> {
        validate_cube_size(size)?;
        autoreleasepool(|_| {
            // SAFETY: size is non-zero and bounded, and RGBA8Unorm cube textures
            // are supported by Apple GPU family devices.
            let descriptor = unsafe {
                MTLTextureDescriptor::textureCubeDescriptorWithPixelFormat_size_mipmapped(
                    MTLPixelFormat::RGBA8Unorm,
                    size,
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
                        "RGBA8 cubemap allocation failed",
                    )
                })?;
            if texture.textureType() != MTLTextureType::TypeCube
                || texture.pixelFormat() != MTLPixelFormat::RGBA8Unorm
                || texture.width() != size
                || texture.height() != size
                || texture.mipmapLevelCount() != 1
            {
                return Err(MetalError::new(
                    "newTextureWithDescriptor",
                    "allocated texture is not the requested RGBA8 cubemap",
                ));
            }
            Ok(Self { texture, size })
        })
    }

    /// Allocate a cubemap and upload exactly six independently supplied faces.
    pub fn upload(
        device: &ProtocolObject<dyn MTLDevice>,
        size: usize,
        faces: &[Rgba8CubeFace<'_>; CUBE_FACE_COUNT],
    ) -> Result<Self, MetalError> {
        validate_faces(size, faces)?;
        let texture = Self::allocate(device, size)?;
        for face in faces {
            texture.upload_face(*face)?;
        }
        Ok(texture)
    }

    /// Upload one face after validating the complete face extent and byte size.
    pub fn upload_face(&self, face: Rgba8CubeFace<'_>) -> Result<(), MetalError> {
        validate_face(self.size, &face)?;
        autoreleasepool(|_| {
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: self.size,
                    height: self.size,
                    depth: 1,
                },
            };
            let ptr = NonNull::new(face.bytes.as_ptr() as *mut c_void)
                .ok_or_else(|| MetalError::new("pointer", "null cubemap face data pointer"))?;
            // SAFETY: validate_face proves that the byte slice covers
            // row_pitch * size bytes. The region is exactly one face-sized
            // level-zero image and slice is the validated face index.
            unsafe {
                self.texture
                    .replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                        region,
                        0,
                        face.face,
                        ptr,
                        face.row_pitch,
                        face.row_pitch * self.size,
                    );
            }
            Ok(())
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }
}

impl NativeCompute {
    /// Sample an RGBA8 cubemap at independent direction vectors and return
    /// exact quantized bytes. This synchronous probe is intended for authored
    /// correctness fixtures, not as a guest-shader translation interface.
    pub fn probe_rgba8_cube(
        &self,
        texture: &MetalRgba8CubeTexture,
        directions: &[[f32; 3]],
    ) -> Result<Vec<[u8; 4]>, MetalError> {
        if directions.is_empty() || directions.len() > MAX_CUBE_PROBES {
            return Err(MetalError::new(
                "cube probe bounds",
                format!("expected 1..={MAX_CUBE_PROBES} direction probes"),
            ));
        }
        if directions.iter().any(|direction| {
            !direction.iter().all(|value| value.is_finite()) || *direction == [0.0; 3]
        }) {
            return Err(MetalError::new(
                "cube probe bounds",
                "directions must be finite and non-zero",
            ));
        }
        if !std::ptr::eq(Retained::as_ptr(&texture.texture.device()), self.device()) {
            return Err(MetalError::new(
                "cube probe device",
                "cubemap belongs to a different Metal device",
            ));
        }

        autoreleasepool(|_| {
            let options = compile_options()?;
            let source = NSString::from_str(CUBE_PROBE_SOURCE);
            let library = self
                .device()
                .newLibraryWithSource_options_error(&source, Some(&options))
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let function = find_function(&library, "xenora_probe_cube")?;
            let pipeline = self
                .device()
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|error| {
                    MetalError::new(
                        "newComputePipelineStateWithFunction",
                        error.localizedDescription().to_string(),
                    )
                })?;
            // Metal float3 constants have a 16-byte stride, unlike Rust's
            // tightly packed [f32; 3]. Expand every direction explicitly.
            let padded_directions: Vec<[f32; 4]> = directions
                .iter()
                .map(|[x, y, z]| [*x, *y, *z, 0.0])
                .collect();
            let input_ptr = NonNull::from(padded_directions.as_slice()).cast::<c_void>();
            // SAFETY: padded_directions is initialized and lives until after
            // this call; Metal copies the bytes during buffer creation.
            let input = unsafe {
                self.device()
                    .newBufferWithBytes_length_options(
                        input_ptr,
                        std::mem::size_of_val(padded_directions.as_slice()),
                        MTLResourceOptions::StorageModeShared,
                    )
                    .ok_or_else(|| {
                        MetalError::new("newBufferWithBytes", "cube direction allocation failed")
                    })?
            };
            let output_len = directions
                .len()
                .checked_mul(RGBA8_TEXEL_BYTES)
                .ok_or_else(|| {
                    MetalError::new("cube probe bounds", "output byte length overflow")
                })?;
            let output = self
                .device()
                .newBufferWithLength_options(output_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| {
                    MetalError::new("newBufferWithLength", "cube probe output allocation failed")
                })?;
            let sampler = MetalSampler::new(self.device(), SamplerDesc::nearest_clamp())?;
            let command = self.queue().commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "cube probe command allocation failed")
            })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "computeCommandEncoder",
                    "cube probe encoder creation failed",
                )
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: texture, sampler, input and output are live resources of
            // the exact types and sizes read or written by the bounded dispatch.
            // Texture, sampler and buffer slots match the authored MSL.
            unsafe {
                encoder.setTexture_atIndex(Some(texture.texture()), 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&input), 0, 1);
                encoder.setSamplerState_atIndex(Some(sampler.raw()), 0);
            }
            let width = directions.len();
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

            // SAFETY: the command completed successfully, output is shared memory,
            // and output_len bytes are initialized by the bounded dispatch.
            let bytes = unsafe {
                std::slice::from_raw_parts(output.contents().cast::<u8>().as_ptr(), output_len)
            };
            Ok(bytes.as_chunks::<4>().0.to_vec())
        })
    }
}

fn validate_cube_size(size: usize) -> Result<(), MetalError> {
    if !(1..=MAX_CUBE_SIZE).contains(&size) {
        return Err(MetalError::new(
            "cubemap bounds",
            format!("cube edge length must be 1..={MAX_CUBE_SIZE}"),
        ));
    }
    size.checked_mul(size)
        .and_then(|pixels| pixels.checked_mul(RGBA8_TEXEL_BYTES))
        .ok_or_else(|| MetalError::new("cubemap bounds", "cube byte size overflow"))?;
    Ok(())
}

fn validate_faces(
    size: usize,
    faces: &[Rgba8CubeFace<'_>; CUBE_FACE_COUNT],
) -> Result<(), MetalError> {
    let mut seen = [false; CUBE_FACE_COUNT];
    for face in faces {
        validate_face(size, face)?;
        if seen[face.face] {
            return Err(MetalError::new(
                "cubemap face",
                "duplicate cubemap face index",
            ));
        }
        seen[face.face] = true;
    }
    if seen.iter().any(|present| !present) {
        return Err(MetalError::new(
            "cubemap face",
            "exactly six distinct cubemap faces are required",
        ));
    }
    Ok(())
}

fn validate_face(size: usize, face: &Rgba8CubeFace<'_>) -> Result<(), MetalError> {
    validate_cube_size(size)?;
    if face.face >= CUBE_FACE_COUNT {
        return Err(MetalError::new("cubemap face", "face index must be 0..=5"));
    }
    if face.row_pitch < size * RGBA8_TEXEL_BYTES {
        return Err(MetalError::new(
            "cubemap face",
            "row pitch is smaller than one RGBA8 face row",
        ));
    }
    let required = face
        .row_pitch
        .checked_mul(size)
        .ok_or_else(|| MetalError::new("cubemap face", "face byte size overflow"))?;
    if face.bytes.len() != required {
        return Err(MetalError::new(
            "cubemap face",
            "face byte length does not match row pitch times cube size",
        ));
    }
    Ok(())
}
