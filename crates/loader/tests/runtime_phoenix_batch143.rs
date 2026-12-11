// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
const PROC: &str = "api-ms-win-core-processthreads-l1-1-0.dll";
const ACCOUNT: &str = "api-ms-win-security-lsalookup-l2-1-0.dll";
const IMPORTS: &[(&str, &str)] = &[
    (P, "_o__seh_filter_dll"),
    (P, "_o___std_type_info_destroy_list"),
    (P, "_o_malloc"),
    (P, "_o_free"),
    ("kernel32.dll", "InitializeSListHead"),
    ("kernel32.dll", "InterlockedPushEntrySList"),
    ("kernel32.dll", "QueryDepthSList"),
    ("kernel32.dll", "GetCurrentProcessId"),
    ("kernel32.dll", "GetLastError"),
    (PROC, "ProcessIdToSessionId"),
    ("ntdll.dll", "NtQueryInformationProcess"),
    (ACCOUNT, "LookupAccountNameW"),
];
#[test]
fn dll_filter_does_not_swallow_faults_or_cpp_throws() {
    let mut g = Guest::new(IMPORTS, &[]);
    for code in [0xc0000005, 0x80000003, 0xe06d7363] {
        assert_eq!(g.call("_o__seh_filter_dll", &[code, 0]), 0);
    }
}
#[test]
fn private_type_names_are_released_and_header_is_empty() {
    let mut g = Guest::new(IMPORTS, &[]);
    let header = SCRATCH;
    g.call("InitializeSListHead", &[header]);
    let a = g.call("_o_malloc", &[64]);
    let b = g.call("_o_malloc", &[64]);
    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert_eq!(g.call("InterlockedPushEntrySList", &[header, a]), 0);
    assert_eq!(g.call("InterlockedPushEntrySList", &[header, b]), a);
    assert_eq!(g.call("QueryDepthSList", &[header]), 2);
    g.call("_o___std_type_info_destroy_list", &[header]);
    assert_eq!(g.call("QueryDepthSList", &[header]), 0);
    assert_eq!(g.u64_at(header + 8) & !15, 0);
    assert!(g.memory.read_u64(a).is_err());
    assert!(g.memory.read_u64(b).is_err());
    g.call("_o___std_type_info_destroy_list", &[header]);
}
#[test]
fn process_session_and_native_width_queries() {
    let mut g = Guest::new(IMPORTS, &[]);
    let pid = g.call("GetCurrentProcessId", &[]);
    g.memory.write_u32(SCRATCH, 77).unwrap();
    assert_eq!(g.call("ProcessIdToSessionId", &[pid, SCRATCH]), 1);
    assert_eq!(g.u32_at(SCRATCH), 0);
    assert_eq!(g.call("ProcessIdToSessionId", &[0, SCRATCH]), 0);
    assert_eq!(g.call("GetLastError", &[]), 87);
    assert_eq!(
        g.call(
            "NtQueryInformationProcess",
            &[u64::MAX, 26, SCRATCH, 4, SCRATCH + 16]
        ),
        0xc0000004
    );
    assert_eq!(g.u32_at(SCRATCH + 16), 8);
    assert_eq!(
        g.call(
            "NtQueryInformationProcess",
            &[u64::MAX, 26, SCRATCH, 8, SCRATCH + 16]
        ),
        0
    );
    assert_eq!(g.u64_at(SCRATCH), 0);
    assert_eq!(
        g.call("NtQueryInformationProcess", &[u64::MAX, 24, SCRATCH, 4, 0]),
        0
    );
    assert_eq!(g.u32_at(SCRATCH), 0);
    assert_eq!(
        g.call("NtQueryInformationProcess", &[123, 26, SCRATCH, 8, 0]),
        0xc0000008
    );
    assert_eq!(
        g.call("NtQueryInformationProcess", &[u64::MAX, 999, SCRATCH, 8, 0]),
        0xc0000003
    );
}
#[test]
fn synthetic_account_sizing_lookup_and_unknown_names() {
    let mut g = Guest::new(IMPORTS, &[]);
    let account = SCRATCH;
    let sid = SCRATCH + 128;
    let cb = SCRATCH + 192;
    let domain = SCRATCH + 256;
    let cch = SCRATCH + 320;
    let use_out = SCRATCH + 328;
    for (i, u) in "XENORA\\xenora".encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(account + i as u64 * 2, u).unwrap();
    }
    g.memory.write_u32(cb, 0).unwrap();
    g.memory.write_u32(cch, 0).unwrap();
    assert_eq!(
        g.call("LookupAccountNameW", &[0, account, 0, cb, 0, cch, use_out]),
        0
    );
    assert_eq!(g.call("GetLastError", &[]), 122);
    assert_eq!(g.u32_at(cb), 12);
    assert_eq!(g.u32_at(cch), 7);
    assert_eq!(
        g.call(
            "LookupAccountNameW",
            &[0, account, sid, cb, domain, cch, use_out]
        ),
        1
    );
    let mut bytes = [0u8; 12];
    g.memory.read_bytes(sid, &mut bytes).unwrap();
    assert_eq!(bytes, [1, 1, 0, 0, 0, 0, 0, 5, 0xe8, 3, 0, 0]);
    assert_eq!(g.u32_at(use_out), 1);
    assert_eq!(g.u16_at(domain), b'X' as u16);
    for (i, u) in "missing-user".encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(account + i as u64 * 2, u).unwrap();
    }
    assert_eq!(
        g.call(
            "LookupAccountNameW",
            &[0, account, sid, cb, domain, cch, use_out]
        ),
        0
    );
    assert_eq!(g.call("GetLastError", &[]), 1332);
}
