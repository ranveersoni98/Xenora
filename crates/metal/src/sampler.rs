// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Apple Metal sampler state abstraction.
//!
//! Provides safe creation and ownership of native Metal `MTLSamplerState` objects
//! configured from validated [`SamplerDesc`].

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCompareFunction, MTLDevice, MTLSamplerAddressMode, MTLSamplerBorderColor,
    MTLSamplerDescriptor, MTLSamplerMinMagFilter, MTLSamplerMipFilter, MTLSamplerState,
};
use xenora_texture::{
    AddressMode, BorderColor, FilterMode, SamplerCompareFunction, SamplerDesc, SamplerError,
};

use crate::MetalError;

/// Safe wrapper owning a native Metal sampler state object.
#[derive(Debug, Clone)]
pub struct MetalSampler {
    sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
    desc: SamplerDesc,
}

impl MetalSampler {
    /// Create a native Metal sampler from a [`SamplerDesc`] on the provided Metal device.
    ///
    /// # Errors
    ///
    /// Returns [`MetalError`] if descriptor validation fails or if Metal fails
    /// to create the sampler state.
    pub fn new(
        device: &ProtocolObject<dyn MTLDevice>,
        desc: SamplerDesc,
    ) -> Result<Self, MetalError> {
        desc.validate()
            .map_err(|err: SamplerError| MetalError::new("sampler validation", err.to_string()))?;

        autoreleasepool(|_| {
            let descriptor = MTLSamplerDescriptor::new();

            let min_mag = |filter| match filter {
                FilterMode::Nearest => MTLSamplerMinMagFilter::Nearest,
                FilterMode::Linear => MTLSamplerMinMagFilter::Linear,
            };
            let min_filter = min_mag(desc.min_filter);
            let mag_filter = min_mag(desc.mag_filter);
            let mip_filter = match desc.mip_filter {
                FilterMode::Nearest => MTLSamplerMipFilter::Nearest,
                FilterMode::Linear => MTLSamplerMipFilter::Linear,
            };

            let s_address = match desc.address_u {
                AddressMode::ClampToEdge => MTLSamplerAddressMode::ClampToEdge,
                AddressMode::Wrap => MTLSamplerAddressMode::Repeat,
                AddressMode::Mirror => MTLSamplerAddressMode::MirrorRepeat,
                AddressMode::MirrorOnce => MTLSamplerAddressMode::MirrorClampToEdge,
                AddressMode::ClampToBorder => MTLSamplerAddressMode::ClampToBorderColor,
            };
            let t_address = match desc.address_v {
                AddressMode::ClampToEdge => MTLSamplerAddressMode::ClampToEdge,
                AddressMode::Wrap => MTLSamplerAddressMode::Repeat,
                AddressMode::Mirror => MTLSamplerAddressMode::MirrorRepeat,
                AddressMode::MirrorOnce => MTLSamplerAddressMode::MirrorClampToEdge,
                AddressMode::ClampToBorder => MTLSamplerAddressMode::ClampToBorderColor,
            };
            let border_color = match desc.border_color {
                BorderColor::TransparentBlack => MTLSamplerBorderColor::TransparentBlack,
                BorderColor::OpaqueBlack => MTLSamplerBorderColor::OpaqueBlack,
                BorderColor::OpaqueWhite => MTLSamplerBorderColor::OpaqueWhite,
            };
            let compare = match desc.compare {
                None => MTLCompareFunction::Never,
                Some(SamplerCompareFunction::Never) => MTLCompareFunction::Never,
                Some(SamplerCompareFunction::Less) => MTLCompareFunction::Less,
                Some(SamplerCompareFunction::Equal) => MTLCompareFunction::Equal,
                Some(SamplerCompareFunction::LessEqual) => MTLCompareFunction::LessEqual,
                Some(SamplerCompareFunction::Greater) => MTLCompareFunction::Greater,
                Some(SamplerCompareFunction::NotEqual) => MTLCompareFunction::NotEqual,
                Some(SamplerCompareFunction::GreaterEqual) => MTLCompareFunction::GreaterEqual,
                Some(SamplerCompareFunction::Always) => MTLCompareFunction::Always,
            };

            descriptor.setMinFilter(min_filter);
            descriptor.setMagFilter(mag_filter);
            descriptor.setMipFilter(mip_filter);
            descriptor.setSAddressMode(s_address);
            descriptor.setTAddressMode(t_address);
            descriptor.setRAddressMode(MTLSamplerAddressMode::ClampToEdge);
            descriptor.setBorderColor(border_color);
            descriptor.setCompareFunction(compare);

            // Normalized coordinates: normalized UV sampling in [0.0, 1.0].
            descriptor.setNormalizedCoordinates(true);

            // Validated LOD bounds.
            descriptor.setLodMinClamp(desc.min_lod);
            descriptor.setLodMaxClamp(desc.max_lod);

            let sampler = device
                .newSamplerStateWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "newSamplerStateWithDescriptor",
                        "failed to create Metal sampler state",
                    )
                })?;

            Ok(Self { sampler, desc })
        })
    }

    /// Access the underlying native Metal sampler state protocol object.
    #[inline]
    pub fn raw(&self) -> &ProtocolObject<dyn MTLSamplerState> {
        &self.sampler
    }

    /// Access the source sampler descriptor.
    #[inline]
    pub fn desc(&self) -> &SamplerDesc {
        &self.desc
    }
}
