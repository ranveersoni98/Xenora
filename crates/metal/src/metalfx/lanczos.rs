// SPDX-License-Identifier: GPL-3.0-or-later

//! The Lanczos resample stage used for downscales and for upscales when
//! the spatial scaler is unavailable.

use std::collections::HashSet;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, Message};
use objc2_metal::{
    MTLCommandBuffer, MTLDevice, MTLResource, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage,
};
use objc2_metal_performance_shaders::{MPSImageEdgeMode, MPSImageLanczosScale};

use super::*;

/// Reusable Lanczos downscale stage beside the spatial stage: one
/// `MPSImageLanczosScale` per device (the kernel is
/// extent-independent; with a null scale transform it rescales the
/// source to fit the destination exactly) plus one private RGBA8
/// intermediate, recreated only when the output configuration
/// changes. A same-shape spatial intermediate may be reused instead
/// of allocating (see [`lanczos_intermediate_reusable`]).
///
/// Not thread-safe; the presenter uses it from its single encode
/// thread. Every failure logs once per reason and falls back to the
/// conventional quad. Counters: `fallback_frames` advances once per
/// routed frame that fails to encode (`ensure` returning `None` or
/// `encode` returning `false` — the presenter calls at most one
/// failing path per frame), `encoded_frames` per encoded pass, and
/// `kernel_creations` per `MPSImageLanczosScale` created.
pub struct MetalFxLanczosStage {
    pub(super) config: Option<MetalFxLanczosConfig>,
    kernel: Option<Retained<MPSImageLanczosScale>>,
    kernel_device: Option<Retained<ProtocolObject<dyn MTLDevice>>>,
    intermediate: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    failed_config: Option<MetalFxLanczosConfig>,
    logged_reasons: HashSet<&'static str>,
    kernel_creations: u64,
    encoded_frames: u64,
    fallback_frames: u64,
}

impl Default for MetalFxLanczosStage {
    fn default() -> Self {
        Self::new()
    }
}

