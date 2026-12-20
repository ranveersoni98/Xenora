// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Metal coverage for multi-attachment (MRT) prepared pipelines.
//!
//! Synthetic two- and five-target draws cover attachment ordering, format
//! conversion, readback and a second draw consuming those output bytes.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use xenora_metal::{
    MetalBufferStream, NativeCompute, PreparedBatchDraw, PreparedColorAttachment,
    PreparedPipelineDesc, PreparedRenderPipeline, PreparedRenderTargetFormat,
};

const MRT_MSL: &str = r#"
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

struct MrtOut {
    float4 color0 [[color(0)]];
    float4 color1 [[color(1)]];
};

fragment MrtOut fragment_main(VsOut in [[stage_in]]) {
    MrtOut out;
    out.color0 = in.color;
    out.color1 = float4(1.0 - in.color.r, 0.0, 0.0, 1.0);
    return out;
}
"#;

#[test]
fn mrt_draw_writes_each_color_attachment_independently() {
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping MRT test: no Metal device");
        return;
    };

    let mut desc =
        PreparedPipelineDesc::single_rgba8(MRT_MSL.to_string(), "vertex_main", "fragment_main");
    desc.color_formats = vec![
        PreparedRenderTargetFormat::Rgba8Unorm,
        PreparedRenderTargetFormat::Rgba8Unorm,
    ];
    desc.attachments = vec![Default::default(); 2];
    let pipeline = gpu
        .prepare_render_pipeline(&desc)
        .expect("prepare MRT pipeline");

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
    let buffers = [
        MetalBufferStream {
            slot: 0,
            bytes: &pos_bytes,
        },
        MetalBufferStream {
            slot: 1,
            bytes: &col_bytes,
        },
    ];
    let attachments = [
        PreparedColorAttachment::cleared([0, 0, 0, 255]),
        PreparedColorAttachment::cleared([9, 9, 9, 255]),
    ];
    let out = gpu
        .render_with_prepared_color_targets(
            &pipeline,
            &buffers,
            &[],
            None,
            3,
            1,
            [2, 2],
            &attachments,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("MRT draw");
    assert_eq!(out.len(), 2, "one buffer per color attachment");
    // Attachment 0 carries the vertex color, attachment 1 the derived value.
    assert_eq!(out[0], [0, 255, 0, 255].repeat(4));
    assert_eq!(out[1], [255, 0, 0, 255].repeat(4));

    // The attachment list is positional: too few targets must not render into
    // a shifted set of attachments.
    let short = gpu.render_with_prepared_color_targets(
        &pipeline,
        &buffers,
        &[],
        None,
        3,
        1,
        [2, 2],
        &attachments[..1],
        &[],
        &[],
        None,
        None,
        None,
    );
    assert!(
        short.is_err(),
        "attachment count must match prepared formats"
    );

    // A seeded attachment keeps its prior content where the draw does not
    // write, and a clear color is only applied to fresh attachments.
    let seed = vec![7u8; 2 * 2 * 4];
    let seeded = [
        PreparedColorAttachment {
            clear: [0, 0, 0, 255],
            initial: Some(&seed),
            retained: None,
        },
        PreparedColorAttachment::cleared([9, 9, 9, 255]),
    ];
    let out = gpu
        .render_with_prepared_color_targets(
            &pipeline,
            &buffers,
            &[],
            None,
            3,
            1,
            [2, 2],
            &seeded,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("seeded MRT draw");
    assert_eq!(out[0], [0, 255, 0, 255].repeat(4));
    assert_eq!(out[1], [255, 0, 0, 255].repeat(4));
}

#[test]
fn translated_five_target_draw_preserves_guest_color_order() {
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping translated MRT test: no Metal device");
        return;
    };
    // Keep the fixture's v8=1, v9=0 and first two exports. Move DONE to MRT4.
    let mut ps = include_bytes!("../../../fixtures/rdna2/x9-mrt-ps.bin")[..24].to_vec();
    for word in [
        0xf800_102fu32,
        0x0808_0909, // blue
        0xf800_103f,
        0x0809_0808, // yellow
        0xf800_184f,
        0x0808_0908, // magenta
        0xbf81_0000,
    ] {
        ps.extend(word.to_le_bytes());
    }
    let shader = xenora_shader::compile_graphics(
        xenora_shader::Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-constant-vs.bin"),
        &ps,
    )
    .unwrap();
    let mut desc = PreparedPipelineDesc::single_rgba8(shader.msl, "xenora_vertex", "xenora_pixel");
    desc.color_formats = vec![PreparedRenderTargetFormat::Rgba8Unorm; 5];
    desc.attachments = vec![Default::default(); 5];
    let pipeline = gpu.prepare_render_pipeline(&desc).unwrap();
    let positions = [-1f32, -1., 0., 1., 3., -1., 0., 1., -1., 3., 0., 1.];
    let bytes: Vec<_> = positions.into_iter().flat_map(f32::to_le_bytes).collect();
    let buffers = [
        MetalBufferStream {
            slot: 0,
            bytes: &bytes,
        },
        MetalBufferStream {
            slot: 1,
            bytes: &[0; 48],
        },
    ];
    let targets = [(); 5].map(|_| PreparedColorAttachment::cleared([0; 4]));
    let out = gpu
        .render_with_prepared_color_targets(
            &pipeline,
            &buffers,
            &[],
            None,
            3,
            1,
            [2, 2],
            &targets,
            &[],
            &[],
            None,
            None,
            None,
        )
        .unwrap();
    let expected = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 0, 255],
        [255, 0, 255, 255],
    ];
    assert_eq!(out.len(), expected.len());
    for (i, rgba) in expected.iter().enumerate() {
        assert_eq!(out[i], rgba.repeat(4), "MRT{i}");
    }
}

