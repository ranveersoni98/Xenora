// SPDX-License-Identifier: GPL-3.0-or-later

//! Differential and property tests for the loader's shared guest-memory path
//! against `xenora-ref`'s independent x86-TSO model.
//!
//! The loader's `GuestWord` and `SharedMemory` types are crate-private on this
//! branch. The shared boundary is therefore driven exactly as the loader's own
//! `parallel_shared_memory` integration test drives it: the production
//! `parallel/shared_memory.rs` module is source-included (never copied), and
//! the test uses its public `SharedGuestMemory` handle plus the public
//! `GuestMemory`, `CpuState`, `Interpreter` and `Register` API. Locked 32- and
//! 64-bit guest atomics run through `SharedGuestMemory::step`, so the real
//! checked address space and instruction engine execute them.
//!
//! The reference model in `xenora_ref::memory_model` is a separate
//! operational x86-TSO machine (FIFO store buffers, non-deterministic store
//! propagation, fences, locked read-modify-writes). It shares no code with the
//! loader. Each loader observation must be one the model permits.

use std::collections::BTreeSet;
use std::sync::Barrier;

use xenora_loader::{
    CpuState, ExitReason, GuestMemory, Interpreter, MemoryError, MemoryPermissions, Register,
};
use xenora_ref::memory_model::{
    DenseRegion, Operation, Outcome, Program, WordWidth, allowed_outcomes, store_buffering_at,
};

// The production shared-memory boundary, compiled from its own source.
#[path = "../../../crates/loader/src/parallel/shared_memory.rs"]
mod shared_memory;
use shared_memory::SharedGuestMemory;

const CODE: u64 = 0x1000;
const DATA: u64 = 0x4000;
const PAGE: usize = 4096;
const STATE_LIMIT: usize = 2_000_000;

fn data_image() -> SharedGuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region(DATA, PAGE, MemoryPermissions::READ_WRITE)
        .unwrap();
    SharedGuestMemory::new(memory)
}

fn atomic_image(code: &[u8]) -> SharedGuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region(DATA, PAGE, MemoryPermissions::READ_WRITE)
        .unwrap();
    SharedGuestMemory::new(memory)
}

fn write_word(memory: &SharedGuestMemory, address: u64, width: WordWidth, value: u64) {
    match width {
        WordWidth::W32 => memory
            .write_bytes(address, &(value as u32).to_le_bytes())
            .unwrap(),
        WordWidth::W64 => memory.write_bytes(address, &value.to_le_bytes()).unwrap(),
    }
}

fn read_word(memory: &SharedGuestMemory, address: u64, width: WordWidth) -> u64 {
    match width {
        WordWidth::W32 => {
            let mut bytes = [0; 4];
            memory.read_bytes(address, &mut bytes).unwrap();
            u64::from(u32::from_le_bytes(bytes))
        }
        WordWidth::W64 => {
            let mut bytes = [0; 8];
            memory.read_bytes(address, &mut bytes).unwrap();
            u64::from_le_bytes(bytes)
        }
    }
}

/// The smallest dense region covering every access in `program`.
fn reference_region(program: &Program) -> DenseRegion {
    let mut end = DATA;
    for operation in program.threads().iter().flatten() {
        if let Some((address, width)) = operation.memory_access() {
            end = end.max(address + width.bytes());
        }
    }
    DenseRegion::zeroed(DATA, (end - DATA) as usize)
}

fn reference_outcomes(program: &Program) -> BTreeSet<Outcome> {
    allowed_outcomes(program, &reference_region(program), STATE_LIMIT)
        .expect("generated programs stay inside the state budget")
}

