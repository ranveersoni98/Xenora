// SPDX-License-Identifier: GPL-3.0-or-later

//! GPU detiling and native upload of bounded RDNA 2 tiled BC textures.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::NonNull;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLLibrary, MTLOrigin, MTLPixelFormat, MTLRegion,
    MTLResourceOptions, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use xenora_texture::{BcFormat, TiledBcTextureDesc, TiledBcUpload};

use crate::compute::{MetalError, NativeCompute, check_command_status, compile_options};

/// Maximum texels on either base-level axis in this bounded pipeline.
pub const MAX_DETILE_DIMENSION: usize = 4096;
/// Maximum compressed blocks summed over every mip and layer.
pub const MAX_DETILE_BLOCKS: usize = 16384;
/// Maximum tiled or linear payload size accepted by this focused pipeline.
pub const MAX_DETILE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum subresources encoded in one detile command buffer.
pub const MAX_DETILE_SUBRESOURCES: usize = 64;

const DETILE_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

struct DetileParams {
    uint width;
    uint height;
    uint tiles_x;
    uint x_bits;
    uint y_bits;
    uint mode;
    uint element_shift;
    uint tile_bytes;
    uint input_base;
    uint output_base;
    uint x_masks[8];
    uint y_masks[8];
};

kernel void detile_bc(device const uchar *tiled [[buffer(0)]],
                      device uchar *linear [[buffer(1)]],
                      constant DetileParams &params [[buffer(2)]],
                      uint index [[thread_position_in_grid]]) {
    if (index >= params.width * params.height) {
        return;
    }
    uint x = index % params.width;
    uint y = index / params.width;
    uint in_tile = index;
    if (params.mode != 0u) {
        uint local_x = x & ((1u << params.x_bits) - 1u);
        uint local_y = y & ((1u << params.y_bits) - 1u);
        in_tile = 0u;
        uint out_bit = 0u;
        uint max_bits = max(params.x_bits, params.y_bits);
        for (uint bit = 0u; bit < max_bits; ++bit) {
            if (params.mode == 1u) {
                if (bit < params.x_bits) {
                    if (((local_x >> bit) & 1u) != 0u) in_tile |= params.x_masks[bit];
                }
                if (bit < params.y_bits) {
                    if (((local_y >> bit) & 1u) != 0u) in_tile |= params.y_masks[bit];
                }
            } else {
                if (bit < params.y_bits) {
                    in_tile |= ((local_y >> bit) & 1u) << out_bit;
                    ++out_bit;
                }
                if (bit < params.x_bits) {
                    in_tile |= ((local_x >> bit) & 1u) << out_bit;
                    ++out_bit;
                }
            }
        }
    }
    uint element = index;
    if (params.mode != 0u) {
        uint tile_x = x >> params.x_bits;
        uint tile_y = y >> params.y_bits;
        element = tile_y * params.tiles_x + tile_x;
        element = element * (params.tile_bytes >> params.element_shift) + in_tile;
    }
    uint source = params.input_base + (element << params.element_shift);
    uint bytes = 1u << params.element_shift;
    uint destination = params.output_base + (index << params.element_shift);
    for (uint byte = 0u; byte < bytes; ++byte) {
        linear[destination + byte] = tiled[source + byte];
    }
}
";

#[repr(C)]
#[derive(Clone, Copy)]
struct DetileParams {
    width: u32,
    height: u32,
    tiles_x: u32,
    x_bits: u32,
    y_bits: u32,
    mode: u32,
    element_shift: u32,
    tile_bytes: u32,
    input_base: u32,
    output_base: u32,
    x_masks: [u32; 8],
    y_masks: [u32; 8],
}

// Public AddrLib GFX10 standard-tile element-bit positions for BC block sizes.
// These are element indexes, so the byte shift is applied after permutation.
fn standard_bc_masks(
    swizzle: xenora_texture::SwizzleMode,
    block_bytes: usize,
) -> ([u32; 8], [u32; 8]) {
    use xenora_texture::SwizzleMode;
    let (x, y): (&[u32], &[u32]) = match (swizzle, block_bytes) {
        (SwizzleMode::Micro256BS, 8) => (&[1, 8, 16], &[2, 4]),
        (SwizzleMode::Micro256BS, 16) => (&[4, 8], &[1, 2]),
        (SwizzleMode::Block4KBS, 8) => (&[1, 8, 16, 64, 256], &[2, 4, 32, 128]),
        (SwizzleMode::Block4KBS, 16) => (&[4, 8, 32, 128], &[1, 2, 16, 64]),
        (SwizzleMode::Block64KBS, 8) => (
            &[1, 8, 16, 64, 256, 1024, 4096],
            &[2, 4, 32, 128, 512, 2048],
        ),
        (SwizzleMode::Block64KBS, 16) => (&[4, 8, 32, 128, 512, 2048], &[1, 2, 16, 64, 256, 1024]),
        _ => (&[], &[]),
    };
    let mut x_masks = [0; 8];
    let mut y_masks = [0; 8];
    x_masks[..x.len()].copy_from_slice(x);
    y_masks[..y.len()].copy_from_slice(y);
    (x_masks, y_masks)
}

