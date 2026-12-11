// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    ("ntdll.dll", "RtlGetDeviceFamilyInfoEnum"),
    ("ntdll.dll", "DbgPrintEx"),
    ("api-ms-win-crt-heap-l1-1-0.dll", "_callnewh"),
    (COM, "CoGetMalloc"),
    ("crypt32.dll", "CertGetNameStringA"),
    ("crypt32.dll", "CertGetEnhancedKeyUsage"),
    ("crypt32.dll", "CryptQueryObject"),
    ("combase.dll", "CoInitializeEx"),
    ("combase.dll", "CoUninitialize"),
    ("crypt32.dll", "CertFreeCertificateContext"),
];
#[test]
fn device_and_debug() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.call("RtlGetDeviceFamilyInfoEnum", &[p, p + 8, p + 12]);
    assert_eq!(g.u32_at(p + 8), 3);
    assert_eq!(g.u32_at(p + 12), 0);
    g.memory.write_bytes(p + 32, b"value %u\0").unwrap();
    assert_eq!(g.call("DbgPrintEx", &[0, 0, p + 32, 17]), 0);
    assert_eq!(g.call("_callnewh", &[128]), 0);
}
#[test]
fn allocator() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    assert_eq!(g.call("CoGetMalloc", &[1, p]), 0x800401f0);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoGetMalloc", &[1, p]), 0);
    let o = g.u64_at(p);
    assert_ne!(o, 0);
    assert_eq!(g.u64_at(o), o + 8);
    for i in 0..9 {
        assert_ne!(g.u64_at(o + 8 + i * 8), 0);
    }
    assert_eq!(g.call("CoGetMalloc", &[1, p + 8]), 0);
    assert_eq!(g.u64_at(p + 8), o);
    g.call("CoUninitialize", &[]);
}
#[test]
fn cert_metadata() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let cert = g
        .state
        .provision_guest_certificate(&mut g.memory, &[1, 2, 3], p + 512)
        .unwrap();
    assert!(g.state.provision_certificate_metadata201(
        &g.memory,
        cert,
        "Example",
        "Issuer",
        Some(vec!["1.3.6.1.5.5.7.3.1".into()])
    ));
    assert_eq!(g.call("CertGetNameStringA", &[cert, 4, 0, 0, 0, 0]), 8);
    assert_eq!(g.call("CertGetNameStringA", &[cert, 4, 0, 0, p, 8]), 8);
    let mut b = [0; 8];
    g.memory.read_bytes(p, &mut b).unwrap();
    assert_eq!(&b, b"Example\0");
    assert_eq!(g.call("CertGetEnhancedKeyUsage", &[cert, 0, 0, p + 32]), 1);
    assert_eq!(
        g.call("CertGetEnhancedKeyUsage", &[cert, 0, p + 64, p + 32]),
        1
    );
    assert_eq!(g.u32_at(p + 64), 1);
    assert_eq!(g.call("CertFreeCertificateContext", &[cert]), 1);
}
