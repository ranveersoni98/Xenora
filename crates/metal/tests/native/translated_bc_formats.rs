// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};
use xenora_texture::{
    BcAlphaFormat, BcAlphaUpload, BcAlphaUploadDesc, BcChannelFormat, BcChannelUpload,
    BcChannelUploadDesc, SamplerDesc,
};

use super::{context, native};

// The color half of each BC2/BC3 block is BC1's two RGB565 endpoints and
// four selector bytes. Selector 1 is used where
// x == 0 or y == 3 inside a 4×4 block; every other texel uses selector 0.
// These selector bytes are copied from the existing independently authored
// BC1 fixture and select only endpoints, so no interpolation rounding is
// involved.
const COLOR_BLOCKS: [[u8; 8]; 4] = [
    [0x00, 0xF8, 0x1F, 0x00, 0x01, 0x01, 0x01, 0x55], // red, blue
    [0xE0, 0x07, 0x00, 0x00, 0x01, 0x01, 0x01, 0x55], // green, black
    [0xFF, 0xFF, 0x1F, 0xF8, 0x01, 0x01, 0x01, 0x55], // white, magenta
    [0xE0, 0xFF, 0xFF, 0x07, 0x01, 0x01, 0x01, 0x55], // yellow, cyan
];
const COLOR_ENDPOINTS: [[[u8; 4]; 2]; 4] = [
    [[255, 0, 0, 255], [0, 0, 255, 255]],
    [[0, 255, 0, 255], [0, 0, 0, 255]],
    [[255, 255, 255, 255], [255, 0, 255, 255]],
    [[255, 255, 0, 255], [0, 255, 255, 255]],
];
const POSITIONS: [[f32; 4]; 3] = [
    [-1.0, -1.0, 0.5, 1.0],
    [3.0, -1.0, 0.5, 1.0],
    [-1.0, 3.0, 0.5, 1.0],
];
const UVS: [[f32; 4]; 3] = [
    [0.0, 1.0, 0.0, 1.0],
    [2.0, 1.0, 0.0, 1.0],
    [0.0, -1.0, 0.0, 1.0],
];

fn translated_sample_shader() -> xenora_shader::CompiledShader {
    let ps: Vec<u8> = [
        &[0x00, 0x00, 0x08, 0xc8][..], // v_interp_p1_f32 v2, v0, attr0.x
        &[0x01, 0x00, 0x09, 0xc8],     // v_interp_p2_f32 v2, v1, attr0.x
        &[0x00, 0x01, 0x0c, 0xc8],     // v_interp_p1_f32 v3, v0, attr0.y
        &[0x01, 0x01, 0x0d, 0xc8],     // v_interp_p2_f32 v3, v1, attr0.y
        &[0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00], // image_sample_lz
        &[0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05, 0x06, 0x07], // exp mrt0
        &[0x00, 0x00, 0x81, 0xbf],     // s_endpgm
    ]
    .concat();
    compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../../fixtures/rdna2/x9-varying-vs.bin"),
        &ps,
    )
    .expect("compile translated image_sample_lz shader")
}

