// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for anonymous pipes. Expectations use Microsoft's
//! public contracts:
//! https://learn.microsoft.com/windows/win32/api/namedpipeapi/nf-namedpipeapi-createpipe
//! https://learn.microsoft.com/windows/win32/api/namedpipeapi/nf-namedpipeapi-peeknamedpipe
//!
//! A read of an empty pipe whose write end is still open fails with
//! ERROR_NOT_SUPPORTED: blocking would deadlock the only executor, which is a
//! Xenora subset policy, not Windows behavior.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";
const UCRTBASE: &str = "ucrtbase.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "CreatePipe"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "DuplicateHandle"),
    (KERNEL32, "PeekNamedPipe"),
    (KERNEL32, "CreateFileA"),
    (UCRTBASE, "_open_osfhandle"),
    (UCRTBASE, "_get_osfhandle"),
    (UCRTBASE, "_read"),
    (UCRTBASE, "_write"),
    (UCRTBASE, "_close"),
    (UCRTBASE, "_errno"),
];

const READ_END: u64 = SCRATCH;
const WRITE_END: u64 = SCRATCH + 8;
const BUFFER: u64 = SCRATCH + 0x100;
const COUNT: u64 = SCRATCH + 0x300;
const ERROR_ACCESS_DENIED: u64 = 5;
const ERROR_INVALID_HANDLE: u64 = 6;

fn pipe(guest: &mut Guest) -> (u64, u64) {
    assert_eq!(guest.call("CreatePipe", &[READ_END, WRITE_END, 0, 0]), 1);
    (guest.u64_at(READ_END), guest.u64_at(WRITE_END))
}

fn write(guest: &mut Guest, end: u64, bytes: &[u8]) -> u64 {
    guest.memory.write_bytes(BUFFER, bytes).unwrap();
    guest.call("WriteFile", &[end, BUFFER, bytes.len() as u64, COUNT, 0])
}

fn read(guest: &mut Guest, end: u64, count: u64) -> u64 {
    guest.call("ReadFile", &[end, BUFFER, count, COUNT, 0])
}

#[test]
fn bytes_written_to_a_pipe_read_back_in_order() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let (read_end, write_end) = pipe(&mut guest);
    assert_ne!(read_end, 0);
    assert_ne!(write_end, 0);
    assert_ne!(read_end, write_end);
    // Two writes stream their bytes in order; a short read takes the front.
    assert_eq!(write(&mut guest, write_end, b"abc"), 1);
    assert_eq!(write(&mut guest, write_end, b"defg"), 1);
    assert_eq!(read(&mut guest, read_end, 5), 1);
    assert_eq!(guest.u32_at(COUNT), 5);
    let mut bytes = [0; 5];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(&bytes, b"abcde");
    // The rest is still there for the next read.
    assert_eq!(read(&mut guest, read_end, 8), 1);
    assert_eq!(guest.u32_at(COUNT), 2);
    // Each end refuses the other's direction.
    assert_eq!(write(&mut guest, read_end, b"x"), 0);
    assert_eq!(read(&mut guest, write_end, 1), 0);
    assert_eq!(guest.call("CloseHandle", &[read_end]), 1);
    assert_eq!(guest.call("CloseHandle", &[write_end]), 1);
}

#[test]
fn closing_the_write_end_is_the_end_of_the_stream() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let (read_end, write_end) = pipe(&mut guest);
    assert_eq!(write(&mut guest, write_end, b"xy"), 1);
    assert_eq!(guest.call("CloseHandle", &[write_end]), 1);
    // What remains still drains, then reads answer zero bytes: the end.
    assert_eq!(read(&mut guest, read_end, 8), 1);
    assert_eq!(guest.u32_at(COUNT), 2);
    assert_eq!(read(&mut guest, read_end, 8), 1);
    assert_eq!(guest.u32_at(COUNT), 0);
    assert_eq!(guest.call("CloseHandle", &[read_end]), 1);
}

fn duplicate(guest: &mut Guest, handle: u64) -> u64 {
    const CURRENT_PROCESS: u64 = u64::MAX;
    const DUPLICATE_SAME_ACCESS: u64 = 2;
    const OUTPUT: u64 = SCRATCH + 16;
    assert_eq!(
        guest.call(
            "DuplicateHandle",
            &[
                CURRENT_PROCESS,
                handle,
                CURRENT_PROCESS,
                OUTPUT,
                0,
                0,
                DUPLICATE_SAME_ACCESS
            ],
        ),
        1
    );
    let duplicate = guest.u64_at(OUTPUT);
    assert_ne!(handle, duplicate);
    duplicate
}

