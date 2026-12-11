// SPDX-License-Identifier: GPL-3.0-or-later

//! Software-model geometry and round-trip checks. Measured AMD standard-tile
//! offsets are tested separately in addrlib_measured_standard.rs.

use xenora_texture::{
    BcCopyAlignment, BcFormat, BcTextureDesc, BcTextureLayout, ElementLayout, SwizzleMode,
    TiledSurfaceDesc, TiledSurfaceLayout, detile_to_linear, tile_from_linear,
};

/// Independent GFX10 AddrLib-style reference for a 2D surface with `pipe_bank_xor == 0`.
fn gfx10_ref_tile_dims(swizzle: SwizzleMode, bpp_bytes: usize) -> (usize, usize, usize) {
    let log2_tile = match swizzle {
        SwizzleMode::Linear => return (1, 1, bpp_bytes),
        SwizzleMode::Micro256BS => 8,
        SwizzleMode::Block4KBS => 12,
        SwizzleMode::Block64KBS | SwizzleMode::Block64KBZ => 16,
    };
    let log2_bpp = bpp_bytes.trailing_zeros();
    let elem_bits = log2_tile - log2_bpp;
    let x_bits = elem_bits.div_ceil(2);
    let y_bits = elem_bits / 2;
    (1usize << x_bits, 1usize << y_bits, 1usize << log2_tile)
}

fn gfx10_ref_offset(
    swizzle: SwizzleMode,
    width: usize,
    _height: usize,
    bpp_bytes: usize,
    x: usize,
    y: usize,
) -> usize {
    if swizzle == SwizzleMode::Linear {
        return (y * width + x) * bpp_bytes;
    }
    let (tw, th, tile_bytes) = gfx10_ref_tile_dims(swizzle, bpp_bytes);
    let x_bits = tw.trailing_zeros();
    let y_bits = th.trailing_zeros();
    let tiles_x = width.div_ceil(tw);
    let tile_x = x / tw;
    let tile_y = y / th;
    let lx = x % tw;
    let ly = y % th;

    let mut elem_in_tile = 0usize;
    let mut bit_out = 0u32;
    let max_bits = x_bits.max(y_bits);
    let x_first = !matches!(swizzle, SwizzleMode::Block64KBZ);
    for b in 0..max_bits {
        if x_first {
            if b < x_bits {
                elem_in_tile |= ((lx >> b) & 1) << bit_out;
                bit_out += 1;
            }
            if b < y_bits {
                elem_in_tile |= ((ly >> b) & 1) << bit_out;
                bit_out += 1;
            }
        } else {
            if b < y_bits {
                elem_in_tile |= ((ly >> b) & 1) << bit_out;
                bit_out += 1;
            }
            if b < x_bits {
                elem_in_tile |= ((lx >> b) & 1) << bit_out;
                bit_out += 1;
            }
        }
    }
    (tile_y * tiles_x + tile_x) * tile_bytes + elem_in_tile * bpp_bytes
}

#[test]
fn differential_gfx10_addrlib_surfaces_and_texel_offsets() {
    let cases = [
        // (width, height, element, description)
        (256, 128, ElementLayout::Bpp1, "R8_UNORM 256x128"),
        (131, 67, ElementLayout::Bpp1, "R8_UNORM non-pow2"),
        (64, 64, ElementLayout::Bpp2, "R16_UNORM 64x64"),
        (33, 19, ElementLayout::Bpp4, "RGBA8_UNORM 33x19"),
        (16, 16, ElementLayout::Bpp8, "BC1 64x64 px (16x16 blocks)"),
        (9, 7, ElementLayout::Bpp16, "BC7 36x28 px (9x7 blocks)"),
    ];
    let modes = [
        SwizzleMode::Linear,
        SwizzleMode::Micro256BS,
        SwizzleMode::Block4KBS,
        SwizzleMode::Block64KBS,
        SwizzleMode::Block64KBZ,
    ];

    for (w, h, elem, label) in cases {
        let bpp = elem.bytes();
        for &mode in &modes {
            let desc = TiledSurfaceDesc {
                width: w,
                height: h,
                element: elem,
                swizzle: mode,
                pipe_bank_xor: 0,
            };
            let layout = TiledSurfaceLayout::new(desc).expect(label);
            let (ref_tw, ref_th, ref_tile_bytes) = gfx10_ref_tile_dims(mode, bpp);
            assert_eq!(
                layout.tile_extent_elements(),
                (ref_tw, ref_th),
                "{label} {mode:?}"
            );

            let expected_bytes = if mode == SwizzleMode::Linear {
                w * h * bpp
            } else {
                w.div_ceil(ref_tw) * h.div_ceil(ref_th) * ref_tile_bytes
            };
            assert_eq!(layout.tiled_byte_len(), expected_bytes, "{label} {mode:?}");
            assert_eq!(layout.linear_byte_len(), w * h * bpp, "{label} {mode:?}");

            // Check representative coordinates (corners + odd interior points).
            for &(x, y) in &[
                (0, 0),
                (w - 1, 0),
                (0, h - 1),
                (w - 1, h - 1),
                (w / 2, h / 2),
                ((w / 3).min(w - 1), (h / 3).min(h - 1)),
            ] {
                if matches!(mode, SwizzleMode::Linear | SwizzleMode::Block64KBZ) {
                    assert_eq!(
                        layout.element_offset(x, y).unwrap(),
                        gfx10_ref_offset(mode, w, h, bpp, x, y),
                        "{label} {mode:?} ({x},{y})"
                    );
                }
            }

            // Full tile -> detile byte roundtrip.
            let linear: Vec<u8> = (0..(w * h * bpp))
                .map(|i| ((i * 37) & 0xff) as u8)
                .collect();
            let tiled = tile_from_linear(&linear, desc).unwrap();
            assert_eq!(tiled.len(), expected_bytes);
            let back = detile_to_linear(&tiled, desc).unwrap();
            assert_eq!(back, linear, "roundtrip {label} {mode:?}");
        }
    }
}

#[test]
fn differential_bc_mip_chains_and_arrays_agree_on_alignment_and_sizes() {
    for (format, block_bytes) in [(BcFormat::Bc1, 8usize), (BcFormat::Bc7, 16usize)] {
        let desc = BcTextureDesc {
            width: 64,
            height: 32,
            mips: 4,
            layers: 3,
            format,
        };
        let alignment = BcCopyAlignment {
            row: 256,
            placement: 512,
        };
        let layout = BcTextureLayout::new(desc, alignment).expect("BC mip chain + array");

        // Independently sum 256-byte row-pitch aligned, 512-byte placement aligned footprints.
        let mut cursor = 0usize;
        for layer in 0..3 {
            for mip in 0..4u32 {
                let mw = (64usize >> mip).max(1);
                let mh = (32usize >> mip).max(1);
                let bw = mw.div_ceil(4);
                let bh = mh.div_ceil(4);
                let row_pitch = (bw * block_bytes).div_ceil(256) * 256;
                cursor = cursor.div_ceil(512) * 512;
                let sub = layout.footprint(layer, mip).unwrap();
                assert_eq!(sub.offset, cursor);
                assert_eq!(sub.row_pitch, row_pitch);
                assert_eq!(sub.block_rows, bh);
                cursor += row_pitch * bh;
            }
        }
        assert_eq!(layout.byte_len(), cursor);
    }
}
