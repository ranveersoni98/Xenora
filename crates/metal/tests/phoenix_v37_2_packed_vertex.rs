// Authored native witness: use the very same lowering function as the shader
// emitter; no commercial shader data and no synthetic guest success.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]
use xenora_metal::{MetalBufferStream, NativeCompute, PreparedPipelineDesc};
use xenora_shader::VertexFormat;

#[test]
fn phoenix_v37_2_native_packed_vertex_readback() {
    let gpu = NativeCompute::new().expect("native Metal device required");
    let positions: [f32; 12] = [-1., -1., 0., 1., 3., -1., 0., 1., -1., 3., 0., 1.];
    let position_bytes: Vec<u8> = positions.iter().flat_map(|v| v.to_le_bytes()).collect();
    // All three vertices have an identical packed word. No adjacent word may
    // be used to read G, B or A; incorrect stride/channel logic fails readback.
    for (format, input, expected) in [
        (
            VertexFormat::Unorm8x4,
            [0u8, 64, 191, 255],
            [0u8, 64, 191, 255],
        ),
        (VertexFormat::Uint8x4, [0, 64, 191, 255], [0, 64, 191, 255]),
        (
            VertexFormat::Snorm8x4,
            [128, 0, 127, 255],
            [0, 128, 255, 126],
        ),
        (
            VertexFormat::Sint8x4,
            [128, 0, 127, 255],
            [0, 128, 255, 127],
        ),
    ] {
        let mut expressions = Vec::new();
        for c in 0..4 {
            let e = format.packed_rgba8_component_msl("packed[vid]", c).unwrap();
            expressions.push(match format {
                VertexFormat::Uint8x4 => format!("float(as_type<uint>({e})) / 255.0f"),
                VertexFormat::Sint8x4 => format!("(float(as_type<int>({e})) + 128.0f) / 255.0f"),
                VertexFormat::Snorm8x4 => format!("({e} * 0.5f + 0.5f)"),
                _ => e,
            });
        }
        let source = format!(
            r#"
#include <metal_stdlib>
using namespace metal;
struct VOut {{ float4 pos [[position]]; float4 color; }};
vertex VOut vs_main(device const float4* p [[buffer(0)]],
                   device const uint* packed [[buffer(1)]], uint vid [[vertex_id]]) {{
    VOut out; out.pos=p[vid]; out.color=float4({}); return out;
}}
fragment float4 ps_main(VOut in [[stage_in]]) {{ return in.color; }}
"#,
            expressions.join(",")
        );
        let desc = PreparedPipelineDesc::single_rgba8(source, "vs_main", "ps_main");
        let p = gpu
            .prepare_render_pipeline(&desc)
            .expect("prepare packed input shader");
        let bytes = input.repeat(3);
        let result = gpu
            .render_with_prepared_pipeline(
                &p,
                &[
                    MetalBufferStream {
                        slot: 0,
                        bytes: &position_bytes,
                    },
                    MetalBufferStream {
                        slot: 1,
                        bytes: &bytes,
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
            .expect("packed input draw");
        assert_eq!(result.len(), 16);
        for pixel in result.chunks_exact(4) {
            for c in 0..4 {
                assert!(
                    pixel[c].abs_diff(expected[c]) <= 1,
                    "{format:?}: {pixel:?}, expected {expected:?}"
                );
            }
        }
    }
}