#[test]
fn duplicate_reader_keeps_kernel_and_crt_writes_alive() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let (read_end, write_end) = pipe(&mut guest);
    let reader = duplicate(&mut guest, read_end);
    let crt_writer = duplicate(&mut guest, write_end);
    let writer_fd = guest.call("_open_osfhandle", &[crt_writer, 0x8000]) & 0xffff_ffff;
    assert_ne!(writer_fd, u32::MAX as u64);
    assert_eq!(guest.call("CloseHandle", &[read_end]), 1);

    assert_eq!(write(&mut guest, write_end, b"K"), 1);
    guest.memory.write_bytes(BUFFER, b"C").unwrap();
    assert_eq!(guest.call("_write", &[writer_fd, BUFFER, 1]), 1);
    assert_eq!(read(&mut guest, reader, 2), 1);
    assert_eq!(guest.u32_at(COUNT), 2);
    let mut bytes = [0; 2];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(&bytes, b"KC");

    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    assert_eq!(write(&mut guest, write_end, b"K"), 0);
    assert_eq!(guest.error(), 109); // ERROR_BROKEN_PIPE
    assert_eq!(
        guest.call("_write", &[writer_fd, BUFFER, 1]) & 0xffff_ffff,
        0xffff_ffff
    );
    let errno = guest.call("_errno", &[]);
    assert_eq!(guest.u32_at(errno), 32); // EPIPE
    assert_eq!(guest.call("_close", &[writer_fd]), 0);
    assert_eq!(guest.call("CloseHandle", &[write_end]), 1);
}

#[test]
fn closing_a_crt_writer_keeps_the_duplicated_writer_connected_until_its_close() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let (read_end, write_end) = pipe(&mut guest);
    let writer = duplicate(&mut guest, write_end);
    let writer_fd = guest.call("_open_osfhandle", &[write_end, 0x8000]) & 0xffff_ffff;
    assert_ne!(writer_fd, u32::MAX as u64);
    assert_eq!(guest.call("_close", &[writer_fd]), 0);

    // An empty connected pipe follows the runtime's nonblocking policy.
    assert_eq!(read(&mut guest, read_end, 1), 0);
    assert_eq!(guest.error(), 50); // ERROR_NOT_SUPPORTED
    assert_eq!(write(&mut guest, writer, b"Z"), 1);
    assert_eq!(guest.call("CloseHandle", &[writer]), 1);

    // The last close permits the buffered byte to drain, then reports EOF.
    assert_eq!(read(&mut guest, read_end, 1), 1);
    assert_eq!(guest.u32_at(COUNT), 1);
    assert_eq!(guest.memory.read_u8(BUFFER).unwrap(), b'Z');
    assert_eq!(read(&mut guest, read_end, 1), 1);
    assert_eq!(guest.u32_at(COUNT), 0);
    assert_eq!(guest.call("CloseHandle", &[read_end]), 1);
}

#[test]
fn peek_reports_without_taking() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let (read_end, write_end) = pipe(&mut guest);
    // Total bytes available at the fifth argument; the pipe keeps its bytes.
    const TOTAL: u64 = SCRATCH + 0x308;
    const COPIED: u64 = SCRATCH + 0x30c;
    const LEFT: u64 = SCRATCH + 0x310;
    // A live but empty pipe peeks successfully with zero everywhere:
    // polling with PeekNamedPipe is the canonical nonblocking idiom, and
    // ERROR_BROKEN_PIPE is reserved for a closed write end.
    for address in [TOTAL, COPIED, LEFT] {
        guest.memory.write_u32(address, u32::MAX).unwrap();
    }
    assert_eq!(
        guest.call("PeekNamedPipe", &[read_end, 0, 0, COPIED, TOTAL, LEFT]),
        1
    );
    assert_eq!(guest.u32_at(COPIED), 0);
    assert_eq!(guest.u32_at(TOTAL), 0);
    assert_eq!(guest.u32_at(LEFT), 0);
    assert_eq!(write(&mut guest, write_end, b"peek"), 1);
    assert_eq!(
        guest.call("PeekNamedPipe", &[read_end, 0, 0, 0, TOTAL, 0]),
        1
    );
    assert_eq!(guest.u32_at(TOTAL), 4);
    // With a 2-byte buffer the peek copies 2 and reports 2 bytes left.
    assert_eq!(
        guest.call("PeekNamedPipe", &[read_end, BUFFER, 2, COPIED, TOTAL, LEFT]),
        1
    );
    assert_eq!(guest.u32_at(COPIED), 2);
    assert_eq!(guest.u32_at(TOTAL), 4);
    assert_eq!(guest.u32_at(LEFT), 2);
    assert_eq!(read(&mut guest, read_end, 8), 1);
    assert_eq!(guest.u32_at(COUNT), 4, "the peek took nothing");
    // The write end cannot peek, and a file handle is not a pipe.
    assert_eq!(
        guest.call("PeekNamedPipe", &[write_end, 0, 0, 0, TOTAL, 0]),
        0
    );
    assert_eq!(
        guest.call("GetLastError", &[]) & 0xFFFF_FFFF,
        ERROR_ACCESS_DENIED
    );
    assert_eq!(guest.call("PeekNamedPipe", &[0xDEAD, 0, 0, 0, TOTAL, 0]), 0);
    assert_eq!(
        guest.call("GetLastError", &[]) & 0xFFFF_FFFF,
        ERROR_INVALID_HANDLE
    );
    assert_eq!(guest.call("CloseHandle", &[read_end]), 1);
    assert_eq!(guest.call("CloseHandle", &[write_end]), 1);
}

