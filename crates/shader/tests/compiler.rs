// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_shader::{
    Architecture, CompileError, CompileOptions, ComputeOutputMemory, compile, compile_with,
};

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");

#[test]
fn repeated_compute_translation_reuses_identical_output() {
    let first = compile(Architecture::Gfx1030, FIXTURE).unwrap();
    let second = compile(Architecture::Gfx1030, FIXTURE).unwrap();
    assert!(std::sync::Arc::ptr_eq(&first.msl, &second.msl));
    assert_eq!(
        second.ir.as_ref(),
        include_str!("../../../fixtures/golden/add.ir")
    );
    assert_eq!(
        second.msl.as_ref(),
        include_str!("../../../fixtures/golden/add.metal")
    );
}

#[test]
fn compiles_original_fixture() {
    let result = compile(Architecture::Gfx1030, FIXTURE).unwrap();
    assert_eq!(result.compute_output, Some(ComputeOutputMemory::LaneLocal));
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/add.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/add.metal")
    );
}

#[test]
fn vop3_compare_to_vcc_lo_drives_a_runtime_vccz_branch() {
    let code: Vec<_> = [
        0x7e02_0281u32, // v_mov_b32_e32 v1, 1
        0x7e04_0282,    // v_mov_b32_e32 v2, 2
        0xd4c2_006a,    // v_cmp_eq_u32_e64 vcc_lo, v1, v2
        0x0202_0501,
        0xbf86_0001, // s_cbranch_vccz 1
        0x7e02_0302, // v_mov_b32_e32 v1, v2
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .chain(FIXTURE[28..].iter().copied())
    .collect();
    let shader = compile(Architecture::Gfx1030, &code).unwrap();
    assert!(
        shader
            .disassembly
            .contains("v_cmp_eq_u32_e64 vcc_lo, v1, v2")
    );
    assert!(shader.ir.contains("0008: t2 = wave.mask"));
    assert!(shader.ir.contains("0010: branch.vccz t2 -> 0x0018"));
    assert!(shader.ir.contains("join.vccz t2"));
    assert!(shader.msl.contains("lane_index >= grid"));
}

#[test]
fn vop3_compare_to_s4_rejects_later_scalar_reads() {
    for (setup, offset) in [
        (&[0x7e02_0281u32, 0x7e04_0282][..], 16), // Initialize both VGPRs.
        (&[0xbefe_0380][..], 12),                 // Empty EXEC. The VGPRs need not be initialized.
    ] {
        let code: Vec<_> = setup
            .iter()
            .copied()
            .chain([
                0xd4c2_0004, // v_cmp_eq_u32_e64 s4, v1, v2
                0x0202_0501,
                0xbf06_8004, // s_cmp_eq_u32 s4, 0
                0xbefe_03c1, // s_mov_b32 exec_lo, -1
                0x7e02_0281, // v_mov_b32_e32 v1, 1
            ])
            .flat_map(u32::to_le_bytes)
            .chain(FIXTURE[28..].iter().copied())
            .collect();
        let error = compile(Architecture::Gfx1030, &code).unwrap_err();
        assert!(
            matches!(
                error,
                CompileError::Verify {
                    offset: actual,
                    reason: "scalar source reads a runtime-only SGPR compare mask",
                } if actual == offset
            ),
            "{error}"
        );
    }
}

#[test]
fn vop3_compare_mask_cannot_be_read_as_a_buffer_descriptor() {
    let code: Vec<_> = [
        0x7e02_0281u32, // v_mov_b32_e32 v1, 1
        0x7e04_0282,    // v_mov_b32_e32 v2, 2
        0xd4c2_0004,    // v_cmp_eq_u32_e64 s4, v1, v2
        0x0202_0501,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .chain(FIXTURE[28..].iter().copied())
    .collect();
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify {
            offset: 16,
            reason: "resource descriptor reads a runtime-only SGPR compare mask",
        })
    ));
}

#[test]
fn vop3_compare_to_normal_sgpr_preserves_vcc_and_can_be_overwritten() {
    let code: Vec<_> = [
        0x7e02_0281u32, // v_mov_b32_e32 v1, 1
        0x7e04_0282,    // v_mov_b32_e32 v2, 2
        0xbeea_0381,    // s_mov_b32 vcc_lo, 1
        0xd4c2_0008,    // v_cmp_eq_u32_e64 s8, v1, v2
        0x0202_0501,
        0xbf86_0001, // s_cbranch_vccz 1
        0xbe88_0381, // s_mov_b32 s8, 1
        0xbf06_8008, // s_cmp_eq_u32 s8, 0
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .chain(FIXTURE[28..].iter().copied())
    .collect();
    let shader = compile(Architecture::Gfx1030, &code).unwrap();
    assert!(
        shader
            .ir
            .contains("0014: branch.uniform 0x001c taken=false")
    );
}

#[test]
fn data_share_round_trip_lowers_to_threadgroup_memory() {
    // buffer_load input; address = input & 0x3fc; write input+1; barrier;
    // read the adjacent slot (address ^ 4); output the returned word.
    let words = [
        0xe030_2000u32,
        0x8000_0100, // buffer_load_dword v1, v0, s[0:3], 0 idxen
        0xbf8c_3f70, // s_waitcnt vmcnt(0)
        0x7e06_02ff,
        0x0000_03fc, // v_mov_b32_e32 v3, 0x3fc
        0x3604_0701, // v_and_b32_e32 v2, v1, v3
        0x7e08_0281, // v_mov_b32_e32 v4, 1
        0x4a0a_0901, // v_add_nc_u32_e32 v5, v1, v4  (byte pattern checked below)
        0xd834_0000,
        0x0000_0502, // ds_write_b32 v2, v5
        0xbf8a_0000, // s_barrier
        0x7e0c_0284, // v_mov_b32_e32 v6, 4
        0x3a0e_0d02, // v_xor_b32_e32 v7, v2, v6   (byte pattern checked below)
        0xd8d8_0000,
        0x0800_0007, // ds_read_b32 v8, v7
        0xbf8c_c07f, // s_waitcnt lgkmcnt(0)
        0xe070_2000,
        0x8001_0800, // buffer_store_dword v8, v0, s[4:7], 0 idxen
        0xbbfd_0000, // s_waitcnt_vscnt null, 0
        0xbf81_0000, // s_endpgm
    ];
    let code: Vec<u8> = words.iter().copied().flat_map(u32::to_le_bytes).collect();
    let shader = compile(Architecture::Gfx1030, &code).unwrap();
    assert!(
        shader
            .msl
            .contains("[[max_total_threads_per_threadgroup(512)]]")
    );
    assert!(
        shader
            .msl
            .contains("threadgroup atomic_uint xenora_lds[4096]")
    );
    assert!(shader.msl.contains("atomic_store_explicit(&xenora_lds["));
    assert!(shader.msl.contains("atomic_load_explicit(&xenora_lds["));
    assert!(
        shader
            .msl
            .contains("threadgroup_barrier(mem_flags::mem_threadgroup)")
    );
    assert!(shader.ir.contains("ds.write.b32"));
    assert!(shader.ir.contains("ds.read.b32"));
}

#[test]
fn load_wait_is_required_before_using_loaded_data() {
    let mut code = FIXTURE.to_vec();
    code.drain(8..12);
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify { offset: 16, .. })
    ));
}

#[test]
fn store_wait_is_required_before_termination() {
    let mut code = FIXTURE.to_vec();
    code.drain(36..40);
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify { offset: 36, .. })
    ));
}

#[test]
fn rejects_unaligned_length_before_decoding() {
    assert!(matches!(
        compile(Architecture::Gfx1030, &FIXTURE[..FIXTURE.len() - 1]),
        Err(CompileError::InvalidLength { .. })
    ));
}

const BRANCH: &[u8] = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
const FLOAT: &[u8] = include_bytes!("../../../fixtures/rdna2/float-exact.bin");
const VOP3P: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3p-integer.bin");
const VOP3P_DOT: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3p-dot.bin");
const VOP3P_F16: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3p-f16.bin");
const VOP3P_SELECT: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3p-select.bin");
const VOP1_F16_CONVERSIONS: &[u8] =
    include_bytes!("../../../fixtures/rdna2/vop1-f16-conversions.bin");
const VOP1_INT_CONVERSIONS: &[u8] =
    include_bytes!("../../../fixtures/rdna2/vop1-int-conversions.bin");
const VOP1_HALF_ROUNDING: &[u8] = include_bytes!("../../../fixtures/rdna2/vop1-half-rounding.bin");
const VOP1_F32_FRACT_FREXP: &[u8] =
    include_bytes!("../../../fixtures/rdna2/vop1-f32-fract-frexp.bin");
const VOP2_F16: &[u8] = include_bytes!("../../../fixtures/rdna2/vop2-f16.bin");
const VOP2_PKRTZ: &[u8] = include_bytes!("../../../fixtures/rdna2/vop2-pkrtz.bin");
const VOP3_F16: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-f16.bin");

#[test]
fn compiles_the_vop3_f16_arithmetic_forms() {
    let result = compile(Architecture::Gfx1030, VOP3_F16).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-f16.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-f16.metal")
    );
    for snippet in [
        "add.f16", "sub.f16", "mul.f16", "fmac.f16", "min.f16", "max.f16",
    ] {
        assert!(result.ir.contains(snippet), "missing IR mnemonic {snippet}");
    }
}

#[test]
fn compiles_the_vop2_packed_rtz_conversion() {
    let result = compile(Architecture::Gfx1030, VOP2_PKRTZ).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop2-pkrtz.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop2-pkrtz.metal")
    );
    assert!(result.ir.contains("cvt.pkrtz.f16.f32"));
    assert!(result.msl.contains("xenora_pkrtz_f16"));
    assert!(result.msl.contains("xenora_f32_to_f16_rtz"));
}

#[test]
fn compiles_the_vop2_f16_arithmetic_forms() {
    let result = compile(Architecture::Gfx1030, VOP2_F16).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop2-f16.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop2-f16.metal")
    );
    for snippet in [
        "add.f16", "sub.f16", "mul.f16", "min.f16", "max.f16", "fmac.f16",
    ] {
        assert!(result.ir.contains(snippet), "missing IR mnemonic {snippet}");
    }
    for helper in [
        "xenora_f16_add",
        "xenora_f16_mul",
        "xenora_f16_min",
        "xenora_f16_max",
        "xenora_f16_fma",
    ] {
        assert!(result.msl.contains(helper), "missing helper {helper}");
    }
}

#[test]
fn compiles_the_vop1_f32_fract_and_frexp_forms() {
    let result = compile(Architecture::Gfx1030, VOP1_F32_FRACT_FREXP).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop1-f32-fract-frexp.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop1-f32-fract-frexp.metal")
    );
    for snippet in ["fract.f32", "frexp.mant.f32", "frexp.exp.i32.f32"] {
        assert!(result.ir.contains(snippet), "missing IR mnemonic {snippet}");
    }
    for helper in [
        "xenora_f32_fract",
        "xenora_f32_frexp_mant",
        "xenora_f32_frexp_exp",
        "xenora_f32_from_parts",
    ] {
        assert!(result.msl.contains(helper), "missing helper {helper}");
    }
}

#[test]
fn compiles_the_vop1_half_rounding_and_packing_forms() {
    let result = compile(Architecture::Gfx1030, VOP1_HALF_ROUNDING).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop1-half-rounding.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop1-half-rounding.metal")
    );
    for snippet in [
        "trunc.f16",
        "floor.f16",
        "ceil.f16",
        "rndne.f16",
        "sat.pk.u8.i16",
        "fract.f16",
        "frexp.mant.f16",
        "frexp.exp.i16.f16",
    ] {
        assert!(result.ir.contains(snippet), "missing IR mnemonic {snippet}");
    }
    // The rounding kernels are integer-only and the packed saturation is an
    // inline expression, so no host float conversion or dense helper block is
    // needed.
    for helper in [
        "xenora_f16_integral",
        "xenora_f16_fract",
        "xenora_f16_frexp_mant",
        "xenora_f16_frexp_exp",
    ] {
        assert!(result.msl.contains(helper), "missing helper {helper}");
    }
    assert!(result.msl.contains("as_type<short>"));
}

