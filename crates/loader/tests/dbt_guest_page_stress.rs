// SPDX-License-Identifier: GPL-3.0-or-later

//! Original constant-returning guest code spanning 4 KiB guest-page and
//! 16 KiB mapping boundaries.
//! The checked host memory model supports executable synthetic mappings;
//! guest virtual-memory services currently support only non-executable pages.

mod support;

use support::{Guest, SCRATCH};
use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions as P};

const PAGE: usize = 4096;
const A: u64 = 0x4000_0000;
const RETURN: u64 = A + 5;
const HALT: u64 = A + 18;
const STACK: u64 = A + 0x1_0000;
const STACK_TOP: u64 = STACK + PAGE as u64;
const OUTPUT: u64 = STACK;
const PASSES: usize = 8;
const BUDGET: usize = 128;
const UPDATES: u16 = 64;

fn expected_value(middle: u16) -> u64 {
    0x2900_00a5 | (u64::from(middle) << 8)
}

fn mapped_program<const MAPPING_BYTES: usize>(middle: u16, second_permissions: P) -> GuestMemory {
    let second_address = A + MAPPING_BYTES as u64;
    let helper = second_address - 2;
    let mut first = [0; MAPPING_BYTES];
    let mut second = [0; MAPPING_BYTES];

    // A: call B; record each returned value; decrement loop counter; jnz A; hlt
    first[0] = 0xe8;
    first[1..5].copy_from_slice(&((helper - RETURN) as i32).to_le_bytes());
    first[5..19].copy_from_slice(&[
        0x48, 0x89, 0x02, // mov [rdx], rax
        0x48, 0x83, 0xc2, 0x08, // add rdx, 8
        0x48, 0x83, 0xe9, 0x01, // sub rcx, 1
        0x75, 0xee, // jnz A (relative to A + 18)
        0xf4, // hlt
    ]);
    // B: mov eax, 0x29XXXXa5. The first two bytes are on page one.
    first[MAPPING_BYTES - 2..].copy_from_slice(&[0xb8, 0xa5]);
    second[..2].copy_from_slice(&middle.to_le_bytes());
    second[2] = 0x29;
    second[3] = 0xc3; // ret

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(A, MAPPING_BYTES, P::READ_EXECUTE, &first)
        .unwrap();
    memory
        .map_region_with_data(second_address, MAPPING_BYTES, second_permissions, &second)
        .unwrap();
    memory.map_region(STACK, PAGE, P::READ_WRITE).unwrap();
    memory
}

fn run_program(engine: &mut DbtEngine, memory: &mut GuestMemory, middle: u16) {
    let mut cpu = CpuState::new(A, STACK_TOP);
    cpu.set(Register::Rcx, PASSES as u64);
    cpu.set(Register::Rdx, OUTPUT);
    memory.write_bytes(OUTPUT, &[0xcc; PASSES * 8]).unwrap();
    let result = engine.run(&mut cpu, memory, BUDGET);
    // Per pass: CALL, MOV, RET, MOV store, ADD, SUB, JNZ. One final HLT.
    assert_eq!(result.exit_reason, ExitReason::Halt, "middle={middle:#06x}");
    assert_eq!(result.instructions_executed, 7 * PASSES + 1);
    assert_eq!(cpu.rip, HALT + 1);
    assert_eq!(cpu.get(Register::Rax), expected_value(middle));
    assert_eq!(cpu.get(Register::Rcx), 0);
    assert_eq!(cpu.get(Register::Rsp), STACK_TOP);
    assert_eq!(cpu.get(Register::Rdx), OUTPUT + 8 * PASSES as u64);
    // A transient stale return cannot be hidden by a later correct pass.
    for pass in 0..PASSES {
        assert_eq!(
            memory.read_u64(OUTPUT + 8 * pass as u64),
            Ok(expected_value(middle)),
            "middle={middle:#06x}, pass={pass}"
        );
    }
}