/// `_open_osfhandle` of a kernel file object: the CRT descriptor reads and
/// writes the same bytes at the same position the kernel handle tracks, as
/// spawn redirection needs when a file stands in for a pipe.
#[test]
fn osfhandle_wraps_a_kernel_file() {
    const NAME: u64 = SCRATCH + 0x400;
    const COUNT_AT: u64 = SCRATCH + 0x700;
    let mut guest = Guest::new(IMPORTS, &[]);
    // A file with content the kernel wrote.
    guest.memory.write_bytes(NAME, b"inter.bin\0").unwrap();
    let handle = guest.call("CreateFileA", &[NAME, 0x4000_0000, 3, 0, 2, 0, 0]);
    assert_ne!(handle, u64::MAX);
    guest.memory.write_bytes(BUFFER, b"interop!").unwrap();
    assert_eq!(
        guest.call("WriteFile", &[handle, BUFFER, 8, COUNT_AT, 0]),
        1
    );
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // Reopen for reading and writing and wrap the handle as a descriptor.
    let handle = guest.call("CreateFileA", &[NAME, 0xC000_0000, 3, 0, 3, 0, 0]);
    assert_ne!(handle, u64::MAX);
    let fd = guest.call("_open_osfhandle", &[handle, 0]) & 0xFFFF_FFFF;
    assert_ne!(fd as i32, -1);
    assert_eq!(guest.call("_get_osfhandle", &[fd]), handle);
    // Two bytes through the CRT, then the kernel reads on from the shared
    // position — one position, both worlds.
    assert_eq!(guest.call("_read", &[fd, BUFFER, 2]) & 0xFFFF_FFFF, 2);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(BUFFER, &mut verify).unwrap();
    assert_eq!(&verify[..2], b"in");
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 3, COUNT_AT, 0]), 1);
    assert_eq!(guest.u32_at(COUNT_AT), 3);
    guest.memory.read_bytes(BUFFER, &mut verify).unwrap();
    assert_eq!(&verify[..3], b"ter");
    // A CRT write lands where the kernel read ended, and the kernel
    // position climbs with it: one byte remains of the file afterwards.
    guest.memory.write_bytes(BUFFER, b"XY").unwrap();
    assert_eq!(guest.call("_write", &[fd, BUFFER, 2]) & 0xFFFF_FFFF, 2);
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 8, COUNT_AT, 0]), 1);
    assert_eq!(guest.u32_at(COUNT_AT), 1);
    guest.memory.read_bytes(BUFFER, &mut verify).unwrap();
    assert_eq!(&verify[..1], b"!");
    // The CRT owns the handle now: closing the descriptor closes it.
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("CloseHandle", &[handle]), 0);
    // And the content is what both worlds wrote, in order.
    let check = guest.call("CreateFileA", &[NAME, 0x8000_0000, 3, 0, 3, 0, 0]);
    assert_ne!(check, u64::MAX);
    assert_eq!(guest.call("ReadFile", &[check, BUFFER, 8, COUNT_AT, 0]), 1);
    assert_eq!(guest.u32_at(COUNT_AT), 8);
    guest.memory.read_bytes(BUFFER, &mut verify).unwrap();
    assert_eq!(&verify, b"interXY!");
    assert_eq!(guest.call("CloseHandle", &[check]), 1);
}

const PIPE_API: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "CreateNamedPipeA"),
    (KERNEL32, "WaitNamedPipeW"),
    (KERNEL32, "SetNamedPipeHandleState"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "CloseHandle"),
];

const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_FILE_NOT_FOUND: u64 = 2;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_BROKEN_PIPE: u64 = 109;
const ERROR_INVALID_NAME: u64 = 123;

fn wide(guest: &mut Guest, address: u64, text: &str) -> u64 {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    guest.memory.write_bytes(address, &bytes).unwrap();
    address
}