/// Accounting for one completed GPU detile command buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalBcDetileReport {
    pub subresources: usize,
    pub blocks: usize,
    pub tiled_bytes: usize,
    pub linear_bytes: usize,
}

/// A native BC texture allocated and populated after GPU detiling.
pub struct MetalBcTexture {
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    desc: TiledBcTextureDesc,
}

impl MetalBcTexture {
    pub fn raw(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }

    pub fn desc(&self) -> TiledBcTextureDesc {
        self.desc
    }
}

struct GpuDetile {
    output: Retained<ProtocolObject<dyn MTLBuffer>>,
    report: MetalBcDetileReport,
}

impl NativeCompute {
    /// Detile every mip and layer in one Metal compute command buffer and
    /// return the tightly packed linear bytes read back after completion.
    pub fn detile_tiled_bc(
        &self,
        upload: &TiledBcUpload<'_>,
    ) -> Result<(Vec<u8>, MetalBcDetileReport), MetalError> {
        let detiled = self.detile_tiled_bc_buffer(upload)?;
        let len = detiled.output.length();
        let mut bytes = vec![0u8; len];
        // SAFETY: the command buffer completed before this point, the output is
        // shared, and the vector has exactly the buffer's byte length.
        unsafe {
            detiled
                .output
                .contents()
                .cast::<u8>()
                .as_ptr()
                .copy_to_nonoverlapping(bytes.as_mut_ptr(), len);
        }
        Ok((bytes, detiled.report))
    }

