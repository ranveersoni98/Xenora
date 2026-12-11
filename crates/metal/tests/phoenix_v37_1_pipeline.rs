// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::{
    BlendFactor as F, BlendOperation as O, BlendState, ColorWriteMask, DepthState,
    MetalBufferStream, NativeCompute, PreparedBlendAttachment, PreparedDepthFormat,
    PreparedPipelineDesc,
};
const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V{float4 p [[position]];float4 c;};
vertex V vs(uint i [[vertex_id]],constant uint* p [[buffer(0)]],device atomic_uint* f [[buffer(30)]]){if(i>2||p[0]!=16){atomic_fetch_or_explicit(f,1u,memory_order_relaxed);i=0;}float2 xy[3]={float2(-1,-1),float2(3,-1),float2(-1,3)};V v;v.p=float4(xy[i],.5,1);v.c=float4(as_type<float>(p[4]),as_type<float>(p[5]),as_type<float>(p[6]),as_type<float>(p[7]));return v;}
fragment float4 ps(V v [[stage_in]]){return v.c;}
"#;
fn packet(c: [f32; 4]) -> Vec<u8> {
    [
        16,
        0,
        0,
        0,
        c[0].to_bits(),
        c[1].to_bits(),
        c[2].to_bits(),
        c[3].to_bits(),
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect()
}
#[test]
fn phoenix_v37_1_native_blend_and_stencil() {
    let gpu = NativeCompute::new().unwrap();
    let z = gpu
        .phoenix_v16_place_msaa(8, 8, 1, true, 65536, None)
        .unwrap();
    gpu.phoenix_v18_clear_msaa(&z, None, Some(1.), Some(7))
        .unwrap();
    let mut d = PreparedPipelineDesc::single_rgba8(MSL.into(), "vs", "ps");
    d.depth_format = PreparedDepthFormat::Depth32FloatStencil8;
    d.attachments[0] = PreparedBlendAttachment {
        blend: Some(BlendState {
            source_rgb: F::SourceAlpha,
            destination_rgb: F::OneMinusSourceAlpha,
            rgb_operation: O::Add,
            source_alpha: F::One,
            destination_alpha: F::Zero,
            alpha_operation: O::Add,
        }),
        write_mask: ColorWriteMask::ALL,
    };
    let p = gpu.prepare_render_pipeline(&d).unwrap();
    let ix = [0u32, 1, 2];
    let draw = |c: [f32; 4], s: [u32; 7], reference: u32, initial: Option<&[u8]>| {
        let bytes = packet(c);
        gpu.phoenix_v371_render_stencil_checked(
            &p,
            MetalBufferStream {
                slot: 0,
                bytes: &bytes,
            },
            Some((&ix, 3)),
            3,
            [8, 8],
            [0, 0, 255, 255],
            initial,
            30,
            &z,
            DepthState::DISABLED,
            s,
            reference,
            [0.0; 4],
        )
        .unwrap()
    };
    let keep_equal = [1, 255, 0, 1, 1, 1, 3];
    let blocked = draw([1., 0., 0., 0.5], keep_equal, 6, None);
    assert!(blocked.chunks_exact(4).all(|p| p == [0, 0, 255, 255]));
    let replace_equal = [1, 255, 255, 1, 1, 3, 3];
    let blended = draw([1., 0., 0., 0.5], replace_equal, 7, Some(&blocked));
    let p = &blended[144..148];
    assert!(
        (127..=128).contains(&p[0])
            && (127..=128).contains(&p[2])
            && p[1] == 0
            && (127..=128).contains(&p[3])
    );
    let inc = [1, 255, 255, 1, 1, 7, 3];
    let _ = draw([0., 0., 0., 0.], inc, 7, Some(&blended));
    let changed = draw([0., 1., 0., 1.], keep_equal, 8, Some(&blended));
    assert_eq!(&changed[144..148], &[0, 255, 0, 255]);
}
