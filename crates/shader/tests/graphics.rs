// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_shader::{Architecture::Gfx1030, CompileError, compile, compile_graphics};

const CONSTANT_VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-constant-vs.bin");
const CONSTANT_PS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-constant-ps.bin");
const VARYING_VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
const VARYING_PS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");
const TRANSFORM_VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-transform-vs.bin");
const END: &[u8] = &[0x00, 0x00, 0x81, 0xbf];

#[test]
fn compiles_image_sample_lz_in_pixel_shader_and_emits_msl_texture_sampling() {
    // VS: simple passthrough that exports pos0 from v[0:3] and param0 from v[4:7]
    let vs_bytes = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");

    // PS that samples a texture at (u, v) and exports color to mrt0:
    // v_interp_p1_f32_e32 v2, v0, attr0.x
    // v_interp_p2_f32_e32 v2, v1, attr0.x
    // v_interp_p1_f32_e32 v3, v0, attr0.y
    // v_interp_p2_f32_e32 v3, v1, attr0.y
    // image_sample_lz v[4:7], v[2:3], s[0:7], s[8:11] dmask:0xf dim:SQ_RSRC_IMG_2D
    // exp mrt0, v4, v5, v6, v7 done vm
    // s_endpgm
    let mut ps_bytes = Vec::new();
    // attr0.x interp p1 & p2
    ps_bytes.extend_from_slice(&[0x00, 0x00, 0x08, 0xc8]); // v_interp_p1_f32_e32 v2, v0, attr0.x
    ps_bytes.extend_from_slice(&[0x01, 0x00, 0x09, 0xc8]); // v_interp_p2_f32_e32 v2, v1, attr0.x
    // attr0.y interp p1 & p2
    ps_bytes.extend_from_slice(&[0x00, 0x01, 0x0c, 0xc8]); // v_interp_p1_f32_e32 v3, v0, attr0.y
    ps_bytes.extend_from_slice(&[0x01, 0x01, 0x0d, 0xc8]); // v_interp_p2_f32_e32 v3, v1, attr0.y
    // image_sample_lz v[4:7], v[2:3], s[0:7], s[8:11] dmask:0xf dim:SQ_RSRC_IMG_2D
    ps_bytes.extend_from_slice(&[0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00]);
    // exp mrt0, v4, v5, v6, v7 done vm
    ps_bytes.extend_from_slice(&[0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05, 0x06, 0x07]);
    // s_endpgm
    ps_bytes.extend_from_slice(&[0x00, 0x00, 0x81, 0xbf]);

    let compiled = compile_graphics(Gfx1030, vs_bytes, &ps_bytes)
        .expect("compile graphics with texture sampling");

    assert_eq!(compiled.compute_output, None);
    assert!(compiled.ir.contains("sample_lz.2d.f32 tex0, samp0"));
    assert!(
        compiled
            .msl
            .contains("texture2d<float, access::sample> tex0 [[texture(0)]]")
    );
    assert!(compiled.msl.contains("sampler samp0 [[sampler(0)]]"));
    assert!(compiled.msl.contains("tex0.sample(samp0, float2("));
}

#[test]
fn links_constant_and_varying_graphics_fixtures() {
    let constant = compile_graphics(Gfx1030, CONSTANT_VS, CONSTANT_PS).unwrap();
    assert!(
        constant
            .disassembly
            .contains("exp mrt0, v8, v9, v9, v8 done vm")
    );
    assert!(constant.ir.contains("export.f32x4 mrt0, t0, t1, t1, t0"));
    assert!(constant.msl.contains("fragment PixelOutput xenora_pixel()"));

    let varying = compile_graphics(Gfx1030, VARYING_VS, VARYING_PS).unwrap();
    assert!(varying.ir.contains("export.f32x4 param0, t4, t5, t6, t7"));
    assert!(varying.ir.contains("export.f32x4 mrt0, t0, t1, t2, t3"));
    assert!(
        varying
            .msl
            .contains("float4 parameter0 [[user(locn0), center_perspective]]")
    );
    for component in 0..4 {
        assert!(varying.ir.contains(&format!(
            "interpolate.center_perspective.f32 attr0[{component}]"
        )));
    }
}

#[test]
fn links_two_independent_parameter_exports_and_interpolation_slots() {
    let vertex = include_bytes!("../../../fixtures/rdna2/x9-multivarying-vs.bin");
    let pixel = include_bytes!("../../../fixtures/rdna2/x9-multivarying-ps.bin");
    let compiled = compile_graphics(Gfx1030, vertex, pixel).expect("compile multivarying fixture");
    for index in 0..2 {
        assert!(
            compiled.msl.contains(&format!(
                "float4 parameter{index} [[user(locn{index}), center_perspective]]"
            )),
            "{}",
            compiled.msl
        );
        assert!(
            compiled.ir.contains(&format!("export.f32x4 param{index},")),
            "{}",
            compiled.ir
        );
    }
    for (attribute, component) in [(0, 0), (0, 1), (1, 2), (1, 3)] {
        assert!(
            compiled.ir.contains(&format!(
                "interpolate.center_perspective.f32 attr{attribute}[{component}]"
            )),
            "{}",
            compiled.ir
        );
        assert!(
            compiled
                .msl
                .contains(&format!("input.parameter{attribute}[{component}]")),
            "{}",
            compiled.msl
        );
    }
}

#[test]
fn links_contiguous_mrt0_to_mrt2_exports_and_requires_final_done() {
    let pixel = include_bytes!("../../../fixtures/rdna2/x9-mrt-ps.bin");
    let compiled = compile_graphics(Gfx1030, CONSTANT_VS, pixel).expect("compile MRT fixture");
    for index in 0..3 {
        assert!(
            compiled
                .msl
                .contains(&format!("float4 color{index} [[color({index})]]")),
            "{}",
            compiled.msl
        );
        assert!(
            compiled.ir.contains(&format!("export.f32x4 mrt{index},")),
            "{}",
            compiled.ir
        );
    }
    assert!(
        !compiled.msl.contains("color3 [[color(3)]]"),
        "{}",
        compiled.msl
    );

    let mut early_done = pixel.to_vec();
    early_done[9] |= 0x08; // Set DONE on the first, non-final MRT export.
    let error = compile_graphics(Gfx1030, CONSTANT_VS, &early_done).unwrap_err();
    assert!(error.to_string().contains("DONE"), "{error}");

    let mut missing_done = pixel.to_vec();
    missing_done[25] &= !0x08; // Clear DONE on the final MRT export.
    let error = compile_graphics(Gfx1030, CONSTANT_VS, &missing_done).unwrap_err();
    assert!(error.to_string().contains("DONE"), "{error}");
}

