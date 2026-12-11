// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::{Guest, SCRATCH};
use xenora_loader::{ExitReason, MockClock, ServicesState};
const CALLS: &[(&str, &str)] = &[("rpcrt4.dll", "NdrClientCall3")];
const IID: [u8; 20] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 1, 0, 0, 0,
];
const SYNTAX: [u8; 20] = [
    4, 0x5d, 0x88, 0x8a, 0xeb, 0x1c, 0xc9, 0x11, 0x9f, 0xe8, 8, 0, 0x2b, 0x10, 0x48, 0x60, 2, 0, 0,
    0,
];
fn setup(g: &mut Guest) {
    let p = SCRATCH;
    // Original scalar RPC metadata: binding, two unsigned arguments, return.
    g.memory.write_u64(p, p + 64).unwrap();
    g.memory.write_u64(p + 32, 1).unwrap();
    g.memory.write_u64(p + 40, p + 192).unwrap();
    g.memory.write_u64(p + 64, p + 96).unwrap();
    g.memory.write_u32(p + 96, 96).unwrap();
    g.memory.write_bytes(p + 100, &IID).unwrap();
    g.memory.write_bytes(p + 120, &SYNTAX).unwrap();
    g.memory.write_bytes(p + 192, &SYNTAX).unwrap();
    g.memory.write_u64(p + 224, p + 320).unwrap();
    g.memory.write_u64(p + 232, p + 288).unwrap();
    g.memory.write_u16(p + 288, 0).unwrap();
    g.memory
        .write_bytes(
            p + 320,
            &[
                0, 0x40, 0, 0, 32, 0, 0x32, 0, 0, 0, 8, 0, 4, 0, 4, 3, 0x48, 0, 8, 0, 9, 0, 0x48,
                0, 16, 0, 9, 0, 0x70, 0, 24, 0, 9, 0,
            ],
        )
        .unwrap();
}
#[test]
fn scalar_rpc_marshals_and_returns_provider_value() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let h = state
        .provision_local_ndr32_213(IID, 0, move |wire| {
            assert_eq!(wire, &[21, 0, 0, 0, 34, 0, 0, 0]);
            count.fetch_add(1, Ordering::SeqCst);
            let x = u32::from_le_bytes(wire[..4].try_into().unwrap());
            let y = u32::from_le_bytes(wire[4..].try_into().unwrap());
            Ok((x + y).to_le_bytes().to_vec())
        })
        .unwrap();
    let mut g = Guest::with_state(CALLS, &[], state);
    setup(&mut g);
    assert_eq!(g.call("NdrClientCall3", &[SCRATCH, 0, 0, h, 21, 34]), 55);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // A different binding cannot invoke this endpoint.
    let (_, reason) = g.run("NdrClientCall3", &[SCRATCH, 0, 0, h + 1, 21, 34]);
    assert_ne!(reason, ExitReason::Halt);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
#[test]
fn no_endpoint_or_unknown_format_does_not_return_success() {
    let mut g = Guest::new(CALLS, &[]);
    setup(&mut g);
    let (_, reason) = g.run("NdrClientCall3", &[SCRATCH, 0, 0, 1, 21, 34]);
    assert_ne!(reason, ExitReason::Halt);
    let mut g = Guest::new(CALLS, &[]);
    setup(&mut g);
    g.memory.write_u8(SCRATCH + 334, 0x44).unwrap();
    let (_, reason) = g.run("NdrClientCall3", &[SCRATCH, 0, 0, 1, 21, 34]);
    assert_ne!(reason, ExitReason::Halt);
}
