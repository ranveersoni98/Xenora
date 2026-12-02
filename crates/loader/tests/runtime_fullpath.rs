// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the full-path resolution of a machine whose
//! root is the synthetic one. Expectations use Microsoft's public contract:
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-getfullpathnamew
//!
//! A fresh synthetic guest starts with the root as its working directory.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetFullPathNameW"),
    (KERNEL32, "GetFullPathNameA"),
    (KERNEL32, "GetLastError"),
];

const INPUT: u64 = SCRATCH;
const BUFFER: u64 = SCRATCH + 0x200;

fn write_wide(guest: &mut Guest, at: u64, text: &str) {
    for (index, unit) in text.encode_utf16().enumerate() {
        guest.memory.write_u16(at + 2 * index as u64, unit).unwrap();
    }
    guest
        .memory
        .write_u16(at + 2 * text.encode_utf16().count() as u64, 0)
        .unwrap();
}

fn read_wide(guest: &Guest, at: u64, units: usize) -> String {
    let mut out = Vec::new();
    for index in 0..units {
        out.push(guest.u16_at(at + 2 * index as u64));
    }
    String::from_utf16(&out).unwrap()
}

#[test]
fn relative_names_resolve_against_the_root_in_both_widths() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // A relative input resolves against the root: there is no current
    // directory beyond it. The wide answer is the c:\ form in UTF-16.
    write_wide(&mut guest, INPUT, "game\\saves\\slot1.sav");
    let wide_len = guest.call("GetFullPathNameW", &[INPUT, 260, BUFFER, 0]);
    assert_ne!(wide_len, 0);
    assert_eq!(
        read_wide(&guest, BUFFER, wide_len as usize),
        "c:\\game\\saves\\slot1.sav"
    );
    // The narrow form answers the same path in bytes.
    guest
        .memory
        .write_bytes(INPUT, b"game\\saves\\slot1.sav\0")
        .unwrap();
    let narrow_len = guest.call("GetFullPathNameA", &[INPUT, 260, BUFFER, 0]);
    assert_eq!(narrow_len, "c:\\game\\saves\\slot1.sav".len() as u64);
    let mut bytes = vec![0u8; narrow_len as usize];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(bytes, b"c:\\game\\saves\\slot1.sav");
    // An absolute input round-trips.
    write_wide(&mut guest, INPUT, "c:\\already\\absolute.txt");
    let len = guest.call("GetFullPathNameW", &[INPUT, 260, BUFFER, 0]);
    assert_eq!(
        read_wide(&guest, BUFFER, len as usize),
        "c:\\already\\absolute.txt"
    );
    // A too-small buffer answers the required size counting the terminator,
    // and writes nothing.
    write_wide(&mut guest, INPUT, "x");
    guest.memory.write_bytes(BUFFER, &[0xa5; 16]).unwrap();
    let needed = guest.call("GetFullPathNameW", &[INPUT, 2, BUFFER, 0]);
    assert_eq!(needed, 5, "c:\\x is four characters plus the terminator");
    let mut untouched = [0; 16];
    guest.memory.read_bytes(BUFFER, &mut untouched).unwrap();
    assert_eq!(untouched, [0xa5; 16]);
    // Resolution canonicalizes the way the synthetic drive does: lowercase,
    // dot segments folded, forward slashes converted.
    write_wide(&mut guest, INPUT, "GAME/./Saves/../Saves/SLOT1.SAV");
    let len = guest.call("GetFullPathNameW", &[INPUT, 260, BUFFER, 0]);
    assert_eq!(
        read_wide(&guest, BUFFER, len as usize),
        "c:\\game\\saves\\slot1.sav"
    );
}

#[test]
fn invalid_names_fail_honestly() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // A null input pointer is an invalid name, not a crash.
    assert_eq!(guest.call("GetFullPathNameW", &[0, 260, BUFFER, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]) & 0xFFFF_FFFF, 123); // ERROR_INVALID_NAME
}