#[test]
fn preserves_eight_distinct_pixel_exports_through_msl() {
    // llvm-mc -triple=amdgcn-amd-amdhsa -mcpu=gfx1030 -show-encoding.
    // RGB selects v9 for each set bit of the target number, v8 otherwise.
    let exports: [(u32, u32); 8] = [
        (0xf800_100f, 0x0808_0808),
        (0xf800_101f, 0x0808_0809),
        (0xf800_102f, 0x0808_0908),
        (0xf800_103f, 0x0808_0909),
        (0xf800_104f, 0x0809_0808),
        (0xf800_105f, 0x0809_0809),
        (0xf800_106f, 0x0809_0908),
        (0xf800_187f, 0x0809_0909),
    ];
    let fixture = include_bytes!("../../../fixtures/rdna2/x9-mrt-ps.bin");
    let mut pixel = fixture[..8].to_vec(); // Initialize v8 and v9.
    for (control, sources) in exports {
        pixel.extend(control.to_le_bytes());
        pixel.extend(sources.to_le_bytes());
    }
    pixel.extend(0xbf81_0000u32.to_le_bytes()); // s_endpgm

    let compiled = compile_graphics(Gfx1030, CONSTANT_VS, &pixel).unwrap();
    for i in 0..8 {
        let rgba = format!("t{}, t{}, t{}, t0", i & 1, (i >> 1) & 1, i >> 2);
        assert!(
            compiled
                .ir
                .contains(&format!("export.f32x4 mrt{i}, {rgba}"))
        );
        assert!(
            compiled
                .msl
                .contains(&format!("float4 color{i} [[color({i})]]"))
        );
        assert!(
            compiled
                .msl
                .contains(&format!("output.color{i} = float4({rgba});"))
        );
    }
}

#[test]
fn links_depth_export_and_requires_final_done() {
    let pixel = include_bytes!("../../../fixtures/rdna2/x9-depth-ps.bin");
    let compiled = compile_graphics(Gfx1030, CONSTANT_VS, pixel).expect("compile depth fixture");
    assert!(
        compiled.msl.contains("float depth [[depth(any)]]"),
        "{}",
        compiled.msl
    );
    assert!(compiled.ir.contains("export.f32 mrtz"), "{}", compiled.ir);
    assert!(compiled.msl.contains("output.depth ="), "{}", compiled.msl);

    let mut early_done = pixel.to_vec();
    early_done[13] |= 0x08;
    let error = compile_graphics(Gfx1030, CONSTANT_VS, &early_done).unwrap_err();
    assert!(error.to_string().contains("DONE"), "{error}");

    let mut missing_done = pixel.to_vec();
    missing_done[21] &= !0x08;
    let error = compile_graphics(Gfx1030, CONSTANT_VS, &missing_done).unwrap_err();
    assert!(error.to_string().contains("DONE"), "{error}");
}

#[test]
fn compiles_vop3_unary_graphics_and_refuses_reserved_pixel_registers() {
    let fixture = include_bytes!("../../../fixtures/rdna2/x9-vop3-unary-ps.bin");
    let shader = compile_graphics(Gfx1030, VARYING_VS, fixture).unwrap();
    assert!(shader.disassembly.contains("v_ceil_f32_e64 v12, v8"));
    assert!(shader.disassembly.contains("v_rndne_f32_e64 v13, v8"));

    let mut reserved_dst = fixture.to_vec();
    reserved_dst[16] = 0; // VOP3 VDST, replace v12 with interpolation input v0.
    // PHOENIX_V70_PIXEL_VGPR_LIVENESS: the fixture reads v0 only as the
    // interpolation coordinate at offsets 0 and 8, so writing v0 at 16 is
    // legal; compilation now fails at the export (offset 32), which reads
    // the displaced v12. A write while v0 is still live is refused below.
    let error = compile_graphics(Gfx1030, VARYING_VS, &reserved_dst).unwrap_err();
    assert_stage_error(
        &error,
        "pixel",
        32,
        "source VGPR is uninitialized or reserved",
    );

    // The same write scheduled before the interpolation reads: the
    // interpolation coordinate sources do not consume VGPR0's value
    // (the rasterizer supplies I/J), so the write itself is legal; the
    // program still fails at offset 0 because the moved instruction's
    // own source (the interpolation result in v8) is not yet defined.
    let mut early = reserved_dst[16..24].to_vec();
    early.extend_from_slice(&fixture[..16]);
    early.extend_from_slice(&fixture[24..]);
    let error = compile_graphics(Gfx1030, VARYING_VS, &early).unwrap_err();
    assert_stage_error(
        &error,
        "pixel",
        0,
        "source VGPR is uninitialized or reserved",
    );

    // PHOENIX_V70_BARYCENTRIC: reading v0 as a source is now legal: the
    // lifter seeds VGPR0 with the hardware barycentric I input.
    let mut reserved_src = fixture.to_vec();
    reserved_src[20] = 0; // Low byte of VOP3 SRC0, replace v8 with v0.
    let barycentric_src = compile_graphics(Gfx1030, VARYING_VS, &reserved_src).unwrap();
    assert!(barycentric_src.ir.contains("barycentric.f32 0"));
    assert!(barycentric_src.msl.contains("[[barycentric_coord]]"));

    // V77-D: VGPR2/3 are the PERSP_CENTER I/J inputs (AMD RDNA ISA,
    // SPI_PS_INPUT_ADDR). Reading them before any write seeds center
    // barycentrics instead of failing as uninitialized.
    for register in [2u8, 3] {
        let mut center_src = fixture.to_vec();
        center_src[20] = register;
        assert!(
            compile_graphics(Gfx1030, VARYING_VS, &center_src).is_ok(),
            "center input v{register} must be seeded"
        );
    }
}

