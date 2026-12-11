// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, routine};
const RPC: &str = "rpcrt4.dll";
const USER: &str = "user32.dll";
const K: &str = "kernel32.dll";
const CALLS: &[(&str, &str)] = &[
    (RPC, "RpcBindingFromStringBindingW"),
    (RPC, "RpcBindingFree"),
    (RPC, "RpcBindingSetAuthInfoExW"),
    (RPC, "RpcServerInqCallAttributesW"),
    (USER, "SetWindowsHookExW"),
    (USER, "UnhookWindowsHookEx"),
    (USER, "PeekMessageW"),
    (USER, "PostThreadMessageW"),
    (K, "GetCurrentThreadId"),
    (K, "GetLastError"),
];
#[test]
fn rpc_binding_auth_contract() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let out = p + 128;
    let text: Vec<u8> = "ncacn_ip_tcp:localhost[1234]"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(p, &text).unwrap();
    assert_eq!(g.call("RpcBindingFromStringBindingW", &[p, out]), 0);
    let h = g.u64_at(out);
    assert_ne!(h, 0);
    assert_eq!(
        g.call("RpcBindingSetAuthInfoExW", &[h, 0, 1, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        g.call("RpcBindingSetAuthInfoExW", &[h, 0, 6, 10, 0, 0, 0]),
        1747
    );
    assert_eq!(
        g.call("RpcBindingSetAuthInfoExW", &[h, 0, 6, 0, 0, 0, 0]),
        1748
    );
    assert_eq!(
        g.call("RpcBindingSetAuthInfoExW", &[h, 0, 1, 0, p, 0, 0]),
        1749
    );
    assert_eq!(g.call("RpcBindingFree", &[out]), 0);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(
        g.call("RpcBindingSetAuthInfoExW", &[h, 0, 1, 0, 0, 0, 0]),
        1702
    );
}
#[test]
fn absent_server_call_does_not_publish_identity() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let mut bytes = [0xA5u8; 128];
    bytes[..4].copy_from_slice(&2u32.to_le_bytes());
    g.memory.write_bytes(p, &bytes).unwrap();
    assert_eq!(g.call("RpcServerInqCallAttributesW", &[0, p]), 1725);
    assert_eq!(g.call("RpcServerInqCallAttributesW", &[123, p]), 1702);
    let mut actual = [0u8; 128];
    g.memory.read_bytes(p, &mut actual).unwrap();
    assert_eq!(actual, bytes);
}
#[test]
fn local_message_hook_runs_and_unhooks() {
    // Callback: mov dword ptr [r8+8], 0x456; xor eax,eax; ret.
    // It changes only the synthetic MSG delivered by this guest.
    let mut g = Guest::new(
        CALLS,
        &[vec![
            0x41, 0xc7, 0x40, 0x08, 0x56, 0x04, 0, 0, 0x31, 0xc0, 0xc3,
        ]],
    );
    let p = SCRATCH;
    let tid = g.call("GetCurrentThreadId", &[]);
    assert_ne!(tid, 0);
    assert_eq!(g.call("PeekMessageW", &[p, 0, 0, 0, 1]), 0);
    assert_eq!(g.call("SetWindowsHookExW", &[3, routine(0), 0, 0]), 0);
    assert_eq!(g.call("SetWindowsHookExW", &[3, routine(0), 0, tid + 4]), 0);
    let hook = g.call("SetWindowsHookExW", &[3, routine(0), 0, tid]);
    assert_ne!(hook, 0);
    assert_eq!(g.call("PostThreadMessageW", &[tid, 0x401, 0, 0]), 1);
    assert_eq!(g.call("PeekMessageW", &[p, 0, 0, 0, 1]), 1);
    assert_eq!(g.u32_at(p + 8), 0x456);
    assert_eq!(g.call("UnhookWindowsHookEx", &[hook]), 1);
    assert_eq!(g.call("UnhookWindowsHookEx", &[hook]), 0);
    assert_eq!(g.error(), 1404);
    assert_eq!(g.call("PostThreadMessageW", &[tid, 0x401, 0, 0]), 1);
    assert_eq!(g.call("PeekMessageW", &[p, 0, 0, 0, 1]), 1);
    assert_eq!(g.u32_at(p + 8), 0x401);
}
