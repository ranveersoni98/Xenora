// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::{
    ConstantBufferBinding, DepthCompare, DepthState, GraphicsColorFormat, GraphicsColorTarget,
    GraphicsPass, GraphicsPassDraw,
};

use super::{context, native};

const MRT_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

struct VertexOut {
    float4 position [[position]];
    float4 tint;
};

vertex VertexOut mrt_vertex(uint id [[vertex_id]],
                            device const float4 *positions [[buffer(0)]],
                            constant float4 &tint [[buffer(1)]]) {
    VertexOut out;
    out.position = positions[id];
    out.tint = tint;
    return out;
}

struct MrtOut {
    float4 first [[color(0)]];
    float4 second [[color(1)]];
    float4 third [[color(2)]];
    float4 fourth [[color(3)]];
};

fragment MrtOut mrt_fragment(VertexOut in [[stage_in]],
                             constant float4 &base [[buffer(0)]],
                             constant float4 &accent [[buffer(1)]]) {
    MrtOut out;
    out.first = float4(base.r, in.tint.g, base.b, 1.0f);
    out.second = float4(base.r, in.tint.g, 0.5f, 1.0f);
    out.third = float4(accent.r, base.b, in.tint.g, 1.0f);
    out.fourth = float4(accent.g, base.r, in.tint.g, 0.25f);
    return out;
}
";

const CLEAR_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;
vertex float4 clear_vertex(uint id [[vertex_id]],
                           device const float4 *positions [[buffer(0)]]) {
    return positions[id];
}
fragment float4 clear_fragment() {
    return float4(0.0f, 0.0f, 0.0f, 1.0f);
}
";

