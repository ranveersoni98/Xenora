// SPDX-License-Identifier: GPL-3.0-or-later

//! Capability-gated dynamic MetalFX spatial-scaler wrapper.
//!
//! Xenora deliberately does not link or add a Cargo dependency for MetalFX.
//! The framework is loaded through `NSBundle` on demand and every selector is
//! invoked through the Objective-C runtime after class/device capability
//! checks. Unsupported systems receive explicit capability errors instead of a
//! silent bilinear fallback.

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2_foundation::{NSBundle, NSInteger, NSString};
use objc2_metal::{
    MTLCommandBuffer, MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage,
};

use crate::compute::MetalError;
use crate::presentation::PRESENT_PIXEL_FORMAT;

const METALFX_FRAMEWORK_PATH: &str = "/System/Library/Frameworks/MetalFX.framework";
const MAX_METALFX_DIMENSION: usize = 16_384;

/// Color-processing modes published by `MTLFXSpatialScalerColorProcessingMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetalFxColorProcessingMode {
    Perceptual,
    Linear,
    Hdr,
}

impl MetalFxColorProcessingMode {
    const fn raw(self) -> NSInteger {
        match self {
            Self::Perceptual => 0,
            Self::Linear => 1,
            Self::Hdr => 2,
        }
    }
}

/// Immutable configuration for one spatial scaler instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalFxSpatialConfig {
    pub input_width: usize,
    pub input_height: usize,
    pub output_width: usize,
    pub output_height: usize,
    pub input_format: MTLPixelFormat,
    pub output_format: MTLPixelFormat,
    pub color_processing: MetalFxColorProcessingMode,
}

impl MetalFxSpatialConfig {
    pub fn rgba8(
        input_width: usize,
        input_height: usize,
        output_width: usize,
        output_height: usize,
    ) -> Self {
        Self {
            input_width,
            input_height,
            output_width,
            output_height,
            input_format: PRESENT_PIXEL_FORMAT,
            output_format: PRESENT_PIXEL_FORMAT,
            color_processing: MetalFxColorProcessingMode::Perceptual,
        }
    }

    /// Validate Xenora's bounded spatial-upscale contract before touching the
    /// Objective-C runtime. Apple does not publish a complete spatial format
    /// list; Xenora admits only the formats covered by its own fixtures.
    pub fn validate(&self) -> Result<(), MetalError> {
        validate_metalfx_extent(self.input_width, self.input_height)?;
        validate_metalfx_extent(self.output_width, self.output_height)?;
        if self.output_width <= self.input_width || self.output_height <= self.input_height {
            return Err(MetalError::new(
                "MetalFX spatial bounds",
                format!(
                    "spatial scaling requires enlargement, got {}x{} -> {}x{}",
                    self.input_width, self.input_height, self.output_width, self.output_height
                ),
            ));
        }
        for format in [self.input_format, self.output_format] {
            if !matches!(
                format,
                MTLPixelFormat::RGBA8Unorm
                    | MTLPixelFormat::BGRA8Unorm
                    | MTLPixelFormat::RGBA16Float
            ) {
                return Err(MetalError::new(
                    "MetalFX spatial format",
                    format!("unsupported presentation pixel format {format:?}"),
                ));
            }
        }
        Ok(())
    }
}

/// One owned spatial scaler and its private output texture.
///
/// The wrapper is not thread-safe. Use it from the same presentation owner that
/// encodes the enclosing command buffer. Recreation is explicit through
/// [`Self::prepare`]; stable configurations reuse both objects.
pub struct MetalFxSpatialScaler {
    scaler: Retained<AnyObject>,
    output: Retained<ProtocolObject<dyn MTLTexture>>,
    config: MetalFxSpatialConfig,
    input_usage: MTLTextureUsage,
}

impl MetalFxSpatialScaler {
    /// Return whether the MetalFX framework and this device report spatial
    /// scaling support. Framework loading or class absence returns `false`;
    /// creation still reports the detailed error.
    pub fn supports_device(device: &ProtocolObject<dyn MTLDevice>) -> bool {
        autoreleasepool(|_| {
            let Some(class) = spatial_descriptor_class() else {
                return false;
            };
            unsafe { msg_send![class, supportsDevice: device] }
        })
    }