#[test]
fn mixed_srgb_and_linear_targets_feed_a_second_pass() {
    use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
    use xenora_metal::{MetalResourceStage, MetalTextureBinding};

    const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

vertex float4 fullscreen(uint id [[vertex_id]]) {
    float2 p[] = {float2(-1,-1), float2(3,-1), float2(-1,3)};
    return float4(p[id], 0, 1);
}

struct Targets {
    float4 a [[color(0)]];
    float4 b [[color(1)]];
    float4 c [[color(2)]];
    float4 d [[color(3)]];
    float4 e [[color(4)]];
};

fragment Targets produce(float4 p [[position]]) {
    // Linear-light value of sRGB code 128.
    Targets t;
    t.a = float4(0.2158605f, 0, 0, 1);
    t.b = float4(0, 17.0f / 255, 0, 1);
    t.c = float4(0, 0, 31.0f / 255, 1);
    t.d = float4(0, p.x < 1 ? 0 : 0.5f, 0, 1);
    t.e = float4(0, 0, p.y < 1 ? 0 : 0.5f, 1);
    return t;
}

fragment float4 composite(float4 p [[position]],
    texture2d<float, access::read> a [[texture(0)]],
    texture2d<float, access::read> b [[texture(1)]],
    texture2d<float, access::read> c [[texture(2)]],
    texture2d<float, access::read> d [[texture(3)]],
    texture2d<float, access::read> e [[texture(4)]]) {
    uint2 xy = uint2(p.xy);
    return float4(a.read(xy).r, b.read(xy).g + d.read(xy).g,
                  c.read(xy).b + e.read(xy).b, 1);
}
"#;
    let gpu = NativeCompute::new().expect("Metal device required for mixed MRT test");
    let mut desc = PreparedPipelineDesc::single_rgba8(MSL, "fullscreen", "produce");
    desc.color_formats = [29, 28, 28, 28, 28]
        .map(|dxgi| PreparedRenderTargetFormat::from_dxgi(dxgi).unwrap())
        .to_vec();
    desc.attachments = vec![Default::default(); 5];
    let producer = gpu.prepare_render_pipeline(&desc).unwrap();
    let targets = [(); 5].map(|_| PreparedColorAttachment::cleared([0; 4]));
    let outputs = gpu
        .render_with_prepared_color_targets(
            &producer,
            &[],
            &[],
            None,
            3,
            1,
            [2, 2],
            &targets,
            &[],
            &[],
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(outputs.len(), 5);
    assert_eq!(outputs[0], [128, 0, 0, 255].repeat(4));
    assert_eq!(outputs[1], [0, 17, 0, 255].repeat(4));
    assert_eq!(outputs[2], [0, 0, 31, 255].repeat(4));
    assert_eq!(outputs[3], [0, 0, 0, 255, 0, 128, 0, 255].repeat(2));
    assert_eq!(
        outputs[4],
        [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 128, 255, 0, 0, 128, 255]
    );

    // Re-upload the stored bytes as UNORM. This checks encoded sRGB bytes
    // across a readback boundary, not a retained sRGB texture view.
    let textures: Vec<_> = outputs
        .iter()
        .map(|bytes| {
            MetalRgba8Texture::upload(
                gpu.device(),
                Rgba8TextureDesc::new(2, 2, 1).unwrap(),
                &[Rgba8MipLevel::new_packed(0, 2, 2, bytes)],
            )
            .unwrap()
        })
        .collect();
    let bindings: Vec<_> = textures
        .iter()
        .enumerate()
        .map(|(slot, texture)| MetalTextureBinding {
            stage: MetalResourceStage::Fragment,
            slot: slot as u8,
            texture,
        })
        .collect();
    let consumer = gpu
        .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
            std::sync::Arc::from(MSL),
            "fullscreen",
            "composite",
        ))
        .unwrap();
    let pixels = gpu
        .render_with_resource_bindings(
            &consumer,
            &[],
            &[],
            None,
            3,
            1,
            [2, 2],
            [0; 4],
            None,
            &bindings,
            &[],
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        pixels,
        [
            128, 17, 31, 255, 128, 145, 31, 255, 128, 17, 159, 255, 128, 145, 159, 255,
        ]
    );
}

