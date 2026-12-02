// SPDX-License-Identifier: GPL-3.0-or-later

//! Independently derived instruction and memory-image expectations for the
//! synthetic long-mode FXSAVE, FXRSTOR and FNINIT subset.
//! Intel SDM Vol. 1 §§8.1, 8.1.8 and 13.4; Vol. 2A instruction descriptions:
//! https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! Reserved-byte writes and minimal access below are the documented Xenora
//! policy. Neither engine nor the state codec generates the expected image.

use xenora_loader::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, Mxcsr, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};

const ENTRY: u64 = 0x1000;
const DATA: u64 = 0x4000;
const IMAGE_LEN: usize = 512;
const MODELED_LEN: usize = 416;
const SENTINEL: u8 = 0xa5;

const FIP: u64 = 0x0123_4567_89ab_cdef;
const FDP: u64 = 0xfedc_ba98_7654_3210;
const FCS: u16 = 0x0033;
const FDS: u16 = 0x002b;
const FOP: u16 = 0x0456;
const FCW: u16 = 0x027e;
const FSW: u16 = 0x5120; // TOP=2, plus condition/precision bits
const FTW: u16 = 0xffe4; // R0 valid, R1 zero, R2 special, R3–R7 empty
const MXCSR: u32 = 0x7fa1;

const PHYSICAL_ST: [[u8; 10]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0x3f], // R0 = +1
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80],       // R1 = -zero
    [0, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0x7f], // R2 = +infinity
    [3; 10],                                 // R3–R7 are empty, payload retained
    [4; 10],
    [5; 10],
    [6; 10],
    [7; 10],
];

fn xmm_value(index: usize) -> u128 {
    0x1122_3344_5566_7788_99aa_bbcc_ddee_f010 + index as u128
}

fn ymm_value(index: usize) -> u128 {
    0x8091_a2b3_c4d5_e6f7_0819_2a3b_4c5d_6e70 + 17 * index as u128
}

fn seeded() -> CpuState {
    let mut cpu = CpuState::new(ENTRY, 0x7000);
    cpu.set(Register::Rax, DATA);
    cpu.set(Register::Rsi, DATA);
    cpu.set(Register::R9, 0x1234_5678_90ab_cdef);
    cpu.x87.control = FCW;
    cpu.x87.status = FSW;
    cpu.x87.tag = FTW;
    cpu.x87_st = PHYSICAL_ST;
    cpu.x87_fip = FIP;
    cpu.x87_fdp = FDP;
    cpu.x87_fcs = FCS;
    cpu.x87_fds = FDS;
    cpu.x87_fop = FOP;
    cpu.xmm = std::array::from_fn(xmm_value);
    cpu.ymm_high = std::array::from_fn(ymm_value);
    cpu.mxcsr = Mxcsr(MXCSR);
    cpu.flags.cf = true;
    cpu.flags.of = true;
    cpu.df = true;
    cpu
}

fn different_source() -> CpuState {
    let mut cpu = seeded();
    cpu.x87.control = 0x037e;
    cpu.x87.status = 0x8081; // pending invalid exception, no-wait FXRSTOR
    cpu.x87.tag = 0;
    cpu.x87_st = [[0xb6; 10]; 8];
    cpu.x87_fip = 0x99;
    cpu.x87_fdp = 0x88;
    cpu.x87_fcs = 0x77;
    cpu.x87_fds = 0x66;
    cpu.x87_fop = 0x55;
    cpu.xmm = [u128::MAX; 16];
    cpu.mxcsr = Mxcsr(0x1f80);
    cpu
}

