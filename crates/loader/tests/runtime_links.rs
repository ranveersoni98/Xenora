// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the link creation services of the one drive.
//! Expectations use Microsoft's public contracts:
//! https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-createhardlinkw
//! https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-createsymboliclinkw
//!
//! The one memory drive is a Xenora fact, not a Windows behavior.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileW"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "CreateHardLinkW"),
    (KERNEL32, "CreateHardLinkA"),
    (KERNEL32, "CreateSymbolicLinkW"),
    (KERNEL32, "CreateSymbolicLinkA"),
    (KERNEL32, "DeviceIoControl"),
    (KERNEL32, "GetLastError"),
    (KERNEL32, "GetFileInformationByHandle"),
];

const NAME: u64 = SCRATCH;
const LINK: u64 = SCRATCH + 0x100;
const BUFFER: u64 = SCRATCH + 0x300;
const GENERIC_WRITE: u64 = 0x4000_0000;
const GENERIC_READ: u64 = 0x8000_0000;
const CREATE_ALWAYS: u64 = 2;
const OPEN_EXISTING: u64 = 3;
const INVALID_HANDLE: u64 = u64::MAX;
const FILE_FLAG_OPEN_REPARSE: u64 = 0x0020_0000;
const FSCTL_GET_REPARSE_POINT: u64 = 0x0009_00a8;

fn wide(guest: &mut Guest, at: u64, text: &str) {
    for (index, unit) in text.encode_utf16().enumerate() {
        guest.memory.write_u16(at + 2 * index as u64, unit).unwrap();
    }
    guest
        .memory
        .write_u16(at + 2 * text.encode_utf16().count() as u64, 0)
        .unwrap();
}

fn create(guest: &mut Guest, at: u64, name: &str) -> u64 {
    wide(guest, at, name);
    guest.call(
        "CreateFileW",
        &[at, GENERIC_WRITE, 3, 0, CREATE_ALWAYS, 0, 0],
    )
}

fn last_error(guest: &mut Guest) -> u64 {
    guest.call("GetLastError", &[]) & 0xFFFF_FFFF
}

#[test]
fn a_hard_link_names_the_same_file_and_refuses_the_documented_cases() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let target = create(&mut guest, NAME, "c:\\original.bin");
    assert_ne!(target, INVALID_HANDLE);
    guest.memory.write_bytes(BUFFER, b"payload!").unwrap();
    let mut written = [0u8; 4];
    assert_eq!(
        guest.call("WriteFile", &[target, BUFFER, 8, BUFFER + 0x40, 0]),
        1
    );
    guest
        .memory
        .read_bytes(BUFFER + 0x40, &mut written)
        .unwrap();
    assert_eq!(u32::from_le_bytes(written), 8);
    assert_eq!(guest.call("CloseHandle", &[target]), 1);

    // The link names the file the target names.
    wide(&mut guest, LINK, "c:\\linked.bin");
    wide(&mut guest, NAME, "c:\\original.bin");
    assert_eq!(guest.call("CreateHardLinkW", &[LINK, NAME, 0]), 1);
    // Reading through the link answers the same content.
    wide(&mut guest, NAME, "c:\\linked.bin");
    let view = guest.call(
        "CreateFileW",
        &[NAME, GENERIC_READ, 3, 0, OPEN_EXISTING, 0, 0],
    );
    assert_ne!(view, INVALID_HANDLE);
    let info = BUFFER + 0x80;
    assert_eq!(guest.call("GetFileInformationByHandle", &[view, info]), 1);
    assert_eq!(guest.u32_at(info + 28), 0x58414E4F);
    assert_eq!(guest.u32_at(info + 40), 2);
    let mut content = [0u8; 8];
    assert_eq!(
        guest.call("ReadFile", &[view, BUFFER, 8, BUFFER + 0x40, 0]),
        1
    );
    guest.memory.read_bytes(BUFFER, &mut content).unwrap();
    assert_eq!(&content, b"payload!");
    assert_eq!(guest.call("CloseHandle", &[view]), 1);

    // A second link over an existing name is refused.
    assert_eq!(guest.call("CreateHardLinkW", &[LINK, NAME, 0]), 0);
    assert_eq!(last_error(&mut guest), 183, "ERROR_ALREADY_EXISTS");
    // A missing target is the file-gone error.
    wide(&mut guest, LINK, "c:\\another.bin");
    wide(&mut guest, NAME, "c:\\absent.bin");
    assert_eq!(guest.call("CreateHardLinkW", &[LINK, NAME, 0]), 0);
    assert_eq!(last_error(&mut guest), 2, "ERROR_FILE_NOT_FOUND");
    // The narrow form links the same way.
    guest.memory.write_bytes(LINK, b"c:\\narrow.bin\0").unwrap();
    guest
        .memory
        .write_bytes(NAME, b"c:\\original.bin\0")
        .unwrap();
    assert_eq!(guest.call("CreateHardLinkA", &[LINK, NAME, 0]), 1);
}

#[test]
fn a_symbolic_link_stores_the_target_text_as_written() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let target = create(&mut guest, NAME, "c:\\real.bin");
    assert_ne!(target, INVALID_HANDLE);
    assert_eq!(guest.call("CloseHandle", &[target]), 1);

    // The link is created needing the target to exist no more than Windows does.
    wide(&mut guest, LINK, "c:\\sym.bin");
    wide(&mut guest, NAME, "c:\\real.bin");
    assert_eq!(guest.call("CreateSymbolicLinkW", &[LINK, NAME, 0]), 1);
    // The reparse read of a reparse-opened handle answers the target text.
    wide(&mut guest, NAME, "c:\\sym.bin");
    let reparse = guest.call(
        "CreateFileW",
        &[
            NAME,
            GENERIC_READ,
            3,
            0,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE,
            0,
        ],
    );
    assert_ne!(reparse, INVALID_HANDLE);
    let answer = guest.call(
        "DeviceIoControl",
        &[
            reparse,
            FSCTL_GET_REPARSE_POINT,
            0,
            0,
            BUFFER,
            0x400,
            BUFFER + 0x700,
            0,
        ],
    );
    assert_eq!(answer, 1);
    assert_eq!(guest.u32_at(BUFFER), 0xa000_000c, "IO_REPARSE_TAG_SYMLINK");
    // The substitute name length sits at offset 10 and the text at offset 20.
    let name_bytes = guest.u16_at(BUFFER + 10) as u64;
    let mut units = Vec::new();
    for index in 0..name_bytes / 2 {
        units.push(guest.u16_at(BUFFER + 20 + index * 2));
    }
    // The machine's drive is one volume: the stored text is the
    // drive-relative lowercase form the path reader canonicalizes to.
    assert_eq!(String::from_utf16(&units).unwrap(), "\\real.bin");
    assert_eq!(guest.call("CloseHandle", &[reparse]), 1);

    // Flags beyond the directory bits are honestly unsupported.
    wide(&mut guest, LINK, "c:\\sym2.bin");
    assert_eq!(guest.call("CreateSymbolicLinkW", &[LINK, NAME, 4]), 0);
    assert_eq!(last_error(&mut guest), 50, "ERROR_NOT_SUPPORTED");
    // The narrow form stores the text the same way.
    guest.memory.write_bytes(LINK, b"c:\\nsym.bin\0").unwrap();
    guest.memory.write_bytes(NAME, b"c:\\real.bin\0").unwrap();
    assert_eq!(guest.call("CreateSymbolicLinkA", &[LINK, NAME, 0]), 1);
}