#[test]
fn compiles_the_vop1_binary32_integer_conversions() {
    let result = compile(Architecture::Gfx1030, VOP1_INT_CONVERSIONS).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop1-int-conversions.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop1-int-conversions.metal")
    );
    for snippet in ["cvt.u32.f32", "cvt.i32.f32", "cvt.f32.i4"] {
        assert!(result.ir.contains(snippet), "missing IR mnemonic {snippet}");
    }
    for helper in ["xenora_f32_to_u32", "xenora_f32_to_i32", "xenora_i4_to_f32"] {
        assert!(result.msl.contains(helper), "missing helper {helper}");
    }
}

#[test]
fn compiles_the_vop1_half_conversions() {
    let result = compile(Architecture::Gfx1030, VOP1_F16_CONVERSIONS).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop1-f16-conversions.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop1-f16-conversions.metal")
    );
    for snippet in [
        "cvt.f16.f32",
        "cvt.f32.f16",
        "cvt.f16.u16",
        "cvt.f16.i16",
        "cvt.u16.f16",
        "cvt.i16.f16",
    ] {
        assert!(result.ir.contains(snippet), "missing IR mnemonic {snippet}");
    }
    // The conversion kernels are integer-only: no host float conversion is
    // emitted for the binary16 forms.
    for helper in [
        "xenora_f32_to_f16",
        "xenora_f16_to_f32",
        "xenora_u16_to_f16",
        "xenora_i16_to_f16",
        "xenora_f16_to_u16",
        "xenora_f16_to_i16",
    ] {
        assert!(result.msl.contains(helper), "missing helper {helper}");
    }
    // Helper blocks are emitted per need: a shader that only converts does not
    // carry the packed arithmetic or the packed templates.
    for absent in ["xenora_f16_add", "xenora_pk_f16_add", "xenora_pk_f16_fma"] {
        assert!(
            !result.msl.contains(absent),
            "conversion-only shader unexpectedly carries {absent}"
        );
    }
    assert!(
        result.msl.len() < 9_000,
        "conversion-only MSL grew to {} bytes",
        result.msl.len()
    );
}

#[test]
fn compiles_the_packed_selection_and_clamp_fields() {
    let result = compile(Architecture::Gfx1030, VOP3P_SELECT).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-select.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-select.metal")
    );
    for snippet in ["sel_lo=", "sel_hi=", " clamp"] {
        assert!(result.ir.contains(snippet), "missing IR field {snippet}");
    }
    // Saturation helpers appear only for the clamped integer forms.
    assert!(
        result.msl.contains("xenora_sat_i16"),
        "missing signed saturation"
    );
    assert!(
        result.msl.contains("xenora_sat_u16"),
        "missing unsigned saturation"
    );
    assert!(
        result.msl.contains("xenora_f16_clamp01"),
        "missing binary16 clamp"
    );
    // The selected-halves expression shifts the source by 16 bits.
    assert!(result.msl.contains(">> 16u"));
}

#[test]
fn compiles_the_packed_f16_forms_with_integer_binary16_kernels() {
    let result = compile(Architecture::Gfx1030, VOP3P_F16).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-f16.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-f16.metal")
    );
    for snippet in [
        "packed.add.f16",
        "packed.mul.f16",
        "packed.min.f16",
        "packed.max.f16",
        "packed.fma.f16",
    ] {
        assert!(result.ir.contains(snippet), "missing IR op {snippet}");
    }
    // The lowering is integer-only: no Metal float or half type, no `as_type`
    // to a floating type, just 32- and 64-bit integer operations.
    assert!(result.msl.contains("xenora_f16_add"), "missing add kernel");
    assert!(result.msl.contains("xenora_f16_fma"), "missing fma kernel");
    assert!(result.msl.contains("xenora_pk_f16_max"));
    assert!(!result.msl.contains("half"), "no Metal half type");
    assert!(
        !result.msl.contains("as_type<float>"),
        "no float reinterpretation"
    );
    assert!(!result.msl.contains("float "), "no float arithmetic");
}

#[test]
fn compiles_the_packed_dot_products_with_integer_msl_kernels() {
    let result = compile(Architecture::Gfx1030, VOP3P_DOT).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-dot.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-dot.metal")
    );
    for snippet in [
        "packed.dot2.i16",
        "packed.dot2.u16",
        "packed.dot4.i8",
        "packed.dot4.u8",
        "packed.dot8.i4",
        "packed.dot8.u4",
    ] {
        assert!(result.ir.contains(snippet), "missing IR op {snippet}");
    }
    // The dot helpers are integer-only: the kernel must not contain a Metal
    // floating-point operation or conversion for these forms.
    for helper in [
        "xenora_dot2_i16",
        "xenora_dot2_u16",
        "xenora_dot4_i8",
        "xenora_dot4_u8",
        "xenora_dot8_i4",
        "xenora_dot8_u4",
    ] {
        assert!(result.msl.contains(helper), "missing MSL helper {helper}");
    }
    assert!(result.msl.contains("xenora_sext16"));
    assert!(
        result
            .msl
            .contains("uint index [[thread_position_in_grid]]")
    );
}

#[test]
fn compiles_the_packed_integer_forms_with_per_half_msl() {
    let result = compile(Architecture::Gfx1030, VOP3P).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-integer.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3p-integer.metal")
    );

    // The MSL must compute each 16-bit half from the matching half of the
    // sources; the shifts read their counts from S0[3:0] and S0[19:16].
    for snippet in [
        "packed.add.u16",
        "packed.add.i16",
        "packed.sub.u16",
        "packed.sub.i16",
        "packed.mul_lo.u16",
        "packed.min.i16",
        "packed.max.i16",
        "packed.min.u16",
        "packed.max.u16",
        "packed.lshlrev.b16",
        "packed.lshrrev.b16",
        "packed.ashrrev.i16",
        "packed.mad.i16",
        "packed.mad.u16",
    ] {
        assert!(result.ir.contains(snippet), "missing IR op {snippet}");
    }
    assert!(result.msl.contains("ushort(t0 >> 16u)"));
    assert!(result.msl.contains(">> 16u) & 0xfu"));
}

#[test]
fn uniform_branch_selects_each_known_path() {
    let taken = compile(Architecture::Gfx1030, BRANCH).unwrap();
    assert_eq!(
        taken.ir.as_ref(),
        include_str!("../../../fixtures/golden/bitwise-branch.ir")
    );
    assert_eq!(
        taken.msl.as_ref(),
        include_str!("../../../fixtures/golden/bitwise-branch.metal")
    );

    let mut equal = BRANCH.to_vec();
    equal[17] = 0x87; // Compare s8 with 7 instead of 6.
    let fallthrough = compile(Architecture::Gfx1030, &equal).unwrap();
    assert!(fallthrough.ir.contains("branch.uniform 0x0020 taken=false"));
    assert!(!fallthrough.ir.contains("and.b32"));
    assert!(fallthrough.ir.contains("const.u32 0x00000000"));
}

#[test]
fn rejects_branch_into_a_literal_word() {
    let mut invalid = BRANCH.to_vec();
    invalid[20] = 3; // Branch to byte 36, inside the literal move at byte 32.
    assert!(matches!(
        compile(Architecture::Gfx1030, &invalid),
        Err(CompileError::Decode(error)) if error.offset == 20
    ));
}

#[test]
fn compiles_only_proven_exact_float_operations() {
    let result = compile(Architecture::Gfx1030, FLOAT).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/float-exact.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/float-exact.metal")
    );

    // The guide's rule for the arithmetic forms (12.7, page 131) is a rounded
    // binary32 operation, so the compiler does not refuse a value whose
    // domain it cannot see: the operands are in VGPRs and their values are
    // only known at run time. A value outside the domain is refused there by
    // the interpreters, which the semantic-review crate checks.
    let mut invalid = FLOAT.to_vec();
    invalid[16..20].copy_from_slice(&0x007f_ffffu32.to_le_bytes());
    assert!(compile(Architecture::Gfx1030, &invalid).is_ok());
}

#[test]
fn enforces_the_fixture_size_limit_before_decoding() {
    assert!(matches!(
        compile(Architecture::Gfx1030, &[]),
        Err(CompileError::InvalidLength { bytes: 0 })
    ));
    let mut code = FIXTURE.to_vec();
    // PHOENIX_NATIVE_BATCH_V9: exercise the new 4096-byte bound.
    code.splice(
        ..0,
        [0x70, 0x3f, 0x8c, 0xbf].repeat((4096 - FIXTURE.len()) / 4),
    );
    assert!(compile(Architecture::Gfx1030, &code).is_ok());
    code.extend_from_slice(&[0; 4]);
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::InvalidLength { bytes: 4100 })
    ));
}

#[test]
fn preserves_the_decoder_diagnostic_and_error_source() {
    let error = compile(Architecture::Gfx1030, &[0xff; 4]).unwrap_err();
    let expected = "gfx1030 decode at byte 0x0: unsupported opcode in 0xffffffff";
    assert_eq!(error.to_string(), expected);
    assert_eq!(
        std::error::Error::source(&error).unwrap().to_string(),
        expected
    );
}

#[test]
fn rejects_register_moves_into_index_and_outstanding_load_destinations() {
    for (offset, instruction) in [
        (12, [0x01, 0x03, 0x00, 0x7e]), // v_mov_b32_e32 v0, v1
        (24, [0x02, 0x03, 0x02, 0x7e]), // v_mov_b32_e32 v1, v2
    ] {
        let mut code = FIXTURE.to_vec();
        if offset == 24 {
            // Move the load wait after the register move. v2 is initialized.
            code.drain(8..12);
            code.splice(16..16, instruction);
        } else {
            code.splice(offset..offset, instruction);
        }
        let expected_offset = if offset == 24 { 16 } else { offset };
        assert!(matches!(
            compile(Architecture::Gfx1030, &code),
            Err(CompileError::Verify {
                offset,
                reason: "move writes the index register or replaces a pending load",
            }) if offset == expected_offset
        ));
    }
}

#[test]
fn refuses_to_terminate_with_an_outstanding_load() {
    let mut code = FIXTURE.to_vec();
    // Add a second input load after the completed store. An output exists,
    // but the new load still needs its own wait.
    code.splice(40..40, FIXTURE[..8].iter().copied());
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify {
            offset: 48,
            reason: "termination requires one completed store and no pending loads",
        })
    ));
}

#[test]
fn protects_reserved_scalar_resource_registers() {
    let mut code = FIXTURE.to_vec();
    code.splice(..0, 0xbe87_0380u32.to_le_bytes()); // s_mov_b32 s7, 0
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify {
            offset: 0,
            reason: "scalar move would modify a resource descriptor",
        })
    ));
    code[2] = 0x88; // s8 is outside both resource descriptors.
    assert!(compile(Architecture::Gfx1030, &code).is_ok());
}

#[test]
fn proves_a_float_product_using_multiplication() {
    let mut code: Vec<_> = [
        0x7e02_02ffu32, // v_mov_b32_e32 v1, 0x4e800000 (2^30)
        0x4e80_0000,
        0x7e04_02ff, // v_mov_b32_e32 v2, 0x40000000 (2.0)
        0x4000_0000,
        0x1006_0501, // v_mul_f32_e32 v3, v1, v2
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    code.extend_from_slice(&FIXTURE[28..]);
    code[25] = 3; // Store v3.
    // The product 2^31 is exact, while 2^30 + 2 is not representable.
    let shader = compile(Architecture::Gfx1030, &code).unwrap();
    assert!(shader.ir.contains("mul.f32 t0, t1"));
    assert!(
        shader
            .msl
            .contains("as_type<float>(t0) * as_type<float>(t1)")
    );
}

#[test]
fn rejects_load_into_index_or_before_waiting_on_previous_load() {
    let mut code = FIXTURE.to_vec();
    code[5] = 0; // Load into reserved v0.
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify { offset: 0, .. })
    ));
    let mut code = FIXTURE.to_vec();
    code.splice(8..8, FIXTURE[..8].iter().copied());
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify { offset: 8, .. })
    ));
}

