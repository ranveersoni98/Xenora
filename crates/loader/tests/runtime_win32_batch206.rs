// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, THREAD_A, THREAD_B};
const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    (COM, "CoSwitchCallContext"),
    (COM, "CoGetCallContext"),
    ("combase.dll", "CoInitializeEx"),
    ("combase.dll", "CoUninitialize"),
    (
        "api-ms-win-shcore-stream-l1-1-0.dll",
        "SHCreateStreamOnFileW",
    ),
];
#[test]
fn context_switch_and_apartment_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.state.set_spawn_image("c:\\fixture206.dat", b"hello");
    let path = "c:\\fixture206.dat"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    g.memory.write_bytes(p, &path).unwrap();
    // IID_IUnknown: 00000000-0000-0000-C000-000000000046.
    g.memory
        .write_bytes(
            p + 256,
            &[0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46],
        )
        .unwrap();
    assert_eq!(g.call("CoSwitchCallContext", &[0, p + 144]), 0x800401f0);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("SHCreateStreamOnFileW", &[p, 0x40, p + 128]), 0);
    let obj = g.u64_at(p + 128);
    assert_ne!(obj, 0);
    assert_eq!(g.call("CoSwitchCallContext", &[obj, p + 144]), 0);
    assert_eq!(g.u64_at(p + 144), 0);
    assert_eq!(
        g.call("CoSwitchCallContext", &[0xdead, p + 144]),
        0x80004002
    );
    assert_eq!(g.call("CoGetCallContext", &[p + 256, p + 152]), 0);
    assert_eq!(g.u64_at(p + 152), obj);
    g.on(THREAD_B);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoGetCallContext", &[p + 256, p + 152]), 0x80004002);
    assert_eq!(g.u64_at(p + 152), 0);
    g.call("CoUninitialize", &[]);
    g.on(THREAD_A);
    assert_eq!(g.call("CoSwitchCallContext", &[0, p + 144]), 0);
    assert_eq!(g.u64_at(p + 144), obj);
    assert_eq!(g.call("CoGetCallContext", &[p + 256, p + 152]), 0x80004002);
    assert_eq!(g.call("CoSwitchCallContext", &[obj, p + 144]), 0);
    g.call("CoUninitialize", &[]);
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoGetCallContext", &[p + 256, p + 152]), 0x80004002);
    g.call("CoUninitialize", &[]);
}
