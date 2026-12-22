// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU-side policy for `MTLTextureCompressionType` on Xenora's Metal textures.
//!
//! # Verdict
//!
//! `MTLTextureCompressionType` is relevant to Xenora but currently unused: no
//! Xenora texture descriptor sets `compressionType`, so every texture takes
//! Metal's default, `MTLTextureCompressionTypeLossless`
//! (`MTLTexture.h:246`, macOS 27.2 SDK). This module implements the
//! CPU-testable part, a policy that picks a compression type from texture
//! usage, shape, storage mode and device capability, validates the choice and
//! explains it. Actually applying it to a descriptor needs a GPU run and is
//! only planned below.
//!
//! The facts encoded here come from the SDK header and Apple's reference, not
//! from a device measurement:
//!
//! - `MTLTextureCompressionTypeLossless = 0` and
//!   `MTLTextureCompressionTypeLossy = 1` (`MTLTexture.h:107-111`,
//!   macOS 12.5+, iOS 15+).
//! - `MTLTextureDescriptor.compressionType` is read-write
//!   (`MTLTexture.h:246`); `MTLTexture.compressionType` is its read-only
//!   result (`MTLTexture.h:492`).
//! - Lossy compression requires `storageMode == MTLStorageModePrivate` and
//!   `allowGPUOptimizedContents == YES`, and cannot be combined with
//!   `MTLTextureUsagePixelFormatView`, `MTLTextureUsageShaderWrite`,
//!   `MTLTextureUsageShaderAtomic`, `MTLTextureType1D(Array)` or
//!   `MTLTextureTypeTextureBuffer` (`MTLTexture.h:242`).
//! - Not every pixel format supports lossy compression; the header requires
//!   checking the device's GPU family for the requested format
//!   (`MTLTexture.h:243`). Metal exposes no boolean property for this, so the
//!   caller passes [`PixelFormatLossySupport::Unknown`] unless it has
//!   established support, and unknown never selects lossy. This is unrelated
//!   to `supportsBCTextureCompression` (`MTLDevice.h:602`), which is about
//!   block-compressed pixel formats.
//! - Setting `allowGPUOptimizedContents` to `NO` opts out of both lossless and
//!   lossy compression and keeps CPU readback predictable
//!   (`MTLTexture.h:244`). The enum still has a value in that case, but the
//!   texture gets no compression benefit; the policy reports lossless.
//!
//! Reference: <https://developer.apple.com/documentation/metal/mtltexturecompressiontype>
//!
//! # Where Xenora creates textures
//!
//! - `crates/metal/src/texture_pipeline.rs:302`
//!   (`allocate_with_storage_format`) sets storage mode, usage and
//!   `allowGPUOptimizedContents` (`:331`, `:333`, `:338`) before
//!   `newTextureWithDescriptor` (`:340`). This is the main insertion point.
//! - `crates/metal/src/resources.rs:1042` sets the storage mode of heap-backed
//!   textures; a descriptor-level policy call belongs next to it.
//! - Existing Private textures include `crates/metal/src/compute.rs:1960`,
//!   `crates/metal/src/resources.rs:2763`, `crates/metal/src/frame.rs:1250`,
//!   `crates/metal/src/metalfx.rs:1309` and `crates/metal/src/temporal.rs:36`.
//!   Several are shader-write or read back to the CPU, which the policy
//!   rejects for lossy compression.
//! - `crates/metal/src/render.rs:584` and `crates/metal/src/graphics_pass.rs:501`
//!   already set `allowGPUOptimizedContents(false)`, so the policy returns
//!   lossless there.
//!
//! # Runtime integration plan (not implemented here)
//!
//! 1. Query the device once: whether the OS is macOS 12.5+ (the
//!    `compressionType` selector exists) and whether lossy compression is
//!    supported for each pixel format in use (GPU family), else `Unknown`.
//! 2. In `allocate_with_storage_format`, build a [`CompressionRequest`] from
//!    the arguments already passed there plus the intended CPU access, call
//!    [`choose_texture_compression`], and, when the selector is available,
//!    call `descriptor.setCompressionType(MTLTextureCompressionType(
//!    choice.compression.raw_value()))` before `newTextureWithDescriptor`.
//! 3. After allocation, a GPU test can read `MTLTexture.compressionType` back
//!    and compare it with the choice. That check is not run here.

/// Compression type of a texture's contents, mirroring
/// `MTLTextureCompressionType`.
///
/// [`Self::raw_value`] returns the SDK's raw values, so a runtime can build
/// `objc2_metal::MTLTextureCompressionType` from it directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextureCompressionType {
    /// No precision loss; may still reduce bandwidth for correlated data.
    Lossless,
    /// Reduced bandwidth and storage at the cost of precision.
    Lossy,
}