    /// GPU-detile a complete tiled BC texture and upload every mip and array
    /// layer to a native compressed Metal texture with the same logical shape.
    ///
    /// The detiling transform is performed by Metal compute. The final upload
    /// uses Metal's validated compressed-texture `replaceRegion` path from the
    /// shared output buffer; no CPU detiling is involved.
    pub fn upload_tiled_bc(
        &self,
        upload: &TiledBcUpload<'_>,
    ) -> Result<(MetalBcTexture, MetalBcDetileReport), MetalError> {
        let desc = upload.layout().desc();
        if !self.device().supportsBCTextureCompression() {
            return Err(MetalError::new(
                MetalError::BC_UNAVAILABLE,
                "block-compressed textures are unavailable",
            ));
        }
        let detiled = self.detile_tiled_bc_buffer(upload)?;
        autoreleasepool(|_| {
            let pixel_format = metal_bc_format(desc.format)?;
            // SAFETY: dimensions are validated nonzero and bounded before encoding.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    pixel_format,
                    desc.width,
                    desc.height,
                    desc.mips > 1,
                )
            };
            if desc.mips > 1 {
                // SAFETY: the mip count was validated against the dimension width.
                unsafe { descriptor.setMipmapLevelCount(desc.mips as usize) };
            }
            if desc.layers > 1 {
                descriptor.setTextureType(MTLTextureType::Type2DArray);
                // SAFETY: layer count is nonzero and bounded by the detile validation.
                unsafe { descriptor.setArrayLength(desc.layers) };
            }
            descriptor.setStorageMode(MTLStorageMode::Shared);
            descriptor.setUsage(MTLTextureUsage::ShaderRead);
            let texture = self
                .device()
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new("newTextureWithDescriptor", "BC texture allocation failed")
                })?;
            let base = detiled.output.contents().cast::<u8>().as_ptr();
            for layer in 0..desc.layers {
                for mip in 0..desc.mips {
                    let fp = upload
                        .layout()
                        .linear_layout()
                        .footprint(layer, mip)
                        .map_err(|error| {
                            MetalError::new("linear footprint", format!("{error:?}"))
                        })?;
                    let region = MTLRegion {
                        origin: MTLOrigin { x: 0, y: 0, z: 0 },
                        size: MTLSize {
                            width: fp.width,
                            height: fp.height,
                            depth: 1,
                        },
                    };
                    // Apple accepts zero for a single compressed block row.
                    let bytes_per_row = if fp.block_rows <= 1 { 0 } else { fp.row_pitch };
                    // SAFETY: fp was validated inside the output buffer, whose
                    // GPU writes completed. The tightly pitched rows contain
                    // complete compressed blocks for this exact level and slice.
                    unsafe {
                        let ptr = NonNull::new(base.add(fp.offset).cast::<c_void>())
                            .ok_or_else(|| MetalError::new("texture upload", "null output"))?;
                        texture
                            .replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                                region,
                                mip as usize,
                                layer,
                                ptr,
                                bytes_per_row,
                                0,
                            );
                    }
                }
            }
            Ok((MetalBcTexture { texture, desc }, detiled.report))
        })
    }

    fn detile_tiled_bc_buffer(&self, upload: &TiledBcUpload<'_>) -> Result<GpuDetile, MetalError> {
        let desc = upload.layout().desc();
        validate_detile_desc(upload)?;
        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self
                .device()
                .newLibraryWithSource_options_error(
                    &NSString::from_str(DETILE_SOURCE),
                    Some(&options),
                )
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let function = library
                .newFunctionWithName(&NSString::from_str("detile_bc"))
                .ok_or_else(|| MetalError::new("newFunctionWithName", "missing detile_bc"))?;
            let pipeline = self
                .device()
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|error| {
                    MetalError::new(
                        "newComputePipelineStateWithFunction",
                        error.localizedDescription().to_string(),
                    )
                })?;

            let input_len = upload.layout().byte_len();
            let output_len = upload.layout().linear_layout().byte_len();
            let input_ptr = NonNull::from(upload.bytes()).cast::<c_void>();
            // SAFETY: Metal copies the complete validated input slice during allocation.
            let input = unsafe {
                self.device().newBufferWithBytes_length_options(
                    input_ptr,
                    input_len,
                    MTLResourceOptions::StorageModeShared,
                )
            }
            .ok_or_else(|| {
                MetalError::new("newBufferWithBytes", "tiled input allocation failed")
            })?;
            let output = self
                .device()
                .newBufferWithLength_options(output_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| {
                    MetalError::new("newBufferWithLength", "linear output allocation failed")
                })?;
            let command = self.queue().commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "detile command buffer creation failed")
            })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "detile encoder creation failed")
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: input and output are live shared buffers large enough for
            // every checked footprint. Buffer indices 0/1 match the trusted kernel.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&input), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 1);
            }
            let mut total_blocks = 0usize;
            let mut subresources = 0usize;
            for layer in 0..desc.layers {
                for mip in 0..desc.mips {
                    let tiled_fp = upload.layout().footprint(layer, mip).map_err(|error| {
                        MetalError::new("tiled footprint", format!("{error:?}"))
                    })?;
                    let linear_fp = upload
                        .layout()
                        .linear_layout()
                        .footprint(layer, mip)
                        .map_err(|error| {
                            MetalError::new("linear footprint", format!("{error:?}"))
                        })?;
                    let (tile_width, _) = tiled_fp.surface.tile_extent_elements();
                    let mode = match desc.swizzle {
                        xenora_texture::SwizzleMode::Linear => 0,
                        xenora_texture::SwizzleMode::Block64KBZ => 2,
                        _ => 1,
                    };
                    let (x_masks, y_masks) =
                        standard_bc_masks(desc.swizzle, desc.format.block_bytes());
                    let params = DetileParams {
                        width: tiled_fp.blocks_x as u32,
                        height: tiled_fp.block_rows as u32,
                        tiles_x: tiled_fp.blocks_x.div_ceil(tile_width) as u32,
                        x_bits: tile_width.trailing_zeros(),
                        y_bits: (tiled_fp.surface.tile_extent_elements().1).trailing_zeros(),
                        mode,
                        element_shift: desc.format.block_bytes().trailing_zeros(),
                        tile_bytes: desc
                            .swizzle
                            .tile_bytes()
                            .unwrap_or(desc.format.block_bytes())
                            as u32,
                        input_base: tiled_fp.offset as u32,
                        output_base: linear_fp.offset as u32,
                        x_masks,
                        y_masks,
                    };
                    let blocks = tiled_fp.blocks_x * tiled_fp.block_rows;
                    total_blocks += blocks;
                    subresources += 1;
                    // SAFETY: params points to a complete repr(C) copy and is
                    // copied by Metal at encode time. The dispatch is bounded.
                    unsafe {
                        encoder.setBytes_length_atIndex(
                            NonNull::from(&params).cast(),
                            size_of::<DetileParams>(),
                            2,
                        );
                        let width = pipeline.maxTotalThreadsPerThreadgroup().min(256);
                        encoder.dispatchThreads_threadsPerThreadgroup(
                            MTLSize {
                                width: blocks,
                                height: 1,
                                depth: 1,
                            },
                            MTLSize {
                                width,
                                height: 1,
                                depth: 1,
                            },
                        );
                    }
                }
            }
            encoder.endEncoding();
            command.commit();
            command.waitUntilCompleted();
            check_command_status(&command, command.status())?;
            Ok(GpuDetile {
                output,
                report: MetalBcDetileReport {
                    subresources,
                    blocks: total_blocks,
                    tiled_bytes: input_len,
                    linear_bytes: output_len,
                },
            })
        })
    }
}

