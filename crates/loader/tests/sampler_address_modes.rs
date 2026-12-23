// SPDX-License-Identifier: GPL-3.0-or-later

//! D3D12 samplers accept WRAP, MIRROR and MIRROR_ONCE, and the software
//! reference samples with them (#1915, #2043).
//!
//! A 12 by 1 (or 1 by 12) target is covered by one triangle whose texture
//! coordinate runs from -1 to 2 across it, so pixel `x` samples the centre of
//! texel coordinate `x - 4` of a four-texel texture. Expected texels, written
//! out by hand from the D3D12 address modes in texel space:
//!
//! - CLAMP (3): `clamp(i, 0, 3)`
//! - WRAP (1): `i mod 4`
//! - MIRROR (2): `m = i mod 8`, then `m` if `m < 4`, else `7 - m`
//! - MIRROR_ONCE (5): the coordinate's absolute value, then clamp, so texel
//!   `i` reads `clamp(i, 0, 3)` for `i >= 0` and `clamp(-1 - i, 0, 3)` below 0

use xenora_loader::GraphicsError;
use xenora_loader::graphics::{
    GraphicsContext, SamplerDesc, TextureFormat, TextureView, TexturedDraw,
};

const CLAMP: [u8; 12] = [0, 0, 0, 0, 0, 1, 2, 3, 3, 3, 3, 3];
const WRAP: [u8; 12] = [0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3];
const MIRROR: [u8; 12] = [3, 2, 1, 0, 0, 1, 2, 3, 3, 2, 1, 0];
const MIRROR_ONCE: [u8; 12] = [3, 2, 1, 0, 0, 1, 2, 3, 3, 3, 3, 3];

fn texel(k: u8) -> [u8; 4] {
    [40 * k + 10, 0, 0, 255]
}

/// Draw the ramp along x (or y) with `mode` on that axis.
fn draw(vertical: bool, mode: u32) -> Result<Vec<u8>, GraphicsError> {
    let bytes: Vec<u8> = (0..4).flat_map(texel).collect();
    // Window (0, 0), (24, 0), (0, 2) for 12 by 1, transposed for 1 by 12.
    let (positions, texcoords, viewport, size) = if vertical {
        (
            [
                [-1.0, 1.0, 0.5, 1.0],
                [3.0, 1.0, 0.5, 1.0],
                [-1.0, -3.0, 0.5, 1.0],
            ],
            [
                [0.5, -1.0, 0.0, 0.0],
                [0.5, -1.0, 0.0, 0.0],
                [0.5, 5.0, 0.0, 0.0],
            ],
            (1, 12),
            (1, 4),
        )
    } else {
        (
            [
                [-1.0, 1.0, 0.5, 1.0],
                [3.0, 1.0, 0.5, 1.0],
                [-1.0, -3.0, 0.5, 1.0],
            ],
            [
                [-1.0, 0.5, 0.0, 0.0],
                [5.0, 0.5, 0.0, 0.0],
                [-1.0, 0.5, 0.0, 0.0],
            ],
            (12, 1),
            (4, 1),
        )
    };
    let mut sampler = SamplerDesc::point_clamp();
    if vertical {
        sampler.address_v = mode;
    } else {
        sampler.address_u = mode;
    }
    GraphicsContext::execute_software_reference_textured_draw(&TexturedDraw {
        positions,
        texcoords,
        viewport,
        clear_color: [0, 0, 255, 255],
        texture: TextureView {
            format: TextureFormat::Rgba8Unorm,
            width: size.0,
            height: size.1,
            bytes: &bytes,
            mip_levels: 1,
            mip_level: 0,
            content_hash: None,
        },
        sampler,
    })
}

#[test]
fn the_reference_samples_each_address_mode_on_both_axes() {
    for vertical in [false, true] {
        for (mode, expected) in [(3, CLAMP), (1, WRAP), (2, MIRROR), (5, MIRROR_ONCE)] {
            let expected: Vec<u8> = expected.iter().flat_map(|&k| texel(k)).collect();
            assert_eq!(
                draw(vertical, mode).unwrap(),
                expected,
                "mode {mode}, vertical {vertical}"
            );
        }
    }
}

#[test]
fn create_sampler_accepts_five_modes_and_rejects_values_outside_the_enumeration() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    // D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER is 1.
    let heap = ctx.create_descriptor_heap(device, 1, 1, true).unwrap();
    let dest = ctx.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let point = SamplerDesc::point_clamp();
    for mode in [1, 2, 3, 5] {
        let desc = SamplerDesc {
            address_u: mode,
            address_v: mode,
            address_w: mode,
            ..point
        };
        assert_eq!(ctx.create_sampler(&desc, dest), Ok(()), "mode {mode}");
    }
    // Values outside the enumeration. BORDER (4) is covered by
    // `sampler_border.rs`.
    for mode in [0, 6, u32::MAX] {
        for axis in 0..3 {
            let mut desc = point;
            match axis {
                0 => desc.address_u = mode,
                1 => desc.address_v = mode,
                _ => desc.address_w = mode,
            }
            assert!(
                matches!(
                    ctx.create_sampler(&desc, dest),
                    Err(GraphicsError::Unsupported(_))
                ),
                "mode {mode} on axis {axis}"
            );
        }
    }
}
