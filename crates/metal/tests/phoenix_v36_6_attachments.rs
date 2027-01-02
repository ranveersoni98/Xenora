// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::{
    DepthCompare, DepthState, MetalBufferStream, NativeCompute, PhoenixV366DepthDraw,
    PreparedDepthFormat as Z, PreparedPipelineDesc, PreparedRenderTargetFormat as C,
};
const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
vertex V v366_vs(uint id [[vertex_id]], constant float4* data [[buffer(0)]]) {
    float2 p[3]={float2(-1,-1),float2(3,-1),float2(-1,3)};
    V v;v.pos=float4(p[id],data[1].x,1);return v;
}
fragment float4 v366_ps(constant float4* data [[buffer(0)]]) {return data[0];}
"#;
fn packet(color: [f32; 4], z: f32) -> Vec<u8> {
    color
        .into_iter()
        .chain([z, 0., 0., 0.])
        .flat_map(f32::to_le_bytes)
        .collect()
}
fn expected(format: C, red: bool) -> Vec<u8> {
    match format {
        C::Rgba8Unorm | C::Rgba8Srgb => {
            if red {
                vec![255, 0, 0, 255]
            } else {
                vec![0, 255, 0, 255]
            }
        }
        C::Bgra8Unorm | C::Bgra8Srgb => {
            if red {
                vec![0, 0, 255, 255]
            } else {
                vec![0, 255, 0, 255]
            }
        }
        C::R8Unorm => vec![if red { 255 } else { 0 }],
        C::A8Unorm => vec![255],
        C::Rg8Unorm => {
            if red {
                vec![255, 0]
            } else {
                vec![0, 255]
            }
        }
        C::R16Float => vec![0, if red { 60 } else { 0 }],
        C::Rg16Float => {
            if red {
                vec![0, 60, 0, 0]
            } else {
                vec![0, 0, 0, 60]
            }
        }
        C::Rgba16Float => {
            if red {
                vec![0, 60, 0, 0, 0, 0, 0, 60]
            } else {
                vec![0, 0, 0, 60, 0, 0, 0, 60]
            }
        }
        C::Rgb10A2Unorm => (if red { 0xc00003ffu32 } else { 0xc00ffc00u32 })
            .to_le_bytes()
            .to_vec(),
        // Unsigned float exponent 15, zero mantissa, no alpha.
        C::Rg11B10Float => (if red { 0x000003c0u32 } else { 0x001e0000u32 })
            .to_le_bytes()
            .to_vec(),
    }
}
#[test]
fn phoenix_v36_6_native_depth_and_formats() {
    let gpu = NativeCompute::new().expect("native Metal GPU required");
    for dxgi in [28, 29, 87, 91, 10, 24, 26, 61, 34, 49, 54] {
        let format = C::from_dxgi(dxgi).unwrap();
        let mut desc = PreparedPipelineDesc::single_rgba8(MSL, "v366_vs", "v366_ps");
        desc.color_formats[0] = format;
        desc.depth_format = Z::Depth32Float;
        let p = gpu
            .prepare_render_pipeline(&desc)
            .expect("native typed color/depth PSO");
        let same = gpu.prepare_render_pipeline(&desc).unwrap();
        assert!(std::sync::Arc::ptr_eq(&p, &same));
        let red = packet([1., 0., 0., 1.], 0.25);
        let green = packet([0., 1., 0., 1.], 0.75);
        let r = [MetalBufferStream {
            slot: 0,
            bytes: &red,
        }];
        let g = [MetalBufferStream {
            slot: 0,
            bytes: &green,
        }];
        let make = |write| DepthState {
            compare: DepthCompare::Less,
            write,
        };
        let a = PhoenixV366DepthDraw {
            pipeline: &p,
            vertex_buffers: &[],
            constants: &r,
            vertex_count: 3,
            depth: make(true),
        };
        let b = PhoenixV366DepthDraw {
            pipeline: &p,
            vertex_buffers: &[],
            constants: &g,
            vertex_count: 3,
            depth: make(true),
        };
        let (raw, z) = gpu
            .phoenix_v366_depth_pass(
                [8, 8],
                format,
                Z::Depth32Float,
                [0., 0., 0., 1.],
                1.,
                &[a, b],
            )
            .unwrap();
        let bpp = format.phoenix_v366_bpp();
        let center = 36 * bpp;
        assert_eq!(&raw[center..center + bpp], &expected(format, true));
        let z = z.unwrap();
        assert!((z[36] - 0.25).abs() < 1e-6);
        // With depth writes disabled the later green fragment must pass.
        let a = PhoenixV366DepthDraw {
            pipeline: &p,
            vertex_buffers: &[],
            constants: &r,
            vertex_count: 3,
            depth: make(false),
        };
        let b = PhoenixV366DepthDraw {
            pipeline: &p,
            vertex_buffers: &[],
            constants: &g,
            vertex_count: 3,
            depth: make(true),
        };
        let (raw, z) = gpu
            .phoenix_v366_depth_pass(
                [8, 8],
                format,
                Z::Depth32Float,
                [0., 0., 0., 1.],
                1.,
                &[a, b],
            )
            .unwrap();
        assert_eq!(&raw[center..center + bpp], &expected(format, false));
        assert!((z.unwrap()[36] - 0.75).abs() < 1e-6);
        let clear = gpu
            .phoenix_v366_clear_color(format, [8, 8], [1., 0., 0., 1.])
            .unwrap();
        assert_eq!(clear.len(), 64 * bpp);
        assert!(clear.chunks_exact(bpp).all(|x| x == expected(format, true)));
        assert!(
            gpu.phoenix_v366_depth_pass([8, 8], format, Z::Depth32FloatStencil8, [0.; 4], 1., &[])
                .is_err()
        );
    }
}
#[test]
fn phoenix_v36_6_combined_depth_attachment() {
    let gpu = NativeCompute::new().unwrap();
    let mut desc = PreparedPipelineDesc::single_rgba8(MSL, "v366_vs", "v366_ps");
    desc.depth_format = Z::from_dxgi(20).unwrap();
    let p = gpu
        .prepare_render_pipeline(&desc)
        .expect("D32S8 native PSO");
    let red = packet([1., 0., 0., 1.], 0.25);
    let green = packet([0., 1., 0., 1.], 0.75);
    let r = [MetalBufferStream {
        slot: 0,
        bytes: &red,
    }];
    let g = [MetalBufferStream {
        slot: 0,
        bytes: &green,
    }];
    let a = PhoenixV366DepthDraw {
        pipeline: &p,
        vertex_buffers: &[],
        constants: &r,
        vertex_count: 3,
        depth: DepthState {
            compare: DepthCompare::Less,
            write: true,
        },
    };
    let b = PhoenixV366DepthDraw {
        pipeline: &p,
        vertex_buffers: &[],
        constants: &g,
        vertex_count: 3,
        depth: DepthState {
            compare: DepthCompare::Less,
            write: true,
        },
    };
    let (raw, z) = gpu
        .phoenix_v366_depth_pass(
            [8, 8],
            C::Rgba8Unorm,
            Z::Depth32FloatStencil8,
            [0., 0., 0., 1.],
            1.,
            &[a, b],
        )
        .unwrap();
    assert_eq!(&raw[144..148], &[255, 0, 0, 255]);
    assert!(z.is_none());
    // Real native 4x PSO preparation, distinct cache identity. The retained
    // console MSAA resource/resolve path is not wired by this patch.
    desc.sample_count = 4;
    let msaa = gpu
        .prepare_render_pipeline(&desc)
        .expect("4x D32S8 pipeline");
    assert_eq!(msaa.sample_count, 4);
    assert!(!std::sync::Arc::ptr_eq(&p, &msaa));
}
