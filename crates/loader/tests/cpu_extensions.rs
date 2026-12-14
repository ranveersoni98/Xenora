// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiler-emitted SIMD guests and architectural feature-discovery witnesses.
//!
//! The vector oracles operate on scalar host integers and compare guest output
//! including masked-off memory. Instruction encodings in the refusal tests were
//! cross-assembled with native LLVM. Architectural expectations come from the
//! Intel SDM, Volumes 1 and 2 (CPUID, XGETBV, XSAVE, FXSAVE, x87, MMX, and the
//! respective SIMD instruction entries) and Microsoft IsProcessorFeaturePresent.

mod support;

use xenora_loader::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;

const CODE: u64 = 0x1000;
const DATA: u64 = 0x2000;
const SENTINEL: u64 = 0x5000_0000;
const INPUT_PAGE: u64 = 0x6000_0000;
const OUTPUT_PAGE: u64 = 0x6000_1000;
const STACK: u64 = 0x7000_0000;
const PAGE: usize = 4096;
const GUARD: usize = 4;
const UNWRITTEN: u32 = 0xdead_beef;

const SSE: &[u8] = include_bytes!("../../../fixtures/pe/cpu-extensions/sse.exe");
const AVX: &[u8] = include_bytes!("../../../fixtures/pe/cpu-extensions/avx.exe");
const AVX2: &[u8] = include_bytes!("../../../fixtures/pe/cpu-extensions/avx2.exe");

fn put_words(page: &mut [u8], words: &[u32]) {
    for (word, slot) in words.iter().zip(page.as_chunks_mut::<4>().0.iter_mut()) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
}

fn read_page(memory: &GuestMemory, address: u64) -> [u8; PAGE] {
    let mut page = [0; PAGE];
    memory.read_bytes(address, &mut page).unwrap();
    page
}

/// Exercise a real PE entry with the Win64 calling convention. Deliberately
/// place both vector buffers four bytes into their pages so aligned-only
/// loads or stores cannot accidentally satisfy these unaligned witnesses.
fn check_guest(bytes: &[u8], input: &[u32], expected: &[u32]) {
    let pe = ParsedPe::parse(bytes).unwrap();
    assert_eq!(pe.machine, 0x8664);
    let image = pe.load_into_memory(bytes).unwrap();
    let mut memory = image.memory;
    memory
        .map_region_with_data(SENTINEL, 1, MemoryPermissions::READ_EXECUTE, &[0xf4])
        .unwrap();
    let mut initial_input = [0xa5; PAGE];
    put_words(&mut initial_input[GUARD..], input);
    memory
        .map_region_with_data(
            INPUT_PAGE,
            PAGE,
            MemoryPermissions::READ_ONLY,
            &initial_input,
        )
        .unwrap();
    let mut initial_output = [0; PAGE];
    for word in initial_output.as_chunks_mut::<4>().0 {
        word.copy_from_slice(&UNWRITTEN.to_le_bytes());
    }
    memory
        .map_region_with_data(
            OUTPUT_PAGE,
            PAGE,
            MemoryPermissions::READ_WRITE,
            &initial_output,
        )
        .unwrap();
    let mut wanted_output = initial_output;
    put_words(&mut wanted_output[GUARD..], expected);
    memory
        .map_region(STACK, PAGE, MemoryPermissions::READ_WRITE)
        .unwrap();
    let rsp = STACK + PAGE as u64 - 0x88;
    memory.write_u64(rsp, SENTINEL).unwrap();
    let mut cpu = CpuState::new(image.entry_point, rsp);
    cpu.set(Register::Rcx, INPUT_PAGE + GUARD as u64);
    cpu.set(Register::Rdx, OUTPUT_PAGE + GUARD as u64);
    for (n, xmm) in cpu.xmm.iter_mut().enumerate().skip(6) {
        *xmm = 0x1234_5678_90ab_cdef_1122_3344_5566_7700 | n as u128;
    }
    let mut interpreted_memory = memory.clone();
    let interpreted = Interpreter::new(cpu.clone(), &mut interpreted_memory, 1000).run();
    assert_eq!(
        interpreted.exit_reason,
        ExitReason::Halt,
        "interpreter stopped at {:#x}",
        interpreted.final_state.rip
    );
    assert_eq!(interpreted.final_state.get(Register::Rax), 0);
    assert_eq!(interpreted.final_state.get(Register::Rsp), rsp + 8);
    assert_eq!(&interpreted.final_state.xmm[6..], &cpu.xmm[6..]);
    assert_eq!(read_page(&interpreted_memory, INPUT_PAGE), initial_input);
    assert_eq!(read_page(&interpreted_memory, OUTPUT_PAGE), wanted_output);

    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    for mode in ["cold", "warm", "unlinked"] {
        if mode == "unlinked" {
            engine = DbtEngine::new(256 * 1024).unwrap();
            engine.set_block_linking(false);
        }
        let mut translated_memory = memory.clone();
        let mut state = cpu.clone();
        let translated = engine.run(&mut state, &mut translated_memory, 1000);
        assert_eq!(
            translated.exit_reason,
            ExitReason::Halt,
            "{mode} DBT stopped at {:#x}",
            translated.final_state.rip
        );
        assert_eq!(
            translated.instructions_executed, interpreted.instructions_executed,
            "{mode}"
        );
        assert_eq!(translated.final_state, interpreted.final_state, "{mode}");
        assert!(engine.metrics.dbt_dispatches > 0, "{mode}");
        assert!(engine.metrics.native_bytes_emitted > 0, "{mode}");
        if mode == "warm" {
            assert!(engine.metrics.cache_hits > 0);
        }
        assert_eq!(
            read_page(&translated_memory, INPUT_PAGE),
            initial_input,
            "{mode}"
        );
        assert_eq!(
            read_page(&translated_memory, OUTPUT_PAGE),
            wanted_output,
            "{mode}"
        );
    }
}

