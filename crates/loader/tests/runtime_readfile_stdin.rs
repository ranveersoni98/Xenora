// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for `ReadFile` on the standard input handle.
//! Microsoft's public contract: a program reads its redirected standard
//! input with `ReadFile(GetStdHandle(STD_INPUT_HANDLE), ...)` exactly as
//! through any other input handle. The captured input bytes are finite, so
//! a read past their end reports zero transferred, as end of file does.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "GetStdHandle"),
    (KERNEL32, "ReadFile"),
];

const BUFFER: u64 = SCRATCH + 0x100;
const COUNT: u64 = SCRATCH + 0x300;
const STD_INPUT_HANDLE: u64 = 0xFFFF_FFF6; // (DWORD)-10

#[test]
fn readfile_reads_the_redirected_standard_input() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.state.set_standard_input(b"config=one\r\nnext=two\n");

    let handle = guest.call("GetStdHandle", &[STD_INPUT_HANDLE]);
    assert_ne!(handle, 0);
    assert_ne!(handle, u64::MAX);

    // A first read takes bytes in order; the count is the honest transfer.
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 8, COUNT, 0]), 1);
    assert_eq!(guest.u32_at(COUNT), 8);
    // Text mode was applied when the input was captured: CR LF became LF.
    let mut bytes = [0u8; 8];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(&bytes, b"config=o");

    // The rest of the input follows on the next read, in order.
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 64, COUNT, 0]), 1);
    let rest = guest.u32_at(COUNT) as usize;
    assert_eq!(rest, 12);
    let mut bytes = [0u8; 12];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(&bytes, b"ne\nnext=two\n");

    // Past the finite captured input the read reports end of file.
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 8, COUNT, 0]), 1);
    assert_eq!(guest.u32_at(COUNT), 0);
}

#[test]
fn readfile_stdin_honors_a_null_count_pointer() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.state.set_standard_input(b"abc");
    let handle = guest.call("GetStdHandle", &[STD_INPUT_HANDLE]);
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 3, 0, 0]), 0);
}
