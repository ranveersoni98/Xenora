// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Metal samplers honour WRAP, MIRROR and MIRROR_ONCE addressing
//! (#1915, #2043).
//!
//! A four-texel texture is point-sampled at the centres of texel coordinates
//! -4 to 7. The expected texels come from the D3D12 address modes applied in
//! texel space, written out by hand:
//!
//! - CLAMP: `clamp(i, 0, 3)`
//! - WRAP: `i mod 4`
//! - MIRROR: `m = i mod 8`, then `m` if `m < 4`, else `7 - m`
//! - MIRROR_ONCE: `clamp(i, 0, 3)` for `i >= 0`, `clamp(-1 - i, 0, 3)` below 0

use xenora_metal::NativeCompute;
use xenora_metal::sampler::MetalSampler;
use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_texture::{AddressMode, BorderColor, SamplerDesc};

const CLAMP: [u32; 12] = [0, 0, 0, 0, 0, 1, 2, 3, 3, 3, 3, 3];
const WRAP: [u32; 12] = [0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3];
const MIRROR: [u32; 12] = [3, 2, 1, 0, 0, 1, 2, 3, 3, 2, 1, 0];
const MIRROR_ONCE: [u32; 12] = [3, 2, 1, 0, 0, 1, 2, 3, 3, 3, 3, 3];

/// Texel `k` is red `40 * k + 10`, opaque.
fn texel(k: u32) -> [u8; 4] {
    [(40 * k + 10) as u8, 0, 0, 255]
}

fn packed(k: u32) -> u32 {
    u32::from_le_bytes(texel(k))
}

/// Texel-centre coordinates -4..=7 along one axis, normalised for four texels.
fn centres() -> impl Iterator<Item = f32> {
    (-4..8).map(|i| (i as f32 + 0.5) / 4.0)
}

fn sample(vertical: bool, mode: AddressMode) -> Vec<u32> {
    sample_with(vertical, mode, BorderColor::TransparentBlack)
}

fn sample_with(vertical: bool, mode: AddressMode, border: BorderColor) -> Vec<u32> {
    let gpu = NativeCompute::new().expect("native Metal GPU device");
    let (width, height) = if vertical { (1, 4) } else { (4, 1) };
    let bytes: Vec<u8> = (0..4).flat_map(texel).collect();
    let desc = Rgba8TextureDesc::new(width, height, 1).unwrap();
    let level = Rgba8MipLevel::new_packed(0, width, height, &bytes);
    let texture = MetalRgba8Texture::upload(gpu.device(), desc, &[level]).unwrap();
    let mut state = SamplerDesc {
        border_color: border,
        ..SamplerDesc::default()
    };
    if vertical {
        state.address_v = mode;
    } else {
        state.address_u = mode;
    }
    let sampler = MetalSampler::new(gpu.device(), state).unwrap();
    let coords: Vec<[f32; 2]> = centres()
        .map(|c| if vertical { [0.5, c] } else { [c, 0.5] })
        .collect();
    gpu.sample_rgba8(&texture, &sampler, &coords).unwrap()
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_samples_each_address_mode_on_both_axes() {
    for vertical in [false, true] {
        for (mode, expected) in [
            (AddressMode::ClampToEdge, CLAMP),
            (AddressMode::Wrap, WRAP),
            (AddressMode::Mirror, MIRROR),
            (AddressMode::MirrorOnce, MIRROR_ONCE),
        ] {
            let expected: Vec<u32> = expected.iter().map(|&k| packed(k)).collect();
            assert_eq!(
                sample(vertical, mode),
                expected,
                "{mode:?}, vertical {vertical}"
            );
        }
    }
}

/// BORDER (#2085): texel `i` reads texel `i` for `0 <= i < 4` and the border
/// colour otherwise, for each colour Metal can represent.
#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_samples_the_border_colour_outside_the_texture() {
    for vertical in [false, true] {
        for (border, rgba) in [
            (BorderColor::TransparentBlack, [0, 0, 0, 0]),
            (BorderColor::OpaqueBlack, [0, 0, 0, 255]),
            (BorderColor::OpaqueWhite, [255, 255, 255, 255]),
        ] {
            let edge = u32::from_le_bytes(rgba);
            let expected: Vec<u32> = (-4i32..8)
                .map(|i| {
                    if (0..4).contains(&i) {
                        packed(i as u32)
                    } else {
                        edge
                    }
                })
                .collect();
            assert_eq!(
                sample_with(vertical, AddressMode::ClampToBorder, border),
                expected,
                "{border:?}, vertical {vertical}"
            );
        }
    }
}