#[test]
fn compiled_sse2_legacy_moves_add_compare_shuffle_and_mask() {
    for input in [
        [
            1,
            u32::MAX,
            0x8000_0000,
            0x7fff_ffff,
            2,
            u32::MAX - 1,
            0x7fff_ffff,
            1,
        ],
        [0, 7, 0x8000_0001, u32::MAX, 0, 7, 0x8000_0000, 0],
    ] {
        let (a, b) = input.split_at(4);
        let mut expected = [0; 13];
        for lane in 0..4 {
            expected[lane] = a[lane].wrapping_add(b[lane]);
            expected[4 + lane] = a[3 - lane];
            expected[8 + lane] = if a[lane] as i32 > b[lane] as i32 {
                u32::MAX
            } else {
                0
            };
            expected[12] |= (a[lane] >> 31) << lane;
        }
        check_guest(SSE, &input, &expected);
    }
}

const MASKS: [[u32; 8]; 3] = [
    [
        0x8000_0000,
        0x7fff_ffff,
        u32::MAX,
        0,
        1,
        0x8000_0001,
        0,
        u32::MAX,
    ],
    [0; 8],
    [u32::MAX; 8],
];

fn masked(a: u32, mask: u32, inactive: u32) -> u32 {
    if mask >> 31 == 1 { a } else { inactive }
}

#[test]
fn compiled_avx_masked_load_store_and_cross_half_permutation() {
    let a = [
        0x3f80_0000,
        0x4000_0000,
        0x4040_0000,
        0x4080_0000,
        0x40a0_0000,
        0x40c0_0000,
        0x40e0_0000,
        0x4100_0000,
    ];
    let b = [
        0x4110_0000,
        0x4120_0000,
        0x4130_0000,
        0x4140_0000,
        0x4150_0000,
        0x4160_0000,
        0x4170_0000,
        0x4180_0000,
    ];
    for mask in MASKS {
        let input = [a, mask, b].concat();
        let mut expected = [UNWRITTEN; 32];
        for lane in 0..8 {
            expected[lane] = masked(a[lane], mask[lane], 0);
            expected[8 + lane] = masked(b[lane], mask[lane], UNWRITTEN);
        }
        // VPERM2F128 imm8=0x21 selects A's upper and B's lower halves.
        for lane in 0..4 {
            expected[16 + lane] = expected[4 + lane];
            expected[20 + lane] = b[lane];
            expected[24 + lane] = masked(a[4 + lane], mask[lane], 0);
            expected[28 + lane] = masked(b[4 + lane], mask[lane], UNWRITTEN);
        }
        check_guest(AVX, &input, &expected);
    }
}

