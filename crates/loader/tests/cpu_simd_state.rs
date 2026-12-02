// SPDX-License-Identifier: GPL-3.0-or-later

//! SIMD state preservation across engine transitions and scheduled threads.
//!
//! The expected results follow the Intel SDM, Volume 2, MOVDQU/VMOVDQU
//! and LDMXCSR/STMXCSR, and Volume 1, MXCSR state and YMM registers.
//! <https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html>
//! The original guest programs use LLVM-checked x86-64 encodings. Expected
//! state comes from the explicit source operands and architectural write
//! widths; neither execution engine supplies the expected values.

use std::sync::Arc;
use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, Mxcsr, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const CODE: u64 = 0x1000;
const DATA: u64 = 0x2000;
const STACK: u64 = 0x4000;
const TEB: u64 = 0x6000;
const INITIAL_MXCSR: u32 = 0x7fa1;
const LOADED_MXCSR: u32 = 0xdfc4;

// Legacy XMM writes preserve bits 255:128; VEX.128 writes clear them.
// VEX.256 writes both halves. MXCSR is distinct from the vector registers.
const MIXED: &[&[u8]] = &[
    &[0xf3, 0x41, 0x0f, 0x6f, 0xd9], // movdqu xmm3, xmm9 (native)
    &[0xc5, 0x7e, 0x6f, 0xd1],       // vmovdqu ymm10, ymm1 (shared semantics)
    &[0x0f, 0xae, 0x56, 0x20],       // ldmxcsr [rsi+0x20]
    &[0xf3, 0x44, 0x0f, 0x6f, 0xd3], // movdqu xmm10, xmm3 (native)
    &[0xc5, 0x7a, 0x7f, 0xcb],       // vmovdqu xmm3, xmm9 (shared semantics)
    &[0x0f, 0xae, 0x5e, 0x24],       // stmxcsr [rsi+0x24]
    &[0xf4],                         // hlt
];

fn mixed_state() -> CpuState {
    let mut cpu = CpuState::new(CODE, STACK);
    cpu.set(Register::Rsi, DATA);
    // Every register and half has a distinct value, with nonzero bits
    // throughout, so losing or aliasing any preserved half is observable.
    cpu.xmm =
        std::array::from_fn(|index| 0x1020_3040_5060_7080_90a0_b0c0_d0e0_f000 + index as u128);
    cpu.ymm_high = std::array::from_fn(|index| {
        0x8192_a3b4_c5d6_e7f8_091a_2b3c_4d5e_6f70 + (index as u128) * 17
    });
    cpu.mxcsr = Mxcsr(INITIAL_MXCSR);
    cpu
}

