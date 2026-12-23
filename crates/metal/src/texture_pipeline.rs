// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Apple Metal RGBA8 texture upload and pipeline binding foundation.
//!
//! Provides validated RGBA8 2D texture allocation, mip upload, and binding definitions
//! for compute kernels and future translated pixel shader stages.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_metal::{
    MTLAllocation, MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus,
    MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLOrigin, MTLPixelFormat, MTLPurgeableState,
    MTLRegion, MTLResidencySet, MTLResidencySetDescriptor, MTLResource, MTLResourceOptions,
    MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use xenora_texture::{SamplerError, TextureMetadata};

use crate::MetalError;
use crate::metalfx::macos_version;
use crate::sampler::MetalSampler;

/// Bytes per RGBA8 texel.
pub const RGBA8_TEXEL_BYTES: usize = 4;

/// Upper limit on total pixels per texture to prevent bounded resource overflow.
pub const MAX_TEXTURE_PIXELS: usize = 16384 * 16384;

/// Subresource mip level data descriptor for RGBA8 upload.
#[derive(Debug, Clone, Copy)]
pub struct Rgba8MipLevel<'a> {
    pub level: u32,
    pub width: usize,
    pub height: usize,
    pub row_pitch: usize,
    pub bytes: &'a [u8],
}

impl<'a> Rgba8MipLevel<'a> {
    /// Create a tightly packed mip level descriptor.
    pub fn new_packed(level: u32, width: usize, height: usize, bytes: &'a [u8]) -> Self {
        let row_pitch = width * RGBA8_TEXEL_BYTES;
        Self {
            level,
            width,
            height,
            row_pitch,
            bytes,
        }
    }
}

/// A rectangular sub-region of one mip level, for dirty-region uploads
/// that replace only the texels that changed (for example one plane of a
/// video frame whose neighbours are untouched) instead of re-uploading
/// the whole level. `bytes` holds `height` rows starting at successive
/// `row_pitch` strides; the last row needs only `width * 4` bytes.
#[derive(Debug, Clone, Copy)]
pub struct Rgba8Region<'a> {
    pub level: u32,
    /// Texel column of the region's left edge within the mip level.
    pub x: usize,
    /// Texel row of the region's top edge within the mip level.
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub row_pitch: usize,
    pub bytes: &'a [u8],
}

impl<'a> Rgba8Region<'a> {
    /// Create a tightly packed region descriptor.
    pub fn new_packed(
        level: u32,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        bytes: &'a [u8],
    ) -> Self {
        Self {
            level,
            x,
            y,
            width,
            height,
            row_pitch: width * RGBA8_TEXEL_BYTES,
            bytes,
        }
    }
}

/// Description of an RGBA8 2D texture to allocate on Metal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba8TextureDesc {
    pub width: usize,
    pub height: usize,
    pub mips: u32,
}

impl Rgba8TextureDesc {
    pub fn new(width: usize, height: usize, mips: u32) -> Result<Self, MetalError> {
        let meta = TextureMetadata::new(width, height, mips).map_err(|err: SamplerError| {
            MetalError::new("texture metadata validation", err.to_string())
        })?;

        let total_pixels = width
            .checked_mul(height)
            .ok_or_else(|| MetalError::new("texture dimensions", "pixel count overflow"))?;

        if total_pixels > MAX_TEXTURE_PIXELS {
            return Err(MetalError::new(
                "texture bounds",
                "texture exceeds maximum allowable pixels",
            ));
        }

        Ok(Self {
            width: meta.width,
            height: meta.height,
            mips: meta.mips,
        })
    }

    /// Compute expected dimensions for a given mip level.
    pub fn mip_extent(&self, level: u32) -> Result<(usize, usize), MetalError> {
        if level >= self.mips {
            return Err(MetalError::new(
                "mip level bounds",
                "mip level index is out of bounds",
            ));
        }
        let mip_w = (self.width >> level).max(1);
        let mip_h = (self.height >> level).max(1);
        Ok((mip_w, mip_h))
    }
}

/// Sampled-only texture usage: shader reads, never shader writes.
///
/// Declaring `ShaderWrite` for a texture that is only sampled (the previous
/// single behaviour at allocation) makes Metal keep the texture writable by
/// compute/fragment in its hazard and residency decisions and blocks GPU
/// lossless-compression layouts, for no benefit. Sampled-only textures use
/// this; compute read-write textures use [`compute_rw_usage`].
fn sampled_usage() -> MTLTextureUsage {
    MTLTextureUsage::ShaderRead
}

/// Compute read-write texture usage, for typed image stores
/// (`access::read_write`) followed by CPU readback.
fn compute_rw_usage() -> MTLTextureUsage {
    MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite
}

/// Minimum macOS major version for `MTLResidencySet` /
/// `MTLCommandBuffer.useResidencySet:` (`API_AVAILABLE(macos(15.0))` in
/// `MTLResidencySet.h`). Pure so the staged-upload gate is testable
/// without a GPU; below it, staged uploads run with no residency set,
/// exactly as they did before per-submission pairing existed.
const fn staging_residency_os_supported(major_version: isize) -> bool {
    major_version >= 15
}

/// Set the retained staging buffer's purgeable state, guarded on the
/// selector (`MTLBuffer: MTLResource`, so the generated
/// `setPurgeableState:` binding applies; see the pool helpers in
/// `resources.rs`). Only the staging buffer is ever marked this way —
/// never the sampled texture, whose contents are live data.
fn set_staging_buffer_purgeable(buffer: &ProtocolObject<dyn MTLBuffer>, state: MTLPurgeableState) {
    if buffer.respondsToSelector(sel!(setPurgeableState:)) {
        let _ = buffer.setPurgeableState(state);
    }
}

/// Whether a texture's contents still need a one-time re-optimization for
/// CPU access after [`MetalRgba8Texture::upload_sampled`] finished them with
/// an `optimizeContentsForGPUAccess` blit.
///
/// Modelled as a two-state machine rather than a `bool` so the "at most one
/// CPU-access blit" property is a pure transition that can be unit-tested
/// without a GPU: only `GpuOptimized` requests a blit, and requesting it
/// always lands in `CpuAccessible`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentsLayout {
    /// CPU `replaceRegion` writes need no preparation: the contents were
    /// never GPU-optimized, a CPU-access optimize already ran, or the
    /// runtime cannot encode one.
    CpuAccessible,
    /// `optimizeContentsForGPUAccess` ran and no CPU-access optimize has
    /// been issued since.
    GpuOptimized,
}

impl ContentsLayout {
    /// Consume a pending re-optimization: returns the layout afterwards
    /// and whether an `optimizeContentsForCPUAccess` blit must be encoded.
    fn take_cpu_reoptimization(self) -> (Self, bool) {
        match self {
            Self::GpuOptimized => (Self::CpuAccessible, true),
            Self::CpuAccessible => (Self::CpuAccessible, false),
        }
    }
}

/// Safe wrapper owning a native Metal sampled 2D texture.
///
/// The historical name says RGBA8: every constructor except
/// [`Self::upload_r8_sampled`] allocates an RGBA8Unorm texture. The R8
/// path stores a single-channel R8Unorm texture in the same wrapper so
/// existing binding types (`MetalTextureBinding`, the sampled-pair APIs)
/// keep working unchanged; the RGBA8-only upload/readback methods reject
/// an R8-backed instance instead of silently applying a 4-byte pitch.
#[derive(Debug, Clone)]
pub struct MetalRgba8Texture {
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    desc: Rgba8TextureDesc,
    /// Native pixel format of `texture` (RGBA8Unorm, or R8Unorm for the
    /// sampled-only single-channel path).
    pixel_format: MTLPixelFormat,
    /// Whether `replaceRegion` can write the texture directly.
    cpu_writable: bool,
    /// Contents layout for CPU writes, tracked across the `&self` upload
    /// methods in a `Cell`. [`Self::upload_sampled`] and
    /// [`Self::upload_r8_sampled`] mark it [`ContentsLayout::GpuOptimized`]
    /// when their `optimizeContentsForGPUAccess` blit actually encoded;
    /// [`Self::ensure_cpu_access`] consumes that state with exactly one
    /// `optimizeContentsForCPUAccess` blit and records
    /// [`ContentsLayout::CpuAccessible`], so every later `upload_mip` or
    /// `upload_region` on the same texture skips the blit and its
    /// completion wait instead of repeating them.
    contents_layout: Cell<ContentsLayout>,
    /// Staging buffer retained between staged uploads on this texture so
    /// a per-frame `update_staged` reuses it instead of allocating a new
    /// Metal buffer every call. It only ever holds bytes being staged by
    /// the synchronous (wait-completed) calls below, and every call
    /// overwrites the region it reads before encoding, so a retained
    /// buffer from an earlier, larger upload is safe to reuse at a
    /// smaller size. `None` until the first staged upload. Between calls
    /// it is marked `MTLPurgeableState::Empty` (rewrite-before-read, see
    /// `execute_staged_plan`) and marked `NonVolatile` again on checkout
    /// in `staging_buffer_for`.
    staging_buffer: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
    /// Lazily built residency set pairing this texture with the retained
    /// staging buffer, attached per command buffer (`useResidencySet:`)
    /// to every staged submission. `None` before the first staged upload,
    /// when the OS/device lacks the residency-set selectors, and whenever
    /// the staging buffer is replaced (the set would hold the old buffer).
    /// Residency is advisory: with no set, Metal makes the resources
    /// resident on demand, exactly as before this pairing existed.
    staging_residency_set: Option<Retained<ProtocolObject<dyn MTLResidencySet>>>,
}