#[test]
fn compiled_avx2_integer_masks_and_full_width_permutation() {
    let a = [10, 20, 30, 40, 50, 60, 70, 80];
    let indices = [7, 0, 9, 6, 5, 14, u32::MAX, 3];
    for mask in MASKS {
        let input = [a, mask, indices].concat();
        let mut expected = [UNWRITTEN; 32];
        for lane in 0..8 {
            expected[lane] = masked(a[lane], mask[lane], 0);
            expected[8 + lane] = masked(a[lane], mask[lane], UNWRITTEN);
            expected[16 + lane] = a[(indices[lane] & 7) as usize];
        }
        for lane in 0..4 {
            expected[24 + lane] = masked(a[4 + lane], mask[lane], 0);
            expected[28 + lane] = masked(a[4 + lane], mask[lane], UNWRITTEN);
        }
        check_guest(AVX2, &input, &expected);
    }
}

fn both_instruction(cpu: &CpuState, code: &[u8]) -> [(ExecutionResult, [u8; PAGE]); 2] {
    let mut memory = GuestMemory::new();
    let mut stream = code.to_vec();
    stream.extend([0x90; 8]);
    memory
        .map_region_with_data(CODE, stream.len(), MemoryPermissions::READ_EXECUTE, &stream)
        .unwrap();
    // Valid, 64-byte-aligned standard save area with reset initial state.
    let mut data = [0; PAGE];
    data[..2].copy_from_slice(&0x037fu16.to_le_bytes());
    data[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    memory
        .map_region_with_data(DATA, PAGE, MemoryPermissions::READ_WRITE, &data)
        .unwrap();
    let mut other = memory.clone();
    let interpreted = Interpreter::new(cpu.clone(), &mut memory, 1).run();
    let translated = DbtEngine::new(65536)
        .unwrap()
        .run(&mut cpu.clone(), &mut other, 1);
    [
        (interpreted, read_page(&memory, DATA)),
        (translated, read_page(&other, DATA)),
    ]
}

fn refused(name: &str, code: &[u8], rcx: u64) {
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rcx, rcx);
    cpu.set(Register::Rax, 7);
    cpu.xmm[0] = 0x1234;
    cpu.ymm_high[0] = 0x5678;
    let mut expected = [0; PAGE];
    expected[..2].copy_from_slice(&0x037fu16.to_le_bytes());
    expected[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    for (engine, (result, data)) in ["interpreter", "DBT"]
        .into_iter()
        .zip(both_instruction(&cpu, code))
    {
        assert!(
            matches!(result.exit_reason, ExitReason::IllegalInstruction(_)),
            "{name} on {engine} now reports {:?}; promote this witness to a semantic test before advertising its feature",
            result.exit_reason
        );
        assert_eq!(
            result.final_state, cpu,
            "{name} changed CPU state on {engine}"
        );
        assert_eq!(data, expected, "{name} changed the save area on {engine}");
    }
}

#[test]
fn current_extended_state_instruction_gaps() {
    // Both FXSAVE/FXRSTOR pointer formats now have independent positive and
    // fault tests in cpu_fxstate_execution. The XSAVE family remains refused.
    for (name, code) in [
        ("xsave", &[0x0f, 0xae, 0x21][..]),
        ("xsave64", &[0x48, 0x0f, 0xae, 0x21]),
        ("xrstor", &[0x0f, 0xae, 0x29]),
        ("xrstor64", &[0x48, 0x0f, 0xae, 0x29]),
    ] {
        refused(name, code, DATA);
    }
    refused("xgetbv", &[0x0f, 0x01, 0xd0], 0);
}

#[test]
fn current_x87_and_mmx_instruction_gaps() {
    for (name, code) in [
        ("fld1", &[0xd9, 0xe8][..]),
        ("fnstcw", &[0xd9, 0x39]),
        ("fldcw", &[0xd9, 0x29]),
        ("fnclex", &[0xdb, 0xe2]),
        ("fwait", &[0x9b]),
        ("fld", &[0xd9, 0x01]),
        ("fstp", &[0xd9, 0x19]),
        ("fild", &[0xdb, 0x01]),
        ("fistp", &[0xdb, 0x19]),
        ("fadd", &[0xd8, 0xc1]),
        ("fsub", &[0xd8, 0xe1]),
        ("fmul", &[0xd8, 0xc9]),
        ("fdiv", &[0xd8, 0xf1]),
        ("emms", &[0x0f, 0x77]),
        ("movq mm", &[0x0f, 0x6f, 0x01]),
        ("paddb mm", &[0x0f, 0xfc, 0xc1]),
        ("cvtpi2ps", &[0x0f, 0x2a, 0xc0]),
        ("cvtps2pi", &[0x0f, 0x2d, 0xc0]),
        ("cvttpd2pi", &[0x66, 0x0f, 0x2c, 0xc0]),
        ("pshufb mm", &[0x0f, 0x38, 0x00, 0xc1]),
    ] {
        refused(name, code, DATA);
    }
}

#[test]
fn avx_reciprocal_estimates_execute_in_both_engines() {
    fn pack(values: [f32; 4]) -> u128 {
        values.into_iter().enumerate().fold(0, |bits, (i, value)| {
            bits | (u128::from(value.to_bits()) << (32 * i))
        })
    }

    for opcode in [0x52u8, 0x53] {
        let expected = if opcode == 0x52 { 0.25f32 } else { 0.0625f32 };

        for (prefix, scalar, wide) in [
            (0xf8u8, false, false),
            (0xfc, false, true),
            (0xf2, true, false),
        ] {
            let mut cpu = CpuState::new(CODE, 0);
            cpu.xmm[1] = pack([16.0, 16.0, 16.0, 16.0]);
            cpu.xmm[2] = cpu.xmm[1];
            cpu.ymm_high[1] = cpu.xmm[1];
            cpu.ymm_high[0] = u128::MAX;

            let modrm = if scalar { 0xc2 } else { 0xc1 };
            let code = [0xc5, prefix, opcode, modrm];
            let results = both_instruction(&cpu, &code);

            for (result, _) in &results {
                assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);

                let state = &result.final_state;
                let count = if scalar { 1 } else { 4 };

                for lane in 0..count {
                    let actual = f32::from_bits((state.xmm[0] >> (lane * 32)) as u32);
                    assert!((actual - expected).abs() <= expected * (1.5 / 4096.0));
                }

                if wide {
                    for lane in 0..4 {
                        let actual = f32::from_bits((state.ymm_high[0] >> (lane * 32)) as u32);
                        assert!((actual - expected).abs() <= expected * (1.5 / 4096.0));
                    }
                } else {
                    assert_eq!(state.ymm_high[0], 0);
                }

                if scalar {
                    assert_eq!(state.xmm[0] >> 32, cpu.xmm[1] >> 32);
                }

                assert_eq!(state.flags, cpu.flags);
                assert_eq!(state.mxcsr.0, cpu.mxcsr.0);
                assert_eq!(state.xmm[1], cpu.xmm[1]);
                assert_eq!(state.xmm[2], cpu.xmm[2]);
            }

            assert_eq!(results[0].0.final_state, results[1].0.final_state);
            assert_eq!(results[0].1, results[1].1);
        }
    }

    // Packed reciprocal forms reserve VEX.vvvv.
    refused("vrcpps reserved vvvv", &[0xc5, 0xf0, 0x53, 0xc1], DATA);
    refused("vrsqrtps reserved vvvv", &[0xc5, 0xf0, 0x52, 0xc1], DATA);
}