#[test]
fn preserves_transform_operands_and_keeps_vertex_arithmetic_unfused() {
    let shader = compile_graphics(Gfx1030, TRANSFORM_VS, CONSTANT_PS).unwrap();
    assert!(shader.ir.contains("0010: t10 = mul.f32 t0, t8"));
    assert!(shader.ir.contains("0014: t11 = mul.f32 t1, t8"));
    assert!(shader.ir.contains("0018: t12 = add.f32 t10, t9"));
    assert!(
        shader
            .ir
            .contains("001c: export.f32x4 pos0, t12, t11, t2, t3")
    );
    assert!(
        shader
            .msl
            .contains("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)")
    );
}

#[test]
fn refuses_unlinked_or_missing_exports() {
    // PHOENIX_V70_LINKAGE: a vertex export the pixel stage does not consume
    // is legal (subset linking); only unconsumed-to-unexported direction fails.
    assert!(compile_graphics(Gfx1030, VARYING_VS, CONSTANT_PS).is_ok());
    for (vertex, pixel, expected) in [
        (CONSTANT_VS, VARYING_PS, "PARAM0"),
        (END, CONSTANT_PS, "POS0"),
        (CONSTANT_VS, END, "MRT0"),
    ] {
        let error = compile_graphics(Gfx1030, vertex, pixel).unwrap_err();
        assert!(matches!(error, CompileError::GraphicsLink { .. }));
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn refuses_invalid_export_sources_stage_and_placement() {
    let mut uninitialized = CONSTANT_VS.to_vec();
    uninitialized[4] = 8;
    let mut duplicate = CONSTANT_VS[..8].to_vec();
    duplicate.extend_from_slice(CONSTANT_VS);
    let mut trailing = CONSTANT_VS.to_vec();
    trailing.extend_from_slice(END);
    // PHOENIX_V70_POST_EXPORT: ordinary computation after an export is
    // legal RDNA (exports do not terminate the instruction stream; guest
    // vertex shaders move scalar words into parameter exports after pos0).
    let mut misplaced_move = CONSTANT_VS[..8].to_vec();
    misplaced_move.extend_from_slice(&CONSTANT_PS[..4]);
    misplaced_move.extend_from_slice(END);
    assert!(compile_graphics(Gfx1030, &misplaced_move, CONSTANT_PS).is_ok());
    for (vertex, expected_offset, message) in [
        (
            &uninitialized[..],
            0,
            "source VGPR is uninitialized or reserved",
        ),
        (&duplicate[..], 8, "export target is written more than once"),
        (&trailing[..], 12, "instruction follows program termination"),
        (&CONSTANT_VS[..8], 8, "missing program termination"),
        (CONSTANT_PS, 8, "export target is invalid for this stage"),
    ] {
        let error = compile_graphics(Gfx1030, vertex, CONSTANT_PS).unwrap_err();
        assert_stage_error(&error, "vertex", expected_offset, message);
    }
}

#[test]
fn refuses_unsupported_interpolation_and_graphics_resources() {
    for (index, replacement, expected_offset, expected) in [
        (0, 1, 0, "instruction is unsupported"),
        (1, 0x20, 0, "instruction is unsupported"),
        // PHOENIX_V70_INTERPOLATION: coordinate 2 matches no phase arm;
        // component/destination mutations mismatch the pending first phase.
        (4, 2, 4, "instruction is unsupported"),
        (5, 1, 4, "without matching first phase"),
        (6, 0x25, 4, "without matching first phase"),
    ] {
        let mut pixel = VARYING_PS.to_vec();
        pixel[index] = replacement;
        let error = compile_graphics(Gfx1030, VARYING_VS, &pixel).unwrap_err();
        assert_stage_error(&error, "pixel", expected_offset, expected);
    }
    let resource_instruction = &include_bytes!("../../../fixtures/rdna2/add.bin")[..8];
    let error = compile_graphics(Gfx1030, resource_instruction, CONSTANT_PS).unwrap_err();
    assert_stage_error(&error, "vertex", 0, "instruction is unsupported");
    let error = compile(Gfx1030, CONSTANT_VS).unwrap_err();
    assert!(matches!(error, CompileError::Verify { offset: 0, .. }));
}

#[test]
fn compiles_nonadjacent_interpolation_phases_and_reused_pixel_vgpr() {
    // PHOENIX_V70_INTERPOLATION: batched first phases with an independent
    // scalar instruction between phases must compile exactly like the
    // adjacent form. PHOENIX_V70_PIXEL_VGPR_LIVENESS: after the last
    // interpolation coordinate read of v0, writing v0 is legal.
    let p1_x: [u8; 4] = [0x00, 0x00, 0x08, 0xc8]; // v_interp_p1_f32_e32 v2, v0, attr0.x
    let p2_x: [u8; 4] = [0x01, 0x00, 0x09, 0xc8]; // v_interp_p2_f32_e32 v2, v1, attr0.x
    let p1_y: [u8; 4] = [0x00, 0x01, 0x0c, 0xc8]; // v_interp_p1_f32_e32 v3, v0, attr0.y
    let p2_y: [u8; 4] = [0x01, 0x01, 0x0d, 0xc8]; // v_interp_p2_f32_e32 v3, v1, attr0.y
    let nop: [u8; 4] = [0x00, 0x00, 0x80, 0xbf]; // s_nop 0
    let mut ps = Vec::new();
    ps.extend_from_slice(&p1_x);
    ps.extend_from_slice(&nop);
    ps.extend_from_slice(&p1_y);
    ps.extend_from_slice(&p2_y);
    ps.extend_from_slice(&p2_x);
    // v_ceil_f32_e64 v0, v8 from the VOP3-unary fixture (VDST zeroed);
    // v0's barycentric input is dead after the p1s. v8 is written by the
    // p2_x result destination alias below via a move-free path: use v2.
    let fixture = include_bytes!("../../../fixtures/rdna2/x9-vop3-unary-ps.bin");
    let mut ceil = fixture[16..24].to_vec();
    ceil[0] = 0; // VDST v12 -> v0
    ceil[4] = 2; // SRC0 v8 -> v2 (known-good interpolated value)
    ps.extend_from_slice(&ceil);
    // exp mrt0, v0, v3, v0, v3 done vm; s_endpgm
    ps.extend_from_slice(&0xf800_180fu32.to_le_bytes());
    ps.extend_from_slice(&0x0300_0300u32.to_le_bytes());
    ps.extend_from_slice(END);
    let compiled = compile_graphics(Gfx1030, VARYING_VS, &ps)
        .expect("nonadjacent interpolation phases and dead v0 reuse compile");
    assert!(
        compiled
            .ir
            .contains("interpolate.center_perspective.f32 attr0[0]")
    );
    assert!(
        compiled
            .ir
            .contains("interpolate.center_perspective.f32 attr0[1]")
    );

    // Interpolation into v0 itself is legal once v0's barycentric read is
    // the interpolation's own coordinate read (the 081-PS pattern).
    let mut ps_v0 = Vec::new();
    ps_v0.extend_from_slice(&[0x00, 0x00, 0x00, 0xc8]); // v_interp_p1 v0, v0, attr0.x
    ps_v0.extend_from_slice(&[0x01, 0x00, 0x01, 0xc8]); // v_interp_p2 v0, v1, attr0.x
    ps_v0.extend_from_slice(&0xf800_180fu32.to_le_bytes());
    ps_v0.extend_from_slice(&0x0000_0000u32.to_le_bytes());
    ps_v0.extend_from_slice(END);
    assert!(compile_graphics(Gfx1030, VARYING_VS, &ps_v0).is_ok());

    // A second phase whose first phase writes the same destination again
    // is still refused, as is a dangling first phase at end of program.
    let mut dangling = Vec::new();
    dangling.extend_from_slice(&p1_x);
    dangling.extend_from_slice(END);
    let error = compile_graphics(Gfx1030, VARYING_VS, &dangling).unwrap_err();
    assert_stage_error(&error, "pixel", 4, "first phase without second phase");
}

#[test]
fn graphics_cache_reuses_equal_abis_and_checks_each_stage_independently() {
    use xenora_shader::{GraphicsAbi, compile_graphics_with_stage_abi};

    let cached = compile_graphics(Gfx1030, CONSTANT_VS, CONSTANT_PS).unwrap();
    let compile_pair =
        |vs, ps| compile_graphics_with_stage_abi(Gfx1030, CONSTANT_VS, CONSTANT_PS, vs, ps);
    let vertex = GraphicsAbi::synthetic();
    let pixel = GraphicsAbi::synthetic();
    let shared = compile_pair(&vertex, &vertex).unwrap();
    let distinct = compile_pair(&vertex, &pixel).unwrap();
    assert!(std::sync::Arc::ptr_eq(&cached.msl, &shared.msl));
    assert!(std::sync::Arc::ptr_eq(&cached.msl, &distinct.msl));

    let mut invalid = GraphicsAbi::synthetic();
    invalid.vertex_buffers.push(invalid.vertex_buffers[0]);
    for result in [
        compile_pair(&invalid, &pixel),
        compile_pair(&vertex, &invalid),
    ] {
        assert!(matches!(result, Err(CompileError::GraphicsAbi { .. })));
    }
}

#[test]
fn compiles_flat_and_split_parameter_reads_and_refuses_delta_selectors() {
    // Flat single-phase reads: v_interp_mov_f32 with the P0 selector (2)
    // loads the first-vertex parameter directly, with no p1/p2 pairing.
    // Encodings derived like the decoder's phoenix_v12 form
    // (0xc80a0002 = v_interp_mov_f32 v2, p0, attr0.x).
    let flat_words: [u32; 5] = [
        0xc80a0002, // v_interp_mov_f32 v2, p0, attr0.x
        0xc80e0102, // v_interp_mov_f32 v3, p0, attr0.y
        0xf800180f, // exp mrt0, v2, v3, v2, v3 done vm (word 0)
        0x03020302, // exp sources v2, v3, v2, v3
        0xbf810000,
    ];
    let ps: Vec<u8> = flat_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(
        xenora_shader::phoenix_v33b_graphics_code(&ps, false).unwrap(),
        ps
    );
    let compiled = compile_graphics(Gfx1030, VARYING_VS, &ps)
        .expect("single-phase P0 parameter reads compile as flat interpolation");
    assert!(
        compiled
            .msl
            .contains("float4 parameter0 [[user(locn0), flat]]"),
        "{}",
        compiled.msl
    );
    assert!(
        !compiled
            .msl
            .contains("parameter0 [[user(locn0), center_perspective]]"),
        "{}",
        compiled.msl
    );
    assert!(
        compiled.msl.contains("input.parameter0[0]"),
        "{}",
        compiled.msl
    );
    assert!(
        compiled.msl.contains("input.parameter0[1]"),
        "{}",
        compiled.msl
    );

    // The P10/P20 delta selectors (0/1) are terms of a computed
    // barycentric interpolation, not flat values: refusal preserved.
    for selector_word in [0xc80a0000u32, 0xc80a0001] {
        let mut delta = flat_words;
        delta[0] = selector_word;
        let bytes: Vec<u8> = delta.iter().flat_map(|w| w.to_le_bytes()).collect();
        let error = compile_graphics(Gfx1030, VARYING_VS, &bytes).unwrap_err();
        assert_stage_error(
            &error,
            "pixel",
            0,
            "primitive parameter coefficients are not yet bound",
        );
    }

    // One split attribute needs separate Metal varyings. The P0 move
    // reads x from the flat field and the p1/p2 pair reads perspective y.
    let mixed_words: [u32; 6] = [
        0xc80a0002, // v_interp_mov_f32 v2, p0, attr0.x (flat)
        0xc80c0100, // v_interp_p1_f32 v3, v0, attr0.y (perspective)
        0xc80d0101, // v_interp_p2_f32 v3, v1, attr0.y
        0xf800180f, // exp mrt0, v2, v3, v2, v3 done vm (word 0)
        0x03020302, // exp sources v2, v3, v2, v3
        0xbf810000,
    ];
    let mixed: Vec<u8> = mixed_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let split = compile_graphics(Gfx1030, VARYING_VS, &mixed).unwrap();
    assert!(split.msl.contains("parameter0_flat [[user(locn8), flat]]"));
    assert!(
        split
            .msl
            .contains("parameter0 [[user(locn0), center_perspective]]")
    );
    assert!(split.msl.contains("input.parameter0_flat[0]"));
    assert!(split.msl.contains("input.parameter0[1]"));
    assert!(!split.msl.contains("input.parameter0_flat[1]"));
    assert!(!split.msl.contains("input.parameter0[0]"));

    // Two split attributes still exceed the linker's supported contract.
    let mut vertex = VARYING_VS[..VARYING_VS.len() - 4].to_vec();
    vertex.extend(
        [0xf800_021fu32, 0x0706_0504, 0xbf81_0000]
            .into_iter()
            .flat_map(u32::to_le_bytes),
    );
    let mut two = mixed[..12].to_vec();
    for word in &mixed_words[..3] {
        two.extend_from_slice(&(word | (1 << 10)).to_le_bytes());
    }
    two.extend_from_slice(&mixed[12..]);
    let error = compile_graphics(Gfx1030, &vertex, &two).unwrap_err();
    assert!(
        matches!(error, CompileError::GraphicsLink { .. }),
        "{error}"
    );
    assert!(
        error.to_string().contains("both flat and perspective"),
        "{error}"
    );
}

#[test]
fn compiles_readfirstlane_of_uniform_source_and_refuses_varying_source() {
    // PHOENIX_V70_READFIRSTLANE: the destination is an SGPR. The guest
    // pattern converts a uniform scalar to a VGPR (v_cvt_i32_f32 v5, s0)
    // and then broadcasts lane 0 into an SGPR (v_readfirstlane_b32 s1, v5),
    // masks it in scalar ALU (s_and_b32 s1, s1, 31) and only then moves it
    // back to a VGPR (v_mov_b32 v8, s1). With a proven-uniform source the
    // per-lane copy is exact; a varying source must be refused, not copied.
    // Encoding check: 0x7e0c0505 has dst field 6 and source selector 261,
    // i.e. s6, v5 -- not v6, v5.
    use xenora_shader::{ConstantBuffer, GraphicsAbi, ScalarConstant, compile_graphics_with_abi};
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: Vec::new(),
        vertex_attributes: Vec::new(),
        constant_buffers: vec![ConstantBuffer { slot: 4, size: 64 }],
        scalar_constants: vec![ScalarConstant {
            sgpr: 0,
            slot: 4,
            word: 0,
        }],
        scalar_buffers: Vec::new(),
        texture_bindings: Vec::new(),
        descriptor_origin_slots: Vec::new(),
    };
    let vs = |mid: &[u32], export_reg: u32| -> Vec<u8> {
        let mut words = vec![
            0x7e0a_1000u32, // v_cvt_i32_f32_e32 v5, s0
        ];
        words.extend_from_slice(mid);
        words.push(0xf800_08cf); // exp pos0 done …
        words.push(export_reg * 0x0101_0101); // … sources export_reg x4
        words.push(0xbf81_0000);
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    };
    // 0x7e0c0505 is s6, v5; the SGPR result reaches the export via v8.
    let former = vs(&[0x7e0c_0505, 0x7e10_0206], 8); // s6, v5; v_mov_b32 v8, s6
    let compiled = compile_graphics_with_abi(Gfx1030, &former, CONSTANT_PS, &abi)
        .expect("readfirstlane of a scalar-derived VGPR compiles");
    assert!(
        compiled
            .disassembly
            .contains("v_readfirstlane_b32_e32 s6, v5")
    );
    assert!(compiled.disassembly.contains("v_mov_b32_e32 v8, s6"));

    // Guest chain: uniform v5 -> s1 -> s_and s1, 31 -> v_mov v8, s1.
    let guest = vs(&[0x7e02_0505, 0x8701_9f01, 0x7e10_0201], 8);
    let compiled = compile_graphics_with_abi(Gfx1030, &guest, CONSTANT_PS, &abi)
        .expect("readfirstlane -> s_and -> v_mov compiles");
    assert!(
        compiled
            .disassembly
            .contains("v_readfirstlane_b32_e32 s1, v5")
    );
    assert!(compiled.disassembly.contains("s_and_b32 s1, s1, 31"));
    assert!(compiled.disassembly.contains("v_mov_b32_e32 v8, s1"));

    // v_readfirstlane_b32 s6, v0: v0 is a varying vertex input here (never
    // written in this program), so the lifter must refuse it -- and reading
    // it at all is already an uninitialized-source error in this ABI.
    let varying = vs(&[0x7e0c_0500], 6); // s6, v0 (selector 256)
    let error = compile_graphics_with_abi(Gfx1030, &varying, CONSTANT_PS, &abi).unwrap_err();
    assert!(format!("{error}").contains("not lane-uniform"), "{error}");
}

#[test]
fn compiles_tagged_dynamic_sampler_sample() {
    // PHOENIX_V70_DYNAMIC_SAMPLER (lift side): relocation rewrites the
    // proven dynamic sampler load to a V58 timed-transfer tag at s0. The
    // lifter must materialize that span at the tag, wait for it, and then
    // sample through texture binding (resource s4, sampler s0).
    use xenora_shader::{GraphicsAbi, TextureBinding, compile_graphics_with_abi};
    let mut abi = GraphicsAbi::synthetic();
    abi.texture_bindings = vec![TextureBinding {
        resource: 4,
        sampler: 0,
        texture: 0,
        sampler_index: 0,
    }];
    let words: [u32; 12] = [
        0xc8080000, // v_interp_p1_f32_e32 v2, v0, attr0.x
        0xc8090001, // v_interp_p2_f32_e32 v2, v1, attr0.x
        0xc80c0100, // v_interp_p1_f32_e32 v3, v0, attr0.y
        0xc80d0101, // v_interp_p2_f32_e32 v3, v1, attr0.y
        0xbf808200, // V58 tag: sampler descriptor materializes at s0 (4 words)
        0xbf800000, 0xbf8cc07f, // s_waitcnt lgkmcnt(0)
        0xf0800f08, 0x00010002, // image_sample v[0:3], v[2:3], s[4:11], s[0:3]
        0xf8001c0f, 0x00000100, // packed export mrt0, v0, v1
        0xbf810000,
    ];
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled = compile_graphics_with_abi(Gfx1030, VARYING_VS, &ps, &abi)
        .expect("tagged dynamic sampler sample compiles");
    assert!(compiled.msl.contains("samp0"));
}

#[test]
fn compiles_cndmask_select_on_vector_compare() {
    // PHOENIX_V70_CNDMASK: v_cmp_lg_f32 sets the lane predicate, then
    // v_cndmask_b32 selects per lane (VCC ? src1 : src0). Encodings are the
    // guest forms observed at 0xd8/0xe0 in a captured pixel shader.
    let words: [u32; 11] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xc8100200, // v_interp_p1 v4, v0, attr0.z
        0xc8110201, // v_interp_p2 v4, v1, attr0.z
        0xc8180300, // v_interp_p1 v6, v0, attr0.w
        0xc8190301, // v_interp_p2 v6, v1, attr0.w
        0x7c0a0880, // v_cmp_lg_f32 vcc, 0, v4
        0x02080c80, // v_cndmask_b32 v4, 0, v6
        0xf800180f, // exp mrt0, v4, v4, v4, v4 done vm (word 0)
        0x04040404, // exp sources
        0xbf810000,
    ];
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled =
        compile_graphics(Gfx1030, VARYING_VS, &ps).expect("compare + cndmask select compiles");
    assert!(compiled.ir.contains("select"), "{}", compiled.ir);

    // V77-D: the E64 (VOP3) form with the guest SRC2 encoding (bit 18 =
    // vcc_lo) selects identically: v_cndmask_b32_e64 v4, v2, v6, vcc_lo.
    let words_e64: [u32; 12] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xc8100200, // v_interp_p1 v4, v0, attr0.z
        0xc8110201, // v_interp_p2 v4, v1, attr0.z
        0xc8180300, // v_interp_p1 v6, v0, attr0.w
        0xc8190301, // v_interp_p2 v6, v1, attr0.w
        0x7c0a0880, // v_cmp_lg_f32 vcc, 0, v4
        0xd5010004, // v_cndmask_b32_e64 word 0: dst v4, opcode 257
        0x00020d02, // word 1: src0 sel 258 (v2), src1 sel 262 (v6), SRC2 vcc_lo (bit18 = 0)
        0xf800180f, // exp mrt0, v4, v4, v4, v4 done vm (word 0)
        0x04040404, // exp sources
        0xbf810000,
    ];
    let ps_e64: Vec<u8> = words_e64.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled_e64 = compile_graphics(Gfx1030, VARYING_VS, &ps_e64)
        .expect("compare + E64 cndmask select compiles");
    assert!(compiled_e64.ir.contains("select"), "{}", compiled_e64.ir);
}

