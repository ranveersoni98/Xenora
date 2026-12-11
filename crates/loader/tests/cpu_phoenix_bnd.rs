// SPDX-License-Identifier: GPL-3.0-or-later
//! Authored branch fixtures for a guest with MPX unavailable.
use xenora_loader::cpu::{CpuState, ExitReason, Interpreter};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::x86_decode::decode;

const ENTRY: u64 = 0x1000;
const STACK: u64 = 0x3000;
fn one(code: &[u8]) -> xenora_loader::x86_decode::Insn {
    decode(ENTRY, |at| {
        code.get((at - ENTRY) as usize).copied().ok_or(())
    })
    .unwrap()
}

#[test]
fn bnd_near_control_transfers_keep_length_and_target() {
    for plain in [
        &[0x75, 0x12][..],
        &[0x74, 0xfe],
        &[0x0f, 0x85, 0x12, 0, 0, 0],
        &[0xe8, 0x12, 0, 0, 0],
        &[0xe9, 0x12, 0, 0, 0],
    ] {
        let a = one(plain);
        let mut prefixed = vec![0xf2];
        prefixed.extend_from_slice(plain);
        let b = one(&prefixed);
        assert_eq!(a.op, b.op);
        assert_eq!(a.condition, b.condition);
        assert_eq!(b.len, a.len + 1);
        assert_eq!(b.imm, a.imm.wrapping_add(1));
        assert!(!b.rep && !b.repne);
    }
    for plain in [&[0xc3][..], &[0xff, 0xd0], &[0xff, 0xe0]] {
        let a = one(plain);
        let mut prefixed = vec![0xf2];
        prefixed.extend_from_slice(plain);
        let b = one(&prefixed);
        assert_eq!(a.op, b.op);
        assert_eq!(b.len, a.len + 1);
        assert!(!b.rep && !b.repne);
    }
}

#[test]
fn other_f2_rules_are_not_relaxed() {
    for code in [
        &[0xf2, 0x90][..],
        &[0xf2, 0xa4],
        &[0xf2, 0xff, 0xc0],
        &[0xf2, 0xff, 0xf0],
        &[0xf3, 0xf2, 0x75, 0x00],
    ] {
        assert!(
            decode(ENTRY, |at| code
                .get((at - ENTRY) as usize)
                .copied()
                .ok_or(()))
            .is_err()
        );
    }
    assert!(one(&[0xf2, 0xae]).repne);
    assert_eq!(one(&[0xf2, 0x0f, 0x10, 0xc0]).len, 4);
}

#[test]
fn bnd_branch_and_return_execute_in_both_engines() {
    // test eax,eax; bnd jne taken; mov eax,11; hlt;
    // taken: bnd call helper; hlt; helper: mov eax,22; bnd ret.
    let code = [
        0x85, 0xc0, 0xf2, 0x75, 0x06, 0xb8, 11, 0, 0, 0, 0xf4, 0xf2, 0xe8, 1, 0, 0, 0, 0xf4, 0xb8,
        22, 0, 0, 0, 0xf2, 0xc3,
    ];
    for (initial, wanted) in [(0, 11), (1, 22)] {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(ENTRY, 0);
        cpu.gpr[0] = initial;
        cpu.gpr[4] = STACK + 0x800;
        let mut interpreted = memory.clone();
        let result = Interpreter::new(cpu.clone(), &mut interpreted, 64).run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.final_state.gpr[0], wanted);
        assert_eq!(result.final_state.gpr[4], STACK + 0x800);
        let mut dbt = DbtEngine::new(64 * 1024).unwrap();
        let translated = dbt.run(&mut cpu, &mut memory, 64);
        assert_eq!(translated.exit_reason, ExitReason::Halt);
        assert_eq!(translated.final_state, result.final_state);
        assert_eq!(
            translated.instructions_executed,
            result.instructions_executed
        );
    }
}
