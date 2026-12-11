// SPDX-License-Identifier: GPL-3.0-or-later
//! Batch 195A: public RPC UUID conversion regression fixtures.
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ImportRegistry, imports::ServiceStatus};
const CALLS: &[(&str, &str)] = &[("rpcrt4.dll", "UuidFromStringW")];
fn put(g: &mut Guest, p: u64, s: &str) {
    let b: Vec<u8> = s
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(p, &b).unwrap();
}
#[test]
fn uuid_parse_guest_byte_order_and_nil() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let out = p + 256;
    put(&mut g, p, "00112233-4455-6677-8899-AaBbCcDdEeFf");
    assert_eq!(g.call("UuidFromStringW", &[p, out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), 0x6677445500112233);
    assert_eq!(g.memory.read_u64(out + 8).unwrap(), 0xffeeddccbbaa9988);
    assert_eq!(g.call("UuidFromStringW", &[0, out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), 0);
    assert_eq!(g.memory.read_u64(out + 8).unwrap(), 0);
}
#[test]
fn uuid_rejects_malformed_inputs() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let out = p + 256;
    for s in [
        "",
        "00112233-4455-6677-8899-aabbccddeefg",
        "00112233+4455-6677-8899-aabbccddeeff",
        "00112233-4455-6677-8899-aabbccddeeff0",
    ] {
        put(&mut g, p, s);
        assert_eq!(g.call("UuidFromStringW", &[p, out]), 1705);
    }
}
#[test]
fn uuid_binding_is_non_stub() {
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    assert!(
        r.binding("rpcrt4.dll", "UuidFromStringW")
            .is_some_and(|b| b.status != ServiceStatus::Stub)
    );
}
