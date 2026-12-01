// SPDX-License-Identifier: GPL-3.0-or-later

//! Direct-invocation checks for the statically linked winpthreads services
//! (#1468 shape): keys, thread values, and the default-mutex contract.
//!
//! The error numbers and ownership rules come from the winpthreads sources
//! and IEEE Std 1003.1 pthreads: EAGAIN at the key bound, EINVAL for an
//! unknown key, EDEADLK for a default mutex locked twice by its owner,
//! EPERM for a foreign unlock, EBUSY for destroying a locked mutex.

use std::sync::Arc;

use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::Win64Args;
use xenora_loader::memory::GuestMemory;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const PTHREAD: &str = "libwinpthread-1.dll";
const TEB_A: u64 = 0x7000;
const TEB_B: u64 = 0x7100;
const EINVAL: u64 = 22;
const EPERM: u64 = 1;
const EDEADLK: u64 = 36;
const EBUSY: u64 = 16;

fn harness() -> (
    xenora_loader::imports::ImportRegistry,
    Arc<ServicesState>,
    GuestMemory,
) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = xenora_loader::imports::ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut memory = GuestMemory::new();
    memory
        .map_region(
            0x1000,
            8192,
            xenora_loader::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
    (registry, state, memory)
}

fn call(
    registry: &xenora_loader::imports::ImportRegistry,
    memory: &mut GuestMemory,
    teb: u64,
    symbol: &str,
    args: &[u64],
) -> Result<u64, ExitReason> {
    let mut cpu = CpuState {
        gs_base: teb,
        ..CpuState::default()
    };
    for (register, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
        .into_iter()
        .zip(args)
    {
        cpu.set(register, value);
    }
    cpu.set(Register::Rsp, 0x2000);
    for (index, &value) in args.iter().enumerate().skip(4) {
        memory
            .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
            .unwrap();
    }
    let descriptor = registry
        .resolve(PTHREAD, &ImportName::Name(symbol.to_owned()))
        .unwrap_or_else(|| panic!("{symbol} resolves"));
    (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
}

#[test]
fn keys_mint_in_order_and_thread_values_are_independent() {
    let (registry, _state, mut memory) = harness();
    // Two keys mint in order; the destructor argument is accepted.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_key_create",
            &[0x1100, 0]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_key_create",
            &[0x1104, 0]
        )
        .unwrap(),
        0
    );
    let first = memory.read_u32(0x1100).unwrap();
    let second = memory.read_u32(0x1104).unwrap();
    assert_eq!(second, first + 1);

    // Values belong to the calling thread: the same key reads differently
    // in two threads and zero before the first set.
    let key = u64::from(first);
    assert_eq!(
        call(&registry, &mut memory, TEB_A, "pthread_getspecific", &[key]).unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_setspecific",
            &[key, 0xAA]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_B,
            "pthread_setspecific",
            &[key, 0xBB]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(&registry, &mut memory, TEB_A, "pthread_getspecific", &[key]).unwrap(),
        0xAA
    );
    assert_eq!(
        call(&registry, &mut memory, TEB_B, "pthread_getspecific", &[key]).unwrap(),
        0xBB
    );
    // An unknown key refuses EINVAL.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_setspecific",
            &[0xDEAD, 1]
        )
        .unwrap(),
        EINVAL
    );
}

#[test]
fn default_mutex_follows_the_ownership_contract() {
    let (registry, _state, mut memory) = harness();
    let mutex = 0x1200u64;
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_init",
            &[mutex, 0]
        )
        .unwrap(),
        0
    );
    // The owner takes the mutex; locking it again answers EDEADLK rather
    // than deadlocking.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_lock",
            &[mutex]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_lock",
            &[mutex]
        )
        .unwrap(),
        EDEADLK
    );
    // Another thread blocks on the owned mutex.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_B,
            "pthread_mutex_lock",
            &[mutex]
        ),
        Err(ExitReason::GuestBlocked)
    );
    // Destroying a locked mutex is busy; a foreign unlock is not permitted.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_destroy",
            &[mutex]
        )
        .unwrap(),
        EBUSY
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_B,
            "pthread_mutex_unlock",
            &[mutex]
        )
        .unwrap(),
        EPERM
    );
    // The owner releases; the destroy then succeeds.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_unlock",
            &[mutex]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_destroy",
            &[mutex]
        )
        .unwrap(),
        0
    );
    // Re-initializing a live mutex clears the owner, as init documents.
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_lock",
            &[mutex]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_init",
            &[mutex, 0]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_B,
            "pthread_mutex_lock",
            &[mutex]
        )
        .unwrap(),
        0
    );
}

#[test]
fn mutex_attributes_stop_the_guest() {
    let (registry, _state, mut memory) = harness();
    // Recursive and error-checking types are not modelled: a non-null
    // attribute pointer is the honest refusal, not silent misbehaviour.
    assert!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_mutex_init",
            &[0x1200, 0x1300]
        )
        .is_err()
    );
}

#[test]
fn key_budget_returns_mingw_eagain_and_fresh_process_starts_empty() {
    const EAGAIN: u64 = 11;
    let (registry, _state, mut memory) = harness();
    let output = 0x1100;
    for expected in 0..1024_u32 {
        assert_eq!(
            call(
                &registry,
                &mut memory,
                TEB_A,
                "pthread_key_create",
                &[output, 0]
            ),
            Ok(0)
        );
        assert_eq!(memory.read_u32(output).unwrap(), expected);
    }
    memory.write_u32(output, u32::MAX).unwrap();
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_key_create",
            &[output, 0]
        ),
        Ok(EAGAIN)
    );
    assert_eq!(memory.read_u32(output).unwrap(), u32::MAX);
    assert_eq!(
        call(
            &registry,
            &mut memory,
            TEB_A,
            "pthread_setspecific",
            &[0, 0xabc]
        ),
        Ok(0)
    );

    let (fresh, _state, mut fresh_memory) = harness();
    assert_eq!(
        call(
            &fresh,
            &mut fresh_memory,
            TEB_A,
            "pthread_getspecific",
            &[0]
        ),
        Ok(0)
    );
    assert_eq!(
        call(
            &fresh,
            &mut fresh_memory,
            TEB_A,
            "pthread_key_create",
            &[output, 0]
        ),
        Ok(0)
    );
    assert_eq!(fresh_memory.read_u32(output).unwrap(), 0);
}