#[test]
fn checks_fixture_layout_and_bindings_even_in_skipped_code() {
    for (prefix, expected_offset, expected_reason) in [
        (
            &[0xbf82_0001u32, 0xbf81_0000][..], // Skip an early s_endpgm.
            8,
            "instruction follows program termination",
        ),
        (
            &[0xbf82_0002, 0xe030_2000, 0x8001_0100], // Skip load from s[4:7].
            4,
            "unsupported resource or buffer index",
        ),
        (
            &[0xbf82_0002, 0xe070_2000, 0x8000_0100], // Skip store to s[0:3].
            4,
            "unsupported resource or buffer index",
        ),
    ] {
        let code: Vec<_> = prefix
            .iter()
            .copied()
            .flat_map(u32::to_le_bytes)
            .chain(FIXTURE.iter().copied())
            .collect();
        assert!(matches!(
            compile(Architecture::Gfx1030, &code),
            Err(CompileError::Verify { offset, reason })
                if offset == expected_offset && reason == expected_reason
        ));
    }

    // A structurally valid instruction on the skipped path need not read an
    // initialized register. Here v_mov_b32_e32 v1, v255 never runs.
    let code: Vec<_> = [0xbf82_0001u32, 0x7e02_03ff]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .chain(FIXTURE.iter().copied())
        .collect();
    let compiled = compile(Architecture::Gfx1030, &code).unwrap();
    assert!(compiled.ir.contains("branch.uniform 0x0008 taken=true"));
    assert!(compiled.msl.contains("uint t1 = input[index];"));
    assert!(compiled.msl.contains("output[index] = t3;"));
}

#[test]
fn scalar_alu_results_reach_the_kernel_as_constants() {
    let code = include_bytes!("../../../fixtures/rdna2/scalar-alu.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/scalar-alu.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/scalar-alu.metal")
    );
}

#[test]
fn scalar_logic_results_reach_the_kernel_as_constants() {
    let code = include_bytes!("../../../fixtures/rdna2/scalar-logic.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/scalar-logic.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/scalar-logic.metal")
    );
}

#[test]
fn scalar_compare_results_resolve_every_branch() {
    let code = include_bytes!("../../../fixtures/rdna2/scalar-compare.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/scalar-compare.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/scalar-compare.metal")
    );
}

#[test]
fn scalar_immediate_results_resolve_every_branch() {
    let code = include_bytes!("../../../fixtures/rdna2/scalar-immediate.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/scalar-immediate.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/scalar-immediate.metal")
    );
}

#[test]
fn scalar_unary_results_reach_the_kernel_as_constants() {
    let code = include_bytes!("../../../fixtures/rdna2/scalar-unary.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/scalar-unary.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/scalar-unary.metal")
    );
}

#[test]
fn scalar_arith_results_reach_the_kernel_as_constants() {
    let code = include_bytes!("../../../fixtures/rdna2/scalar-arith.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/scalar-arith.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/scalar-arith.metal")
    );
}

#[test]
fn vector_integer_forms_lower_to_per_lane_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-integer.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-integer.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-integer.metal")
    );
}

#[test]
fn vop3_integer_forms_lower_to_per_lane_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-integer.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-integer.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-integer.metal")
    );
}

#[test]
fn vop3_float_arithmetic_forms_lower_to_bit_exact_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-float-arithmetic.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-float-arithmetic.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-float-arithmetic.metal")
    );
}

#[test]
fn vop3_unary_conversion_forms_lower_to_per_lane_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-unary-conversion.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-unary-conversion.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-unary-conversion.metal")
    );
}

#[test]
fn vop3_unary_integer_forms_lower_to_per_lane_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-unary-integer.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-unary-integer.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-unary-integer.metal")
    );
}

#[test]
fn vop3_unary_rounding_forms_lower_to_bit_exact_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-unary-rounding.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-unary-rounding.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-unary-rounding.metal")
    );
}

#[test]
fn vop1_floor_rpi_conversions_lower_to_bit_exact_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop1-floor-rpi.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop1-floor-rpi.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop1-floor-rpi.metal")
    );
    for snippet in ["cvt.flr.i32.f32", "cvt.rpi.i32.f32"] {
        assert!(
            compiled.ir.contains(snippet),
            "missing IR mnemonic {snippet}"
        );
    }
}

#[test]
fn vop3_half_conversions_lower_to_bit_exact_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-half-conversion.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-half-conversion.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-half-conversion.metal")
    );
    for snippet in ["cvt.f16.f32", "cvt.f32.f16"] {
        assert!(
            compiled.ir.contains(snippet),
            "missing IR mnemonic {snippet}"
        );
    }
}

#[test]
fn vop3_integer_ternary_forms_lower_to_per_lane_templates() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-int-ternary.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-int-ternary.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-int-ternary.metal")
    );
}

#[test]
fn vector_f_and_t_compares_lower_to_operand_free_wave_masks() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-compare-ft.bin");
    let result = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-compare-ft.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-compare-ft.metal")
    );
}

#[test]
fn vector_compares_lower_to_per_thread_wave_masks_and_selects() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-compare.bin");
    let result = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-compare.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-compare.metal")
    );
}

#[test]
fn vop3_compare_forms_lower_to_wave_masks() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-compare.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-compare.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-compare.metal")
    );
}

#[test]
fn vop3_compare64_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-compare64.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-compare64.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-compare64.metal")
    );
}

#[test]
fn mubuf_subdword_fixtures_match_ir_and_msl_goldens() {
    for (code, ir, metal) in [
        (
            include_bytes!("../../../fixtures/rdna2/mubuf-subdword-load.bin").as_slice(),
            include_str!("../../../fixtures/golden/mubuf-subdword-load.ir"),
            include_str!("../../../fixtures/golden/mubuf-subdword-load.metal"),
        ),
        (
            include_bytes!("../../../fixtures/rdna2/mubuf-subdword-store.bin").as_slice(),
            include_str!("../../../fixtures/golden/mubuf-subdword-store.ir"),
            include_str!("../../../fixtures/golden/mubuf-subdword-store.metal"),
        ),
    ] {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        assert_eq!(compiled.ir.as_ref(), ir);
        assert_eq!(compiled.msl.as_ref(), metal);
    }
}

#[test]
fn vop3_compare_const_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-compare-const.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-compare-const.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-compare-const.metal")
    );
}

#[test]
fn vop3_carry_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/vop3-carry.bin");
    let result = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vop3-carry.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vop3-carry.metal")
    );
}

#[test]
fn vector_vcc_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-vcc.bin");
    let result = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        result.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-vcc.ir")
    );
    assert_eq!(
        result.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-vcc.metal")
    );
}

#[test]
fn vop1_integer_fixture_lowers_unary_and_masked_swap() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-unary.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-unary.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-unary.metal")
    );
}

#[test]
fn vop1_float_rounding_fixture_lowers_to_integer_bit_operations() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-round.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-round.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-round.metal")
    );
    // No Metal float operation or reinterpretation: fast math cannot apply.
    assert!(!compiled.msl.contains("as_type") && !compiled.msl.contains("float"));
}

#[test]
fn vopc_f32_fixture_compares_binary32_bits_without_float_operations() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-compare-f32.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-compare-f32.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-compare-f32.metal")
    );
    // NaN, zero and order tests are integer operations on the bits, so the
    // Metal math mode cannot change a NaN or signed-zero result (#786).
    assert!(!compiled.msl.contains("as_type<float>") && !compiled.msl.contains("isnan"));
}

#[test]
fn vop1_int_to_f32_fixture_lowers_to_integer_bit_operations() {
    let code = include_bytes!("../../../fixtures/rdna2/vector-convert.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/vector-convert.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/vector-convert.metal")
    );
    // No Metal float conversion: its rounding mode and fast math cannot apply.
    assert!(!compiled.msl.contains("as_type") && !compiled.msl.contains("float"));
}

#[test]
fn data_share_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/data-share.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/data-share.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/data-share.metal")
    );
}

#[test]
fn data_share_atomic_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/data-share-atomic.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/data-share-atomic.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/data-share-atomic.metal")
    );
}

#[test]
fn data_share_pair_fixture_matches_ir_and_msl_goldens() {
    let code = include_bytes!("../../../fixtures/rdna2/data-share-pair.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.ir.as_ref(),
        include_str!("../../../fixtures/golden/data-share-pair.ir")
    );
    assert_eq!(
        compiled.msl.as_ref(),
        include_str!("../../../fixtures/golden/data-share-pair.metal")
    );
}

// --- Opt-in constant folding: hand-computed known-answer fixtures -------------
// Instruction words are built by hand to match the existing RDNA2 fixture shape
// (load, wait, mov literals, op, store). Expected constants are derived from the
// RDNA2 guide / MSL templates in lib.rs, then checked against fold-on IR. Fold-off
// (and default compile) must leave the op mnemonic in the IR.

/// The three synthetic binding ABI descriptor loads of the image-sample
/// fixtures: s[8:11] from offset 0x0, s[12:15] from 0x10, s[16:19] from 0x20.
const IMAGE_SAMPLE_LOADS: [u32; 6] = [
    0xf428_0200,
    0xfa00_0000,
    0xf428_0300,
    0xfa00_0010,
    0xf428_0400,
    0xfa00_0020,
];

fn image_sample_program(loads: &[u32], extra: &[u32]) -> Vec<u8> {
    let mut program: Vec<u32> = (0..12).map(|index| 0xbe88_0380 + (index << 16)).collect();
    program.extend_from_slice(loads);
    program.push(0xbf8c_c07f); // s_waitcnt lgkmcnt(0)
    program.extend_from_slice(extra);
    program.extend([
        0x7e04_0280, // v_mov_b32_e32 v2, 0
        0x7e06_0280, // v_mov_b32_e32 v3, 0
        0xf09c_0108, // image_sample_lz v5, v[2:3], s[8:15], s[16:19]
        0x0082_0502,
        0xe070_2000, // buffer_store_dword v5, v0, s[4:7], 0 idxen
        0x8001_0500,
        0xbbfd_0000, // s_waitcnt_vscnt null, 0
        0xbf81_0000, // s_endpgm
    ]);
    words(&program)
}

#[test]
fn compiles_image_sample_with_the_three_descriptor_loads() {
    compile(
        Architecture::Gfx1030,
        &image_sample_program(&IMAGE_SAMPLE_LOADS, &[]),
    )
    .expect("the synthetic descriptor loads satisfy the binding contract");
}

