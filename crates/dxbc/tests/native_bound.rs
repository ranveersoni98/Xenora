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

#[test]
fn multiple_render_targets_stencil_and_visibility() {
    use xenora_dxbc::interp::{StencilFace, StencilOp, StencilState, render_bound_mrt_stencil};
    use xenora_metal::{TranslatedStencilFace, TranslatedStencilOperation as Op};

    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let mut ps = pixel(false);
    let mut second = ps.instructions[1].clone();
    second.operands[0].indices[0].immediate = Some(1);
    ps.instructions.insert(2, second);
    // Original SM5 mov o1.xyzw, l(0,0,1,0.5).
    let mut blue = ps.instructions[3].clone();
    blue.operands[0].indices[0].immediate = Some(1);
    blue.operands[1].kind = 4;
    blue.operands[1].indices.clear();
    blue.operands[1].immediate = [0.0f32, 0.0, 1.0, 0.5].map(f32::to_bits).to_vec();
    ps.instructions.insert(4, blue);

    let source = graphics_msl_bound(&vs, &ps).unwrap();
    let initial = [0, 64, 0, 255].repeat(PIXELS);
    let depth = [0xa280_0000, 0xb300_0000, 0xc380_0000, 0xd380_0000].repeat(4);
    let cbv = constants([1.0, 0.0, 0.0, 1.0]);
    let (mut cpu_state, native_state) = states();
    cpu_state.depth_compare = Some(Compare::Less);
    cpu_state.depth_write = true;
    let cpu_stencil = StencilState {
        reference: 3,
        read_mask: 0x0f,
        write_mask: 0x0f,
        front: StencilFace {
            compare: Compare::Equal,
            fail: StencilOp::Replace,
            depth_fail: StencilOp::Increment,
            pass: StencilOp::Invert,
        },
        back: StencilFace {
            compare: Compare::Never,
            fail: StencilOp::Zero,
            depth_fail: StencilOp::Keep,
            pass: StencilOp::Keep,
        },
    };
    let cpu_blend = BlendState {
        enabled: true,
        write_mask: 0b1101,
        alpha: AlphaBlend::OneZero,
    };
    let cpu_inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        color: &initial,
        depth: Some(DepthAttachment {
            format: DepthFormat::D24UnormS8,
            words: &depth,
        }),
        texture: None,
    };
    let native_stencil = metal::StencilState {
        reference: 3,
        read_mask: 0x0f,
        write_mask: 0x0f,
        front: TranslatedStencilFace {
            compare: DepthCompare::Equal,
            fail: Op::Replace,
            depth_fail: Op::IncrementWrap,
            pass: Op::Invert,
        },
        back: TranslatedStencilFace {
            compare: DepthCompare::Never,
            fail: Op::Zero,
            depth_fail: Op::Keep,
            pass: Op::Keep,
        },
    };
    let colors = [
        metal::ColorInput {
            rgba8: &initial,
            blend: None,
            write_mask: ColorWriteMask::ALL,
        },
        metal::ColorInput {
            rgba8: &initial,
            blend: Some(MetalBlend {
                source_rgb: BlendFactor::SourceAlpha,
                destination_rgb: BlendFactor::OneMinusSourceAlpha,
                rgb_operation: BlendOperation::Add,
                source_alpha: BlendFactor::One,
                destination_alpha: BlendFactor::Zero,
                alpha_operation: BlendOperation::Add,
            }),
            write_mask: ColorWriteMask {
                red: true,
                green: false,
                blue: true,
                alpha: true,
            },
        },
    ];
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        colors: &colors,
        depth: Some(metal::DepthInput {
            format: metal::DepthFormat::D24UnormS8,
            words: &depth,
        }),
        texture: None,
    };
    for ccw in [false, true] {
        cpu_state.front_counter_clockwise = ccw;
        let actual = render_bound_mrt_stencil(
            &vs,
            &ps,
            &cpu_inputs,
            &cpu_state,
            &[&initial],
            &[cpu_blend],
            Some(cpu_stencil),
        )
        .unwrap();
        let native = metal::render_pass_bound(
            &gpu,
            &source,
            native_inputs,
            metal::RasterPassState {
                viewport: native_state.viewport,
                scissor: native_state.scissor,
                cull: native_state.cull,
                front_counter_clockwise: ccw,
                depth_compare: Some(DepthCompare::Less),
                depth_write: true,
                stencil: Some(native_stencil),
                sampler: native_state.sampler,
                writes_depth: false,
                depth_bias: None,
                count_visibility: true,
            },
        )
        .unwrap();
        let expected_depth = if ccw {
            [0xa080_0000, 0xb000_0000, 0xc080_0000, 0xd080_0000].repeat(4)
        } else {
            [0xa380_0000, 0xb400_0000, 0xcc40_0000, 0xdc40_0000].repeat(4)
        };
        let expected_count = if ccw { 0 } else { 8 };
        let expected_colors = if ccw {
            vec![initial.clone(), initial.clone()]
        } else {
            vec![
                [0, 64, 0, 255, 0, 64, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255].repeat(4),
                [
                    0, 64, 0, 255, 0, 64, 0, 255, 0, 64, 128, 128, 0, 64, 128, 128,
                ]
                .repeat(4),
            ]
        };
        assert_eq!(actual.depth.as_ref(), Some(&expected_depth));
        assert_eq!(native.depth.as_ref(), Some(&expected_depth));
        assert_eq!(actual.colors, expected_colors);
        assert_eq!(native.colors, expected_colors);
        assert_eq!(actual.visible_fragments, expected_count);
        assert_eq!(native.visible_fragments, Some(expected_count));
    }
}