impl MetalRgba8Texture {
    /// Allocate an empty Shared texture for sampled-only use: `ShaderRead`
    /// usage and GPU-optimized contents allowed.
    ///
    /// This is the sampled constructor of the sampled/compute-RW split. A
    /// texture that will only be sampled should prefer this (or
    /// [`Self::upload_sampled`]) over the legacy [`Self::allocate`], which
    /// declares `ShaderWrite` for compute compatibility.
    pub fn allocate_sampled(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
    ) -> Result<Self, MetalError> {
        let desc = Rgba8TextureDesc::new(desc.width, desc.height, desc.mips)?;
        Self::allocate_with_storage(device, desc, MTLStorageMode::Shared, sampled_usage(), true)
    }

    /// Allocate an empty Shared texture for compute read-write use:
    /// `ShaderRead | ShaderWrite` usage, GPU-optimized contents refused.
    ///
    /// The refusal is deliberate: the canonical lifecycle of a compute-RW
    /// texture here is a typed image store followed by CPU readback
    /// ([`Self::read_back`]), and a GPU-optimized (losslessly compressed)
    /// layout makes that CPU-side access pay decompression. It also keeps
    /// `replaceRegion` re-uploads on the plain layout. Sampled-only
    /// textures, which are never read back, keep the default allowed.
    pub fn allocate_compute_rw(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
    ) -> Result<Self, MetalError> {
        let desc = Rgba8TextureDesc::new(desc.width, desc.height, desc.mips)?;
        Self::allocate_with_storage(
            device,
            desc,
            MTLStorageMode::Shared,
            compute_rw_usage(),
            false,
        )
    }

    /// Allocate an empty native Metal RGBA8 2D texture with storage mode Shared.
    ///
    /// Legacy general-purpose constructor, kept unchanged in behaviour for
    /// existing callers: it declares `ShaderRead | ShaderWrite` (so it is
    /// safe for typed image stores) and refuses GPU-optimized contents (so
    /// the `replaceRegion`/`read_back` cycles of those callers stay on the
    /// plain layout). New sampled-only code should use
    /// [`Self::allocate_sampled`]; new compute read-write code should use
    /// [`Self::allocate_compute_rw`].
    pub fn allocate(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
    ) -> Result<Self, MetalError> {
        let desc = Rgba8TextureDesc::new(desc.width, desc.height, desc.mips)?;
        Self::allocate_with_storage(
            device,
            desc,
            MTLStorageMode::Shared,
            compute_rw_usage(),
            false,
        )
    }

    fn allocate_with_storage(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
        storage: MTLStorageMode,
        usage: MTLTextureUsage,
        allow_gpu_optimized_contents: bool,
    ) -> Result<Self, MetalError> {
        Self::allocate_with_storage_format(
            device,
            desc,
            storage,
            usage,
            allow_gpu_optimized_contents,
            MTLPixelFormat::RGBA8Unorm,
        )
    }