fn image(wide: bool) -> [u8; IMAGE_LEN] {
    let mut expected = [SENTINEL; IMAGE_LEN];
    expected[..MODELED_LEN].fill(0);
    expected[..8].copy_from_slice(&[0x7e, 0x02, 0x20, 0x51, 0x07, 0, 0x56, 0x04]);
    if wide {
        expected[8..24].copy_from_slice(&[
            0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01, 0x10, 0x32, 0x54, 0x76, 0x98, 0xba,
            0xdc, 0xfe,
        ]);
    } else {
        expected[8..24].copy_from_slice(&[
            0xef, 0xcd, 0xab, 0x89, 0x33, 0, 0, 0, 0x10, 0x32, 0x54, 0x76, 0x2b, 0, 0, 0,
        ]);
    }
    expected[24..32].copy_from_slice(&[0xa1, 0x7f, 0, 0, 0xff, 0xff, 0, 0]);
    // The abridged tag above uses physical order. The slots below use
    // logical stack order, rotated by the explicitly seeded TOP=2.
    for (slot, physical) in [2, 3, 4, 5, 6, 7, 0, 1].into_iter().enumerate() {
        let offset = 32 + 16 * slot;
        expected[offset..offset + 10].copy_from_slice(&PHYSICAL_ST[physical]);
    }
    for index in 0..16 {
        let offset = 160 + 16 * index;
        expected[offset..offset + 16].copy_from_slice(&xmm_value(index).to_le_bytes());
    }
    expected
}

fn restored(wide: bool) -> CpuState {
    let mut expected = seeded();
    if wide {
        expected.x87_fcs = 0;
        expected.x87_fds = 0;
    } else {
        expected.x87_fip = 0x89ab_cdef;
        expected.x87_fdp = 0x7654_3210;
    }
    expected
}

fn machine(
    code: &[u8],
    address: u64,
    source: &[u8],
    permissions: MemoryPermissions,
) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    if !source.is_empty() {
        memory
            .map_region_with_data(address, source.len(), permissions, source)
            .unwrap();
    }
    memory
}

fn for_both(
    code: &[u8],
    cpu: &CpuState,
    memory: &GuestMemory,
    check: impl Fn(&ExecutionResult, &GuestMemory),
) {
    let mut im = memory.clone();
    let interpreted = Interpreter::new(cpu.clone(), &mut im, code.len()).run();
    check(&interpreted, &im);

    let mut tm = memory.clone();
    let mut tc = cpu.clone();
    let translated = DbtEngine::new(1024 * 1024)
        .unwrap()
        .run(&mut tc, &mut tm, code.len());
    check(&translated, &tm);
}

fn halted(result: &ExecutionResult, expected: &CpuState, code: &[u8], instructions: usize) {
    let mut expected = expected.clone();
    expected.rip = ENTRY + code.len() as u64;
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, instructions);
    assert_eq!(result.final_state, expected);
}

fn read_image(memory: &GuestMemory, address: u64) -> [u8; IMAGE_LEN] {
    let mut out = [0; IMAGE_LEN];
    memory.read_bytes(address, &mut out).unwrap();
    out
}

#[test]
fn assembled_save_and_restore_rows_execute_exact_images() {
    let mut seen = [false; 4];
    for line in include_str!("x86/fxstate.txt").lines() {
        let (hex, assembly) = line.split_once(" | ").unwrap();
        let mut code: Vec<u8> = hex
            .split_whitespace()
            .map(|byte| u8::from_str_radix(byte, 16).unwrap())
            .collect();
        code.push(0xf4);
        let mnemonic = assembly.split_whitespace().next().unwrap();
        let (wide, save, index) = match mnemonic {
            "fxsave" => (false, true, 0),
            "fxsave64" => (true, true, 1),
            "fxrstor" => (false, false, 2),
            "fxrstor64" => (true, false, 3),
            _ => panic!("unexpected LLVM-assembled form: {assembly}"),
        };
        assert!(!seen[index], "duplicate form: {assembly}");
        seen[index] = true;

        let expected = image(wide);
        if save {
            let input = seeded();
            let memory = machine(
                &code,
                DATA,
                &[SENTINEL; IMAGE_LEN],
                MemoryPermissions::READ_WRITE,
            );
            for_both(&code, &input, &memory, |result, memory| {
                halted(result, &input, &code, 2);
                assert_eq!(read_image(memory, DATA), expected, "{assembly}");
            });
        } else {
            let input = different_source();
            let mut incoming = expected;
            // Ignored padding and MXCSR mask are deliberately noncanonical.
            incoming[5] = 0x77;
            incoming[28..32].fill(0xff);
            for slot in 0..8 {
                incoming[42 + 16 * slot..48 + 16 * slot].fill(0xcc);
            }
            let memory = machine(&code, DATA, &incoming, MemoryPermissions::READ_ONLY);
            for_both(&code, &input, &memory, |result, memory| {
                halted(result, &restored(wide), &code, 2);
                assert_eq!(read_image(memory, DATA), incoming, "{assembly}");
            });
        }
    }
    assert_eq!(seen, [true; 4]);
}

