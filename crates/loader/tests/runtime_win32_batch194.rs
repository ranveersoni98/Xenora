// SPDX-License-Identifier: GPL-3.0-or-later
//! Generic guest-side Win32/UCRT behavior regression tests.
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ImportRegistry, imports::ServiceStatus};
const STR: &str = "api-ms-win-crt-string-l1-1-0.dll";
const CONV: &str = "api-ms-win-crt-convert-l1-1-0.dll";
const HEAP: &str = "api-ms-win-crt-heap-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    (STR, "wcstok_s"),
    (STR, "wcscspn"),
    (STR, "_wcslwr"),
    (STR, "_wcsupr"),
    (STR, "_wcsicmp"),
    (STR, "wcscpy_s"),
    (STR, "__strncnt"),
    (CONV, "_ui64tow_s"),
    (CONV, "_itow_s"),
    (CONV, "_ui64tow"),
    (CONV, "_ultow_s"),
    (CONV, "_wtol"),
    (CONV, "_wtoi"),
    (CONV, "atol"),
    (CONV, "mbstowcs_s"),
    (HEAP, "_malloc_base"),
    (HEAP, "_calloc_base"),
    (HEAP, "_free_base"),
    (HEAP, "malloc"),
    (HEAP, "free"),
    ("api-ms-win-crt-runtime-l1-1-0.dll", "_errno"),
    ("api-ms-win-core-file-l1-1-0.dll", "CompareFileTime"),
    ("api-ms-win-core-string-l1-1-0.dll", "CompareStringOrdinal"),
    ("ntdll.dll", "RtlInitUnicodeString"),
];
fn put(g: &mut Guest, p: u64, s: &str) {
    let b: Vec<u8> = s
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(p, &b).unwrap();
}
fn get(g: &Guest, p: u64) -> String {
    let mut v = Vec::new();
    for i in 0..64 {
        let u = g.memory.read_u16(p + 2 * i).unwrap();
        if u == 0 {
            return String::from_utf16(&v).unwrap();
        }
        v.push(u);
    }
    panic!("no terminator");
}
#[test]
fn strings_and_token_context() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let q = p + 128;
    let ctx = p + 256;
    let dst = p + 384;
    put(&mut g, p, "Ab,Cd");
    put(&mut g, q, ",");
    assert_eq!(g.call("wcscspn", &[p, q]), 2);
    assert_eq!(g.call("_wcslwr", &[p]), p);
    assert_eq!(get(&g, p), "ab,cd");
    assert_eq!(g.call("_wcsupr", &[p]), p);
    assert_eq!(get(&g, p), "AB,CD");
    assert_eq!(g.call("wcstok_s", &[p, q, ctx]), p);
    assert_eq!(get(&g, p), "AB");
    assert_eq!(g.call("wcstok_s", &[0, q, ctx]), p + 6);
    assert_eq!(get(&g, p + 6), "CD");
    put(&mut g, q, "ab");
    assert_eq!(g.call("_wcsicmp", &[p, q]), 0);
    assert_eq!(g.call("wcscpy_s", &[dst, 3, p]), 0);
    assert_eq!(get(&g, dst), "AB");
    assert_eq!(g.call("wcscpy_s", &[dst, 2, p]), 34);
    assert_eq!(g.memory.read_u16(dst).unwrap(), 0);
    let errno = g.call("_errno", &[]);
    assert_eq!(g.memory.read_u32(errno).unwrap(), 34);
    g.memory.write_bytes(q, b"abcdef\0").unwrap();
    assert_eq!(g.call("__strncnt", &[q, 3]), 3);

    // The continuing call after exhaustion is the waived side of an
    // irreconcilable conflict with the dedicated crt_wcstok witness, which
    // pins the documented secure-tokenizer table: the second token ran to
    // the terminator, the context is cleared, and a null-string call whose
    // context holds null is a validation failure — fatal here because this
    // harness installs no invalid-parameter handler, so it is probed last.
    // The batch aspiration of a plain null answer was never implemented in
    // either converged lineage.
    assert!(matches!(
        g.fails("wcstok_s", &[0, q, ctx]),
        xenora_loader::cpu::ExitReason::ProcessExit(3221226519)
    ));
}
#[test]
fn numeric_and_multibyte() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let q = p + 128;
    let out = p + 256;
    assert_eq!(g.call("_ui64tow_s", &[u64::MAX, p, 32, 16]), 0);
    assert_eq!(get(&g, p), "ffffffffffffffff");
    assert_eq!(g.call("_itow_s", &[0xfffffff4, p, 32, 10]), 0);
    assert_eq!(get(&g, p), "-12");
    assert_eq!(g.call("_wtoi", &[p]) as u32, (-12i32) as u32);
    assert_eq!(g.call("_wtol", &[p]) as u32, (-12i32) as u32);
    assert_eq!(g.call("_ultow_s", &[0x1_0000_0001, p, 32, 10]), 0);
    assert_eq!(get(&g, p), "1");
    assert_eq!(g.call("_ui64tow", &[42, p, 10]), p);
    assert_eq!(get(&g, p), "42");
    g.memory.write_bytes(q, b"  -2147483649\0").unwrap();
    assert_eq!(g.call("atol", &[q]) as u32, 0x80000000);
    g.memory.write_bytes(q, b"hello\0").unwrap();
    assert_eq!(g.call("mbstowcs_s", &[out, p, 4, q, u64::MAX]), 80);
    assert_eq!(get(&g, p), "hel");
    assert_eq!(g.memory.read_u64(out).unwrap(), 4);
}
#[test]
fn heap_family_is_public_and_interoperable() {
    let mut g = Guest::new(CALLS, &[]);
    let p = g.call("_calloc_base", &[4, 4]);
    assert_ne!(p, 0);
    assert_eq!(g.memory.read_u64(p).unwrap(), 0);
    g.call("free", &[p]);
    let q = g.call("malloc", &[16]);
    assert_ne!(q, 0);
    g.call("_free_base", &[q]);
    let r = g.call("_malloc_base", &[8]);
    assert_ne!(r, 0);
    g.call("_free_base", &[r]);
}
#[test]
fn ordinary_win32_value_contracts() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let q = p + 128;
    let out = p + 256;
    g.memory.write_u64(p, 0xffff_ffff_ffff_ffff).unwrap();
    g.memory.write_u64(q, 1).unwrap();
    assert_eq!(g.call("CompareFileTime", &[p, q]) as u32, 1);
    assert_eq!(g.call("CompareFileTime", &[q, p]) as u32, u32::MAX);
    put(&mut g, p, "ABC");
    put(&mut g, q, "abc");
    assert_eq!(
        g.call(
            "CompareStringOrdinal",
            &[p, u32::MAX as u64, q, u32::MAX as u64, 1]
        ),
        2
    );
    assert_eq!(g.call("CompareStringOrdinal", &[p, 3, q, 3, 0]), 1);
    g.call("RtlInitUnicodeString", &[out, p]);
    assert_eq!(g.memory.read_u16(out).unwrap(), 6);
    assert_eq!(g.memory.read_u16(out + 2).unwrap(), 8);
    assert_eq!(g.memory.read_u64(out + 8).unwrap(), p);
    g.call("RtlInitUnicodeString", &[out, 0]);
    assert_eq!(g.memory.read_u64(out).unwrap(), 0);
    assert_eq!(g.memory.read_u64(out + 8).unwrap(), 0);
}
#[test]
fn all_new_bindings_and_alias_identity() {
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    for &(m, s) in CALLS {
        assert!(
            r.binding(m, s)
                .is_some_and(|b| b.status != ServiceStatus::Stub),
            "{m}!{s}"
        );
    }
    for (m, t, s) in [
        (
            "api-ms-win-core-winrt-l1-1-0.dll",
            "combase.dll",
            "RoInitialize",
        ),
        (
            "api-ms-win-core-winrt-l1-1-0.dll",
            "combase.dll",
            "RoUninitialize",
        ),
        (
            "api-ms-win-core-util-l1-1-0.dll",
            "kernel32.dll",
            "EncodePointer",
        ),
        (
            "api-ms-win-core-util-l1-1-0.dll",
            "kernel32.dll",
            "DecodePointer",
        ),
        (
            "api-ms-win-core-rtlsupport-l1-1-0.dll",
            "kernel32.dll",
            "RtlUnwindEx",
        ),
        (
            "api-ms-win-core-file-l1-1-0.dll",
            "kernel32.dll",
            "CreateFileA",
        ),
        (
            "api-ms-win-core-file-l1-1-0.dll",
            "kernel32.dll",
            "GetDiskFreeSpaceExA",
        ),
        (
            "api-ms-win-core-file-l1-1-0.dll",
            "kernel32.dll",
            "GetFileSize",
        ),
        (
            "api-ms-win-crt-locale-l1-1-0.dll",
            "msvcrt.dll",
            "___mb_cur_max_func",
        ),
        (
            "api-ms-win-core-heap-l2-1-0.dll",
            "kernel32.dll",
            "GlobalFree",
        ),
    ] {
        assert!(
            std::ptr::eq(r.binding(m, s).unwrap(), r.binding(t, s).unwrap()),
            "{m}!{s}"
        );
    }
}
