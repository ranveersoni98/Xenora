// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(feature = "gpu-tests", target_os = "macos", target_arch = "aarch64"))]

use xenora_metal::{MetalBufferStream, NativeCompute};
use xenora_shader::{Architecture::Gfx1030, GraphicsAbi, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT};

const VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
const PS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");
const ENTRIES: [&str; 2] = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
const POSITIONS: [[f32; 4]; 3] = [[-1., -1., 0., 1.], [6., -2., 0., 2.], [-1., 3., 0., 1.]];
const COLORS: [[f32; 4]; 3] = [[1., 0., 0., 1.], [0., 1., 0., 1.], [0., 0., 1., 1.]];

#[test]
fn compute_air_matches_zeroed_msl_and_wrapping_addition() {
    let gpu = NativeCompute::new().unwrap();
    let air = gpu.probe_compute_air().unwrap();
    let add: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");
    let input: Vec<_> = (0..257u32).map(|x| x.wrapping_mul(0xdead_beef)).collect();
    for code in [
        add,
        include_bytes!("../../../fixtures/rdna2/shifts.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-integer.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-int-ternary.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-subdword-load.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-subdword-store.bin"),
    ] {
        let reference = xenora_shader::compile(Gfx1030, code).unwrap();
        let expected = gpu
            .run_words_zeroed(&reference.msl, xenora_shader::ENTRY_POINT, &input)
            .unwrap();
        let actual = air.run_words(Gfx1030, code, &input).unwrap();
        assert_eq!(actual, expected);
        if code == add {
            for (out, x) in actual.iter().zip(&input) {
                assert_eq!(*out, x.wrapping_add(0x1234_5678));
            }
        }
    }
    assert!(air.run_words(Gfx1030, add, &[]).is_err());
    assert!(air.run_words(Gfx1030, add, &[0; 4097]).is_err());
    assert!(
        air.run_words(
            Gfx1030,
            include_bytes!("../../../fixtures/rdna2/vop3-half-conversion.bin"),
            &input
        )
        .is_err()
    );
}

#[test]
#[ignore = "exhaustive native conversion readback over all binary32 patterns"]
fn compute_air_half_exhaustive() {
    let gpu = NativeCompute::new().unwrap();
    let mut air = gpu.probe_compute_air().unwrap();
    air.verify_half().unwrap();
    let code = include_bytes!("../../../fixtures/rdna2/vop3-half-conversion.bin");
    let reference = xenora_shader::compile(Gfx1030, code).unwrap();
    let input = [0, 1, 0x8000, 0x7c00, 0x7e00, 0xffff, 0x3f80_0000];
    assert_eq!(
        air.run_words(Gfx1030, code, &input).unwrap(),
        gpu.run_words_zeroed(&reference.msl, xenora_shader::ENTRY_POINT, &input)
            .unwrap()
    );
}

#[test]
fn native_air_link_and_readback_match_reference_msl() {
    let gpu = NativeCompute::new().unwrap();
    let target = gpu.probe_graphics_air().unwrap();
    // PARAM0.x read as P0 into v8 and as perspective into v9.
    let mixed: Vec<u8> = [
        0xc822_0002u32,
        0xc824_0000,
        0xc825_0001,
        0xf800_180f,
        0x0809_0908,
        0xbf81_0000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    for (vs, ps, count) in [
        (VS, PS, 1),
        (VS, mixed.as_slice(), 1),
        (
            VS,
            include_bytes!("../../../fixtures/rdna2/x9-int-ps.bin").as_slice(),
            1,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/x9-multivarying-vs.bin").as_slice(),
            include_bytes!("../../../fixtures/rdna2/x9-multivarying-ps.bin").as_slice(),
            1,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/x9-transform-vs.bin").as_slice(),
            include_bytes!("../../../fixtures/rdna2/x9-mrt-ps.bin").as_slice(),
            3,
        ),
    ] {
        let pair = target.compile(Gfx1030, vs, ps).unwrap();
        let expected = gpu
            .render_rgba8_mrt(
                &pair.reference.msl,
                ENTRIES,
                &POSITIONS,
                &COLORS,
                [8, 8],
                [0; 4],
                count,
            )
            .unwrap();
        let actual = gpu
            .render_air_rgba8(&pair, &POSITIONS, &COLORS, [8, 8], [0; 4])
            .unwrap();
        assert_eq!(actual, expected);
        assert!(actual.iter().all(|image| image.iter().any(|&v| v != 0)));
        if ps == mixed.as_slice() {
            assert!(
                actual[0]
                    .chunks_exact(4)
                    .all(|p| p[0] == 255 && p[3] == 255)
            );
            assert_ne!(actual[0][1], actual[0][253]);
        }
    }
}

#[test]
fn explicit_stream_slots_are_bound_and_short_inputs_rejected() {
    let gpu = NativeCompute::new().unwrap();
    let target = gpu.probe_graphics_air().unwrap();
    let mut abi = GraphicsAbi::synthetic();
    abi.vertex_buffers[1].slot = 5;
    abi.vertex_attributes[1].buffer = 5;
    let pair = target
        .compile_with_stage_abi(Gfx1030, VS, PS, &abi, &abi, None)
        .unwrap();
    let bytes = |values: [[f32; 4]; 3]| {
        values
            .into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let positions = bytes(POSITIONS);
    let colors = bytes(COLORS);
    let mut streams = [
        MetalBufferStream {
            slot: 0,
            bytes: &positions,
        },
        MetalBufferStream {
            slot: 5,
            bytes: &colors,
        },
    ];
    let expected = gpu
        .render_geometry_rgba8(
            &pair.reference.msl,
            ENTRIES,
            &streams,
            &[],
            3,
            [8, 8],
            [0; 4],
            None,
        )
        .unwrap();
    let actual = gpu
        .render_air_geometry_rgba8(&pair, &streams, &[], 3, [8, 8], [0; 4])
        .unwrap();
    assert_eq!(actual[0], expected);
    streams[1].bytes = &colors[..44];
    assert!(
        gpu.render_air_geometry_rgba8(&pair, &streams, &[], 3, [8, 8], [0; 4])
            .is_err()
    );
}