#[test]
fn fninit_does_not_wait_and_retains_payloads_and_simd_state() {
    let mut input = seeded();
    input.x87.status = 0xd181; // ES/IE asserted with invalid unmasked in FCW
    let code = [
        0x48, 0x0f, 0xae, 0x00, // fxsave64 [rax], even with pending #IA
        0xdb, 0xe3, // fninit (no-wait)
        0x48, 0x0f, 0xae, 0x06, // fxsave64 [rsi]
        0xf4,
    ];
    input.set(Register::Rsi, DATA + IMAGE_LEN as u64);
    let memory = machine(
        &code,
        DATA,
        &[SENTINEL; IMAGE_LEN * 2],
        MemoryPermissions::READ_WRITE,
    );
    let mut expected_before = image(true);
    expected_before[2..4].copy_from_slice(&[0x81, 0xd1]);

    let mut expected_after = image(true);
    expected_after[..24].fill(0);
    expected_after[..2].copy_from_slice(&[0x7f, 0x03]);
    for (slot, payload) in PHYSICAL_ST.iter().enumerate() {
        let offset = 32 + 16 * slot;
        expected_after[offset..offset + 10].copy_from_slice(payload);
    }
    let mut final_cpu = input.clone();
    final_cpu.x87.control = 0x037f;
    final_cpu.x87.status = 0;
    final_cpu.x87.tag = 0xffff;
    final_cpu.x87_fip = 0;
    final_cpu.x87_fdp = 0;
    final_cpu.x87_fop = 0;
    final_cpu.x87_fcs = 0;
    final_cpu.x87_fds = 0;
    for_both(&code, &input, &memory, |result, memory| {
        halted(result, &final_cpu, &code, 4);
        assert_eq!(read_image(memory, DATA), expected_before);
        assert_eq!(read_image(memory, DATA + IMAGE_LEN as u64), expected_after);
    });
}

#[test]
fn memory_addressing_controls_do_not_change_the_image_format() {
    let save_cases: &[(&[u8], bool, u64, u64)] = &[
        // REX.B extends the SIB base to R12, while REX.W is clear.
        (&[0x41, 0x0f, 0xae, 0x04, 0x24, 0xf4], false, 0, DATA),
        // 67H truncates the address before the full-width FS base is added.
        (
            &[0x64, 0x67, 0x49, 0x0f, 0xae, 0x04, 0x24, 0xf4],
            true,
            0x1_0000_0000,
            0x2_0000_4000,
        ),
    ];
    for &(code, wide, segment, register) in save_cases {
        let mut input = seeded();
        input.fs_base = segment;
        input.set(Register::R12, register);
        let address = segment + u64::from(register as u32);
        let memory = machine(
            code,
            address,
            &[SENTINEL; IMAGE_LEN],
            MemoryPermissions::READ_WRITE,
        );
        for_both(code, &input, &memory, |result, memory| {
            halted(result, &input, code, 2);
            assert_eq!(read_image(memory, address), image(wide));
        });
    }

    // GS override and 32-bit effective address using the high halves of RBX.
    let code = [0x65, 0x67, 0x48, 0x0f, 0xae, 0x0b, 0xf4];
    let mut input = different_source();
    input.gs_base = 0x1_0000_0000;
    input.set(Register::Rbx, 0x2_0000_4000);
    let address = 0x1_0000_4000;
    let data = image(true);
    let memory = machine(&code, address, &data, MemoryPermissions::READ_ONLY);
    let mut expected = restored(true);
    expected.gs_base = input.gs_base;
    expected.set(Register::Rbx, input.get(Register::Rbx));
    for_both(&code, &input, &memory, |result, memory| {
        halted(result, &expected, &code, 2);
        assert_eq!(read_image(memory, address), data);
    });
}