fn stress_mapping_boundary<const MAPPING_BYTES: usize>() {
    let second_address = A + MAPPING_BYTES as u64;
    let helper = second_address - 2;
    for (linking, native) in [(false, false), (true, false), (true, true)] {
        // Changes occur through checked host writes between bounded runs.
        // Guest executable permissions apply to synthetic guest bytes.
        let mut memory = mapped_program::<MAPPING_BYTES>(0x1000, P::READ_WRITE_EXECUTE);
        let mut engine = if native {
            DbtEngine::new_with_native_branch_publication(1024 * 1024).unwrap()
        } else {
            DbtEngine::new(1024 * 1024).unwrap()
        };
        engine.set_block_linking(linking);
        run_program(&mut engine, &mut memory, 0x1000);
        // CALL, MOV/RET, store/counter/JNZ and HLT each form one full block.
        assert_eq!(engine.metrics.blocks_compiled, 4);
        assert_eq!(engine.metrics.blocks_invalidated, 0);
        if native {
            assert_eq!(engine.native_branch_publications(), 3);
        } else {
            assert_eq!(engine.native_branch_publications(), 0);
        }

        for update in 1..=UPDATES {
            let middle = 0x1000 ^ (update * 0x0101);
            let compiled = engine.metrics.blocks_compiled;
            let invalidated = engine.metrics.blocks_invalidated;
            let retired = engine.link_metrics.targets_retired;
            let hits = engine.metrics.cache_hits;
            let followed = engine.link_metrics.links_followed;
            let published = engine.native_branch_publications();

            // Change only two of the immediate's four bytes, on page two.
            memory
                .write_bytes(second_address, &middle.to_le_bytes())
                .unwrap();
            run_program(&mut engine, &mut memory, middle);

            // Only B intersects page two. The three main-loop blocks on
            // page one remain reusable, even with page-based invalidation.
            assert_eq!(engine.metrics.blocks_compiled - compiled, 1);
            assert_eq!(engine.metrics.blocks_invalidated - invalidated, 1);
            assert_eq!(engine.link_metrics.targets_retired - retired, 1);
            assert!(engine.metrics.cache_hits > hits);
            if linking {
                assert!(engine.link_metrics.links_followed > followed);
            } else {
                assert_eq!(engine.link_metrics.links_followed, followed);
            }
            if native {
                // The already published CALL site must reach the replacement
                // translation of B after the old target has been retired.
                assert_eq!(engine.native_branch_publications() - published, 1);
            } else {
                assert_eq!(engine.native_branch_publications(), 0);
            }
        }

        // The same engine can run host-supplied replacement address spaces.
        // This exercises their execute permissions and address reuse without
        // claiming executable VirtualAlloc/VirtualProtect guest support.
        let middle = 0x1000 ^ (UPDATES * 0x0101);
        let mut non_executable = mapped_program::<MAPPING_BYTES>(middle, P::READ_WRITE);
        let mut cpu = CpuState::new(A, STACK_TOP);
        cpu.set(Register::Rcx, PASSES as u64);
        cpu.set(Register::Rdx, OUTPUT);
        non_executable
            .write_bytes(OUTPUT, &[0xcc; PASSES * 8])
            .unwrap();
        let result = engine.run(&mut cpu, &mut non_executable, BUDGET);
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: second_address,
                required: "execute",
            })
        );
        assert_eq!(result.instructions_executed, 1);
        assert_eq!(cpu.rip, helper);
        assert_eq!(cpu.get(Register::Rcx), PASSES as u64);
        assert_eq!(cpu.get(Register::Rsp), STACK_TOP - 8);
        assert_eq!(cpu.get(Register::Rdx), OUTPUT);
        assert_eq!(non_executable.read_u64(STACK_TOP - 8), Ok(RETURN));
        for pass in 0..PASSES {
            assert_eq!(
                non_executable.read_u64(OUTPUT + 8 * pass as u64),
                Ok(0xcccc_cccc_cccc_cccc)
            );
        }

        // Restore equivalent executable bytes, then use different bytes at
        // the very same guest addresses in a subsequent memory instance.
        let mut restored = mapped_program::<MAPPING_BYTES>(middle, P::READ_EXECUTE);
        run_program(&mut engine, &mut restored, middle);
        let mut replacement = mapped_program::<MAPPING_BYTES>(0xfedc, P::READ_EXECUTE);
        run_program(&mut engine, &mut replacement, 0xfedc);
    }
}

