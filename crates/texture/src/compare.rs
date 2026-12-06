// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent software semantics for bounded depth comparison sampling.
//!
//! This module intentionally implements only single-level normalized 2D probes.
//! It exists so native `sample_compare` fixtures can be checked against logic
//! independent from the Metal encoder. It is not a guest shader translator.

use crate::{AddressMode, FilterMode, SamplerDesc, SamplerError};

/// Sample one single-level depth texture with a comparison sampler.
///
/// `depth` is indexed as `(x, y)` and must return a finite depth-scale value.
/// The comparison is evaluated independently for every fetched texel before
/// nearest or linear filtering, matching the documented comparison-sampler
/// reduction rule. `u` and `v` are normalized coordinates. Minification and
/// magnification filters must match so level-zero filtering is unambiguous.
/// A nonzero explicit mip is rejected because this contract samples level zero.
/// Border addressing is outside this narrow contract because its interaction
/// with comparison depth has not been independently verified.
pub fn sample_depth_comparison(
    width: usize,
    height: usize,
    depth: impl Fn(usize, usize) -> f32 + Copy,
    sampler: &SamplerDesc,
    u: f32,
    v: f32,
    reference: f32,
) -> Result<f32, SamplerError> {
    sampler.validate()?;
    let compare = sampler.compare.ok_or(SamplerError::InvalidCompareValue)?;
    if width == 0 || height == 0 {
        return Err(SamplerError::InvalidTextureDimensions);
    }
    if sampler.min_filter != sampler.mag_filter
        || sampler.explicit_mip.is_some_and(|level| level != 0)
    {
        return Err(SamplerError::InvalidCompareValue);
    }
    if sampler.address_u == AddressMode::ClampToBorder
        || sampler.address_v == AddressMode::ClampToBorder
    {
        return Err(SamplerError::UnsupportedAddressMode);
    }
    if !u.is_finite() || !v.is_finite() || !reference.is_finite() {
        return Err(SamplerError::InvalidCompareValue);
    }

    let fetch = |i: i64, j: i64| -> Result<f32, SamplerError> {
        let x = address(sampler.address_u, i, width as i64);
        let y = address(sampler.address_v, j, height as i64);
        let value = depth(x, y);
        if !value.is_finite() {
            return Err(SamplerError::InvalidCompareValue);
        }
        Ok(if compare.passes(reference, value) {
            1.0
        } else {
            0.0
        })
    };

    match sampler.mag_filter {
        FilterMode::Nearest => {
            let x = (f64::from(u) * width as f64).floor() as i64;
            let y = (f64::from(v) * height as f64).floor() as i64;
            fetch(x, y)
        }
        FilterMode::Linear => {
            let x = f64::from(u) * width as f64 - 0.5;
            let y = f64::from(v) * height as f64 - 0.5;
            let i = x.floor() as i64;
            let j = y.floor() as i64;
            let fx = quantize((x - x.floor()) as f32);
            let fy = quantize((y - y.floor()) as f32);
            let top = lerp(fetch(i, j)?, fetch(i + 1, j)?, fx);
            let bottom = lerp(fetch(i, j + 1)?, fetch(i + 1, j + 1)?, fx);
            Ok(lerp(top, bottom, fy))
        }
    }
}

fn quantize(fraction: f32) -> f32 {
    (fraction * 256.0).round() / 256.0
}

fn lerp(a: f32, b: f32, weight: f32) -> f32 {
    a + (b - a) * weight
}

fn address(mode: AddressMode, index: i64, size: i64) -> usize {
    let selected = match mode {
        AddressMode::ClampToEdge => index.clamp(0, size - 1),
        AddressMode::Wrap => index.rem_euclid(size),
        AddressMode::Mirror => {
            let phase = index.rem_euclid(size.saturating_mul(2));
            if phase < size {
                phase
            } else {
                2 * size - 1 - phase
            }
        }
        AddressMode::MirrorOnce => {
            let mirrored = if index < 0 { -(index + 1) } else { index };
            mirrored.min(size - 1)
        }
        AddressMode::ClampToBorder => unreachable!("rejected before addressing"),
    };
    selected as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FilterMode, SamplerCompareFunction, SamplerDesc};

    const DEPTHS: [f32; 2] = [0.25, 0.75];

    fn depth(x: usize, _y: usize) -> f32 {
        DEPTHS[x]
    }

    fn sampler(filter: FilterMode) -> SamplerDesc {
        SamplerDesc {
            min_filter: filter,
            mag_filter: filter,
            ..SamplerDesc::nearest_clamp().with_compare(SamplerCompareFunction::Less)
        }
    }

    #[test]
    fn compares_reference_against_each_texel_before_filtering() {
        let nearest = sampler(FilterMode::Nearest);
        assert_eq!(
            sample_depth_comparison(2, 1, depth, &nearest, 0.25, 0.5, 0.5),
            Ok(0.0)
        );
        assert_eq!(
            sample_depth_comparison(2, 1, depth, &nearest, 0.75, 0.5, 0.5),
            Ok(1.0)
        );
        // At the midpoint linear filtering blends one failing and one passing
        // comparison. Filtering the depths first and comparing once would not
        // produce this fractional coverage value.
        let linear = sampler(FilterMode::Linear);
        assert_eq!(
            sample_depth_comparison(2, 1, depth, &linear, 0.5, 0.5, 0.5),
            Ok(0.5)
        );
    }

    #[test]
    fn compare_functions_use_reference_against_texel_order() {
        for (compare, expected) in [
            (SamplerCompareFunction::Never, 0.0),
            (SamplerCompareFunction::Less, 1.0),
            (SamplerCompareFunction::Equal, 0.0),
            (SamplerCompareFunction::LessEqual, 1.0),
            (SamplerCompareFunction::Greater, 0.0),
            (SamplerCompareFunction::NotEqual, 1.0),
            (SamplerCompareFunction::GreaterEqual, 0.0),
            (SamplerCompareFunction::Always, 1.0),
        ] {
            let sampler = SamplerDesc::nearest_clamp().with_compare(compare);
            assert_eq!(
                sample_depth_comparison(2, 1, depth, &sampler, 0.75, 0.5, 0.5),
                Ok(expected),
                "{compare:?}"
            );
        }
    }

    #[test]
    fn rejects_unverified_or_invalid_comparison_inputs() {
        let mut without_compare = sampler(FilterMode::Nearest);
        without_compare.compare = None;
        assert_eq!(
            sample_depth_comparison(2, 1, depth, &without_compare, 0.5, 0.5, 0.5),
            Err(SamplerError::InvalidCompareValue)
        );
        let valid = sampler(FilterMode::Nearest);
        assert_eq!(
            sample_depth_comparison(2, 1, depth, &valid, f32::NAN, 0.5, 0.5),
            Err(SamplerError::InvalidCompareValue)
        );
        let mut border = sampler(FilterMode::Nearest);
        border.address_u = AddressMode::ClampToBorder;
        assert_eq!(
            sample_depth_comparison(2, 1, depth, &border, 0.5, 0.5, 0.5),
            Err(SamplerError::UnsupportedAddressMode)
        );
    }
}