#[test]
fn minimal_access_preserves_permissions_and_does_not_require_reserved_tail() {
    let save = [0x48, 0x0f, 0xae, 0x00, 0xf4];
    let input = seeded();
    let write_only = MemoryPermissions {
        read: false,
        write: true,
        execute: false,
    };
    let memory = machine(&save, DATA, &[SENTINEL; MODELED_LEN], write_only);
    for_both(&save, &input, &memory, |result, memory| {
        halted(result, &input, &save, 2);
        let expected = image(true);
        for offset in (0..MODELED_LEN).step_by(8) {
            assert_eq!(
                memory.read_u64_bypass(DATA + offset as u64).unwrap(),
                u64::from_le_bytes(expected[offset..offset + 8].try_into().unwrap())
            );
        }
        assert_eq!(
            memory.read_u8(DATA + MODELED_LEN as u64),
            Err(MemoryError::UnmappedAddress(DATA + MODELED_LEN as u64))
        );
    });

    let restore = [0x48, 0x0f, 0xae, 0x08, 0xf4];
    let incoming = image(true);
    let memory = machine(
        &restore,
        DATA,
        &incoming[..MODELED_LEN],
        MemoryPermissions::READ_ONLY,
    );
    for_both(&restore, &different_source(), &memory, |result, _| {
        halted(result, &restored(true), &restore, 2);
    });
}

#[test]
fn faults_are_atomic_at_the_modeled_guest_boundary() {
    for (code, write) in [
        ([0x48, 0x0f, 0xae, 0x00, 0xf4], true),
        ([0x48, 0x0f, 0xae, 0x08, 0xf4], false),
    ] {
        let data = if write {
            [SENTINEL; IMAGE_LEN]
        } else {
            image(true)
        };
        let input = different_source();
        for (target, expected) in [
            (DATA + 1, ExitReason::GeneralProtection),
            (0x0000_8000_0000_0000, ExitReason::GeneralProtection),
            (
                0x9000,
                ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x9000)),
            ),
        ] {
            let mut cpu = input.clone();
            cpu.set(Register::Rax, target);
            let memory = machine(&code, DATA, &data, MemoryPermissions::READ_WRITE);
            for_both(&code, &cpu, &memory, |result, memory| {
                assert_eq!(result.exit_reason, expected);
                assert_eq!(result.final_state, cpu);
                assert_eq!(read_image(memory, DATA), data);
            });
        }

        let partial = &data[..MODELED_LEN - 16];
        let memory = machine(&code, DATA, partial, MemoryPermissions::READ_WRITE);
        for_both(&code, &input, &memory, |result, memory| {
            assert_eq!(
                result.exit_reason,
                ExitReason::MemoryFault(MemoryError::UnmappedAddress(DATA + partial.len() as u64))
            );
            assert_eq!(result.final_state, input);
            let mut unchanged = vec![0; partial.len()];
            memory.read_bytes(DATA, &mut unchanged).unwrap();
            assert_eq!(unchanged, partial);
        });

        let permission = if write {
            MemoryPermissions::READ_ONLY
        } else {
            MemoryPermissions {
                read: false,
                write: true,
                execute: false,
            }
        };
        let memory = machine(&code, DATA, &data, permission);
        for_both(&code, &input, &memory, |result, memory| {
            assert_eq!(
                result.exit_reason,
                ExitReason::MemoryFault(MemoryError::PermissionViolation {
                    address: DATA,
                    required: if write { "write" } else { "read" },
                })
            );
            assert_eq!(result.final_state, input);
            assert_eq!(
                memory.read_u64_bypass(DATA).unwrap(),
                u64::from_le_bytes(data[..8].try_into().unwrap())
            );
        });
    }

    let code = [0x48, 0x0f, 0xae, 0x08, 0xf4];
    let input = different_source();
    let mut invalid = image(true);
    invalid[26] = 1; // reserved MXCSR bit 16
    let memory = machine(&code, DATA, &invalid, MemoryPermissions::READ_WRITE);
    for_both(&code, &input, &memory, |result, memory| {
        assert_eq!(result.exit_reason, ExitReason::GeneralProtection);
        assert_eq!(result.final_state, input);
        assert_eq!(read_image(memory, DATA), invalid);
    });
}