#[test]
fn partial_writes_to_an_instruction_spanning_guest_pages() {
    stress_mapping_boundary::<4096>();
}

#[test]
fn partial_writes_at_a_16_kib_mapping_boundary() {
    // This is also a guest 4 KiB page boundary. It does not change the guest
    // page size or assume the host page size from the guest mapping length.
    stress_mapping_boundary::<16384>();
}

#[test]
fn guest_virtual_allocation_lifecycle_supports_non_executable_pages() {
    const IMPORTS: &[(&str, &str)] = &[
        ("kernel32.dll", "VirtualAlloc"),
        ("kernel32.dll", "VirtualProtect"),
        ("kernel32.dll", "VirtualFree"),
        ("kernel32.dll", "GetLastError"),
    ];
    const COMMIT_RESERVE: u64 = 0x3000;
    const READ_ONLY: u64 = 0x02;
    const READ_WRITE: u64 = 0x04;
    const EXECUTE_READ: u64 = 0x20;
    const RELEASE: u64 = 0x8000;

    let mut guest = Guest::new(IMPORTS, &[]);
    let size = 2 * PAGE as u64;

    assert_eq!(
        guest.call("VirtualAlloc", &[0, size, COMMIT_RESERVE, EXECUTE_READ]),
        0
    );
    assert_eq!(guest.error(), 87); // ERROR_INVALID_PARAMETER

    let base = guest.call("VirtualAlloc", &[0, size, COMMIT_RESERVE, READ_WRITE]);
    assert_ne!(base, 0);
    let second = base + PAGE as u64;
    guest.memory.write_u16(base, 0x2468).unwrap();
    guest.memory.write_u16(second, 0x1234).unwrap();
    assert_eq!(
        guest.call(
            "VirtualProtect",
            &[second, PAGE as u64, EXECUTE_READ, SCRATCH]
        ),
        0
    );
    assert_eq!(guest.error(), 50); // ERROR_NOT_SUPPORTED
    assert_eq!(guest.memory.read_u16(second), Ok(0x1234));
    guest.memory.write_u16(second, 0xabcd).unwrap();

    assert_eq!(
        guest.call("VirtualProtect", &[second, PAGE as u64, READ_ONLY, SCRATCH]),
        1
    );
    assert_eq!(guest.u32_at(SCRATCH), READ_WRITE as u32);
    assert_eq!(
        guest.memory.write_u16(second, 0),
        Err(MemoryError::PermissionViolation {
            address: second,
            required: "write",
        })
    );
    assert_eq!(guest.memory.read_u16(second), Ok(0xabcd));
    assert_eq!(guest.memory.read_u16(base), Ok(0x2468));
    guest.memory.write_u16(base, 0x1357).unwrap();

    assert_eq!(guest.call("VirtualFree", &[base, 0, RELEASE]), 1);
    assert_eq!(
        guest.memory.read_u16(base),
        Err(MemoryError::UnmappedAddress(base))
    );
    assert_eq!(
        guest.memory.read_u16(second),
        Err(MemoryError::UnmappedAddress(second))
    );
    assert_eq!(
        guest.call("VirtualAlloc", &[base, size, COMMIT_RESERVE, READ_WRITE]),
        base
    );
    assert_eq!(guest.memory.read_u16(base), Ok(0));
    assert_eq!(guest.memory.read_u16(second), Ok(0));
    guest.memory.write_u16(second, 0x5678).unwrap();
    assert_eq!(guest.memory.read_u16(second), Ok(0x5678));
    assert_eq!(guest.call("VirtualFree", &[base, 0, RELEASE]), 1);
}