#[test]
fn explicit_mip_levels_and_affine_quad_derivatives() {
    use xenora_dxbc::decode::{ComponentSelection, OperandModifier};
    use xenora_dxbc::interp::{render_bound_mrt, render_bound_mrt_sampled};
    use xenora_texture::FilterMode;

    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let clear = [0; 64];
    let (cpu_state, native_state) = states();
    let colors = [metal::ColorInput {
        rgba8: &clear,
        blend: None,
        write_mask: ColorWriteMask::ALL,
    }];
    let mut pass = metal::RasterPassState {
        viewport: native_state.viewport,
        scissor: None,
        cull: native_state.cull,
        front_counter_clockwise: false,
        depth_compare: None,
        depth_write: false,
        stencil: None,
        sampler: native_state.sampler,
        writes_depth: false,
        depth_bias: None,
        count_visibility: false,
    };
    // Each varying increases by 1/4 per pixel along one screen axis.
    let cbv = [0.5f32, -0.5, 0., 0., 0.5, 0.5, 0., 0.].map(f32::to_bits);
    let mut derivative = pixel(false);
    derivative.instructions[0].controls = 4 << 11; // linear_noperspective
    let inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        color: &clear,
        depth: None,
        texture: None,
    };
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        colors: &colors,
        depth: None,
        texture: None,
    };
    for (opcode, expected) in [
        (11, [64, 0, 0, 0]),
        (12, [0, 64, 0, 0]),
        (122, [64, 0, 0, 0]),
        (123, [64, 0, 0, 0]),
        (124, [0, 64, 0, 0]),
        (125, [0, 64, 0, 0]),
    ] {
        derivative.instructions[2].opcode = opcode;
        let source = graphics_msl_bound(&vs, &derivative).unwrap();
        let cpu = render_bound_mrt(&vs, &derivative, &inputs, &cpu_state, &[], &[]).unwrap();
        let native = metal::render_pass_bound(&gpu, &source, native_inputs, pass).unwrap();
        assert_eq!(cpu.colors[0], expected.repeat(16), "CPU opcode {opcode}");
        assert_eq!(
            native.colors[0],
            expected.repeat(16),
            "Metal opcode {opcode}"
        );
    }

    let base = Texture {
        width: 4,
        height: 4,
        rgba8: [255, 0, 0, 255].repeat(16),
    };
    let mips = [
        Texture {
            width: 2,
            height: 2,
            rgba8: [0, 255, 0, 255].repeat(4),
        },
        Texture {
            width: 1,
            height: 1,
            rgba8: vec![0, 0, 255, 255],
        },
    ];
    let mip_bytes = [&base.rgba8[..], &mips[0].rgba8[..], &mips[1].rgba8[..]];
    let cbv = constants([0.5, 0.5, 0., 0.]);
    let inputs = RasterInputs {
        vertex_cbv: &cbv,
        texture: Some(&base),
        ..inputs
    };
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        vertex_cbv: &cbv,
        texture: Some(metal::TextureMipInput {
            width: 4,
            height: 4,
            levels: &mip_bytes,
        }),
        ..native_inputs
    };
    let mut ps = pixel(true);
    let sample = &mut ps.instructions[4];
    sample.opcode = 72;
    let mut lod = sample.operands[1].clone();
    lod.kind = 4;
    lod.indices.clear();
    lod.components = ComponentSelection::Scalar;
    lod.modifier = OperandModifier::None;
    lod.immediate = vec![1.0f32.to_bits()];
    sample.operands.push(lod);
    for (level, filter, metal_filter, expected) in [
        (1.0, Filter::Point, FilterMode::Nearest, [0, 255, 0, 255]),
        (1.5, Filter::Linear, FilterMode::Linear, [0, 128, 128, 255]),
        (3.0, Filter::Point, FilterMode::Nearest, [0, 0, 255, 255]),
    ] {
        ps.instructions[4].operands[4].immediate[0] = f32::to_bits(level);
        pass.sampler.mip_filter = metal_filter;
        let source = graphics_msl_bound(&vs, &ps).unwrap();
        let cpu =
            render_bound_mrt_sampled(&vs, &ps, &inputs, &cpu_state, &[], &[], None, &mips, filter)
                .unwrap();
        let native = metal::render_pass_bound(&gpu, &source, native_inputs, pass).unwrap();
        assert_eq!(cpu.colors[0], expected.repeat(16), "CPU level {level}");
        assert_eq!(native.colors[0], expected.repeat(16), "Metal level {level}");
    }
}