#[test]
fn compiles_scc_cselect_b64_exec_mask() {
    // V77-D: guest uniform-branch pattern s_cmp_eq_u32 -> s_cselect_b64
    // s[0:1], exec, 0 -> s_cbranch_scc1 in captured pixel shaders.
    // Encodings verified against LLVM assembler output for gfx1030.
    let words: [u32; 8] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xbe800380, // s_mov_b32 s0, 0
        0xbf068000, // s_cmp_eq_u32 s0, 0 (SCC = true)
        0x8580807e, // s_cselect_b64 s[0:1], exec, 0
        0xf800180f, // exp mrt0, v2, v2, v2, v2 done vm (word 0)
        0x02020202, // exp sources
        0xbf810000,
    ];
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled =
        compile_graphics(Gfx1030, VARYING_VS, &ps).expect("scc + cselect_b64 mask compiles");
    assert!(compiled.ir.contains("select"), "{}", compiled.ir);

    // V77-D: NSA2 2D-array implicit sample (guest words verified against
    // LLVM disassembly): v5 = sample([v2, v3, v4], s[0:7], s[24:27]).
    use xenora_shader::{GraphicsAbi, TextureBinding};
    let mut abi = GraphicsAbi::synthetic();
    abi.texture_bindings = vec![TextureBinding {
        resource: 0,
        sampler: 24,
        texture: 0,
        sampler_index: 0,
    }];
    let words: [u32; 11] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xc80c0100, // v_interp_p1 v3, v0, attr0.y
        0xc80d0101, // v_interp_p2 v3, v1, attr0.y
        0xc8100200, // v_interp_p1 v4, v0, attr0.z
        0xc8110201, // v_interp_p2 v4, v1, attr0.z
        0xf080012a, // image_sample_2darray word 0: dmask 0x1, dim array
        0x00c00502, // word 1: u v2, dst v5, resource s0, sampler s24
        0x00000403, // word 2: v v3, array v4
        0xf800180f, // exp mrt0, v5, v5, v5, v5 done vm (word 0)
        0x05050505,
    ];
    let mut ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    ps.extend_from_slice(&0xbf810000u32.to_le_bytes());
    let compiled = xenora_shader::compile_graphics_with_abi(Gfx1030, VARYING_VS, &ps, &abi)
        .expect("NSA2 2D-array sample compiles");
    assert!(compiled.msl.contains("texture2d_array"), "{}", compiled.msl);
    assert!(
        compiled.ir.contains("sample.2darray.f32"),
        "{}",
        compiled.ir
    );
}