#[test]
fn refuses_image_sample_without_descriptor_loads() {
    let error = compile(Architecture::Gfx1030, &image_sample_program(&[], &[])).unwrap_err();
    assert!(
        matches!(
            error,
            CompileError::DescriptorProvenance {
                register: 8,
                expected: "s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0",
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn refuses_image_sample_with_a_descriptor_load_at_the_wrong_offset() {
    let mut loads = IMAGE_SAMPLE_LOADS;
    loads[3] = 0xfa00_0000; // s[12:15] from offset 0x0 instead of 0x10
    let error = compile(Architecture::Gfx1030, &image_sample_program(&loads, &[])).unwrap_err();
    assert!(
        matches!(
            error,
            CompileError::DescriptorProvenance { register: 12, .. }
        ),
        "{error:?}"
    );
}

#[test]
fn refuses_image_sample_with_a_narrow_descriptor_load() {
    let mut loads = IMAGE_SAMPLE_LOADS;
    loads[4] = 0xf424_0400; // dwordx2 into s[16:17] instead of dwordx4
    let error = compile(Architecture::Gfx1030, &image_sample_program(&loads, &[])).unwrap_err();
    assert!(
        matches!(
            error,
            CompileError::DescriptorProvenance { register: 16, .. }
        ),
        "{error:?}"
    );
}

#[test]
fn refuses_image_sample_after_a_later_descriptor_write() {
    // s_mov_b32 s8, 0 after the completed descriptor loads.
    let error = compile(
        Architecture::Gfx1030,
        &image_sample_program(&IMAGE_SAMPLE_LOADS, &[0xbe88_0380]),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            CompileError::DescriptorProvenance { register: 8, .. }
        ),
        "{error:?}"
    );
}

/// The six assembled MIMG image-sample fixtures. Each writes a different DMASK
/// component or an explicit LOD, so the compiled IR and MSL name the form, the
/// sampled channels and the level.
const IMAGE_SAMPLE_FIXTURES: [(&[u8], &str, &str, u32); 7] = [
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask1.bin"),
        "sample_lz.2d.f32",
        "r",
        0x0000_0000,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask8.bin"),
        "sample_lz.2d.f32",
        "a",
        0x0000_0000,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask5.bin"),
        "sample_lz.2d.f32",
        "rb",
        0x0000_0000,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmaskf.bin"),
        "sample_lz.2d.f32",
        "rgba",
        0x0000_0000,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-l-lod0.bin"),
        "sample_l.2d.f32",
        "rgba",
        0x0000_0000,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-l-lod1.bin"),
        "sample_l.2d.f32",
        "rgba",
        0x3f80_0000,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/image-sample-b.bin"),
        "sample_b.2d.f32",
        "rgba",
        0x3f80_0000,
    ),
];

/// The channel each DMASK-selected component selects in the generated MSL, in
/// the order the components are written.
fn sampled_channels(msl: &str) -> String {
    msl.lines()
        .filter(|line| line.contains("tex0.sample("))
        .map(|line| {
            let (_, tail) = line.rsplit_once('.').expect("a sampled channel");
            tail.chars().next().expect("a sampled channel")
        })
        .collect()
}

/// The MSL operand of the sample's `level(...)` argument.
fn sample_level_operand(msl: &str) -> String {
    let line = msl
        .lines()
        .find(|line| line.contains("tex0.sample("))
        .expect("a sampled texture");
    let start = line
        .find("level(as_type<float>(")
        .expect("an explicit level")
        + "level(as_type<float>(".len();
    let tail = &line[start..];
    tail[..tail.find("))").expect("the end of the level")].to_string()
}

/// The DMASK bit order is R, G, B, A (guide Table 41, printed page 69), so a
/// masked sample reads exactly those channels of the texel, in that order, and
/// an explicit LOD reaches the level the fixture asks for.
#[test]
fn image_sample_lowers_to_the_documented_channels_and_level() {
    for (fixture, form, channels, level) in IMAGE_SAMPLE_FIXTURES {
        let compiled = compile(Architecture::Gfx1030, fixture).expect("compile the fixture");
        assert!(
            compiled.ir.contains(form),
            "the IR must name {form}: {}",
            compiled.ir
        );
        assert_eq!(
            sampled_channels(&compiled.msl),
            channels,
            "the MSL must sample the DMASK channels in R, G, B, A order: {}",
            compiled.msl
        );
        let operand = sample_level_operand(&compiled.msl.as_ref());
        assert!(
            compiled
                .msl
                .contains(&format!("uint {operand} = 0x{level:08x}u;")),
            "the level must be the fixture's LOD: {}",
            compiled.msl
        );
    }
}

/// The image-sample program with an initialised destination and a partial EXEC
/// mask: the masked lanes sample and the rest keep the prior destination value.
fn image_sample_program_with_exec(mask: u32) -> Vec<u8> {
    let mut program: Vec<u32> = (0..12).map(|index| 0xbe88_0380 + (index << 16)).collect();
    program.extend_from_slice(&IMAGE_SAMPLE_LOADS);
    program.extend([
        0xbf8c_c07f,        // s_waitcnt lgkmcnt(0)
        0x7e04_0280,        // v_mov_b32_e32 v2, 0
        0x7e06_0280,        // v_mov_b32_e32 v3, 0
        0x7e0a_0280,        // v_mov_b32_e32 v5, 0
        0xbefe_0380 | mask, // s_mov_b32 exec_lo, mask
        0xf09c_0108,        // image_sample_lz v5, v[2:3], s[8:15], s[16:19] dmask:0x1
        0x0082_0502,
        0xbefe_03c1, // s_mov_b32 exec_lo, -1: the store needs a full wave
        0xe070_2000, // buffer_store_dword v5, v0, s[4:7], 0 idxen
        0x8001_0500,
        0xbbfd_0000, // s_waitcnt_vscnt null, 0
        0xbf81_0000, // s_endpgm
    ]);
    words(&program)
}

/// A partially active image sample writes only the lanes the EXEC mask selects
/// and leaves the other lanes with the value their destination already held.
#[test]
fn image_sample_under_a_partial_exec_keeps_the_prior_destination() {
    let compiled = compile(Architecture::Gfx1030, &image_sample_program_with_exec(5))
        .expect("compile a partially active image sample");
    assert!(
        compiled.ir.contains("merge.lanes mask=0x00000005"),
        "the IR must merge the sample with the prior destination: {}",
        compiled.ir
    );
    assert!(
        compiled
            .msl
            .contains("((0x00000005u >> (index & 31u)) & 1u) != 0u ?"),
        "the sampled value must reach only the lanes the mask selects: {}",
        compiled.msl
    );
}

/// Every translated sample checks its domain before the result is used: finite
/// coordinates always, a whole mip level for an explicit LOD, and only in the
/// lanes EXEC selects. A failing lane sets the `[[buffer(2)]]` fault word.
#[test]
fn image_samples_guard_their_runtime_domain() {
    for (fixture, form, _, _) in IMAGE_SAMPLE_FIXTURES {
        let compiled = compile(Architecture::Gfx1030, fixture).expect("compile image sample");
        let msl = &compiled.msl;
        assert!(
            msl.contains("device atomic_uint* fault [[buffer(2)]]"),
            "{msl}"
        );
        assert!(
            msl.contains("static inline bool xenora_finite(uint bits)")
                && msl.contains("static inline bool xenora_whole_level(uint bits, uint levels)"),
            "{msl}"
        );
        let samples = msl.matches(".sample(samp0").count();
        let guards = msl
            .matches("atomic_fetch_or_explicit(fault, bad, memory_order_relaxed)")
            .count();
        assert_eq!(samples, guards, "every sample is guarded: {msl}");
        assert_eq!(
            msl.matches("bad |= 2u;").count(),
            samples,
            "coordinate check: {msl}"
        );
        let lod_checks = msl
            .matches("tex0.get_num_mip_levels())) { bad |= 1u; }")
            .count();
        if form == "sample_l.2d.f32" || form == "sample_b.2d.f32" {
            assert_eq!(lod_checks, samples, "explicit LOD check: {msl}");
            assert!(
                compiled.ir.contains(", lod t"),
                "IR names the LOD: {}",
                compiled.ir
            );
        } else {
            assert_eq!(lod_checks, 0, "LZ has no LOD to check: {msl}");
        }
        // Full EXEC: the guard has no lane condition.
        assert!(msl.contains("if (bad != 0u) {"), "{msl}");
    }
    assert_eq!(xenora_shader::SAMPLE_FAULT_LOD, 1);
    assert_eq!(xenora_shader::SAMPLE_FAULT_COORDINATES, 2);
}

/// Under a partial EXEC only the selected lanes may report a domain fault, so
/// an inactive lane's coordinate cannot refuse the dispatch.
#[test]
fn image_sample_domain_guard_follows_a_partial_exec() {
    let compiled = compile(Architecture::Gfx1030, &image_sample_program_with_exec(5))
        .expect("compile a partially active image sample");
    assert!(
        compiled
            .msl
            .contains("if (bad != 0u && ((0x00000005u >> (index & 31u)) & 1u) != 0u) {"),
        "{}",
        compiled.msl
    );
    assert!(
        compiled.ir.contains("exec=0x00000005"),
        "{}",
        compiled.ir.as_ref()
    );
}

/// IMAGE_GATHER4 writes four positions even though DMASK selects exactly one
/// texture channel. The lowering must preserve the documented position order
/// and guard every generated gather expression.
#[test]
fn image_gather4_lowers_positions_channel_and_domain_guards() {
    let fixture = include_bytes!("../../../fixtures/rdna2/image-gather4.bin");
    let compiled = compile(Architecture::Gfx1030, fixture).expect("compile image_gather4");
    assert_eq!(
        compiled.ir.matches("gather4.2d.f32").count(),
        4,
        "{}",
        compiled.ir
    );
    for position in 0..4 {
        assert!(
            compiled.ir.contains(&format!("[r][{position}]")),
            "missing position {position}: {}",
            compiled.ir
        );
    }
    assert_eq!(
        compiled.msl.matches(".gather(samp0").count(),
        4,
        "{}",
        compiled.msl
    );
    assert!(
        compiled.msl.contains("component::x"),
        "{}",
        compiled.msl.as_ref()
    );
    assert_eq!(
        compiled
            .msl
            .matches("atomic_fetch_or_explicit(fault, bad, memory_order_relaxed)")
            .count(),
        4,
        "every gather expression is domain-guarded: {}",
        compiled.msl
    );
    assert!(
        !compiled.msl.contains("xenora_whole_level(t"),
        "gather has no explicit LOD call: {}",
        compiled.msl
    );

    for (dmask, component) in [(2u8, "y"), (4, "z"), (8, "w")] {
        let mut fixture = fixture.to_vec();
        let mimg = fixture.len() - 24;
        assert_eq!(fixture[mimg + 1], 1);
        fixture[mimg + 1] = dmask;
        let compiled =
            compile(Architecture::Gfx1030, &fixture).expect("compile gather DMASK variant");
        assert!(
            compiled.msl.contains(&format!("component::{component}")),
            "{}",
            compiled.msl
        );
    }
}

/// The four gather destinations are independent architectural writes. Under a
/// partial EXEC mask each active value merges with that destination's prior
/// lane value instead of overwriting inactive lanes.
#[test]
fn image_gather4_under_a_partial_exec_merges_every_destination() {
    let mut program: Vec<u32> = (0..12).map(|index| 0xbe88_0380 + (index << 16)).collect();
    program.extend_from_slice(&IMAGE_SAMPLE_LOADS);
    program.extend([
        0xbf8c_c07f, // s_waitcnt lgkmcnt(0)
        0x7e04_0280, // v_mov_b32_e32 v2, 0
        0x7e06_0280, // v_mov_b32_e32 v3, 0
        0x7e0a_0280, // v_mov_b32_e32 v5, 0
        0x7e0c_0280, // v_mov_b32_e32 v6, 0
        0x7e0e_0280, // v_mov_b32_e32 v7, 0
        0x7e10_0280, // v_mov_b32_e32 v8, 0
        0xbefe_0385, // s_mov_b32 exec_lo, 5
        0xf100_0108, // image_gather4 v[5:8], v[2:3], s[8:15], s[16:19] dmask:0x1
        0x0082_0502,
        0xbefe_03c1, // s_mov_b32 exec_lo, -1
        0xe070_2000, // buffer_store_dword v5, v0, s[4:7], 0 idxen
        0x8001_0500,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let compiled = compile(Architecture::Gfx1030, &words(&program))
        .expect("compile partially active image_gather4");
    assert_eq!(
        compiled.ir.matches("merge.lanes mask=0x00000005").count(),
        4,
        "{}",
        compiled.ir
    );
    assert!(
        compiled.ir.matches("exec=0x00000005").count() >= 4,
        "{}",
        compiled.ir
    );
    assert!(
        compiled
            .msl
            .contains("if (bad != 0u && ((0x00000005u >> (index & 31u)) & 1u) != 0u)"),
        "{}",
        compiled.msl
    );
}

/// IMAGE_SAMPLE_D lowers explicit derivatives through Xenora's bounded
/// maximum-scaled-footprint mip proof, checks every coordinate and derivative,
/// and samples the proven integer level.
#[test]
fn image_sample_d_lowers_derivative_mip_domain_and_channels() {
    let fixture = include_bytes!("../../../fixtures/rdna2/image-sample-d.bin");
    let compiled = compile(Architecture::Gfx1030, fixture).expect("compile image_sample_d");
    assert_eq!(
        compiled.ir.matches("sample_d.2d.f32").count(),
        4,
        "{}",
        compiled.ir
    );
    assert_eq!(
        compiled
            .msl
            .matches("sample_d_mip = xenora_power2_mip")
            .count(),
        4,
        "{}",
        compiled.msl
    );
    assert!(
        compiled.msl.contains("float sample_d_f0"),
        "{}",
        compiled.msl
    );
    assert!(
        compiled.msl.contains("level(float(sample_d_safe_mip_"),
        "{}",
        compiled.msl
    );
    assert_eq!(
        compiled
            .msl
            .matches("atomic_fetch_or_explicit(fault, bad, memory_order_relaxed)")
            .count(),
        4,
        "every explicit-derivative sample is domain-guarded: {}",
        compiled.msl
    );
    for channel in ["r", "g", "b", "a"] {
        assert!(
            compiled.ir.contains(&format!("[{channel}] exec=")),
            "{}",
            compiled.ir
        );
    }
}

/// IMAGE_SAMPLE_B shares the same sampler/resource binding contract as the
/// other sampling forms. This is a regression test for the binding verifier's
/// coverage of opcode 37.
#[test]
fn image_sample_b_uses_the_synthetic_binding_contract() {
    let fixture = include_bytes!("../../../fixtures/rdna2/image-sample-b.bin");
    compile(Architecture::Gfx1030, fixture).expect("compile image_sample_b");
    let mut wrong = fixture.to_vec();
    // Move the sampler field from s[16:19] to s[12:15] in the second MIMG word.
    let mimg = wrong.len() - 24;
    assert_eq!(wrong[mimg + 6], 0x82);
    wrong[mimg + 6] = 0x62;
    let error = compile(Architecture::Gfx1030, &wrong).unwrap_err();
    assert!(matches!(error, CompileError::Verify { .. }), "{error:?}");
}

/// A program without an image sample keeps the two-buffer kernel signature.
#[test]
fn programs_without_samples_bind_no_fault_word() {
    for fixture in [FIXTURE, BRANCH, FLOAT] {
        let compiled = compile(Architecture::Gfx1030, fixture).expect("compile fixture");
        assert!(!compiled.msl.contains("fault"), "{}", compiled.msl.as_ref());
        assert!(
            !compiled.msl.contains("xenora_finite"),
            "{}",
            compiled.msl.as_ref()
        );
    }
}

/// The preparation witnesses are now the first typed-load contract fixtures:
/// non-NSA 2D image_load/image_load_mip with UNORM integer addressing, a
/// linear RGBA8 resource and a zero out-of-range result.
const IMAGE_LOAD_FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/image-load.bin");
const IMAGE_LOAD_MIP_FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/image-load-mip.bin");
const IMAGE_GET_RESINFO_FIXTURE: &[u8] =
    include_bytes!("../../../fixtures/rdna2/image-get-resinfo.bin");

#[test]
fn typed_image_loads_compile_to_bounded_texture_reads() {
    for (fixture, form) in [
        (IMAGE_LOAD_FIXTURE, "image_load.2d.f32"),
        (IMAGE_LOAD_MIP_FIXTURE, "image_load_mip.2d.f32"),
    ] {
        let compiled = compile(Architecture::Gfx1030, fixture).expect("compile typed image load");
        assert!(
            compiled.ir.contains(form),
            "{}: {}",
            form,
            compiled.ir.as_ref()
        );
        assert!(
            compiled
                .msl
                .contains("texture2d<float, access::read> tex0 [[texture(0)]]"),
            "typed reads use read access: {}",
            compiled.msl
        );
        assert!(
            !compiled.msl.contains("sampler samp0")
                && !compiled.msl.contains("fault [[buffer(2)]]"),
            "typed loads have no sampler or sample fault word: {}",
            compiled.msl
        );
        assert_eq!(
            compiled.msl.matches("tex0.read(uint2").count(),
            4,
            "dmask 0xf reads R, G, B and A: {}",
            compiled.msl
        );
        assert_eq!(
            compiled.msl.matches("tex0.get_num_mip_levels()").count(),
            4,
            "every component bounds-checks the mip: {}",
            compiled.msl
        );
        assert!(
            compiled.msl.contains("tex0.get_width") && compiled.msl.contains("tex0.get_height"),
            "coordinates are bounds-checked before every read: {}",
            compiled.msl
        );
    }
}

#[test]
fn image_get_resinfo_compiles_to_bounded_texture_dimension_queries() {
    let compiled = compile(Architecture::Gfx1030, IMAGE_GET_RESINFO_FIXTURE)
        .expect("compile resource-information fixture");
    assert!(
        compiled.ir.contains("image_get_resinfo.2d.u32"),
        "{}",
        compiled.ir
    );
    assert!(
        compiled
            .msl
            .contains("texture2d<float, access::read> tex0 [[texture(0)]]"),
        "resource queries use read-only texture metadata access: {}",
        compiled.msl
    );
    for component in ["width", "height", "depth", "mip_count"] {
        assert!(
            compiled.ir.contains(component),
            "missing {component}: {}",
            compiled.ir
        );
    }
    assert_eq!(
        compiled.msl.matches("tex0.get_num_mip_levels()").count(),
        5,
        "four validity checks plus the mip-count result: {}",
        compiled.msl
    );
    assert!(
        compiled.msl.contains("tex0.get_width") && compiled.msl.contains("tex0.get_height"),
        "{}",
        compiled.msl
    );
    assert!(
        !compiled.msl.contains("sampler samp0") && !compiled.msl.contains("fault [[buffer(2)]]"),
        "queries have no sampler or fault word: {}",
        compiled.msl
    );
}

#[test]
fn typed_image_load_requires_the_two_resource_descriptor_loads() {
    let mut program: Vec<u32> = (0..12).map(|index| 0xbe88_0380 + (index << 16)).collect();
    program.extend([
        0xbf8c_c07f, // s_waitcnt lgkmcnt(0), without the resource loads
        0x7e04_0280, // v_mov_b32_e32 v2, 0
        0x7e06_0280, // v_mov_b32_e32 v3, 0
        0xf000_1f08, // image_load v5, v[2:3], s[8:15] dmask:0x1 dim:SQ_RSRC_IMG_2D unorm
        0x0002_0502,
        0xbf81_0000, // s_endpgm
    ]);
    let error = compile(Architecture::Gfx1030, &words(&program)).unwrap_err();
    assert!(
        matches!(
            error,
            CompileError::DescriptorProvenance {
                register: 8,
                expected: "s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0",
                ..
            }
        ),
        "{error:?}"
    );
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn mov_lit(dst: u32) -> u32 {
    0x7e00_0000 | (dst << 17) | (1 << 9) | 255
}

fn vop2(op: u32, dst: u32, src0_vgpr: u32, src1_vgpr: u32) -> u32 {
    (op << 25) | (dst << 17) | (src1_vgpr << 9) | (0x100 + src0_vgpr)
}

fn vop1(op: u32, dst: u32, src_vgpr: u32) -> u32 {
    0x7e00_0000 | (dst << 17) | (op << 9) | (0x100 + src_vgpr)
}

/// load v1; mov v2,A; mov v3,B; VOP2 dst=v2 (or v4); store the result VGPR.
fn binary_const_fixture(op: u32, left: u32, right: u32, dst_is_v4: bool) -> Vec<u8> {
    let (dst, store_hi) = if dst_is_v4 {
        (4u32, 0x8001_0400u32)
    } else {
        (2, 0x8001_0200)
    };
    // For shift-rev forms the ISA encodes count in SRC0 and value in SRC1; the
    // caller passes (count, value) already swapped into (src0, src1) via left/right
    // naming below when needed. Non-rev forms use SRC0=v2, SRC1=v3.
    let op_word = if dst_is_v4 {
        // Shift-rev: v_l*rev dst, v3(count), v2(value) → SRC0=v3, SRC1=v2.
        vop2(op, dst, 3, 2)
    } else {
        vop2(op, dst, 2, 3)
    };
    words(&[
        0xe030_2000,
        0x8000_0100, // buffer_load_dword v1
        0xbf8c_3f70, // s_waitcnt vmcnt(0)
        mov_lit(2),
        left, // v_mov_b32 v2, left
        mov_lit(3),
        right, // v_mov_b32 v3, right
        op_word,
        0xe070_2000,
        store_hi,    // buffer_store_dword result
        0xbbfd_0000, // s_waitcnt_vscnt
        0xbf81_0000, // s_endpgm
    ])
}

fn unary_const_fixture(op: u32, source: u32) -> Vec<u8> {
    words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        source,         // v_mov_b32 v2, source
        vop1(op, 3, 2), // v_* v3, v2
        0xe070_2000,
        0x8001_0300, // buffer_store_dword v3
        0xbbfd_0000,
        0xbf81_0000,
    ])
}

/// load; mov v2,A; mov v3,B; and v2,v2,v3; xor v1,v1,v2; store.
/// Hand-computed: 0x12345678 & 0xff00ff00 == 0x12005600.
fn constant_and_fixture() -> Vec<u8> {
    const A: u32 = 0x1234_5678;
    const B: u32 = 0xff00_ff00;
    words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        A,
        mov_lit(3),
        B,
        0x3604_0702, // v_and_b32 v2, v2, v3 (OP=27)
        0x3a02_0501, // v_xor_b32 v1, v1, v2
        0xe070_2000,
        0x8001_0100,
        0xbbfd_0000,
        0xbf81_0000,
    ])
}

fn compile_fold_off(code: &[u8]) -> xenora_shader::CompiledShader {
    compile_with(
        Architecture::Gfx1030,
        code,
        CompileOptions {
            fold_constants: false,
            ..CompileOptions::default()
        },
    )
    .unwrap()
}

fn compile_fold_on(code: &[u8]) -> xenora_shader::CompiledShader {
    compile_with(
        Architecture::Gfx1030,
        code,
        CompileOptions {
            fold_constants: true,
            ..CompileOptions::default()
        },
    )
    .unwrap()
}

fn assert_folds_to(code: &[u8], mnemonic: &str, expected: u32) {
    let plain = compile_fold_off(code);
    let folded = compile_fold_on(code);
    let default = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        default.ir.as_ref(),
        plain.ir.as_ref(),
        "default compile must match fold_constants: false"
    );
    assert!(
        plain.ir.contains(mnemonic),
        "fold-off IR must keep {mnemonic}: {}",
        plain.ir
    );
    assert!(
        !folded.ir.contains(mnemonic),
        "fold-on IR must drop {mnemonic}: {}",
        folded.ir
    );
    let const_ir = format!("const.u32 0x{expected:08x}");
    assert!(
        folded.ir.contains(&const_ir),
        "fold-on IR must contain {const_ir}: {}",
        folded.ir
    );
    let const_msl = format!("0x{expected:08x}u");
    assert!(
        folded.msl.contains(&const_msl),
        "fold-on MSL must contain {const_msl}: {}",
        folded.msl
    );
}

