// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent expectations for the bounded FLAT/GLOBAL memory subset:
//! `flat_load_dword`, `flat_load_dwordx4`, `flat_store_dword`,
//! `global_load_dword`, `global_load_dwordx4`, `global_store_dword` and
//! `global_store_dwordx4`.
//!
//! The expectations are written below from the public AMD "RDNA 2" ISA guide
//! only: section 12.17 "Flat Instructions" for the 64-bit per-lane address
//! pair and the multiword register ranges, and section 13.1.13 for the FLAT
//! encoding. The synthetic memory contract — input aperture at high word 0,
//! output aperture at high word 1, zero padding — is Xenora's own documented
//! subset boundary, not AMD hardware behavior. Nothing here comes from the
//! ISA crate, the decoder or the shader compiler. Every case runs on
//! `xenora_ref` and on `independent_ref`; the ignored test runs the
//! translated MSL on native Metal.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use std::collections::{BTreeMap, HashMap};

use harness::{Case, Failures, Rejection, assert_counts, check_reference, check_rejected, words};
use xenora_shader::{Architecture, CompileError, ComputeOutputMemory, ENTRY_POINT, compile};

const LANES: usize = 64;

fn input() -> Vec<u32> {
    (0..LANES as u32)
        .map(|lane| 0x9E37_79B9u32.wrapping_mul(lane + 3) ^ 0x51F0_1234)
        .collect()
}

/// v_mov_b32 v3, shift; v_lshlrev_b32 v1, v3, v0; v_mov_b32 v2, aperture.
fn address_setup(shift: u32, aperture: u32) -> Vec<u32> {
    vec![
        0x7e06_0280 + shift,    // v_mov_b32 v3, shift
        0x3402_0103,            // v_lshlrev_b32 v1, v3, v0
        0x7e04_0280 + aperture, // v_mov_b32 v2, aperture
    ]
}

fn flat_load(x4: bool, global: bool) -> [u32; 2] {
    let base = if x4 { 0xdc38_0000 } else { 0xdc30_0000 };
    let seg = if global { 0x8000 } else { 0 };
    [base | seg, 0x047d_0001]
}

fn flat_store(x4: bool, global: bool) -> [u32; 2] {
    let base = if x4 { 0xdc78_0000 } else { 0xdc70_0000 };
    let seg = if global { 0x8000 } else { 0 };
    // Data register v4 (byte 1), null SADDR, no store-to-VDST field.
    [base | seg, 0x007d_0401]
}

const WAIT_LOAD: u32 = 0xbf8c_3f70; // s_waitcnt vmcnt(0)
const FENCE: u32 = 0xbbfd_0000; // s_waitcnt_vscnt null, 0
const END: u32 = 0xbf81_0000; // s_endpgm

fn program(setup: &[u32], memory: &[u32]) -> Vec<u8> {
    let mut all: Vec<u32> = setup.to_vec();
    all.extend_from_slice(memory);
    all.push(END);
    words(&all)
}

fn case(form: &'static str, label: &str, code: Vec<u8>, expected: Vec<u32>) -> Case {
    Case {
        form,
        family: "flat-memory",
        label: label.to_string(),
        code,
        input: input(),
        expected,
    }
}

