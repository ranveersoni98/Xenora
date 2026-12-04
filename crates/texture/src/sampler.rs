// SPDX-License-Identifier: GPL-3.0-or-later

//! Reusable texture sampler descriptor and validation.
//!
//! Provides typed definitions and validation for texture samplers independent of
//! Metal or GPU-specific runtime types.

use std::fmt;

/// Filter mode for texture sampling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    /// Nearest-neighbor point sampling.
    Nearest,
    /// Linear interpolation: bilinear within a level, or between two mips.
    Linear,
}

/// Address/wrap mode for texture sampling along a coordinate axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressMode {
    /// Clamp coordinates to the edge of the texture (`[0.0, 1.0]`).
    ClampToEdge,
    /// Wrap coordinates around the texture: the texel index repeats with the
    /// period of the texture size.
    Wrap,
    /// Mirror coordinates around the texture edges: the texel index repeats
    /// with the period of twice the texture size, reflected at the edges.
    Mirror,
    /// Mirror coordinates once around zero and then clamp: the absolute value
    /// of the coordinate selects the texel, and coordinates past the far edge
    /// clamp to the last texel.
    MirrorOnce,
    /// Read the border colour for coordinates outside the texture.
    ClampToBorder,
}

/// Border colour for a sampler whose address mode reads outside the texture.
///
/// The three colours are the ones a native Metal sampler can hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BorderColor {
    /// Transparent black: red, green, blue and alpha are all zero.
    #[default]
    TransparentBlack,
    /// Opaque black: red, green and blue are zero and alpha is one.
    OpaqueBlack,
    /// Opaque white: red, green, blue and alpha are all one.
    OpaqueWhite,
}

/// Errors returned when constructing or validating a sampler descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplerError {
    /// The requested filter mode is not supported.
    UnsupportedFilterMode,
    /// The requested addressing mode is not supported.
    UnsupportedAddressMode,
    /// Minimum LOD is greater than maximum LOD.
    InvalidLodRange,
    /// Explicit mip selection or bounds exceed texture metadata.
    MipOutOfBounds,
    /// Texture metadata dimensions are invalid (e.g. zero width or height).
    InvalidTextureDimensions,
    /// Texture mip count is zero.
    InvalidTextureMipCount,
    /// Anisotropy is zero or exceeds Xenora's bounded sampler contract.
    InvalidAnisotropy,
    /// LOD bias is NaN or infinite.
    InvalidLodBias,
}

impl fmt::Display for SamplerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFilterMode => write!(f, "unsupported sampler filter mode"),
            Self::UnsupportedAddressMode => write!(f, "unsupported sampler address mode"),
            Self::InvalidLodRange => write!(f, "min_lod must not be greater than max_lod"),
            Self::MipOutOfBounds => write!(f, "selected mip or lod exceeds texture mip count"),
            Self::InvalidTextureDimensions => write!(f, "invalid texture dimensions"),
            Self::InvalidTextureMipCount => write!(f, "texture mip count must be at least 1"),
            Self::InvalidAnisotropy => write!(f, "max_anisotropy must be in 1..=16"),
            Self::InvalidLodBias => write!(f, "lod_bias must be finite and in -16.0..=15.999"),
        }
    }
}

impl std::error::Error for SamplerError {}

/// Minimal metadata describing a target texture for sampler validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureMetadata {
    pub width: usize,
    pub height: usize,
    pub mips: u32,
}

impl TextureMetadata {
    pub fn new(width: usize, height: usize, mips: u32) -> Result<Self, SamplerError> {
        let metadata = Self {
            width,
            height,
            mips,
        };
        metadata.validate()?;
        Ok(metadata)
    }

    fn validate(&self) -> Result<(), SamplerError> {
        if self.width == 0 || self.height == 0 {
            return Err(SamplerError::InvalidTextureDimensions);
        }
        if self.mips == 0 {
            return Err(SamplerError::InvalidTextureMipCount);
        }
        let max_mips = usize::BITS - self.width.max(self.height).leading_zeros();
        if self.mips > max_mips {
            return Err(SamplerError::MipOutOfBounds);
        }
        Ok(())
    }
}

/// Xenora's bounded maximum anisotropy. Metal supports anisotropic values up
/// to 16 in its public sampler contract; higher requests are rejected before
/// reaching the driver.
pub const MAX_SAMPLER_ANISOTROPY: usize = 16;

/// Inclusive minimum documented for Metal sampler LOD bias.
pub const MIN_SAMPLER_LOD_BIAS: f32 = -16.0;

/// Inclusive maximum documented for Metal sampler LOD bias. Metal quantizes the
/// value to a signed fixed-point format, so validation uses Apple's documented
/// decimal range rather than inventing a wider floating-point range.
pub const MAX_SAMPLER_LOD_BIAS: f32 = 15.999;