#[test]
fn compiles_image_load_texel_read() {
    // PHOENIX_V70_IMAGE_LOAD: authored fixture encoding
    // (fixtures/rdna2/image-load.bin): image_load v[5:8], v[2:3], s[8:15]
    // dmask:0xf. The load binds by resource SGPR with no sampler consumer.
    use xenora_shader::{GraphicsAbi, TextureBinding, compile_graphics_with_abi};
    let mut abi = GraphicsAbi::synthetic();
    abi.texture_bindings = vec![TextureBinding {
        resource: 8,
        sampler: 255,
        texture: 0,
        sampler_index: 0,
    }];
    let words: [u32; 9] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xc80c0100, // v_interp_p1 v3, v0, attr0.y
        0xc80d0101, // v_interp_p2 v3, v1, attr0.y
        0xf0001f08, 0x00020502, // image_load v[5:8], v[2:3], s[8:15] dmask:0xf
        0xf800180f, 0x08070605, // exp mrt0, v5, v6, v7, v8 done vm
        0xbf810000,
    ];
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled = compile_graphics_with_abi(Gfx1030, VARYING_VS, &ps, &abi)
        .expect("image_load texel read compiles");
    assert!(
        compiled.ir.contains("image_load.2d tex0"),
        "{}",
        compiled.ir
    );
    assert!(compiled.msl.contains("tex0.read(uint2"), "{}", compiled.msl);
}