#[test]
fn register_and_unsupported_prefix_forms_are_refused_without_side_effects() {
    let input = seeded();
    for code in [
        &[0x0f, 0xae, 0xc0, 0xf4][..],
        &[0x0f, 0xae, 0xc8, 0xf4],
        &[0xf0, 0x0f, 0xae, 0x00, 0xf4],
        &[0x66, 0x0f, 0xae, 0x00, 0xf4],
        &[0x66, 0x48, 0x0f, 0xae, 0x00, 0xf4],
        &[0xf2, 0x0f, 0xae, 0x08, 0xf4],
        &[0xf3, 0x48, 0x0f, 0xae, 0x08, 0xf4],
    ] {
        let memory = machine(
            code,
            DATA,
            &[SENTINEL; IMAGE_LEN],
            MemoryPermissions::READ_WRITE,
        );
        for_both(code, &input, &memory, |result, memory| {
            assert!(matches!(
                result.exit_reason,
                ExitReason::IllegalInstruction(_)
            ));
            assert_eq!(result.final_state, input);
            assert_eq!(read_image(memory, DATA), [SENTINEL; IMAGE_LEN]);
        });
    }
}

#[test]
fn native_and_shared_blocks_preserve_cpu_state_across_cache_reuse() {
    let code = [
        0x48, 0x0f, 0xae, 0x06, // fxsave64 [rsi]
        0xdb, 0xe3, // fninit
        0xf3, 0x41, 0x0f, 0x6f, 0xd9, // movdqu xmm3,xmm9
        0x48, 0x0f, 0xae, 0x0e, // fxrstor64 [rsi]
        0x49, 0x89, 0xc1, // mov r9,rax
        0xf4,
    ];
    let input = seeded();
    let memory = machine(
        &code,
        DATA,
        &[SENTINEL; IMAGE_LEN],
        MemoryPermissions::READ_WRITE,
    );
    let mut expected = restored(true);
    expected.set(Register::R9, DATA);
    for_both(&code, &input, &memory, |result, memory| {
        halted(result, &expected, &code, 6);
        assert_eq!(read_image(memory, DATA), image(true));
    });

    let mut dbt = DbtEngine::new(1024 * 1024).unwrap();
    for _ in 0..2 {
        let mut current = input.clone();
        let mut memory = memory.clone();
        let result = dbt.run(&mut current, &mut memory, 6);
        halted(&result, &expected, &code, 6);
        assert_eq!(read_image(&memory, DATA), image(true));
    }
    assert!(dbt.metrics.dbt_dispatches > 0);
    assert!(dbt.metrics.cache_hits > 0);
    assert!(dbt.metrics.interpreter_fallbacks > 0);
    assert!(dbt.metrics.interpreter_fallbacks < dbt.metrics.instructions_executed);
}

