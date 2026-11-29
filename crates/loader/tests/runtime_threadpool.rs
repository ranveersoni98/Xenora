// SPDX-License-Identifier: GPL-3.0-or-later

//! `CreateThreadpoolWork` and related work-object services through original
//! byte-built PE32+ guests.
//!
//! The public contract defines the work callback form, submission, waiting for
//! outstanding callbacks and optional cancellation, and closing the work
//! object. Xenora's model is explicitly partial: callbacks run synchronously on
//! the guest thread when `WaitForThreadpoolWorkCallbacks` runs, in FIFO order,
//! with no host worker threads or parallel execution.

mod support;

use support::*;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ServiceStatus;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};

const KERNEL32: &str = "kernel32.dll";
const THREADPOOL_API: &str = "api-ms-win-core-threadpool-l1-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateThreadpoolWork"),
    (KERNEL32, "SubmitThreadpoolWork"),
    (KERNEL32, "WaitForThreadpoolWorkCallbacks"),
    (KERNEL32, "CloseThreadpoolWork"),
    (KERNEL32, "GetLastError"),
];

const API_IMPORTS: &[(&str, &str)] = &[
    (THREADPOOL_API, "CreateThreadpoolWork"),
    (THREADPOOL_API, "SubmitThreadpoolWork"),
    (THREADPOOL_API, "WaitForThreadpoolWorkCallbacks"),
    (THREADPOOL_API, "CloseThreadpoolWork"),
];

const OUT: u64 = SCRATCH + 0x100;
const COUNT: u64 = SCRATCH + 0x140;
const ORDER: u64 = SCRATCH + 0x150;
const CTX: u64 = 0x1122_3344_5566_7788;

fn push_u32(asm: &mut Vec<u8>, v: u32) {
    asm.extend_from_slice(&v.to_le_bytes());
}

fn callback_routine() -> Vec<u8> {
    // callback(instance, context, work): store context, bump count, record order.
    // SCRATCH is far from image base, so use absolute 32-bit addresses.
    let mut asm = Vec::new();
    // mov r9d, OUT; mov [r9], rdx
    asm.extend_from_slice(&[0x41, 0xB9]);
    push_u32(&mut asm, OUT as u32);
    asm.extend_from_slice(&[0x49, 0x89, 0x11]);
    // mov r9d, COUNT; mov eax, [r9]
    asm.extend_from_slice(&[0x41, 0xB9]);
    push_u32(&mut asm, COUNT as u32);
    asm.extend_from_slice(&[0x41, 0x8B, 0x01]);
    // movsxd rax, eax
    asm.extend_from_slice(&[0x48, 0x63, 0xC0]);
    // mov r10d, ORDER; mov [r10 + rax*8], r8  (work = 3rd arg)
    asm.extend_from_slice(&[0x41, 0xBA]);
    push_u32(&mut asm, ORDER as u32);
    asm.extend_from_slice(&[0x4D, 0x89, 0x04, 0xC2]);
    // inc eax; mov [r9], eax
    asm.extend_from_slice(&[0xFF, 0xC0]);
    asm.extend_from_slice(&[0x41, 0x89, 0x01]);
    // ret
    asm.push(0xC3);
    asm
}

fn reset_state(guest: &mut Guest) {
    guest.memory.write_u64(OUT, 0).unwrap();
    guest.memory.write_u32(COUNT, 0).unwrap();
    for i in 0..4u64 {
        guest.memory.write_u64(ORDER + i * 8, 0).unwrap();
    }
}