fn narrow(guest: &mut Guest, address: u64, text: &str) -> u64 {
    guest.memory.write_bytes(address, text.as_bytes()).unwrap();
    guest
        .memory
        .write_u8(address + text.len() as u64, 0)
        .unwrap();
    address
}

#[test]
fn named_pipe_server_instance_and_modes() {
    let mut guest = Guest::new(PIPE_API, &[]);
    let name_a = SCRATCH + 0x500;
    let name_w = SCRATCH + 0x700;
    let unknown_w = SCRATCH + 0x900;
    let mode = SCRATCH + 0xB00;
    narrow(&mut guest, name_a, r"\\.\pipe\xenora-subset");
    wide(&mut guest, name_w, r"\\.\pipe\xenora-subset");
    wide(&mut guest, unknown_w, r"\\.\pipe\xenora-absent");

    // An inbound server instance is created and becomes visible to
    // WaitNamedPipeW. Duplex is refused rather than half-modeled.
    let server = guest.call("CreateNamedPipeA", &[name_a, 1, 0, 1, 0, 0, 0, 0]);
    assert_ne!(server, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("WaitNamedPipeW", &[name_w, 0]), 1);

    // A second instance and a duplicate first instance fail explicitly.
    assert_eq!(
        guest.call("CreateNamedPipeA", &[name_a, 1, 0, 1, 0, 0, 0, 0]),
        INVALID_HANDLE_VALUE
    );
    assert_eq!(
        guest.call("GetLastError", &[]),
        50 // ERROR_NOT_SUPPORTED: one instance is the subset
    );
    assert_eq!(
        guest.call(
            "CreateNamedPipeA",
            &[name_a, 1 | 0x8_0000, 0, 1, 0, 0, 0, 0]
        ),
        INVALID_HANDLE_VALUE
    );
    assert_eq!(guest.call("GetLastError", &[]), ERROR_ACCESS_DENIED);
    // Duplex access needs a connected client; the subset refuses it.
    assert_eq!(
        guest.call("CreateNamedPipeA", &[name_a, 3, 0, 1, 0, 0, 0, 0]),
        INVALID_HANDLE_VALUE
    );
    assert_eq!(guest.call("GetLastError", &[]), 50);
    // A name outside the local pipe namespace is not a pipe at all.
    let foreign = SCRATCH + 0xE00;
    narrow(&mut guest, foreign, r"\\server\pipe\xenora");
    assert_eq!(
        guest.call("CreateNamedPipeA", &[foreign, 1, 0, 1, 0, 0, 0, 0]),
        INVALID_HANDLE_VALUE
    );
    assert_eq!(guest.call("GetLastError", &[]), ERROR_INVALID_NAME);

    // Unknown names report the documented lookup failure.
    assert_eq!(guest.call("WaitNamedPipeW", &[unknown_w, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), ERROR_FILE_NOT_FOUND);

    // Byte-type pipes cannot switch to message-read mode.
    guest.memory.write_u32(mode, 2).unwrap();
    assert_eq!(
        guest.call("SetNamedPipeHandleState", &[server, mode, 0, 0]),
        0
    );
    assert_eq!(guest.call("GetLastError", &[]), 50);

    guest.memory.write_u32(mode, 0).unwrap();
    assert_eq!(
        guest.call("SetNamedPipeHandleState", &[server, mode, 0, 0]),
        1
    );
    guest.memory.write_u32(mode, 3).unwrap();
    assert_eq!(
        guest.call("SetNamedPipeHandleState", &[server, mode, 0, 0]),
        0
    );
    assert_eq!(guest.call("GetLastError", &[]), ERROR_INVALID_PARAMETER);

    // A non-pipe handle is rejected.
    assert_eq!(guest.call("SetNamedPipeHandleState", &[0x1234, 0, 0, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), ERROR_INVALID_HANDLE);

    // An outbound server writes into a pipe with no reader and sees the
    // documented broken-pipe error instead of a silent success.
    let out_name = SCRATCH + 0xD00;
    narrow(&mut guest, out_name, r"\\.\pipe\xenora-outbound");
    let outbound = guest.call("CreateNamedPipeA", &[out_name, 2, 0, 1, 0, 0, 0, 0]);
    assert_ne!(outbound, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(BUFFER, b"payload").unwrap();
    assert_eq!(guest.call("WriteFile", &[outbound, BUFFER, 7, COUNT, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), ERROR_BROKEN_PIPE);
    assert_eq!(guest.call("CloseHandle", &[outbound]), 1);

    // Closing the last server handle removes the name.
    assert_eq!(guest.call("CloseHandle", &[server]), 1);
    assert_eq!(guest.call("WaitNamedPipeW", &[name_w, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), ERROR_FILE_NOT_FOUND);
}
