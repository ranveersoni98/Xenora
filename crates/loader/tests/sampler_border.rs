// SPDX-License-Identifier: GPL-3.0-or-later

//! D3D12 samplers accept BORDER addressing with the three border colours
//! Metal can represent, and the software reference samples with it (#2085).
//!
//! A 12 by 1 (or 1 by 12) target is covered by one triangle whose texture
//! coordinate runs from -1 to 2 across it, so pixel `x` samples the centre of
//! texel coordinate `x - 4` of a four-texel texture. With BORDER (4) on that
//! axis, texel `i` reads texel `i` for `0 <= i < 4` and the border colour
//! otherwise. The expected pixels are written out by hand from that rule.

use xenora_loader::GraphicsError;
use xenora_loader::graphics::{
    GraphicsContext, SamplerDesc, TextureFormat, TextureView, TexturedDraw,
};

const BORDER: u32 = 4;
const CLAMP: u32 = 3;

/// `None` is the border; `Some(k)` is texel `k`.
const PATTERN: [Option<u8>; 12] = [
    None,
    None,
    None,
    None,
    Some(0),
    Some(1),
    Some(2),
    Some(3),
    None,
    None,
    None,
    None,
];

/// The three D3D12 border colours Metal can represent, with their RGBA8.
const COLOURS: [([f32; 4], [u8; 4]); 3] = [
    ([0.0, 0.0, 0.0, 0.0], [0, 0, 0, 0]),
    ([0.0, 0.0, 0.0, 1.0], [0, 0, 0, 255]),
    ([1.0, 1.0, 1.0, 1.0], [255, 255, 255, 255]),
];

fn texel(k: u8) -> [u8; 4] {
    [40 * k + 10, 0, 0, 255]
}

/// Draw the ramp along x (or y) with `sampler`.
fn draw(vertical: bool, sampler: SamplerDesc) -> Result<Vec<u8>, GraphicsError> {
    let bytes: Vec<u8> = (0..4).flat_map(texel).collect();
    let positions = [
        [-1.0, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ];
    // Window (0, 0), (24, 0), (0, 2) for 12 by 1, transposed for 1 by 12.
    let (texcoords, viewport, size) = if vertical {
        (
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
                [-1.0, 0.5, 0.0, 0.0],
                [5.0, 0.5, 0.0, 0.0],
                [-1.0, 0.5, 0.0, 0.0],
            ],
            (12, 1),
            (4, 1),
        )
    };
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

fn sampler(vertical: bool, mode: u32, border_color: [f32; 4]) -> SamplerDesc {
    let mut sampler = SamplerDesc::point_clamp();
    sampler.border_color = border_color;
    if vertical {
        sampler.address_v = mode;
    } else {
        sampler.address_u = mode;
    }
    sampler
}

#[test]
fn the_reference_samples_the_border_colour_outside_the_texture() {
    for vertical in [false, true] {
        for (colour, rgba) in COLOURS {
            let expected: Vec<u8> = PATTERN
                .iter()
                .flat_map(|texel_index| texel_index.map_or(rgba, texel))
                .collect();
            assert_eq!(
                draw(vertical, sampler(vertical, BORDER, colour)).unwrap(),
                expected,
                "border {colour:?}, vertical {vertical}"
            );
        }
    }
}

#[test]
fn a_border_axis_whose_coordinates_stay_inside_reads_the_texture() {
    // The ramp runs along u with CLAMP; v is BORDER but every sample has
    // v = 0.5, inside the one-texel-high texture, so no border is read.
    let mut desc = sampler(false, CLAMP, [1.0, 1.0, 1.0, 1.0]);
    desc.address_v = BORDER;
    let expected: Vec<u8> = [0, 0, 0, 0, 0, 1, 2, 3, 3, 3, 3, 3]
        .into_iter()
        .flat_map(texel)
        .collect();
    assert_eq!(draw(false, desc).unwrap(), expected);
}

#[test]
fn create_sampler_accepts_border_with_a_representable_colour_only() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    // D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER is 1.
    let heap = ctx.create_descriptor_heap(device, 1, 1, true).unwrap();
    let dest = ctx.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    for axis in 0..3 {
        let with = |colour: [f32; 4]| {
            let mut desc = SamplerDesc::point_clamp();
            desc.border_color = colour;
            match axis {
                0 => desc.address_u = BORDER,
                1 => desc.address_v = BORDER,
                _ => desc.address_w = BORDER,
            }
            desc
        };
        for (colour, _) in COLOURS {
            assert_eq!(
                ctx.create_sampler(&with(colour), dest),
                Ok(()),
                "{colour:?} on axis {axis}"
            );
        }
        for colour in [
            [1.0, 0.0, 0.0, 1.0],
            [0.5, 0.5, 0.5, 1.0],
            [1.0, 1.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 0.5],
            [f32::NAN, 0.0, 0.0, 0.0],
        ] {
            assert!(
                matches!(
                    ctx.create_sampler(&with(colour), dest),
                    Err(GraphicsError::Unsupported(_))
                ),
                "{colour:?} on axis {axis}"
            );
        }
    }
    // Without a BORDER axis, D3D12 ignores the border colour.
    let mut clamp = SamplerDesc::point_clamp();
    clamp.border_color = [0.5, 0.25, 1.0, 0.75];
    assert_eq!(ctx.create_sampler(&clamp, dest), Ok(()));
    assert_eq!(SamplerDesc::point_clamp().border_color, [0.0; 4]);
}