fn cases() -> Vec<Case> {
    let input = input();
    let mut cases = Vec::new();

    // flat x1 copy at byte stride 4: output[lane] = input[lane].
    let mut memory: Vec<u32> = Vec::new();
    memory.extend(flat_load(false, false));
    memory.push(WAIT_LOAD);
    memory.push(0x7e04_0281); // v_mov_b32 v2, 1
    memory.extend(flat_store(false, false));
    memory.push(FENCE);
    let code = program(&address_setup(2, 0), &memory);
    let mut expected = vec![0; LANES * 4];
    for (lane, &value) in input.iter().enumerate() {
        expected[lane] = value;
    }
    cases.push(case(
        "flat_load_dword/flat_store_dword",
        "flat x1 copy",
        code,
        expected,
    ));

    // flat x4 copy at byte stride 16, zero padding past the input.
    let mut memory: Vec<u32> = Vec::new();
    memory.extend(flat_load(true, false));
    memory.push(WAIT_LOAD);
    memory.push(0x7e04_0281);
    memory.extend(flat_store(true, false));
    memory.push(FENCE);
    let code = program(&address_setup(4, 0), &memory);
    let mut expected = vec![0; LANES * 4];
    for lane in 0..LANES {
        for component in 0..4 {
            let word = lane * 4 + component;
            expected[word] = input.get(word).copied().unwrap_or(0);
        }
    }
    cases.push(case(
        "flat_load_dwordx4/flat_store_dwordx4",
        "flat x4 copy with padding",
        code,
        expected,
    ));

    // global x1 copy.
    let mut memory: Vec<u32> = Vec::new();
    memory.extend(flat_load(false, true));
    memory.push(WAIT_LOAD);
    memory.push(0x7e04_0281);
    memory.extend(flat_store(false, true));
    memory.push(FENCE);
    let code = program(&address_setup(2, 0), &memory);
    let mut expected = vec![0; LANES * 4];
    for (lane, &value) in input.iter().enumerate() {
        expected[lane] = value;
    }
    cases.push(case(
        "global_load_dword/global_store_dword",
        "global x1 copy",
        code,
        expected,
    ));

    // global x4 load, flat x4 store: opcodes may mix inside one program.
    let mut memory: Vec<u32> = Vec::new();
    memory.extend(flat_load(true, true));
    memory.push(WAIT_LOAD);
    memory.push(0x7e04_0281);
    memory.extend(flat_store(true, false));
    memory.push(FENCE);
    let code = program(&address_setup(4, 0), &memory);
    let mut expected = vec![0; LANES * 4];
    for lane in 0..LANES {
        for component in 0..4 {
            let word = lane * 4 + component;
            expected[word] = input.get(word).copied().unwrap_or(0);
        }
    }
    cases.push(case(
        "global_load_dwordx4/flat_store_dwordx4",
        "global x4 load with flat x4 store",
        code,
        expected,
    ));

    // Global x4 store using four loaded values, including padding.
    let mut memory = Vec::new();
    memory.extend(flat_load(true, false));
    memory.push(WAIT_LOAD);
    memory.push(0x7e04_0281);
    memory.extend(flat_store(true, true));
    memory.push(FENCE);
    let mut expected = vec![0; LANES * 4];
    expected[..LANES].copy_from_slice(&input);
    cases.push(case(
        "flat_load_dwordx4/global_store_dwordx4",
        "global x4 store",
        program(&address_setup(4, 0), &memory),
        expected,
    ));

    // A comparison recomputes its lane inputs using a wave-local index.
    let mut memory = Vec::new();
    memory.extend(flat_load(false, false));
    memory.push(WAIT_LOAD);
    memory.push(0x7d84_0904); // v_cmp_eq_u32 vcc_lo, v4, v4
    memory.push(0x7e04_0281);
    memory.extend(flat_store(false, false));
    memory.push(FENCE);
    let mut expected = vec![0; LANES * 4];
    expected[..LANES].copy_from_slice(&input);
    cases.push(case(
        "flat_load_dword/flat_store_dword",
        "flat load in lane comparison",
        program(&address_setup(2, 0), &memory),
        expected,
    ));

    // x1 at byte stride 16: reads land in the zero padding past lane 15 and
    // the store footprints are disjoint single words four words apart.
    let mut memory: Vec<u32> = Vec::new();
    memory.extend(flat_load(false, false));
    memory.push(WAIT_LOAD);
    memory.push(0x7e04_0281);
    memory.extend(flat_store(false, false));
    memory.push(FENCE);
    let code = program(&address_setup(4, 0), &memory);
    let mut expected = vec![0; LANES * 4];
    for lane in 0..LANES {
        expected[lane * 4] = input.get(lane * 4).copied().unwrap_or(0);
    }
    cases.push(case(
        "flat_load_dword/flat_store_dword",
        "strided x1 through zero padding",
        code,
        expected,
    ));

    cases
}

