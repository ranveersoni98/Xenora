// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const ENTRY: u64 = 0x4000;

fn warmed() -> (DbtEngine, GuestMemory) {
    let code = [
        0xb8, 7, 0, 0, 0, // mov eax, 7
        0x48, 0x83, 0xc0, 3,    // add rax, 3
        0xf4, // hlt
    ];
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            ENTRY,
            code.len(),
            MemoryPermissions::READ_WRITE_EXECUTE,
            &code,
        )
        .unwrap();
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    for _ in 0..2 {
        run(&mut engine, &mut memory, 1, 7);
        run(&mut engine, &mut memory, 2, 10);
        run(&mut engine, &mut memory, 128, 10);
    }
    assert_eq!(engine.metrics.blocks_compiled, 3);
    assert_eq!(engine.metrics.cache_hits, 3);
    assert_eq!(engine.metrics.blocks_invalidated, 0);
    (engine, memory)
}

fn run(engine: &mut DbtEngine, memory: &mut GuestMemory, budget: usize, expected: u64) {
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, memory, budget);
    let (exit, offset) = match budget {
        1 => (ExitReason::StepLimitExceeded, 5),
        2 => (ExitReason::StepLimitExceeded, 9),
        _ => (ExitReason::Halt, 10),
    };
    assert_eq!(result.exit_reason, exit);
    assert_eq!(result.instructions_executed, budget.min(3));
    assert_eq!(cpu.rip, ENTRY + offset);
    assert_eq!(cpu.get(Register::Rax), expected);
}

#[test]
fn changing_second_instruction_preserves_first_instruction_translation() {
    let (mut engine, mut memory) = warmed();
    memory.write_bytes(ENTRY + 8, &[5]).unwrap();

    run(&mut engine, &mut memory, 1, 7);
    assert_eq!(engine.metrics.cache_hits, 4);
    assert_eq!(engine.metrics.blocks_invalidated, 0);
    run(&mut engine, &mut memory, 128, 12);
    assert_eq!(engine.metrics.blocks_invalidated, 1);
    run(&mut engine, &mut memory, 2, 12);
    assert_eq!(engine.metrics.blocks_invalidated, 2);
    assert_eq!(engine.metrics.blocks_compiled, 5);
}

#[test]
fn changing_shared_immediate_recompiles_each_variant_once_then_reuses_it() {
    let (mut engine, mut memory) = warmed();
    memory.write_bytes(ENTRY + 1, &[11]).unwrap();

    for _ in 0..2 {
        run(&mut engine, &mut memory, 2, 14);
        run(&mut engine, &mut memory, 1, 11);
        run(&mut engine, &mut memory, 128, 14);
        assert_eq!(engine.metrics.blocks_invalidated, 3);
        assert_eq!(engine.metrics.blocks_compiled, 6);
    }
    assert_eq!(engine.metrics.cache_hits, 6);
}