fn guest_cpuid(leaf: u32, subleaf: u32) -> [u32; 4] {
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rax, u64::from(leaf));
    cpu.set(Register::Rcx, u64::from(subleaf));
    let results = both_instruction(&cpu, &[0x0f, 0xa2]);
    let read = |result: &ExecutionResult| {
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        [Register::Rax, Register::Rbx, Register::Rcx, Register::Rdx]
            .map(|register| result.final_state.get(register) as u32)
    };
    let values = read(&results[0].0);
    assert_eq!(read(&results[1].0), values);
    values
}

fn bit(value: u32, index: u32) -> bool {
    value >> index & 1 == 1
}

#[test]
fn feature_discovery_agrees_with_executed_cpuid_and_xgetbv() {
    // Feature identifiers are the documented Microsoft PF_* constants, and
    // the bit locations are from Intel SDM CPUID. Test guest-visible results,
    // rather than repeating the production feature constants.
    let [max_leaf, ..] = guest_cpuid(0, 0);
    let [_, _, ecx, edx] = guest_cpuid(1, 0);
    let [_, ebx7, _, _] = guest_cpuid(7, 0);
    let xsave = bit(ecx, 26);
    let osxsave = bit(ecx, 27);
    let avx = bit(ecx, 28);
    let avx2 = bit(ebx7, 5);
    assert!(!osxsave || xsave);
    assert!(!avx2 || avx);
    let mut xcr0 = 0;
    let cpu = CpuState::new(CODE, 0);
    let results = both_instruction(&cpu, &[0x0f, 0x01, 0xd0]);
    if osxsave {
        assert!(max_leaf >= 0x0d);
        let [eax, _, _, edx] = guest_cpuid(0x0d, 0);
        let supported = u64::from(eax) | (u64::from(edx) << 32);
        for (result, _) in &results {
            assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
            let actual = result.final_state.get(Register::Rax)
                | (result.final_state.get(Register::Rdx) << 32);
            if xcr0 == 0 {
                xcr0 = actual;
            }
            assert_eq!(actual, xcr0);
        }
        assert_eq!(xcr0 & !supported, 0);
        assert_ne!(xcr0 & 1, 0);
        assert!(xcr0 & 4 == 0 || xcr0 & 2 != 0);
    } else {
        for (result, _) in &results {
            assert!(matches!(
                result.exit_reason,
                ExitReason::IllegalInstruction(_)
            ));
            assert_eq!(result.final_state, cpu);
        }
    }
    let avx_enabled = avx && osxsave && xcr0 & 6 == 6;
    let features = [
        (2, bit(edx, 8)),       // PF_COMPARE_EXCHANGE_DOUBLE
        (3, bit(edx, 23)),      // MMX
        (6, bit(edx, 25)),      // SSE
        (8, bit(edx, 4)),       // TSC
        (10, bit(edx, 26)),     // SSE2
        (13, bit(ecx, 0)),      // SSE3
        (14, bit(ecx, 13)),     // CMPXCHG16B
        (17, xsave && osxsave), // XSAVE_ENABLED
        (36, bit(ecx, 9)),      // SSSE3
        (37, bit(ecx, 19)),     // SSE4.1
        (38, bit(ecx, 20)),     // SSE4.2
        (39, avx_enabled),
        (40, avx2 && avx_enabled),
        (9999, false),
    ];
    let mut guest = support::Guest::new(&[("kernel32.dll", "IsProcessorFeaturePresent")], &[]);
    for (feature, present) in features {
        assert_eq!(
            guest.call("IsProcessorFeaturePresent", &[feature]),
            u64::from(present),
            "PF_{feature}"
        );
    }
}