#[test]
fn work_callbacks_run_synchronously_on_wait_in_fifo_order() {
    let mut guest = Guest::new(IMPORTS, &[callback_routine()]);
    reset_state(&mut guest);

    let callback = routine(0);
    let (work, exit) = guest.run("CreateThreadpoolWork", &[callback, CTX, 0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_ne!(work, 0);

    let (_, exit) = guest.run("SubmitThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
    let (_, exit) = guest.run("SubmitThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);

    // Callbacks must not have run before wait.
    assert_eq!(guest.memory.read_u32(COUNT).unwrap(), 0);

    let (_, exit) = guest.run("WaitForThreadpoolWorkCallbacks", &[work, 0]);
    assert_eq!(exit, ExitReason::Halt);

    assert_eq!(guest.memory.read_u32(COUNT).unwrap(), 2);
    assert_eq!(guest.memory.read_u64(OUT).unwrap(), CTX);
    assert_eq!(guest.memory.read_u64(ORDER).unwrap(), work);
    assert_eq!(guest.memory.read_u64(ORDER + 8).unwrap(), work);

    let (_, exit) = guest.run("CloseThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
}

#[test]
fn cancel_pending_skips_queued_callbacks_but_not_running_behavior() {
    let mut guest = Guest::new(IMPORTS, &[callback_routine()]);
    reset_state(&mut guest);

    let callback = routine(0);
    let (work, exit) = guest.run("CreateThreadpoolWork", &[callback, CTX, 0]);
    assert_eq!(exit, ExitReason::Halt);
    let (_, exit) = guest.run("SubmitThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
    let (_, exit) = guest.run("SubmitThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);

    let (_, exit) = guest.run("WaitForThreadpoolWorkCallbacks", &[work, 1]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(guest.memory.read_u32(COUNT).unwrap(), 0);

    // Object still usable after canceled wait.
    let (_, exit) = guest.run("SubmitThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
    let (_, exit) = guest.run("WaitForThreadpoolWorkCallbacks", &[work, 0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(guest.memory.read_u32(COUNT).unwrap(), 1);

    let (_, exit) = guest.run("CloseThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
}

#[test]
fn invalid_arguments_are_rejected() {
    let mut guest = Guest::new(IMPORTS, &[callback_routine()]);

    let (work, exit) = guest.run("CreateThreadpoolWork", &[0, CTX, 0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(work, 0);
    assert_eq!(guest.error(), 87); // ERROR_INVALID_PARAMETER

    let (_, exit) = guest.run("SubmitThreadpoolWork", &[0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(guest.error(), 87);

    let (_, exit) = guest.run("CloseThreadpoolWork", &[0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(guest.error(), 87);
}

#[test]
fn documented_api_sets_bind_the_partial_services() {
    let bytes = build_image(API_IMPORTS, &[]).0;
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    for symbol in [
        "CreateThreadpoolWork",
        "SubmitThreadpoolWork",
        "WaitForThreadpoolWorkCallbacks",
        "CloseThreadpoolWork",
    ] {
        let entry = report
            .imports
            .iter()
            .find(|entry| entry.dll == THREADPOOL_API && entry.symbol == symbol)
            .unwrap();
        assert_eq!(entry.canonical_module.as_deref(), Some(KERNEL32));
        assert_eq!(entry.service_status, Some(ServiceStatus::Partial));
    }

    let mut guest = Guest::new(
        &[
            (THREADPOOL_API, "CreateThreadpoolWork"),
            (THREADPOOL_API, "SubmitThreadpoolWork"),
            (THREADPOOL_API, "WaitForThreadpoolWorkCallbacks"),
            (THREADPOOL_API, "CloseThreadpoolWork"),
        ],
        &[callback_routine()],
    );
    reset_state(&mut guest);
    let callback = routine(0);
    let (work, exit) = guest.run("CreateThreadpoolWork", &[callback, CTX, 0]);
    assert_eq!(exit, ExitReason::Halt);
    let (_, exit) = guest.run("SubmitThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
    let (_, exit) = guest.run("WaitForThreadpoolWorkCallbacks", &[work, 0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(guest.memory.read_u32(COUNT).unwrap(), 1);
    let (_, exit) = guest.run("CloseThreadpoolWork", &[work]);
    assert_eq!(exit, ExitReason::Halt);
}