#[test]
fn comparison_sample_and_pcf() {
    use xenora_dxbc::decode::{ComponentSelection, OperandModifier};
    use xenora_dxbc::interp::{DepthSampleTexture, render_bound_mrt_shadow};
    use xenora_texture::FilterMode;

    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let mut ps = pixel(true);
    ps.instructions[1].controls = 1 << 11; // dcl_sampler ..., comparison
    let sample = &mut ps.instructions[4];
    sample.opcode = 71; // sample_c_lz
    sample.operands[2].components = ComponentSelection::Swizzle([0; 4]);
    let mut reference = sample.operands[1].clone();
    reference.kind = 4;
    reference.indices.clear();
    reference.components = ComponentSelection::Scalar;
    reference.modifier = OperandModifier::None;
    reference.immediate = vec![0.5f32.to_bits()];
    sample.operands.push(reference);

    let cbv = constants([0.5, 0.5, 0., 0.]);
    let depth = [0.25f32, 0.75, 0.25, 0.75].map(f32::to_bits);
    let shadow = DepthSampleTexture {
        width: 2,
        height: 2,
        words: &depth,
    };
    let native_shadow = metal::DepthSampleInput {
        width: 2,
        height: 2,
        words: &depth,
    };
    let clear = [0; 64];
    let colors = [metal::ColorInput {
        rgba8: &clear,
        blend: None,
        write_mask: ColorWriteMask::ALL,
    }];
    let inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        color: &clear,
        depth: None,
        texture: None,
    };
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        colors: &colors,
        depth: None,
        texture: None,
    };
    for opcode in [70, 71] {
        ps.instructions[4].opcode = opcode;
        let source = graphics_msl_bound(&vs, &ps).unwrap();
        for (filter, metal_filter, expected) in [
            (Filter::Point, FilterMode::Nearest, 255u8),
            (Filter::Linear, FilterMode::Linear, 128),
        ] {
            let (mut cpu_state, mut native_state) = states();
            cpu_state.sampler.filter = filter;
            native_state.sampler.min_filter = metal_filter;
            native_state.sampler.mag_filter = metal_filter;
            let cpu = render_bound_mrt_shadow(
                &vs,
                &ps,
                &inputs,
                &cpu_state,
                &[],
                &[],
                None,
                shadow,
                Compare::LessEqual,
            )
            .unwrap();
            let native = metal::render_pass_bound_shadow(
                &gpu,
                &source,
                native_inputs,
                metal::RasterPassState {
                    viewport: native_state.viewport,
                    scissor: None,
                    cull: native_state.cull,
                    front_counter_clockwise: false,
                    depth_compare: None,
                    depth_write: false,
                    stencil: None,
                    sampler: native_state.sampler,
                    writes_depth: false,
                    depth_bias: None,
                    count_visibility: false,
                },
                native_shadow,
                DepthCompare::LessEqual,
            )
            .unwrap();
            assert_eq!(cpu.colors[0], vec![expected; 64]);
            assert_eq!(native.colors[0], vec![expected; 64]);
        }
    }
}