impl MetalFxLanczosStage {
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: None,
            kernel: None,
            kernel_device: None,
            intermediate: None,
            failed_config: None,
            logged_reasons: HashSet::new(),
            kernel_creations: 0,
            encoded_frames: 0,
            fallback_frames: 0,
        }
    }

    /// The configuration of the live intermediate, if one is active.
    #[must_use]
    pub const fn config(&self) -> Option<MetalFxLanczosConfig> {
        self.config
    }

    /// `MPSImageLanczosScale` kernels created (one per device).
    #[must_use]
    pub const fn kernel_creations(&self) -> u64 {
        self.kernel_creations
    }

    /// Frames whose Lanczos pass encoded successfully.
    #[must_use]
    pub const fn encoded_frames(&self) -> u64 {
        self.encoded_frames
    }

    /// Routed frames that fell back to conventional scaling.
    #[must_use]
    pub const fn fallback_frames(&self) -> u64 {
        self.fallback_frames
    }

    fn log_fallback_once(&mut self, reason: &'static str, detail: String) {
        if self.logged_reasons.insert(reason) {
            eprintln!(
                "[metalfx] lanczos scaling falling back to conventional scaling ({reason}): {detail}"
            );
        }
    }

    /// Record a failed configuration. The device kernel (extent
    /// independent) is kept; the stale intermediate is dropped.
    pub(super) fn fail(
        &mut self,
        config: MetalFxLanczosConfig,
        reason: &'static str,
        detail: String,
    ) {
        self.fallback_frames += 1;
        self.config = None;
        self.intermediate = None;
        self.failed_config = Some(config);
        self.log_fallback_once(reason, detail);
    }

    /// Create or reuse the kernel and private intermediate for
    /// `config`. Returns `None` (with a one-time log) when the
    /// configuration is unusable or allocation fails; the caller then
    /// uses the conventional path for this frame.
    pub fn ensure(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxLanczosConfig,
        reusable_intermediate: Option<&Retained<ProtocolObject<dyn MTLTexture>>>,
    ) -> Option<MetalFxLanczosPrepared> {
        if let Some(rejection) = metalfx_lanczos_config_rejection(&config) {
            let detail = format!(
                "lanczos scaling refused for {}x{} -> {}x{}",
                config.input_width, config.input_height, config.output_width, config.output_height,
            );
            self.fail(config, rejection, detail);
            return None;
        }
        if !spatial_supported_input_format(config.input_format) {
            let detail = format!(
                "lanczos input format {:?} is not a supported 8-bit present format",
                config.input_format
            );
            self.fail(config, "input-format", detail);
            return None;
        }
        // A cache hit must also be for this device: the kernel and the
        // intermediate were created on the device that configured them,
        // and encoding another device's texture into this device's
        // command buffer would be invalid. A device change falls
        // through to recreation below.
        let same_config = self.config == Some(config)
            && self
                .kernel_device
                .as_ref()
                .is_some_and(|d| std::ptr::eq(&**d, device));
        if same_config
            && let (Some(_kernel), Some(intermediate)) = (&self.kernel, &self.intermediate)
        {
            apply_metalfx_present_thread_qos();
            return Some(MetalFxLanczosPrepared {
                required_usage: MTLTextureUsage::ShaderRead,
                output_texture: intermediate.clone(),
            });
        }
        if self.failed_config == Some(config) {
            self.fallback_frames += 1;
            return None;
        }
        // Configuration changed (or first use): the intermediate is
        // extent-bound, so drop it before recreating. The kernel is
        // reused across configurations on the same device.
        self.config = None;
        self.intermediate = None;

        let kernel = match &self.kernel {
            Some(kernel)
                if self
                    .kernel_device
                    .as_ref()
                    .is_some_and(|d| std::ptr::eq(&**d, device)) =>
            {
                kernel.clone()
            }
            _ => {
                // SAFETY: `device` is the presenter's live Metal
                // device; the kernel retains what it needs of it.
                let kernel = unsafe {
                    MPSImageLanczosScale::initWithDevice(MPSImageLanczosScale::alloc(), device)
                };
                // Match the presentation sampler at image boundaries. Zero padding
                // mixes transparent black into opaque edge texels during scaling.
                // SAFETY: configure this new kernel before sharing or encoding it.
                unsafe { kernel.setEdgeMode(MPSImageEdgeMode::Clamp) };
                self.kernel_creations += 1;
                self.kernel = Some(kernel.clone());
                self.kernel_device = Some(Message::retain(device));
                kernel
            }
        };
        let _ = &kernel;

        // A reused intermediate must also belong to this device; a
        // texture from another device cannot be the destination of
        // this device's MPS encode.
        let reusable_ok = reusable_intermediate.is_some_and(|texture| {
            std::ptr::eq(&*texture.device(), device)
                && lanczos_intermediate_reusable(
                    texture.width(),
                    texture.height(),
                    texture.pixelFormat(),
                    texture.storageMode(),
                    texture.usage(),
                    config.output_width,
                    config.output_height,
                    config.output_format,
                )
        });
        let intermediate = match reusable_intermediate {
            Some(texture) if reusable_ok => texture.clone(),
            _ => {
                // SAFETY: extents were validated above and RGBA8Unorm
                // is valid on all Apple GPUs; the descriptor is fully
                // initialized before allocation.
                let descriptor = unsafe {
                    MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                        config.output_format,
                        config.output_width,
                        config.output_height,
                        false,
                    )
                };
                descriptor.setStorageMode(MTLStorageMode::Private);
                descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
                let Some(texture) = device.newTextureWithDescriptor(&descriptor) else {
                    self.fail(
                        config,
                        "output-allocation-failed",
                        format!(
                            "private RGBA8 intermediate allocation failed for {}x{}",
                            config.output_width, config.output_height
                        ),
                    );
                    return None;
                };
                eprintln!(
                    "[metalfx] lanczos scaling active ({}x{} {:?} -> {}x{} {:?}, private intermediate)",
                    config.input_width,
                    config.input_height,
                    config.input_format,
                    config.output_width,
                    config.output_height,
                    config.output_format,
                );
                texture
            }
        };
        self.config = Some(config);
        self.intermediate = Some(intermediate.clone());
        self.failed_config = None;
        apply_metalfx_present_thread_qos();
        Some(MetalFxLanczosPrepared {
            required_usage: MTLTextureUsage::ShaderRead,
            output_texture: intermediate,
        })
    }

    /// Encode one Lanczos resample of `color_texture` into
    /// `command_buffer`. The caller must invoke this after the source
    /// upload and with no encoder open on the buffer. Returns `false`
    /// (logging once per reason, counting a fallback frame) when the
    /// stage is inactive or the source does not match the
    /// configuration, so the caller samples the source directly.
    pub fn encode(
        &mut self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        color_texture: &ProtocolObject<dyn MTLTexture>,
    ) -> bool {
        let Some(config) = self.config else {
            self.fallback_frames += 1;
            return false;
        };
        if self.kernel.is_none() || self.intermediate.is_none() {
            self.fallback_frames += 1;
            return false;
        }
        if color_texture.width() != config.input_width
            || color_texture.height() != config.input_height
        {
            let detail = format!(
                "source texture is {}x{} format {:?}, expected {}x{} {:?}",
                color_texture.width(),
                color_texture.height(),
                color_texture.pixelFormat(),
                config.input_width,
                config.input_height,
                config.input_format,
            );
            self.fallback_frames += 1;
            self.log_fallback_once("input-mismatch", detail);
            return false;
        }
        // The configuration's input format is the presenter's initial
        // guess; the texture in hand is authoritative. Only the same
        // supported 8-bit formats the spatial stage admits encode
        // here; everything else keeps the conventional fallback.
        if color_texture.pixelFormat() != config.input_format
            && !spatial_supported_input_format(color_texture.pixelFormat())
        {
            let detail = format!(
                "source texture format {:?} is not a supported lanczos input format ({}x{} {:?} kernel)",
                color_texture.pixelFormat(),
                config.input_width,
                config.input_height,
                config.input_format,
            );
            self.fallback_frames += 1;
            self.log_fallback_once("input-format", detail);
            return false;
        }
        if !color_texture.usage().contains(MTLTextureUsage::ShaderRead) {
            let detail = format!(
                "source texture usage {:?} lacks required {:?}",
                color_texture.usage(),
                MTLTextureUsage::ShaderRead
            );
            self.fallback_frames += 1;
            self.log_fallback_once("input-usage", detail);
            return false;
        }
        let (Some(kernel), Some(intermediate)) = (&self.kernel, &self.intermediate) else {
            self.fallback_frames += 1;
            return false;
        };
        // SAFETY: the caller uploaded `color_texture` into this command
        // buffer's timeline and no encoder is open; both textures
        // outlive the encode (the presenter retains them).
        // `intermediate` is this stage's private RGBA8 texture at the
        // destination extent; the kernel's null scale transform
        // rescales the source to fit it exactly.
        unsafe {
            kernel.encodeToCommandBuffer_sourceTexture_destinationTexture(
                command_buffer,
                color_texture,
                intermediate,
            );
        }
        self.encoded_frames += 1;
        true
    }
}
