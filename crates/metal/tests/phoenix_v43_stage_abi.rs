// SPDX-License-Identifier: GPL-3.0-or-later
// Original stage-local SGPR witness. No external shader or guest binary.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]
use xenora_metal::{MetalBufferStream, NativeCompute, PreparedPipelineDesc};
use xenora_shader::{
    Architecture, ConstantBuffer, GraphicsAbi, InputRate, PIXEL_ENTRY_POINT, ScalarConstant,
    VERTEX_ENTRY_POINT, VertexAttribute, VertexBuffer, VertexFormat,
    compile_graphics_with_stage_abi,
};

#[test]
fn phoenix_v43_native_stage_local_scalar_readback() {
    // VS v4 <- s8 (red); PS v9 <- s8 (green). Both use the same guest SGPR
    // number but must see separate host streams. Existing authored fixture
    // supplies normal position/parameter exports and interpolation.
    let fixture_vs = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
    let fixture_ps = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");
    assert_eq!(fixture_vs.len(), 20);
    assert_eq!(fixture_ps.len(), 44);
    // v_mov_b32 v4, s8 ; exp pos0 ; exp param0 ; endpgm
    let mut vs = 0x7e080208u32.to_le_bytes().to_vec();
    vs.extend_from_slice(fixture_vs);
    // v_interp fixture, v_mov_b32 v9,s8, then original MRT0 export.
    let mut ps = fixture_ps[..32].to_vec();
    ps.extend_from_slice(&0x7e120208u32.to_le_bytes());
    ps.extend_from_slice(&fixture_ps[32..]);
    let vertex = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 32,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![
            VertexAttribute {
                vgpr: 0,
                buffer: 0,
                offset: 0,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                vgpr: 4,
                buffer: 0,
                offset: 16,
                format: VertexFormat::Float32x4,
            },
        ],
        constant_buffers: vec![ConstantBuffer { slot: 2, size: 4 }],
        scalar_constants: vec![ScalarConstant {
            sgpr: 8,
            slot: 2,
            word: 0,
        }],
        ..GraphicsAbi::default()
    };
    let pixel = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        constant_buffers: vec![ConstantBuffer { slot: 3, size: 4 }],
        scalar_constants: vec![ScalarConstant {
            sgpr: 8,
            slot: 3,
            word: 0,
        }],
        ..GraphicsAbi::default()
    };
    let compiled =
        compile_graphics_with_stage_abi(Architecture::Gfx1030, &vs, &ps, &vertex, &pixel)
            .expect("stage-specific lowering");
    let gpu = NativeCompute::new().expect("Metal device required");
    let prepared = gpu
        .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
            compiled.msl,
            VERTEX_ENTRY_POINT,
            PIXEL_ENTRY_POINT,
        ))
        .unwrap();
    let positions = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]];
    let vertices: Vec<u8> = positions
        .into_iter()
        .flat_map(|p| p.into_iter().chain([0., 0., 0., 1.]))
        .flat_map(f32::to_le_bytes)
        .collect();
    for (r, g, expected) in [
        (1.0f32, 0.0f32, [255u8, 0, 0, 255]),
        (0., 1., [0, 255, 0, 255]),
        (1., 1., [255, 255, 0, 255]),
    ] {
        let rb = r.to_le_bytes();
        let gb = g.to_le_bytes();
        let pixels = gpu
            .render_with_prepared_pipeline(
                &prepared,
                &[MetalBufferStream {
                    slot: 0,
                    bytes: &vertices,
                }],
                &[
                    MetalBufferStream {
                        slot: 2,
                        bytes: &rb,
                    },
                    MetalBufferStream {
                        slot: 3,
                        bytes: &gb,
                    },
                ],
                None,
                3,
                1,
                [2, 2],
                [0, 0, 0, 255],
                None,
                None,
            )
            .unwrap();
        assert_eq!(pixels, expected.repeat(4));
    }
    let mut bad = pixel.clone();
    bad.constant_buffers[0].slot = 0;
    bad.scalar_constants[0].slot = 0;
    assert!(
        compile_graphics_with_stage_abi(Architecture::Gfx1030, &vs, &ps, &vertex, &bad).is_err()
    );
}