#[test]
fn depth_only_and_system_front_face() {
    use xenora_dxbc::decode::{ComponentSelection, OperandModifier};
    use xenora_dxbc::interp::{pixel_writes_depth, render_bound_mrt};
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let mut position_only = vs.clone();
    position_only
        .instructions
        .retain(|ins| !matches!(ins.opcode, 101 | 50));
    let mut ps = pixel(false);
    let depth = [0.5f32.to_bits(); 16];
    let cbv = constants([0.0; 4]);
    let inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        color: &[],
        depth: Some(DepthAttachment {
            format: DepthFormat::D32Float,
            words: &depth,
        }),
        texture: None,
    };
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        colors: &[],
        depth: Some(metal::DepthInput {
            format: metal::DepthFormat::D32Float,
            words: &depth,
        }),
        texture: None,
    };
    let (mut cpu_state, native_state) = states();
    cpu_state.depth_compare = Some(Compare::Less);
    cpu_state.depth_write = true;
    let mut pass = metal::RasterPassState {
        viewport: native_state.viewport,
        scissor: None,
        cull: native_state.cull,
        front_counter_clockwise: false,
        depth_compare: Some(DepthCompare::Less),
        depth_write: true,
        stencil: None,
        sampler: native_state.sampler,
        writes_depth: true,
        depth_bias: None,
        count_visibility: true,
    };
    let mut declaration = ps.instructions[1].clone();
    declaration.operands[0].kind = 12;
    declaration.operands[0].indices.clear();
    declaration.operands[0].components = ComponentSelection::Scalar;
    let mut write = ps.instructions[2].clone();
    write.operands[0] = declaration.operands[0].clone();
    write.operands[1].kind = 4;
    write.operands[1].indices.clear();
    write.operands[1].components = ComponentSelection::Scalar;
    write.operands[1].immediate = vec![0.125f32.to_bits()];
    let ret = ps.instructions[3].clone();
    ps.instructions = vec![declaration, write, ret.clone()];
    assert!(pixel_writes_depth(&ps).unwrap());
    for (shader_depth, expected, count) in [(0.125f32, 0.125f32, 16), (0.75, 0.5, 0)] {
        ps.instructions[1].operands[1].immediate[0] = shader_depth.to_bits();
        let source = graphics_msl_bound(&position_only, &ps).unwrap();
        assert!(source.contains("[[depth(any)]]"));
        let cpu = render_bound_mrt(&position_only, &ps, &inputs, &cpu_state, &[], &[]).unwrap();
        let native = metal::render_pass_bound(&gpu, &source, native_inputs, pass).unwrap();
        assert!(cpu.colors.is_empty() && native.colors.is_empty());
        assert_eq!(cpu.depth, Some(vec![expected.to_bits(); 16]));
        assert_eq!(native.depth, cpu.depth);
        assert_eq!(cpu.visible_fragments, count);
        assert_eq!(native.visible_fragments, Some(count));
    }
    // Shader depth is clamped to the viewport depth interval before
    // the output-merger comparison, rather than just to [0,1].
    cpu_state.viewport[4..].copy_from_slice(&[0.2, 0.6]);
    pass.viewport = cpu_state.viewport;
    for (shader_depth, compare, native_compare, expected, count) in [
        (0.9f32, Compare::Always, DepthCompare::Always, 0.6f32, 16),
        (-0.1, Compare::Less, DepthCompare::Less, 0.2, 16),
        (0.9, Compare::Less, DepthCompare::Less, 0.5, 0),
    ] {
        cpu_state.depth_compare = Some(compare);
        pass.depth_compare = Some(native_compare);
        ps.instructions[1].operands[1].immediate[0] = shader_depth.to_bits();
        let source = graphics_msl_bound(&position_only, &ps).unwrap();
        assert!(source.contains("constant float2& dxbc_depth_range [[buffer(18)]]"));
        let cpu = render_bound_mrt(&position_only, &ps, &inputs, &cpu_state, &[], &[]).unwrap();
        let native = metal::render_pass_bound(&gpu, &source, native_inputs, pass).unwrap();
        assert_eq!(cpu.depth, Some(vec![expected.to_bits(); 16]));
        assert_eq!(native.depth, cpu.depth);
        assert_eq!(cpu.visible_fragments, count);
        assert_eq!(native.visible_fragments, Some(count));
    }
    cpu_state.viewport = native_state.viewport;
    pass.viewport = native_state.viewport;
    cpu_state.depth_compare = Some(Compare::Less);
    pass.depth_compare = Some(DepthCompare::Less);
    ps.instructions = vec![ret];
    pass.writes_depth = false;
    assert!(!pixel_writes_depth(&ps).unwrap());
    let source = graphics_msl_bound(&position_only, &ps).unwrap();
    let cpu = render_bound_mrt(&position_only, &ps, &inputs, &cpu_state, &[], &[]).unwrap();
    let native = metal::render_pass_bound(&gpu, &source, native_inputs, pass).unwrap();
    assert_eq!(cpu.depth, Some(vec![0.25f32.to_bits(); 16]));
    assert_eq!(native.depth, cpu.depth);

    let mut ps = pixel(false);
    let mut system = ps.instructions[0].clone();
    system.opcode = 99;
    system.controls = 0;
    system.data = vec![9]; // IsFrontFace
    system.operands[0].indices[0].immediate = Some(1);
    system.operands[0].components = ComponentSelection::Mask(1);
    ps.instructions.insert(1, system);
    let movc = &mut ps.instructions[3];
    movc.opcode = 55;
    movc.operands[1].indices[0].immediate = Some(1);
    movc.operands[1].components = ComponentSelection::Select(0);
    let mut green = movc.operands[1].clone();
    green.kind = 4;
    green.indices.clear();
    green.components = ComponentSelection::Mask(15);
    green.modifier = OperandModifier::None;
    green.immediate = [0.0f32, 1.0, 0.0, 1.0].map(f32::to_bits).to_vec();
    let mut red = green.clone();
    red.immediate = [1.0f32, 0.0, 0.0, 1.0].map(f32::to_bits).to_vec();
    movc.operands.extend([green, red]);
    let clear = [0u8; 64];
    let colors = [metal::ColorInput {
        rgba8: &clear,
        blend: None,
        write_mask: ColorWriteMask::ALL,
    }];
    let inputs = RasterInputs {
        color: &clear,
        depth: None,
        ..inputs
    };
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        colors: &colors,
        depth: None,
        ..native_inputs
    };
    cpu_state.depth_compare = None;
    cpu_state.depth_write = false;
    pass.depth_compare = None;
    pass.depth_write = false;
    for (ccw, expected) in [(false, [0, 255, 0, 255]), (true, [255, 0, 0, 255])] {
        cpu_state.front_counter_clockwise = ccw;
        pass.front_counter_clockwise = ccw;
        let source = graphics_msl_bound(&vs, &ps).unwrap();
        let cpu = render_bound_mrt(&vs, &ps, &inputs, &cpu_state, &[], &[]).unwrap();
        let native = metal::render_pass_bound(&gpu, &source, native_inputs, pass).unwrap();
        assert_eq!(cpu.colors[0], expected.repeat(16));
        assert_eq!(native.colors[0], cpu.colors[0]);
    }
}