#[test]
fn compiles_exec_compare_masked_region_with_merge() {
    // PHOENIX_V70_EXEC_REGION: cmpx_eq sets EXEC, BranchExecZero skips a
    // straight-line block, and values written inside merge at the target
    // with a per-lane select (never by executing both halves blindly).
    let words: [u32; 11] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xc80c0100, // v_interp_p1 v3, v0, attr0.y
        0xc80d0101, // v_interp_p2 v3, v1, attr0.y
        0xc8100200, // v_interp_p1 v4, v0, attr0.z
        0xc8110201, // v_interp_p2 v4, v1, attr0.z
        0x7da40704, // v_cmpx_eq_u32_e32 v4, v3 (mixed)
        0xbf880002, // s_cbranch_execz +2 (skip the next two instructions)
        0xc8100300, // v_interp_p1 v4, v0, attr0.w
        0xc8110301, // v_interp_p2 v4, v1, attr0.w
        0xbf810000,
    ];
    // Append the export at the branch target (offset 0x28): rebuild with exp.
    let mut words = words.to_vec();
    words.insert(10, 0xf800180f);
    words.insert(11, 0x04040404);
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled =
        compile_graphics(Gfx1030, VARYING_VS, &ps).expect("EXEC-masked region compiles with merge");
    assert!(compiled.ir.contains("cmpx.eq.u32"), "{}", compiled.ir);
    assert!(compiled.ir.contains("select"), "{}", compiled.ir);
}