fn validate_detile_desc(upload: &TiledBcUpload<'_>) -> Result<(), MetalError> {
    let desc = upload.layout().desc();
    if desc.width > MAX_DETILE_DIMENSION || desc.height > MAX_DETILE_DIMENSION {
        return Err(MetalError::new(
            "texture detile bounds",
            "base dimension exceeds 4096",
        ));
    }
    if upload.layout().byte_len() > MAX_DETILE_BYTES
        || upload.layout().linear_layout().byte_len() > MAX_DETILE_BYTES
    {
        return Err(MetalError::new(
            "texture detile bounds",
            "payload exceeds 64 MiB",
        ));
    }
    let subresources = desc
        .layers
        .checked_mul(desc.mips as usize)
        .ok_or_else(|| MetalError::new("texture detile bounds", "subresource count overflow"))?;
    if subresources > MAX_DETILE_SUBRESOURCES {
        return Err(MetalError::new(
            "texture detile bounds",
            "too many subresources",
        ));
    }
    let mut blocks = 0usize;
    for mip in 0..desc.mips {
        let fp = upload
            .layout()
            .footprint(0, mip)
            .map_err(|error| MetalError::new("tiled footprint", format!("{error:?}")))?;
        blocks += fp.blocks_x * fp.block_rows;
    }
    blocks = blocks
        .checked_mul(desc.layers)
        .ok_or_else(|| MetalError::new("texture detile bounds", "block count overflow"))?;
    if blocks > MAX_DETILE_BLOCKS {
        return Err(MetalError::new(
            "texture detile bounds",
            "too many compressed blocks",
        ));
    }
    if upload.layout().byte_len() > u32::MAX as usize
        || upload.layout().linear_layout().byte_len() > u32::MAX as usize
    {
        return Err(MetalError::new(
            "texture detile bounds",
            "payload exceeds 32-bit indexing",
        ));
    }
    Ok(())
}

fn metal_bc_format(format: BcFormat) -> Result<MTLPixelFormat, MetalError> {
    use xenora_texture::{BcAlphaFormat, BcChannelFormat};
    Ok(match format {
        BcFormat::Bc1 => MTLPixelFormat::BC1_RGBA,
        BcFormat::BcAlpha(BcAlphaFormat::Bc2) => MTLPixelFormat::BC2_RGBA,
        BcFormat::BcAlpha(BcAlphaFormat::Bc3) => MTLPixelFormat::BC3_RGBA,
        BcFormat::BcChannel(BcChannelFormat::Bc4Unorm) => MTLPixelFormat::BC4_RUnorm,
        BcFormat::BcChannel(BcChannelFormat::Bc4Snorm) => MTLPixelFormat::BC4_RSnorm,
        BcFormat::BcChannel(BcChannelFormat::Bc5Unorm) => MTLPixelFormat::BC5_RGUnorm,
        BcFormat::BcChannel(BcChannelFormat::Bc5Snorm) => MTLPixelFormat::BC5_RGSnorm,
        BcFormat::Bc6hUfloat => MTLPixelFormat::BC6H_RGBUfloat,
        BcFormat::Bc6hSfloat => MTLPixelFormat::BC6H_RGBFloat,
        BcFormat::Bc7 => MTLPixelFormat::BC7_RGBAUnorm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenora_texture::{BcFormat, SwizzleMode, TiledBcTextureLayout};

    fn linear_upload(width: usize, layers: usize) -> (TiledBcTextureLayout, Vec<u8>) {
        let layout = TiledBcTextureLayout::new(TiledBcTextureDesc {
            width,
            height: 1,
            mips: 1,
            layers,
            format: BcFormat::Bc1,
            swizzle: SwizzleMode::Linear,
            pipe_bank_xor: 0,
        })
        .expect("valid test layout");
        let bytes = vec![0; layout.byte_len()];
        (layout, bytes)
    }

    #[test]
    fn detile_bounds_reject_oversized_dimensions_before_encoding() {
        let (layout, bytes) = linear_upload(MAX_DETILE_DIMENSION + 1, 1);
        let upload = TiledBcUpload::new(&layout, &bytes).expect("exact payload");
        assert!(validate_detile_desc(&upload).is_err());
    }

    #[test]
    fn detile_bounds_reject_excess_subresources_before_encoding() {
        let (layout, bytes) = linear_upload(1, MAX_DETILE_SUBRESOURCES + 1);
        let upload = TiledBcUpload::new(&layout, &bytes).expect("exact payload");
        assert!(validate_detile_desc(&upload).is_err());
    }
}
