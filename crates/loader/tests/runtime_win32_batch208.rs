// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, THREAD_A, THREAD_B};
const S: &str = "api-ms-win-security-base-l1-1-0.dll";
const K: &str = "kernel32.dll";
const P: &str = "api-ms-win-core-processthreads-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    (S, "DuplicateTokenEx"),
    (S, "ImpersonateLoggedOnUser"),
    (S, "RevertToSelf"),
    (S, "GetTokenInformation"),
    (P, "OpenThreadToken"),
    ("advapi32.dll", "OpenProcessToken"),
    (K, "CloseHandle"),
    (K, "GetLastError"),
    ("crypt32.dll", "CertOpenSystemStoreW"),
    ("crypt32.dll", "CertCloseStore"),
    ("crypt32.dll", "CertFindChainInStore"),
    ("crypt32.dll", "CertFreeCertificateChain"),
];
#[test]
fn restricted_token_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    assert_eq!(g.call("OpenProcessToken", &[u64::MAX, 14, p]), 1);
    let src = g.u64_at(p);
    assert_eq!(g.call("DuplicateTokenEx", &[src, 0x20, 0, 2, 2, p + 8]), 0);
    assert_eq!(g.error(), 5);
    assert_eq!(g.call("DuplicateTokenEx", &[src, 14, 0, 2, 2, p + 8]), 1);
    let h = g.u64_at(p + 8);
    assert_ne!(h, src);
    assert_eq!(g.call("GetTokenInformation", &[h, 8, p + 32, 4, p + 48]), 1);
    assert_eq!(g.u32_at(p + 32), 2);
    assert_eq!(g.call("GetTokenInformation", &[h, 9, p + 32, 4, p + 48]), 1);
    assert_eq!(g.u32_at(p + 32), 2);
    assert_eq!(g.call("ImpersonateLoggedOnUser", &[h]), 1);
    assert_eq!(g.call("CloseHandle", &[h]), 1);
    assert_eq!(g.call("ImpersonateLoggedOnUser", &[h]), 0);
    assert_eq!(g.call("OpenThreadToken", &[u64::MAX - 1, 8, 1, p + 16]), 1);
    let th = g.u64_at(p + 16);
    assert_eq!(g.call("DuplicateTokenEx", &[th, 8, 0, 2, 2, p + 24]), 0);
    assert_eq!(g.error(), 5);
    g.on(THREAD_B);
    assert_eq!(g.call("OpenThreadToken", &[u64::MAX - 1, 8, 1, p + 24]), 0);
    assert_eq!(g.error(), 1008);
    g.on(THREAD_A);
    assert_eq!(g.call("RevertToSelf", &[]), 1);
    assert_eq!(g.call("OpenThreadToken", &[u64::MAX - 1, 8, 1, p + 24]), 0);
    assert_eq!(g.error(), 1008);
    assert_eq!(
        g.call("GetTokenInformation", &[th, 8, p + 32, 4, p + 48]),
        1
    );
    assert_eq!(g.call("CloseHandle", &[th]), 1);
    assert_eq!(g.call("CloseHandle", &[th]), 0);
}
#[test]
fn chain_search_requires_validator_and_preserves_trust_errors() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let name = "MY"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    g.memory.write_bytes(p, &name).unwrap();
    let store = g.call("CertOpenSystemStoreW", &[0, p]);
    assert_ne!(store, 0);
    let para = p + 128;
    g.memory.write_bytes(para, &[0; 56]).unwrap();
    g.memory.write_u32(para, 56).unwrap();
    assert_eq!(
        g.call("CertFindChainInStore", &[store, 1, 0x4000, 1, para, 0]),
        0
    );
    assert_eq!(g.error(), 0x80092004);
    let one = g
        .state
        .provision_guest_certificate(&mut g.memory, &[0x30, 1, 0], p + 512)
        .unwrap();
    let two = g
        .state
        .provision_guest_certificate(&mut g.memory, &[0x30, 1, 1], p + 520)
        .unwrap();
    assert!(g.state.provision_certificate_store200(&g.memory, "MY", one));
    assert!(g.state.provision_certificate_store200(&g.memory, "MY", two));
    assert_eq!(
        g.call("CertFindChainInStore", &[store, 1, 0x4000, 1, para, 0]),
        0
    );
    assert_eq!(g.error(), 50);
    // An explicit test provider reports untrusted root, never success.
    g.state.set_guest_certificate_validator(|leaf, _, certs| {
        certs
            .iter()
            .any(|(id, _)| *id == leaf)
            .then_some(vec![(leaf, 0x20, 0)])
    });
    let first = g.call("CertFindChainInStore", &[store, 1, 0x4000, 1, para, 0]);
    assert_ne!(first, 0);
    assert_eq!(g.u32_at(first + 4), 0x20);
    let second = g.call("CertFindChainInStore", &[store, 1, 0x4000, 1, para, first]);
    assert_ne!(second, 0);
    assert_eq!(g.u32_at(second + 4), 0x20);
    assert_eq!(
        g.call("CertFindChainInStore", &[store, 1, 0x4000, 1, para, second]),
        0
    );
    assert_eq!(g.error(), 0x80092004);
    assert_eq!(g.call("CertCloseStore", &[store, 0]), 1);
}
