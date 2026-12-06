// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Metal known-answer tests for the bounded SM5 raster contract.
//! Coverage, depth comparison/quantization, blend factors and filtering are
//! derived from the public D3D11.3 functional specification, sections 3.2,
//! 7.18, 15 and 17, and D3D11_TEXTURE_ADDRESS_MODE.
#![cfg(feature = "gpu-tests")]

use xenora_dxbc::{
    container::Container,
    decode::Shader,
    interp::{
        AddressMode, AlphaBlend, BlendState, Compare, CullMode, DepthAttachment, DepthFormat,
        Filter, RasterInputs, RasterResult, RasterState, SamplerState, Texture, render_bound,
    },
    msl::graphics_msl_bound,
};
use xenora_metal::{
    BlendFactor, BlendOperation, BlendState as MetalBlend, ColorWriteMask, DepthCompare,
    DxbcCullMode, NativeCompute, dxbc as metal,
};
use xenora_texture::{AddressMode as MetalAddress, FilterMode, SamplerDesc};

const EXTENT: [usize; 2] = [4, 4];
const PIXELS: usize = 16;

// Two triangles cover a 4x4 viewport; their diagonal crosses sample centers.
const QUAD: [[f32; 4]; 6] = [
    [-1., 1., 0.25, 1.],
    [1., 1., 0.25, 1.],
    [-1., -1., 0.25, 1.],
    [1., 1., 0.25, 1.],
    [1., -1., 0.25, 1.],
    [-1., -1., 0.25, 1.],
];
const AUXILIARY: [[f32; 4]; 6] = [[0.75; 4]; 6];

fn vertex() -> Shader {
    Container::parse(include_bytes!("../../../fixtures/dxbc/vertex.dxbc"))
        .unwrap()
        .shader()
        .unwrap()
}

fn pixel(sample: bool) -> Shader {
    // Original token streams. Both declare input v0 and output o0.
    // The sampling variant binds a float-returning Texture2D and s0.
    let mut tokens: Vec<u32> = vec![0x50, 0];
    if sample {
        tokens.extend([
            0x0400_1858,
            0x0010_70f2,
            0,
            0x5555, // dcl_resource_texture2d t0
            0x0300_005a,
            0x0010_6000,
            0, // dcl_sampler s0
        ]);
    }
    tokens.extend([
        0x0300_1062,
        0x0010_10f2,
        0, // dcl_input_ps linear v0.xyzw
        0x0300_0065,
        0x0010_20f2,
        0, // dcl_output o0.xyzw
    ]);
    if sample {
        tokens.extend([
            0x0900_0045,
            0x0010_20f2,
            0,
            0x0010_1e46,
            0,
            0x0010_7e46,
            0,
            0x0010_6000,
            0,
            // sample o0, v0.xyzw, t0.xyzw, s0
        ]);
    } else {
        tokens.extend([
            0x0500_0036,
            0x0010_20f2,
            0,
            0x0010_1e46,
            0, // mov o0, v0
        ]);
    }
    tokens.push(0x0100_003e); // ret
    tokens[1] = tokens.len() as u32;
    let bytes: Vec<u8> = tokens.into_iter().flat_map(u32::to_le_bytes).collect();
    Shader::decode(&bytes).unwrap()
}

fn constants(varying: [f32; 4]) -> [u32; 8] {
    // The original vertex fixture produces o1 = v0 * cb0[0] + cb0[1].
    // Zero scale and this constant offset give all pixels the same value.
    let mut words = [0; 8];
    for (word, value) in words[4..].iter_mut().zip(varying) {
        *word = value.to_bits();
    }
    words
}

fn states() -> (RasterState, metal::RasterState) {
    (
        RasterState {
            viewport: [0., 0., 4., 4., 0., 1.],
            scissor: None,
            cull: CullMode::None,
            front_counter_clockwise: false,
            depth_compare: None,
            depth_write: false,
            blend: BlendState {
                enabled: false,
                write_mask: 15,
                alpha: AlphaBlend::OneZero,
            },
            sampler: SamplerState {
                filter: Filter::Point,
                address_u: AddressMode::Clamp,
                address_v: AddressMode::Clamp,
            },
        },
        metal::RasterState {
            viewport: [0., 0., 4., 4., 0., 1.],
            scissor: None,
            cull: DxbcCullMode::None,
            front_counter_clockwise: false,
            depth_compare: None,
            depth_write: false,
            blend: None,
            write_mask: ColorWriteMask::ALL,
            sampler: SamplerDesc::nearest_clamp(),
            stencil: None,
        },
    )
}

