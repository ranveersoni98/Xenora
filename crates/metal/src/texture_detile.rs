// SPDX-License-Identifier: GPL-3.0-or-later

//! GPU detiling and native upload of bounded RDNA 2 tiled BC textures.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::NonNull;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLComputeCommandEncoder, MTLComputePipelineState, MTLDevice, MTLOrigin, MTLPixelFormat,
    MTLRegion, MTLResourceOptions, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
    MTLTextureType, MTLTextureUsage,
};
use xenora_texture::{BcFormat, TiledBcTextureDesc, TiledBcTextureLayout, TiledBcUpload};

use crate::compute::{MetalError, NativeCompute, check_command_status};

/// Maximum texels on either base-level axis in this bounded pipeline.
pub const MAX_DETILE_DIMENSION: usize = 4096;
/// Maximum compressed blocks summed over every mip and layer.
///
/// Derived from the byte bound rather than an independent small cap: the
/// smallest BC block is 8 bytes (BC1), so a payload within
/// [`MAX_DETILE_BYTES`] holds at most `64 MiB / 8 = 8_388_608` logical
/// blocks. The previous 16384 cap rejected ordinary 1080p textures
/// (1920x1080 BC1/BC7 is 480x270 = 129600 blocks) even though the
/// blocks-threaded kernel dispatch is u32-safe; the dimension and byte
/// caps above remain the binding limits.
pub const MAX_DETILE_BLOCKS: usize = 8_388_608;
/// Maximum tiled or linear payload size accepted by this focused pipeline.
pub const MAX_DETILE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum subresources encoded in one detile command buffer.
pub const MAX_DETILE_SUBRESOURCES: usize = 64;

/// Depth of the pooled detile staging ring (input/output buffer pairs).
const DETILE_RING_SIZE: usize = 3;

type SharedBuffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// One checked-out ring slot: pooled input/output buffers in flight.
///
/// The buffers are taken out of the thread-local ring for the whole
/// encode/commit/wait cycle and returned only after completion, so a
/// nested or later detile on the same thread rotates to the next slot
/// instead of racing an in-flight command.
struct DetileCheckout {
    slot: usize,
    device_name: String,
    input: SharedBuffer,
    output: SharedBuffer,
}

struct DetileRingSlot {
    device_name: String,
    input: Option<SharedBuffer>,
    output: Option<SharedBuffer>,
}

struct DetileRing {
    slots: Vec<DetileRingSlot>,
    next: usize,
}

thread_local! {
    static DETILE_RING: std::cell::RefCell<DetileRing> = const {
        std::cell::RefCell::new(DetileRing {
            slots: Vec::new(),
            next: 0,
        })
    };
}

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

    /// Read back every subresource as tightly packed linear compressed
    /// bytes in the layout's linear order (layer-major, mips contiguous
    /// inside each layer). This is the byte form a CPU-side consumer
    /// (for example the loader's sampled-texture read) needs after a
    /// GPU detile+upload.
    pub fn read_linear_bytes(&self) -> Result<Vec<u8>, MetalError> {
        let layout = TiledBcTextureLayout::new(self.desc)
            .map_err(|error| MetalError::new("linear layout", format!("{error:?}")))?;
        let mut bytes = vec![0u8; layout.linear_layout().byte_len()];
        for layer in 0..self.desc.layers {
            for mip in 0..self.desc.mips {
                let fp = layout
                    .linear_layout()
                    .footprint(layer, mip)
                    .map_err(|error| MetalError::new("linear footprint", format!("{error:?}")))?;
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
                // SAFETY: the destination slice is exactly fp.byte_len
                // bytes at fp.offset in a buffer of the linear layout's
                // total byte length, and the texture holds this level.
                unsafe {
                    let base = bytes.as_mut_ptr().add(fp.offset).cast::<c_void>();
                    let ptr = NonNull::new(base)
                        .ok_or_else(|| MetalError::new("texture readback", "null destination"))?;
                    self.texture
                        .getBytes_bytesPerRow_bytesPerImage_fromRegion_mipmapLevel_slice(
                            ptr,
                            bytes_per_row,
                            0,
                            region,
                            mip as usize,
                            layer,
                        );
                }
            }
        }
        Ok(bytes)
    }
}

