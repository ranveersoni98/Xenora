// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::{Guest, SCRATCH};
use xenora_loader::{MockClock, ServicesState};
const CALLS: &[(&str, &str)] = &[
    ("ntdll.dll", "NtQueryLicenseValue"),
    ("wintrust.dll", "WinVerifyTrust"),
];
fn wide(g: &mut Guest, p: u64, text: &str) -> usize {
    let bytes = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    g.memory.write_bytes(p, &bytes).unwrap();
    bytes.len() - 2
}
fn name(g: &mut Guest, p: u64, text: &str) {
    let n = wide(g, p + 32, text);
    g.memory.write_u16(p, n as u16).unwrap();
    g.memory.write_u16(p + 2, (n + 2) as u16).unwrap();
    g.memory.write_u64(p + 8, p + 32).unwrap();
}
#[test]
fn no_provider_never_grants_license() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    name(&mut g, p, "Xenora.Fixture.Metadata");
    g.memory.write_u32(p + 200, 0x12345678).unwrap();
    assert_eq!(
        g.call("NtQueryLicenseValue", &[p, p + 204, p + 208, 4, p + 200]),
        0xc00000bb
    );
    assert_eq!(g.u32_at(p + 200), 0x12345678);
}
#[test]
fn license_size_and_read_only_fixture_metadata() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    // Test-only, non-entitlement fixture metadata. No production license data.
    state.install_license_reader212(|n| {
        if n == "Xenora.Fixture.Metadata" {
            Ok((3, b"fixture".to_vec()))
        } else {
            Err(0xc0000034)
        }
    });
    let mut g = Guest::with_state(CALLS, &[], state);
    let p = SCRATCH;
    name(&mut g, p, "Xenora.Fixture.Metadata");
    assert_eq!(
        g.call("NtQueryLicenseValue", &[p, p + 204, 0, 0, p + 200]),
        0xc0000023
    );
    assert_eq!(g.u32_at(p + 200), 7);
    assert_eq!(
        g.call("NtQueryLicenseValue", &[p, p + 204, p + 208, 7, p + 200]),
        0
    );
    let mut data = [0; 7];
    g.memory.read_bytes(p + 208, &mut data).unwrap();
    assert_eq!(&data, b"fixture");
    assert_eq!(g.u32_at(p + 204), 3);
    name(&mut g, p, "Xenora.Fixture.Absent");
    assert_eq!(
        g.call("NtQueryLicenseValue", &[p, p + 204, p + 208, 7, p + 200]),
        0xc0000034
    );
}
fn trust_inputs(g: &mut Guest) {
    let p = SCRATCH;
    g.memory
        .write_bytes(
            p,
            &[
                0x6b, 0xc5, 0xaa, 0, 0x44, 0xcd, 0xd0, 0x11, 0x8c, 0xc2, 0, 0xc0, 0x4f, 0xc2, 0x95,
                0xee,
            ],
        )
        .unwrap();
    g.memory.write_bytes(p + 32, &[0; 88]).unwrap();
    g.memory.write_u32(p + 32, 88).unwrap();
    g.memory.write_u32(p + 56, 2).unwrap();
    g.memory.write_u32(p + 64, 1).unwrap();
    g.memory.write_u64(p + 72, p + 160).unwrap();
    g.memory.write_bytes(p + 160, &[0; 32]).unwrap();
    g.memory.write_u32(p + 160, 32).unwrap();
    g.memory.write_u64(p + 168, p + 256).unwrap();
    wide(g, p + 256, "c:\\fixture212.exe");
}
#[test]
fn signature_no_provider_and_negative_verdict() {
    let p = SCRATCH;
    let mut g = Guest::new(CALLS, &[]);
    trust_inputs(&mut g);
    assert_eq!(g.call("WinVerifyTrust", &[u64::MAX, p, p + 32]), 0x800b0001);
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    state.set_spawn_image("c:\\fixture212.exe", b"unsigned original fixture");
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    state.install_authenticode_verifier212(move |bytes, rev, flags| {
        assert_eq!(bytes, b"unsigned original fixture");
        assert_eq!(rev, 0);
        assert_eq!(flags, 0);
        count.fetch_add(1, Ordering::SeqCst);
        Err(0x800b0100)
    });
    let mut g = Guest::with_state(CALLS, &[], state);
    trust_inputs(&mut g);
    assert_eq!(g.call("WinVerifyTrust", &[u64::MAX, p, p + 32]), 0x800b0100);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    g.memory.write_u32(p + 104, 0x200).unwrap(); // hash-only flag must not weaken policy
    assert_eq!(g.call("WinVerifyTrust", &[u64::MAX, p, p + 32]), 0x800b0003);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