/// Run a plain store/load/fence program through the loader's shared boundary.
fn run_program(program: &Program, iterations: usize) -> Vec<Outcome> {
    let memory = data_image();
    let threads = program.threads().len();
    let mut outcomes = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        memory.write_bytes(DATA, &[0; PAGE]).unwrap();
        let barrier = Barrier::new(threads);
        let observed = std::thread::scope(|scope| {
            let handles: Vec<_> = program
                .threads()
                .iter()
                .map(|operations| {
                    let memory = &memory;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let mut observed = Vec::new();
                        for operation in operations {
                            match *operation {
                                Operation::Store {
                                    address,
                                    width,
                                    value,
                                } => write_word(memory, address, width, value),
                                Operation::Load { address, width } => {
                                    observed.push(read_word(memory, address, width));
                                }
                                Operation::Fence => memory.fence().unwrap(),
                                Operation::AtomicAdd { .. }
                                | Operation::AtomicCompareExchange { .. } => {
                                    panic!("plain runner drives no locked operations")
                                }
                            }
                        }
                        observed
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        outcomes.push(Outcome::new(observed));
    }
    outcomes
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

fn generated_program(rng: &mut Rng) -> Program {
    loop {
        let width = if rng.below(2) == 0 {
            WordWidth::W32
        } else {
            WordWidth::W64
        };
        let word = width.bytes();
        let addresses = [DATA, DATA + word, DATA + 2 * word];
        let mut program = Program::new();
        for _ in 0..2 {
            let mut operations = Vec::new();
            for _ in 0..4 {
                let address = addresses[rng.below(addresses.len() as u64) as usize];
                match rng.below(10) {
                    0..=3 => operations.push(Operation::store(address, width, rng.below(3))),
                    4..=7 => operations.push(Operation::load(address, width)),
                    _ => operations.push(Operation::Fence),
                }
            }
            program.add_thread(operations);
        }
        if program
            .threads()
            .iter()
            .flatten()
            .any(|operation| matches!(operation, Operation::Load { .. }))
        {
            return program;
        }
    }
}

#[test]
fn generated_programs_agree_with_the_tso_model() {
    let mut rng = Rng::new(0x5eed_1010_1090);
    let mut multi_outcome = 0;
    let mut observations = 0;
    for _ in 0..16 {
        let program = generated_program(&mut rng);
        let allowed = reference_outcomes(&program);
        if allowed.len() > 1 {
            multi_outcome += 1;
        }
        for outcome in run_program(&program, 32) {
            assert!(
                allowed.contains(&outcome),
                "loader observed {outcome:?}, which the TSO model does not allow: {allowed:?}"
            );
            observations += 1;
        }
    }
    assert_eq!(observations, 16 * 32);
    assert!(
        multi_outcome >= 8,
        "only {multi_outcome} generated programs had more than one legal outcome"
    );
}

#[test]
fn store_buffering_never_observes_both_loads_zero() {
    let both_zero = Outcome::new(vec![vec![0], vec![0]]);
    for width in [WordWidth::W32, WordWidth::W64] {
        // Under x86-TSO the fenced shape forbids both loads reading zero; the
        // unfenced shape permits it, so the model is not trivially strong.
        let fenced = store_buffering_at(DATA, width, true);
        let allowed = reference_outcomes(&fenced);
        assert!(
            !allowed.contains(&both_zero),
            "{width:?}: the TSO model must forbid both loads reading zero"
        );
        let unfenced = store_buffering_at(DATA, width, false);
        assert!(
            reference_outcomes(&unfenced).contains(&both_zero),
            "{width:?}: unfenced TSO store buffering permits both loads reading zero"
        );

        for outcome in run_program(&fenced, 256) {
            assert_ne!(
                outcome.threads(),
                &[vec![0], vec![0]],
                "{width:?}: loader saw a StoreLoad reordering past the fence"
            );
            assert!(allowed.contains(&outcome), "{width:?}: {outcome:?}");
        }
        // The loader's shared boundary serializes accesses, so it is stronger
        // than TSO: even the unfenced litmus never shows both zero here.
        for outcome in run_program(&unfenced, 256) {
            assert_ne!(
                outcome.threads(),
                &[vec![0], vec![0]],
                "{width:?}: loader shared accesses were not serialized"
            );
        }
    }
}

/// Run one locked `xadd` per thread through the loader's shared `step` path and
/// return each thread's previous word. The final word must equal the thread
/// count.
fn run_locked_xadd(width: WordWidth) -> Vec<Outcome> {
    // lock xadd [rsi], ecx / lock xadd [rsi], rcx
    let code: &[u8] = match width {
        WordWidth::W32 => &[0xF0, 0x0F, 0xC1, 0x0E],
        WordWidth::W64 => &[0xF0, 0x48, 0x0F, 0xC1, 0x0E],
    };
    let memory = atomic_image(code);
    let mut outcomes = Vec::new();
    for _ in 0..256 {
        memory.write_bytes(DATA, &[0; PAGE]).unwrap();
        let barrier = Barrier::new(2);
        let observed = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let memory = &memory;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let mut cpu = CpuState::new(CODE, 0);
                        cpu.set(Register::Rsi, DATA);
                        cpu.set(Register::Rcx, 1);
                        barrier.wait();
                        assert_eq!(memory.step(&mut cpu), Ok(None::<ExitReason>));
                        assert_eq!(cpu.rip, CODE + code.len() as u64);
                        cpu.get(Register::Rcx)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(read_word(&memory, DATA, width), 2);
        outcomes.push(Outcome::new(
            observed.into_iter().map(|old| vec![old]).collect(),
        ));
    }
    outcomes
}

#[test]
fn locked_xadd_matches_the_atomic_reference() {
    for width in [WordWidth::W32, WordWidth::W64] {
        let mut program = Program::new();
        for _ in 0..2 {
            program.add_thread([Operation::AtomicAdd {
                address: DATA,
                width,
                value: 1,
            }]);
        }
        let allowed = reference_outcomes(&program);
        assert_eq!(
            allowed,
            BTreeSet::from([
                Outcome::new(vec![vec![0], vec![1]]),
                Outcome::new(vec![vec![1], vec![0]]),
            ]),
            "{width:?}"
        );
        for outcome in run_locked_xadd(width) {
            assert!(
                allowed.contains(&outcome),
                "{width:?}: locked xadd observed {outcome:?}"
            );
        }
    }
}