/// Reusable, typed sampler descriptor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerDesc {
    pub min_filter: FilterMode,
    pub mag_filter: FilterMode,
    pub mip_filter: FilterMode,
    pub address_u: AddressMode,
    pub address_v: AddressMode,
    pub min_lod: f32,
    pub max_lod: f32,
    pub explicit_mip: Option<u32>,
    /// The colour read outside the texture when an address mode reads the
    /// border.
    pub border_color: BorderColor,
    /// Maximum anisotropy in `1..=16`. One disables anisotropic filtering and
    /// is the backward-compatible default.
    pub max_anisotropy: usize,
    /// Signed bias added to the computed or explicit level of detail before
    /// LOD clamping. Zero is the backward-compatible default.
    pub lod_bias: f32,
}

impl Default for SamplerDesc {
    fn default() -> Self {
        Self::nearest_clamp()
    }
}

impl SamplerDesc {
    /// Create a standard nearest-neighbor, clamp-to-edge sampler.
    pub const fn nearest_clamp() -> Self {
        Self {
            min_filter: FilterMode::Nearest,
            mag_filter: FilterMode::Nearest,
            mip_filter: FilterMode::Nearest,
            address_u: AddressMode::ClampToEdge,
            address_v: AddressMode::ClampToEdge,
            min_lod: 0.0,
            max_lod: f32::MAX,
            explicit_mip: None,
            border_color: BorderColor::TransparentBlack,
            max_anisotropy: 1,
            lod_bias: 0.0,
        }
    }

    /// Builder for setting an explicit mip level.
    pub const fn with_explicit_mip(mut self, mip: u32) -> Self {
        self.explicit_mip = Some(mip);
        self
    }

    /// Builder for setting LOD range.
    pub const fn with_lod_range(mut self, min_lod: f32, max_lod: f32) -> Self {
        self.min_lod = min_lod;
        self.max_lod = max_lod;
        self
    }

    /// Builder for setting maximum anisotropy.
    pub const fn with_max_anisotropy(mut self, max_anisotropy: usize) -> Self {
        self.max_anisotropy = max_anisotropy;
        self
    }

    /// Builder for setting LOD bias.
    pub const fn with_lod_bias(mut self, lod_bias: f32) -> Self {
        self.lod_bias = lod_bias;
        self
    }

    /// Validates the sampler descriptor on its own.
    pub fn validate(&self) -> Result<(), SamplerError> {
        if !self.min_lod.is_finite()
            || !self.max_lod.is_finite()
            || self.min_lod < 0.0
            || self.min_lod > self.max_lod
        {
            return Err(SamplerError::InvalidLodRange);
        }
        if self.max_anisotropy == 0 || self.max_anisotropy > MAX_SAMPLER_ANISOTROPY {
            return Err(SamplerError::InvalidAnisotropy);
        }
        if !self.lod_bias.is_finite()
            || self.lod_bias < MIN_SAMPLER_LOD_BIAS
            || self.lod_bias > MAX_SAMPLER_LOD_BIAS
        {
            return Err(SamplerError::InvalidLodBias);
        }
        Ok(())
    }