#[test]
fn compiles_exec_compare_scalar_mov_branch_region() {
    // Logged residual shape (predicate-20261212-191209.log):
    // v_cmpx_eq_u32_e32; s_mov_b32 s2, 0x3f870a3d; s_cbranch_exec*.
    // The scalar move writes a non-EXEC SGPR and executes regardless of
    // EXEC, so the compare predicate must survive it in both the
    // relocation scan and the lifter; the masked block still merges by
    // per-lane select. The symmetric nonzero branch inverts the merge.
    for branch in [0xbf880002u32, 0xbf890002] {
        let words: Vec<u32> = vec![
            0xc8080000, // v_interp_p1 v2, v0, attr0.x
            0xc8090001, // v_interp_p2 v2, v1, attr0.x
            0xc80c0100, // v_interp_p1 v3, v0, attr0.y
            0xc80d0101, // v_interp_p2 v3, v1, attr0.y
            0xc8100200, // v_interp_p1 v4, v0, attr0.z
            0xc8110201, // v_interp_p2 v4, v1, attr0.z
            0x7da40704, // v_cmpx_eq_u32_e32 v4, v3 (mixed)
            0xbe8203ff, // s_mov_b32 s2, <literal>
            0x3f870a3d, // literal
            branch,     // s_cbranch_exec{,nz} +2 (skip the next two instructions)
            0xc8100300, // v_interp_p1 v4, v0, attr0.w
            0xc8110301, // v_interp_p2 v4, v1, attr0.w
            0xf800180f, // exp mrt0, v4, v4, v4, v4 done vm (branch target)
            0x04040404, 0xbf810000,
        ];
        let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let compiled = compile_graphics(Gfx1030, VARYING_VS, &ps)
            .expect("EXEC compare with intervening scalar move compiles");
        assert!(compiled.ir.contains("cmpx.eq.u32"), "{}", compiled.ir);
        assert!(compiled.ir.contains("select"), "{}", compiled.ir);
    }
    // A scalar move into the EXEC pair itself (s126) between compare
    // and branch destroys the predicate and must still reject.
    let words: Vec<u32> = vec![
        0xc8080000, 0xc8090001, 0xc80c0100, 0xc80d0101, 0xc8100200, 0xc8110201, 0x7da40704,
        0xbefe0380, // s_mov_b32 s126, 0
        0xbf880002, 0xc8100300, 0xc8110301, 0xf800180f, 0x04040404, 0xbf810000,
    ];
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(
        compile_graphics(Gfx1030, VARYING_VS, &ps).is_err(),
        "scalar move into EXEC between compare and branch must reject"
    );
}

