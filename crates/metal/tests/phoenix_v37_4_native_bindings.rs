// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::sampler::MetalSampler;
use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_metal::{
    MetalComputeBufferLayout, MetalResourceStage as Stage, MetalSamplerBinding,
    MetalTextureBinding, NativeCompute, PreparedPipelineDesc, PreparedRenderTargetFormat,
};
use xenora_texture::SamplerDesc;

#[test]
fn phoenix_v37_4_vertex_fragment_multiresource() {
    const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V { float4 p [[position]]; float4 c; };
vertex V vs(uint id [[vertex_id]],texture2d<float> t [[texture(5)]],sampler s [[sampler(3)]]) {
    float2 p[3]={float2(-1,-1),float2(3,-1),float2(-1,3)};
    V o;o.p=float4(p[id],0,1);o.c=t.sample(s,float2(0.5),level(0.0));return o;
}
fragment float4 ps(V i [[stage_in]],texture2d<float> a [[texture(1)]],texture2d<float> b [[texture(6)]],sampler s [[sampler(2)]]) {
    return float4(i.c.r,a.sample(s,float2(0.5)).g,b.sample(s,float2(0.5)).b,1);
}
"#;
    let gpu = NativeCompute::new().expect("Metal device required");
    let upload = |p: &[u8; 4]| {
        MetalRgba8Texture::upload(
            gpu.device(),
            Rgba8TextureDesc::new(1, 1, 1).unwrap(),
            &[Rgba8MipLevel::new_packed(0, 1, 1, p)],
        )
        .unwrap()
    };
    let r = upload(&[17, 0, 0, 255]);
    let g = upload(&[0, 91, 0, 255]);
    let b = upload(&[0, 0, 213, 255]);
    let s = MetalSampler::new(gpu.device(), SamplerDesc::nearest_clamp()).unwrap();
    let mut desc = PreparedPipelineDesc::single_rgba8(MSL.into(), "vs", "ps");
    desc.color_formats = vec![PreparedRenderTargetFormat::Bgra8Unorm];
    let p = gpu.prepare_render_pipeline(&desc).unwrap();
    assert_eq!(p.vertex_texture_slots, vec![5]);
    assert_eq!(p.fragment_texture_slots, vec![1, 6]);
    let textures = [
        MetalTextureBinding {
            stage: Stage::Vertex,
            slot: 5,
            texture: &r,
        },
        MetalTextureBinding {
            stage: Stage::Fragment,
            slot: 1,
            texture: &g,
        },
        MetalTextureBinding {
            stage: Stage::Fragment,
            slot: 6,
            texture: &b,
        },
    ];
    let samplers = [
        MetalSamplerBinding {
            stage: Stage::Vertex,
            slot: 3,
            sampler: &s,
        },
        MetalSamplerBinding {
            stage: Stage::Fragment,
            slot: 2,
            sampler: &s,
        },
    ];
    let draw = |t: &[MetalTextureBinding<'_>], s: &[MetalSamplerBinding<'_>]| {
        gpu.render_with_resource_bindings(
            &p,
            &[],
            &[],
            None,
            3,
            1,
            [4, 4],
            [0, 0, 0, 255],
            None,
            t,
            s,
            None,
            None,
            None,
        )
    };
    let out = draw(&textures, &samplers).unwrap();
    assert_eq!(out, [213, 91, 17, 255].repeat(16));
    assert!(draw(&textures[..2], &samplers).is_err());
    assert!(draw(&[textures[0], textures[1], textures[1]], &samplers).is_err());
    assert!(draw(&textures, &samplers[..1]).is_err());
}

#[test]
fn phoenix_v37_4_compute_multibuffer() {
    const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void add(device const uint* a [[buffer(2)]],device const uint* b [[buffer(5)]],device uint* c [[buffer(9)]],uint3 id [[thread_position_in_grid]]) {
    uint n=id.y*8+id.x;if(n<32)c[n]=a[n]+b[n];
}
"#;
    let gpu = NativeCompute::new().expect("Metal device required");
    let layouts = [
        MetalComputeBufferLayout {
            slot: 2,
            words: 32,
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 5,
            words: 32,
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 9,
            words: 32,
            writable: true,
        },
    ];
    let p = gpu
        .prepare_compute_bindings(MSL, "add", [4, 2, 1], &layouts)
        .unwrap();
    let a: Vec<u32> = (0..32).collect();
    let b: Vec<u32> = (0..32).map(|x| x * 3 + 7).collect();
    let c = [0u32; 32];
    let out = gpu
        .dispatch_compute_bindings(&p, [2, 2, 1], &[(9, &c), (2, &a), (5, &b)])
        .unwrap();
    assert_eq!(
        out,
        vec![(9, (0..32).map(|x| x * 4 + 7).collect::<Vec<u32>>())]
    );
    assert!(
        gpu.dispatch_compute_bindings(&p, [2, 2, 1], &[(9, &c), (2, &a[..31]), (5, &b)])
            .is_err()
    );
    assert!(
        gpu.dispatch_compute_bindings(&p, [2, 2, 1], &[(9, &c), (2, &a), (2, &b)])
            .is_err()
    );
    assert!(
        gpu.dispatch_compute_bindings(&p, [0, 2, 1], &[(9, &c), (2, &a), (5, &b)])
            .is_err()
    );
    assert!(
        gpu.prepare_compute_bindings(MSL, "missing", [4, 2, 1], &layouts)
            .is_err()
    );
}