    /// Validates the sampler descriptor against specific texture metadata.
    pub fn validate_against_texture(&self, texture: &TextureMetadata) -> Result<(), SamplerError> {
        self.validate()?;
        texture.validate()?;

        if let Some(explicit_mip) = self.explicit_mip
            && explicit_mip >= texture.mips
        {
            return Err(SamplerError::MipOutOfBounds);
        }

        if self.min_lod >= texture.mips as f32 {
            return Err(SamplerError::MipOutOfBounds);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_nearest_clamp_descriptor() {
        let sampler = SamplerDesc::nearest_clamp();
        assert_eq!(sampler.validate(), Ok(()));
        assert_eq!(sampler.min_filter, FilterMode::Nearest);
        assert_eq!(sampler.mag_filter, FilterMode::Nearest);
        assert_eq!(sampler.address_u, AddressMode::ClampToEdge);
        assert_eq!(sampler.address_v, AddressMode::ClampToEdge);
    }

    #[test]
    fn test_valid_mip_selection() {
        let meta = TextureMetadata::new(16, 16, 4).unwrap();
        let sampler = SamplerDesc::nearest_clamp().with_explicit_mip(2);
        assert_eq!(sampler.validate_against_texture(&meta), Ok(()));

        let sampler_zero = SamplerDesc::nearest_clamp().with_explicit_mip(0);
        assert_eq!(sampler_zero.validate_against_texture(&meta), Ok(()));

        let sampler_last = SamplerDesc::nearest_clamp().with_explicit_mip(3);
        assert_eq!(sampler_last.validate_against_texture(&meta), Ok(()));
    }

    #[test]
    fn test_invalid_mip_selection() {
        let meta = TextureMetadata::new(16, 16, 4).unwrap();
        let sampler = SamplerDesc::nearest_clamp().with_explicit_mip(4);
        assert_eq!(
            sampler.validate_against_texture(&meta),
            Err(SamplerError::MipOutOfBounds)
        );

        let sampler_large = SamplerDesc::nearest_clamp().with_explicit_mip(100);
        assert_eq!(
            sampler_large.validate_against_texture(&meta),
            Err(SamplerError::MipOutOfBounds)
        );
    }

    #[test]
    fn test_sampler_rejects_impossible_mip_count_in_metadata_literal() {
        let sampler = SamplerDesc::nearest_clamp().with_explicit_mip(1);
        let mut metadata = TextureMetadata {
            width: 1,
            height: 3,
            mips: 2,
        };
        assert_eq!(sampler.validate_against_texture(&metadata), Ok(()));

        metadata.height = 1;
        assert_eq!(
            sampler.validate_against_texture(&metadata),
            Err(SamplerError::MipOutOfBounds)
        );
    }

    #[test]
    fn test_invalid_dimensions() {
        assert_eq!(
            TextureMetadata::new(0, 16, 1),
            Err(SamplerError::InvalidTextureDimensions)
        );
        assert_eq!(
            TextureMetadata::new(16, 0, 1),
            Err(SamplerError::InvalidTextureDimensions)
        );
        assert_eq!(
            TextureMetadata::new(16, 16, 0),
            Err(SamplerError::InvalidTextureMipCount)
        );
        // 16x16 has max 5 mips (16, 8, 4, 2, 1)
        assert_eq!(
            TextureMetadata::new(16, 16, 6),
            Err(SamplerError::MipOutOfBounds)
        );
    }

    #[test]
    fn test_malformed_lod_range() {
        let invalid_order = SamplerDesc::nearest_clamp().with_lod_range(3.0, 1.0);
        assert_eq!(invalid_order.validate(), Err(SamplerError::InvalidLodRange));

        let negative_lod = SamplerDesc::nearest_clamp().with_lod_range(-1.0, 2.0);
        assert_eq!(negative_lod.validate(), Err(SamplerError::InvalidLodRange));

        let nan_lod = SamplerDesc::nearest_clamp().with_lod_range(f32::NAN, 2.0);
        assert_eq!(nan_lod.validate(), Err(SamplerError::InvalidLodRange));
    }

    #[test]
    fn test_lod_exceeds_texture_mips() {
        let meta = TextureMetadata::new(8, 8, 3).unwrap();
        let high_lod = SamplerDesc::nearest_clamp().with_lod_range(3.0, 5.0);
        assert_eq!(
            high_lod.validate_against_texture(&meta),
            Err(SamplerError::MipOutOfBounds)
        );
    }

    #[test]
    fn test_non_power_of_two_metadata() {
        // 3x3 has max 2 mips (floor(log2(3)) + 1 = 2)
        let meta = TextureMetadata::new(3, 3, 2).unwrap();
        assert_eq!(meta.mips, 2);
        assert_eq!(
            TextureMetadata::new(3, 3, 3),
            Err(SamplerError::MipOutOfBounds)
        );
    }

    #[test]
    fn test_anisotropy_and_lod_bias_defaults_and_validation() {
        let standard = SamplerDesc::nearest_clamp();
        assert_eq!(standard.max_anisotropy, 1);
        assert_eq!(standard.lod_bias, 0.0);
        assert_eq!(standard.validate(), Ok(()));
        assert_eq!(
            standard
                .with_max_anisotropy(MAX_SAMPLER_ANISOTROPY)
                .validate(),
            Ok(())
        );
        assert_eq!(
            standard.with_max_anisotropy(0).validate(),
            Err(SamplerError::InvalidAnisotropy)
        );
        assert_eq!(
            standard
                .with_max_anisotropy(MAX_SAMPLER_ANISOTROPY + 1)
                .validate(),
            Err(SamplerError::InvalidAnisotropy)
        );
        assert_eq!(standard.with_lod_bias(-2.5).validate(), Ok(()));
        assert_eq!(
            standard.with_lod_bias(MIN_SAMPLER_LOD_BIAS).validate(),
            Ok(())
        );
        assert_eq!(
            standard.with_lod_bias(MAX_SAMPLER_LOD_BIAS).validate(),
            Ok(())
        );
        assert_eq!(
            standard
                .with_lod_bias(MIN_SAMPLER_LOD_BIAS - 0.001)
                .validate(),
            Err(SamplerError::InvalidLodBias)
        );
        assert_eq!(
            standard
                .with_lod_bias(MAX_SAMPLER_LOD_BIAS + 0.001)
                .validate(),
            Err(SamplerError::InvalidLodBias)
        );
        assert_eq!(
            standard.with_lod_bias(f32::NAN).validate(),
            Err(SamplerError::InvalidLodBias)
        );
        assert_eq!(
            standard.with_lod_bias(f32::INFINITY).validate(),
            Err(SamplerError::InvalidLodBias)
        );
    }
}
