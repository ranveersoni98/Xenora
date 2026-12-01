// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime tests for the first bounded overlapped file/IOCP layer.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "CreateFileW"),
    (KERNEL32, "CreateFileA"),
    (KERNEL32, "CreateIoCompletionPort"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "GetQueuedCompletionStatus"),
    (KERNEL32, "SetFilePointerEx"),
    (KERNEL32, "CloseHandle"),
];

const GENERIC_READ: u64 = 0x8000_0000;
const GENERIC_WRITE: u64 = 0x4000_0000;
const CREATE_ALWAYS: u64 = 2;
const FILE_FLAG_OVERLAPPED: u64 = 0x4000_0000;
const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_NOT_SUPPORTED: u64 = 50;

fn wide(guest: &mut Guest, text: &str, at: u64) -> u64 {
    let units: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(at, &units).unwrap();
    at
}

fn overlapped(guest: &mut Guest, at: u64, offset: u64) -> u64 {
    for index in 0..4u64 {
        guest.memory.write_u64(at + 8 * index, 0).unwrap();
    }
    guest.memory.write_u64(at + 16, offset).unwrap();
    at
}

fn create_overlapped(guest: &mut Guest, name: &str, flags: u64) -> u64 {
    let path = wide(guest, name, SCRATCH);
    guest.call(
        "CreateFileW",
        &[
            path,
            GENERIC_READ | GENERIC_WRITE,
            3,
            0,
            CREATE_ALWAYS,
            flags,
            0,
        ],
    )
}

fn dequeue(guest: &mut Guest, port: u64, out: u64) -> (u32, u64, u64) {
    assert_eq!(
        guest.call(
            "GetQueuedCompletionStatus",
            &[port, out, out + 8, out + 16, 0]
        ),
        1
    );
    (
        guest.u32_at(out),
        guest.u64_at(out + 8),
        guest.u64_at(out + 16),
    )
}

#[test]
fn overlapped_file_transfers_use_offsets_and_complete_through_iocp() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let file = create_overlapped(&mut guest, "overlapped.bin", FILE_FLAG_OVERLAPPED);
    assert_ne!(file, INVALID_HANDLE_VALUE);
    let port = guest.call("CreateIoCompletionPort", &[file, 0, 0xABC, 0]);
    assert_ne!(port, 0);
    assert_ne!(port, INVALID_HANDLE_VALUE);

    let write_one = SCRATCH + 0x200;
    let write_two = SCRATCH + 0x210;
    let read_buffer = SCRATCH + 0x220;
    let count = SCRATCH + 0x240;
    guest.memory.write_bytes(write_one, b"wxyz").unwrap();
    guest.memory.write_bytes(write_two, b"abcd").unwrap();
    let ov1 = overlapped(&mut guest, SCRATCH + 0x300, 8);
    let ov2 = overlapped(&mut guest, SCRATCH + 0x340, 0);
    let ov3 = overlapped(&mut guest, SCRATCH + 0x380, 2);

    // The first explicit-offset write extends the file. The second then writes
    // before it; neither moves the synchronous file position.
    assert_eq!(
        guest.call("WriteFile", &[file, write_one, 4, count, ov1]),
        1
    );
    assert_eq!(guest.u32_at(count), 4);
    assert_eq!(
        guest.call("WriteFile", &[file, write_two, 4, count, ov2]),
        1
    );
    assert_eq!(guest.u32_at(count), 4);

    // A null byte-count output is valid for an overlapped operation. The read
    // still completes immediately here and its packet carries the byte count.
    assert_eq!(guest.call("ReadFile", &[file, read_buffer, 8, 0, ov3]), 1);
    let mut expected = Vec::new();
    expected.extend_from_slice(b"cd\0\0\0\0wx");
    let mut actual = vec![0; 8];
    guest.memory.read_bytes(read_buffer, &mut actual).unwrap();
    assert_eq!(actual, expected);

    // Packets are FIFO and carry byte count, completion key and the exact
    // overlapped pointer supplied by the initiating call.
    let out = SCRATCH + 0x400;
    assert_eq!(dequeue(&mut guest, port, out), (4, 0xABC, ov1));
    assert_eq!(dequeue(&mut guest, port, out), (4, 0xABC, ov2));
    assert_eq!(dequeue(&mut guest, port, out), (8, 0xABC, ov3));

    // None of the explicit-offset operations moved the synchronous position.
    let position_out = SCRATCH + 0x480;
    assert_eq!(
        guest.call("SetFilePointerEx", &[file, 0, position_out, 1]),
        1
    );
    assert_eq!(guest.u64_at(position_out), 0);

    assert_eq!(guest.call("CloseHandle", &[file]), 1);
    assert_eq!(guest.call("CloseHandle", &[port]), 1);
}