struct GpuDetile {
    checkout: DetileCheckout,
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
        let len = upload.layout().linear_layout().byte_len();
        let mut bytes = vec![0u8; len];
        // SAFETY: the command buffer completed before this point, the output is
        // shared, and the vector has exactly the linear layout's byte length.
        unsafe {
            detiled
                .checkout
                .output
                .contents()
                .cast::<u8>()
                .as_ptr()
                .copy_to_nonoverlapping(bytes.as_mut_ptr(), len);
        }
        let report = detiled.report;
        self.release_detile_buffers(detiled.checkout);
        Ok((bytes, report))
    }

    /// GPU-detile a complete tiled BC texture and upload every mip and array
    /// layer to a native compressed Metal texture with the same logical shape.
    ///
    /// The detiling transform is performed by Metal compute and the upload
    /// by a blit copy from the linear output buffer, both encoded in ONE
    /// command buffer (compute encoder, then blit encoder; Metal orders
    /// them), so no CPU detiling and no separate synchronous
    /// `replaceRegion` pass is involved. Input/output staging buffers come
    /// from a pooled 3-ring (see `checkout_detile_buffers`).
    ///
    /// Limit: this API returns synchronously, so it still waits for
    /// command completion before returning. Returning through a Metal
    /// completion handler/event instead would require an async ticket
    /// return type; until then the pooled ring bounds staging reuse to
    /// three in-flight slots per thread.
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
        validate_detile_desc(upload)?;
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

            let input_len = upload.layout().byte_len();
            let output_len = upload.layout().linear_layout().byte_len();
            let checkout = self.checkout_detile_buffers(input_len, output_len)?;
            // SAFETY: the pooled input buffer is at least input_len bytes
            // (shared storage) and upload.bytes() is exactly input_len.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    upload.bytes().as_ptr(),
                    checkout.input.contents().cast::<u8>().as_ptr(),
                    input_len,
                );
            }
            let outcome = (|| {
                let (pipeline, _, _) = self.prepare_compute_pipeline(DETILE_SOURCE, "detile_bc")?;
                let command = self.queue().commandBuffer().ok_or_else(|| {
                    MetalError::new("commandBuffer", "detile command buffer creation failed")
                })?;
                let encoder = command.computeCommandEncoder().ok_or_else(|| {
                    MetalError::new("computeCommandEncoder", "detile encoder creation failed")
                })?;
                let report = self.encode_detile_dispatches(
                    &encoder,
                    &pipeline,
                    &checkout.input,
                    &checkout.output,
                    upload,
                )?;
                encoder.endEncoding();
                // Blit every linear subresource into the texture in the
                // same command buffer; encoder order makes the blit read
                // the compute-written output only after detiling ends.
                let blit = command.blitCommandEncoder().ok_or_else(|| {
                    MetalError::new("blitCommandEncoder", "detile blit encoder creation failed")
                })?;
                for layer in 0..desc.layers {
                    for mip in 0..desc.mips {
                        let fp = upload
                            .layout()
                            .linear_layout()
                            .footprint(layer, mip)
                            .map_err(|error| {
                                MetalError::new("linear footprint", format!("{error:?}"))
                            })?;
                        // SAFETY: fp was validated inside the pooled output
                        // buffer; its tightly pitched rows are complete
                        // compressed blocks for this exact level/slice, and
                        // the command buffer retains both resources.
                        unsafe {
                            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                &checkout.output,
                                fp.offset,
                                fp.row_pitch,
                                fp.byte_len,
                                MTLSize {
                                    width: fp.width,
                                    height: fp.height,
                                    depth: 1,
                                },
                                &texture,
                                layer,
                                mip as usize,
                                MTLOrigin { x: 0, y: 0, z: 0 },
                            );
                        }
                    }
                }
                blit.endEncoding();
                command.commit();
                command.waitUntilCompleted();
                check_command_status(&command, command.status())?;
                Ok(report)
            })();
            self.release_detile_buffers(checkout);
            let report = outcome?;
            Ok((MetalBcTexture { texture, desc }, report))
        })
    }

    /// Check one pooled (input, output) pair out of the thread-local
    /// 3-ring, growing a slot's buffers to at least the requested lengths.
    /// The returned checkout owns the buffers until
    /// [`Self::release_detile_buffers`]; callers must release only after
    /// the consuming command buffer has completed (the synchronous paths
    /// here wait first).
    fn checkout_detile_buffers(
        &self,
        input_len: usize,
        output_len: usize,
    ) -> Result<DetileCheckout, MetalError> {
        let device_name = self.device().name().to_string();
        DETILE_RING.with_borrow_mut(|ring| {
            let slot_index = ring.next % DETILE_RING_SIZE;
            ring.next = (ring.next + 1) % DETILE_RING_SIZE;
            while ring.slots.len() <= slot_index {
                ring.slots.push(DetileRingSlot {
                    device_name: String::new(),
                    input: None,
                    output: None,
                });
            }
            let slot = &mut ring.slots[slot_index];
            if slot.device_name != device_name {
                // Buffers belong to another device; never bind them here.
                slot.input = None;
                slot.output = None;
                slot.device_name.clone_from(&device_name);
            }
            let input = match slot.input.take() {
                Some(buffer) if buffer.length() as usize >= input_len => buffer,
                _ => self
                    .device()
                    .newBufferWithLength_options(input_len, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| {
                        MetalError::new("newBufferWithLength", "tiled input allocation failed")
                    })?,
            };
            let output = match slot.output.take() {
                Some(buffer) if buffer.length() as usize >= output_len => buffer,
                _ => self
                    .device()
                    .newBufferWithLength_options(output_len, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| {
                        MetalError::new("newBufferWithLength", "linear output allocation failed")
                    })?,
            };
            Ok(DetileCheckout {
                slot: slot_index,
                device_name,
                input,
                output,
            })
        })
    }

    /// Return a completed checkout's buffers to its ring slot for reuse.
    /// A checkout whose device no longer matches the slot (device changed
    /// while in flight) is dropped instead of pooled.
    fn release_detile_buffers(&self, checkout: DetileCheckout) {
        let DetileCheckout {
            slot,
            device_name,
            input,
            output,
        } = checkout;
        DETILE_RING.with_borrow_mut(|ring| {
            let Some(entry) = ring.slots.get_mut(slot) else {
                return;
            };
            if entry.device_name != device_name {
                return;
            }
            if entry.input.is_none() {
                entry.input = Some(input);
            }
            if entry.output.is_none() {
                entry.output = Some(output);
            }
        });
    }

    /// Encode the per-subresource detile dispatches for `upload` into an
    /// already-created compute encoder bound to pooled `input`/`output`.
    fn encode_detile_dispatches(
        &self,
        encoder: &ProtocolObject<dyn MTLComputeCommandEncoder>,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
        input: &SharedBuffer,
        output: &SharedBuffer,
        upload: &TiledBcUpload<'_>,
    ) -> Result<MetalBcDetileReport, MetalError> {
        let desc = upload.layout().desc();
        encoder.setComputePipelineState(pipeline);
        // SAFETY: input and output are live shared buffers large enough for
        // every checked footprint. Buffer indices 0/1 match the trusted kernel.
        unsafe {
            encoder.setBuffer_offset_atIndex(Some(input), 0, 0);
            encoder.setBuffer_offset_atIndex(Some(output), 0, 1);
        }
        let mut total_blocks = 0usize;
        let mut subresources = 0usize;
        for layer in 0..desc.layers {
            for mip in 0..desc.mips {
                let tiled_fp = upload
                    .layout()
                    .footprint(layer, mip)
                    .map_err(|error| MetalError::new("tiled footprint", format!("{error:?}")))?;
                let linear_fp = upload
                    .layout()
                    .linear_layout()
                    .footprint(layer, mip)
                    .map_err(|error| MetalError::new("linear footprint", format!("{error:?}")))?;
                let (tile_width, _) = tiled_fp.surface.tile_extent_elements();
                let mode = match desc.swizzle {
                    xenora_texture::SwizzleMode::Linear => 0,
                    xenora_texture::SwizzleMode::Block64KBZ => 2,
                    _ => 1,
                };
                let (x_masks, y_masks) = standard_bc_masks(desc.swizzle, desc.format.block_bytes());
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
        Ok(MetalBcDetileReport {
            subresources,
            blocks: total_blocks,
            tiled_bytes: upload.layout().byte_len(),
            linear_bytes: upload.layout().linear_layout().byte_len(),
        })
    }

    fn detile_tiled_bc_buffer(&self, upload: &TiledBcUpload<'_>) -> Result<GpuDetile, MetalError> {
        validate_detile_desc(upload)?;
        autoreleasepool(|_| {
            // Cached per (source, entry, shader-validation) on this
            // `NativeCompute` (singleflighted, binary-archive aware):
            // recompiling the library and pipeline on every detile made
            // a per-frame plane pay full MSL compilation each frame.
            let (pipeline, _, _) = self.prepare_compute_pipeline(DETILE_SOURCE, "detile_bc")?;

            let input_len = upload.layout().byte_len();
            let output_len = upload.layout().linear_layout().byte_len();
            let checkout = self.checkout_detile_buffers(input_len, output_len)?;
            // SAFETY: the pooled input buffer is at least input_len bytes
            // (shared storage) and upload.bytes() is exactly input_len.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    upload.bytes().as_ptr(),
                    checkout.input.contents().cast::<u8>().as_ptr(),
                    input_len,
                );
            }
            let command = self.queue().commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "detile command buffer creation failed")
            })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "detile encoder creation failed")
            })?;
            let report = match self.encode_detile_dispatches(
                &encoder,
                &pipeline,
                &checkout.input,
                &checkout.output,
                upload,
            ) {
                Ok(report) => report,
                Err(error) => {
                    self.release_detile_buffers(checkout);
                    return Err(error);
                }
            };
            encoder.endEncoding();
            command.commit();
            command.waitUntilCompleted();
            if let Err(error) = check_command_status(&command, command.status()) {
                self.release_detile_buffers(checkout);
                return Err(error);
            }
            Ok(GpuDetile { checkout, report })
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

    #[test]
    fn detile_bounds_accept_1080p_bc1_and_bc7() {
        // 1920x1080 is 480x270 = 129600 blocks, far above the former
        // 16384 cap; both formats must validate for GPU dispatch.
        assert!(MAX_DETILE_BLOCKS >= 480 * 270);
        for format in [BcFormat::Bc1, BcFormat::Bc7] {
            let layout = TiledBcTextureLayout::new(TiledBcTextureDesc {
                width: 1920,
                height: 1080,
                mips: 1,
                layers: 1,
                format,
                swizzle: SwizzleMode::Block4KBS,
                pipe_bank_xor: 0,
            })
            .expect("valid 1080p layout");
            let bytes = vec![0; layout.byte_len()];
            let upload = TiledBcUpload::new(&layout, &bytes).expect("exact payload");
            assert!(
                validate_detile_desc(&upload).is_ok(),
                "1080p {format:?} detile must be accepted"
            );
        }
    }

    #[test]
    fn detile_bounds_accept_4096_bc1() {
        // 4096x4096 BC1 is 1024x1024 = 1048576 blocks (16x8 MiB linear).
        assert!(MAX_DETILE_BLOCKS >= 1024 * 1024);
        let layout = TiledBcTextureLayout::new(TiledBcTextureDesc {
            width: 4096,
            height: 4096,
            mips: 1,
            layers: 1,
            format: BcFormat::Bc1,
            swizzle: SwizzleMode::Linear,
            pipe_bank_xor: 0,
        })
        .expect("valid 4096 layout");
        let bytes = vec![0; layout.byte_len()];
        let upload = TiledBcUpload::new(&layout, &bytes).expect("exact payload");
        assert!(validate_detile_desc(&upload).is_ok());
    }
}