    fn allocate_with_storage_format(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
        storage: MTLStorageMode,
        usage: MTLTextureUsage,
        allow_gpu_optimized_contents: bool,
        format: MTLPixelFormat,
    ) -> Result<Self, MetalError> {
        let options = if storage == MTLStorageMode::Private {
            MTLResourceOptions::StorageModePrivate
        } else {
            MTLResourceOptions::StorageModeShared
        };
        autoreleasepool(|_| {
            // SAFETY: Validated non-zero dimensions within MAX_TEXTURE_PIXELS; `format` is RGBA8Unorm or R8Unorm from the constructors above.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format,
                    desc.width,
                    desc.height,
                    desc.mips > 1,
                )
            };
            if desc.mips > 1 {
                // SAFETY: desc.mips is validated by TextureMetadata to not exceed max_mip_levels.
                unsafe {
                    descriptor.setMipmapLevelCount(desc.mips as usize);
                }
            }
            descriptor.setStorageMode(storage);
            descriptor.setResourceOptions(options);
            descriptor.setUsage(usage);
            // Explicit in both directions: sampled-only textures allow the
            // GPU-optimized (losslessly compressed) layout; compute-RW and
            // legacy textures opt out because they are read back or
            // re-uploaded from the CPU. See the constructors above.
            descriptor.setAllowGPUOptimizedContents(allow_gpu_optimized_contents);

            let texture = device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "newTextureWithDescriptor",
                        "failed to allocate sampled Metal texture",
                    )
                })?;

            Ok(Self {
                texture,
                desc,
                pixel_format: format,
                cpu_writable: storage == MTLStorageMode::Shared,
                contents_layout: Cell::new(ContentsLayout::CpuAccessible),
                staging_buffer: None,
                staging_residency_set: None,
            })
        })
    }

    /// Reject the RGBA8-only paths on an R8Unorm-backed instance: their
    /// pitch/length validation assumes four bytes per texel.
    fn require_rgba8(&self) -> Result<(), MetalError> {
        if self.pixel_format != MTLPixelFormat::RGBA8Unorm {
            return Err(MetalError::new(
                "texture format",
                "RGBA8-only path on an R8Unorm sampled texture",
            ));
        }
        Ok(())
    }

    /// Upload a single validated mip level into this texture.
    ///
    /// Only Shared-storage textures from `allocate` or `upload` accept CPU writes.
    pub fn upload_mip(&self, mip: &Rgba8MipLevel<'_>) -> Result<(), MetalError> {
        self.require_rgba8()?;
        if !self.cpu_writable {
            return Err(MetalError::new(
                "texture storage",
                "Private-storage textures require staged uploads",
            ));
        }
        validate_mip(&self.desc, mip)?;
        self.ensure_cpu_access()?;
        self.replace_region(
            0,
            0,
            mip.level,
            mip.width,
            mip.height,
            mip.row_pitch,
            mip.bytes,
        )
    }

    /// Upload only a rectangular sub-region of one mip level.
    ///
    /// This is the dirty-region shape: only the supplied texels are
    /// written, so a caller whose plane changed in one rectangle (the
    /// rest identical) pays for that rectangle, not the whole level.
    /// RGBA8 `replaceRegion` accepts arbitrary texel-aligned origins, so
    /// no format restriction applies. Only Shared-storage textures accept
    /// CPU writes; Private textures use [`Self::update_staged_region`].
    /// Omitted texels keep their contents.
    pub fn upload_region(&self, region: &Rgba8Region<'_>) -> Result<(), MetalError> {
        self.require_rgba8()?;
        if !self.cpu_writable {
            return Err(MetalError::new(
                "texture storage",
                "Private-storage textures require staged uploads",
            ));
        }
        validate_region(&self.desc, region)?;
        self.ensure_cpu_access()?;
        self.replace_region(
            region.x,
            region.y,
            region.level,
            region.width,
            region.height,
            region.row_pitch,
            region.bytes,
        )
    }

    /// Re-optimize a GPU-optimized texture for CPU `replaceRegion`.
    ///
    /// A texture finished by `upload_sampled` holds its contents in a
    /// GPU-optimized layout, which is the wrong layout for a CPU
    /// `replaceRegion`. Re-optimize for CPU access first (one completed
    /// blit on a throwaway queue; this path is the exception, not the
    /// upload hot path, which never marks the layout GPU-optimized). The
    /// layout is consumed here, so only the first CPU write after a
    /// sampled upload pays the blit; later writes find the contents already
    /// CPU-accessible and encode nothing. An error leaves the state
    /// pending, so a retry can still re-optimize.
    fn ensure_cpu_access(&self) -> Result<(), MetalError> {
        let (after, needed) = self.contents_layout.get().take_cpu_reoptimization();
        if !needed {
            return Ok(());
        }
        let device = self.texture.device();
        let queue = device.newCommandQueue().ok_or_else(|| {
            MetalError::new(
                "newCommandQueue",
                "queue for CPU re-optimization unavailable",
            )
        })?;
        self.encode_optimize_blit(&queue, false)?;
        // A runtime that lacks the selector cannot ever re-optimize, so
        // recording the CPU-accessible state here also stops the futile
        // per-upload attempt.
        self.contents_layout.set(after);
        Ok(())
    }

    /// One validated `replaceRegion` of `width`x`height` texels at
    /// (`x`, `y`) of `level`. Callers validate bounds and byte length
    /// against the texture description first.
    fn replace_region(
        &self,
        x: usize,
        y: usize,
        level: u32,
        width: usize,
        height: usize,
        row_pitch: usize,
        bytes: &[u8],
    ) -> Result<(), MetalError> {
        autoreleasepool(|_| {
            let region = MTLRegion {
                origin: MTLOrigin { x, y, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };

            let ptr = NonNull::new(bytes.as_ptr() as *mut c_void).ok_or_else(|| {
                MetalError::new("pointer", "null data pointer for texture upload")
            })?;

            // SAFETY: The caller's validation verifies that `bytes` covers
            // every row of the region at `row_pitch`, the rectangle lies
            // inside the level, and the level is within the texture's
            // allocated mip count.
            unsafe {
                self.texture
                    .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        level as usize,
                        ptr,
                        row_pitch,
                    );
            }

            Ok(())
        })
    }

    /// Allocate and populate an RGBA8 2D texture from a set of mip levels.
    ///
    /// Legacy constructor: compute-RW usage, no GPU optimization. Kept for
    /// callers that typed-store into the texture or re-upload/read it back
    /// from the CPU. Sampled-only one-shot uploads should use
    /// [`Self::upload_sampled`].
    pub fn upload(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
        mips: &[Rgba8MipLevel<'_>],
    ) -> Result<Self, MetalError> {
        let texture = Self::allocate(device, desc)?;
        for mip in mips {
            texture.upload_mip(mip)?;
        }
        Ok(texture)
    }

    /// Allocate a sampled-only texture, fill it with `replaceRegion`, then
    /// encode exactly one `optimizeContentsForGPUAccess` blit.
    ///
    /// The one-shot shape matters: optimization is worthwhile only once no
    /// further CPU writes are expected, so individual `upload_mip` calls do
    /// not optimize, and the first later `upload_mip` on the returned
    /// texture re-optimizes for CPU access (see there) exactly once. The
    /// blit runs on a throwaway queue from `device` and is waited to
    /// completion, matching the synchronous contract of the other upload
    /// paths; on a runtime
    /// without the selector the optimization is skipped and the texture
    /// simply stays in the plain layout. Lossless compression only: texel
    /// values are unchanged, so sampled results and `read_back` bytes are
    /// bit-identical, only CPU access gets slower.
    pub fn upload_sampled(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
        mips: &[Rgba8MipLevel<'_>],
    ) -> Result<Self, MetalError> {
        let texture = Self::allocate_sampled(device, desc)?;
        for mip in mips {
            texture.upload_mip(mip)?;
        }
        let queue = device.newCommandQueue().ok_or_else(|| {
            MetalError::new("newCommandQueue", "queue for GPU optimization unavailable")
        })?;
        // The layout is marked only when the optimize blit actually encoded
        // and completed.
        if texture.encode_optimize_blit(&queue, true)? {
            texture.contents_layout.set(ContentsLayout::GpuOptimized);
        }
        Ok(texture)
    }

    /// Allocate a sampled-only single-channel R8Unorm texture from tightly
    /// packed one-byte-per-texel data (`width * height` bytes).
    ///
    /// Sampling an `r8Unorm` texture in Metal yields `(r, 0, 0, 1)`, which
    /// is bit-identical to the CPU expansion `[r, 0, 0, 255]` the runner
    /// previously built per draw (alpha 255 == 1.0 in unorm), with no
    /// expanded intermediate allocation. Usage is sampled-only
    /// (`ShaderRead`) with the same one-shot GPU-optimized contents blit
    /// as [`Self::upload_sampled`]. The returned wrapper keeps the
    /// `MetalRgba8Texture` type so existing binding APIs accept it;
    /// [`Self::pixel_format`] reports R8Unorm and the RGBA8-only methods
    /// reject it (see `require_rgba8`).
    pub fn upload_r8_sampled(
        device: &ProtocolObject<dyn MTLDevice>,
        width: usize,
        height: usize,
        bytes: &[u8],
    ) -> Result<Self, MetalError> {
        let desc = Rgba8TextureDesc::new(width, height, 1)?;
        let expected = width
            .checked_mul(height)
            .ok_or_else(|| MetalError::new("R8 texture upload", "texel count overflow"))?;
        if bytes.len() != expected {
            return Err(MetalError::new(
                "R8 texture upload",
                format!("expected {expected} bytes for {width}x{height} R8 data"),
            ));
        }
        let texture = Self::allocate_with_storage_format(
            device,
            desc,
            MTLStorageMode::Shared,
            sampled_usage(),
            true,
            MTLPixelFormat::R8Unorm,
        )?;
        texture.replace_region(0, 0, 0, width, height, width, bytes)?;
        let queue = device.newCommandQueue().ok_or_else(|| {
            MetalError::new("newCommandQueue", "queue for GPU optimization unavailable")
        })?;
        if texture.encode_optimize_blit(&queue, true)? {
            texture.contents_layout.set(ContentsLayout::GpuOptimized);
        }
        Ok(texture)
    }

    /// Allocate a compute read-write texture and populate it from mip
    /// levels, with no GPU optimization (see [`Self::allocate_compute_rw`]
    /// for why readback textures opt out).
    pub fn upload_compute_rw(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: Rgba8TextureDesc,
        mips: &[Rgba8MipLevel<'_>],
    ) -> Result<Self, MetalError> {
        let texture = Self::allocate_compute_rw(device, desc)?;
        for mip in mips {
            texture.upload_mip(mip)?;
        }
        Ok(texture)
    }

    /// Encode one optimize-contents blit and wait for it to complete.
    ///
    /// Returns whether the blit was encoded. A runtime that lacks the
    /// selector is not an error: optimization is a layout hint and the
    /// contents are valid either way, so the caller keeps the plain layout.
    fn encode_optimize_blit(
        &self,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        for_gpu_access: bool,
    ) -> Result<bool, MetalError> {
        let selector = if for_gpu_access {
            sel!(optimizeContentsForGPUAccess:)
        } else {
            sel!(optimizeContentsForCPUAccess:)
        };
        autoreleasepool(|_| {
            let command = queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "optimize command buffer creation failed")
            })?;
            if !command.respondsToSelector(sel!(blitCommandEncoder)) {
                return Ok(false);
            }
            let blit = command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "blitCommandEncoder",
                    "optimize blit encoder creation failed",
                )
            })?;
            if !blit.respondsToSelector(selector) {
                return Ok(false);
            }
            if for_gpu_access {
                blit.optimizeContentsForGPUAccess(&self.texture);
            } else {
                // SAFETY: The command buffer retains the texture, no other
                // access is encoded in this command buffer, and the caller
                // waits for completion below before touching the texture.
                unsafe { blit.optimizeContentsForCPUAccess(&self.texture) };
            }
            blit.endEncoding();
            command.commit();
            command.waitUntilCompleted();
            check_completed(&command)?;
            Ok(true)
        })
    }

    /// Allocate a Private-storage RGBA8 texture and fill every mip level through
    /// a reused Shared staging buffer that never exceeds `budget`.
    ///
    /// The plan from [`plan_staged_upload`] is built, and every input checked,
    /// before any Metal object is created. Each submission copies its rows into
    /// the staging buffer, blits them into the texture and waits until the
    /// command buffer has completed. Only a `Completed` status lets the buffer be
    /// reused; any other status is returned as an error.
    pub fn upload_staged(
        device: &ProtocolObject<dyn MTLDevice>,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        desc: Rgba8TextureDesc,
        mips: &[Rgba8MipLevel<'_>],
        budget: StagingBudget,
    ) -> Result<(Self, StagedUploadReport), MetalError> {
        let plan = plan_staged_upload(&desc, mips, budget)?;
        Self::check_staging_device(device, queue)?;
        // Staged textures deliberately stay on the compute-RW usage with
        // GPU-optimized contents allowed (the previous defaults): their
        // lifecycle includes `update_staged` re-uploads and blit readback
        // in existing callers, so they are not provably sampled-only, and
        // optimizing them here would need the same re-optimization dance
        // as `upload_mip` for no proven gain on a Private texture.
        let mut texture = Self::allocate_with_storage(
            device,
            desc,
            MTLStorageMode::Private,
            compute_rw_usage(),
            true,
        )?;
        let report = texture.execute_staged(mips, queue, &plan)?;
        Ok((texture, report))
    }

    /// Replace only the supplied mip levels in an existing RGBA8 texture.
    ///
    /// Distinct input levels are validated together before any write. Copies
    /// may share a blit and use the same staging buffer across submissions.
    /// This returns after the last command completes. Omitted levels keep
    /// their contents. If Metal fails after an earlier command completed, its
    /// writes are retained. The caller must order any accesses through aliased
    /// handles or other queues around this update.
    pub fn update_staged(
        &mut self,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        mips: &[Rgba8MipLevel<'_>],
        budget: StagingBudget,
    ) -> Result<StagedUploadReport, MetalError> {
        self.require_rgba8()?;
        let plan = plan_staged(&self.desc, mips, budget, false)?;
        let device = self.texture.device();
        Self::check_staging_device(&device, queue)?;
        self.execute_staged(mips, queue, &plan)
    }

    /// Replace only a rectangular sub-region of one mip level through the
    /// staging buffer, leaving every texel outside the region intact.
    ///
    /// This is the Private-storage counterpart of [`Self::upload_region`]:
    /// only the region's rows are staged and blitted. The plan is built
    /// and the region validated before any Metal object is touched.
    pub fn update_staged_region(
        &mut self,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        region: &Rgba8Region<'_>,
        budget: StagingBudget,
    ) -> Result<StagedUploadReport, MetalError> {
        self.require_rgba8()?;
        let plan = plan_staged_region(&self.desc, region, budget)?;
        let device = self.texture.device();
        Self::check_staging_device(&device, queue)?;
        self.execute_staged_region(region, queue, &plan)
    }

    /// Capacity in bytes of the staging buffer retained on this texture
    /// for staged uploads (0 before the first staged upload). Diagnostic
    /// surface for reuse tests; contents are never observed directly.
    #[doc(hidden)]
    pub fn retained_staging_bytes(&self) -> usize {
        self.staging_buffer.as_ref().map_or(0, |buf| buf.length())
    }

    fn check_staging_device(
        device: &ProtocolObject<dyn MTLDevice>,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
    ) -> Result<(), MetalError> {
        if !std::ptr::eq(device, &*queue.device()) {
            return Err(MetalError::new(
                "staged upload",
                "the queue uses a different Metal device",
            ));
        }
        Ok(())
    }

    fn execute_staged(
        &mut self,
        mips: &[Rgba8MipLevel<'_>],
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        plan: &[StagedSubmission],
    ) -> Result<StagedUploadReport, MetalError> {
        self.execute_staged_plan(queue, plan, |copy| {
            let mip = mips
                .iter()
                .find(|mip| mip.level == copy.level)
                .ok_or_else(|| MetalError::new("staged upload", "planned level missing"))?;
            // Full-mip copies: source row is the destination row, and the
            // source column is the copy's column within the full level.
            Ok((mip.bytes, mip.row_pitch, copy.first_row, copy.x))
        })
    }

    fn execute_staged_region(
        &mut self,
        region: &Rgba8Region<'_>,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        plan: &[StagedSubmission],
    ) -> Result<StagedUploadReport, MetalError> {
        self.execute_staged_plan(queue, plan, |copy| {
            if copy.level != region.level {
                return Err(MetalError::new("staged upload", "planned level missing"));
            }
            // Destination rows are absolute mip rows; the region's own
            // slice starts at its top-left texel, so both the source row
            // and the source column are region-relative (column 0),
            // while the destination column stays `copy.x`.
            let src_row = copy
                .first_row
                .checked_sub(region.y)
                .ok_or_else(|| MetalError::new("staged upload", "planned row missing"))?;
            Ok((region.bytes, region.row_pitch, src_row, 0))
        })
    }

    /// Shared staged executor: fill the retained staging buffer from the
    /// source each copy resolves to, blit, wait, repeat. The staging
    /// buffer is allocated on first use and retained on the texture, so
    /// repeated per-frame updates reuse it (growing only when a plan
    /// needs more than the retained capacity) instead of allocating a
    /// fresh Metal buffer per call. `peak_staging_bytes` reports the
    /// plan's peak *used* staging bytes, not the retained capacity.
    /// Each submission's command buffer also carries the texture+staging
    /// residency set (see [`Self::staging_residency_set_for`]), so the
    /// pair is declared resident for exactly the blits that touch it
    /// instead of relying on on-demand residency faults mid-upload.
    fn execute_staged_plan<'s>(
        &mut self,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        plan: &[StagedSubmission],
        mut source_for: impl FnMut(&StagedCopy) -> Result<(&'s [u8], usize, usize, usize), MetalError>,
    ) -> Result<StagedUploadReport, MetalError> {
        let staging_len = plan.iter().map(|s| s.staging_bytes).max().unwrap_or(0);
        let staging = self.staging_buffer_for(staging_len)?;
        // Built (or reused) once per call, after the staging buffer is
        // final for this call, and attached to every submission below.
        let residency_set = if plan.is_empty() {
            None
        } else {
            self.staging_residency_set_for(&staging)?
        };
        let mut copied = 0;
        for submission in plan {
            for copy in &submission.copies {
                let (bytes, row_pitch, src_first_row, src_x_texels) = source_for(copy)?;
                let tight = copy.width * RGBA8_TEXEL_BYTES;
                let src_x = src_x_texels * RGBA8_TEXEL_BYTES;
                for row in 0..copy.rows {
                    let src_start = (src_first_row + row) * row_pitch + src_x;
                    let src = &bytes[src_start..][..tight];
                    let offset = copy.staging_offset + row * tight;
                    // SAFETY: The plan keeps offset + tight within staging_len, the
                    // buffer is Shared and CPU-visible, and the previous submission
                    // has completed, so the GPU no longer reads these bytes.
                    unsafe {
                        let dst = staging.contents().cast::<u8>().as_ptr().add(offset);
                        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, tight);
                    }
                }
                copied += copy.rows * tight;
            }
            autoreleasepool(|_| {
                self.encode_staged(queue, &staging, residency_set.as_deref(), submission)
            })?;
        }
        // Idle again: every submission waited for completion, so no GPU
        // work references the staging buffer, and the next call rewrites
        // every byte its blits read before encoding (see the field doc).
        // `Empty` therefore discards only dead bytes. End and drop the
        // retained residency set first: its outstanding
        // `requestResidency` would pin the emptied buffer (marking it
        // `Empty` while the claim stands cannot purge it), and
        // `staging_residency_set_for` rebuilds the pairing on the next
        // call (the same drop a buffer replacement already performs).
        // Error returns above skip this and leave the buffer
        // `NonVolatile` with the set retained.
        self.drop_staging_residency_set();
        set_staging_buffer_purgeable(&staging, MTLPurgeableState::Empty);
        Ok(StagedUploadReport {
            submissions: plan.len(),
            peak_staging_bytes: staging_len,
            bytes_copied: copied,
        })
    }

    /// The retained staging buffer, grown to at least `needed` bytes if
    /// the retained capacity is smaller. A failed (re)allocation leaves
    /// any previously retained buffer in place.
    fn staging_buffer_for(
        &mut self,
        needed: usize,
    ) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, MetalError> {
        if let Some(buffer) = &self.staging_buffer
            && buffer.length() >= needed
        {
            // Checkout of the retained buffer: undo the `Empty` marking
            // from the last completed call, synchronously, before the
            // caller writes into `contents()`.
            set_staging_buffer_purgeable(buffer, MTLPurgeableState::NonVolatile);
            return Ok(Retained::clone(buffer));
        }
        let device = self.texture.device();
        let buffer = device
            .newBufferWithLength_options(needed, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| MetalError::new("newBufferWithLength", "staging allocation failed"))?;
        // Fresh buffers are `NonVolatile` by default; set it anyway so
        // every buffer handed out here carries the same invariant.
        set_staging_buffer_purgeable(&buffer, MTLPurgeableState::NonVolatile);
        self.staging_buffer = Some(Retained::clone(&buffer));
        // The retained residency set pairs the texture with the *old*
        // staging buffer; drop it so the next staged call rebuilds the
        // pairing against this buffer instead of attaching a stale set.
        // No in-flight command buffer can still use it: this executor
        // waits for every submission before returning.
        self.drop_staging_residency_set();
        Ok(buffer)
    }

    /// End residency on the retained staging set, if any, and drop it.
    /// `endResidency` is explicit rather than relying on the drop to
    /// deallocate the set: a clone can still be live in the caller's
    /// `execute_staged_plan` frame when the field is taken, and the
    /// claim must end before the staging buffer is marked `Empty` or
    /// replaced. Mirrors the `endResidency` in `resources.rs`'
    /// `ArenaState` drop. Safe at both call sites because this
    /// executor waits for every submission before returning, so no
    /// command buffer still references the set.
    fn drop_staging_residency_set(&mut self) {
        if let Some(set) = self.staging_residency_set.take() {
            set.endResidency();
        }
    }

    /// The residency set pairing this texture with `staging`, built on
    /// first use and retained while the staging buffer is checked out;
    /// a completed staged call drops it together with the buffer's
    /// `Empty` marking, so this rebuilds it on the next call. Returns
    /// `None` (the upload
    /// then proceeds exactly as before) when the OS is older than
    /// macOS 15 or the device lacks `newResidencySetWithDescriptor:error:`.
    /// A set created here is committed and residency requested before any
    /// command buffer attaches it, so no submission can reference a
    /// resource the set does not yet hold.
    fn staging_residency_set_for(
        &mut self,
        staging: &ProtocolObject<dyn MTLBuffer>,
    ) -> Result<Option<Retained<ProtocolObject<dyn MTLResidencySet>>>, MetalError> {
        if let Some(set) = &self.staging_residency_set {
            return Ok(Some(Retained::clone(set)));
        }
        let (major_version, ..) = macos_version();
        if !staging_residency_os_supported(major_version) {
            return Ok(None);
        }
        let device = self.texture.device();
        if !device.respondsToSelector(sel!(newResidencySetWithDescriptor:error:)) {
            return Ok(None);
        }
        let set = autoreleasepool(|_| {
            let descriptor = MTLResidencySetDescriptor::new();
            // SAFETY: `initialCapacity` only pre-sizes the set's internal
            // arrays; 2 is exactly the texture + staging buffer pair.
            unsafe {
                descriptor.setInitialCapacity(2);
            }
            let set = device
                .newResidencySetWithDescriptor_error(&descriptor)
                .map_err(|error| {
                    MetalError::new(
                        "newResidencySetWithDescriptor",
                        error.localizedDescription().to_string(),
                    )
                })?;
            // `MTLTexture`/`MTLBuffer` conform to `MTLAllocation`
            // through `MTLResource`; both objects outlive the set
            // (retained on this texture / passed in by the caller).
            let texture_alloc: &ProtocolObject<dyn MTLAllocation> =
                ProtocolObject::from_ref(&*self.texture);
            set.addAllocation(texture_alloc);
            let staging_alloc: &ProtocolObject<dyn MTLAllocation> =
                ProtocolObject::from_ref(staging);
            set.addAllocation(staging_alloc);
            set.commit();
            set.requestResidency();
            Ok::<_, MetalError>(set)
        })?;
        self.staging_residency_set = Some(Retained::clone(&set));
        Ok(Some(set))
    }

    fn encode_staged(
        &self,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        staging: &ProtocolObject<dyn MTLBuffer>,
        residency_set: Option<&ProtocolObject<dyn MTLResidencySet>>,
        submission: &StagedSubmission,
    ) -> Result<(), MetalError> {
        let command = queue
            .commandBuffer()
            .ok_or_else(|| MetalError::new("commandBuffer", "command buffer creation failed"))?;
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| MetalError::new("blitCommandEncoder", "blit encoder creation failed"))?;
        for copy in &submission.copies {
            let pitch = copy.width * RGBA8_TEXEL_BYTES;
            // SAFETY: The plan validated the level, the row range within the mip and
            // the staging range within the buffer. The command buffer retains both
            // resources, and the caller waits for completion before reusing staging.
            unsafe {
                blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    staging,
                    copy.staging_offset,
                    pitch,
                    pitch * copy.rows,
                    MTLSize { width: copy.width, height: copy.rows, depth: 1 },
                    &self.texture,
                    0,
                    copy.level as usize,
                    MTLOrigin { x: copy.x, y: copy.first_row, z: 0 },
                );
            }
        }
        blit.endEncoding();
        // Per-command-buffer residency pairing: attach the pair's set
        // after encoding, immediately before commit, on every blit path
        // that touches the texture+staging pair (never queue-wide, so
        // unrelated work on the caller's queue does not pin it resident).
        if let Some(set) = residency_set {
            if !command.respondsToSelector(sel!(useResidencySet:)) {
                return Err(MetalError::new(
                    MetalError::RESIDENCY_UNAVAILABLE,
                    "MTLCommandBuffer lacks useResidencySet:",
                ));
            }
            command.useResidencySet(set);
        }
        command.commit();
        command.waitUntilCompleted();
        check_completed(&command)
    }

    /// Copy one mip level back into tightly packed RGBA8 bytes through a blit.
    ///
    /// Works for Shared and Private textures and shares no code with the upload
    /// paths, so tests can compare its output with independently built pixels.
    pub fn read_back(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        level: u32,
    ) -> Result<Vec<u8>, MetalError> {
        self.require_rgba8()?;
        let (width, height) = self.desc.mip_extent(level)?;
        let pitch = width * RGBA8_TEXEL_BYTES;
        let len = pitch * height;
        autoreleasepool(|_| {
            let buffer = device
                .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| {
                    MetalError::new("newBufferWithLength", "readback allocation failed")
                })?;
            let command = queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "command buffer creation failed")
            })?;
            let blit = command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new("blitCommandEncoder", "blit encoder creation failed")
            })?;
            // SAFETY: The level is in range, the source region is the whole mip and
            // the destination buffer holds exactly pitch * height bytes.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                    &self.texture,
                    0,
                    level as usize,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize { width, height, depth: 1 },
                    &buffer,
                    0,
                    pitch,
                    len,
                );
            }
            blit.endEncoding();
            command.commit();
            command.waitUntilCompleted();
            check_completed(&command)?;
            // SAFETY: The command buffer completed, so the Shared buffer holds len
            // initialized bytes and the GPU no longer writes it.
            let bytes =
                unsafe { std::slice::from_raw_parts(buffer.contents().cast::<u8>().as_ptr(), len) };
            Ok(bytes.to_vec())
        })
    }

    /// Access the underlying native Metal texture protocol object.
    #[inline]
    pub fn raw(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }

    /// Native pixel format of the underlying texture: RGBA8Unorm for the
    /// classic constructors, R8Unorm for [`Self::upload_r8_sampled`].
    #[inline]
    pub fn pixel_format(&self) -> MTLPixelFormat {
        self.pixel_format
    }

    /// Access the texture descriptor.
    #[inline]
    pub fn desc(&self) -> &Rgba8TextureDesc {
        &self.desc
    }
}