impl TextureCompressionType {
    /// Raw `NSInteger` value of this case in `MTLTextureCompressionType`
    /// (`MTLTexture.h:109-110`).
    #[must_use]
    pub const fn raw_value(self) -> isize {
        match self {
            Self::Lossless => 0,
            Self::Lossy => 1,
        }
    }
}

/// Storage mode of the texture being classified, mirroring `MTLStorageMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageMode {
    Shared,
    Private,
    Managed,
    Memoryless,
}

/// Texture shape classes that matter to compression, mirroring the
/// `MTLTextureType` cases named by the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextureShape {
    Texture2D,
    TextureCube,
    Texture1D,
    Texture1DArray,
    TextureBuffer,
    Other,
}

/// The usage flags `MTLTextureUsage` defines, as booleans.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TextureUsage {
    pub shader_read: bool,
    pub shader_write: bool,
    pub render_target: bool,
    pub pixel_format_view: bool,
    pub shader_atomic: bool,
}

/// Everything about a texture that affects the compression choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompressionRequest {
    pub storage: StorageMode,
    pub usage: TextureUsage,
    pub shape: TextureShape,
    /// The value passed to `setAllowGPUOptimizedContents`.
    pub allow_gpu_optimized_contents: bool,
    /// Whether the CPU reads this texture's contents back. Lossy compression
    /// makes CPU access slower, so such a texture keeps lossless.
    pub cpu_readback: bool,
}

/// Whether the device's GPU family supports lossy compression for the
/// requested pixel format. Metal has no direct query, so callers that have
/// not established support must pass [`Self::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormatLossySupport {
    Supported,
    Unsupported,
    Unknown,
}

/// Device-level facts the policy validates against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceCompressionCapabilities {
    /// Whether the runtime is macOS 12.5+ (or iOS 15+), where
    /// `MTLTextureCompressionType` exists.
    pub compression_type_available: bool,
    pub lossy_pixel_format: PixelFormatLossySupport,
}

/// Why the policy chose the compression type it returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompressionReason {
    /// Every lossy precondition holds and the format is known supported.
    LossyEligible,
    /// The runtime predates `MTLTextureCompressionType`; only the default
    /// lossless behavior exists.
    ApiUnavailable,
    /// `allowGPUOptimizedContents` is `NO`, opting out of both kinds.
    GpuOptimizationDisabled,
    /// The CPU reads the texture back, which lossy compression would slow.
    CpuReadback,
    /// Lossy compression requires Private storage.
    StorageNotPrivate,
    /// Shader writes, atomics or pixel-format views exclude lossy.
    IncompatibleUsage,
    /// 1D, 1D-array and texture-buffer shapes exclude lossy.
    IncompatibleShape,
    /// The device does not support lossy compression for this pixel format.
    PixelFormatUnsupported,
    /// Lossy support for this pixel format was not established.
    PixelFormatUnknown,
}

impl CompressionReason {
    /// Human-readable explanation of the choice.
    #[must_use]
    pub const fn explanation(self) -> &'static str {
        match self {
            Self::LossyEligible => {
                "Private storage, GPU-optimized contents, no write/view/atomic usage, a \
                 supported shape and a pixel format the device can compress lossily"
            }
            Self::ApiUnavailable => {
                "MTLTextureCompressionType requires macOS 12.5; the default lossless layout applies"
            }
            Self::GpuOptimizationDisabled => {
                "allowGPUOptimizedContents is NO, which opts out of lossless and lossy compression"
            }
            Self::CpuReadback => {
                "the texture is read back by the CPU, where a compressed layout costs decompression"
            }
            Self::StorageNotPrivate => "lossy compression requires MTLStorageModePrivate",
            Self::IncompatibleUsage => {
                "shader writes, shader atomics and pixel-format views exclude lossy compression"
            }
            Self::IncompatibleShape => {
                "1D, 1D-array and texture-buffer shapes exclude lossy compression"
            }
            Self::PixelFormatUnsupported => {
                "the device's GPU family does not support lossy compression for this pixel format"
            }
            Self::PixelFormatUnknown => {
                "lossy support for this pixel format was not established, so it is not assumed"
            }
        }
    }
}

/// The compression type to configure and the reason for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompressionChoice {
    pub compression: TextureCompressionType,
    pub reason: CompressionReason,
}

impl CompressionChoice {
    #[must_use]
    pub const fn is_lossy(self) -> bool {
        matches!(self.compression, TextureCompressionType::Lossy)
    }
}

