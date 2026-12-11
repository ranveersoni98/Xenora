// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, routine};
const I: &[(&str, &str)] = &[
    ("api-ms-win-core-processthreads-l1-1-0.dll", "QueueUserAPC"),
    ("kernel32.dll", "SleepEx"),
    ("kernel32.dll", "GetLastError"),
    ("ntdll.dll", "NtQueryWnfStateData"),
    ("user32.dll", "MessageBoxW"),
    (
        "api-ms-win-appmodel-runtime-l1-1-0.dll",
        "GetCurrentPackageId",
    ),
];
#[test]
fn self_apc_executes_only_in_alertable_sleep_and_preserves_fifo() {
    // Each callback writes its distinct parameter to its own witness address.
    let mut first = vec![0x48, 0xb8];
    first.extend(SCRATCH.to_le_bytes());
    first.extend([0x48, 0x89, 0x08, 0xc3]);
    let mut second = vec![0x48, 0xb8];
    second.extend(SCRATCH.to_le_bytes());
    second.extend([0x48, 0x8b, 0x10, 0x48, 0x01, 0xca, 0x48, 0x89, 0x10, 0xc3]);
    let mut g = Guest::new(I, &[first, second]);
    assert_eq!(g.call("QueueUserAPC", &[routine(0), u64::MAX - 1, 7]), 1);
    assert_eq!(g.call("QueueUserAPC", &[routine(1), u64::MAX - 1, 11]), 1);
    assert_eq!(g.call("SleepEx", &[0, 0]), 0);
    assert_eq!(g.u64_at(SCRATCH), 0);
    assert_eq!(g.call("SleepEx", &[0, 1]), 0xc0);
    assert_eq!(g.u64_at(SCRATCH), 18);
    assert_eq!(g.call("SleepEx", &[0, 1]), 0);
    assert_eq!(g.u64_at(SCRATCH), 18);
    assert_eq!(g.call("QueueUserAPC", &[0, u64::MAX - 1, 0]), 0);
}
#[test]
fn provisioned_wnf_query_reports_stamp_and_required_size() {
    let mut g = Guest::new(I, &[]);
    let name = 0x123456789abcdefu64;
    assert!(g.state.publish_guest_wnf_state(name, 9, b"state"));
    g.memory.write_u64(SCRATCH, name).unwrap();
    let stamp = SCRATCH + 8;
    let out = SCRATCH + 16;
    let size = SCRATCH + 32;
    g.memory.write_u32(size, 2).unwrap();
    g.memory.write_u64(out, 0xaaaaaaaaaaaaaaaa).unwrap();
    assert_eq!(
        g.call("NtQueryWnfStateData", &[SCRATCH, 0, 0, stamp, out, size]),
        0xc0000023
    );
    assert_eq!(g.u32_at(size), 5);
    assert_eq!(g.u32_at(stamp), 9);
    assert_eq!(g.u64_at(out), 0xaaaaaaaaaaaaaaaa);
    assert_eq!(
        g.call("NtQueryWnfStateData", &[SCRATCH, 0, 0, stamp, out, size]),
        0
    );
    let mut data = [0; 5];
    g.memory.read_bytes(out, &mut data).unwrap();
    assert_eq!(&data, b"state");
    g.memory.write_u64(SCRATCH, 0x1234).unwrap();
    assert_eq!(
        g.call("NtQueryWnfStateData", &[SCRATCH, 0, 0, stamp, out, size]),
        0xc0000034
    );
}
#[test]
fn dialogs_require_explicit_backend_and_valid_button() {
    let mut g = Guest::new(I, &[]);
    for (i, u) in "Guest test".encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(SCRATCH + 2 * i as u64, u).unwrap();
    }
    assert_eq!(g.call("MessageBoxW", &[0, SCRATCH, 0, 4]), 0);
    assert_eq!(g.call("GetLastError", &[]), 50);
    g.state.set_guest_dialog_handler(|caption, text, style| {
        assert_eq!(caption, "Error");
        assert_eq!(text, "Guest test");
        assert_eq!(style, 4);
        Some(7)
    });
    assert_eq!(g.call("MessageBoxW", &[0, SCRATCH, 0, 4]), 7);
    g.state.set_guest_dialog_handler(|_, _, _| Some(99));
    assert_eq!(g.call("MessageBoxW", &[0, SCRATCH, 0, 4]), 0);
}
#[test]
fn standalone_process_does_not_invent_package_identity() {
    let mut g = Guest::new(I, &[]);
    g.memory.write_u32(SCRATCH, 32).unwrap();
    g.memory.write_u64(SCRATCH + 8, 0x1122334455667788).unwrap();
    assert_eq!(
        g.call("GetCurrentPackageId", &[SCRATCH, SCRATCH + 8]),
        15700
    );
    assert_eq!(g.u64_at(SCRATCH + 8), 0x1122334455667788);
    assert_eq!(g.call("GetCurrentPackageId", &[0, 0]), 87);
}