#[test]
fn compiles_mixed_cmp_masklogic_branchvcczero_region() {
    // PHOENIX_V70_CMP_MIXED: guest encodings (0xd4010000/0x40002010 cmp,
    // 0x87ea007e masklogic-to-vcc, 0xbf860007 branch_vccz +7). The compare
    // reads CBV scalar s16 (negated SRC1: s16 < -s16); the masked block's
    // interpolation writes merge at the target by per-lane select.
    use xenora_shader::{ConstantBuffer, GraphicsAbi, ScalarConstant, compile_graphics_with_abi};
    let mut abi = GraphicsAbi::synthetic();
    abi.constant_buffers = vec![ConstantBuffer { slot: 4, size: 64 }];
    abi.scalar_constants = vec![ScalarConstant {
        sgpr: 16,
        slot: 4,
        word: 0,
    }];
    abi.scalar_buffers.clear();
    let words: [u32; 16] = [
        0xc8080000, // v_interp_p1 v2, v0, attr0.x
        0xc8090001, // v_interp_p2 v2, v1, attr0.x
        0xc80c0100, // v_interp_p1 v3, v0, attr0.y
        0xc80d0101, // v_interp_p2 v3, v1, attr0.y
        0xd4010000, 0x40002010, // v_cmp_lt_f32_e64 s[0:1], s16, -s16
        0x87ea007e, // s_and_b64 vcc, exec, s0
        0xbf860007, // s_cbranch_vccz +7 -> offset 0x3c
        0xc8080200, // v_interp_p1 v2, v0, attr0.z (masked, overwrites v2)
        0xc8090201, // v_interp_p2 v2, v1, attr0.z (masked)
        0xbf800000, 0xbf800000, 0xbf800000, 0xbf800000, 0xbf800000, 0xbf810000,
    ];
    // Export sits at the branch target instead of the trailing end: rebuild
    // with exp+mrt0 v4 at 0x3c and end after it.
    let mut words = words.to_vec();
    words[15] = 0xbf810000;
    words.insert(15, 0x02020202);
    words.insert(15, 0xf800180f);
    let ps: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let compiled = compile_graphics_with_abi(Gfx1030, VARYING_VS, &ps, &abi)
        .expect("mixed cmp + masklogic + branchvcczero region compiles");
    assert!(compiled.ir.contains("CmpLtF32"), "{}", compiled.ir);
    assert!(compiled.ir.contains("select"), "{}", compiled.ir);
}

#[test]
fn compiles_explicit_vertex_abi_and_maps_textures() {
    use xenora_shader::{
        ConstantBuffer, GraphicsAbi, InputRate, ScalarConstant, TextureBinding, VertexAttribute,
        VertexBuffer, VertexFormat, compile_graphics_with_abi,
    };
    // Two float4 attributes from one 32-byte vertex record, plus a scalar
    // constant from a bound constant buffer. The pixel stage samples the
    // resource/sampler pair the ABI maps to texture 2 / sampler 3.
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 32,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![
            VertexAttribute {
                vgpr: 0,
                buffer: 0,
                offset: 0,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                vgpr: 4,
                buffer: 0,
                offset: 16,
                format: VertexFormat::Float32x4,
            },
        ],
        constant_buffers: vec![ConstantBuffer { slot: 4, size: 64 }],
        scalar_constants: vec![ScalarConstant {
            sgpr: 0,
            slot: 4,
            word: 1,
        }],
        scalar_buffers: Vec::new(),
        texture_bindings: vec![TextureBinding {
            resource: 0,
            sampler: 8,
            texture: 2,
            sampler_index: 3,
        }],
        descriptor_origin_slots: Vec::new(),
    };
    let compiled = compile_graphics_with_abi(
        Gfx1030,
        VARYING_VS,
        include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin"),
        &abi,
    )
    .expect("compile the varying fixture against an explicit ABI");
    assert!(
        compiled
            .msl
            .contains("device const uint* vertex_buffer0 [[buffer(0)]]"),
        "{}",
        compiled.msl
    );
    assert!(compiled.msl.contains("uint vertex_id [[vertex_id]]"));
    assert!(compiled.msl.contains("uint instance_id [[instance_id]]"));
    assert!(!compiled.msl.contains("positions [[buffer(0)]]"));
    assert!(
        compiled
            .msl
            .contains("constant uint* scalar_buffer4 [[buffer(4)]]")
    );

    // The synthetic ABI keeps the historical vertex-buffer signature.
    let synthetic = compile_graphics(Gfx1030, VARYING_VS, VARYING_PS).unwrap();
    assert!(
        synthetic
            .msl
            .contains("device const float4* positions [[buffer(0)]]")
    );
}

fn assert_stage_error(error: &CompileError, stage: &str, offset: usize, message: &str) {
    let CompileError::GraphicsStage {
        stage: actual_stage,
        error: cause,
    } = error
    else {
        panic!("expected stage-specific error, found {error}");
    };
    assert_eq!(*actual_stage, stage);
    assert!(
        matches!(cause.as_ref(), CompileError::Verify { offset: actual, reason } if *actual == offset && reason.contains(message)),
        "{error}"
    );
}

#[test]
fn native_graphics_uses_executable_extent_beyond_fixture_limit() {
    use xenora_shader::{GraphicsAbi, compile_graphics_with_stage_abi, phoenix_v33b_graphics_code};

    let mut abi = GraphicsAbi::synthetic();
    abi.texture_bindings.clear();
    for size in [4224, 4284] {
        let mut ps = 0xbf80_0000u32
            .to_le_bytes()
            .repeat((size - CONSTANT_PS.len()) / 4);
        ps.extend_from_slice(CONSTANT_PS);
        assert_eq!(ps.len(), size);
        assert!(compile_graphics(Gfx1030, CONSTANT_VS, &ps).is_err());
        assert_eq!(phoenix_v33b_graphics_code(&ps, false).unwrap(), ps);
        compile_graphics_with_stage_abi(Gfx1030, CONSTANT_VS, &ps, &abi, &abi).unwrap();
        ps.extend_from_slice(&0xdead_beefu32.to_le_bytes());
        assert!(phoenix_v33b_graphics_code(&ps, true).is_err());
        assert!(compile_graphics_with_stage_abi(Gfx1030, CONSTANT_VS, &ps, &abi, &abi).is_err());
    }
    assert!(phoenix_v33b_graphics_code(&vec![0; 1024 * 1024 + 4], true).is_err());
}