fn f32x4(values: [f32; 4]) -> [u8; 16] {
    let mut bytes = [0; 16];
    for (index, value) in values.into_iter().enumerate() {
        bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn fullscreen(depth: f32) -> [[f32; 4]; 3] {
    [
        [-1.0, -1.0, depth, 1.0],
        [3.0, -1.0, depth, 1.0],
        [-1.0, 3.0, depth, 1.0],
    ]
}

fn rgba8(pixels: usize, rgba: [u8; 4]) -> Vec<u8> {
    rgba.into_iter().cycle().take(pixels * 4).collect()
}

fn half4(pixels: usize, channels: [u16; 4]) -> Vec<u8> {
    channels
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .cycle()
        .take(pixels * 8)
        .collect()
}

fn targets() -> [GraphicsColorTarget; 4] {
    [
        GraphicsColorTarget {
            format: GraphicsColorFormat::Rgba8Unorm,
            clear: [0.0, 0.0, 0.0, 1.0],
        },
        GraphicsColorTarget {
            format: GraphicsColorFormat::Rgba16Float,
            clear: [0.0, 0.0, 0.0, 1.0],
        },
        GraphicsColorTarget {
            format: GraphicsColorFormat::Rgba8Unorm,
            clear: [0.0, 0.0, 0.0, 1.0],
        },
        GraphicsColorTarget {
            format: GraphicsColorFormat::Rgba16Float,
            clear: [0.0, 0.0, 0.0, 1.0],
        },
    ]
}

fn depth_state() -> DepthState {
    DepthState {
        compare: DepthCompare::Less,
        write: true,
    }
}

#[test]
fn constant_buffers_mrt_and_depth_readback_are_exact() {
    let gpu = context();
    let width = 257;
    let height = 129;
    let pixels = width * height;
    let targets = targets();
    let draws = [
        GraphicsPassDraw {
            positions: fullscreen(0.25),
            depth: depth_state(),
        },
        GraphicsPassDraw {
            positions: fullscreen(0.75),
            depth: depth_state(),
        },
    ];
    let accent = f32x4([1.0, 0.0, 0.0, 1.0]);

    let first_tint = f32x4([0.0, 1.0, 0.0, 1.0]);
    let first_base = f32x4([1.0, 0.0, 0.0, 1.0]);
    let first_vertex = [ConstantBufferBinding {
        slot: 1,
        bytes: &first_tint,
    }];
    let first_fragment = [
        ConstantBufferBinding {
            slot: 0,
            bytes: &first_base,
        },
        ConstantBufferBinding {
            slot: 1,
            bytes: &accent,
        },
    ];
    let first = native(gpu.render_graphics_pass(&GraphicsPass {
        source: MRT_SOURCE,
        entries: ["mrt_vertex", "mrt_fragment"],
        width,
        height,
        color_targets: &targets,
        clear_depth: Some(1.0),
        draws: &draws,
        vertex_constants: &first_vertex,
        fragment_constants: &first_fragment,
    }));

    assert_eq!(first.colors.len(), 4);
    assert_eq!(first.colors[0], rgba8(pixels, [255, 255, 0, 255]));
    assert_eq!(
        first.colors[1],
        half4(pixels, [0x3c00, 0x3c00, 0x3800, 0x3c00])
    );
    assert_eq!(first.colors[2], rgba8(pixels, [255, 0, 255, 255]));
    assert_eq!(
        first.colors[3],
        half4(pixels, [0x0000, 0x3c00, 0x3c00, 0x3400])
    );
    assert_eq!(first.depth, Some(vec![0.25; pixels]));

    // Rebind new contents at the same slots. The second exact output differs in
    // every channel the vertex or fragment constants control, demonstrating
    // that the pass does not cache the first byte contents.
    let second_tint = f32x4([0.0, 0.0, 0.0, 1.0]);
    let second_base = f32x4([0.0, 0.0, 1.0, 1.0]);
    let second_vertex = [ConstantBufferBinding {
        slot: 1,
        bytes: &second_tint,
    }];
    let second_fragment = [
        ConstantBufferBinding {
            slot: 0,
            bytes: &second_base,
        },
        ConstantBufferBinding {
            slot: 1,
            bytes: &accent,
        },
    ];
    let second = native(gpu.render_graphics_pass(&GraphicsPass {
        source: MRT_SOURCE,
        entries: ["mrt_vertex", "mrt_fragment"],
        width,
        height,
        color_targets: &targets,
        clear_depth: Some(1.0),
        draws: &draws,
        vertex_constants: &second_vertex,
        fragment_constants: &second_fragment,
    }));

    assert_eq!(second.colors[0], rgba8(pixels, [0, 0, 255, 255]));
    assert_eq!(
        second.colors[1],
        half4(pixels, [0x0000, 0x0000, 0x3800, 0x3c00])
    );
    assert_eq!(second.colors[2], rgba8(pixels, [255, 255, 0, 255]));
    assert_eq!(
        second.colors[3],
        half4(pixels, [0x0000, 0x0000, 0x0000, 0x3400])
    );
    assert_eq!(second.depth, Some(vec![0.25; pixels]));
}

#[test]
fn graphics_pass_accepts_1920x1080_bounded_clear() {
    let gpu = context();
    let target = [GraphicsColorTarget {
        format: GraphicsColorFormat::Rgba8Unorm,
        clear: [1.0, 0.0, 0.0, 1.0],
    }];
    let output = native(gpu.render_graphics_pass(&GraphicsPass {
        source: CLEAR_SOURCE,
        entries: ["clear_vertex", "clear_fragment"],
        width: 1920,
        height: 1080,
        color_targets: &target,
        clear_depth: None,
        draws: &[],
        vertex_constants: &[],
        fragment_constants: &[],
    }));
    assert_eq!(output.colors[0], rgba8(1920 * 1080, [255, 0, 0, 255]));
    assert_eq!(output.depth, None);
}

#[test]
fn graphics_pass_rejects_out_of_contract_bindings() {
    let gpu = context();
    let target = [GraphicsColorTarget {
        format: GraphicsColorFormat::Rgba8Unorm,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let constant = f32x4([1.0, 1.0, 1.0, 1.0]);
    let base = GraphicsPass {
        source: CLEAR_SOURCE,
        entries: ["clear_vertex", "clear_fragment"],
        width: 4,
        height: 4,
        color_targets: &target,
        clear_depth: None,
        draws: &[],
        vertex_constants: &[],
        fragment_constants: &[],
    };
    let error = gpu
        .render_graphics_pass(&GraphicsPass {
            vertex_constants: &[ConstantBufferBinding {
                slot: 0,
                bytes: &constant,
            }],
            ..base
        })
        .expect_err("vertex constant slot zero is reserved for positions");
    assert_eq!(error.operation, "vertex constant buffer");

    let error = gpu
        .render_graphics_pass(&GraphicsPass {
            draws: &[GraphicsPassDraw {
                positions: fullscreen(0.5),
                depth: depth_state(),
            }],
            ..base
        })
        .expect_err("depth state without depth attachment");
    assert_eq!(error.operation, "graphics pass depth");

    let duplicate = [
        ConstantBufferBinding {
            slot: 0,
            bytes: &constant,
        },
        ConstantBufferBinding {
            slot: 0,
            bytes: &constant,
        },
    ];
    let error = gpu
        .render_graphics_pass(&GraphicsPass {
            fragment_constants: &duplicate,
            ..base
        })
        .expect_err("duplicate fragment constant slot");
    assert_eq!(error.operation, "fragment constant buffer");
}

#[test]
fn reflected_used_constant_buffer_must_be_bound() {
    let gpu = context();
    let targets = [GraphicsColorTarget {
        format: GraphicsColorFormat::Rgba8Unorm,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let draws = [GraphicsPassDraw {
        positions: fullscreen(0.25),
        depth: depth_state(),
    }];
    let tint = f32x4([0.0, 1.0, 0.0, 1.0]);
    let base = f32x4([1.0, 0.0, 0.0, 1.0]);
    let vertex_constants = [ConstantBufferBinding {
        slot: 1,
        bytes: &tint,
    }];
    let fragment_constants = [ConstantBufferBinding {
        slot: 0,
        bytes: &base,
    }];
    let error = gpu
        .render_graphics_pass(&GraphicsPass {
            source: MRT_SOURCE,
            entries: ["mrt_vertex", "mrt_fragment"],
            width: 4,
            height: 4,
            color_targets: &targets,
            clear_depth: Some(1.0),
            draws: &draws,
            vertex_constants: &vertex_constants,
            fragment_constants: &fragment_constants,
        })
        .expect_err("missing reflected fragment constant must fail");
    assert!(
        error
            .to_string()
            .contains("fragment constant buffer slot 1 is used but unbound"),
        "unexpected error: {error}"
    );
}