#[test]
fn wave64_sparse_mrt_preserves_lane_order_and_packed_halves() {
    use xenora_metal::MetalComputeBufferLayout;
    use xenora_shader::phoenix_v36_wave::{
        Abi, ENTRY, FragmentWaveAbi, RuntimeWaveAbi, compile_fragment_mrt_runtime,
    };
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping Wave64 MRT test: no Metal device");
        return;
    };
    let abi = FragmentWaveAbi {
        runtime: RuntimeWaveAbi {
            base: Abi::position(64, 0),
            vgprs: vec![0],
            raw_buffers: vec![],
        },
        interpolants: vec![],
    };
    let code: Vec<_> = [0xf800_147fu32, 0, 0xf800_184f, 0, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let program = compile_fragment_mrt_runtime(&code, &abi).unwrap();
    // Each word carries half(1) or half(2) in its high half and half(0) below.
    let values: Vec<_> = (0..64)
        .map(|i| if i % 2 == 0 { 0x3c00_0000 } else { 0x4000_0000 })
        .collect();
    let input = abi.packet(&values, &[], &[], &[]).unwrap();
    let layouts = [
        MetalComputeBufferLayout {
            slot: 0,
            words: input.len(),
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 1,
            words: 512,
            writable: true,
        },
    ];
    let prepared = gpu
        .prepare_compute_bindings(&program.msl, ENTRY, [64, 1, 1], &layouts)
        .unwrap();
    let output = vec![f32::NAN.to_bits(); 512];
    let result = gpu
        .dispatch_compute_bindings(&prepared, [1, 1, 1], &[(0, &input), (1, &output)])
        .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, 1);
    let full = program.read_target(&result[0].1, 4).unwrap();
    let half = program.read_target(&result[0].1, 7).unwrap();
    for i in 0..64 {
        assert_eq!(full[i], [f32::from_bits(values[i]); 4]);
        let v = if i % 2 == 0 { 1.0 } else { 2.0 };
        assert_eq!(half[i], [0.0, v, 0.0, v]);
    }
}

/// Build one batch draw for a stripe of the target.
fn stripe_draw<'a>(
    pipeline: &'a PreparedRenderPipeline,
    vertex: &'a [MetalBufferStream<'a>],
    constants: &'a [MetalBufferStream<'a>],
    attachments: &'a [PreparedColorAttachment<'a>],
) -> PreparedBatchDraw<'a> {
    PreparedBatchDraw {
        prepared: pipeline,
        vertex_buffers: vertex,
        constants,
        indices: None,
        vertex_count: 6,
        instance_count: 1,
        extent: [8, 8],
        attachments,
        textures: &[],
        samplers: &[],
        depth: None,
        stencil: None,
        blend_color: [0.0; 4],
        order_sensitive: true,
    }
}