#[test]
fn default_compile_matches_fold_constants_off() {
    let code = constant_and_fixture();
    let baseline = compile(Architecture::Gfx1030, &code).unwrap();
    let explicit = compile_fold_off(&code);
    assert_eq!(baseline.ir.as_ref(), explicit.ir.as_ref());
    assert_eq!(baseline.msl.as_ref(), explicit.msl.as_ref());
    assert!(baseline.ir.contains("and.b32"));
}

#[test]
fn folds_constant_and_b32_to_known_answer() {
    // 0x12345678 & 0xff00ff00 = 0x12005600 (bitwise and of each bit).
    assert_folds_to(&constant_and_fixture(), "and.b32", 0x1200_5600);
}

#[test]
fn folding_is_noop_on_add_fixture() {
    let folded = compile_fold_on(FIXTURE);
    let plain = compile(Architecture::Gfx1030, FIXTURE).unwrap();
    // add.bin has no pure constant-constant vector op, so folding is a no-op.
    assert_eq!(folded.ir.as_ref(), plain.ir.as_ref());
    assert_eq!(folded.msl.as_ref(), plain.msl.as_ref());
    assert_eq!(
        plain.ir.as_ref(),
        include_str!("../../../fixtures/golden/add.ir")
    );
}

#[test]
fn folds_lshl_by_32_as_shift_by_0() {
    // Guide / MSL: count masked with S0[4:0] → 32 & 31 == 0, so 0xf0 << 0 == 0xf0.
    // v_lshlrev_b32 OP=26; fixture stores into v4 (rev encoding).
    let code = binary_const_fixture(26, 0x0000_00f0, 32, true);
    assert_folds_to(&code, "lshl.b32", 0x0000_00f0);
}

#[test]
fn folds_lshl_by_33_as_shift_by_1() {
    // 33 & 31 == 1, so 0xf0 << 1 == 0x1e0.
    let code = binary_const_fixture(26, 0x0000_00f0, 33, true);
    assert_folds_to(&code, "lshl.b32", 0x0000_01e0);
}

#[test]
fn folds_lshr_by_32_as_shift_by_0() {
    // 32 & 31 == 0, so 0xf0 >> 0 == 0xf0. v_lshrrev_b32 OP=22.
    let code = binary_const_fixture(22, 0x0000_00f0, 32, true);
    assert_folds_to(&code, "lshr.b32", 0x0000_00f0);
}