#[test]
fn native_constant_slope_and_clamped_depth_bias() {
    use xenora_dxbc::interp::{RasterBias, RasterSampling, render_bound_mrt_full};
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let ps = pixel(false);
    let source = graphics_msl_bound(&vs, &ps).unwrap();
    let initial = [0u8; 64];
    let colors = [metal::ColorInput {
        rgba8: &initial,
        blend: None,
        write_mask: ColorWriteMask::ALL,
    }];
    let cbv = constants([1.0, 0.0, 0.0, 1.0]);
    let (mut cpu_state, native_state) = states();
    cpu_state.depth_compare = Some(Compare::Always);
    cpu_state.depth_write = true;
    for (cpu_format, native_format, old, expected, z) in [
        (
            DepthFormat::D32Float,
            metal::DepthFormat::D32Float,
            1.0f32.to_bits(),
            0.25f32.to_bits() + 2,
            0.25f32,
        ),
        (
            DepthFormat::D32Float,
            metal::DepthFormat::D32Float,
            1.0f32.to_bits(),
            0.5f32.to_bits() + 2,
            0.5f32,
        ),
        (
            DepthFormat::D24UnormS8,
            metal::DepthFormat::D24UnormS8,
            0x52ff_ffff,
            0x5240_0002,
            0.25f32,
        ),
    ] {
        let depth = [old; 16];
        let vertices = QUAD.map(|mut v| {
            v[2] = z;
            v
        });
        let inputs = RasterInputs {
            vertices: &vertices,
            auxiliary: &AUXILIARY,
            vertex_cbv: &cbv,
            extent: EXTENT,
            color: &initial,
            depth: Some(DepthAttachment {
                format: cpu_format,
                words: &depth,
            }),
            texture: None,
        };
        let native_inputs = metal::RasterPassInputs {
            instance_count: 1,
            vertices: &vertices,
            auxiliary: &AUXILIARY,
            vertex_cbv: &cbv,
            extent: EXTENT,
            colors: &colors,
            depth: Some(metal::DepthInput {
                format: native_format,
                words: &depth,
            }),
            texture: None,
        };
        let bias = RasterBias {
            constant: 2,
            slope_scaled: 0.0,
            clamp: 0.0,
        };
        let cpu = render_bound_mrt_full(
            &vs,
            &ps,
            &inputs,
            &cpu_state,
            &[],
            &[],
            None,
            RasterSampling::Legacy,
            Some(bias),
        )
        .unwrap();
        let native = metal::render_pass_bound(
            &gpu,
            &source,
            native_inputs,
            metal::RasterPassState {
                viewport: native_state.viewport,
                scissor: None,
                cull: native_state.cull,
                front_counter_clockwise: false,
                depth_compare: Some(DepthCompare::Always),
                depth_write: true,
                stencil: None,
                sampler: native_state.sampler,
                writes_depth: false,
                depth_bias: Some((
                    f32::from_bits(cpu.effective_depth_bias_bits.unwrap()),
                    0.0,
                    0.0,
                )),
                count_visibility: false,
            },
        )
        .unwrap();
        assert_eq!(cpu.depth, Some(vec![expected; 16]));
        assert_eq!(native.depth, cpu.depth);
    }
    // z rises by 1/4 across four pixels, so slope=1/16; clamp
    // the positive depth bias to 1/32.
    let vertices = QUAD.map(|mut v| {
        v[2] = if v[0] < 0.0 { 0.25 } else { 0.5 };
        v
    });
    let depth = [1.0f32.to_bits(); 16];
    let inputs = RasterInputs {
        vertices: &vertices,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        color: &initial,
        depth: Some(DepthAttachment {
            format: DepthFormat::D32Float,
            words: &depth,
        }),
        texture: None,
    };
    let native_inputs = metal::RasterPassInputs {
        instance_count: 1,
        vertices: &vertices,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent: EXTENT,
        colors: &colors,
        depth: Some(metal::DepthInput {
            format: metal::DepthFormat::D32Float,
            words: &depth,
        }),
        texture: None,
    };
    let bias = RasterBias {
        constant: 0,
        slope_scaled: 1.0,
        clamp: 0.03125,
    };
    let cpu = render_bound_mrt_full(
        &vs,
        &ps,
        &inputs,
        &cpu_state,
        &[],
        &[],
        None,
        RasterSampling::Legacy,
        Some(bias),
    )
    .unwrap();
    let native = metal::render_pass_bound(
        &gpu,
        &source,
        native_inputs,
        metal::RasterPassState {
            viewport: native_state.viewport,
            scissor: None,
            cull: native_state.cull,
            front_counter_clockwise: false,
            depth_compare: Some(DepthCompare::Always),
            depth_write: true,
            stencil: None,
            sampler: native_state.sampler,
            writes_depth: false,
            depth_bias: Some((0.0, 1.0, 0.03125)),
            count_visibility: false,
        },
    )
    .unwrap();
    let expected = [0.3125f32, 0.375, 0.4375, 0.5].map(f32::to_bits).repeat(4);
    assert_eq!(cpu.depth, Some(expected));
    assert_eq!(native.depth, cpu.depth);
}

