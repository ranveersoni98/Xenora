use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_metal::{MTLOrigin, MTLRegion, MTLSize, MTLTexture};
use xenora_metal::NativeCompute;
use xenora_texture::{
    BcAlphaFormat, BcChannelFormat, BcFormat, SwizzleMode, TiledBcTextureDesc,
    TiledBcTextureLayout, TiledBcUpload,
};

use crate::native;

fn formats() -> [BcFormat; 10] {
    [
        BcFormat::Bc1,
        BcFormat::BcAlpha(BcAlphaFormat::Bc2),
        BcFormat::BcAlpha(BcAlphaFormat::Bc3),
        BcFormat::BcChannel(BcChannelFormat::Bc4Unorm),
        BcFormat::BcChannel(BcChannelFormat::Bc4Snorm),
        BcFormat::BcChannel(BcChannelFormat::Bc5Unorm),
        BcFormat::BcChannel(BcChannelFormat::Bc5Snorm),
        BcFormat::Bc6hUfloat,
        BcFormat::Bc6hSfloat,
        BcFormat::Bc7,
    ]
}

fn authored_layout(
    format: BcFormat,
    swizzle: SwizzleMode,
) -> (TiledBcTextureLayout, Vec<u8>, Vec<u8>, usize) {
    let desc = TiledBcTextureDesc {
        width: 13,
        height: 11,
        mips: 4,
        layers: 2,
        format,
        swizzle,
        pipe_bank_xor: 0,
    };
    let layout = TiledBcTextureLayout::new(desc).expect("valid tiled layout");
    // Tile padding starts as a sentinel. Only logical compressed blocks are
    // written, so any padding leakage is immediately visible in the output.
    let mut tiled = vec![0xa5u8; layout.byte_len()];
    let mut linear = vec![0u8; layout.linear_layout().byte_len()];
    let element = format.block_bytes();
    let mut checked_bytes = 0usize;
    for layer in 0..desc.layers {
        for mip in 0..desc.mips {
            let tiled_fp = layout.footprint(layer, mip).expect("tiled footprint");
            let linear_fp = layout
                .linear_layout()
                .footprint(layer, mip)
                .expect("linear footprint");
            assert_eq!(linear_fp.row_pitch, linear_fp.row_bytes);
            let mut level = vec![0u8; tiled_fp.linear_bytes];
            for (index, byte) in level.iter_mut().enumerate() {
                *byte = (index as u8)
                    .wrapping_mul(31)
                    .wrapping_add(layer as u8 * 17)
                    .wrapping_add(mip as u8 * 13)
                    .wrapping_add(element as u8);
            }
            checked_bytes += level.len();
            linear[linear_fp.offset..linear_fp.offset + level.len()].copy_from_slice(&level);
            for y in 0..tiled_fp.block_rows {
                for x in 0..tiled_fp.blocks_x {
                    let block = (y * tiled_fp.blocks_x + x) * element;
                    let dst = tiled_fp.offset
                        + tiled_fp
                            .surface
                            .element_offset(x, y)
                            .expect("in-bounds tiled element");
                    tiled[dst..dst + element].copy_from_slice(&level[block..block + element]);
                }
            }
        }
    }
    (layout, tiled, linear, checked_bytes)
}

#[test]
fn gpu_detile_matches_cpu_bit_for_bit_for_bc_formats_mips_layers_and_odd_sizes() {
    let context = NativeCompute::new().expect("native Metal device and queue");
    let modes = [
        SwizzleMode::Linear,
        SwizzleMode::Micro256BS,
        SwizzleMode::Block4KBS,
        SwizzleMode::Block64KBS,
        SwizzleMode::Block64KBZ,
    ];
    let mut cases = 0usize;
    let mut checked_blocks = 0usize;
    for format in formats() {
        for swizzle in modes {
            let (layout, tiled, expected, checked_bytes) = authored_layout(format, swizzle);
            let upload = TiledBcUpload::new(&layout, &tiled).expect("tiled upload");
            let (actual, report) = native(context.detile_tiled_bc(&upload));
            assert_eq!(
                actual, expected,
                "GPU linear bytes differ for {format:?} {swizzle:?}"
            );
            assert_eq!(report.subresources, 8);
            assert_eq!(report.linear_bytes, expected.len());
            for layer in 0..2 {
                for mip in 0..4 {
                    let cpu = upload.linearize_cpu(layer, mip).expect("CPU linearize");
                    let fp = layout
                        .linear_layout()
                        .footprint(layer, mip)
                        .expect("linear footprint");
                    assert_eq!(
                        &actual[fp.offset..fp.offset + cpu.len()],
                        cpu.as_slice(),
                        "subresource mismatch layer {layer} mip {mip} {format:?} {swizzle:?}"
                    );
                }
            }
            cases += 1;
            checked_blocks += checked_bytes / format.block_bytes();
        }
    }
    assert_eq!(cases, 50);
    assert!(checked_blocks > 500);
}

#[test]
fn repeated_detile_reuses_the_cached_pipeline_and_matches() {
    // The second call must take the cached-pipeline path
    // (`prepare_compute_pipeline` hit) and produce byte-identical
    // output to the first, freshly compiled call.
    let context = NativeCompute::new().expect("native Metal device and queue");
    let (layout, tiled, expected, _) = authored_layout(
        BcFormat::BcAlpha(BcAlphaFormat::Bc3),
        SwizzleMode::Block64KBS,
    );
    let upload = TiledBcUpload::new(&layout, &tiled).expect("tiled upload");
    let (first, first_report) = native(context.detile_tiled_bc(&upload));
    let (second, second_report) = native(context.detile_tiled_bc(&upload));
    assert_eq!(first, expected);
    assert_eq!(second, first);
    assert_eq!(second_report, first_report);
}

#[test]
fn gpu_detiled_complete_mip_array_upload_roundtrips_exact_compressed_bytes() {
    let context = NativeCompute::new().expect("native Metal device and queue");
    for format in formats() {
        let (layout, tiled, expected, _) = authored_layout(format, SwizzleMode::Block4KBS);
        let upload = TiledBcUpload::new(&layout, &tiled).expect("tiled upload");
        let (texture, report) = native(context.upload_tiled_bc(&upload));
        assert_eq!(report.linear_bytes, expected.len());
        let raw = texture.raw();
        assert_eq!(raw.width(), 13);
        assert_eq!(raw.height(), 11);
        assert_eq!(raw.mipmapLevelCount(), 4);
        assert_eq!(raw.arrayLength(), 2);
        for layer in 0..2 {
            for mip in 0..4 {
                let fp = layout
                    .linear_layout()
                    .footprint(layer, mip)
                    .expect("linear footprint");
                let mut readback = vec![0u8; fp.byte_len];
                let region = MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: fp.width,
                        height: fp.height,
                        depth: 1,
                    },
                };
                let bytes_per_row = if fp.block_rows <= 1 { 0 } else { fp.row_pitch };
                // SAFETY: the destination is fp.byte_len bytes and receives
                // exactly the validated compressed rows of this level/slice.
                unsafe {
                    raw.getBytes_bytesPerRow_bytesPerImage_fromRegion_mipmapLevel_slice(
                        NonNull::new(readback.as_mut_ptr().cast::<c_void>()).expect("readback"),
                        bytes_per_row,
                        0,
                        region,
                        mip as usize,
                        layer,
                    );
                }
                assert_eq!(
                    readback,
                    expected[fp.offset..fp.offset + fp.byte_len],
                    "uploaded compressed bytes differ for {format:?} layer {layer} mip {mip}"
                );
            }
        }
    }
}