#[test]
fn folds_lshr_by_33_as_shift_by_1() {
    // 33 & 31 == 1, so 0xf0 >> 1 == 0x78.
    let code = binary_const_fixture(22, 0x0000_00f0, 33, true);
    assert_folds_to(&code, "lshr.b32", 0x0000_0078);
}

#[test]
fn folds_ashr_of_negative_value() {
    // (-16 as i32) >> 4 == -1 → 0xffffffff. v_ashrrev_i32 OP=24.
    let code = binary_const_fixture(24, 0xffff_fff0, 4, true);
    assert_folds_to(&code, "ashr.i32", 0xffff_ffff);
}

#[test]
fn folds_min_i32_and_min_u32_differ_on_sign_bit() {
    // min_i32(0x80000000, 1) = min(-2^31, 1) = 0x80000000.
    // min_u32(0x80000000, 1) = min(2^31, 1) = 1.
    // They must differ. OP MinI32=17, MinU32=19.
    assert_folds_to(
        &binary_const_fixture(17, 0x8000_0000, 1, false),
        "min.i32",
        0x8000_0000,
    );
    assert_folds_to(
        &binary_const_fixture(19, 0x8000_0000, 1, false),
        "min.u32",
        1,
    );
}

#[test]
fn folds_mul_hi_i32_i24_with_negative_input() {
    // i24(0x00ffffff) = ((0x00ffffff << 8) >> 8) = -1; i24(2) = 2;
    // (-1 * 2) as i64 >> 32 = -1 → 0xffffffff. v_mul_hi_i32_i24 OP=10.
    let code = binary_const_fixture(10, 0x00ff_ffff, 2, false);
    assert_folds_to(&code, "mulhi24.i32", 0xffff_ffff);
}

#[test]
fn folds_ffbh_i32_on_zero_all_ones_and_one() {
    // RDNA2 / MSL: return 0xffffffff when every bit matches the sign bit (0 or -1);
    // else clz(x ^ (0 - (x >> 31))). For 1: clz(1) = 31. v_ffbh_i32 OP=59.
    assert_folds_to(&unary_const_fixture(59, 0), "ffbh.i32", 0xffff_ffff);
    assert_folds_to(
        &unary_const_fixture(59, 0xffff_ffff),
        "ffbh.i32",
        0xffff_ffff,
    );
    assert_folds_to(&unary_const_fixture(59, 1), "ffbh.i32", 31);
}

#[test]
fn does_not_fold_a_constant_float_add() {
    // 1.0 + 2.0 = 3.0 exactly, but a float add is not folded: the guide's
    // rule (12.7, page 131) is a rounded binary32 operation, so the value is
    // computed where the two paths agree on it.
    let code = binary_const_fixture(3, 0x3f80_0000, 0x4000_0000, false);
    let plain = compile_fold_off(&code);
    let folded = compile_fold_on(&code);
    assert!(plain.ir.contains("add.f32"), "{}", plain.ir.as_ref());
    assert_eq!(
        folded.ir.as_ref(),
        plain.ir.as_ref(),
        "the fold pass must not fold a float add"
    );
    assert!(!plain.ir.contains("0x40400000"));
}

#[test]
fn float_add_from_load_stays_unfolded_with_fold_on() {
    // float-exact.bin feeds add.f32 from a load-derived value (not a pure
    // constant), so the op must remain even with fold_constants. Constant
    // denormal / NaN / negative / inexact float pairs are rejected at verify
    // (see rejects_inexact_float_add_of_constants_at_verify) and never reach
    // the folder as stay-unfolded ops.
    let plain = compile_fold_off(FLOAT);
    let folded = compile_fold_on(FLOAT);
    assert!(
        plain.ir.contains("add.f32"),
        "fold-off must keep add.f32: {}",
        plain.ir
    );
    assert!(
        folded.ir.contains("add.f32"),
        "fold-on must not rewrite load-derived add.f32: {}",
        folded.ir
    );
    assert!(
        folded.ir.contains("mul.f32"),
        "fold-on must not rewrite load-derived mul.f32: {}",
        folded.ir
    );
}

#[test]
fn accepts_an_inexact_float_add_of_constants() {
    // Both operands are positive normals, but 1.0 + 2^-24 is not
    // representable in f32 (ulp of 1.0 is 2^-23). The guide's rule (12.7,
    // page 131) rounds it to nearest even, so the program is compiled and
    // the value is computed at run time.
    let code = binary_const_fixture(3, 0x3f80_0000, 0x3380_0000, false);
    for fold in [false, true] {
        let result = compile_with(
            Architecture::Gfx1030,
            &code,
            CompileOptions {
                fold_constants: fold,
                ..CompileOptions::default()
            },
        );
        assert!(
            result.is_ok(),
            "fold={fold} must accept the constant add.f32: {result:?}"
        );
        assert!(
            result.unwrap().ir.contains("add.f32"),
            "fold={fold} must keep the add"
        );
    }
}

// --- Opt-in common-subexpression elimination (#142) ---------------------------
// Expected IR is derived from the lifter's value order and the reuse rule
// (same unary/binary op, same operand values in order), not from the pass
// output. Constant bits cited below are computed by hand.

fn compile_options(code: &[u8], fold: bool, cse: bool) -> xenora_shader::CompiledShader {
    compile_with(
        Architecture::Gfx1030,
        code,
        CompileOptions {
            fold_constants: fold,
            eliminate_common_subexpressions: cse,
        },
    )
    .unwrap()
}

fn vopc(op: u32, src0_vgpr: u32, src1_vgpr: u32) -> u32 {
    // VOPC: encoding bits 0x7c00_0000, OP in bits 17-24, VSRC1 in bits 9-16,
    // SRC0 in bits 0-8 (VGPR selector 256 + register).
    0x7c00_0000 | (op << 17) | (src1_vgpr << 9) | (0x100 + src0_vgpr)
}

/// load; mov v2, 0xff00ff00; and v3 and v4 with v1, v2; xor each and with v2.
/// The two ands are the same pure op. The two xors become the same pure op
/// only after the second and is reused, so the second xor must reuse the first.
fn duplicate_and_xor_fixture() -> Vec<u8> {
    words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        0xff00_ff00,
        vop2(27, 3, 1, 2), // v_and_b32 v3, v1, v2
        vop2(27, 4, 1, 2), // v_and_b32 v4, v1, v2
        vop2(29, 5, 3, 2), // v_xor_b32 v5, v3, v2
        vop2(29, 6, 4, 2), // v_xor_b32 v6, v4, v2
        0xe070_2000,
        0x8001_0600, // buffer_store_dword v6
        0xbbfd_0000,
        0xbf81_0000,
    ])
}

const DUPLICATE_AND_OFF: &str = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0xff00ff00
0014: t2 = and.b32 t0, t1
0018: t3 = and.b32 t0, t1
001c: t4 = xor.b32 t2, t1
0020: t5 = xor.b32 t3, t1
0024: store.u32 output[index], t5
";

const DUPLICATE_AND_ON: &str = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0xff00ff00
0014: t2 = and.b32 t0, t1
0018: t3 = reuse.u32 t2
001c: t4 = xor.b32 t2, t1
0020: t5 = reuse.u32 t4
0024: store.u32 output[index], t4
";

const DUPLICATE_AND_MSL_OFF: &str = "\
#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0xff00ff00u;
    uint t2 = t0 & t1;
    uint t3 = t0 & t1;
    uint t4 = t2 ^ t1;
    uint t5 = t3 ^ t1;
    output[index] = t5;
}
";

const DUPLICATE_AND_MSL_ON: &str = "\
#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0xff00ff00u;
    uint t2 = t0 & t1;
    uint t3 = t2;
    uint t4 = t2 ^ t1;
    uint t5 = t4;
    output[index] = t4;
}
";

#[test]
fn default_compile_matches_cse_off() {
    assert_eq!(
        CompileOptions::default(),
        CompileOptions {
            fold_constants: false,
            eliminate_common_subexpressions: false,
        }
    );
    let code = duplicate_and_xor_fixture();
    let baseline = compile(Architecture::Gfx1030, &code).unwrap();
    let explicit = compile_options(&code, false, false);
    assert_eq!(baseline.ir.as_ref(), explicit.ir.as_ref());
    assert_eq!(baseline.msl.as_ref(), explicit.msl.as_ref());
    assert_eq!(baseline.ir.as_ref(), DUPLICATE_AND_OFF);
    assert_eq!(baseline.msl.as_ref(), DUPLICATE_AND_MSL_OFF);
    // add.bin has no duplicate pure expression. CSE on must not touch it.
    let add = compile(Architecture::Gfx1030, FIXTURE).unwrap();
    let add_cse = compile_options(FIXTURE, false, true);
    assert_eq!(
        add.ir.as_ref(),
        include_str!("../../../fixtures/golden/add.ir")
    );
    assert_eq!(add_cse.ir.as_ref(), add.ir.as_ref());
    assert_eq!(add_cse.msl.as_ref(), add.msl.as_ref());
}

#[test]
fn reuses_duplicate_and_and_the_xor_of_that_and() {
    // Off: two and.b32 and two xor.b32. On: one of each, plus reuse.u32.
    // The xor is not evaluated: xor of a value with a different operand stays
    // xor.b32. (xor with itself is not what this fixture computes.)
    let code = duplicate_and_xor_fixture();
    let off = compile_options(&code, false, false);
    let on = compile_options(&code, false, true);
    assert_eq!(off.ir.as_ref(), DUPLICATE_AND_OFF);
    assert_eq!(off.msl.as_ref(), DUPLICATE_AND_MSL_OFF);
    assert_eq!(on.ir.as_ref(), DUPLICATE_AND_ON);
    assert_eq!(on.msl.as_ref(), DUPLICATE_AND_MSL_ON);
    assert_eq!(off.ir.matches("and.b32").count(), 2);
    assert_eq!(on.ir.matches("and.b32").count(), 1);
    assert_eq!(off.ir.matches("xor.b32").count(), 2);
    assert_eq!(on.ir.matches("xor.b32").count(), 1);
    assert_eq!(on.ir.matches("store.u32").count(), 1);
}

#[test]
fn reuses_duplicate_not() {
    // v_not_b32 twice on the loaded word. ~x computed once.
    let code = words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        vop1(55, 2, 1), // v_not_b32 v2, v1 (VOP1 opcode 55)
        vop1(55, 3, 1), // v_not_b32 v3, v1
        0xe070_2000,
        0x8001_0300,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let off = "\
0000: t0 = load.u32 input[index]
000c: t1 = not.b32 t0
0010: t2 = not.b32 t0
0014: store.u32 output[index], t2
";
    let on = "\
0000: t0 = load.u32 input[index]
000c: t1 = not.b32 t0
0010: t2 = reuse.u32 t1
0014: store.u32 output[index], t1
";
    assert_eq!(compile_options(&code, false, false).ir.as_ref(), off);
    assert_eq!(compile_options(&code, false, true).ir.as_ref(), on);
    let msl = compile_options(&code, false, true).msl;
    assert!(msl.contains("uint t1 = ~t0;"));
    assert!(msl.contains("uint t2 = t1;"));
    assert_eq!(msl.matches("~t0").count(), 1);
}

#[test]
fn does_not_reuse_swapped_subtract() {
    // sub is not commutative: if the load is 0, v1 - 1 = 0xffffffff and
    // 1 - v1 = 1. The third sub repeats the first and is reused.
    let code = words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        1,
        vop2(38, 3, 1, 2), // v_sub_nc_u32 v3, v1, v2
        vop2(38, 4, 2, 1), // v_sub_nc_u32 v4, v2, v1
        vop2(38, 5, 1, 2), // v_sub_nc_u32 v5, v1, v2
        0xe070_2000,
        0x8001_0500,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let off = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x00000001
0014: t2 = sub.u32 t0, t1
0018: t3 = sub.u32 t1, t0
001c: t4 = sub.u32 t0, t1
0020: store.u32 output[index], t4
";
    let on = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x00000001
0014: t2 = sub.u32 t0, t1
0018: t3 = sub.u32 t1, t0
001c: t4 = reuse.u32 t2
0020: store.u32 output[index], t2
";
    assert_eq!(compile_options(&code, false, false).ir.as_ref(), off);
    assert_eq!(compile_options(&code, false, true).ir.as_ref(), on);
    assert_eq!(
        compile_options(&code, false, true)
            .ir
            .matches("sub.u32")
            .count(),
        2
    );
}