    /// Create a scaler, validating capability and allocating a private output
    /// texture with the usage required by the scaler plus `ShaderRead` for
    /// Xenora's final presentation composite.
    pub fn new(
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> Result<Self, MetalError> {
        config.validate()?;
        autoreleasepool(|_| {
            let class = spatial_descriptor_class().ok_or_else(|| {
                MetalError::new(
                    "MetalFX spatial capability",
                    "MTLFXSpatialScalerDescriptor is unavailable",
                )
            })?;
            let supported: bool = unsafe { msg_send![class, supportsDevice: device] };
            if !supported {
                return Err(MetalError::new(
                    MetalError::METALFX_SPATIAL_UNAVAILABLE,
                    "device does not support MetalFX spatial scaling",
                ));
            }

            let descriptor: Option<Retained<AnyObject>> = unsafe { msg_send![class, new] };
            let descriptor = descriptor.ok_or_else(|| {
                MetalError::new(
                    "MTLFXSpatialScalerDescriptor",
                    "descriptor allocation failed",
                )
            })?;
            unsafe {
                let () = msg_send![&*descriptor, setInputWidth: config.input_width];
                let () = msg_send![&*descriptor, setInputHeight: config.input_height];
                let () = msg_send![&*descriptor, setOutputWidth: config.output_width];
                let () = msg_send![&*descriptor, setOutputHeight: config.output_height];
                let () = msg_send![&*descriptor, setColorTextureFormat: config.input_format];
                let () = msg_send![&*descriptor, setOutputTextureFormat: config.output_format];
                let () = msg_send![
                    &*descriptor,
                    setColorProcessingMode: config.color_processing.raw()
                ];
            }
            let scaler: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*descriptor, newSpatialScalerWithDevice: device] };
            let scaler = scaler.ok_or_else(|| {
                MetalError::new(
                    "newSpatialScalerWithDevice",
                    format!(
                        "MetalFX refused {}x{} -> {}x{}",
                        config.input_width,
                        config.input_height,
                        config.output_width,
                        config.output_height
                    ),
                )
            })?;
            let input_usage: MTLTextureUsage = unsafe { msg_send![&*scaler, colorTextureUsage] };
            let output_usage: MTLTextureUsage = unsafe { msg_send![&*scaler, outputTextureUsage] };

            // SAFETY: dimensions and pixel format were validated above.
            let texture_descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    config.output_format,
                    config.output_width,
                    config.output_height,
                    false,
                )
            };
            texture_descriptor.setStorageMode(MTLStorageMode::Private);
            texture_descriptor.setUsage(output_usage | MTLTextureUsage::ShaderRead);
            let output = device
                .newTextureWithDescriptor(&texture_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "newTextureWithDescriptor",
                        "MetalFX private output texture allocation failed",
                    )
                })?;
            Ok(Self {
                scaler,
                output,
                config,
                input_usage,
            })
        })
    }

    pub const fn config(&self) -> MetalFxSpatialConfig {
        self.config
    }

    pub const fn required_input_usage(&self) -> MTLTextureUsage {
        self.input_usage
    }

    pub fn output_texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.output
    }

    /// Recreate the scaler only when the configuration changes. GPU ordering is
    /// the caller's responsibility when replacing resources that earlier
    /// command buffers may still read; presentation callers retire their ring
    /// timeline before reconfiguration.
    pub fn prepare(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> Result<bool, MetalError> {
        if config == self.config {
            return Ok(false);
        }
        *self = Self::new(device, config)?;
        Ok(true)
    }

    /// Validate the input and encode the scaler into an already open command
    /// buffer. The caller must not have another encoder open on that buffer.
    pub fn encode(
        &self,
        input: &ProtocolObject<dyn MTLTexture>,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<(), MetalError> {
        if input.width() != self.config.input_width
            || input.height() != self.config.input_height
            || input.pixelFormat() != self.config.input_format
            || input.textureType() != objc2_metal::MTLTextureType::Type2D
        {
            return Err(MetalError::new(
                "MetalFX spatial input",
                "input texture type, extent or pixel format does not match scaler configuration",
            ));
        }
        if !input.usage().contains(self.input_usage) {
            return Err(MetalError::new(
                "MetalFX spatial input",
                format!(
                    "input usage {:?} lacks required {:?}",
                    input.usage(),
                    self.input_usage
                ),
            ));
        }
        unsafe {
            let () = msg_send![&*self.scaler, setColorTexture: input];
            let () = msg_send![&*self.scaler, setOutputTexture: &*self.output];
            let () = msg_send![&*self.scaler, setInputContentWidth: self.config.input_width];
            let () = msg_send![&*self.scaler, setInputContentHeight: self.config.input_height];
            let () = msg_send![&*self.scaler, encodeToCommandBuffer: command];
        }
        Ok(())
    }
}

fn validate_metalfx_extent(width: usize, height: usize) -> Result<(), MetalError> {
    if width == 0 || height == 0 || width > MAX_METALFX_DIMENSION || height > MAX_METALFX_DIMENSION
    {
        return Err(MetalError::new(
            "MetalFX spatial bounds",
            format!("expected dimensions in 1..={MAX_METALFX_DIMENSION}, got {width}x{height}"),
        ));
    }
    Ok(())
}

fn spatial_descriptor_class() -> Option<&'static AnyClass> {
    const NAME: &std::ffi::CStr = c"MTLFXSpatialScalerDescriptor";
    if let Some(class) = AnyClass::get(NAME) {
        return Some(class);
    }
    autoreleasepool(|_| {
        let path = NSString::from_str(METALFX_FRAMEWORK_PATH);
        let bundle = NSBundle::bundleWithPath(&path)?;
        unsafe { bundle.loadAndReturnError() }.ok()?;
        AnyClass::get(NAME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_config_rejects_non_upscale_formats_and_bounds_before_runtime() {
        assert!(
            MetalFxSpatialConfig::rgba8(64, 64, 128, 128)
                .validate()
                .is_ok()
        );
        assert!(
            MetalFxSpatialConfig::rgba8(64, 64, 64, 128)
                .validate()
                .is_err()
        );
        assert!(
            MetalFxSpatialConfig::rgba8(64, 64, 128, 64)
                .validate()
                .is_err()
        );
        assert!(
            MetalFxSpatialConfig::rgba8(0, 64, 128, 128)
                .validate()
                .is_err()
        );
        let mut format = MetalFxSpatialConfig::rgba8(64, 64, 128, 128);
        format.input_format = MTLPixelFormat::R8Uint;
        assert!(format.validate().is_err());
    }
}