/// Like [`both_instruction`], but with a caller-preset DATA page (for stack
/// operands) and the DBT engine kept so fallback counts can be asserted.
fn both_with_data(
    cpu: &CpuState,
    code: &[u8],
    data: [u8; PAGE],
) -> [(ExecutionResult, [u8; PAGE]); 2] {
    let mut memory = GuestMemory::new();
    let mut stream = code.to_vec();
    stream.extend([0x90; 8]);
    memory
        .map_region_with_data(CODE, stream.len(), MemoryPermissions::READ_EXECUTE, &stream)
        .unwrap();
    memory
        .map_region_with_data(DATA, PAGE, MemoryPermissions::READ_WRITE, &data)
        .unwrap();
    let mut other = memory.clone();
    let interpreted = Interpreter::new(cpu.clone(), &mut memory, 1).run();
    let translated = DbtEngine::new(65536)
        .unwrap()
        .run(&mut cpu.clone(), &mut other, 1);
    [
        (interpreted, read_page(&memory, DATA)),
        (translated, read_page(&other, DATA)),
    ]
}

fn dbt_fallback_count(cpu: &CpuState, code: &[u8], data: [u8; PAGE]) -> usize {
    let mut memory = GuestMemory::new();
    let mut stream = code.to_vec();
    stream.push(0xF4);
    memory
        .map_region_with_data(CODE, stream.len(), MemoryPermissions::READ_EXECUTE, &stream)
        .unwrap();
    memory
        .map_region_with_data(DATA, PAGE, MemoryPermissions::READ_WRITE, &data)
        .unwrap();
    let mut tc = cpu.clone();
    let mut engine = DbtEngine::new(65536).unwrap();
    let result = engine.run(&mut tc, &mut memory, 8);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    engine.metrics.interpreter_fallbacks
}

