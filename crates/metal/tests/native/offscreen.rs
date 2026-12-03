use super::context;

const WIDTH: usize = 8;
const HEIGHT: usize = 6;
const RENDER_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

vertex float4 cover_viewport(uint vertex_id [[vertex_id]]) {
    float x = vertex_id == 1u ? 3.0f : -1.0f;
    float y = vertex_id == 2u ? 3.0f : -1.0f;
    return float4(x, y, 0.5f, 1.0f);
}

fragment float4 draw_pattern(float4 position [[position]]) {
    uint x = uint(position.x);
    uint y = uint(position.y);
    if (x == y) {
        discard_fragment();
    }
    return float4(y < 3u, x >= 4u, ((x ^ y) & 1u) != 0u, 1.0f);
}
";

#[test]
fn offscreen_vertex_and_fragment() {
    let pixels = context()
        .render_rgba8(
            RENDER_SOURCE,
            ["cover_viewport", "draw_pattern"],
            &[[0.0; 4]; 3],
            &[[0.0; 4]; 3],
            [WIDTH, HEIGHT],
            [255, 255, 0, 255],
        )
        .expect("draw native offscreen fixture");
    assert_eq!(pixels.len(), WIDTH * HEIGHT * 4);
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let x = index % WIDTH;
        let y = index / WIDTH;
        let expected = if x == y {
            [255, 255, 0, 255]
        } else {
            [
                if y < 3 { 255 } else { 0 },
                if x >= 4 { 255 } else { 0 },
                if (x + y) % 2 == 1 { 255 } else { 0 },
                255,
            ]
        };
        assert_eq!(*pixel, expected, "pixel ({x}, {y})");
    }
    println!("checked {} RGBA8 pixels", WIDTH * HEIGHT);
}

const MISSING_TEXTURE_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

vertex float4 cover_viewport(uint vertex_id [[vertex_id]]) {
    float x = vertex_id == 1u ? 3.0f : -1.0f;
    float y = vertex_id == 2u ? 3.0f : -1.0f;
    return float4(x, y, 0.5f, 1.0f);
}

fragment float4 draw_sample(texture2d<float> image [[texture(0)]],
                            sampler samp [[sampler(0)]]) {
    return image.sample(samp, float2(0.5f));
}
";

const EXTRA_VERTEX_BUFFER_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

vertex float4 cover_viewport(uint vertex_id [[vertex_id]],
                             device const float4 *positions [[buffer(0)]],
                             device const float4 *extra [[buffer(2)]]) {
    return positions[vertex_id] + extra[0];
}

fragment float4 draw_pattern() {
    return float4(1.0f);
}
";

/// A used texture/sampler must actually be bound. Reflection rejects this
/// before a render encoder is created when the un-sampled entry point is used.
#[test]
fn reflection_rejects_unbound_sampled_texture() {
    let error = context()
        .render_rgba8(
            MISSING_TEXTURE_SOURCE,
            ["cover_viewport", "draw_sample"],
            &[[0.0; 4]; 3],
            &[[0.0; 4]; 3],
            [WIDTH, HEIGHT],
            [0, 0, 0, 255],
        )
        .expect_err("unbound sampled texture must fail reflection validation");
    let message = error.to_string();
    assert!(
        message.contains("fragment binding")
            && message.contains("outside the bound texture/sampler contract"),
        "unexpected error: {message}"
    );
}

/// Vertex reflection likewise rejects a used resource outside the fixed
/// positions/colors slots instead of relying on runtime validation faults.
#[test]
fn reflection_rejects_vertex_buffer_outside_contract() {
    let error = context()
        .render_rgba8(
            EXTRA_VERTEX_BUFFER_SOURCE,
            ["cover_viewport", "draw_pattern"],
            &[[0.0; 4]; 3],
            &[[0.0; 4]; 3],
            [WIDTH, HEIGHT],
            [0, 0, 0, 255],
        )
        .expect_err("extra vertex buffer must fail reflection validation");
    let message = error.to_string();
    assert!(
        message.contains("vertex binding 2")
            && message.contains("outside the position/color buffer contract"),
        "unexpected error: {message}"
    );
}