#[test]
fn does_not_reuse_a_different_opcode() {
    // and vs or of the same bits differ. 0xff00ff00 & 0x0f0f0f0f = 0x0f000f00;
    // 0xff00ff00 | 0x0f0f0f0f = 0xff0fff0f.
    let code = words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        0xff00_ff00,
        vop2(27, 3, 1, 2), // v_and_b32
        vop2(28, 4, 1, 2), // v_or_b32
        0xe070_2000,
        0x8001_0300,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let ir = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0xff00ff00
0014: t2 = and.b32 t0, t1
0018: t3 = or.b32 t0, t1
001c: store.u32 output[index], t2
";
    let off = compile_options(&code, false, false);
    let on = compile_options(&code, false, true);
    assert_eq!(off.ir.as_ref(), ir);
    assert_eq!(on.ir.as_ref(), ir);
    assert!(!on.ir.contains("reuse.u32"));
}

#[test]
fn does_not_merge_loads_or_duplicate_constant_definitions() {
    // Two loads of input[index] stay two loads. Two movs of the same immediate
    // stay two const.u32 definitions. The ands use different constant temps
    // with equal bits, so the pure and is reused and the consts remain.
    let code = words(&[
        0xe030_2000,
        0x8000_0100, // buffer_load_dword v1
        0xbf8c_3f70,
        0xe030_2000,
        0x8000_0200, // buffer_load_dword v2
        0xbf8c_3f70,
        mov_lit(3),
        0x1234_5678,
        mov_lit(4),
        0x1234_5678,
        vop2(27, 5, 1, 3), // v_and_b32 v5, v1, v3
        vop2(27, 6, 1, 4), // v_and_b32 v6, v1, v4
        0xe070_2000,
        0x8001_0600,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let off = "\
0000: t0 = load.u32 input[index]
000c: t1 = load.u32 input[index]
0018: t2 = const.u32 0x12345678
0020: t3 = const.u32 0x12345678
0028: t4 = and.b32 t0, t2
002c: t5 = and.b32 t0, t3
0030: store.u32 output[index], t5
";
    // Constant temps compare by bits, so the second and reuses the first.
    // The load temps differ, and neither load is removed.
    let on = "\
0000: t0 = load.u32 input[index]
000c: t1 = load.u32 input[index]
0018: t2 = const.u32 0x12345678
0020: t3 = const.u32 0x12345678
0028: t4 = and.b32 t0, t2
002c: t5 = reuse.u32 t4
0030: store.u32 output[index], t4
";
    assert_eq!(compile_options(&code, false, false).ir.as_ref(), off);
    assert_eq!(compile_options(&code, false, true).ir.as_ref(), on);
    assert_eq!(
        compile_options(&code, false, true)
            .ir
            .matches("load.u32")
            .count(),
        2
    );
    assert_eq!(
        compile_options(&code, false, true)
            .ir
            .matches("const.u32 0x12345678")
            .count(),
        2
    );
}

#[test]
fn does_not_merge_lane_masks() {
    // Two identical v_cmp_eq_u32_e32 (VOPC opcode 194) write the wave mask.
    // The results are lane-mask values and are not reused.
    let code = words(&[
        mov_lit(1),
        1,
        mov_lit(2),
        2,
        vopc(194, 1, 2),
        vopc(194, 1, 2),
        mov_lit(3),
        0,
        0xe070_2000,
        0x8001_0300,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let ir = "\
0000: t0 = const.u32 0x00000001
0008: t1 = const.u32 0x00000002
0010: t2 = wave.mask v_cmp_eq_u32_e32 t0, t1 exec=0xffffffff
0014: t3 = wave.mask v_cmp_eq_u32_e32 t0, t1 exec=0xffffffff
0018: t4 = const.u32 0x00000000
0020: store.u32 output[index], t4
";
    let off = compile_options(&code, false, false);
    let on = compile_options(&code, false, true);
    assert_eq!(off.ir.as_ref(), ir);
    assert_eq!(on.ir.as_ref(), ir);
    assert_eq!(on.ir.matches("wave.mask").count(), 2);
    assert!(!on.ir.contains("reuse.u32"));
}

#[test]
fn does_not_merge_lane_merges_under_partial_exec() {
    // EXEC = 1 merges each and with that destination's previous value.
    // The and itself is pure and is reused. The two merges see different
    // inactive values (the two zero temps) and both remain.
    let code = words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        0xff00_ff00,
        mov_lit(3),
        0, // v3 initialized before the partial write
        mov_lit(4),
        0,                 // v4 initialized before the partial write
        0xbefe_0381,       // s_mov_b32 exec_lo, 1
        vop2(27, 3, 1, 2), // v_and_b32 v3, v1, v2
        vop2(27, 4, 1, 2), // v_and_b32 v4, v1, v2
        0xbefe_03c1,       // s_mov_b32 exec_lo, -1
        0xe070_2000,
        0x8001_0300, // buffer_store_dword v3
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let off = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0xff00ff00
0014: t2 = const.u32 0x00000000
001c: t3 = const.u32 0x00000000
0028: t4 = and.b32 t0, t1
0028: t5 = merge.lanes mask=0x00000001, t4, t2
002c: t6 = and.b32 t0, t1
002c: t7 = merge.lanes mask=0x00000001, t6, t3
0034: store.u32 output[index], t5
";
    let on = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0xff00ff00
0014: t2 = const.u32 0x00000000
001c: t3 = const.u32 0x00000000
0028: t4 = and.b32 t0, t1
0028: t5 = merge.lanes mask=0x00000001, t4, t2
002c: t6 = reuse.u32 t4
002c: t7 = merge.lanes mask=0x00000001, t4, t3
0034: store.u32 output[index], t5
";
    assert_eq!(compile_options(&code, false, false).ir.as_ref(), off);
    assert_eq!(compile_options(&code, false, true).ir.as_ref(), on);
    assert_eq!(
        compile_options(&code, false, true)
            .ir
            .matches("merge.lanes")
            .count(),
        2
    );
}

#[test]
fn does_not_merge_vcc_select() {
    // v_cndmask_b32 reads VCC. Two identical selects stay two vcc.Select ops.
    let code = words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        0x1111_1111,
        0xbeea_0381,      // s_mov_b32 vcc_lo, 1
        vop2(1, 3, 1, 2), // v_cndmask_b32 v3, v1, v2
        vop2(1, 4, 1, 2), // v_cndmask_b32 v4, v1, v2
        0xe070_2000,
        0x8001_0300,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let ir = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x11111111
0018: t2 = const.u32 0x00000001
0018: t3 = vcc.Select t0, t1, t2
001c: t4 = const.u32 0x00000001
001c: t5 = vcc.Select t0, t1, t4
0020: store.u32 output[index], t3
";
    let off = compile_options(&code, false, false);
    let on = compile_options(&code, false, true);
    assert_eq!(off.ir.as_ref(), ir);
    assert_eq!(on.ir.as_ref(), ir);
    assert_eq!(on.ir.matches("vcc.Select").count(), 2);
    assert!(!on.ir.contains("reuse.u32"));
}

#[test]
fn cse_leaves_branch_and_float_fixtures_unchanged() {
    // No duplicate pure expression, so the pass is a no-op, including on the
    // uniform branches and the load-derived float ops.
    for (code, ir) in [
        (
            BRANCH,
            include_str!("../../../fixtures/golden/bitwise-branch.ir"),
        ),
        (
            FLOAT,
            include_str!("../../../fixtures/golden/float-exact.ir"),
        ),
    ] {
        let plain = compile(Architecture::Gfx1030, code).unwrap();
        let on = compile_options(code, false, true);
        assert_eq!(plain.ir.as_ref(), ir);
        assert_eq!(on.ir.as_ref(), plain.ir.as_ref());
        assert_eq!(on.msl.as_ref(), plain.msl.as_ref());
    }
}

#[test]
fn cse_leaves_every_golden_fixture_unchanged() {
    // None of these fixtures repeats a pure op. Several use equal-bit
    // constants in different ops whose operands must not be renamed.
    macro_rules! golden {
        ($name:literal) => {{
            let code = include_bytes!(concat!("../../../fixtures/rdna2/", $name, ".bin"));
            let shader = compile_options(code, false, true);
            assert_eq!(
                shader.ir.as_ref(),
                include_str!(concat!("../../../fixtures/golden/", $name, ".ir")),
                "ir changed for {}",
                $name
            );
            assert_eq!(
                shader.msl.as_ref(),
                include_str!(concat!("../../../fixtures/golden/", $name, ".metal")),
                "msl changed for {}",
                $name
            );
        }};
    }
    golden!("add");
    golden!("bitwise-branch");
    golden!("float-exact");
    golden!("data-share");
    golden!("data-share-atomic");
    golden!("data-share-pair");
    golden!("scalar-alu");
    golden!("scalar-arith");
    golden!("scalar-compare");
    golden!("scalar-immediate");
    golden!("scalar-logic");
    golden!("scalar-unary");
    golden!("vector-compare");
    golden!("vector-compare-ft");
    golden!("vector-compare-f32");
    golden!("vector-integer");
    golden!("vector-unary");
    golden!("vector-round");
    golden!("vector-convert");
}

/// 1 + 2 = 3, and the same add twice, then and the load with each sum.
fn fold_and_cse_fixture() -> Vec<u8> {
    words(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        mov_lit(2),
        1,
        mov_lit(3),
        2,
        vop2(37, 4, 2, 3), // v_add_nc_u32 v4, v2, v3
        vop2(37, 5, 2, 3), // v_add_nc_u32 v5, v2, v3
        vop2(27, 6, 1, 4), // v_and_b32 v6, v1, v4
        vop2(27, 7, 1, 5), // v_and_b32 v7, v1, v5
        0xe070_2000,
        0x8001_0700,
        0xbbfd_0000,
        0xbf81_0000,
    ])
}

#[test]
fn cse_interacts_with_constant_folding() {
    // Hand-computed: 1 + 2 = 3 (0x00000003). Folding rewrites the adds and
    // does not reuse the ands. CSE reuses both the add and the and, and does
    // not invent the constant 3. Both passes: the adds are constants first,
    // the two const 3 temps stay, and the ands reuse because those temps have
    // the same bits.
    let code = fold_and_cse_fixture();
    let off = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x00000001
0014: t2 = const.u32 0x00000002
001c: t3 = add.u32 t1, t2
0020: t4 = add.u32 t1, t2
0024: t5 = and.b32 t0, t3
0028: t6 = and.b32 t0, t4
002c: store.u32 output[index], t6
";
    let cse_only = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x00000001
0014: t2 = const.u32 0x00000002
001c: t3 = add.u32 t1, t2
0020: t4 = reuse.u32 t3
0024: t5 = and.b32 t0, t3
0028: t6 = reuse.u32 t5
002c: store.u32 output[index], t5
";
    let fold_only = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x00000001
0014: t2 = const.u32 0x00000002
001c: t3 = const.u32 0x00000003
0020: t4 = const.u32 0x00000003
0024: t5 = and.b32 t0, t3
0028: t6 = and.b32 t0, t4
002c: store.u32 output[index], t6
";
    let both = "\
0000: t0 = load.u32 input[index]
000c: t1 = const.u32 0x00000001
0014: t2 = const.u32 0x00000002
001c: t3 = const.u32 0x00000003
0020: t4 = const.u32 0x00000003
0024: t5 = and.b32 t0, t3
0028: t6 = reuse.u32 t5
002c: store.u32 output[index], t5
";
    assert_eq!(compile_options(&code, false, false).ir.as_ref(), off);
    assert_eq!(compile_options(&code, false, true).ir.as_ref(), cse_only);
    assert_eq!(compile_options(&code, true, false).ir.as_ref(), fold_only);
    assert_eq!(compile_options(&code, true, true).ir.as_ref(), both);
    assert!(!cse_only.contains("0x00000003"));
    assert_eq!(fold_only.matches("const.u32 0x00000003").count(), 2);
    assert_eq!(both.matches("and.b32").count(), 1);
    assert!(!both.contains("add.u32"));
}

#[test]
fn cse_reuses_a_float_add_without_folding_it() {
    // 1.0 + 2.0 = 3.0 exactly, but a float add is not folded, so CSE reuses
    // the operation itself: the second add becomes a reuse of the first.
    // The fold pass does not fold a float add, so it changes nothing.
    let code = words(&[
        mov_lit(2),
        0x3f80_0000,
        mov_lit(3),
        0x4000_0000,
        vop2(3, 4, 2, 3), // v_add_f32 v4, v2, v3
        vop2(3, 5, 2, 3), // v_add_f32 v5, v2, v3
        0xe070_2000,
        0x8001_0500,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let plain_ir = "\
0000: t0 = const.u32 0x3f800000
0008: t1 = const.u32 0x40000000
0010: t2 = add.f32 t0, t1
0014: t3 = add.f32 t0, t1
0018: store.u32 output[index], t3
";
    let cse_ir = "\
0000: t0 = const.u32 0x3f800000
0008: t1 = const.u32 0x40000000
0010: t2 = add.f32 t0, t1
0014: t3 = reuse.u32 t2
0018: store.u32 output[index], t2
";
    let cse_msl = "\
#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    #pragma clang fp contract(off)
    #pragma clang fp reassociate(off)
    uint t0 = 0x3f800000u;
    uint t1 = 0x40000000u;
    uint t2 = as_type<uint>(as_type<float>(t0) + as_type<float>(t1));
    uint t3 = t2;
    output[index] = t2;
}
";
    assert_eq!(compile_options(&code, false, false).ir.as_ref(), plain_ir);
    assert_eq!(compile_options(&code, false, true).ir.as_ref(), cse_ir);
    assert_eq!(compile_options(&code, false, true).msl.as_ref(), cse_msl);
    assert_eq!(compile_options(&code, true, false).ir.as_ref(), plain_ir);
    assert_eq!(compile_options(&code, true, true).ir.as_ref(), cse_ir);
    assert!(!cse_ir.contains("0x40400000"));
}

#[test]
fn cse_does_not_change_an_inexact_float_add() {
    // Same pair as accepts_an_inexact_float_add_of_constants: 1.0 + 2^-24 is
    // not an f32 value, but the guide's rule rounds it, so the program is
    // compiled whichever optional pass runs.
    let code = binary_const_fixture(3, 0x3f80_0000, 0x3380_0000, false);
    for fold in [false, true] {
        for cse in [false, true] {
            let result = compile_with(
                Architecture::Gfx1030,
                &code,
                CompileOptions {
                    fold_constants: fold,
                    eliminate_common_subexpressions: cse,
                },
            );
            assert!(
                result.is_ok(),
                "fold={fold} cse={cse} must accept the add: {result:?}"
            );
        }
    }
}

#[test]
fn sopc_bit_tests_and_wide_compares_lower_resolved_and_runtime_paths() {
    for fixture in [
        include_bytes!("../../../fixtures/rdna2/sopc-bit-tests-b32.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/sopc-bit-tests-b64.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/sopc-wide-compare.bin").as_slice(),
    ] {
        let compiled = compile(Architecture::Gfx1030, fixture).unwrap();
        assert!(
            compiled.msl.contains("0x00000001u"),
            "{}",
            compiled.msl.as_ref()
        );
    }

    let runtime_program = |sopc_word: u32| {
        words(&[
            0xbe88_0380, // s_mov_b32 s8, 0
            0xbe89_0380, // s_mov_b32 s9, 0
            0xbe8a_0380, // s_mov_b32 s10, 0
            0xbe8b_0380, // s_mov_b32 s11, 0
            0xf428_0200,
            0xfa00_0000, // s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0
            0xbf8c_c07f, // s_waitcnt lgkmcnt(0)
            sopc_word,
            0x7e04_0280, // v2 = 0
            0xbf84_0001, // s_cbranch_scc0 +1
            0x7e04_0281, // v2 = 1
            0xe070_2000,
            0x8001_0200, // buffer_store_dword v2, v0, s[4:7], 0 idxen
            0xbbfd_0000, // s_waitcnt_vscnt null, 0
            0xbf81_0000, // s_endpgm
        ])
    };
    let b32 = compile(Architecture::Gfx1030, &runtime_program(0xbf0c_0a08)).unwrap();
    assert!(b32.ir.contains("bittest.uniform.0"), "{}", b32.ir.as_ref());
    assert!(
        b32.msl.contains("& 31u)) & 1u) == 0u"),
        "{}",
        b32.msl.as_ref()
    );
    let b64 = compile(Architecture::Gfx1030, &runtime_program(0xbf0f_0a08)).unwrap();
    assert!(b64.ir.contains("bittest.uniform.1"), "{}", b64.ir.as_ref());
    assert!(b64.msl.contains("& 32u)"), "{}", b64.msl.as_ref());
    let cmp64 = compile(Architecture::Gfx1030, &runtime_program(0xbf12_0a08)).unwrap();
    assert!(
        cmp64.ir.contains("test.uniform Equal.u64"),
        "{}",
        cmp64.ir.as_ref()
    );
    assert!(cmp64.msl.contains("&&"), "{}", cmp64.msl.as_ref());
}

#[test]
fn mubuf_memory_fixtures_match_ir_and_msl_goldens() {
    macro_rules! golden {
        ($name:literal) => {{
            let code = include_bytes!(concat!("../../../fixtures/rdna2/", $name, ".bin"));
            let compiled = compile(Architecture::Gfx1030, code).unwrap();
            assert_eq!(
                compiled.compute_output,
                Some(ComputeOutputMemory::SharedIndexed)
            );
            assert_eq!(
                compiled.ir.as_ref(),
                include_str!(concat!("../../../fixtures/golden/", $name, ".ir"))
            );
            assert_eq!(
                compiled.msl.as_ref(),
                include_str!(concat!("../../../fixtures/golden/", $name, ".metal"))
            );
        }};
    }
    golden!("mubuf-atomic");
    golden!("mubuf-load-x2");
    golden!("mubuf-load-x4");
    golden!("mubuf-store-x2");
    golden!("mubuf-store-x4");
}

#[test]
fn mubuf_store_dwordx2_accepts_strided_affine_addresses() {
    let code = words(&[
        0x7e08_0281, // v_mov_b32_e32 v4, 1
        0x3402_0104, // v_lshlrev_b32 v1, v4, v0
        0x7e04_0300, // v_mov_b32_e32 v2, v0
        0xd525_0003, // v_add_nc_u32_e64 v3, v0, 1
        0x0202_0900,
        0xe074_2000, // buffer_store_dwordx2 v[2:3], v1, s[4:7], 0 idxen
        0x8001_0201,
        0xbbfd_0000, // s_waitcnt_vscnt null, 0
        0xbf81_0000, // s_endpgm
    ]);
    let compiled = compile(Architecture::Gfx1030, &code).unwrap();
    assert!(compiled.msl.contains("output[(ulong(t2) + 0ul)] ="));
    assert!(compiled.msl.contains("output[(ulong(t2) + 1ul)] ="));
}

#[test]
fn mubuf_atomics_compile_with_interleaved_static_partitions() {
    let code = include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert!(compiled.msl.contains("device atomic_uint* output"));
    assert!(compiled.msl.contains("atomic_fetch_add_explicit"));
    assert!(
        compiled
            .msl
            .contains("atomic_compare_exchange_weak_explicit")
    );
    assert!(compiled.msl.contains("atomic_store_explicit"));
}

#[test]
fn mubuf_rejects_overlapping_output_memory_writes() {
    let fixture = include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin");

    // Inline constant 1 becomes 0: the first atomic targets the same word as
    // the later normal store at the lane-strided base.
    let mut normal_overlap = fixture.to_vec();
    normal_overlap[8] = 0x80;
    assert!(matches!(
        compile(Architecture::Gfx1030, &normal_overlap),
        Err(CompileError::Verify {
            reason: "output store overlaps an atomic output-memory access",
            ..
        })
    ));

    // Inline constant 1 becomes 2: both atomics target the same lane-strided word.
    let mut atomic_overlap = fixture.to_vec();
    atomic_overlap[8] = 0x82;
    assert!(matches!(
        compile(Architecture::Gfx1030, &atomic_overlap),
        Err(CompileError::Verify {
            reason: "atomic output-memory accesses are not statically disjoint",
            ..
        })
    ));

    // A constant index makes every lane target the same word.
    let mut self_overlap = fixture.to_vec();
    self_overlap[28] = 3; // first atomic uses constant v3 instead of v2
    assert!(matches!(
        compile(Architecture::Gfx1030, &self_overlap),
        Err(CompileError::Verify {
            reason: "atomic output-memory access lanes are not statically disjoint",
            ..
        })
    ));

    // The historical index register v0 also participates in the overlap proof.
    let lane_overlap = words(&[
        0x7e04_0281, // v_mov_b32_e32 v2, 1
        0xe0c8_2000, // buffer_atomic_add v2, v0, s[4:7], 0 idxen
        0x8001_0200,
        0xe070_2000, // buffer_store_dword v2, v0, s[4:7], 0 idxen
        0x8001_0200,
        0xbbfd_0000, // s_waitcnt_vscnt null, 0
        0xbf81_0000, // s_endpgm
    ]);
    assert!(matches!(
        compile(Architecture::Gfx1030, &lane_overlap),
        Err(CompileError::Verify {
            reason: "output store overlaps an atomic output-memory access",
            ..
        })
    ));
}

#[test]
fn scratch_private_fixture_compiles_to_thread_private_memory() {
    let code = include_bytes!("../../../fixtures/rdna2/scratch-private.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.compute_output,
        Some(ComputeOutputMemory::LaneLocal)
    );
    assert!(
        compiled.msl.contains("thread uchar xenora_scratch[64]"),
        "{}",
        compiled.msl
    );
    assert!(
        compiled.ir.contains("scratch.store.u32 private"),
        "{}",
        compiled.ir
    );
    assert!(
        compiled.msl.contains("uint(xenora_scratch"),
        "{}",
        compiled.msl
    );
}

#[test]
fn scratch_private_x3_fixture_compiles_to_thread_private_memory() {
    let code = include_bytes!("../../../fixtures/rdna2/scratch-private-x3.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.compute_output,
        Some(ComputeOutputMemory::LaneLocal)
    );
    assert!(compiled.ir.contains("scratch.store.u32 private"));
    assert!(compiled.ir.contains("scratch.load.u32 private"));
}

#[test]
fn scratch_private_subword_fixture_compiles_to_thread_private_memory() {
    let code = include_bytes!("../../../fixtures/rdna2/scratch-private-subword.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.compute_output,
        Some(ComputeOutputMemory::LaneLocal)
    );
    for mnemonic in ["u8", "s8", "u16", "s16"] {
        assert!(
            compiled
                .ir
                .contains(&format!("scratch.load.{mnemonic} private")),
            "{}",
            compiled.ir
        );
    }
    assert!(compiled.ir.contains("scratch.store.u8 private"));
    assert!(compiled.ir.contains("scratch.store.u16 private"));
}

#[test]
fn scratch_private_immediate_fixture_compiles_to_thread_private_memory() {
    let code = include_bytes!("../../../fixtures/rdna2/scratch-private-imm.bin");
    let compiled = compile(Architecture::Gfx1030, code).unwrap();
    assert_eq!(
        compiled.compute_output,
        Some(ComputeOutputMemory::LaneLocal)
    );
    assert!(
        compiled.ir.contains("scratch.load.u32 private"),
        "{}",
        compiled.ir
    );
    assert!(
        compiled.ir.contains("scratch.store.u32 private"),
        "{}",
        compiled.ir
    );
    assert!(
        compiled.msl.contains("long(4)"),
        "{}",
        compiled.msl.as_ref()
    );
    assert!(
        compiled.msl.contains("long(-4)"),
        "{}",
        compiled.msl.as_ref()
    );
}

#[test]
fn phoenix_v10_prefetch_does_not_change_compute_output_contract() {
    // PHOENIX_NATIVE_BATCH_V10: compile an existing executable fixture with
    // a prefetch hint, rather than a shader that merely terminates.
    let base = compile(Architecture::Gfx1030, FIXTURE).unwrap();
    let mut code = 0xbfa00003u32.to_le_bytes().to_vec();
    code.extend_from_slice(FIXTURE);
    let hinted = compile(Architecture::Gfx1030, &code).unwrap();
    assert_eq!(hinted.compute_output, base.compute_output);
    assert_eq!(hinted.msl.as_ref(), base.msl.as_ref());
}