/// Upper bound on the staging bytes one staged upload holds at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagingBudget {
    max_bytes: usize,
}

impl StagingBudget {
    /// A budget of `max_bytes`, which must be a non-zero multiple of the RGBA8
    /// texel size so every staged row starts on a texel boundary.
    pub fn new(max_bytes: usize) -> Result<Self, MetalError> {
        if max_bytes == 0 || !max_bytes.is_multiple_of(RGBA8_TEXEL_BYTES) {
            return Err(MetalError::new(
                "staging budget",
                format!("budget {max_bytes} must be a non-zero multiple of {RGBA8_TEXEL_BYTES}"),
            ));
        }
        Ok(Self { max_bytes })
    }

    /// The largest staging allocation this budget allows.
    #[must_use]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

/// One blit of `rows` rows of `width` texels from the staging buffer,
/// starting at texel (`x`, `first_row`) of `level` in the texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedCopy {
    pub level: u32,
    /// Texel column of the copy's left edge (0 for whole-row copies).
    pub x: usize,
    /// Texel row of the copy's first row in the destination level.
    pub first_row: usize,
    pub rows: usize,
    /// Texels per row (the level's full width for whole-row copies).
    pub width: usize,
    /// Byte offset of the first row in the staging buffer. Rows are packed tightly.
    pub staging_offset: usize,
}