#[test]
fn full_2048_attachment_readback_preserves_scissored_pixels() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex();
    let ps = pixel(false);
    let source = graphics_msl_bound(&vs, &ps).unwrap();
    let extent = [2048usize, 2048];
    let initial = [17u8, 33, 65, 255].repeat(extent[0] * extent[1]);
    let cbv = constants([1.0, 0.0, 0.0, 1.0]);
    let (mut cpu_state, mut native_state) = states();
    cpu_state.viewport = [0.0, 0.0, 2048.0, 2048.0, 0.0, 1.0];
    cpu_state.scissor = Some([1023, 1023, 1025, 1025]);
    native_state.viewport = cpu_state.viewport;
    native_state.scissor = cpu_state.scissor;
    let inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &cbv,
        extent,
        color: &initial,
        depth: None,
        texture: None,
    };
    let cpu = render_bound(&vs, &ps, &inputs, &cpu_state).unwrap();
    let native = metal::render_bound(
        &gpu,
        &source,
        metal::RasterInputs {
            vertices: &QUAD,
            auxiliary: &AUXILIARY,
            vertex_cbv: &cbv,
            extent,
            color: &initial,
            depth: None,
            texture: None,
        },
        native_state,
    )
    .unwrap();
    let mut expected = initial;
    for y in 1023..1025 {
        for x in 1023..1025 {
            let offset = (y * extent[0] + x) * 4;
            expected[offset..offset + 4].copy_from_slice(&[255, 0, 0, 255]);
        }
    }
    assert_eq!(cpu.color, expected);
    assert_eq!(native.color, expected);
}

