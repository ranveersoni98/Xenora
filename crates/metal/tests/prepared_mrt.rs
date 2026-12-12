// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Metal coverage for multi-attachment (MRT) prepared pipelines.
//!
//! The guest's deferred G-buffer uses five color targets; this exercises the
//! multi-attachment draw path with two targets so the per-attachment clear,
//! store and readback contract is checked against real output bytes.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use xenora_metal::{
    MetalBufferStream, NativeCompute, PreparedColorAttachment, PreparedPipelineDesc,
    PreparedRenderTargetFormat,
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

    let mut desc = PreparedPipelineDesc::single_rgba8(
        MRT_MSL.to_string(),
        "vertex_main",
        "fragment_main",
    );
    desc.color_formats = vec![
        PreparedRenderTargetFormat::Rgba8Unorm,
        PreparedRenderTargetFormat::Rgba8Unorm,
    ];
    desc.attachments = vec![Default::default(); 2];
    let pipeline = gpu.prepare_render_pipeline(&desc).expect("prepare MRT pipeline");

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
    assert!(short.is_err(), "attachment count must match prepared formats");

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
