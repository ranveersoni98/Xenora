// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::{
    ImportRegistry,
    imports::ServiceStatus,
    services::{MockClock, ServicesState, register_standard_services},
};
const LOC: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const P: &str = "api-ms-win-core-kernel32-legacy-l1-1-1.dll";
const C: &str = "api-ms-win-security-credentials-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    (LOC, "_create_locale"),
    (LOC, "_free_locale"),
    ("api-ms-win-crt-convert-l1-1-0.dll", "_wcstod_l"),
    (P, "PowerCreateRequest"),
    (P, "PowerSetRequest"),
    (P, "PowerClearRequest"),
    (
        "api-ms-win-core-psapi-l1-1-0.dll",
        "K32GetProcessImageFileNameW",
    ),
    ("userenv.dll", "GetUserProfileDirectoryW"),
    (C, "CredWriteW"),
    (C, "CredDeleteW"),
    (C, "CredEnumerateW"),
    (C, "CredFree"),
    ("crypt32.dll", "CertOpenSystemStoreW"),
    ("crypt32.dll", "CertCloseStore"),
    ("crypt32.dll", "CertFindCertificateInStore"),
    ("api-ms-win-core-synch-l1-1-0.dll", "OpenEventW"),
    ("kernel32.dll", "CreateEventW"),
    ("kernel32.dll", "SetEvent"),
    ("kernel32.dll", "CloseHandle"),
    ("kernel32.dll", "WaitForSingleObject"),
    ("kernel32.dll", "GetLastError"),
    ("crypt32.dll", "CertFreeCertificateContext"),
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
#[test]
fn bindings() {
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    for &(m, n) in &CALLS[..16] {
        assert!(
            r.binding(m, n)
                .is_some_and(|b| b.status != ServiceStatus::Stub),
            "{m}!{n}"
        );
    }
}
#[test]
fn locale_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.memory.write_bytes(p, b"C\0").unwrap();
    let l = g.call("_create_locale", &[0, p]);
    assert_ne!(l, 0);
    put(&mut g, p + 32, "  -12.5e2tail");
    g.call("_wcstod_l", &[p + 32, p + 96, l]);
    assert_eq!(g.u64_at(p + 96), p + 32 + 18);
    g.call("_free_locale", &[l]);
}
#[test]
fn power_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    put(&mut g, p + 32, "Guest test");
    g.memory.write_u32(p, 0).unwrap();
    g.memory.write_u32(p + 4, 1).unwrap();
    g.memory.write_u64(p + 8, p + 32).unwrap();
    let h = g.call("PowerCreateRequest", &[p]);
    assert_ne!(h, u64::MAX);
    assert_eq!(g.call("PowerSetRequest", &[h, 0]), 1);
    assert_eq!(g.call("PowerSetRequest", &[h, 0]), 1);
    assert_eq!(g.call("PowerClearRequest", &[h, 0]), 1);
    assert_eq!(g.call("PowerClearRequest", &[h, 0]), 1);
    assert_eq!(g.call("PowerClearRequest", &[h, 0]), 0);
    assert_eq!(g.call("CloseHandle", &[h]), 1);
    assert_eq!(g.call("PowerSetRequest", &[h, 0]), 0);
}
#[test]
fn credentials_roundtrip() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    put(&mut g, p + 128, "fixture");
    g.memory.write_bytes(p + 256, b"abc").unwrap();
    g.memory.write_u32(p + 4, 1).unwrap();
    g.memory.write_u64(p + 8, p + 128).unwrap();
    g.memory.write_u32(p + 32, 3).unwrap();
    g.memory.write_u64(p + 40, p + 256).unwrap();
    g.memory.write_u32(p + 48, 1).unwrap();
    assert_eq!(g.call("CredWriteW", &[p, 0]), 1);
    assert_eq!(g.call("CredEnumerateW", &[0, 0, p + 320, p + 336]), 1);
    assert_eq!(g.u32_at(p + 320), 1);
    let a = g.u64_at(p + 336);
    let record = g.u64_at(a);
    assert_eq!(g.u32_at(record + 32), 3);
    let mut b = [0; 3];
    g.memory.read_bytes(g.u64_at(record + 40), &mut b).unwrap();
    assert_eq!(&b, b"abc");
    g.call("CredFree", &[a]);
    assert_eq!(g.call("CredDeleteW", &[p + 128, 1, 0]), 1);
    assert_eq!(g.call("CredEnumerateW", &[0, 0, p + 320, p + 336]), 0);
    assert_eq!(g.error(), 1168);
}
#[test]
fn stores() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    put(&mut g, p, "MY");
    let cert = g
        .state
        .provision_guest_certificate(&mut g.memory, &[1, 2, 3], p + 128)
        .unwrap();
    assert!(
        g.state
            .provision_certificate_store200(&g.memory, "MY", cert)
    );
    let h = g.call("CertOpenSystemStoreW", &[0, p]);
    assert_ne!(h, 0);
    assert_eq!(
        g.call("CertFindCertificateInStore", &[h, 1, 0, 0, 0, 0]),
        cert
    );
    assert_eq!(
        g.call("CertFindCertificateInStore", &[h, 1, 0, 0, 0, cert]),
        0
    );
    assert_eq!(g.call("CertCloseStore", &[h, 0]), 1);
    assert_eq!(g.call("CertCloseStore", &[h, 0]), 0);
    assert_eq!(g.call("CertFreeCertificateContext", &[cert]), 1);
}
#[test]
fn events() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    put(&mut g, p, "Event200");
    let a = g.call("CreateEventW", &[0, 1, 0, p]);
    assert_ne!(a, 0);
    let b = g.call("OpenEventW", &[0x100000, 0, p]);
    assert_ne!(b, 0);
    assert_ne!(a, b);
    assert_eq!(g.call("SetEvent", &[a]), 1);
    assert_eq!(g.call("WaitForSingleObject", &[b, 0]), 0);
    assert_eq!(g.call("CloseHandle", &[a]), 1);
    assert_eq!(g.call("CloseHandle", &[b]), 1);
    assert_eq!(g.call("OpenEventW", &[0x100000, 0, p]), 0);
}
#[test]
fn queries() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.state.set_spawn_image("c:\\fixture.exe", &[1]);
    assert_ne!(
        g.call("K32GetProcessImageFileNameW", &[u64::MAX, p, 128]),
        0
    );
    assert_eq!(g.call("GetUserProfileDirectoryW", &[0, p, p + 512]), 0);
    assert_eq!(g.error(), 6);
}