#[test]
fn vzeroupper_and_vzeroall_zero_the_documented_halves() {
    let mut cpu = CpuState::new(CODE, 0);
    for i in 0..16 {
        cpu.xmm[i] = 0x1000 + i as u128;
        cpu.ymm_high[i] = 0x2000 + i as u128;
    }
    let upper = both_instruction(&cpu, &[0xC5, 0xF8, 0x77]);
    for (result, _) in &upper {
        assert_eq!(result.final_state.xmm, cpu.xmm);
        assert_eq!(result.final_state.ymm_high, [0; 16]);
    }
    assert_eq!(upper[0].0.final_state, upper[1].0.final_state);
    let all = both_instruction(&cpu, &[0xC5, 0xFC, 0x77]);
    for (result, _) in &all {
        assert_eq!(result.final_state.xmm, [0; 16]);
        assert_eq!(result.final_state.ymm_high, [0; 16]);
    }
    assert_eq!(all[0].0.final_state, all[1].0.final_state);
}

#[test]
fn lahf_sahf_and_flag_ops_match_hand_derived_words() {
    // LAHF: AH = SF:ZF:0:AF:0:PF:1:CF with SF=1, AF=1, CF=1, PF=0, ZF=0 -> 0x93.
    let mut cpu = CpuState::new(CODE, 0);
    cpu.flags.sf = true;
    cpu.flags.af = true;
    cpu.flags.cf = true;
    cpu.flags.of = true;
    cpu.set(Register::Rax, 0xDEAD_BEEF_0000_0000);
    let lahf = both_instruction(&cpu, &[0x9F]);
    for (result, _) in &lahf {
        assert_eq!(result.final_state.get(Register::Rax), 0xDEAD_BEEF_0000_9300);
    }
    assert_eq!(lahf[0].0.final_state, lahf[1].0.final_state);
    // SAHF: AH=0xD5 sets SF/ZF/AF/PF/CF and leaves OF alone.
    let mut cpu = CpuState::new(CODE, 0);
    cpu.flags.of = true;
    cpu.set(Register::Rax, 0xD500);
    let sahf = both_instruction(&cpu, &[0x9E]);
    for (result, _) in &sahf {
        let f = result.final_state.flags;
        assert!(f.sf && f.zf && f.af && f.pf && f.cf && f.of);
    }
    assert_eq!(sahf[0].0.final_state, sahf[1].0.final_state);
    // CLC/STC/CMC/Cld/STD single-step expectations.
    for (code, cf_in, cf_out, df_in, df_out) in [
        (&[0xF8][..], true, false, false, false),
        (&[0xF9][..], false, true, true, true),
        (&[0xF5][..], true, false, false, false),
        (&[0xF5][..], false, true, true, true),
        (&[0xFC][..], false, false, true, false),
        (&[0xFD][..], true, true, false, true),
    ] {
        let mut cpu = CpuState::new(CODE, 0);
        cpu.flags.cf = cf_in;
        cpu.df = df_in;
        let both = both_instruction(&cpu, code);
        for (result, _) in &both {
            assert_eq!(result.final_state.flags.cf, cf_out, "{code:02x?}");
            assert_eq!(result.final_state.df, df_out, "{code:02x?}");
        }
        assert_eq!(both[0].0.final_state, both[1].0.final_state);
    }
}