fn sample_alpha_texture(format: BcAlphaFormat, blocks: &[[u8; 16]; 4]) -> Vec<u8> {
    let compiled = translated_sample_shader();
    let gpu = context();
    let upload = BcAlphaUpload::new(
        blocks.as_flattened(),
        BcAlphaUploadDesc {
            width: 8,
            height: 8,
            mips: 1,
            layers: 1,
            format,
            row_pitch: 32,
            slice_pitch: 64,
        },
    )
    .expect("valid BC alpha upload");
    let sampler = native(xenora_metal::sampler::MetalSampler::new(
        gpu.device(),
        SamplerDesc::nearest_clamp(),
    ));
    native(gpu.render_rgba8_sampled_bc_alpha(
        &compiled.msl,
        [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
        &POSITIONS,
        &UVS,
        [8, 8],
        [19, 43, 93, 251],
        &upload,
        &sampler,
    ))
}

fn sample_channel_texture(
    format: BcChannelFormat,
    bytes: &[u8],
    row_pitch: usize,
    slice_pitch: usize,
) -> Vec<u8> {
    let compiled = translated_sample_shader();
    let gpu = context();
    let upload = BcChannelUpload::new(
        bytes,
        BcChannelUploadDesc {
            width: 8,
            height: 8,
            mips: 1,
            layers: 1,
            format,
            row_pitch,
            slice_pitch,
        },
    )
    .expect("valid BC channel upload");
    let sampler = native(xenora_metal::sampler::MetalSampler::new(
        gpu.device(),
        SamplerDesc::nearest_clamp(),
    ));
    native(gpu.render_rgba8_sampled_bc_channel(
        &compiled.msl,
        [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
        &POSITIONS,
        &UVS,
        [8, 8],
        [19, 43, 93, 251],
        &upload,
        &sampler,
    ))
}

fn color_pattern(alpha: [u8; 4]) -> Vec<u8> {
    let mut expected = Vec::new();
    for y in 0..8 {
        for x in 0..8 {
            let block = (y / 4) * 2 + x / 4;
            let selector = usize::from(x % 4 == 0 || y % 4 == 3);
            let mut texel = COLOR_ENDPOINTS[block][selector];
            texel[3] = alpha[block];
            expected.extend(texel);
        }
    }
    expected
}

fn channel_pattern(
    red_high: [bool; 4],
    green_high: [bool; 4],
    red_zero_on_edges: [bool; 4],
    green_zero_on_edges: [bool; 4],
) -> Vec<u8> {
    let mut expected = Vec::new();
    for y in 0..8 {
        for x in 0..8 {
            let block = (y / 4) * 2 + x / 4;
            let edge = x % 4 == 0 || y % 4 == 3;
            let red_selected = edge != red_zero_on_edges[block];
            let green_selected = edge != green_zero_on_edges[block];
            expected.extend([
                if red_selected && red_high[block] {
                    255
                } else {
                    0
                },
                if green_selected && green_high[block] {
                    255
                } else {
                    0
                },
                0,
                255,
            ]);
        }
    }
    expected
}

fn alpha_blocks_bc2(alpha: [u8; 4]) -> [[u8; 16]; 4] {
    let mut blocks = [[0; 16]; 4];
    for ((block, color), alpha) in blocks.iter_mut().zip(COLOR_BLOCKS).zip(alpha) {
        // BC2 stores one explicit 4-bit alpha per texel. Uniform 0 or F makes
        // every nibble identical, so this fixture does not depend on nibble order.
        block[..8].fill(if alpha == 0 { 0x00 } else { 0xFF });
        block[8..].copy_from_slice(&color);
    }
    blocks
}

fn alpha_blocks_bc3(alpha: [u8; 4]) -> [[u8; 16]; 4] {
    let mut blocks = [[0; 16]; 4];
    for ((block, color), alpha) in blocks.iter_mut().zip(COLOR_BLOCKS).zip(alpha) {
        // All 48 alpha selector bits remain zero, so every texel selects
        // endpoint 0. Endpoint 1 is zero.
        block[0] = alpha;
        block[8..].copy_from_slice(&color);
    }
    blocks
}

#[test]
fn translated_image_sample_lz_reads_bound_bc2_texture() {
    let alpha = [255, 0, 255, 0];
    let blocks = alpha_blocks_bc2(alpha);
    let pixels = sample_alpha_texture(BcAlphaFormat::Bc2, &blocks);
    assert_eq!(pixels, color_pattern(alpha));
}

#[test]
fn translated_image_sample_lz_reads_bound_bc3_texture() {
    let alpha = [255, 0, 255, 0];
    let blocks = alpha_blocks_bc3(alpha);
    let pixels = sample_alpha_texture(BcAlphaFormat::Bc3, &blocks);
    assert_eq!(pixels, color_pattern(alpha));
}

fn bc4_block(endpoint0: u8, zero_on_edges: bool) -> [u8; 8] {
    // Endpoint 1 is zero. The first selector stream puts index 1 where
    // x == 0 or y == 3 and index 0 elsewhere; the second is its exact inverse.
    // Both are hand-expanded 3-bit little-endian index streams:
    // edge-zero indices 1,0,0,0 / 1,0,0,0 / 1,0,0,0 / 1,1,1,1.
    let selectors = if zero_on_edges {
        [0x01, 0x10, 0x00, 0x01, 0x90, 0x24]
    } else {
        [0x48, 0x82, 0x24, 0x48, 0x02, 0x00]
    };
    let mut block = [0; 8];
    block[0] = endpoint0;
    block[2..].copy_from_slice(&selectors);
    block
}

fn bc4_blocks(endpoint0: u8, zero_on_edges: [bool; 4]) -> [[u8; 8]; 4] {
    zero_on_edges.map(|zero_on_edges| bc4_block(endpoint0, zero_on_edges))
}

#[test]
fn translated_image_sample_lz_reads_bound_bc4_unorm_texture() {
    let zero_on_edges = [true, false, false, true];
    let blocks = bc4_blocks(255, zero_on_edges);
    let pixels = sample_channel_texture(BcChannelFormat::Bc4Unorm, blocks.as_flattened(), 16, 32);
    assert_eq!(
        pixels,
        channel_pattern([true; 4], [false; 4], zero_on_edges, [true; 4])
    );
}

#[test]
fn translated_image_sample_lz_reads_bound_bc4_snorm_texture() {
    let zero_on_edges = [true, false, false, true];
    let blocks = bc4_blocks(127, zero_on_edges);
    let pixels = sample_channel_texture(BcChannelFormat::Bc4Snorm, blocks.as_flattened(), 16, 32);
    assert_eq!(
        pixels,
        channel_pattern([true; 4], [false; 4], zero_on_edges, [true; 4])
    );
}

fn bc5_blocks(
    endpoint0: u8,
    red_zero_on_edges: [bool; 4],
    green_zero_on_edges: [bool; 4],
) -> [[u8; 16]; 4] {
    let mut blocks = [[0; 16]; 4];
    for index in 0..4 {
        blocks[index][..8].copy_from_slice(&bc4_block(endpoint0, red_zero_on_edges[index]));
        blocks[index][8..].copy_from_slice(&bc4_block(endpoint0, green_zero_on_edges[index]));
    }
    blocks
}

#[test]
fn translated_image_sample_lz_reads_bound_bc5_unorm_texture() {
    let red_zero_on_edges = [true, false, true, false];
    let green_zero_on_edges = [false, true, true, false];
    let blocks = bc5_blocks(255, red_zero_on_edges, green_zero_on_edges);
    let pixels = sample_channel_texture(BcChannelFormat::Bc5Unorm, blocks.as_flattened(), 32, 64);
    assert_eq!(
        pixels,
        channel_pattern([true; 4], [true; 4], red_zero_on_edges, green_zero_on_edges)
    );
}

#[test]
fn translated_image_sample_lz_reads_bound_bc5_snorm_texture() {
    let red_zero_on_edges = [true, false, true, false];
    let green_zero_on_edges = [false, true, true, false];
    let blocks = bc5_blocks(127, red_zero_on_edges, green_zero_on_edges);
    let pixels = sample_channel_texture(BcChannelFormat::Bc5Snorm, blocks.as_flattened(), 32, 64);
    assert_eq!(
        pixels,
        channel_pattern([true; 4], [true; 4], red_zero_on_edges, green_zero_on_edges)
    );
}