/// The copies that share one staging fill and one command buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSubmission {
    pub copies: Vec<StagedCopy>,
    /// Staging bytes this submission uses, never more than the budget.
    pub staging_bytes: usize,
}

/// What a staged upload did, measured from the executed plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedUploadReport {
    /// Command buffers committed and completed.
    pub submissions: usize,
    /// Most staging bytes this call used at once (the retained staging
    /// buffer's capacity may be larger after reuse; see
    /// [`MetalRgba8Texture::retained_staging_bytes`]).
    pub peak_staging_bytes: usize,
    /// Texel bytes copied into the texture.
    pub bytes_copied: usize,
}

/// Split a full RGBA8 upload into budget-sized submissions of whole rows.
///
/// Every level `0..desc.mips` must appear exactly once, because a Private
/// texture has no defined contents for a level nobody writes. Each mip is
/// checked like [`MetalRgba8Texture::upload_mip`] checks it. The budget must hold
/// at least one row of the widest level. Rows are packed preferring the
/// earliest level whose next row fits the submission's remaining budget, so
/// a leftover smaller than the current level's row is filled with rows of a
/// later, narrower level instead of closing the submission short (each
/// submission is one command buffer and one completion wait when executed).
/// A submission closes only when no remaining level's row fits. Mip levels
/// are disjoint destinations, so interleaving levels inside one submission
/// creates no aliasing hazard, and each level's copies still appear in
/// increasing row order with every row planned exactly once.
pub fn plan_staged_upload(
    desc: &Rgba8TextureDesc,
    mips: &[Rgba8MipLevel<'_>],
    budget: StagingBudget,
) -> Result<Vec<StagedSubmission>, MetalError> {
    let desc = Rgba8TextureDesc::new(desc.width, desc.height, desc.mips)?;
    plan_staged(&desc, mips, budget, true)
}

fn plan_staged(
    desc: &Rgba8TextureDesc,
    mips: &[Rgba8MipLevel<'_>],
    budget: StagingBudget,
    fill_all: bool,
) -> Result<Vec<StagedSubmission>, MetalError> {
    if !fill_all && mips.is_empty() {
        return Err(MetalError::new("staged upload", "no mip levels to update"));
    }
    let mut by_level: Vec<Option<&Rgba8MipLevel<'_>>> = vec![None; desc.mips as usize];
    for mip in mips {
        validate_mip(desc, mip)?;
        let slot = &mut by_level[mip.level as usize];
        if slot.is_some() {
            return Err(MetalError::new(
                "staged upload",
                format!("mip level {} appears more than once", mip.level),
            ));
        }
        *slot = Some(mip);
    }
    // Present levels in level order, with the next unplanned row of each.
    // The upfront pitch check keeps every submission able to take at least
    // one row, so the fill loop below always makes progress.
    let mut work: Vec<(u32, usize, usize, usize)> = Vec::new();
    for (level, mip) in by_level.iter().enumerate() {
        let Some(mip) = mip else {
            if fill_all {
                return Err(MetalError::new(
                    "staged upload",
                    format!("mip level {level} is missing"),
                ));
            }
            continue;
        };
        let pitch = mip.width * RGBA8_TEXEL_BYTES;
        if pitch > budget.max_bytes {
            return Err(MetalError::new(
                "staging budget",
                format!(
                    "budget {} is smaller than one {pitch}-byte row of mip level {level}",
                    budget.max_bytes
                ),
            ));
        }
        work.push((mip.level, mip.width, pitch, mip.height));
    }
    let mut next_row = vec![0usize; work.len()];
    let mut plan = Vec::new();
    while work
        .iter()
        .zip(&next_row)
        .any(|((_, _, _, height), row)| row < height)
    {
        let mut current = StagedSubmission {
            copies: Vec::new(),
            staging_bytes: 0,
        };
        loop {
            let remaining = budget.max_bytes - current.staging_bytes;
            // Earliest level whose next row fits the leftover; later levels
            // have narrower rows, so this fills space a wide level cannot.
            let Some(idx) = work
                .iter()
                .zip(&next_row)
                .position(|((_, _, pitch, height), row)| row < height && *pitch <= remaining)
            else {
                break;
            };
            let (level, width, pitch, height) = work[idx];
            let rows = (remaining / pitch).min(height - next_row[idx]);
            current.copies.push(StagedCopy {
                level,
                x: 0,
                first_row: next_row[idx],
                rows,
                width,
                staging_offset: current.staging_bytes,
            });
            current.staging_bytes += rows * pitch;
            next_row[idx] += rows;
        }
        if current.copies.is_empty() {
            // Unreachable after the pitch check above, but an empty submission
            // must never loop.
            return Err(MetalError::new(
                "staging budget",
                "a row does not fit an empty staging buffer",
            ));
        }
        plan.push(current);
    }
    Ok(plan)
}

/// Split one dirty-region update into budget-sized submissions of whole
/// region rows. Like [`plan_staged_upload`], every check runs before any
/// planning output is returned; the copies carry the region's texel
/// column so the blit destination is the region, not the level origin.
pub fn plan_staged_region(
    desc: &Rgba8TextureDesc,
    region: &Rgba8Region<'_>,
    budget: StagingBudget,
) -> Result<Vec<StagedSubmission>, MetalError> {
    let desc = Rgba8TextureDesc::new(desc.width, desc.height, desc.mips)?;
    let tight_pitch = validate_region(&desc, region)?;
    if tight_pitch > budget.max_bytes {
        return Err(MetalError::new(
            "staging budget",
            format!(
                "budget {} is smaller than one {tight_pitch}-byte row of mip level {}",
                budget.max_bytes, region.level
            ),
        ));
    }
    let mut plan = Vec::new();
    let mut current = StagedSubmission {
        copies: Vec::new(),
        staging_bytes: 0,
    };
    let mut row = 0;
    while row < region.height {
        let fit = (budget.max_bytes - current.staging_bytes) / tight_pitch;
        if fit == 0 {
            if current.copies.is_empty() {
                return Err(MetalError::new(
                    "staging budget",
                    "a row does not fit an empty staging buffer",
                ));
            }
            plan.push(std::mem::replace(
                &mut current,
                StagedSubmission {
                    copies: Vec::new(),
                    staging_bytes: 0,
                },
            ));
            continue;
        }
        let rows = fit.min(region.height - row);
        current.copies.push(StagedCopy {
            level: region.level,
            x: region.x,
            first_row: region.y + row,
            rows,
            width: region.width,
            staging_offset: current.staging_bytes,
        });
        current.staging_bytes += rows * tight_pitch;
        row += rows;
    }
    if !current.copies.is_empty() {
        plan.push(current);
    }
    Ok(plan)
}

fn check_completed(command: &ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError> {
    let status = command.status();
    if status != MTLCommandBufferStatus::Completed {
        let detail = command.error().map_or_else(
            || format!("unexpected command status {status:?}"),
            |error| error.localizedDescription().to_string(),
        );
        return Err(MetalError::new("waitUntilCompleted", detail));
    }
    Ok(())
}

/// Check one mip level against the texture description and return its tight row pitch.
fn validate_mip(desc: &Rgba8TextureDesc, mip: &Rgba8MipLevel<'_>) -> Result<usize, MetalError> {
    let (expected_w, expected_h) = desc.mip_extent(mip.level)?;
    if mip.width != expected_w || mip.height != expected_h {
        return Err(MetalError::new(
            "mip dimensions",
            format!(
                "mip level {} expected {}x{}, got {}x{}",
                mip.level, expected_w, expected_h, mip.width, mip.height
            ),
        ));
    }

    let tight_pitch = mip
        .width
        .checked_mul(RGBA8_TEXEL_BYTES)
        .ok_or_else(|| MetalError::new("row pitch", "row pitch overflow"))?;
    if mip.row_pitch < tight_pitch {
        return Err(MetalError::new(
            "row pitch",
            format!(
                "row pitch {} smaller than tight pitch {}",
                mip.row_pitch, tight_pitch
            ),
        ));
    }

    let min_bytes = mip
        .row_pitch
        .checked_mul(mip.height)
        .ok_or_else(|| MetalError::new("mip bytes", "byte length calculation overflow"))?;
    if mip.bytes.len() < min_bytes {
        return Err(MetalError::new(
            "mip buffer bounds",
            format!(
                "buffer length {} is less than required {}",
                mip.bytes.len(),
                min_bytes
            ),
        ));
    }
    Ok(tight_pitch)
}

/// Check one region against the texture description and return its tight
/// row pitch. The byte requirement follows the region contract: every
/// row except the last supplies a full `row_pitch`, the last row only
/// its tight `width * 4` bytes.
fn validate_region(desc: &Rgba8TextureDesc, region: &Rgba8Region<'_>) -> Result<usize, MetalError> {
    let (mip_w, mip_h) = desc.mip_extent(region.level)?;
    if region.width == 0 || region.height == 0 {
        return Err(MetalError::new(
            "region bounds",
            "region width and height must be non-zero",
        ));
    }
    let right = region
        .x
        .checked_add(region.width)
        .ok_or_else(|| MetalError::new("region bounds", "region extent overflow"))?;
    let bottom = region
        .y
        .checked_add(region.height)
        .ok_or_else(|| MetalError::new("region bounds", "region extent overflow"))?;
    if right > mip_w || bottom > mip_h {
        return Err(MetalError::new(
            "region bounds",
            format!(
                "region {}x{} at ({},{}) exceeds mip level {} extent {}x{}",
                region.width, region.height, region.x, region.y, region.level, mip_w, mip_h,
            ),
        ));
    }
    let tight_pitch = region
        .width
        .checked_mul(RGBA8_TEXEL_BYTES)
        .ok_or_else(|| MetalError::new("row pitch", "row pitch overflow"))?;
    if region.row_pitch < tight_pitch {
        return Err(MetalError::new(
            "row pitch",
            format!(
                "row pitch {} smaller than tight pitch {}",
                region.row_pitch, tight_pitch
            ),
        ));
    }
    let min_bytes = region
        .row_pitch
        .checked_mul(region.height - 1)
        .and_then(|head| head.checked_add(tight_pitch))
        .ok_or_else(|| MetalError::new("region bytes", "byte length calculation overflow"))?;
    if region.bytes.len() < min_bytes {
        return Err(MetalError::new(
            "region buffer bounds",
            format!(
                "buffer length {} is less than required {}",
                region.bytes.len(),
                min_bytes
            ),
        ));
    }
    Ok(tight_pitch)
}

/// Resource binding indices and lifetime conventions for sampling pipelines.
///
/// In the Xenora fixture ABI and translated shader conventions:
/// - Metal textures are bound to `[[texture(slot)]]`.
/// - Metal samplers are bound to `[[sampler(slot)]]`.
///
/// Under future RDNA2-to-Metal shader translation:
/// - An image resource descriptor (`T#`) maps to a `texture2d` binding.
/// - A sampler descriptor (`S#`) maps to a `sampler` binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingSlot {
    pub index: u32,
}

impl BindingSlot {
    pub const fn new(index: u32) -> Self {
        Self { index }
    }
}

/// A validated texture-sampler pair ready for pipeline binding.
///
/// This struct holds strong references to the native Metal texture and sampler,
/// verifying that LOD ranges and explicit mip levels are consistent before
/// submitting draw or compute work.
#[derive(Debug, Clone)]
pub struct BoundSampledTexture {
    texture: MetalRgba8Texture,
    sampler: MetalSampler,
    texture_slot: BindingSlot,
    sampler_slot: BindingSlot,
}

impl BoundSampledTexture {
    /// Bind a texture and sampler together to specified shader slots.
    ///
    /// # Errors
    ///
    /// Returns [`MetalError`] if the sampler's explicit mip or LOD constraints
    /// are out of bounds for the texture's mip chain.
    pub fn bind(
        texture: MetalRgba8Texture,
        sampler: MetalSampler,
        texture_slot: BindingSlot,
        sampler_slot: BindingSlot,
    ) -> Result<Self, MetalError> {
        let meta = TextureMetadata::new(
            texture.desc().width,
            texture.desc().height,
            texture.desc().mips,
        )
        .map_err(|err: SamplerError| MetalError::new("texture metadata", err.to_string()))?;

        sampler
            .desc()
            .validate_against_texture(&meta)
            .map_err(|err: SamplerError| {
                MetalError::new("sampler texture compatibility", err.to_string())
            })?;

        Ok(Self {
            texture,
            sampler,
            texture_slot,
            sampler_slot,
        })
    }

    #[inline]
    pub fn texture(&self) -> &MetalRgba8Texture {
        &self.texture
    }

    #[inline]
    pub fn sampler(&self) -> &MetalSampler {
        &self.sampler
    }

    #[inline]
    pub fn texture_slot(&self) -> BindingSlot {
        self.texture_slot
    }

    #[inline]
    pub fn sampler_slot(&self) -> BindingSlot {
        self.sampler_slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(
        level: u32,
        x: usize,
        width: usize,
        first_row: usize,
        rows: usize,
        staging_offset: usize,
    ) -> StagedCopy {
        StagedCopy {
            level,
            x,
            first_row,
            rows,
            width,
            staging_offset,
        }
    }

    /// Whole-row copy expectation for the full-mip planner (x = 0, the
    /// level's full width).
    fn full_copy(
        desc: &Rgba8TextureDesc,
        level: u32,
        first_row: usize,
        rows: usize,
        staging_offset: usize,
    ) -> StagedCopy {
        let (width, _) = desc.mip_extent(level).unwrap();
        copy(level, 0, width, first_row, rows, staging_offset)
    }

    fn levels<'a>(desc: &Rgba8TextureDesc, bytes: &'a [u8]) -> Vec<Rgba8MipLevel<'a>> {
        (0..desc.mips)
            .map(|level| {
                let (w, h) = desc.mip_extent(level).unwrap();
                Rgba8MipLevel::new_packed(level, w, h, &bytes[..w * h * RGBA8_TEXEL_BYTES])
            })
            .collect()
    }

    fn plan(desc: Rgba8TextureDesc, budget: usize) -> Vec<StagedSubmission> {
        let bytes = vec![0; desc.width * desc.height * RGBA8_TEXEL_BYTES];
        plan_staged_upload(
            &desc,
            &levels(&desc, &bytes),
            StagingBudget::new(budget).unwrap(),
        )
        .unwrap()
    }

    fn error(desc: Rgba8TextureDesc, mips: &[Rgba8MipLevel<'_>], budget: usize) -> String {
        plan_staged_upload(&desc, mips, StagingBudget::new(budget).unwrap())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn sampled_usage_never_declares_shader_write() {
        // The sampled/compute-RW split: sampled-only textures must not pay
        // for ShaderWrite, compute-RW textures must declare both.
        let sampled = sampled_usage();
        assert!(sampled.contains(MTLTextureUsage::ShaderRead));
        assert!(!sampled.contains(MTLTextureUsage::ShaderWrite));
        let rw = compute_rw_usage();
        assert!(rw.contains(MTLTextureUsage::ShaderRead));
        assert!(rw.contains(MTLTextureUsage::ShaderWrite));
    }

    #[test]
    fn cpu_reoptimization_is_consumed_at_most_once() {
        // A texture finished by a sampled upload is GPU-optimized. Four
        // subsequent CPU writes must encode exactly one CPU-access blit:
        // the first consumes the state, the rest see an already
        // CPU-accessible layout. (Measured here as the number of blits the
        // decision requests, not as GPU time.)
        let mut layout = ContentsLayout::GpuOptimized;
        let mut blits = 0;
        for _ in 0..4 {
            let (after, needed) = layout.take_cpu_reoptimization();
            layout = after;
            if needed {
                blits += 1;
            }
        }
        assert_eq!(blits, 1, "only the first CPU write may re-optimize");
        assert_eq!(layout, ContentsLayout::CpuAccessible);
        // A texture that was never GPU-optimized never requests a blit.
        assert_eq!(
            ContentsLayout::CpuAccessible.take_cpu_reoptimization(),
            (ContentsLayout::CpuAccessible, false)
        );
    }

    #[test]
    fn staging_residency_gate_is_macos_15() {
        // `MTLResidencySet` is macOS 15+; the gate is pure so both sides
        // of the boundary are pinned without a GPU.
        assert!(!staging_residency_os_supported(14));
        assert!(staging_residency_os_supported(15));
        assert!(staging_residency_os_supported(26));
    }

    #[test]
    fn budget_must_be_a_non_zero_texel_multiple() {
        assert!(StagingBudget::new(0).is_err());
        assert!(StagingBudget::new(6).is_err());
        assert_eq!(StagingBudget::new(8).unwrap().max_bytes(), 8);
    }

    #[test]
    fn rows_split_into_budget_sized_submissions() {
        // 8 texels × 4 bytes = 32 bytes per row; a 64-byte budget holds two rows.
        let desc = Rgba8TextureDesc::new(8, 4, 1).unwrap();
        let plan = plan(desc, 64);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].copies, [full_copy(&desc, 0, 0, 2, 0)]);
        assert_eq!(plan[1].copies, [full_copy(&desc, 0, 2, 2, 0)]);
        assert!(plan.iter().all(|s| s.staging_bytes == 64));
    }

    #[test]
    fn one_submission_packs_every_level_when_it_fits() {
        // Levels 8×4, 4×2, 2×1: 128 + 32 + 8 = 168 bytes.
        let desc = Rgba8TextureDesc::new(8, 4, 3).unwrap();
        let plan = plan(desc, 168);
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0].copies,
            [
                full_copy(&desc, 0, 0, 4, 0),
                full_copy(&desc, 1, 0, 2, 128),
                full_copy(&desc, 2, 0, 1, 160),
            ]
        );
        assert_eq!(plan[0].staging_bytes, 168);
    }

    #[test]
    fn leftover_is_filled_by_a_narrower_later_level() {
        // A 40-byte budget holds one 32-byte row of level 0 with 8 bytes
        // left over: too small for level 1's 16-byte rows, but exactly one
        // 8-byte row of level 2, which fills the first submission instead
        // of closing it short. The remaining level-0 rows then stand alone
        // and level 1's two rows share the last submission.
        let desc = Rgba8TextureDesc::new(8, 4, 3).unwrap();
        let plan = plan(desc, 40);
        assert_eq!(plan.len(), 5);
        assert_eq!(
            plan[0].copies,
            [full_copy(&desc, 0, 0, 1, 0), full_copy(&desc, 2, 0, 1, 32)]
        );
        assert_eq!(plan[0].staging_bytes, 40);
        for (row, submission) in plan[1..4].iter().enumerate() {
            assert_eq!(submission.copies, [full_copy(&desc, 0, row + 1, 1, 0)]);
            assert_eq!(submission.staging_bytes, 32);
        }
        assert_eq!(plan[4].copies, [full_copy(&desc, 1, 0, 2, 0)]);
        assert_eq!(plan[4].staging_bytes, 32);
    }

    #[test]
    fn lookahead_fill_drops_a_submission() {
        // A 56-byte budget: level 0 rows are 32 bytes, so closing on the
        // first row that does not fit wastes 24 bytes per level-0 row and
        // needs five submissions. Filling each leftover with the narrower
        // level-1 (16-byte) and level-2 (8-byte) rows packs the first
        // submission to the full budget and needs only four.
        let desc = Rgba8TextureDesc::new(8, 4, 3).unwrap();
        let plan = plan(desc, 56);
        assert_eq!(plan.len(), 4);
        assert_eq!(
            plan[0].copies,
            [
                full_copy(&desc, 0, 0, 1, 0),
                full_copy(&desc, 1, 0, 1, 32),
                full_copy(&desc, 2, 0, 1, 48),
            ]
        );
        assert_eq!(plan[0].staging_bytes, 56);
        assert_eq!(
            plan[1].copies,
            [full_copy(&desc, 0, 1, 1, 0), full_copy(&desc, 1, 1, 1, 32)]
        );
        assert_eq!(plan[1].staging_bytes, 48);
        assert_eq!(plan[2].copies, [full_copy(&desc, 0, 2, 1, 0)]);
        assert_eq!(plan[3].copies, [full_copy(&desc, 0, 3, 1, 0)]);
    }

    #[test]
    fn every_row_is_planned_once_within_budget() {
        for (w, h, mips) in [(1, 1, 1), (37, 19, 6), (64, 3, 7), (5, 128, 8)] {
            let desc = Rgba8TextureDesc::new(w, h, mips).unwrap();
            let widest = w * RGBA8_TEXEL_BYTES;
            for budget in [
                widest,
                widest + 4,
                3 * widest,
                w * h * RGBA8_TEXEL_BYTES * 2,
            ] {
                let mut next_row = vec![0; mips as usize];
                for submission in plan(desc, budget) {
                    assert!(submission.staging_bytes <= budget);
                    let mut offset = 0;
                    for c in &submission.copies {
                        let (mw, _) = desc.mip_extent(c.level).unwrap();
                        assert_eq!(c.x, 0);
                        assert_eq!(c.width, mw);
                        assert_eq!(c.first_row, next_row[c.level as usize]);
                        assert_eq!(c.staging_offset, offset);
                        assert!(c.rows > 0);
                        offset += c.rows * mw * RGBA8_TEXEL_BYTES;
                        next_row[c.level as usize] += c.rows;
                    }
                    assert_eq!(offset, submission.staging_bytes);
                }
                for level in 0..mips {
                    assert_eq!(next_row[level as usize], desc.mip_extent(level).unwrap().1);
                }
            }
        }
    }

    #[test]
    fn rejects_partial_and_malformed_uploads_before_planning() {
        let desc = Rgba8TextureDesc::new(8, 4, 2).unwrap();
        let bytes = vec![0; 8 * 4 * RGBA8_TEXEL_BYTES];
        let mips = levels(&desc, &bytes);

        let missing = error(desc, &mips[..1], 1024);
        assert!(missing.contains("mip level 1 is missing"), "{missing}");

        let duplicate = error(desc, &[mips[0], mips[1], mips[1]], 1024);
        assert!(duplicate.contains("more than once"), "{duplicate}");

        let out_of_range = Rgba8MipLevel::new_packed(2, 2, 1, &bytes[..8]);
        let range = error(desc, &[mips[0], mips[1], out_of_range], 1024);
        assert!(range.contains("out of bounds"), "{range}");

        let wrong_size = Rgba8MipLevel::new_packed(1, 4, 1, &bytes[..16]);
        assert!(error(desc, &[mips[0], wrong_size], 1024).contains("expected 4x2"));

        let mut short_pitch = mips[0];
        short_pitch.row_pitch = 28;
        assert!(error(desc, &[short_pitch, mips[1]], 1024).contains("row pitch"));

        let short_bytes = Rgba8MipLevel::new_packed(0, 8, 4, &bytes[..127]);
        assert!(error(desc, &[short_bytes, mips[1]], 1024).contains("buffer length"));

        let small = error(desc, &mips, 28);
        assert!(small.contains("smaller than one 32-byte row"), "{small}");
    }

    #[test]
    fn region_validation_accepts_interior_and_edge_rectangles() {
        let desc = Rgba8TextureDesc::new(8, 4, 2).unwrap();
        // Interior 3x2 at (2,1): tight pitch 12, needs 12 + 12 bytes when
        // packed, or pitch*(h-1)+tight with a padded pitch.
        let packed = vec![0u8; 24];
        let region = Rgba8Region::new_packed(0, 2, 1, 3, 2, &packed);
        assert_eq!(validate_region(&desc, &region).unwrap(), 12);
        // Right/bottom-edge flush rectangle on level 1 (4x2).
        let edge = Rgba8Region::new_packed(1, 1, 1, 3, 1, &packed[..12]);
        assert_eq!(validate_region(&desc, &edge).unwrap(), 12);
        // Padded pitch: last row may end at the tight width.
        let mut padded = Rgba8Region::new_packed(0, 0, 0, 2, 2, &packed);
        padded.row_pitch = 16;
        assert_eq!(validate_region(&desc, &padded).unwrap(), 8);
    }

    #[test]
    fn region_validation_rejects_out_of_bounds_and_short_buffers() {
        let desc = Rgba8TextureDesc::new(8, 4, 2).unwrap();
        let bytes = vec![0u8; 256];
        let cases: Vec<(Rgba8Region<'_>, &str)> = vec![
            (
                Rgba8Region::new_packed(2, 0, 0, 1, 1, &bytes[..4]),
                "out of bounds",
            ),
            (Rgba8Region::new_packed(0, 0, 0, 0, 1, &bytes), "non-zero"),
            (Rgba8Region::new_packed(0, 0, 0, 1, 0, &bytes), "non-zero"),
            (
                Rgba8Region::new_packed(0, 6, 0, 3, 1, &bytes),
                "exceeds mip level 0 extent",
            ),
            (
                Rgba8Region::new_packed(0, 0, 3, 1, 2, &bytes),
                "exceeds mip level 0 extent",
            ),
            (
                Rgba8Region {
                    row_pitch: 8,
                    ..Rgba8Region::new_packed(0, 0, 0, 3, 1, &bytes)
                },
                "row pitch",
            ),
            (
                Rgba8Region::new_packed(0, 0, 0, 3, 2, &bytes[..23]),
                "less than required 24",
            ),
        ];
        for (region, needle) in cases {
            let error = validate_region(&desc, &region).unwrap_err().to_string();
            assert!(error.contains(needle), "{error} (wanted {needle})");
        }
    }

    #[test]
    fn region_plan_splits_rows_and_carries_texel_column() {
        // Region 3 wide (12-byte rows) x 3 tall at (2, 1) of level 0;
        // a 24-byte budget holds two rows per submission.
        let desc = Rgba8TextureDesc::new(8, 4, 1).unwrap();
        let bytes = vec![0u8; 36];
        let region = Rgba8Region::new_packed(0, 2, 1, 3, 3, &bytes);
        let plan = plan_staged_region(&desc, &region, StagingBudget::new(24).unwrap()).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].copies, [copy(0, 2, 3, 1, 2, 0)]);
        assert_eq!(plan[0].staging_bytes, 24);
        assert_eq!(plan[1].copies, [copy(0, 2, 3, 3, 1, 0)]);
        assert_eq!(plan[1].staging_bytes, 12);
        // A budget smaller than one region row is rejected up front.
        let error = plan_staged_region(&desc, &region, StagingBudget::new(8).unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("smaller than one 12-byte row"), "{error}");
    }
}
