// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::sync::Arc;

use xenora_metal::{
    BlendFactor, BlendOperation, BlendState, ColorWriteMask, MetalBufferStream, NativeCompute,
    PreparedBlendAttachment, PreparedDepthFormat, PreparedPipelineDesc, PreparedRenderTargetFormat,
};

const TRIANGLE_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VsOut {
    float4 position [[position]];
    float4 color;
};

vertex VsOut vertex_main(
    const device float4 *positions [[buffer(0)]],
    const device float4 *colors [[buffer(1)]],
    uint vid [[vertex_id]]
) {
    VsOut out;
    out.position = positions[vid];
    out.color = colors[vid];
    return out;
}

fragment float4 fragment_main(VsOut in [[stage_in]]) {
    return in.color;
}
"#;

#[test]
fn prepare_render_pipeline_validates_caches_and_renders() {
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping prepared pipeline test: no Metal device");
        return;
    };

    // 1. Invalid shader source fails cleanly.
    let bad_source = PreparedPipelineDesc::single_rgba8(
        "not valid metal".to_string(),
        "vertex_main",
        "fragment_main",
    );
    assert!(gpu.prepare_render_pipeline(&bad_source).is_err());

    // 2. Missing entry point fails cleanly.
    let bad_entry = PreparedPipelineDesc::single_rgba8(
        TRIANGLE_MSL.to_string(),
        "missing_vertex",
        "fragment_main",
    );
    assert!(gpu.prepare_render_pipeline(&bad_entry).is_err());

    // 3. Incompatible attachment / sample count fails cleanly.
    let mut no_targets = PreparedPipelineDesc::single_rgba8(
        TRIANGLE_MSL.to_string(),
        "vertex_main",
        "fragment_main",
    );
    no_targets.color_formats.clear();
    assert!(gpu.prepare_render_pipeline(&no_targets).is_err());

    let mut bad_samples = PreparedPipelineDesc::single_rgba8(
        TRIANGLE_MSL.to_string(),
        "vertex_main",
        "fragment_main",
    );
    bad_samples.sample_count = 99;
    assert!(gpu.prepare_render_pipeline(&bad_samples).is_err());

    // 4. Valid preparation populates reflection and hits cache on repeat.
    assert_eq!(gpu.prepared_pipeline_cache_len(), 0);
    let desc = PreparedPipelineDesc::single_rgba8(
        TRIANGLE_MSL.to_string(),
        "vertex_main",
        "fragment_main",
    );
    let p1 = gpu
        .prepare_render_pipeline(&desc)
        .expect("prepare pipeline");
    assert_eq!(p1.vertex_buffer_slots, vec![0, 1]);
    assert_eq!(gpu.prepared_pipeline_cache_len(), 1);

    let p2 = gpu.prepare_render_pipeline(&desc).expect("cache hit");
    assert!(Arc::ptr_eq(&p1, &p2));
    assert_eq!(gpu.prepared_pipeline_cache_len(), 1);

    // 5. Different blend/format state misses cache and creates a distinct pipeline.
    let mut blended = desc.clone();
    blended.attachments = vec![PreparedBlendAttachment {
        blend: Some(BlendState {
            source_rgb: BlendFactor::SourceAlpha,
            destination_rgb: BlendFactor::OneMinusSourceAlpha,
            rgb_operation: BlendOperation::Add,
            source_alpha: BlendFactor::One,
            destination_alpha: BlendFactor::Zero,
            alpha_operation: BlendOperation::Add,
        }),
        write_mask: ColorWriteMask::ALL,
    }];
    blended.depth_format = PreparedDepthFormat::Depth32Float;
    let p3 = gpu.prepare_render_pipeline(&blended).expect("cache miss");
    assert!(!Arc::ptr_eq(&p1, &p3));
    assert_eq!(gpu.prepared_pipeline_cache_len(), 2);

    let mut bgra = desc;
    bgra.color_formats = vec![PreparedRenderTargetFormat::Bgra8Unorm];
    let p4 = gpu.prepare_render_pipeline(&bgra).expect("bgra cache miss");
    assert!(!Arc::ptr_eq(&p1, &p4));
    assert_eq!(gpu.prepared_pipeline_cache_len(), 3);

    // 6. Render with prepared pipeline and verify literal pixel readback.
    let positions: [f32; 12] = [
        -1.0, -1.0, 0.0, 1.0, //
        3.0, -1.0, 0.0, 1.0, //
        -1.0, 3.0, 0.0, 1.0, //
    ];
    let colors: [f32; 12] = [
        0.0, 1.0, 0.0, 1.0, //
        0.0, 1.0, 0.0, 1.0, //
        0.0, 1.0, 0.0, 1.0, //
    ];
    let pos_bytes: Vec<u8> = positions.iter().flat_map(|v| v.to_le_bytes()).collect();
    let col_bytes: Vec<u8> = colors.iter().flat_map(|v| v.to_le_bytes()).collect();
    let pixels = gpu
        .render_with_prepared_pipeline(
            &p1,
            &[
                MetalBufferStream {
                    slot: 0,
                    bytes: &pos_bytes,
                },
                MetalBufferStream {
                    slot: 1,
                    bytes: &col_bytes,
                },
            ],
            &[],
            None,
            3,
            1,
            [2, 2],
            [0, 0, 0, 255],
            None,
            None,
        )
        .expect("render with prepared pipeline");
    assert_eq!(pixels, [0, 255, 0, 255].repeat(4));

    // 7. Cache clear drops cached references.
    gpu.clear_prepared_pipeline_cache();
    assert_eq!(gpu.prepared_pipeline_cache_len(), 0);
}

#[test]
fn mixed_parameter_preserves_flat_x_and_interpolates_y() {
    use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};

    // Read PARAM0.x with P0, PARAM0.y with P1/P2 and export (x,y,x,y).
    let pixel: Vec<u8> = [
        0xc80a_0002u32,
        0xc80c_0100,
        0xc80d_0101,
        0xf800_180f,
        0x0302_0302,
        0xbf81_0000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let compiled = compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin"),
        &pixel,
    )
    .unwrap();
    let gpu = NativeCompute::new().expect("Metal device required");
    let pipeline = gpu
        .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
            compiled.msl,
            VERTEX_ENTRY_POINT,
            PIXEL_ENTRY_POINT,
        ))
        .unwrap();
    let positions: Vec<_> = [-1., -1., 0., 1., 3., -1., 0., 1., -1., 3., 0., 1.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let colors: Vec<_> = [1., 0., 0., 1., 0., 1., 0., 1., 0., 0., 0., 1.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let pixels = gpu
        .render_with_prepared_pipeline(
            &pipeline,
            &[
                MetalBufferStream {
                    slot: 0,
                    bytes: &positions,
                },
                MetalBufferStream {
                    slot: 1,
                    bytes: &colors,
                },
            ],
            &[],
            None,
            3,
            1,
            [2, 2],
            [0; 4],
            None,
            None,
        )
        .unwrap();
    // The first vertex supplies flat x=1. With unit w, the second vertex's
    // weight at the two pixel centers is 0.5/4 and 1.5/4 respectively.
    assert_eq!(pixels, [255, 32, 255, 32, 255, 96, 255, 96].repeat(2));
}
