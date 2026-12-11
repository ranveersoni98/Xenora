// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const K: &str = "kernel32.dll";
const CALLS: &[(&str, &str)] = &[
    (K, "CreateFileMappingW"),
    (K, "CreateFileMappingA"),
    ("api-ms-win-core-memory-l1-1-0.dll", "OpenFileMappingW"),
    (K, "MapViewOfFile"),
    (K, "UnmapViewOfFile"),
    (K, "CloseHandle"),
    (K, "GetLastError"),
    (K, "CreateEventW"),
];
fn wide(g: &mut Guest, p: u64, s: &str) {
    g.memory
        .write_bytes(
            p,
            &s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
}
#[test]
fn named_mapping_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    wide(&mut g, p, "phoenix-map");
    assert_eq!(g.call("OpenFileMappingW", &[2, 0, p]), 0);
    assert_eq!(g.error(), 2);
    let a = g.call("CreateFileMappingW", &[u64::MAX, 0, 4, 0, 4096, p]);
    assert_ne!(a, 0);
    let b = g.call("OpenFileMappingW", &[2, 0, p]);
    assert_ne!(b, 0);
    assert_ne!(a, b);
    let c = g.call("CreateFileMappingW", &[u64::MAX, 0, 4, 0, 8192, p]);
    assert_ne!(c, 0);
    assert_eq!(g.error(), 183);
    assert_eq!(g.call("OpenFileMappingW", &[4, 0, p]), 0);
    assert_eq!(g.error(), 50);
    let view = g.call("MapViewOfFile", &[a, 2, 0, 0, 0]);
    assert_ne!(view, 0);
    g.memory.write_u64(view, 0x12345678).unwrap();
    assert_eq!(g.call("UnmapViewOfFile", &[view]), 1);
    let other = g.call("MapViewOfFile", &[b, 2, 0, 0, 0]);
    assert_ne!(other, 0);
    assert_eq!(g.u64_at(other), 0x12345678);
    assert_eq!(g.call("UnmapViewOfFile", &[other]), 1);
    for h in [a, b, c] {
        assert_eq!(g.call("CloseHandle", &[h]), 1);
    }
    assert_eq!(g.call("OpenFileMappingW", &[2, 0, p]), 0);
    assert_eq!(g.error(), 2);
}
#[test]
fn namespace_and_ansi() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    wide(&mut g, p, "shared-name");
    g.memory.write_bytes(p + 128, b"shared-name\0").unwrap();
    let e = g.call("CreateEventW", &[0, 0, 0, p]);
    assert_ne!(e, 0);
    assert_eq!(
        g.call("CreateFileMappingW", &[u64::MAX, 0, 4, 0, 4096, p]),
        0
    );
    assert_eq!(g.error(), 6);
    assert_eq!(g.call("CloseHandle", &[e]), 1);
    let h = g.call("CreateFileMappingA", &[u64::MAX, 0, 4, 0, 4096, p + 128]);
    assert_ne!(h, 0);
    assert_eq!(g.call("CreateEventW", &[0, 0, 0, p]), 0);
    assert_eq!(g.error(), 6);
    let h2 = g.call("OpenFileMappingW", &[2, 0, p]);
    assert_ne!(h2, 0);
    assert_eq!(g.call("CloseHandle", &[h2]), 1);
    assert_eq!(g.call("CloseHandle", &[h]), 1);
}