#[test]
fn two_guest_contexts_keep_separate_images_across_engine_handoffs() {
    let instructions: &[&[u8]] = &[
        &[0x48, 0x0f, 0xae, 0x06],       // fxsave64 [rsi]
        &[0xdb, 0xe3],                   // fninit
        &[0xf3, 0x41, 0x0f, 0x6f, 0xd9], // movdqu xmm3,xmm9
        &[0x48, 0x0f, 0xae, 0x0e],       // fxrstor64 [rsi]
        &[0xf4],                         // hlt
    ];
    let code = instructions.concat();
    let addresses = [DATA, DATA + IMAGE_LEN as u64];

    // The second context has a different TOP, tag word, pointer environment,
    // every payload, every XMM and YMM upper half, MXCSR and integer flags.
    let mut second = seeded();
    second.set(Register::Rsi, addresses[1]);
    second.set(Register::Rax, 0x1122_3344);
    second.x87.control = 0x0b7f;
    second.x87.status = 0x2c00; // TOP=5, C2=1
    second.x87.tag = 0;
    second.x87_fip = 0x1020_3040_5060_7080;
    second.x87_fdp = 0x8877_6655_4433_2211;
    second.x87_fop = 0x0234;
    second.x87_fcs = 0x001b;
    second.x87_fds = 0x0023;
    second.x87_st = std::array::from_fn(|index| {
        // Eight distinct finite normal payloads.
        [
            index as u8,
            0x11,
            0x22,
            0x33,
            0x44,
            0x55,
            0x66,
            0x80,
            0,
            0x40,
        ]
    });
    second.xmm =
        std::array::from_fn(|index| 0xdead_beef_7654_3210_f0e1_d2c3_b4a5_9680 + 3 * index as u128);
    second.ymm_high =
        std::array::from_fn(|index| 0x789a_bcde_1020_3040_5060_7080_90a0_b0c0 + 7 * index as u128);
    second.mxcsr = Mxcsr(0xdfc4);
    second.flags.cf = false;
    second.flags.of = false;
    second.flags.zf = true;
    second.flags.pf = true;
    second.df = false;

    let inputs = [seeded(), second];
    let mut second_image = [SENTINEL; IMAGE_LEN];
    second_image[..MODELED_LEN].fill(0);
    second_image[..32].copy_from_slice(&[
        0x7f, 0x0b, 0, 0x2c, 0xff, 0, 0x34, 0x02, 0x80, 0x70, 0x60, 0x50, 0x40, 0x30, 0x20, 0x10,
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0xc4, 0xdf, 0, 0, 0xff, 0xff, 0, 0,
    ]);
    for (slot, physical) in [5, 6, 7, 0, 1, 2, 3, 4].into_iter().enumerate() {
        let offset = 32 + 16 * slot;
        second_image[offset..offset + 10]
            .copy_from_slice(&[physical, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x80, 0, 0x40]);
    }
    for index in 0..16 {
        let offset = 160 + 16 * index;
        let value = 0xdead_beef_7654_3210_f0e1_d2c3_b4a5_9680 + 3 * index as u128;
        second_image[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
    }
    let images = [image(true), second_image];

    // A single DBT cache sees both contexts at the same instruction addresses.
    // The second pass reverses which context uses it at each boundary and
    // starts with fresh CPU and data state while retaining translations.
    let mut dbt = DbtEngine::new(1024 * 1024).unwrap();
    for first_native in [false, true] {
        let mut memory = machine(
            &code,
            DATA,
            &[SENTINEL; IMAGE_LEN * 2],
            MemoryPermissions::READ_WRITE,
        );
        let mut actual = inputs.clone();
        let mut expected = inputs.clone();
        let mut expected_images = [[SENTINEL; IMAGE_LEN]; 2];

        for (step, instruction) in instructions.iter().enumerate() {
            for (thread, current) in actual.iter_mut().enumerate() {
                let native = first_native == ((step + thread) % 2 == 0);
                let result = if native {
                    dbt.run(current, &mut memory, 1)
                } else {
                    Interpreter::new(current.clone(), &mut memory, 1).run()
                };
                assert_eq!(result.instructions_executed, 1);
                let exit = if step == instructions.len() - 1 {
                    ExitReason::Halt
                } else {
                    ExitReason::StepLimitExceeded
                };
                assert_eq!(result.exit_reason, exit);

                let want = &mut expected[thread];
                want.rip += instruction.len() as u64;
                match step {
                    0 => expected_images[thread] = images[thread],
                    1 => {
                        want.x87.control = 0x037f;
                        want.x87.status = 0;
                        want.x87.tag = 0xffff;
                        want.x87_fip = 0;
                        want.x87_fdp = 0;
                        want.x87_fop = 0;
                        want.x87_fcs = 0;
                        want.x87_fds = 0;
                    }
                    2 => want.xmm[3] = inputs[thread].xmm[9],
                    3 => {
                        // The 64-bit image restores this context's original
                        // state, dropping the two selector fields.
                        let rip = want.rip;
                        *want = inputs[thread].clone();
                        want.rip = rip;
                        want.x87_fcs = 0;
                        want.x87_fds = 0;
                    }
                    _ => {}
                }
                assert_eq!(
                    result.final_state, *want,
                    "context={thread}, step={step}, native={native}"
                );
                *current = result.final_state;
                for (index, address) in addresses.into_iter().enumerate() {
                    assert_eq!(
                        read_image(&memory, address),
                        expected_images[index],
                        "context={thread}, step={step}, saved image={index}"
                    );
                }
            }
        }
    }
    assert!(dbt.metrics.cache_hits > 0);
    assert!(dbt.metrics.dbt_dispatches > 0);
    assert!(dbt.metrics.interpreter_fallbacks > 0);
}