#[test]
fn pushfq_popfq_round_trip_the_hand_derived_rflags_word() {
    // PUSHF: CF=1, PF=0, AF=1, ZF=1, SF=1, DF=1, OF=1, bit1=1 -> 0xCD3.
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rsp, DATA + 0x800);
    cpu.flags.cf = true;
    cpu.flags.af = true;
    cpu.flags.zf = true;
    cpu.flags.sf = true;
    cpu.flags.of = true;
    cpu.df = true;
    let pushed = both_instruction(&cpu, &[0x9C]);
    for (result, data) in &pushed {
        assert_eq!(result.final_state.get(Register::Rsp), DATA + 0x7F8);
        assert_eq!(
            u64::from_le_bytes(data[0x7F8..0x800].try_into().unwrap()),
            0xCD3
        );
    }
    assert_eq!(pushed[0].0.final_state, pushed[1].0.final_state);
    // POPF: an all-ones word sets every modelled flag and DF; zero clears.
    for (word, want_df) in [(u64::MAX, true), (0u64, false)] {
        let mut data = [0u8; PAGE];
        data[0x800..0x808].copy_from_slice(&word.to_le_bytes());
        let mut cpu = CpuState::new(CODE, 0);
        cpu.set(Register::Rsp, DATA + 0x800);
        let popped = both_with_data(&cpu, &[0x9D], data);
        for (result, _) in &popped {
            let f = result.final_state.flags;
            let want = word != 0;
            assert_eq!(result.final_state.get(Register::Rsp), DATA + 0x808);
            assert_eq!(f.cf, want && word & 1 != 0);
            assert_eq!(f.pf, want && word & 4 != 0);
            assert_eq!(f.af, want && word & 0x10 != 0);
            assert_eq!(f.zf, want && word & 0x40 != 0);
            assert_eq!(f.sf, want && word & 0x80 != 0);
            assert_eq!(f.of, want && word & 0x800 != 0);
            assert_eq!(result.final_state.df, want_df && word & 0x400 != 0);
        }
        assert_eq!(popped[0].0.final_state, popped[1].0.final_state);
    }
}

#[test]
fn leave_restores_rbp_and_rsp_in_both_engines() {
    let mut data = [0u8; PAGE];
    data[0x800..0x808].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rbp, DATA + 0x800);
    cpu.set(Register::Rsp, 0xDEAD_0000);
    let left = both_with_data(&cpu, &[0xC9], data);
    for (result, _) in &left {
        assert_eq!(result.final_state.get(Register::Rbp), 0x1122_3344_5566_7788);
        assert_eq!(result.final_state.get(Register::Rsp), DATA + 0x808);
    }
    assert_eq!(left[0].0.final_state, left[1].0.final_state);
}

