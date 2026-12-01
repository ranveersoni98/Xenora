// SPDX-License-Identifier: GPL-3.0-or-later

//! Native host threads contend over one checked guest address space, running
//! original x86-64 instructions through the existing interpreter. Expected
//! outcomes derive from the Intel SDM Vol. 2 instructions XADD, CMPXCHG, XCHG,
//! LOCK and MFENCE, and from the stronger single-order contract of this boundary.

use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use xenora_loader::{CpuState, ExitReason, GuestMemory, Interpreter, MemoryError};
use xenora_loader::{MemoryPermissions, Register};

// The production loader module and DBT dispatch are owned by other issues.
#[path = "../src/parallel/shared_memory.rs"]
mod shared_memory;
use shared_memory::{SharedGuestMemory, SharedMemoryError};

const CODE: u64 = 0x1000;
const DATA: u64 = 0x4000;
const PAGE: usize = 4096;
const WORKERS: usize = 4;
const ROUNDS: usize = 100;

fn image(code: &[u8]) -> SharedGuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region(DATA, PAGE, MemoryPermissions::READ_WRITE)
        .unwrap();
    SharedGuestMemory::new(memory)
}

fn read_u32(memory: &SharedGuestMemory, address: u64) -> u32 {
    let mut bytes = [0; 4];
    memory.read_bytes(address, &mut bytes).unwrap();
    u32::from_le_bytes(bytes)
}

fn write_u32(memory: &SharedGuestMemory, address: u64, value: u32) {
    memory.write_bytes(address, &value.to_le_bytes()).unwrap();
}

fn worker_cpu() -> CpuState {
    let mut cpu = CpuState::new(CODE, 0);
    cpu.set(Register::Rsi, DATA);
    cpu
}

fn step(memory: &SharedGuestMemory, cpu: &mut CpuState) {
    assert_eq!(memory.step(cpu), Ok(None));
}

// Each contended group owns its complete address space. Successful runs join
// every native worker. A wedged group fails the test after a wall-clock bound;
// its isolated threads may persist until the harness process exits.
fn run_bounded(test: impl FnOnce() + Send + 'static) {
    const LIMIT: Duration = Duration::from_secs(30);
    let (done, result) = mpsc::channel();
    let supervisor = thread::spawn(move || {
        test();
        let _ = done.send(());
    });
    match result.recv_timeout(LIMIT) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = supervisor.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("native worker group did not finish within {LIMIT:?}")
        }
    }
}