fn rejections() -> Vec<Rejection> {
    let mut rejections = Vec::new();
    let build = |setup: &[u32], memory: &[u32]| {
        let mut all: Vec<u32> = setup.to_vec();
        all.extend_from_slice(memory);
        all.push(END);
        words(&all)
    };
    let x1_program: &[u32] = &[
        0xdc30_0000,
        0x047d_0001, // flat_load_dword v4, v[1:2]
        WAIT_LOAD,
        0x7e04_0281, // v_mov_b32 v2, 1
        0xdc70_0000,
        0x007d_0401, // flat_store_dword v[1:2], v4
        FENCE,
    ];

    // Aperture high word 2 matches neither aperture: the load faults.
    rejections.push(Rejection {
        family: "flat-memory",
        truncated: false,
        label: "load outside the input aperture".into(),
        code: build(&address_setup(2, 2), x1_program),
        offset: 12,
    });

    // Byte stride 1: lane 1 is not dword-aligned.
    rejections.push(Rejection {
        family: "flat-memory",
        truncated: false,
        label: "misaligned flat address".into(),
        code: build(&address_setup(0, 0), x1_program),
        offset: 12,
    });

    // Byte stride 4 with an x4 store: lane footprints overlap.
    let overlap_store: &[u32] = &[
        0xdc30_0000,
        0x047d_0001, // flat_load_dword v4, v[1:2]
        WAIT_LOAD,
        0x7e04_0281,
        0xdc78_0000,
        0x007d_0401, // flat_store_dwordx4 v[1:2], v[4:7]
        FENCE,
    ];
    rejections.push(Rejection {
        family: "flat-memory",
        truncated: false,
        label: "overlapping flat store footprints".into(),
        code: build(&address_setup(2, 0), overlap_store),
        offset: 28,
    });

    // Byte stride 32 exceeds the 4-word-per-lane output aperture.
    rejections.push(Rejection {
        family: "flat-memory",
        truncated: false,
        label: "load beyond aperture".into(),
        code: build(&address_setup(5, 0), x1_program),
        offset: 12,
    });
    rejections
}

#[test]
fn flat_memory_cases_match_on_both_cpu_interpreters() {
    let cases = cases();
    assert_counts(&cases, [("flat-memory", 7)].iter());
    check_reference(&cases).assert_none("xenora_ref");
    let mut failures = Failures::default();
    for case in &cases {
        let compiled = compile(Architecture::Gfx1030, &case.code).unwrap();
        assert_eq!(
            compiled.compute_output,
            Some(ComputeOutputMemory::FlatAperture)
        );
        match independent_ref::execute(&case.code, &case.input) {
            Ok(output) if output == case.expected => {}
            other => failures.record(
                case.family,
                format!("{}: {:?}, expected {:?}", case.label, other, case.expected),
            ),
        }
    }
    failures.assert_none("independent_ref");
}

#[test]
fn flat_memory_rejections_fault_in_compiler_and_reference() {
    let rejections = rejections();
    check_rejected(&rejections).assert_none("rejections");
    for rejection in &rejections {
        assert!(
            independent_ref::execute(&rejection.code, &[0, 1]).is_err(),
            "independent reference accepted {}",
            rejection.label
        );
    }
}

#[test]
fn flat_memory_rejects_sampled_texture_binding_contract() {
    // These are the MIMG instruction words from the separately assembled
    // image-sample-lz-dmask1 and image-sample-l-lod0 fixtures. No MUBUF
    // instruction participates, so the rejection pins FLAT plus MIMG alone.
    for sample in [[0xf09c_0108, 0x0082_0502], [0xf090_0f08, 0x0082_0502]] {
        let code = program(
            &address_setup(2, 0),
            &[
                0xdc30_0000,
                0x047d_0001,
                WAIT_LOAD,
                sample[0],
                sample[1],
                0x7e04_0281,
                0xdc70_0000,
                0x007d_0401,
                FENCE,
            ],
        );
        let expected = "flat and image memory cannot be mixed";
        assert!(matches!(compile(Architecture::Gfx1030, &code),
            Err(CompileError::Verify { offset: 0, reason }) if reason == expected));
        let error = xenora_ref::execute(&code, &[0, 1]).unwrap_err();
        assert_eq!(error.offset, 0);
        assert_eq!(error.detail, expected);
        assert_eq!(
            independent_ref::execute(&code, &[0, 1]).unwrap_err(),
            expected
        );
    }
}

/// Runs every case on native Metal with shader validation enabled.
#[test]
#[ignore = "native Metal validation"]
fn flat_memory_cases_match_on_metal() {
    let cases = cases();
    let mut programs = BTreeMap::new();
    for case in &cases {
        let compiled = compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.label));
        assert_eq!(
            compiled.compute_output,
            Some(ComputeOutputMemory::FlatAperture)
        );
        programs.insert(case.label.clone(), (compiled.msl, case.input.clone()));
    }
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let mut outputs = HashMap::new();
    for (label, (msl, input)) in &programs {
        let output = metal
            .run_words_flat(msl, ENTRY_POINT, input)
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        outputs.insert(label.clone(), output);
    }
    for case in &cases {
        assert_eq!(
            outputs[&case.label], case.expected,
            "{}: Metal output differs",
            case.label
        );
    }
}
