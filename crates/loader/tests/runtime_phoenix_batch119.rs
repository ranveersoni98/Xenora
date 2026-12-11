// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
const IMPORTS: &[(&str, &str)] = &[
    (P, "_o_malloc"),
    (P, "_o_realloc"),
    (P, "_o_free"),
    (P, "_o__aligned_malloc"),
    (P, "_o__aligned_free"),
    (P, "_o_strcpy_s"),
    (P, "_o_strncpy_s"),
    (P, "_o_wcscpy_s"),
    (P, "_o__ultow_s"),
    (P, "_o__errno"),
    (P, "_o__mktime64"),
    ("user32.dll", "GetWindowThreadProcessId"),
    ("user32.dll", "GetWindowLongW"),
    ("user32.dll", "SetWindowLongPtrW"),
    ("user32.dll", "EnumWindows"),
    ("kernel32.dll", "GetLastError"),
];
#[test]
fn private_heap_realloc_and_alignment() {
    let mut g = Guest::new(IMPORTS, &[]);
    let p = g.call("_o_malloc", &[16]);
    assert_ne!(p, 0);
    g.memory.write_u64(p, 0x123456789abcdef0).unwrap();
    let q = g.call("_o_realloc", &[p, 8192]);
    assert_ne!(q, 0);
    assert_eq!(g.memory.read_u64(q).unwrap(), 0x123456789abcdef0);
    g.call("_o_free", &[q]);
    let aligned = g.call("_o__aligned_malloc", &[64, 8192]);
    assert_ne!(aligned, 0);
    assert_eq!(aligned % 8192, 0);
    g.call("_o__aligned_free", &[aligned]);
}
#[test]
fn secure_strings_and_integer_format() {
    let mut g = Guest::new(IMPORTS, &[]);
    let src = SCRATCH;
    let dst = SCRATCH + 128;
    g.memory.write_bytes(src, b"abcdef\0").unwrap();
    assert_eq!(g.call("_o_strcpy_s", &[dst, 16, src]), 0);
    assert_eq!(g.memory.read_u8(dst + 5).unwrap(), b'f');
    assert_eq!(g.call("_o_strncpy_s", &[dst, 4, src, u64::MAX]), 80);
    assert_eq!(g.memory.read_u8(dst + 2).unwrap(), b'c');
    assert_eq!(g.memory.read_u8(dst + 3).unwrap(), 0);
    for (i, u) in [65u16, 66, 0].into_iter().enumerate() {
        g.memory.write_u16(src + 2 * i as u64, u).unwrap();
    }
    assert_eq!(g.call("_o_wcscpy_s", &[dst, 8, src]), 0);
    assert_eq!(g.memory.read_u16(dst + 2).unwrap(), 66);
    assert_eq!(g.call("_o__ultow_s", &[255, dst, 16, 16]), 0);
    assert_eq!(g.memory.read_u16(dst).unwrap(), 102);
    assert_eq!(g.memory.read_u16(dst + 2).unwrap(), 102);
    assert_eq!(g.memory.read_u16(dst + 4).unwrap(), 0);
}
#[test]
fn invalid_window_and_empty_desktop() {
    let mut g = Guest::new(IMPORTS, &[]);
    g.memory.write_u32(SCRATCH, 0xfeed).unwrap();
    assert_eq!(g.call("GetWindowThreadProcessId", &[0xdead, SCRATCH]), 0);
    assert_eq!(g.call("GetLastError", &[]), 1400);
    assert_eq!(g.memory.read_u32(SCRATCH).unwrap(), 0xfeed);
    assert_eq!(
        g.call("GetWindowLongW", &[0xdead, (-16i32) as u32 as u64]),
        0
    );
    assert_eq!(g.call("GetLastError", &[]), 1400);
    assert_eq!(
        g.call("SetWindowLongPtrW", &[0xdead, (-21i32) as u32 as u64, 9]),
        0
    );
    assert_eq!(g.call("GetLastError", &[]), 1400);
    // An empty guest desktop makes no callback, even with a nonzero callback address.
    assert_eq!(g.call("EnumWindows", &[0xdead, 0]), 1);
}