fn contend<R: Send>(
    memory: SharedGuestMemory,
    operation: impl Fn(&SharedGuestMemory, usize) -> R + Sync,
) -> (SharedGuestMemory, Vec<R>) {
    let start = Barrier::new(WORKERS);
    let results = thread::scope(|scope| {
        let handles: Vec<_> = (0..WORKERS)
            .map(|id| {
                let operation = &operation;
                let memory = &memory;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    operation(memory, id)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    (memory, results)
}

#[test]
fn locked_xadd_returns_each_old_value_once() {
    run_bounded(|| {
        let (memory, results) = contend(image(&[0xF0, 0x0F, 0xC1, 0x0E]), |memory, _| {
            // lock xadd dword [rsi], ecx: increments memory and returns the old word.
            let mut cpu = worker_cpu();
            (0..ROUNDS)
                .map(|_| {
                    cpu.rip = CODE;
                    cpu.set(Register::Rcx, 1);
                    step(memory, &mut cpu);
                    assert_eq!(cpu.rip, CODE + 4);
                    cpu.get(Register::Rcx)
                })
                .collect::<Vec<_>>()
        });
        let total = (WORKERS * ROUNDS) as u32;
        let mut seen: Vec<_> = results.into_iter().flatten().collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..u64::from(total)).collect::<Vec<_>>());
        assert_eq!(read_u32(&memory, DATA), total);
    });
}

#[test]
fn locked_cmpxchg_has_exactly_one_winner() {
    run_bounded(|| {
        let (memory, results) = contend(image(&[0xF0, 0x0F, 0xB1, 0x0E]), |memory, id| {
            // lock cmpxchg dword [rsi], ecx, with EAX initially 0 for everyone.
            let mut cpu = worker_cpu();
            cpu.set(Register::Rcx, (id + 1) as u64);
            step(memory, &mut cpu);
            assert_eq!(cpu.rip, CODE + 4);
            (cpu.flags.zf, cpu.get(Register::Rax))
        });
        let winner = read_u32(&memory, DATA) as usize;
        assert!((1..=WORKERS).contains(&winner));
        for (id, (matched, old)) in results.into_iter().enumerate() {
            assert_eq!(matched, id + 1 == winner);
            assert_eq!(old, if matched { 0 } else { winner as u64 });
        }
    });
}

#[test]
fn memory_xchg_is_atomic_even_without_a_lock_prefix() {
    run_bounded(|| {
        let (memory, results) = contend(image(&[0x87, 0x0E]), |memory, id| {
            // xchg dword [rsi], ecx: every exchange writes a distinct value.
            let mut cpu = worker_cpu();
            (0..ROUNDS)
                .map(|round| {
                    cpu.rip = CODE;
                    cpu.set(Register::Rcx, (id * ROUNDS + round + 1) as u64);
                    step(memory, &mut cpu);
                    assert_eq!(cpu.rip, CODE + 2);
                    cpu.get(Register::Rcx)
                })
                .collect::<Vec<_>>()
        });
        // The exchanges plus the final cell must contain the initial zero and
        // each value exactly once, regardless of the legal linearization order.
        let mut seen: Vec<_> = results.into_iter().flatten().collect();
        seen.push(u64::from(read_u32(&memory, DATA)));
        seen.sort_unstable();
        assert_eq!(seen, (0..=(WORKERS * ROUNDS) as u64).collect::<Vec<_>>());
    });
}

#[test]
fn locked_add_does_not_lose_any_updates() {
    run_bounded(|| {
        let (memory, _) = contend(image(&[0xF0, 0x83, 0x06, 0x01]), |memory, _| {
            // lock add dword [rsi], 1
            let mut cpu = worker_cpu();
            for _ in 0..ROUNDS {
                cpu.rip = CODE;
                step(memory, &mut cpu);
                assert_eq!(cpu.rip, CODE + 4);
            }
        });
        assert_eq!(read_u32(&memory, DATA), (WORKERS * ROUNDS) as u32);
    });
}

#[test]
fn store_before_load_respects_shared_order_with_guest_or_host_fence() {
    run_bounded(|| {
        let memory = Arc::new(image(&[
            0x89, 0x0E, // mov [rsi], ecx
            0x0F, 0xAE, 0xF0, // mfence
            0x8B, 0x07, // mov eax, [rdi]
        ]));
        // Store-buffering litmus: A writes x then reads y, B writes y then reads x.
        // The shared ordering contract forbids both loads seeing the original zero
        // even without a fence. This exercises both fence paths within that contract;
        // it cannot independently measure either fence's ordering effect.
        for guest_barrier in [true, false] {
            for _ in 0..ROUNDS {
                write_u32(&memory, DATA, 0);
                write_u32(&memory, DATA + 4, 0);
                let start = Arc::new(Barrier::new(2));
                let workers: Vec<_> = (0..2)
                    .map(|id| {
                        let memory = Arc::clone(&memory);
                        let start = Arc::clone(&start);
                        thread::spawn(move || {
                            start.wait();
                            let own = DATA + id * 4;
                            let other = DATA + (1 - id) * 4;
                            if guest_barrier {
                                let mut cpu = worker_cpu();
                                cpu.set(Register::Rsi, own);
                                cpu.set(Register::Rdi, other);
                                cpu.set(Register::Rcx, 1);
                                step(&memory, &mut cpu);
                                step(&memory, &mut cpu);
                                step(&memory, &mut cpu);
                                assert_eq!(cpu.rip, CODE + 7);
                                cpu.get(Register::Rax)
                            } else {
                                write_u32(&memory, own, 1);
                                memory.fence().unwrap();
                                u64::from(read_u32(&memory, other))
                            }
                        })
                    })
                    .collect();
                let reads: Vec<_> = workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .collect();
                assert!(matches!(reads.as_slice(), [0, 1] | [1, 0] | [1, 1]));
            }
        }
    });
}

#[test]
fn execute_only_mapping_allows_fetch_and_step_but_denies_read() {
    let mut memory = GuestMemory::new();
    let execute_only = MemoryPermissions {
        read: false,
        write: false,
        execute: true,
    };
    memory
        .map_region_with_data(CODE, 1, execute_only, &[0x90])
        .unwrap(); // NOP
    let memory = SharedGuestMemory::new(memory);
    assert_eq!(memory.fetch_instruction_byte(CODE), Ok(0x90));
    let mut bytes = [0xAA];
    assert_eq!(
        memory.read_bytes(CODE, &mut bytes),
        Err(SharedMemoryError::Memory(
            MemoryError::PermissionViolation {
                address: CODE,
                required: "read"
            }
        ))
    );
    assert_eq!(bytes, [0xAA]);
    let mut cpu = worker_cpu();
    step(&memory, &mut cpu);
    assert_eq!(cpu.rip, CODE + 1);
}

#[test]
fn checked_access_and_failed_atomic_preserve_guest_bytes() {
    let mut memory = GuestMemory::new();
    let code = [0xF0, 0x0F, 0xC1, 0x0E]; // lock xadd dword [rsi], ecx
    memory
        .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    memory
        .map_region(DATA, PAGE, MemoryPermissions::READ_WRITE)
        .unwrap();
    let end = DATA + PAGE as u64;
    memory
        .map_region(end, PAGE, MemoryPermissions::READ_ONLY)
        .unwrap();
    let memory = SharedGuestMemory::new(memory);
    assert_eq!(memory.fetch_instruction_byte(CODE), Ok(0xF0));
    assert_eq!(
        memory.fetch_instruction_byte(DATA),
        Err(SharedMemoryError::Memory(
            MemoryError::PermissionViolation {
                address: DATA,
                required: "execute"
            }
        ))
    );
    let mut destination = [0xC3; 4];
    assert_eq!(
        memory.read_bytes(end + PAGE as u64 - 2, &mut destination),
        Err(SharedMemoryError::Memory(MemoryError::UnmappedAddress(
            end + PAGE as u64
        )))
    );
    assert_eq!(destination, [0xC3; 4]);
    assert_eq!(
        memory.write_bytes(u64::MAX - 1, &[1, 2, 3, 4]),
        Err(SharedMemoryError::Memory(MemoryError::Overflow))
    );
    let address = end - 2;
    memory.write_bytes(address, &[0x12, 0x34]).unwrap();
    let expected = MemoryError::PermissionViolation {
        address: end,
        required: "write",
    };
    assert_eq!(
        memory.write_bytes(address, &[1, 2, 3, 4]),
        Err(SharedMemoryError::Memory(expected))
    );
    let mut cpu = worker_cpu();
    cpu.set(Register::Rsi, address);
    cpu.set(Register::Rcx, 1);
    let before = cpu.clone();
    assert_eq!(
        memory.step(&mut cpu),
        Err(SharedMemoryError::Execution(ExitReason::MemoryFault(
            expected
        )))
    );
    assert_eq!(cpu, before);
    assert_eq!(read_u32(&memory, address), 0x3412);
    assert_eq!(memory.fetch_instruction_byte(CODE), Ok(0xF0));
}
