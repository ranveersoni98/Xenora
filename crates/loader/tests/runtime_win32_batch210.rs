// SPDX-License-Identifier: GPL-3.0-or-later
//! Authored guest IUnknown/security objects; no external authentication.
mod support;
use support::{Guest, SCRATCH, THREAD_A, THREAD_B, routine};
const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    (COM, "CoSwitchCallContext"),
    (COM, "CoGetCallContext"),
    (COM, "CoImpersonateClient"),
    (COM, "CoRevertToSelf"),
    (COM, "CoSetProxyBlanket"),
    ("combase.dll", "CoInitializeEx"),
    ("combase.dll", "CoUninitialize"),
];
fn fixture() -> Guest {
    // QI: compare IID's first DWORD with object fixture's expected interface;
    // AddRef and store this on match, E_NOINTERFACE otherwise.
    let qi = vec![
        0x8b, 0x02, 0x3b, 0x41, 0x18, 0x75, 0x09, 0xff, 0x41, 0x08, 0x49, 0x89, 0x08, 0x31, 0xc0,
        0xc3, 0xb8, 0x02, 0x40, 0x00, 0x80, 0xc3,
    ];
    let add = vec![0xff, 0x41, 8, 0x8b, 0x41, 8, 0xc3];
    let rel = vec![0xff, 0x49, 8, 0xff, 0x41, 12, 0x8b, 0x41, 8, 0xc3];
    // Server methods deliberately deny impersonation and mark restoration.
    let imp = vec![0xc7, 0x41, 16, 1, 0, 0, 0, 0xb8, 5, 0, 7, 0x80, 0xc3];
    let revert = vec![0xc7, 0x41, 16, 2, 0, 0, 0, 0x31, 0xc0, 0xc3];
    // Capture all eight forwarded arguments, including five stack arguments.
    let mut blanket = vec![
        0x48, 0x89, 0x51, 0x20, 0x4c, 0x89, 0x41, 0x28, 0x4c, 0x89, 0x49, 0x30,
    ];
    for i in 0..5u8 {
        blanket.extend([
            0x48,
            0x8b,
            0x44,
            0x24,
            0x28 + 8 * i,
            0x48,
            0x89,
            0x41,
            0x38 + 8 * i,
        ]);
    }
    blanket.extend([0xb8, 5, 0, 7, 0x80, 0xc3]);
    Guest::new(CALLS, &[qi, add, rel, imp, revert, blanket])
}
fn object(g: &mut Guest, p: u64, table: u64, iid: u32, method4: usize, method5: usize) {
    g.memory.write_u64(p, table).unwrap();
    g.memory.write_u32(p + 8, 1).unwrap();
    g.memory.write_u32(p + 24, iid).unwrap();
    for (i, j) in [0, 1, 2, 3, method4, method5].into_iter().enumerate() {
        g.memory
            .write_u64(table + 8 * i as u64, routine(j))
            .unwrap();
    }
}
#[test]
fn security_delegates_and_releases() {
    let mut g = fixture();
    let p = SCRATCH;
    let server = p + 256;
    let client = p + 512;
    object(&mut g, server, p + 768, 0x13e, 3, 4);
    object(&mut g, client, p + 864, 0x13d, 5, 4);
    assert_eq!(g.call("CoImpersonateClient", &[]), 0x800401f0);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoImpersonateClient", &[]), 0x80004002);
    assert_eq!(g.call("CoRevertToSelf", &[]), 0x80004002);
    assert_eq!(g.call("CoSwitchCallContext", &[server, p + 128]), 0);
    assert_eq!(g.call("CoImpersonateClient", &[]), 0x80070005);
    assert_eq!(g.u32_at(server + 16), 1);
    assert_eq!(g.u32_at(server + 8), 1);
    assert_eq!(g.u32_at(server + 12), 1);
    assert_eq!(g.call("CoRevertToSelf", &[]), 0);
    assert_eq!(g.u32_at(server + 16), 2);
    assert_eq!(g.u32_at(server + 8), 1);
    assert_eq!(g.u32_at(server + 12), 2);
    let vals = [client, 10, 0, p + 32, 6, 2, 0, 0];
    assert_eq!(g.call("CoSetProxyBlanket", &vals), 0x80070005);
    for (i, v) in vals.into_iter().enumerate() {
        assert_eq!(g.u64_at(client + 32 + 8 * i as u64), v);
    }
    assert_eq!(g.u32_at(client + 8), 1);
    assert_eq!(g.u32_at(client + 12), 1);
    assert_eq!(
        g.call("CoSetProxyBlanket", &[server, 10, 0, 0, 6, 2, 0, 0]),
        0x80004002
    );
    assert_eq!(g.u32_at(server + 8), 1);
    assert_eq!(
        g.call("CoSetProxyBlanket", &[0, 0, 0, 0, 0, 0, 0, 0]),
        0x80070057
    );
    assert_eq!(
        g.call("CoSwitchCallContext", &[0xdead, p + 128]),
        0x80004002
    );
    g.on(THREAD_B);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoImpersonateClient", &[]), 0x80004002);
    g.call("CoUninitialize", &[]);
    g.on(THREAD_A);
    g.call("CoUninitialize", &[]);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoImpersonateClient", &[]), 0x80004002);
    g.call("CoUninitialize", &[]);
}
#[test]
fn call_context_returns_owned_interface() {
    let mut g = fixture();
    let p = SCRATCH;
    let server = p + 256;
    object(&mut g, server, p + 768, 0x13e, 3, 4);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoSwitchCallContext", &[server, p + 128]), 0);
    g.memory
        .write_bytes(
            p,
            &[0x3e, 1, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46],
        )
        .unwrap();
    assert_eq!(g.call("CoGetCallContext", &[p, p + 144]), 0);
    assert_eq!(g.u64_at(p + 144), server);
    assert_eq!(g.u32_at(server + 8), 2);
    g.memory.write_u32(p, 0x13d).unwrap();
    assert_eq!(g.call("CoGetCallContext", &[p, p + 144]), 0x80004002);
    assert_eq!(g.u64_at(p + 144), 0);
    assert_eq!(g.call("CoSwitchCallContext", &[0, p + 128]), 0);
    assert_eq!(g.u64_at(p + 128), server);
    g.call("CoUninitialize", &[]);
}