fn mixed_memory() -> GuestMemory {
    let mut memory = GuestMemory::new();
    let code = MIXED.concat();
    memory
        .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    memory
        .map_region(DATA, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u32(DATA + 0x20, LOADED_MXCSR).unwrap();
    memory.write_u32(DATA + 0x24, 0xdead_beef).unwrap();
    memory
}

fn check_state(actual: &CpuState, expected: &CpuState, stage: &str) {
    assert_eq!(actual.xmm, expected.xmm, "{stage}: XMM");
    assert_eq!(
        actual.ymm_high, expected.ymm_high,
        "{stage}: YMM upper halves"
    );
    assert_eq!(actual.mxcsr, expected.mxcsr, "{stage}: MXCSR");
}

#[test]
fn mixed_simd_state_survives_engine_handoffs_and_native_blocks() {
    let initial = mixed_state();
    let mut expected = initial.clone();
    // Alternate the caller-facing engines after each instruction and reverse
    // the selection on a second run so both engines see each state boundary.
    for first_native in [false, true] {
        let mut memory = mixed_memory();
        let mut cpu = initial.clone();
        let mut dbt = DbtEngine::new(64 * 1024).unwrap();
        expected.clone_from(&initial);
        for (index, _) in MIXED.iter().enumerate() {
            let native = first_native == (index % 2 == 0);
            let result = if native {
                dbt.run(&mut cpu, &mut memory, 1)
            } else {
                Interpreter::new(cpu.clone(), &mut memory, 1).run()
            };
            let exit = if index == MIXED.len() - 1 {
                ExitReason::Halt
            } else {
                ExitReason::StepLimitExceeded
            };
            assert_eq!(result.exit_reason, exit, "step {index}, native={native}");
            assert_eq!(result.instructions_executed, 1);
            match index {
                0 => expected.xmm[3] = initial.xmm[9],
                1 => {
                    expected.xmm[10] = initial.xmm[1];
                    expected.ymm_high[10] = initial.ymm_high[1];
                }
                2 => expected.mxcsr = Mxcsr(LOADED_MXCSR),
                3 => expected.xmm[10] = initial.xmm[9],
                4 => expected.ymm_high[3] = 0,
                _ => {}
            }
            cpu = result.final_state;
            check_state(&cpu, &expected, &format!("step {index}, native={native}"));
            let stored = if index >= 5 {
                LOADED_MXCSR
            } else {
                0xdead_beef
            };
            assert_eq!(memory.read_u32(DATA + 0x24).unwrap(), stored);
        }
    }

    // Also run the entire sequence through the native dispatcher, allowing
    // mixed native/shared-semantics blocks and reusing them on the second run.
    let mut dbt = DbtEngine::new(64 * 1024).unwrap();
    for _ in 0..2 {
        let mut memory = mixed_memory();
        let result = dbt.run(&mut initial.clone(), &mut memory, MIXED.len());
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.instructions_executed, MIXED.len());
        check_state(&result.final_state, &expected, "complete DBT run");
        assert_eq!(memory.read_u32(DATA + 0x24).unwrap(), LOADED_MXCSR);
    }
    assert!(dbt.metrics.dbt_dispatches > 0);
    assert!(dbt.metrics.cache_hits > 0);
    assert!(dbt.metrics.interpreter_fallbacks > 0);
    assert!(dbt.metrics.interpreter_fallbacks < dbt.metrics.instructions_executed);
}

// The main guest creates a worker before initializing its own SIMD state.
// Each thread sets YMM15 and MXCSR, announces readiness, and waits until the
// other thread announces readiness. The two live architectural contexts
// therefore overlap. A legacy XMM15 load then overwrites only the low half;
// each thread stores its own complete YMM15 and MXCSR to a separate buffer.
const MAIN: &[u8] = &[
    0x48, 0x83, 0xec, 0x38, // sub rsp, 0x38
    0x31, 0xc9, // xor ecx, ecx
    0x31, 0xd2, // xor edx, edx
    0x41, 0xb8, 0x00, 0x11, 0x00, 0x00, // mov r8d, 0x1100 (worker entry)
    0x45, 0x31, 0xc9, // xor r9d, r9d
    0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0, // mov qword [rsp+0x20], 0
    0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0, // mov qword [rsp+0x28], 0
    0xb8, 0, 0x20, 0, 0, // mov eax, 0x2000 (CreateThread import slot)
    0xff, 0x10, // call [rax]
    0x48, 0x83, 0xc4, 0x38, // add rsp, 0x38
    0xbe, 0, 0x21, 0, 0, // mov esi, 0x2100
    0xc5, 0x7e, 0x6f, 0x3e, // vmovdqu ymm15, [rsi]
    0x0f, 0xae, 0x56, 0x20, // ldmxcsr [rsi+0x20]
    0xc7, 0x46, 0x24, 1, 0, 0, 0, // mov dword [rsi+0x24], 1
    0x83, 0xbe, 0x24, 1, 0, 0, 1, // cmp dword [rsi+0x124], 1
    0x75, 0xf7, // jne back to cmp
    0xf3, 0x44, 0x0f, 0x6f, 0x7e, 0x30, // movdqu xmm15, [rsi+0x30]
    0xc5, 0x7e, 0x7f, 0x7e, 0x40, // vmovdqu [rsi+0x40], ymm15
    0x0f, 0xae, 0x5e, 0x60, // stmxcsr [rsi+0x60]
    0x83, 0xbe, 0x28, 1, 0, 0, 1, // cmp dword [rsi+0x128], 1 (worker stored)
    0x75, 0xf7, // jne back to cmp
    0xf4, // hlt
];