/// Choose the compression type for one texture.
///
/// Lossy is chosen exactly when the device exposes the API, the pixel format
/// is known to support lossy compression, GPU-optimized contents are allowed,
/// the CPU does not read the texture back, storage is Private, the usage has
/// no shader write, shader atomic or pixel-format view, and the shape is not
/// 1D, 1D-array or texture buffer. Otherwise the choice is lossless.
///
/// When several blockers apply, the reason is the first in this order: API
/// availability, GPU-optimization opt-out, CPU readback, storage mode, usage,
/// shape, pixel-format support. Each is independently sufficient, and the
/// order reports the most actionable one first.
#[must_use]
pub fn choose_texture_compression(
    request: CompressionRequest,
    capabilities: DeviceCompressionCapabilities,
) -> CompressionChoice {
    let lossless = |reason| CompressionChoice {
        compression: TextureCompressionType::Lossless,
        reason,
    };

    if !capabilities.compression_type_available {
        return lossless(CompressionReason::ApiUnavailable);
    }
    if !request.allow_gpu_optimized_contents {
        return lossless(CompressionReason::GpuOptimizationDisabled);
    }
    if request.cpu_readback {
        return lossless(CompressionReason::CpuReadback);
    }
    if request.storage != StorageMode::Private {
        return lossless(CompressionReason::StorageNotPrivate);
    }
    if request.usage.shader_write || request.usage.shader_atomic || request.usage.pixel_format_view
    {
        return lossless(CompressionReason::IncompatibleUsage);
    }
    if matches!(
        request.shape,
        TextureShape::Texture1D | TextureShape::Texture1DArray | TextureShape::TextureBuffer
    ) {
        return lossless(CompressionReason::IncompatibleShape);
    }
    match capabilities.lossy_pixel_format {
        PixelFormatLossySupport::Supported => CompressionChoice {
            compression: TextureCompressionType::Lossy,
            reason: CompressionReason::LossyEligible,
        },
        PixelFormatLossySupport::Unsupported => lossless(CompressionReason::PixelFormatUnsupported),
        PixelFormatLossySupport::Unknown => lossless(CompressionReason::PixelFormatUnknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supported_capabilities() -> DeviceCompressionCapabilities {
        DeviceCompressionCapabilities {
            compression_type_available: true,
            lossy_pixel_format: PixelFormatLossySupport::Supported,
        }
    }

    /// A texture that satisfies every lossy precondition.
    fn eligible_request() -> CompressionRequest {
        CompressionRequest {
            storage: StorageMode::Private,
            usage: TextureUsage {
                shader_read: true,
                render_target: true,
                ..TextureUsage::default()
            },
            shape: TextureShape::Texture2D,
            allow_gpu_optimized_contents: true,
            cpu_readback: false,
        }
    }

    #[test]
    fn raw_values_match_the_sdk_enum() {
        assert_eq!(TextureCompressionType::Lossless.raw_value(), 0);
        assert_eq!(TextureCompressionType::Lossy.raw_value(), 1);
    }

    /// One request mutation that blocks lossy compression, and its reason.
    type BlockerCase = (fn(&mut CompressionRequest), CompressionReason);

    #[test]
    fn each_blocker_reports_its_own_reason() {
        let cases: &[BlockerCase] = &[
            (
                |r| r.allow_gpu_optimized_contents = false,
                CompressionReason::GpuOptimizationDisabled,
            ),
            (|r| r.cpu_readback = true, CompressionReason::CpuReadback),
            (
                |r| r.storage = StorageMode::Shared,
                CompressionReason::StorageNotPrivate,
            ),
            (
                |r| r.storage = StorageMode::Memoryless,
                CompressionReason::StorageNotPrivate,
            ),
            (
                |r| r.usage.shader_write = true,
                CompressionReason::IncompatibleUsage,
            ),
            (
                |r| r.usage.shader_atomic = true,
                CompressionReason::IncompatibleUsage,
            ),
            (
                |r| r.usage.pixel_format_view = true,
                CompressionReason::IncompatibleUsage,
            ),
            (
                |r| r.shape = TextureShape::Texture1D,
                CompressionReason::IncompatibleShape,
            ),
            (
                |r| r.shape = TextureShape::Texture1DArray,
                CompressionReason::IncompatibleShape,
            ),
            (
                |r| r.shape = TextureShape::TextureBuffer,
                CompressionReason::IncompatibleShape,
            ),
        ];
        for (mutate, expected) in cases {
            let mut request = eligible_request();
            mutate(&mut request);
            let choice = choose_texture_compression(request, supported_capabilities());
            assert_eq!(
                choice.compression,
                TextureCompressionType::Lossless,
                "{expected:?}"
            );
            assert_eq!(choice.reason, *expected);
        }
    }

    #[test]
    fn pixel_format_support_is_required() {
        let request = eligible_request();
        for (support, expected) in [
            (
                PixelFormatLossySupport::Unsupported,
                CompressionReason::PixelFormatUnsupported,
            ),
            (
                PixelFormatLossySupport::Unknown,
                CompressionReason::PixelFormatUnknown,
            ),
        ] {
            let choice = choose_texture_compression(
                request,
                DeviceCompressionCapabilities {
                    compression_type_available: true,
                    lossy_pixel_format: support,
                },
            );
            assert_eq!(choice.compression, TextureCompressionType::Lossless);
            assert_eq!(choice.reason, expected);
        }
    }

    #[test]
    fn api_unavailability_wins_over_every_other_blocker() {
        let request = CompressionRequest {
            storage: StorageMode::Shared,
            usage: TextureUsage {
                shader_write: true,
                ..TextureUsage::default()
            },
            shape: TextureShape::Texture1D,
            allow_gpu_optimized_contents: false,
            cpu_readback: true,
        };
        let choice = choose_texture_compression(
            request,
            DeviceCompressionCapabilities {
                compression_type_available: false,
                lossy_pixel_format: PixelFormatLossySupport::Unsupported,
            },
        );
        assert_eq!(choice.compression, TextureCompressionType::Lossless);
        assert_eq!(choice.reason, CompressionReason::ApiUnavailable);
    }

    #[test]
    fn eligible_texture_chooses_lossy() {
        let choice = choose_texture_compression(eligible_request(), supported_capabilities());
        assert_eq!(choice.compression, TextureCompressionType::Lossy);
        assert_eq!(choice.reason, CompressionReason::LossyEligible);
        assert!(choice.is_lossy());
        assert!(!choice.reason.explanation().is_empty());
    }

    /// The policy must be lossy exactly when the header's preconditions all
    /// hold. The expected predicate is written from the documented rules,
    /// independently of the policy's control flow.
    #[test]
    fn lossy_exactly_when_all_preconditions_hold() {
        let storages = [
            StorageMode::Shared,
            StorageMode::Private,
            StorageMode::Managed,
            StorageMode::Memoryless,
        ];
        let shapes = [
            TextureShape::Texture2D,
            TextureShape::TextureCube,
            TextureShape::Texture1D,
            TextureShape::Texture1DArray,
            TextureShape::TextureBuffer,
            TextureShape::Other,
        ];
        let formats = [
            PixelFormatLossySupport::Supported,
            PixelFormatLossySupport::Unsupported,
            PixelFormatLossySupport::Unknown,
        ];
        let mut checked = 0usize;
        for usage_bits in 0u8..32 {
            let usage = TextureUsage {
                shader_read: usage_bits & 1 != 0,
                shader_write: usage_bits & 2 != 0,
                render_target: usage_bits & 4 != 0,
                pixel_format_view: usage_bits & 8 != 0,
                shader_atomic: usage_bits & 16 != 0,
            };
            for storage in storages {
                for shape in shapes {
                    for allow in [true, false] {
                        for readback in [true, false] {
                            for format in formats {
                                for api in [true, false] {
                                    let request = CompressionRequest {
                                        storage,
                                        usage,
                                        shape,
                                        allow_gpu_optimized_contents: allow,
                                        cpu_readback: readback,
                                    };
                                    let capabilities = DeviceCompressionCapabilities {
                                        compression_type_available: api,
                                        lossy_pixel_format: format,
                                    };
                                    let expected = api
                                        && format == PixelFormatLossySupport::Supported
                                        && allow
                                        && !readback
                                        && storage == StorageMode::Private
                                        && !usage.shader_write
                                        && !usage.shader_atomic
                                        && !usage.pixel_format_view
                                        && !matches!(
                                            shape,
                                            TextureShape::Texture1D
                                                | TextureShape::Texture1DArray
                                                | TextureShape::TextureBuffer
                                        );
                                    let choice = choose_texture_compression(request, capabilities);
                                    assert_eq!(
                                        choice.is_lossy(),
                                        expected,
                                        "{request:?} {capabilities:?} -> {choice:?}"
                                    );
                                    assert_eq!(
                                        choice.reason == CompressionReason::LossyEligible,
                                        expected,
                                        "{request:?} {capabilities:?} -> {choice:?}"
                                    );
                                    checked += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 32 * 4 * 6 * 2 * 2 * 3 * 2);
    }
}
