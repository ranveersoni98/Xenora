// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, import_slot, routine};
const U: &str = "user32.dll";
const I: &[(&str, &str)] = &[
    (U, "SetWindowsHookW"),
    (U, "UnhookWindowsHook"),
    (U, "CallNextHookEx"),
    (U, "PeekMessageW"),
    (U, "PostThreadMessageW"),
    ("kernel32.dll", "GetCurrentThreadId"),
    ("kernel32.dll", "GetCurrentProcessId"),
    (U, "AllowSetForegroundWindow"),
    ("ntdll.dll", "RtlConvertDeviceFamilyInfoToString"),
];
#[test]
fn posted_message_hooks_execute_and_chain() {
    // Old hook changes wParam; newer hook delegates with CallNextHookEx.
    let oldest = vec![0x49, 0xc7, 0x40, 0x10, 0x34, 0x12, 0, 0, 0x31, 0xc0, 0xc3];
    let mut next = vec![
        0x4d, 0x89, 0xc1, 0x49, 0x89, 0xd0, 0x48, 0x89, 0xca, 0x31, 0xc9, 0x48, 0x83, 0xec, 0x28,
        0x48, 0xb8,
    ];
    next.extend(import_slot(I, 2).to_le_bytes());
    next.extend([0xff, 0x10, 0x48, 0x83, 0xc4, 0x28, 0xc3]);
    let mut g = Guest::new(I, &[oldest, next]);
    let tid = g.call("GetCurrentThreadId", &[]);
    assert_eq!(g.call("PeekMessageW", &[SCRATCH, 0, 0, 0, 1]), 0);
    assert_ne!(g.call("SetWindowsHookW", &[3, routine(0)]), 0);
    assert_ne!(g.call("SetWindowsHookW", &[3, routine(1)]), 0);
    assert_eq!(g.call("PostThreadMessageW", &[tid, 0x401, 7, 0]), 1);
    assert_eq!(g.call("PeekMessageW", &[SCRATCH, 0, 0, 0, 1]), 1);
    assert_eq!(g.u64_at(SCRATCH + 16), 0x1234);
    assert_eq!(g.call("UnhookWindowsHook", &[3, routine(0)]), 1);
    assert_eq!(g.call("PostThreadMessageW", &[tid, 0x402, 9, 0]), 1);
    assert_eq!(g.call("PeekMessageW", &[SCRATCH, 0, 0, 0, 1]), 1);
    assert_eq!(g.u64_at(SCRATCH + 16), 9);
    assert_eq!(g.call("UnhookWindowsHook", &[3, routine(1)]), 1);
    assert_eq!(g.call("UnhookWindowsHook", &[3, routine(1)]), 0);
    assert_eq!(g.call("SetWindowsHookW", &[13, routine(0)]), 0);
}
#[test]
fn device_sizes_and_local_foreground() {
    let mut g = Guest::new(I, &[]);
    let pid = g.call("GetCurrentProcessId", &[]);
    assert_eq!(g.call("AllowSetForegroundWindow", &[pid]), 1);
    assert_eq!(g.call("AllowSetForegroundWindow", &[0xffffffff]), 0);
    let f = SCRATCH + 64;
    let d = SCRATCH + 128;
    assert_eq!(
        g.call(
            "RtlConvertDeviceFamilyInfoToString",
            &[SCRATCH, SCRATCH + 4, 0, 0]
        ) as u32,
        0xc0000023
    );
    assert_eq!(g.u32_at(SCRATCH), 32);
    assert_eq!(g.u32_at(SCRATCH + 4), 16);
    assert_eq!(
        g.call(
            "RtlConvertDeviceFamilyInfoToString",
            &[SCRATCH, SCRATCH + 4, f, d]
        ),
        0
    );
    assert_eq!(g.u16_at(f), b'W' as u16);
    assert_eq!(g.u16_at(d), b'U' as u16);
    assert_eq!(g.u16_at(f + 30), 0);
    assert_eq!(g.u16_at(d + 14), 0);
}