#[test]
fn overlapped_file_boundaries_are_explicit_errors() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let synchronous = create_overlapped(&mut guest, "sync.bin", 0);
    assert_ne!(synchronous, INVALID_HANDLE_VALUE);
    assert_eq!(
        guest.call("CreateIoCompletionPort", &[synchronous, 0, 1, 0]),
        0
    );
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);
    assert_eq!(guest.call("CloseHandle", &[synchronous]), 1);

    let file = create_overlapped(&mut guest, "boundaries.bin", FILE_FLAG_OVERLAPPED);
    assert_ne!(file, INVALID_HANDLE_VALUE);
    let source = SCRATCH + 0x200;
    let count = SCRATCH + 0x240;
    guest.memory.write_bytes(source, b"test").unwrap();
    let ov = overlapped(&mut guest, SCRATCH + 0x300, 0);

    // Association is mandatory in this first layer because there is no pending
    // operation table, event signaling or GetOverlappedResult.
    assert_eq!(guest.call("WriteFile", &[file, source, 4, count, ov]), 0);
    assert_eq!(guest.error(), ERROR_NOT_SUPPORTED);

    let port = guest.call("CreateIoCompletionPort", &[file, 0, 7, 0]);
    assert_ne!(port, 0);
    assert_eq!(guest.call("CreateIoCompletionPort", &[file, port, 8, 0]), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);
    assert_eq!(guest.call("CreateIoCompletionPort", &[file, 0, 9, 0]), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);

    // An overlapped file object requires the explicit-offset structure.
    assert_eq!(guest.call("WriteFile", &[file, source, 4, count, 0]), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);

    // Event signaling is outside this IOCP-only slice.
    guest.memory.write_u64(ov + 24, 1).unwrap();
    assert_eq!(guest.call("WriteFile", &[file, source, 4, count, ov]), 0);
    assert_eq!(guest.error(), ERROR_NOT_SUPPORTED);

    // Clearing the event field makes the same structure usable again.
    guest.memory.write_u64(ov + 24, 0).unwrap();
    assert_eq!(guest.call("WriteFile", &[file, source, 4, count, ov]), 1);
    assert_eq!(dequeue(&mut guest, port, SCRATCH + 0x400), (4, 7, ov));

    assert_eq!(guest.call("CloseHandle", &[file]), 1);
    assert_eq!(guest.call("CloseHandle", &[port]), 1);
}

#[test]
fn narrow_open_preserves_overlapped_completion() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.memory.write_bytes(SCRATCH, b"narrow.bin\0").unwrap();
    let file = guest.call(
        "CreateFileA",
        &[
            SCRATCH,
            GENERIC_READ | GENERIC_WRITE,
            3,
            0,
            CREATE_ALWAYS,
            FILE_FLAG_OVERLAPPED,
            0,
        ],
    );
    assert_ne!(file, INVALID_HANDLE_VALUE);
    let port = guest.call("CreateIoCompletionPort", &[file, 0, 0x123, 0]);
    assert_ne!(port, 0);
    let data = SCRATCH + 0x200;
    let count = SCRATCH + 0x240;
    guest.memory.write_bytes(data, b"abc").unwrap();
    let ov = overlapped(&mut guest, SCRATCH + 0x300, 4);
    assert_eq!(guest.call("WriteFile", &[file, data, 3, count, ov]), 1);
    assert_eq!(guest.u32_at(count), 3);
    assert_eq!(dequeue(&mut guest, port, SCRATCH + 0x400), (3, 0x123, ov));
    assert_eq!(guest.call("CloseHandle", &[file]), 1);
    assert_eq!(guest.call("CloseHandle", &[port]), 1);
}
