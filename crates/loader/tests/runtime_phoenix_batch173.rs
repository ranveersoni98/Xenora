// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use sha1::Digest;
use support::{Guest, SCRATCH, routine};
const I: &[(&str, &str)] = &[
    ("crypt32.dll", "CertGetCertificateContextProperty"),
    ("crypt32.dll", "CertGetCertificateChain"),
    ("crypt32.dll", "CertFreeCertificateContext"),
    ("crypt32.dll", "CertFreeCertificateChain"),
    ("ntdll.dll", "RtlSubscribeWnfStateChangeNotification"),
    ("ntdll.dll", "RtlUnsubscribeWnfStateChangeNotification"),
    ("xenora_wnf.dll", "XenoraDispatchWnfNotification"),
    ("kernel32.dll", "GetLastError"),
];
#[test]
fn property_sizing_hash_and_context_ownership() {
    let mut g = Guest::new(I, &[]);
    let state = g.state.clone();
    // Original byte fixture; this checks context ownership and hashing, not DER validation.
    let der = b"original encoded data";
    let info = SCRATCH + 256;
    let p = state
        .provision_guest_certificate(&mut g.memory, der, info)
        .unwrap();
    let size = SCRATCH;
    let out = SCRATCH + 32;
    assert_eq!(
        g.call("CertGetCertificateContextProperty", &[p, 3, 0, size]),
        1
    );
    assert_eq!(g.u32_at(size), 20);
    g.memory.write_u32(size, 2).unwrap();
    g.memory.write_u64(out, 0x1122334455667788).unwrap();
    assert_eq!(
        g.call("CertGetCertificateContextProperty", &[p, 3, out, size]),
        0
    );
    assert_eq!(g.call("GetLastError", &[]), 234);
    assert_eq!(g.u64_at(out), 0x1122334455667788);
    assert_eq!(
        g.call("CertGetCertificateContextProperty", &[p, 3, out, size]),
        1
    );
    let mut bytes = [0; 20];
    g.memory.read_bytes(out, &mut bytes).unwrap();
    assert_eq!(bytes.as_slice(), sha1::Sha1::digest(der).as_slice());
    assert_eq!(g.call("CertFreeCertificateContext", &[p]), 1);
    assert_eq!(g.call("CertFreeCertificateContext", &[p]), 0);
}
#[test]
fn chain_requires_validator_and_preserves_failure_bits_and_refs() {
    let mut g = Guest::new(I, &[]);
    let st = g.state.clone();
    let p = st
        .provision_guest_certificate(&mut g.memory, b"fixture", SCRATCH + 512)
        .unwrap();
    let para = SCRATCH;
    let out = SCRATCH + 128;
    g.memory.write_u32(para, 32).unwrap();
    g.memory.write_u64(out, 0x12345678).unwrap();
    assert_eq!(
        g.call("CertGetCertificateChain", &[0, p, 0, 0, para, 0, 0, out]),
        0
    );
    assert_eq!(g.u64_at(out), 0x12345678);
    // An explicit fixture provider returns an untrusted verdict; this is not
    // a real certificate validation test and cannot establish a trusted chain.
    st.set_guest_certificate_validator(move |leaf, time, certs| {
        assert_eq!(leaf, p);
        assert_eq!(time, None);
        assert_eq!(certs[0].1.as_slice(), b"fixture");
        Some(vec![(leaf, 0x20, 0)])
    });
    assert_eq!(
        g.call("CertGetCertificateChain", &[0, p, 0, 0, para, 0, 0, out]),
        1
    );
    let chain = g.u64_at(out);
    assert_eq!(g.u32_at(chain + 4), 0x20);
    let simple = g.u64_at(g.u64_at(chain + 16));
    let elem = g.u64_at(g.u64_at(simple + 16));
    assert_eq!(g.u64_at(elem + 8), p);
    assert_eq!(g.u32_at(elem + 16), 0x20);
    assert_eq!(g.call("CertFreeCertificateContext", &[p]), 1);
    assert_eq!(
        g.call(
            "CertGetCertificateContextProperty",
            &[p, 3, 0, SCRATCH + 144]
        ),
        1
    );
    g.call("CertFreeCertificateChain", &[chain]);
    assert_eq!(
        g.call(
            "CertGetCertificateContextProperty",
            &[p, 3, 0, SCRATCH + 144]
        ),
        0
    );
    assert_eq!(
        g.call("CertGetCertificateChain", &[0, p, 0, 0, para, 0, 0, out]),
        0
    );
}
#[test]
fn wnf_callback_receives_six_arguments_and_consumes_change() {
    let witness = SCRATCH + 64;
    // mov rax,witness; store rcx,rdx,r9; read args 5/6 from stack; store
    // buffer's first byte and length; return STATUS_SUCCESS.
    let mut f = vec![0x48, 0xb8];
    f.extend(witness.to_le_bytes());
    f.extend([
        0x48, 0x89, 0x08, 0x48, 0x89, 0x50, 0x08, 0x4c, 0x89, 0x48, 0x10, 0x48, 0x8b, 0x54, 0x24,
        0x28, 0x48, 0x8b, 0x4c, 0x24, 0x30, 0x48, 0x89, 0x48, 0x18, 0x0f, 0xb6, 0x12, 0x89, 0x50,
        0x20, 0x31, 0xc0, 0xc3,
    ]);
    let mut g = Guest::new(I, &[f]);
    let name = 0x12345678;
    let context = 0x87654321;
    assert!(g.state.publish_guest_wnf_state(name, 1, b"a"));
    assert_eq!(
        g.call(
            "RtlSubscribeWnfStateChangeNotification",
            &[SCRATCH, name, 1, routine(0), context, 0, 0, 0]
        ),
        0
    );
    let handle = g.u64_at(SCRATCH);
    assert_ne!(handle, 0);
    assert_eq!(g.call("XenoraDispatchWnfNotification", &[handle]), 0);
    assert_eq!(g.u64_at(witness), 0);
    assert!(g.state.publish_guest_wnf_state(name, 2, b"hello"));
    assert_eq!(g.call("XenoraDispatchWnfNotification", &[handle]), 0);
    assert_eq!(g.u64_at(witness), name);
    assert_eq!(g.u64_at(witness + 8), 2);
    assert_eq!(g.u64_at(witness + 16), context);
    assert_eq!(g.u64_at(witness + 24), 5);
    assert_eq!(g.u32_at(witness + 32), b'h' as u32);
    g.memory.write_u64(witness, 0).unwrap();
    assert_eq!(g.call("XenoraDispatchWnfNotification", &[handle]), 0);
    assert_eq!(g.u64_at(witness), 0);
    assert_eq!(
        g.call("RtlUnsubscribeWnfStateChangeNotification", &[handle]),
        0
    );
    assert_eq!(
        g.call("XenoraDispatchWnfNotification", &[handle]),
        0xc000000d
    );
}
