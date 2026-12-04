// SPDX-License-Identifier: GPL-3.0-or-later

//! Texture sampling of the software reference, following the Direct3D 11
//! rules for point and linear filtering, mip selection and addressing. Linear
//! and mip weights keep eight fractional bits, the minimum Direct3D requires
//! of hardware.

use crate::{AddressMode, BorderColor, FilterMode, SamplerDesc};

/// One level of the sampled view: tightly packed texels.
pub(crate) struct Level<'a> {
    pub width: u32,
    pub height: u32,
    pub texels: &'a [u8],
}

/// The level of detail from the change of the coordinates across one pixel
/// right and one pixel down, in texels of the view's most detailed level.
pub(crate) fn implicit_lod(level: &Level<'_>, across: [f32; 2], down: [f32; 2]) -> f32 {
    let length = |delta: [f32; 2]| {
        let u = delta[0] * level.width as f32;
        let v = delta[1] * level.height as f32;
        (u * u + v * v).sqrt()
    };
    length(across).max(length(down)).log2()
}

/// Sample a view at `(u, v)` with level of detail `lod`.
pub(crate) fn sample(
    levels: &[Level<'_>],
    decode: impl Fn(&Level<'_>, usize, usize) -> [f32; 4] + Copy,
    sampler: &SamplerDesc,
    u: f32,
    v: f32,
    lod: f32,
) -> [f32; 4] {
    let lod = if lod.is_nan() { 0.0 } else { lod };
    let lod = lod + sampler.lod_bias;
    let lod = lod.max(sampler.min_lod).min(sampler.max_lod);
    let last = levels.len() - 1;
    let filtered =
        |level: usize, filter| filter_level(&levels[level], decode, sampler, filter, u, v);
    // At or below zero the texture is magnified from its most detailed level.
    if lod <= 0.0 {
        return filtered(0, sampler.mag_filter);
    }
    match sampler.mip_filter {
        FilterMode::Nearest => {
            let level = ((lod + 0.5).floor() as usize).min(last);
            filtered(level, sampler.min_filter)
        }
        FilterMode::Linear => {
            let base = (lod.floor() as usize).min(last);
            let weight = quantize(lod - lod.floor());
            if base == last || weight == 0.0 {
                return filtered(base, sampler.min_filter);
            }
            lerp(
                filtered(base, sampler.min_filter),
                filtered(base + 1, sampler.min_filter),
                weight,
            )
        }
    }
}

fn quantize(fraction: f32) -> f32 {
    (fraction * 256.0).round() / 256.0
}

fn lerp(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn filter_level(
    level: &Level<'_>,
    decode: impl Fn(&Level<'_>, usize, usize) -> [f32; 4],
    sampler: &SamplerDesc,
    filter: FilterMode,
    u: f32,
    v: f32,
) -> [f32; 4] {
    let fetch = |i: i64, j: i64| match (
        address(sampler.address_u, i, i64::from(level.width)),
        address(sampler.address_v, j, i64::from(level.height)),
    ) {
        (Some(x), Some(y)) => decode(level, x, y),
        _ => border(sampler.border_color),
    };
    let x = f64::from(u) * f64::from(level.width);
    let y = f64::from(v) * f64::from(level.height);
    match filter {
        FilterMode::Nearest => fetch(x.floor() as i64, y.floor() as i64),
        FilterMode::Linear => {
            let (x, y) = (x - 0.5, y - 0.5);
            let (i, j) = (x.floor() as i64, y.floor() as i64);
            let fx = quantize((x - x.floor()) as f32);
            let fy = quantize((y - y.floor()) as f32);
            lerp(
                lerp(fetch(i, j), fetch(i + 1, j), fx),
                lerp(fetch(i, j + 1), fetch(i + 1, j + 1), fx),
                fy,
            )
        }
    }
}

/// The texel an integer coordinate selects, or `None` for the border.
fn address(mode: AddressMode, index: i64, size: i64) -> Option<usize> {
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
        AddressMode::ClampToBorder => {
            if index < 0 || index >= size {
                return None;
            }
            index
        }
    };
    Some(selected as usize)
}

fn border(colour: BorderColor) -> [f32; 4] {
    match colour {
        BorderColor::TransparentBlack => [0.0; 4],
        BorderColor::OpaqueBlack => [0.0, 0.0, 0.0, 1.0],
        BorderColor::OpaqueWhite => [1.0; 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4 by 1 level and a 2 by 1 level of single grey values.
    const FINE: [u8; 4] = [0, 40, 80, 120];
    const COARSE: [u8; 2] = [200, 240];

    fn levels() -> [Level<'static>; 2] {
        [
            Level {
                width: 4,
                height: 1,
                texels: &FINE,
            },
            Level {
                width: 2,
                height: 1,
                texels: &COARSE,
            },
        ]
    }

    fn grey(level: &Level<'_>, x: usize, y: usize) -> [f32; 4] {
        [f32::from(level.texels[y * level.width as usize + x]); 4]
    }

    fn at(sampler: &SamplerDesc, u: f32, lod: f32) -> f32 {
        sample(&levels(), grey, sampler, u, 0.5, lod)[0]
    }

    fn with(filter: FilterMode, address: AddressMode) -> SamplerDesc {
        SamplerDesc {
            min_filter: filter,
            mag_filter: filter,
            address_u: address,
            border_color: BorderColor::OpaqueWhite,
            ..SamplerDesc::nearest_clamp()
        }
    }

    #[test]
    fn addresses_wrap_mirror_clamp_and_border() {
        // u = -0.375 selects texel -2 of the four.
        for (mode, expected) in [
            (AddressMode::ClampToEdge, 0.0),
            (AddressMode::Wrap, 80.0),
            (AddressMode::Mirror, 40.0),
            (AddressMode::MirrorOnce, 40.0),
            (AddressMode::ClampToBorder, 1.0),
        ] {
            assert_eq!(at(&with(FilterMode::Nearest, mode), -0.375, 0.0), expected);
        }
        // u = 1.625 selects texel 6.
        for (mode, expected) in [
            (AddressMode::ClampToEdge, 120.0),
            (AddressMode::Wrap, 80.0),
            (AddressMode::Mirror, 40.0),
            (AddressMode::MirrorOnce, 120.0),
        ] {
            assert_eq!(at(&with(FilterMode::Nearest, mode), 1.625, 0.0), expected);
        }
    }

    #[test]
    fn linear_filtering_weights_the_neighbouring_texel_centres() {
        let clamp = with(FilterMode::Linear, AddressMode::ClampToEdge);
        // Halfway between the centres of texels 1 and 2.
        assert_eq!(at(&clamp, 0.5, 0.0), 60.0);
        // On the centre of texel 1.
        assert_eq!(at(&clamp, 0.375, 0.0), 40.0);
        // Past the left edge the clamp repeats texel 0.
        assert_eq!(at(&clamp, 0.0, 0.0), 0.0);
        // Wrapping blends the first and last texel at the seam.
        assert_eq!(
            at(&with(FilterMode::Linear, AddressMode::Wrap), 0.0, 0.0),
            60.0
        );
    }

    #[test]
    fn the_level_of_detail_selects_and_blends_mips() {
        let point = with(FilterMode::Nearest, AddressMode::ClampToEdge);
        assert_eq!(at(&point, 0.3, 0.4), 40.0);
        assert_eq!(at(&point, 0.3, 0.6), 200.0);
        assert_eq!(at(&point, 0.3, 7.0), 200.0);
        let trilinear = SamplerDesc {
            mip_filter: FilterMode::Linear,
            ..point
        };
        assert_eq!(at(&trilinear, 0.3, 0.25), 80.0);
        let clamped = SamplerDesc {
            min_lod: 1.0,
            ..trilinear
        };
        assert_eq!(at(&clamped, 0.3, -4.0), 200.0);
        let biased = SamplerDesc {
            lod_bias: 1.0,
            ..point
        };
        assert_eq!(at(&biased, 0.3, 0.0), 200.0);
        // Two texels of the fine level per pixel are one level.
        assert_eq!(implicit_lod(&levels()[0], [0.5, 0.0], [0.0, 0.0]), 1.0);
    }
}
