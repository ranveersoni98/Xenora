// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the thread query services of a machine whose
//! scheduler honestly answers for the threads it runs. Expectations use
//! Microsoft's public contracts:
//! https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-switchtothread
//!
//! The one-process machine is a Xenora fact, not a Windows behavior.

mod support;

use support::Guest;

const KERNEL32: &str = "kernel32.dll";

const IMPORTS: &[(&str, &str)] = &[(KERNEL32, "SwitchToThread"), (KERNEL32, "GetCurrentThread")];

#[test]
fn switch_to_thread_on_a_one_thread_machine_finds_no_other() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // The machine runs exactly one thread: no other thread is ready, so the
    // documented answer is zero and no turn is yielded.
    assert_eq!(guest.call("SwitchToThread", &[]), 0);
    // The current thread pseudohandle stays a valid fact of the machine.
    assert_ne!(guest.call("GetCurrentThread", &[]), 0);
}
