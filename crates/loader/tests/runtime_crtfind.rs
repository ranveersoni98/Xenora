// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the CRT search services, the same snapshot the
//! kernel32 search hands out with the errno error channel and the mingw
//! `_finddata64i32_t` record layout. Expectations use the public mingw-w64
//! headers and Microsoft's documentation:
//! https://learn.microsoft.com/cpp/c-runtime-library/reference/findfirst-functions
//!
//! The one memory drive is a Xenora fact, not a Windows behavior.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";
const UCRT: &str = "ucrtbase.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileW"),
    (KERNEL32, "CreateDirectoryW"),
    (KERNEL32, "CloseHandle"),
    (UCRT, "_findfirst64i32"),
    (UCRT, "_findnext64i32"),
    (UCRT, "_findclose"),
    (UCRT, "_errno"),
];

const NAME: u64 = SCRATCH;
const DATA: u64 = SCRATCH + 0x300;
const GENERIC_WRITE: u64 = 0x4000_0000;
const CREATE_ALWAYS: u64 = 2;
const INVALID_HANDLE: u64 = u64::MAX;

fn wide(guest: &mut Guest, at: u64, text: &str) {
    for (index, unit) in text.encode_utf16().enumerate() {
        guest.memory.write_u16(at + 2 * index as u64, unit).unwrap();
    }
    guest
        .memory
        .write_u16(at + 2 * text.encode_utf16().count() as u64, 0)
        .unwrap();
}

fn errno(guest: &mut Guest) -> u32 {
    let slot = guest.call("_errno", &[]);
    guest.u32_at(slot)
}

fn create(guest: &mut Guest, name: &str) {
    wide(guest, NAME, name);
    let handle = guest.call(
        "CreateFileW",
        &[NAME, GENERIC_WRITE, 3, 0, CREATE_ALWAYS, 0, 0],
    );
    assert_ne!(handle, INVALID_HANDLE);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

fn name_at(guest: &Guest) -> String {
    let mut bytes = Vec::new();
    for index in 0..260u64 {
        let byte = guest.memory.read_u8(DATA + 36 + index).unwrap_or(0);
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).unwrap()
}

#[test]
fn the_crt_search_enumerates_the_sorted_entries_then_ends() {
    let mut guest = Guest::new(IMPORTS, &[]);
    wide(&mut guest, NAME, "c:\\dir");
    assert_eq!(guest.call("CreateDirectoryW", &[NAME, 0]), 1);
    create(&mut guest, "c:\\dir\\alpha.txt");
    create(&mut guest, "c:\\dir\\beta.txt");

    // The search is the same snapshot the kernel32 search hands out:
    // dot entries first in sorted order, then the real names.
    guest.memory.write_bytes(NAME, b"c:\\dir\\*\0").unwrap();
    let search = guest.call("_findfirst64i32", &[NAME, DATA]);
    assert_ne!(search, u64::MAX);
    assert_eq!(name_at(&guest), ".");
    assert_eq!(guest.u32_at(DATA), 0x10, "a directory");
    assert_eq!(guest.call("_findnext64i32", &[search, DATA]), 0);
    assert_eq!(name_at(&guest), "..");
    assert_eq!(guest.call("_findnext64i32", &[search, DATA]), 0);
    assert_eq!(name_at(&guest), "alpha.txt");
    assert_eq!(guest.u32_at(DATA) & 0x10, 0, "a file");
    assert_eq!(guest.call("_findnext64i32", &[search, DATA]), 0);
    assert_eq!(name_at(&guest), "beta.txt");
    // The end of the snapshot is -1 with ENOENT, the CRT error channel.
    assert_eq!(guest.call("_findnext64i32", &[search, DATA]), u64::MAX);
    assert_eq!(errno(&mut guest), 2, "ENOENT");
    assert_eq!(guest.call("_findclose", &[search]), 0);
    // A closed search is a bad handle: EBADF.
    assert_eq!(guest.call("_findclose", &[search]), u64::MAX);
    assert_eq!(errno(&mut guest), 9, "EBADF");
}

#[test]
fn a_search_that_finds_nothing_sets_enoent() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest
        .memory
        .write_bytes(NAME, b"c:\\absent-dir\\*\0")
        .unwrap();
    assert_eq!(guest.call("_findfirst64i32", &[NAME, DATA]), u64::MAX);
    let error = errno(&mut guest);
    assert!(
        error == 2 || error == 3,
        "ENOENT or the path form, got {error}"
    );
}