fn vertex_id_shader() -> Shader {
    // Original tokens for vs_5_0. SV_VertexID is v7.x and SV_InstanceID
    // is v6.y. Guest IDs are unsigned DWORDs, converted only by utof.
    // Functional Spec sections 8.4.2, 8.6.2, 8.16 and 8.18.
    let mut words = vec![0x0001_0050, 0];
    let mut emit = |opcode: u32, operands: &[u32]| {
        words.push(opcode | (((operands.len() + 1) as u32) << 24));
        words.extend(operands);
    };
    emit(95, &[0x0010_10f2, 0]);
    emit(96, &[0x0010_1012, 7, 6]);
    emit(96, &[0x0010_1022, 6, 8]);
    emit(103, &[0x0010_20f2, 0, 1]);
    emit(101, &[0x0010_20f2, 1]);
    emit(54, &[0x0010_20f2, 0, 0x0010_1e46, 0]);
    emit(
        54,
        &[0x0010_20f2, 1, 0x0000_40f2, 0, 0, 0, 1.0f32.to_bits()],
    );
    emit(86, &[0x0010_2012, 1, 0x0010_100a, 7]);
    emit(86, &[0x0010_2022, 1, 0x0010_101a, 6]);
    emit(
        56,
        &[
            0x0010_20f2,
            1,
            0x0010_2e46,
            1,
            0x0000_40f2,
            0.125f32.to_bits(),
            0.5f32.to_bits(),
            0,
            1.0f32.to_bits(),
        ],
    );
    emit(62, &[]);
    words[1] = words.len() as u32;
    Shader::decode(
        &words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

#[test]
fn native_vertex_and_instance_ids_use_guest_metadata() {
    use xenora_dxbc::interp::{RasterSampling, render_bound_mrt_full_ids, vertex_uses_system_ids};
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex_id_shader();
    let mut ps = pixel(false);
    ps.instructions[0].controls = 1 << 11; // nointerpolation
    assert!(vertex_uses_system_ids(&vs).unwrap());
    assert!(xenora_dxbc::msl::graphics_msl(&vs, &ps).is_err());
    let source = graphics_msl_bound(&vs, &ps).unwrap();
    assert!(source.contains("device const uint2* system_ids [[buffer(9)]]"));
    // The two provoking vertices have IDs distinct from Metal's
    // expanded triangle-list indices. Other vertices differ deliberately.
    let ids = [[4, 2], [1, 0], [3, 1], [8, 1], [0, 2], [2, 0]];
    let initial = [0; 64];
    let inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &[],
        extent: EXTENT,
        color: &initial,
        depth: None,
        texture: None,
    };
    let (cpu_state, native_state) = states();
    assert!(render_bound(&vs, &ps, &inputs, &cpu_state).is_err());
    assert!(
        render_bound_mrt_full_ids(
            &vs,
            &ps,
            &inputs,
            &cpu_state,
            &[],
            &[],
            None,
            RasterSampling::Legacy,
            None,
            &ids[..5]
        )
        .is_err()
    );
    let cpu = render_bound_mrt_full_ids(
        &vs,
        &ps,
        &inputs,
        &cpu_state,
        &[],
        &[],
        None,
        RasterSampling::Legacy,
        None,
        &ids,
    )
    .unwrap();
    let colors = [metal::ColorInput {
        rgba8: &initial,
        blend: None,
        write_mask: ColorWriteMask::ALL,
    }];
    let native = metal::render_pass_bound_ids(
        &gpu,
        &source,
        metal::RasterPassInputs {
            instance_count: 1,
            vertices: &QUAD,
            auxiliary: &AUXILIARY,
            vertex_cbv: &[],
            extent: EXTENT,
            colors: &colors,
            depth: None,
            texture: None,
        },
        metal::RasterPassState {
            viewport: native_state.viewport,
            scissor: None,
            cull: native_state.cull,
            front_counter_clockwise: false,
            depth_compare: None,
            depth_write: false,
            stencil: None,
            sampler: native_state.sampler,
            writes_depth: false,
            depth_bias: None,
            count_visibility: false,
        },
        &ids,
    )
    .unwrap();
    let mut expected = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            // The first triangle excludes its shared diagonal.
            expected.extend(if x + y < 3 {
                [128, 255, 0, 255]
            } else {
                [255, 128, 0, 255]
            });
        }
    }
    assert_eq!(cpu.colors[0], expected);
    assert_eq!(native.colors[0], expected);
}

