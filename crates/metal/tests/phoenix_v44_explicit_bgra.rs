// SPDX-License-Identifier: GPL-3.0-or-later
// Original native BGRA witness using the repository's authored shader fixture.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]
use xenora_metal::{
    MetalBufferStream, NativeCompute, PreparedPipelineDesc, PreparedRenderTargetFormat,
};
use xenora_shader::{
    Architecture, GraphicsAbi, InputRate, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, VertexAttribute,
    VertexBuffer, VertexFormat, compile_graphics_with_stage_abi,
};
#[test]
fn phoenix_v44_explicit_bgra_native_readback() {
    let va = GraphicsAbi {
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
        ..GraphicsAbi::default()
    };
    let vs = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
    let ps = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");
    let compiled = compile_graphics_with_stage_abi(
        Architecture::Gfx1030,
        vs,
        ps,
        &va,
        &GraphicsAbi::default(),
    )
    .expect("translated authored shaders");
    let gpu = NativeCompute::new().expect("native Metal");
    let mut desc =
        PreparedPipelineDesc::single_rgba8(compiled.msl, VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT);
    desc.color_formats[0] = PreparedRenderTargetFormat::from_dxgi(87).unwrap();
    let prepared = gpu.prepare_render_pipeline(&desc).expect("native BGRA PSO");
    let vertices: Vec<u8> = [[-1.0f32, -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]]
        .into_iter()
        .flat_map(|p| p.into_iter().chain([1., 0., 0., 1.]))
        .flat_map(f32::to_le_bytes)
        .collect();
    let input = [MetalBufferStream {
        slot: 0,
        bytes: &vertices,
    }];
    let pixels = gpu
        .render_with_resource_bindings(
            &prepared,
            &input,
            &[],
            None,
            3,
            1,
            [2, 2],
            [0, 0, 0, 255],
            None,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("real native draw");
    assert_eq!(pixels, [0u8, 0, 255, 255].repeat(4));
}
