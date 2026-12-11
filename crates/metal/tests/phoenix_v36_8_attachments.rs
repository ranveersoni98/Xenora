// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::{
    DepthCompare, DepthState, MetalBufferStream, NativeCompute, PreparedDepthFormat,
    PreparedPipelineDesc,
};
const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V {float4 pos [[position]];float4 color;};
vertex V v368_vs(uint id [[vertex_id]],constant uint* p [[buffer(0)]],device atomic_uint* fault [[buffer(30)]]){
    if(p[0]!=32||id>2){atomic_fetch_or_explicit(fault,1u,memory_order_relaxed);id=0;}
    float2 pos[3]={float2(-1,-1),float2(3,-1),float2(-1,3)};
    V v;v.pos=float4(pos[id],as_type<float>(p[8]),1);v.color=float4(as_type<float>(p[4]),as_type<float>(p[5]),as_type<float>(p[6]),as_type<float>(p[7]));return v;
}
fragment float4 v368_ps(V v [[stage_in]]){return v.color;}
"#;
fn packet(c: [f32; 4], z: f32) -> Vec<u8> {
    [
        32u32,
        0,
        0,
        0,
        c[0].to_bits(),
        c[1].to_bits(),
        c[2].to_bits(),
        c[3].to_bits(),
        z.to_bits(),
        0,
        0,
        0,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect()
}
#[test]
fn phoenix_v36_8_retained_depth_between_indexed_draws() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let depth = gpu
        .phoenix_v16_place_msaa(8, 8, 1, true, 65536, None)
        .unwrap();
    gpu.phoenix_v18_clear_msaa(&depth, None, Some(1.0), Some(0))
        .unwrap();
    let mut desc = PreparedPipelineDesc::single_rgba8(MSL.into(), "v368_vs", "v368_ps");
    desc.depth_format = PreparedDepthFormat::Depth32FloatStencil8;
    let p = gpu.prepare_render_pipeline(&desc).unwrap();
    let indices = [0u32, 1, 2];
    let state = DepthState {
        compare: DepthCompare::Less,
        write: true,
    };
    let draw = |c: [f32; 4], z: f32, initial: Option<&[u8]>| {
        let packet = packet(c, z);
        gpu.phoenix_v368_render_depth_checked(
            &p,
            MetalBufferStream {
                slot: 0,
                bytes: &packet,
            },
            Some((&indices, 3)),
            3,
            [8, 8],
            [0, 0, 0, 255],
            initial,
            30,
            &depth,
            state,
        )
        .unwrap()
    };
    let red = draw([1., 0., 0., 1.], 0.25, None);
    assert_eq!(&red[144..148], &[255, 0, 0, 255]);
    let blocked = draw([0., 1., 0., 1.], 0.75, Some(&red));
    assert_eq!(blocked, red);
    let green = draw([0., 1., 0., 1.], 0.1, Some(&blocked));
    assert_eq!(&green[144..148], &[0, 255, 0, 255]);
}
#[test]
fn phoenix_v36_8_native_msaa_resolve_and_alpha_placement() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let a = gpu
        .phoenix_v16_place_msaa(8, 8, 1, false, 65536, None)
        .unwrap();
    gpu.phoenix_v18_clear_msaa(&a, Some([255, 0, 0, 127]), None, None)
        .unwrap();
    assert!(gpu.phoenix_v368_resolve_rgba8(&a).is_err());
    let msaa = gpu
        .phoenix_v16_place_msaa(8, 8, 4, false, 4194304, None)
        .unwrap();
    gpu.phoenix_v18_clear_msaa(&msaa, Some([64, 128, 192, 255]), None, None)
        .unwrap();
    let pixels = gpu.phoenix_v368_resolve_rgba8(&msaa).unwrap();
    assert_eq!(pixels.len(), 256);
    assert!(pixels.chunks_exact(4).all(|p| p == [64, 128, 192, 255]));
    // The source samples must survive the resolve.
    assert_eq!(gpu.phoenix_v368_resolve_rgba8(&msaa).unwrap(), pixels);
}
#[test]
fn phoenix_v36_8_native_textured_indexed_readback() {
    use xenora_metal::sampler::MetalSampler;
    use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
    use xenora_texture::{FilterMode, SamplerDesc};
    const SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V{float4 pos [[position]];float2 uv;};
vertex V v368_tv(uint id [[vertex_id]],constant float4* data [[buffer(0)]]){V v;v.pos=data[id*2];v.uv=data[id*2+1].xy;return v;}
fragment float4 v368_tp(V v [[stage_in]],texture2d<float> tex [[texture(0)]],sampler s [[sampler(0)]]){return tex.sample(s,v.uv,level(0.0));}
"#;
    let gpu = NativeCompute::new().unwrap();
    let texels = [
        255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
    ];
    let desc = Rgba8TextureDesc::new(2, 2, 1).unwrap();
    let texture = MetalRgba8Texture::upload(
        gpu.device(),
        desc,
        &[Rgba8MipLevel::new_packed(0, 2, 2, &texels)],
    )
    .unwrap();
    let p = gpu
        .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
            SOURCE.into(),
            "v368_tv",
            "v368_tp",
        ))
        .unwrap();
    let near = MetalSampler::new(gpu.device(), SamplerDesc::nearest_clamp()).unwrap();
    let mut d = SamplerDesc::nearest_clamp();
    d.min_filter = FilterMode::Linear;
    d.mag_filter = FilterMode::Linear;
    let linear = MetalSampler::new(gpu.device(), d).unwrap();
    let indices = [0u32, 1, 2];
    let draw = |u: f32, v: f32, s: &MetalSampler| {
        let data: Vec<u8> = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]]
            .into_iter()
            .flat_map(|p: [f32; 4]| p.into_iter().chain([u, v, 0., 0.]))
            .flat_map(f32::to_le_bytes)
            .collect();
        gpu.render_with_prepared_pipeline(
            &p,
            &[MetalBufferStream {
                slot: 0,
                bytes: &data,
            }],
            &[],
            Some((&indices, 3)),
            3,
            1,
            [8, 8],
            [0, 0, 0, 255],
            None,
            Some((&texture, s)),
        )
        .unwrap()
    };
    assert_eq!(&draw(0.25, 0.25, &near)[144..148], &[255, 0, 0, 255]);
    assert_eq!(&draw(0.75, 0.25, &near)[144..148], &[0, 255, 0, 255]);
    let filtered = draw(0.5, 0.5, &linear);
    assert_eq!(filtered[147], 255);
    assert!(filtered[144..147].iter().all(|v| (127..=128).contains(v)));
}
