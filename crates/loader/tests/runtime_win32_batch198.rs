// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::{
    ImportRegistry,
    imports::ServiceStatus,
    services::{MockClock, ServicesState, register_standard_services},
};
const RPC: &str = "rpcrt4.dll";
const LOC: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const WER: &str = "api-ms-win-core-windowserrorreporting-l1-1-0.dll";
const GDI: &str = "gdiplus.dll";
const CALLS: &[(&str, &str)] = &[
    (RPC, "RpcStringBindingComposeW"),
    (RPC, "RpcBindingFromStringBindingW"),
    (RPC, "RpcStringFreeW"),
    (RPC, "RpcBindingFree"),
    (LOC, "___lc_collate_cp_func"),
    (LOC, "___lc_codepage_func"),
    ("api-ms-win-core-handle-l1-1-0.dll", "CompareObjectHandles"),
    ("api-ms-win-core-synch-l1-1-0.dll", "OpenMutexW"),
    (
        "api-ms-win-core-processthreads-l1-1-0.dll",
        "OpenThreadToken",
    ),
    ("api-ms-win-core-psapi-l1-1-0.dll", "K32EnumProcesses"),
    (WER, "WerRegisterMemoryBlock"),
    (WER, "WerUnregisterMemoryBlock"),
    ("winhttp.dll", "WinHttpGetIEProxyConfigForCurrentUser"),
    ("api-ms-win-core-url-l1-1-0.dll", "UrlEscapeW"),
    (GDI, "GdipAlloc"),
    (GDI, "GdipFree"),
    (GDI, "GdiplusStartup"),
    (GDI, "GdiplusShutdown"),
    ("api-ms-win-crt-runtime-l1-1-0.dll", "_seh_filter_dll"),
    ("crypt32.dll", "CertDuplicateCertificateContext"),
    ("crypt32.dll", "CertCompareCertificate"),
    ("kernel32.dll", "CreateMutexW"),
    ("kernel32.dll", "CloseHandle"),
    ("kernel32.dll", "GetLastError"),
];
fn put(g: &mut Guest, p: u64, s: &str) {
    g.memory
        .write_bytes(
            p,
            &s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
}
fn get(g: &Guest, p: u64) -> String {
    let mut v = Vec::new();
    for i in 0..128 {
        let x = g.memory.read_u16(p + 2 * i).unwrap();
        if x == 0 {
            return String::from_utf16(&v).unwrap();
        }
        v.push(x);
    }
    panic!("unterminated");
}
#[test]
fn bindings() {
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
}
#[test]
fn rpc_lifecycle() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let q = p + 128;
    let e = p + 256;
    let out = p + 384;
    let binding = p + 400;
    put(&mut g, p, "ncacn_ip_tcp");
    put(&mut g, q, "localhost");
    put(&mut g, e, "1234");
    assert_eq!(g.call("RpcStringBindingComposeW", &[0, p, q, e, 0, out]), 0);
    let s = g.memory.read_u64(out).unwrap();
    assert_eq!(get(&g, s), "ncacn_ip_tcp:localhost[1234]");
    assert_eq!(g.call("RpcBindingFromStringBindingW", &[s, binding]), 0);
    assert_ne!(g.memory.read_u64(binding).unwrap(), 0);
    assert_eq!(g.call("RpcBindingFree", &[binding]), 0);
    assert_eq!(g.memory.read_u64(binding).unwrap(), 0);
    assert_eq!(g.call("RpcStringFreeW", &[out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), 0);
    put(&mut g, p, "bad");
    assert_ne!(g.call("RpcBindingFromStringBindingW", &[p, binding]), 0);
}
#[test]
fn mutex_identity() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    put(&mut g, p, "Phoenix198");
    let a = g.call("CreateMutexW", &[0, 0, p]);
    assert_ne!(a, 0);
    let b = g.call("OpenMutexW", &[0x100000, 0, p]);
    assert_ne!(b, 0);
    assert_ne!(a, b);
    assert_eq!(g.call("CompareObjectHandles", &[a, b]), 1);
    assert_eq!(g.call("CloseHandle", &[a]), 1);
    assert_eq!(g.call("CloseHandle", &[b]), 1);
    assert_eq!(g.call("OpenMutexW", &[0x100000, 0, p]), 0);
    assert_eq!(g.call("GetLastError", &[]), 2);
}
#[test]
fn locale_process_and_token() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    assert_eq!(g.call("___lc_collate_cp_func", &[]), 0);
    assert_eq!(g.call("___lc_codepage_func", &[]), 0);
    assert_eq!(g.call("K32EnumProcesses", &[p, 4, p + 32]), 1);
    assert_eq!(g.memory.read_u32(p + 32).unwrap(), 4);
    assert_ne!(g.memory.read_u32(p).unwrap(), 0);
    assert_eq!(g.call("OpenThreadToken", &[u64::MAX - 1, 8, 0, p + 64]), 0);
    assert_eq!(g.call("GetLastError", &[]), 1008);
    assert_eq!(g.call("_seh_filter_dll", &[0xe06d7363, 0]), 0);
}
#[test]
fn wer_and_url() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    assert_eq!(g.call("WerRegisterMemoryBlock", &[p, 16]), 0);
    assert_eq!(g.call("WerUnregisterMemoryBlock", &[p]), 0);
    assert_ne!(g.call("WerRegisterMemoryBlock", &[0, 16]), 0);
    put(&mut g, p, "a b");
    g.memory.write_u32(p + 128, 32).unwrap();
    assert_eq!(g.call("UrlEscapeW", &[p, p + 256, p + 128, 0x04000000]), 0);
    assert_eq!(get(&g, p + 256), "a%20b");
    assert_eq!(g.memory.read_u32(p + 128).unwrap(), 5);
    assert_eq!(
        g.call("WinHttpGetIEProxyConfigForCurrentUser", &[p + 512]),
        0
    );
}
#[test]
fn gdi_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.memory.write_bytes(p, &[0; 24]).unwrap();
    g.memory.write_u32(p, 1).unwrap();
    assert_eq!(g.call("GdiplusStartup", &[p + 64, p, 0]), 0);
    let token = g.memory.read_u64(p + 64).unwrap();
    assert_ne!(token, 0);
    let a = g.call("GdipAlloc", &[32]);
    assert_ne!(a, 0);
    g.memory.write_u32(a, 42).unwrap();
    assert_eq!(g.memory.read_u32(a).unwrap(), 42);
    g.call("GdipFree", &[a]);
    g.call("GdiplusShutdown", &[token]);
}
#[test]
fn cert_compare() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let q = p + 128;
    let data = p + 256;
    g.memory.write_bytes(p, &[0; 128]).unwrap();
    g.memory.write_bytes(q, &[0; 128]).unwrap();
    g.memory.write_bytes(data, &[1, 2, 3, 4]).unwrap();
    for x in [p, q] {
        g.memory.write_u32(x + 8, 2).unwrap();
        g.memory.write_u64(x + 16, data).unwrap();
        g.memory.write_u32(x + 48, 2).unwrap();
        g.memory.write_u64(x + 56, data + 2).unwrap();
    }
    assert_eq!(g.call("CertCompareCertificate", &[1, p, q]), 1);
    g.memory.write_u64(q + 16, data + 2).unwrap();
    assert_eq!(g.call("CertCompareCertificate", &[1, p, q]), 0);
    assert_eq!(g.call("CertDuplicateCertificateContext", &[0]), 0);
}