#[test]
fn native_instance_count_addresses_preassembled_stream_and_system_ids() {
    use xenora_dxbc::{
        interp::{RasterSampling, RasterStatistics, render_bound_mrt_full_ids},
        msl::graphics_msl_bound_instanced,
    };
    let gpu = NativeCompute::new().expect("native Metal device");
    let vs = vertex_id_shader();
    let mut ps = pixel(false);
    ps.instructions[0].controls = 1 << 11;
    let ids = [[4, 2], [1, 0], [3, 1], [8, 1], [0, 2], [2, 0]];
    let initial = [0; 64];
    let inputs = RasterInputs {
        vertices: &QUAD,
        auxiliary: &AUXILIARY,
        vertex_cbv: &[],
        extent: EXTENT,
        color: &initial,
        depth: None,
        texture: None,
    };
    let (cpu_state, native_state) = states();
    let cpu = render_bound_mrt_full_ids(
        &vs,
        &ps,
        &inputs,
        &cpu_state,
        &[],
        &[],
        None,
        RasterSampling::Legacy,
        None,
        &ids,
    )
    .unwrap();
    assert_eq!(
        cpu.reference_statistics,
        Some(RasterStatistics {
            vertex_invocations: 6,
            clipper_invocations: 2,
            clipper_primitives: 2,
            pixel_invocations: 16,
        })
    );
    let source = graphics_msl_bound_instanced(&vs, &ps, 3).unwrap();
    assert!(source.contains("[[instance_id]]"));
    assert!(source.contains("vertex_index + instance_index * 3u"));
    assert!(graphics_msl_bound_instanced(&vs, &ps, 4).is_err());
    let colors = [metal::ColorInput {
        rgba8: &initial,
        blend: None,
        write_mask: ColorWriteMask::ALL,
    }];
    let result = metal::render_pass_bound_ids(
        &gpu,
        &source,
        metal::RasterPassInputs {
            vertices: &QUAD,
            auxiliary: &AUXILIARY,
            vertex_cbv: &[],
            extent: EXTENT,
            instance_count: 2,
            colors: &colors,
            depth: None,
            texture: None,
        },
        metal::RasterPassState {
            viewport: native_state.viewport,
            scissor: None,
            cull: native_state.cull,
            front_counter_clockwise: false,
            depth_compare: None,
            depth_write: false,
            stencil: None,
            sampler: native_state.sampler,
            writes_depth: false,
            depth_bias: None,
            count_visibility: true,
        },
        &ids,
    )
    .unwrap();
    let mut expected = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            expected.extend(if x + y < 3 {
                [128, 255, 0, 255]
            } else {
                [255, 128, 0, 255]
            });
        }
    }
    assert_eq!(cpu.colors[0], expected);
    assert_eq!(result.colors[0], expected);
    assert_eq!(result.visible_fragments, Some(16));
}