/// Serial draw batching: consecutive same-pass draws into one retained target
/// share one command buffer, one render encoder, one commit and one wait, and
/// the resulting pixels equal the per-draw path's.
#[test]
fn serial_batch_uses_one_command_buffer_and_wait_per_pass() {
    const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VsOut {
    float4 position [[position]];
    float4 color;
};

vertex VsOut vs(const device float4 *positions [[buffer(0)]],
                const device float4 *color [[buffer(1)]],
                uint vid [[vertex_id]]) {
    VsOut out;
    out.position = positions[vid];
    out.color = color[0];
    return out;
}

fragment float4 fs(VsOut in [[stage_in]]) {
    return in.color;
}
"#;
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping serial batch test: no Metal device");
        return;
    };
    let pipeline = gpu
        .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
            MSL.to_string(),
            "vs",
            "fs",
        ))
        .expect("prepare stripe pipeline");
    // Two 8x8 single-sample RGBA8 placement targets: batch and per-draw.
    let batch_target = gpu
        .phoenix_v370_place_typed(8, 8, 1, false, 8 * 8 * 4, None, 28, 1)
        .expect("batch target");
    let serial_target = gpu
        .phoenix_v370_place_typed(8, 8, 1, false, 8 * 8 * 4, None, 28, 1)
        .expect("serial target");
    let batch_attachments = [PreparedColorAttachment {
        clear: [0; 4],
        initial: None,
        retained: Some(batch_target.checked_color_target().unwrap()),
    }];

    // Four vertical two-pixel stripes, one draw each, covering the target.
    let colors: [[f32; 4]; 4] = [
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
        [1.0, 1.0, 0.0, 1.0],
    ];
    let mut positions: Vec<Vec<u8>> = Vec::new();
    let mut color_bytes: Vec<Vec<u8>> = Vec::new();
    for (stripe, color) in colors.iter().enumerate() {
        let x0 = -1.0 + 0.5 * stripe as f32;
        let x1 = x0 + 0.5;
        let quad = [
            [x0, -1.0, 0.0, 1.0],
            [x0, 1.0, 0.0, 1.0],
            [x1, -1.0, 0.0, 1.0],
            [x1, -1.0, 0.0, 1.0],
            [x0, 1.0, 0.0, 1.0],
            [x1, 1.0, 0.0, 1.0],
        ];
        positions.push(
            quad.iter()
                .flat_map(|vertex| vertex.iter().flat_map(|value| value.to_le_bytes()))
                .collect(),
        );
        color_bytes.push(color.iter().flat_map(|value| value.to_le_bytes()).collect());
    }
    let vertex_streams: Vec<[MetalBufferStream<'_>; 1]> = positions
        .iter()
        .map(|bytes| [MetalBufferStream { slot: 0, bytes }])
        .collect();
    let constant_streams: Vec<[MetalBufferStream<'_>; 1]> = color_bytes
        .iter()
        .map(|bytes| [MetalBufferStream { slot: 1, bytes }])
        .collect();

    let draws: Vec<PreparedBatchDraw<'_>> = (0..4)
        .map(|i| {
            stripe_draw(
                &pipeline,
                &vertex_streams[i],
                &constant_streams[i],
                &batch_attachments,
            )
        })
        .collect();
    let before = gpu.prepared_batch_encode_stats();
    gpu.render_prepared_batch(&draws).expect("batched draws");
    let after = gpu.prepared_batch_encode_stats();
    // One same-pass group: exactly one command buffer, one commit, one wait.
    assert_eq!(
        (after.0 - before.0, after.1 - before.1, after.2 - before.2),
        (1, 1, 1),
        "four same-pass draws must encode as one command buffer and one wait"
    );

    // Per-draw reference through the synchronous single-draw path.
    let serial_texture = serial_target.checked_color_target().unwrap();
    for i in 0..4 {
        gpu.render_with_prepared_pipeline_into_texture(
            &pipeline,
            &vertex_streams[i],
            &constant_streams[i],
            None,
            6,
            1,
            [8, 8],
            None,
            serial_texture,
        )
        .expect("serial draw");
    }

    let batched = gpu.phoenix_v370_read_color(&batch_target).unwrap();
    let serial = gpu.phoenix_v370_read_color(&serial_target).unwrap();
    assert_eq!(batched, serial, "batching must not change pixels");
    // And the stripes landed where the geometry says they should.
    let expected_color = |x: usize| -> [u8; 4] {
        match x / 2 {
            0 => [255, 0, 0, 255],
            1 => [0, 255, 0, 255],
            2 => [0, 0, 255, 255],
            _ => [255, 255, 0, 255],
        }
    };
    for y in 0..8 {
        for x in 0..8 {
            let at = (y * 8 + x) * 4;
            assert_eq!(
                &batched[at..at + 4],
                &expected_color(x),
                "stripe pixel ({x},{y})"
            );
        }
    }
}