#[test]
fn cwde_cdq_family_matches_hand_derived_sign_extensions() {
    // (code, rax in, rdx in, checked register, expected value)
    let cases: [(&[u8], u64, u64, Register, u64); 6] = [
        (
            &[0x66, 0x98],
            0x1234_5678_9ABC_0080,
            0,
            Register::Rax,
            0x1234_5678_9ABC_FF80,
        ),
        (
            &[0x98],
            0x1234_5678_0000_8000,
            0,
            Register::Rax,
            0xFFFF_8000,
        ),
        (
            &[0x48, 0x98],
            0x0000_0000_8000_0000,
            0,
            Register::Rax,
            0xFFFF_FFFF_8000_0000,
        ),
        (
            &[0x66, 0x99],
            0x0000_0000_0000_8000,
            0xAAAA_AAAA_AAAA_AAAA,
            Register::Rdx,
            0xAAAA_AAAA_AAAA_FFFF,
        ),
        (
            &[0x99],
            0x0000_0000_8000_0000,
            0xAAAA_AAAA_AAAA_AAAA,
            Register::Rdx,
            0xFFFF_FFFF,
        ),
        (&[0x48, 0x99], u64::MAX, 0, Register::Rdx, u64::MAX),
    ];
    for (code, rax, rdx, reg, want) in cases {
        let mut cpu = CpuState::new(CODE, 0);
        cpu.set(Register::Rax, rax);
        cpu.set(Register::Rdx, rdx);
        let both = both_instruction(&cpu, code);
        for (result, _) in &both {
            assert_eq!(result.final_state.get(reg), want, "{code:02x?}");
        }
        assert_eq!(both[0].0.final_state, both[1].0.final_state, "{code:02x?}");
    }
}

#[test]
fn xchg_register_forms_swap_in_both_engines() {
    // XCHG ECX,EAX (opcode form): 32-bit exchange zero-extends both.
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rax, 0xFFFF_FFFF_1111_1111);
    cpu.set(Register::Rcx, 0x2222_2222);
    let both = both_instruction(&cpu, &[0x91]);
    for (result, _) in &both {
        assert_eq!(result.final_state.get(Register::Rax), 0x2222_2222);
        assert_eq!(result.final_state.get(Register::Rcx), 0x1111_1111);
    }
    assert_eq!(both[0].0.final_state, both[1].0.final_state);
    // XCHG AX,CX (16-bit): upper halves preserved.
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rax, 0xDEAD_0000_0000_1111);
    cpu.set(Register::Rcx, 0xBEEF_0000_0000_2222);
    let both = both_instruction(&cpu, &[0x66, 0x87, 0xC8]);
    for (result, _) in &both {
        assert_eq!(result.final_state.get(Register::Rax), 0xDEAD_0000_0000_2222);
        assert_eq!(result.final_state.get(Register::Rcx), 0xBEEF_0000_0000_1111);
    }
    assert_eq!(both[0].0.final_state, both[1].0.final_state);
    // XCHG AL,AH (byte form): AH=0x12, AL=0xCD swap.
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rax, 0xFFFF_FFFF_FFFF_12CD);
    let both = both_instruction(&cpu, &[0x86, 0xC4]);
    for (result, _) in &both {
        assert_eq!(result.final_state.get(Register::Rax) & 0xFFFF, 0xCD12);
    }
    assert_eq!(both[0].0.final_state, both[1].0.final_state);
}

#[test]
fn trivial_natives_do_not_use_the_shared_semantics() {
    let mut data = [0u8; PAGE];
    data[0x800..0x808].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rsp, DATA + 0x800);
    cpu.set(Register::Rbp, DATA + 0x800);
    for code in [
        &[0x9C][..],
        &[0x9D][..],
        &[0x9F][..],
        &[0x9E][..],
        &[0xF8][..],
        &[0xF9][..],
        &[0xF5][..],
        &[0xFC][..],
        &[0xFD][..],
        &[0xC5, 0xF8, 0x77][..],
        &[0xC5, 0xFC, 0x77][..],
        &[0x98][..],
        &[0x99][..],
        &[0x91][..],
        &[0xC9][..],
    ] {
        assert_eq!(dbt_fallback_count(&cpu, code, data), 0, "{code:02x?}");
    }
}