#[test]
fn depth24_stencil_preserved_scissor_and_nontrivial_blend() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let ps = pixel(false);
    let source = graphics_msl_bound(&vs, &ps).unwrap();
    let initial_color = [20, 40, 80, 160].repeat(PIXELS);
    let cbv = constants([1., 1., 0., 0.4]);

    let (mut cpu_state, mut native_state) = states();
    cpu_state.scissor = Some([1, 1, 4, 3]);
    cpu_state.depth_compare = Some(Compare::Less);
    cpu_state.depth_write = true;
    cpu_state.blend.enabled = true;
    cpu_state.blend.write_mask = 0b1101;
    native_state.scissor = Some([1, 1, 4, 3]);
    native_state.depth_compare = Some(DepthCompare::Less);
    native_state.depth_write = true;
    native_state.blend = Some(MetalBlend {
        source_rgb: BlendFactor::SourceAlpha,
        destination_rgb: BlendFactor::OneMinusSourceAlpha,
        rgb_operation: BlendOperation::Add,
        source_alpha: BlendFactor::One,
        destination_alpha: BlendFactor::Zero,
        alpha_operation: BlendOperation::Add,
    });
    native_state.write_mask = ColorWriteMask {
        red: true,
        green: false,
        blue: true,
        alpha: true,
    };

    // Depth is 0 on even columns and 1 on odd columns, with distinct stencil
    // values. Incoming .25 passes LESS only in odd columns; scissor restricts
    // writes to x=1,3 and y=1,2. 0.25*16777215 = 4194303.75 -> 0x400000.
    // This uses widely separated comparison values and an exactly representable
    // incoming float. It does not claim native D24 precision near a threshold:
    // the Metal adapter stores depth as float32 and converts the 24-bit values.
    let initial_depth: Vec<u32> = (0..PIXELS)
        .map(|i| ((0x60 + i as u32) << 24) | if i % 2 == 0 { 0 } else { 0x00ff_ffff })
        .collect();
    let mut expected_color = initial_color.clone();
    let mut expected_depth = initial_depth.clone();
    for y in 1..3 {
        for x in [1, 3] {
            let index = y * 4 + x;
            // RGB: S*a + D*(1-a) with a=2/5, so R=255*2/5+20*3/5=114,
            // B=0*2/5+80*3/5=48. G is masked, alpha is replacement 102.
            expected_color[index * 4..index * 4 + 4].copy_from_slice(&[114, 40, 48, 102]);
            expected_depth[index] = ((0x60 + index as u32) << 24) | 0x0040_0000;
        }
    }
    let cpu = render_bound(
        &vs,
        &ps,
        &RasterInputs {
            vertices: &QUAD,
            auxiliary: &AUXILIARY,
            vertex_cbv: &cbv,
            extent: EXTENT,
            color: &initial_color,
            depth: Some(DepthAttachment {
                format: DepthFormat::D24UnormS8,
                words: &initial_depth,
            }),
            texture: None,
        },
        &cpu_state,
    )
    .unwrap();
    assert_eq!(
        cpu,
        RasterResult {
            color: expected_color.clone(),
            depth: Some(expected_depth.clone())
        }
    );
    let actual = metal::render_bound(
        &gpu,
        &source,
        metal::RasterInputs {
            vertices: &QUAD,
            auxiliary: &AUXILIARY,
            vertex_cbv: &cbv,
            extent: EXTENT,
            color: &initial_color,
            depth: Some(metal::DepthInput {
                format: metal::DepthFormat::D24UnormS8,
                words: &initial_depth,
            }),
            texture: None,
        },
        native_state,
    )
    .unwrap();
    assert_eq!(actual.color, expected_color);
    assert_eq!(actual.depth, Some(expected_depth));
}

#[test]
fn point_and_linear_wrap_and_clamp_pixels() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let ps = pixel(true);
    let source = graphics_msl_bound(&vs, &ps).unwrap();
    let texture = Texture {
        width: 2,
        height: 2,
        rgba8: vec![
            200, 20, 40, 255, 20, 200, 80, 255, 60, 40, 200, 255, 100, 120, 160, 255,
        ],
    };
    let initial = [7, 11, 13, 17].repeat(PIXELS);
    for (filter, native_filter, address, native_address, uv, expected) in [
        // Clamp (-.25,1.25) selects bottom-left. Wrap selects top-right.
        (
            Filter::Point,
            FilterMode::Nearest,
            AddressMode::Clamp,
            MetalAddress::ClampToEdge,
            [-0.25, 1.25],
            [60, 40, 200, 255],
        ),
        (
            Filter::Point,
            FilterMode::Nearest,
            AddressMode::Wrap,
            MetalAddress::Wrap,
            [-0.25, 1.25],
            [20, 200, 80, 255],
        ),
        // At (.5,.25), the top-row pixels contribute one half each.
        (
            Filter::Linear,
            FilterMode::Linear,
            AddressMode::Clamp,
            MetalAddress::ClampToEdge,
            [0.5, 0.25],
            [110, 110, 60, 255],
        ),
        // At the wrap corner (0,1), each of the four texels contributes 1/4.
        (
            Filter::Linear,
            FilterMode::Linear,
            AddressMode::Wrap,
            MetalAddress::Wrap,
            [0.0, 1.0],
            [95, 95, 120, 255],
        ),
    ] {
        let (mut cpu_state, mut native_state) = states();
        cpu_state.sampler = SamplerState {
            filter,
            address_u: address,
            address_v: address,
        };
        native_state.sampler = SamplerDesc {
            min_filter: native_filter,
            mag_filter: native_filter,
            address_u: native_address,
            address_v: native_address,
            ..SamplerDesc::nearest_clamp()
        };
        let cbv = constants([uv[0], uv[1], 0., 0.]);
        let cpu = render_bound(
            &vs,
            &ps,
            &RasterInputs {
                vertices: &QUAD,
                auxiliary: &AUXILIARY,
                vertex_cbv: &cbv,
                extent: EXTENT,
                color: &initial,
                depth: None,
                texture: Some(&texture),
            },
            &cpu_state,
        )
        .unwrap();
        assert_eq!(cpu.color, expected.repeat(PIXELS), "{filter:?} {address:?}");
        assert_eq!(cpu.depth, None);
        let actual = metal::render_bound(
            &gpu,
            &source,
            metal::RasterInputs {
                vertices: &QUAD,
                auxiliary: &AUXILIARY,
                vertex_cbv: &cbv,
                extent: EXTENT,
                color: &initial,
                depth: None,
                texture: Some(metal::TextureInput {
                    width: 2,
                    height: 2,
                    rgba8: &texture.rgba8,
                }),
            },
            native_state,
        )
        .unwrap();
        assert_eq!(
            actual.color,
            expected.repeat(PIXELS),
            "{filter:?} {address:?}"
        );
        assert_eq!(actual.depth, None);
    }
}
