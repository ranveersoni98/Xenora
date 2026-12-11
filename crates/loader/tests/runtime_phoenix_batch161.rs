// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{BASE, Guest, SCRATCH, routine};
const I: &[(&str, &str)] = &[
    (
        "api-ms-win-eventing-classicprovider-l1-1-0.dll",
        "TraceMessage",
    ),
    ("nsi.dll", "NsiGetAllParameters"),
    ("dxgi.dll", "CreateDXGIFactory2"),
    (
        "api-ms-win-core-delayload-l1-1-0.dll",
        "DelayLoadFailureHook",
    ),
    (
        "api-ms-win-core-delayload-l1-1-1.dll",
        "ResolveDelayLoadedAPI",
    ),
    ("kernel32.dll", "GetModuleHandleA"),
    ("kernel32.dll", "GetProcAddress"),
];
#[test]
fn classic_trace_records_exact_payload_and_refuses_unknown_sessions() {
    let mut g = Guest::new(I, &[]);
    let guid = SCRATCH;
    let data = SCRATCH + 32;
    g.memory.write_bytes(guid, &[0x17; 16]).unwrap();
    g.memory.write_bytes(data, b"trace").unwrap();
    assert_eq!(g.call("TraceMessage", &[12, 3, guid, 4, data, 5, 0, 0]), 6);
    assert!(g.state.provision_classic_trace(12, 2));
    assert_eq!(g.call("TraceMessage", &[12, 3, guid, 4, data, 5, 0, 0]), 0);
    let rows = g.state.drain_classic_trace(12);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, [0x17; 16]);
    assert_eq!(rows[0].2, 4);
    assert_eq!(rows[0].3, b"trace");
    assert_eq!(rows[0].4, 1);
}
#[test]
fn nsi_returns_real_provisioned_row_and_leaves_invalid_output_unchanged() {
    let mut g = Guest::new(I, &[]);
    let mut id = [0u8; 24];
    id[..2].copy_from_slice(&24u16.to_le_bytes());
    id[4..8].copy_from_slice(&1u32.to_le_bytes());
    let key = SCRATCH + 32;
    let rw = SCRATCH + 64;
    let dy = SCRATCH + 96;
    let fixed = SCRATCH + 128;
    g.memory.write_bytes(SCRATCH, &id).unwrap();
    g.memory.write_bytes(key, b"key").unwrap();
    let args = [1, SCRATCH, 5, key, 3, rw, 2, dy, 3, fixed, 4];
    assert_eq!(g.call("NsiGetAllParameters", &args), 1168);
    assert!(
        g.state
            .provision_nsi_row(id, 5, b"key", b"rw", b"dyn", b"stat")
    );
    let mut bad = args;
    bad[10] = 3;
    assert_eq!(g.call("NsiGetAllParameters", &bad), 87);
    assert_eq!(g.memory.read_u16(rw).unwrap(), 0);
    assert_eq!(g.call("NsiGetAllParameters", &args), 0);
    let mut buf = [0; 4];
    g.memory.read_bytes(fixed, &mut buf).unwrap();
    assert_eq!(&buf, b"stat");
}
#[test]
fn delay_hook_returns_only_explicit_executable_guest_callback() {
    let mut g = Guest::new(I, &[vec![0xc3]]);
    g.memory.write_bytes(SCRATCH, b"test.dll\0").unwrap();
    g.memory.write_bytes(SCRATCH + 64, b"TestExport\0").unwrap();
    assert!(
        g.state
            .provision_delay_hook("TEST.DLL", "TestExport", routine(0))
    );
    assert_eq!(
        g.call("DelayLoadFailureHook", &[SCRATCH, SCRATCH + 64]),
        routine(0)
    );
}
#[test]
fn dxgi_bridge_dispatches_factory_query_interface() {
    // An authored guest QI witness writes the interface pointer, then returns S_OK.
    let code = vec![0x49, 0x89, 0x08, 0x31, 0xc0, 0xc3];
    let mut g = Guest::new(I, &[code]);
    let object = SCRATCH + 64;
    let table = SCRATCH + 128;
    let out = SCRATCH + 192;
    g.memory.write_u64(object, table).unwrap();
    g.memory.write_u64(table, routine(0)).unwrap();
    g.memory.write_u64(out, 99).unwrap();
    assert_eq!(g.call("CreateDXGIFactory2", &[0, SCRATCH, out]), 0x887a0004);
    assert_eq!(g.u64_at(out), 0);
    g.state.set_guest_dxgi_factory(Some(object));
    assert_eq!(g.call("CreateDXGIFactory2", &[0, SCRATCH, out]), 0);
    assert_eq!(g.u64_at(out), object);
}
#[test]
fn delay_descriptor_must_not_patch_memory_outside_an_image() {
    let mut g = Guest::new(I, &[]);
    g.memory
        .write_u64(SCRATCH + 64, 0x1122334455667788)
        .unwrap();
    let (_, reason) = g.run(
        "ResolveDelayLoadedAPI",
        &[BASE, SCRATCH, 0, 0, SCRATCH + 64, 0],
    );
    assert_eq!(reason, support::RUNTIME_LIMIT);
    assert_eq!(g.u64_at(SCRATCH + 64), 0x1122334455667788);
}