const WORKER: &[u8] = &[
    0xbe, 0, 0x22, 0, 0, // mov esi, 0x2200
    0xc5, 0x7e, 0x6f, 0x3e, // vmovdqu ymm15, [rsi]
    0x0f, 0xae, 0x56, 0x20, // ldmxcsr [rsi+0x20]
    0xc7, 0x46, 0x24, 1, 0, 0, 0, // mov dword [rsi+0x24], 1
    0x83, 0xbe, 0x24, 0xff, 0xff, 0xff, 1, // cmp dword [rsi-0xdc], 1
    0x75, 0xf7, // jne back to cmp
    0xf3, 0x44, 0x0f, 0x6f, 0x7e, 0x30, // movdqu xmm15, [rsi+0x30]
    0xc5, 0x7e, 0x7f, 0x7e, 0x40, // vmovdqu [rsi+0x40], ymm15
    0x0f, 0xae, 0x5e, 0x60, // stmxcsr [rsi+0x60]
    0xc7, 0x46, 0x28, 1, 0, 0, 0, // mov dword [rsi+0x28], 1
    0x31, 0xc0, // xor eax, eax
    0xc3, // ret
];

struct ThreadOperands {
    base: u64,
    initial: [u8; 32],
    replacement: [u8; 16],
    mxcsr: u32,
}

#[test]
fn scheduled_threads_keep_independent_simd_registers_and_mxcsr() {
    let operands = [
        ThreadOperands {
            base: DATA + 0x100,
            initial: std::array::from_fn(|index| 0x10 + index as u8),
            replacement: std::array::from_fn(|index| 0x80 + index as u8),
            mxcsr: INITIAL_MXCSR,
        },
        ThreadOperands {
            base: DATA + 0x200,
            initial: std::array::from_fn(|index| 0x40 + index as u8),
            replacement: std::array::from_fn(|index| 0xb0 + index as u8),
            mxcsr: LOADED_MXCSR,
        },
    ];
    for quantum in [1, 7, 64] {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(CODE, MAIN.len(), MemoryPermissions::READ_EXECUTE, MAIN)
            .unwrap();
        memory
            .map_region_with_data(
                CODE + 0x100,
                WORKER.len(),
                MemoryPermissions::READ_EXECUTE,
                WORKER,
            )
            .unwrap();
        for (base, len) in [(DATA, 0x1000), (STACK, 0x1000), (TEB, 0x2000)] {
            memory
                .map_region(base, len, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for thread in &operands {
            memory.write_bytes(thread.base, &thread.initial).unwrap();
            memory.write_u32(thread.base + 0x20, thread.mxcsr).unwrap();
            memory
                .write_bytes(thread.base + 0x30, &thread.replacement)
                .unwrap();
        }
        let mut cpu = CpuState::new(CODE, STACK + 0xff8);
        cpu.gs_base = TEB;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        registry
            .bind_slot(
                "kernel32.dll",
                &ImportName::Name("CreateThread".into()),
                DATA,
                &mut memory,
            )
            .unwrap();
        let mut engine = DbtEngine::new(1024 * 1024).unwrap();
        engine.set_import_registry(registry);
        let report = Scheduler::new(state, quantum)
            .run(&mut engine, &mut memory, &cpu, 2048)
            .unwrap();
        assert_eq!(report.outcome, Outcome::Halted, "quantum={quantum}");
        assert_eq!(report.peak_threads, 2);
        assert!(report.turns > 2);
        for thread in &operands {
            assert_eq!(memory.read_u32(thread.base + 0x24).unwrap(), 1);
            let expected = [thread.replacement.as_slice(), &thread.initial[16..]].concat();
            let mut actual = [0; 32];
            memory.read_bytes(thread.base + 0x40, &mut actual).unwrap();
            assert_eq!(
                actual.as_slice(),
                expected.as_slice(),
                "quantum={quantum}, base={:#x}",
                thread.base
            );
            assert_eq!(memory.read_u32(thread.base + 0x60).unwrap(), thread.mxcsr);
        }
        let main = &operands[0];
        assert_eq!(report.main.xmm[15], u128::from_le_bytes(main.replacement));
        assert_eq!(
            report.main.ymm_high[15],
            u128::from_le_bytes(main.initial[16..].try_into().unwrap())
        );
        assert_eq!(report.main.mxcsr, Mxcsr(main.mxcsr));
    }
}
