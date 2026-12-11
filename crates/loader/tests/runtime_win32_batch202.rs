// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::collections::BTreeMap;
use support::{Guest, SCRATCH};
const CALLS: &[(&str, &str)] = &[
    ("crypt32.dll", "CryptMsgGetParam"),
    ("crypt32.dll", "CryptMsgClose"),
    (
        "api-ms-win-shcore-stream-l1-1-0.dll",
        "SHCreateStreamOnFileW",
    ),
    ("kernel32.dll", "GetLastError"),
];
#[test]
fn message_lifecycle() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let h = g
        .state
        .provision_message202(BTreeMap::from([((2, 0), b"abc".to_vec())]))
        .unwrap();
    assert_eq!(g.call("CryptMsgGetParam", &[h, 2, 0, 0, p]), 1);
    assert_eq!(g.u32_at(p), 3);
    g.memory.write_u32(p, 1).unwrap();
    assert_eq!(g.call("CryptMsgGetParam", &[h, 2, 0, p + 32, p]), 0);
    assert_eq!(g.error(), 234);
    assert_eq!(g.u32_at(p), 3);
    assert_eq!(g.call("CryptMsgGetParam", &[h, 2, 0, p + 32, p]), 1);
    let mut b = [0; 3];
    g.memory.read_bytes(p + 32, &mut b).unwrap();
    assert_eq!(&b, b"abc");
    assert_eq!(g.call("CryptMsgClose", &[h]), 1);
    assert_eq!(g.call("CryptMsgGetParam", &[h, 2, 0, 0, p]), 0);
    assert_eq!(g.error(), 6);
}
#[test]
fn file_stream() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.state.set_spawn_image("c:\\fixture202.dat", b"hello");
    let path = "c:\\fixture202.dat"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    g.memory.write_bytes(p, &path).unwrap();
    assert_eq!(g.call("SHCreateStreamOnFileW", &[p, 0x40, p + 128]), 0);
    let obj = g.u64_at(p + 128);
    assert_ne!(obj, 0);
    let vt = g.u64_at(obj);
    assert_ne!(g.u64_at(vt + 24), 0);
    assert_eq!(
        g.call("SHCreateStreamOnFileW", &[p, 0x1001, p + 128]),
        0x80030001
    );
    assert_eq!(g.u64_at(p + 128), 0);
}
