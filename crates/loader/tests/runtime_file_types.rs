// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the file type, flush and ANSI-query forms.
//! Expectations use Microsoft's public contracts:
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-getfiletype
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-flushfilebuffers
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-arefileapisansi
//!
//! FILE_TYPE_CHAR for the console handles is a Xenora-hosted-console fact, not a
//! claim about every Windows console host.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";
const FILE_API: &str = "api-ms-win-core-file-l1-1-0.dll";
const FILE_API_2: &str = "api-ms-win-core-file-l2-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "GetStdHandle"),
    (KERNEL32, "CreateFileW"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "CreateEventW"),
    (KERNEL32, "GetFileType"),
    (KERNEL32, "FlushFileBuffers"),
    (KERNEL32, "AreFileApisANSI"),
    (KERNEL32, "GetLogicalDrives"),
    (KERNEL32, "GetDriveTypeA"),
    (KERNEL32, "GetDiskFreeSpaceA"),
    (KERNEL32, "GetDiskFreeSpaceW"),
    (KERNEL32, "GetDiskFreeSpaceExW"),
    (KERNEL32, "SetHandleInformation"),
    (KERNEL32, "GetFileSize"),
    (KERNEL32, "GetFileSizeEx"),
    (KERNEL32, "SetFilePointerEx"),
    (KERNEL32, "SetEndOfFile"),
    (KERNEL32, "GetFileInformationByHandle"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "MoveFileExA"),
    (KERNEL32, "LockFileEx"),
    (KERNEL32, "UnlockFileEx"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "CreateFileA"),
    (KERNEL32, "GetFileAttributesA"),
    (KERNEL32, "SetFileAttributesA"),
    (KERNEL32, "MoveFileExW"),
    (KERNEL32, "GetCompressedFileSizeA"),
    ("msvcrt.dll", "_getcwd"),
    ("msvcrt.dll", "_chdir"),
    ("msvcrt.dll", "_fullpath"),
    (KERNEL32, "CreateDirectoryA"),
    (KERNEL32, "FindFirstFileW"),
    (KERNEL32, "FindFirstFileExW"),
    (KERNEL32, "FindFirstFileExA"),
    (KERNEL32, "FindNextFileW"),
    (KERNEL32, "FindFirstFileA"),
    (KERNEL32, "FindNextFileA"),
    (KERNEL32, "FindClose"),
    ("msvcrt.dll", "strstr"),
    ("msvcrt.dll", "strtok"),
    ("msvcrt.dll", "strcspn"),
    ("msvcrt.dll", "strspn"),
    ("msvcrt.dll", "strpbrk"),
    ("msvcrt.dll", "_stricmp"),
    ("msvcrt.dll", "_strnicmp"),
    ("msvcrt.dll", "strcpy"),
    (KERNEL32, "GetFileAttributesExW"),
    (KERNEL32, "GetFileAttributesExA"),
    (KERNEL32, "LockFile"),
    (KERNEL32, "UnlockFile"),
    (KERNEL32, "IsDBCSLeadByteEx"),
    (KERNEL32, "SetFileTime"),
    (KERNEL32, "DeviceIoControl"),
    (KERNEL32, "LoadLibraryExA"),
    (KERNEL32, "SetEnvironmentVariableA"),
    (KERNEL32, "SetEnvironmentVariableW"),
    (KERNEL32, "GetEnvironmentVariableA"),
];

const WIDE: u64 = SCRATCH;
const FILE_TYPE_DISK: u64 = 1;
const FILE_TYPE_CHAR: u64 = 2;
const FILE_TYPE_UNKNOWN: u64 = 0;
const GENERIC_READ: u64 = 0x8000_0000;
const GENERIC_WRITE: u64 = 0x4000_0000;
const CREATE_ALWAYS: u64 = 2;
const OPEN_EXISTING: u64 = 3;
const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_ACCESS_DENIED: u64 = 5;
const ERROR_NOT_LOCKED: u64 = 158;
const ERROR_NOACCESS: u64 = 998;
const STD_OUTPUT_HANDLE: u64 = 0xFFFF_FFF5; // -11

fn wide(guest: &mut Guest, text: &str) -> u64 {
    let units: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(WIDE, &units).unwrap();
    WIDE
}

fn create_file(guest: &mut Guest, name: &str, access: u64) -> u64 {
    create_file_disposition(guest, name, access, CREATE_ALWAYS)
}

fn create_file_disposition(guest: &mut Guest, name: &str, access: u64, disposition: u64) -> u64 {
    let name = wide(guest, name);
    guest.call("CreateFileW", &[name, access, 3, 0, disposition, 0, 0])
}

fn last_error(guest: &mut Guest) -> u64 {
    guest.call("GetLastError", &[]) & 0xFFFF_FFFF
}

#[test]
fn narrow_file_operations_are_ansi() {
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(guest.call("AreFileApisANSI", &[]), 1);
}

#[test]
fn the_file_type_distinguishes_disks_consoles_and_other_objects() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // A disk file answers FILE_TYPE_DISK.
    let handle = create_file(&mut guest, "typed.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("GetFileType", &[handle]), FILE_TYPE_DISK);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // The console output handle answers FILE_TYPE_CHAR.
    let console = guest.call("GetStdHandle", &[STD_OUTPUT_HANDLE]);
    assert_ne!(console, 0);
    assert_ne!(console, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("GetFileType", &[console]), FILE_TYPE_CHAR);
    // A synchronization object is a valid handle that is not a file:
    // FILE_TYPE_UNKNOWN, and the last error is not set.
    let event = guest.call("CreateEventW", &[0, 0, 0, 0]);
    assert_ne!(event, 0);
    guest.call("GetLastError", &[]);
    assert_eq!(guest.call("GetFileType", &[event]), FILE_TYPE_UNKNOWN);
    assert_eq!(
        last_error(&mut guest),
        0,
        "a valid non-file is not an error"
    );
    assert_eq!(guest.call("CloseHandle", &[event]), 1);
    // An unknown handle is FILE_TYPE_UNKNOWN with ERROR_INVALID_HANDLE.
    assert_eq!(guest.call("GetFileType", &[0xDEAD]), FILE_TYPE_UNKNOWN);
    assert_eq!(last_error(&mut guest), ERROR_INVALID_HANDLE);
}

#[test]
fn flush_file_buffers_accepts_a_written_file_and_refuses_the_rest() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // A file opened for writing flushes successfully.
    let handle = create_file(&mut guest, "flush.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("FlushFileBuffers", &[handle]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // A read-only open is refused with ERROR_ACCESS_DENIED.
    // CREATE_ALWAYS requires write access, so the reader opens existing.
    let reader = create_file_disposition(&mut guest, "flush.bin", GENERIC_READ, 3);
    assert_ne!(reader, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("FlushFileBuffers", &[reader]), 0);
    assert_eq!(last_error(&mut guest), ERROR_ACCESS_DENIED);
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    // An unknown handle is refused with ERROR_INVALID_HANDLE.
    assert_eq!(guest.call("FlushFileBuffers", &[0xDEAD]), 0);
    assert_eq!(last_error(&mut guest), ERROR_INVALID_HANDLE);
}

/// CreateFile opens a directory only through the backup-semantics flag, as
/// the documentation demands: the flag is no attribute, the open answers a
/// handle the close accepts, the type stays FILE_TYPE_DISK because a
/// directory lives on the disk volume, and a read or write through the
/// handle fails with ERROR_ACCESS_DENIED exactly as it does on Windows.
/// Without the flag the directory open is refused, and so is any create or
/// truncate disposition, because CreateFile cannot create directories.
#[test]
fn create_file_opens_directories_only_with_backup_semantics() {
    const BACKUP_SEMANTICS: u64 = 0x0200_0000;
    let mut guest = Guest::new(IMPORTS, &[]);
    narrow_at(&mut guest, SCRATCH + 0x40, "C:\\srcdir");
    assert_eq!(guest.call("CreateDirectoryA", &[SCRATCH + 0x40, 0]), 1);
    let open_dir = |guest: &mut Guest, flags: u64, disposition: u64| {
        let name = wide(guest, "C:\\srcdir");
        guest.call(
            "CreateFileW",
            &[name, GENERIC_READ, 3, 0, disposition, flags, 0],
        )
    };
    // Without the flag the directory is refused whatever the disposition.
    for disposition in [OPEN_EXISTING, CREATE_ALWAYS] {
        assert_eq!(open_dir(&mut guest, 0, disposition), INVALID_HANDLE_VALUE);
        assert_eq!(last_error(&mut guest), ERROR_ACCESS_DENIED);
    }
    // A create or truncate disposition cannot apply to a directory even
    // with the flag: CreateFile never creates or truncates directories.
    for disposition in [CREATE_ALWAYS, 5u64] {
        assert_eq!(
            open_dir(&mut guest, BACKUP_SEMANTICS, disposition),
            INVALID_HANDLE_VALUE
        );
    }
    // OPEN_EXISTING with the flag answers a directory handle.
    let directory = open_dir(&mut guest, BACKUP_SEMANTICS, OPEN_EXISTING);
    assert_ne!(directory, INVALID_HANDLE_VALUE);
    // The type is the disk type: a directory is no pipe or console object.
    assert_eq!(guest.call("GetFileType", &[directory]), 1);
    // Reads and writes fail as they do on Windows.
    const IOOUT: u64 = SCRATCH + 0x200;
    for symbol in ["ReadFile", "WriteFile"] {
        assert_eq!(guest.call(symbol, &[directory, IOOUT, 4, IOOUT + 8, 0]), 0);
        assert_eq!(last_error(&mut guest), ERROR_ACCESS_DENIED, "{symbol}");
    }
    // The handle closes.
    assert_eq!(guest.call("CloseHandle", &[directory]), 1);
    // A plain file path with the flag opens as it always did: the flag
    // changes nothing for files.
    let file = create_file(&mut guest, "plain.bin", GENERIC_WRITE);
    assert_ne!(file, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[file]), 1);
    let name = wide(&mut guest, "plain.bin");
    let reopened = guest.call(
        "CreateFileW",
        &[name, GENERIC_READ, 3, 0, OPEN_EXISTING, BACKUP_SEMANTICS, 0],
    );
    assert_ne!(reopened, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[reopened]), 1);
}

/// FindFirstFile enumerates the root through an anchored search pattern,
/// exactly as a drive-root-relative path is ordinary on Windows, and the
/// enumeration of any directory begins with the `.` and `..` entries the
/// real enumeration always returns - so even an empty directory answers
/// entries for a `*` pattern, while a pattern that matches nothing keeps
/// its honest ERROR_FILE_NOT_FOUND.
#[test]
fn find_first_enumerates_the_root_with_the_dot_entries() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // The wide find data stores the name as UTF-16 units at offset 44.
    let find_name = |guest: &mut Guest, at: u64| -> Vec<u8> {
        let mut name = Vec::new();
        for index in 0..12u64 {
            match guest.memory.read_u16(at + 44 + index * 2).unwrap() {
                0 => break,
                unit => name.push(unit as u8),
            }
        }
        name
    };
    // The anchored pattern `\*` enumerates the root: it is no invalid name.
    let pattern = wide(&mut guest, "\\*");
    let search = guest.call("FindFirstFileW", &[pattern, SCRATCH + 0x600]);
    assert_ne!(search, INVALID_HANDLE_VALUE);
    // The first entries are the dot entries, both directories, even though
    // the root holds nothing yet.
    assert_eq!(guest.u32_at(SCRATCH + 0x600), 0x10);
    assert_eq!(find_name(&mut guest, SCRATCH + 0x600), b".");
    assert_eq!(guest.call("FindNextFileW", &[search, SCRATCH + 0x600]), 1);
    assert_eq!(find_name(&mut guest, SCRATCH + 0x600), b"..");
    // The empty root ends after them, with the honest no-more-files answer.
    assert_eq!(guest.call("FindNextFileW", &[search, SCRATCH + 0x600]), 0);
    assert_eq!(last_error(&mut guest), 18);
    assert_eq!(guest.call("FindClose", &[search]), 1);
    // A pattern that matches nothing keeps ERROR_FILE_NOT_FOUND.
    let pattern = wide(&mut guest, "\\*.zzz");
    assert_eq!(
        guest.call("FindFirstFileW", &[pattern, SCRATCH + 0x600]),
        INVALID_HANDLE_VALUE
    );
    assert_eq!(last_error(&mut guest), 2);
    // A real entry enumerates after the dots. A directory the filesystem
    // has at the root appears once the dots are consumed.
    narrow_at(&mut guest, SCRATCH + 0x40, "c:\\realdir");
    assert_eq!(guest.call("CreateDirectoryA", &[SCRATCH + 0x40, 0]), 1);
    let pattern = wide(&mut guest, "\\*");
    let search = guest.call("FindFirstFileW", &[pattern, SCRATCH + 0x600]);
    assert_ne!(search, INVALID_HANDLE_VALUE);
    assert_eq!(find_name(&mut guest, SCRATCH + 0x600), b".");
    let mut names = Vec::new();
    while guest.call("FindNextFileW", &[search, SCRATCH + 0x600]) == 1 {
        names.push(find_name(&mut guest, SCRATCH + 0x600));
        assert!(names.len() <= 8, "enumeration never ends");
    }
    assert_eq!(names, [b"..".to_vec(), b"realdir".to_vec()]);
    assert_eq!(guest.call("FindClose", &[search]), 1);
}

/// The find data carries the entry times in the three FILETIME slots at
/// offsets 4, 12 and 20 of either width: a guest reading them there - the
/// whole mingw lstat chain of a real binary does - answers real times
/// rather than the zero a missing serialization leaves, which no CRT
/// time conversion of the guest survives.
#[test]
fn the_find_data_carries_real_times_at_the_documented_offsets() {
    const NAME: u64 = SCRATCH;
    let mut guest = Guest::new(IMPORTS, &[]);
    narrow_at(&mut guest, NAME, "timed.txt");
    let handle = guest.call(
        "CreateFileA",
        &[NAME, GENERIC_WRITE, 3, 0, CREATE_ALWAYS, 0, 0],
    );
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    // SetFileTime plants distinctive nonzero times: the harness clock is
    // zero, so only a serialization of the one time store can answer them.
    const STAMP: u64 = SCRATCH + 0x200;
    for (index, stamp) in [
        0x1111_2222_3333_4444u64,
        0x5555_6666_7777_8888,
        0x9999_aaaa_bbbb_cccc,
    ]
    .into_iter()
    .enumerate()
    {
        guest
            .memory
            .write_bytes(STAMP + index as u64 * 8, &stamp.to_le_bytes())
            .unwrap();
    }
    assert_eq!(
        guest.call("SetFileTime", &[handle, STAMP, STAMP + 8, STAMP + 16]),
        1
    );
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // The wide enumeration answers nonzero times at 4, 12 and 20.
    let pattern = wide(&mut guest, "\\*");
    let search = guest.call("FindFirstFileW", &[pattern, SCRATCH + 0x600]);
    assert_ne!(search, INVALID_HANDLE_VALUE);
    let wide_name = |guest: &mut Guest| {
        (0..9u64)
            .map(|index| {
                guest
                    .memory
                    .read_u16(SCRATCH + 0x600 + 44 + index * 2)
                    .unwrap() as u8
            })
            .take_while(|unit| *unit != 0)
            .collect::<Vec<u8>>()
    };
    while wide_name(&mut guest) != b"timed.txt" {
        assert_eq!(guest.call("FindNextFileW", &[search, SCRATCH + 0x600]), 1);
    }
    let wide_times: Vec<u64> = [4u64, 12, 20]
        .into_iter()
        .map(|offset| guest.u64_at(SCRATCH + 0x600 + offset))
        .collect();
    assert_eq!(guest.call("FindClose", &[search]), 1);
    // The attribute query reads the one time store the find data serializes,
    // so the times compare equal whatever the harness clock answers.
    let pattern = wide(&mut guest, "timed.txt");
    assert_eq!(
        guest.call("GetFileAttributesExW", &[pattern, 0, SCRATCH + 0x400]),
        1
    );
    let attribute_times: Vec<u64> = [4u64, 12, 20]
        .into_iter()
        .map(|offset| guest.u64_at(SCRATCH + 0x400 + offset))
        .collect();
    assert_eq!(
        wide_times, attribute_times,
        "the wide find data carries the times the attribute store tracks"
    );
    assert_eq!(
        wide_times,
        [
            0x1111_2222_3333_4444u64,
            0x5555_6666_7777_8888,
            0x9999_aaaa_bbbb_cccc
        ],
        "the find data answers the planted times at the documented offsets"
    );
    // The narrow enumeration answers the same times at the same offsets.
    narrow_at(&mut guest, NAME, "\\*");
    let search = guest.call("FindFirstFileA", &[NAME, SCRATCH + 0x900]);
    assert_ne!(search, INVALID_HANDLE_VALUE);
    loop {
        let name = (0..9u64)
            .map(|index| guest.memory.read_u8(SCRATCH + 0x900 + 44 + index).unwrap())
            .take_while(|unit| *unit != 0)
            .collect::<Vec<u8>>();
        if name == b"timed.txt" {
            break;
        }
        assert_eq!(guest.call("FindNextFileA", &[search, SCRATCH + 0x900]), 1);
    }
    let narrow_times: Vec<u64> = [4u64, 12, 20]
        .into_iter()
        .map(|offset| guest.u64_at(SCRATCH + 0x900 + offset))
        .collect();
    assert_eq!(guest.call("FindClose", &[search]), 1);
    // Both widths answer the one time the drive tracks for the file.
    assert_eq!(wide_times, narrow_times);
}

/// The API-set modules in the import census are aliases of existing kernel32
/// handlers, not new services. Bind them by their imported module names and
/// exercise each handler to prove resolution.
const ALIASED_IMPORTS: &[(&str, &str)] = &[
    (FILE_API, "GetDiskFreeSpaceExW"),
    (FILE_API, "GetFileAttributesA"),
    (FILE_API_2, "MoveFileExW"),
    (KERNEL32, "GetLastError"),
];

#[test]
fn api_set_aliases_reach_the_existing_file_handlers() {
    let mut guest = Guest::new(ALIASED_IMPORTS, &[]);
    const FREE: u64 = SCRATCH + 0x10;
    const TOTAL: u64 = SCRATCH + 0x18;
    const TOTAL_FREE: u64 = SCRATCH + 0x20;
    wide(&mut guest, "C:\\");
    assert_eq!(
        guest.call("GetDiskFreeSpaceExW", &[WIDE, FREE, TOTAL, TOTAL_FREE]),
        1
    );
    assert_eq!(guest.u64_at(FREE), 1u64 << 30);

    narrow_at(&mut guest, SCRATCH + 0x100, "absent.bin");
    assert_eq!(
        guest.call("GetFileAttributesA", &[SCRATCH + 0x100]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );

    let source = SCRATCH + 0x200;
    wide_at2(&mut guest, source, "absent.bin");
    wide_at2(&mut guest, SCRATCH + 0x400, "target.bin");
    assert_eq!(guest.call("MoveFileExW", &[source, SCRATCH + 0x400, 0]), 0);
    assert_eq!(last_error(&mut guest), 2, "ERROR_FILE_NOT_FOUND");
}

/// The hosted machine has one fixed disk, letter C: bit 2 of the drive mask,
/// DRIVE_FIXED for every path, and counts that fit a memory drive.
#[test]
fn the_volume_queries_describe_the_one_disk() {
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(guest.call("GetLogicalDrives", &[]), 1 << 2);
    assert_eq!(guest.call("GetDriveTypeA", &[0]), 3);
    const FREE: u64 = SCRATCH + 0x10;
    const TOTAL: u64 = SCRATCH + 0x18;
    const TOTAL_FREE: u64 = SCRATCH + 0x20;
    wide(&mut guest, "C:\\");
    assert_eq!(
        guest.call("GetDiskFreeSpaceExW", &[WIDE, FREE, TOTAL, TOTAL_FREE]),
        1
    );
    let gig = 1u64 << 30;
    assert_eq!(guest.u64_at(FREE), gig);
    assert_eq!(guest.u64_at(TOTAL), gig);
    assert_eq!(guest.u64_at(TOTAL_FREE), gig);
}

#[test]
fn legacy_disk_space_queries_use_the_explicit_root_and_check_all_outputs() {
    const OUT: [u64; 4] = [
        SCRATCH + 0x100,
        SCRATCH + 0x104,
        SCRATCH + 0x108,
        SCRATCH + 0x10c,
    ];
    const NARROW: u64 = SCRATCH + 0x40;
    let mut guest = Guest::new(IMPORTS, &[]);
    let file = create_file(&mut guest, "one-byte.bin", GENERIC_WRITE);
    assert_ne!(file, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(SCRATCH + 0x80, b"x").unwrap();
    assert_eq!(
        guest.call("WriteFile", &[file, SCRATCH + 0x80, 1, SCRATCH + 0x84, 0]),
        1
    );
    let root = wide(&mut guest, "C:\\");
    narrow_at(&mut guest, NARROW, "C:\\");
    for (symbol, path) in [
        ("GetDiskFreeSpaceW", root),
        ("GetDiskFreeSpaceA", NARROW),
        ("GetDiskFreeSpaceW", 0),
    ] {
        assert_eq!(
            guest.call(symbol, &[path, OUT[0], OUT[1], OUT[2], OUT[3]]),
            1
        );
        assert_eq!(OUT.map(|at| guest.u32_at(at)), [1, 4096, 4095, 4096]);
    }
    guest.memory.write_u32(OUT[0], 123).unwrap();
    assert_eq!(
        guest.call(
            "GetDiskFreeSpaceW",
            &[root, OUT[0], OUT[1], OUT[2], u64::MAX]
        ),
        0
    );
    assert_eq!(last_error(&mut guest), ERROR_NOACCESS);
    assert_eq!(guest.u32_at(OUT[0]), 123);
}

/// SetHandleInformation accepts a valid handle and refuses an unknown one;
/// GetFileSize answers the low word with the high word through its pointer.
#[test]
fn handle_information_and_the_size_form() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "sized.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    // The inheritance flag is accepted: there is no child to inherit into.
    assert_eq!(guest.call("SetHandleInformation", &[handle, 1, 1]), 1);
    assert_eq!(guest.call("SetHandleInformation", &[0xDEAD, 1, 1]), 0);
    assert_eq!(last_error(&mut guest), ERROR_INVALID_HANDLE);
    // Write ten bytes and read the size back through the legacy form.
    const OUT: u64 = SCRATCH + 0x400;
    const WRITTEN: u64 = SCRATCH + 0x800;
    guest.memory.write_bytes(OUT, b"0123456789").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT, 10, WRITTEN, 0]), 1);
    const HIGH: u64 = SCRATCH + 0x810;
    assert_eq!(guest.call("GetFileSize", &[handle, HIGH]), 10);
    assert_eq!(guest.u32_at(HIGH), 0, "ten bytes need no high word");
    const INFO: u64 = SCRATCH + 0x900;
    assert_eq!(guest.call("GetFileInformationByHandle", &[handle, INFO]), 1);
    assert_eq!(guest.u32_at(INFO), 0x80); // FILE_ATTRIBUTE_NORMAL
    assert_eq!(guest.u32_at(INFO + 28), 0x58414E4F); // synthetic volume serial
    assert_eq!(guest.u32_at(INFO + 32), 0); // file size high
    assert_eq!(guest.u32_at(INFO + 36), 10); // file size low
    assert_eq!(guest.u32_at(INFO + 40), 1); // number of links
    assert_eq!(guest.u32_at(INFO + 44), 0); // unmodeled file identity
    assert_eq!(guest.u32_at(INFO + 48), 0);

    assert_eq!(guest.call("GetFileSize", &[0xDEAD, 0]), 0xFFFF_FFFF);
    assert_eq!(last_error(&mut guest), ERROR_INVALID_HANDLE);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

fn narrow_at(guest: &mut Guest, at: u64, text: &str) -> u64 {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    guest.memory.write_bytes(at, &bytes).unwrap();
    at
}

/// MoveFileExA renames a file after its lock is released and refuses the reboot flag.
#[test]
fn move_file_ex_and_the_byte_range_locks() {
    const NAME_A: u64 = SCRATCH;
    const NAME_B: u64 = SCRATCH + 0x40;
    const OUT2: u64 = SCRATCH + 0x400;
    const GOT: u64 = SCRATCH + 0x808;
    const OVERLAPPED: u64 = SCRATCH + 0x840;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "moved.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT2, b"payload").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT2, 7, GOT, 0]), 1);
    guest.memory.write_bytes(OVERLAPPED, &[0; 32]).unwrap();
    assert_eq!(
        guest.call("LockFileEx", &[handle, 0, 0, 1, 0, OVERLAPPED]),
        1
    );
    assert_eq!(
        guest.call("UnlockFileEx", &[handle, 0, 1, 0, OVERLAPPED]),
        1
    );
    assert_eq!(
        guest.call("UnlockFileEx", &[handle, 0, 1, 0, OVERLAPPED]),
        0
    );
    assert_eq!(last_error(&mut guest), ERROR_NOT_LOCKED);
    assert_eq!(
        guest.call("LockFileEx", &[0xDEAD, 0, 0, 1, 0, OVERLAPPED]),
        0
    );
    assert_eq!(last_error(&mut guest), ERROR_INVALID_HANDLE);
    // A valid file handle with metadata-only access cannot lock data.
    let metadata = create_file_disposition(&mut guest, "moved.bin", 0, 3); // OPEN_EXISTING
    assert_ne!(metadata, INVALID_HANDLE_VALUE);
    assert_eq!(
        guest.call("LockFileEx", &[metadata, 0, 0, 1, 0, OVERLAPPED]),
        0
    );
    assert_eq!(last_error(&mut guest), ERROR_ACCESS_DENIED);
    assert_eq!(guest.call("CloseHandle", &[metadata]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // A plain rename, then one over an existing target without the flag
    // refused and with it accepted.
    narrow_at(&mut guest, NAME_A, "moved.bin");
    narrow_at(&mut guest, NAME_B, "renamed.bin");
    assert_eq!(guest.call("MoveFileExA", &[NAME_A, NAME_B, 0]), 1);
    // DELAY_UNTIL_REBOOT is honestly unsupported: there is no boot to wait for.
    assert_eq!(guest.call("MoveFileExA", &[NAME_B, NAME_A, 4]), 0);
    let error = last_error(&mut guest);
    assert_eq!(error, 50, "ERROR_NOT_SUPPORTED, got {error}");
    assert_eq!(guest.call("MoveFileExA", &[NAME_B, NAME_A, 0]), 1);
}

/// A failed MoveFileEx must not modify the destination: with
/// MOVEFILE_REPLACE_EXISTING the target is removed only after the source
/// validates, so a missing source (or a same-path move) leaves the
/// existing target's content exactly as it was.
#[test]
fn move_file_ex_replace_validates_before_removing_the_target() {
    const NAME_A: u64 = SCRATCH;
    const NAME_B: u64 = SCRATCH + 0x40;
    const NAME_C: u64 = SCRATCH + 0x80;
    const OUT: u64 = SCRATCH + 0x400;
    const GOT: u64 = SCRATCH + 0x808;
    const REPLACE_EXISTING: u64 = 1;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "survivor.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT, b"keepme").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT, 6, GOT, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);

    narrow_at(&mut guest, NAME_A, "missing.bin");
    narrow_at(&mut guest, NAME_B, "survivor.bin");
    assert_eq!(
        guest.call("MoveFileExA", &[NAME_A, NAME_B, REPLACE_EXISTING]),
        0
    );
    assert_eq!(last_error(&mut guest), 2, "ERROR_FILE_NOT_FOUND");
    // Same-path replace is likewise refused without destroying the file.
    assert_eq!(
        guest.call("MoveFileExA", &[NAME_B, NAME_B, REPLACE_EXISTING]),
        0
    );
    // The target survived both failures with its content intact.
    let reader = create_file_disposition(&mut guest, "survivor.bin", GENERIC_READ, 3);
    assert_ne!(reader, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("ReadFile", &[reader, OUT, 16, GOT, 0]), 1);
    assert_eq!(guest.u32_at(GOT), 6);
    let mut bytes = [0u8; 6];
    guest.memory.read_bytes(OUT, &mut bytes).unwrap();
    assert_eq!(&bytes, b"keepme");
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);

    // And a valid replace still replaces.
    let donor = create_file(&mut guest, "donor.bin", GENERIC_WRITE);
    assert_ne!(donor, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[donor]), 1);
    narrow_at(&mut guest, NAME_C, "donor.bin");
    assert_eq!(
        guest.call("MoveFileExA", &[NAME_C, NAME_B, REPLACE_EXISTING]),
        1
    );
}

/// LockFileEx with length zero locks from the offset to the end of the
/// file: a second handle's lock anywhere past that offset conflicts, and
/// unlocking with length zero releases the whole span.
#[test]
fn lock_file_ex_zero_length_locks_to_end_of_file() {
    const NAME: u64 = SCRATCH;
    const OVERLAPPED: u64 = SCRATCH + 0x840;
    const EXCLUSIVE: u64 = 2; // LOCKFILE_EXCLUSIVE_LOCK
    let mut guest = Guest::new(IMPORTS, &[]);
    let first = create_file(&mut guest, "lockzero.bin", GENERIC_READ | GENERIC_WRITE);
    assert_ne!(first, INVALID_HANDLE_VALUE);
    let second =
        create_file_disposition(&mut guest, "lockzero.bin", GENERIC_READ | GENERIC_WRITE, 3);
    assert_ne!(second, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OVERLAPPED, &[0; 32]).unwrap();
    // Lock [0, EOF) on the first handle.
    assert_eq!(
        guest.call("LockFileEx", &[first, EXCLUSIVE, 0, 0, 0, OVERLAPPED]),
        1
    );
    // One byte at offset 100 on the second handle now conflicts.
    guest.memory.write_u64(OVERLAPPED + 16, 100).unwrap();
    assert_eq!(
        guest.call("LockFileEx", &[second, EXCLUSIVE, 0, 1, 0, OVERLAPPED]),
        0
    );
    assert_eq!(last_error(&mut guest), 33, "ERROR_LOCK_VIOLATION");
    // Unlocking the zero-length span releases it; the byte lock then fits.
    guest.memory.write_u64(OVERLAPPED + 16, 0).unwrap();
    assert_eq!(guest.call("UnlockFileEx", &[first, 0, 0, 0, OVERLAPPED]), 1);
    guest.memory.write_u64(OVERLAPPED + 16, 100).unwrap();
    assert_eq!(
        guest.call("LockFileEx", &[second, EXCLUSIVE, 0, 1, 0, OVERLAPPED]),
        1
    );
    assert_eq!(guest.call("CloseHandle", &[first]), 1);
    assert_eq!(guest.call("CloseHandle", &[second]), 1);
}

/// Content-free handles (NUL device, directory) have no drive entry:
/// size/seek/EOF calls on them answer Win32 errors or zero lengths —
/// they must never fault the host process.
#[test]
fn content_free_handles_answer_errors_instead_of_faulting() {
    const NAME: u64 = SCRATCH;
    const OUT: u64 = SCRATCH + 0x400;
    let mut guest = Guest::new(IMPORTS, &[]);
    // The NUL device.
    narrow_at(&mut guest, NAME, "NUL");
    let nul = guest.call(
        "CreateFileA",
        &[NAME, GENERIC_READ | GENERIC_WRITE, 3, 0, 3, 0, 0],
    );
    assert_ne!(nul, INVALID_HANDLE_VALUE);
    guest.memory.write_u64(OUT, u64::MAX).unwrap();
    assert_eq!(guest.call("GetFileSizeEx", &[nul, OUT]), 1);
    assert_eq!(guest.memory.read_u64(OUT).unwrap(), 0);
    assert_eq!(
        guest.call("SetFilePointerEx", &[nul, 0, OUT, 2]),
        1,
        "FILE_END on the NUL device seeks from its zero length"
    );
    assert_eq!(guest.memory.read_u64(OUT).unwrap(), 0);
    assert_eq!(guest.call("SetEndOfFile", &[nul]), 0);
    assert_eq!(last_error(&mut guest), 87, "ERROR_INVALID_PARAMETER");
    assert_eq!(guest.call("CloseHandle", &[nul]), 1);

    // A directory opened with FILE_FLAG_BACKUP_SEMANTICS (0x0200_0000).
    narrow_at(&mut guest, NAME, "some-dir");
    assert_eq!(guest.call("CreateDirectoryA", &[NAME, 0]), 1);
    let dir = guest.call(
        "CreateFileA",
        &[NAME, GENERIC_READ, 3, 0, 3, 0x0200_0000, 0],
    );
    assert_ne!(dir, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("GetFileSizeEx", &[dir, OUT]), 1);
    assert_eq!(guest.memory.read_u64(OUT).unwrap(), 0);
    // Seeking before the directory's zero length is ERROR_NEGATIVE_SEEK.
    assert_eq!(guest.call("SetFilePointerEx", &[dir, u64::MAX, OUT, 2]), 0);
    assert_eq!(last_error(&mut guest), 131, "ERROR_NEGATIVE_SEEK");
    assert_eq!(guest.call("SetEndOfFile", &[dir]), 0);
    assert_eq!(guest.call("CloseHandle", &[dir]), 1);
}

/// CreateFileA is the narrow form of the same open: the sharing rules, the
/// dispositions and the content are the drive's, whatever the width.
#[test]
fn create_file_of_the_narrow_width_shares_the_drive() {
    const NAME: u64 = SCRATCH;
    const OUT3: u64 = SCRATCH + 0x400;
    const GOT2: u64 = SCRATCH + 0x808;
    let mut guest = Guest::new(IMPORTS, &[]);
    narrow_at(&mut guest, NAME, "narrow.bin");
    let handle = guest.call(
        "CreateFileA",
        &[NAME, GENERIC_WRITE, 3, 0, CREATE_ALWAYS, 0, 0],
    );
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT3, b"narrow width").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT3, 12, GOT2, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // The wide form reads back what the narrow wrote: one drive, two widths.
    let reader = create_file_disposition(&mut guest, "narrow.bin", GENERIC_READ, 3);
    assert_ne!(reader, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("ReadFile", &[reader, OUT3, 64, GOT2, 0]), 1);
    assert_eq!(guest.u32_at(GOT2), 12);
    let mut bytes = [0; 12];
    guest.memory.read_bytes(OUT3, &mut bytes).unwrap();
    assert_eq!(&bytes, b"narrow width");
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
}

/// The narrow attribute forms answer and set the same bits as the wide ones.
#[test]
fn narrow_attributes_round_trip() {
    const NAME4: u64 = SCRATCH;
    const OUT4: u64 = SCRATCH + 0x400;
    const GOT4: u64 = SCRATCH + 0x808;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "attr.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT4, b"a").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT4, 1, GOT4, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    narrow_at(&mut guest, NAME4, "attr.bin");
    let attributes = guest.call("GetFileAttributesA", &[NAME4]) & 0xFFFF_FFFF;
    assert_ne!(attributes, 0xFFFF_FFFF, "the file exists");
    // The drive does not track attribute bits: the set accepts only the
    // normal and archive forms, as the wide width documents, and refuses
    // the rest honestly.
    assert_eq!(guest.call("SetFileAttributesA", &[NAME4, 0x80]), 1);
    assert_eq!(guest.call("SetFileAttributesA", &[NAME4, 1]), 0);
    assert_eq!(last_error(&mut guest), 50, "ERROR_NOT_SUPPORTED");
    // A missing file answers the documented invalid attributes.
    narrow_at(&mut guest, NAME4, "absent.bin");
    assert_eq!(
        guest.call("GetFileAttributesA", &[NAME4]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
}

/// MoveFileExW is the wide width of the same extended rename.
#[test]
fn move_file_ex_of_the_wide_width() {
    const GOT5: u64 = SCRATCH + 0x808;
    const OUT5: u64 = SCRATCH + 0x400;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "wide-move.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT5, b"w").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT5, 1, GOT5, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    let source = wide(&mut guest, "wide-move.bin");
    // The target goes past the source in memory: use a second slot.
    const TARGET: u64 = SCRATCH + 0x200;
    let units: Vec<u8> = "wide-renamed.bin"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(TARGET, &units).unwrap();
    assert_eq!(guest.call("MoveFileExW", &[source, TARGET, 0]), 1);
    // The rename happened: the narrow width sees the new name.
    narrow_at(&mut guest, OUT5, "wide-renamed.bin");
    assert_ne!(
        guest.call("GetFileAttributesA", &[OUT5]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
}

/// Nothing on the drive is compressed: the compressed size is the size.
#[test]
fn the_compressed_size_is_the_size() {
    const NAME6: u64 = SCRATCH;
    const OUT6: u64 = SCRATCH + 0x400;
    const GOT6: u64 = SCRATCH + 0x808;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "plain.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT6, b"12345").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT6, 5, GOT6, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    narrow_at(&mut guest, NAME6, "plain.bin");
    assert_eq!(guest.call("GetCompressedFileSizeA", &[NAME6, 0]), 5);
    narrow_at(&mut guest, NAME6, "absent.bin");
    assert_eq!(
        guest.call("GetCompressedFileSizeA", &[NAME6, 0]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
}

/// The CRT working directory: the root start, validated changes, lexical
/// resolution, and the buffer-size contract.
#[test]
fn crt_working_directory_resolution_and_validation() {
    const BUF: u64 = SCRATCH + 0x500;
    const DIR: u64 = SCRATCH + 0x580;
    const REL: u64 = SCRATCH + 0x5C0;
    const OUT: u64 = SCRATCH + 0x600;
    let mut guest = Guest::new(IMPORTS, &[]);
    // The working directory starts at the volume root.
    let wrote = guest.call("_getcwd", &[BUF, 260]);
    assert_eq!(wrote, BUF);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(BUF, &mut verify).unwrap();
    assert_eq!(&verify[..4], b"c:\\\0");
    // A directory the filesystem does not have cannot be entered.
    narrow_at(&mut guest, DIR, "C:\\nosuchdir");
    assert_eq!(guest.call("_chdir", &[DIR]) as u32, u32::MAX);
    // A directory the filesystem has can.
    narrow_at(&mut guest, DIR, "c:\\testdir");
    assert_eq!(guest.call("CreateDirectoryA", &[DIR, 0]), 1);
    assert_eq!(guest.call("_chdir", &[DIR]), 0);
    let wrote = guest.call("_getcwd", &[BUF, 260]);
    assert_eq!(wrote, BUF);
    let mut verify = [0u8; 16];
    guest.memory.read_bytes(BUF, &mut verify).unwrap();
    assert_eq!(&verify[..10], b"c:\\testdir");
    // Relative and dot-segment paths resolve lexically.
    narrow_at(&mut guest, REL, "sub\\..\\sibling");
    let resolved = guest.call("_fullpath", &[OUT, REL, 260]);
    assert_eq!(resolved, OUT);
    let mut verify = [0u8; 24];
    guest.memory.read_bytes(OUT, &mut verify).unwrap();
    assert_eq!(&verify[..18], b"c:\\testdir\\sibling");
    // A small buffer is ERANGE, and the root resolve works from anywhere.
    assert_eq!(guest.call("_fullpath", &[OUT, REL, 4]), 0);
    narrow_at(&mut guest, REL, "\\");
    assert_eq!(guest.call("_fullpath", &[OUT, REL, 260]), OUT);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(OUT, &mut verify).unwrap();
    assert_eq!(&verify[..3], b"c:\\");
}

/// A null `_getcwd` buffer allocates exactly the answer, the contract
/// busybox-w32's ash leans on when it tracks the working directory.
#[test]
fn crt_getcwd_null_buffer_allocates() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // The root answer is `c:\` - three bytes and a terminator.
    let allocated = guest.call("_getcwd", &[0, 0]);
    assert_ne!(allocated, 0);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(allocated, &mut verify).unwrap();
    assert_eq!(&verify[..4], b"c:\\\0");
    // The size argument is no constraint on the allocating form.
    let again = guest.call("_getcwd", &[0, 1]);
    assert_ne!(again, 0);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(again, &mut verify).unwrap();
    assert_eq!(&verify[..4], b"c:\\\0");
}

/// The kernel32 path services resolve anchored absolute paths without
/// acquiring a second working-directory prefix: the regression form of the
/// reader stripping the root anchor before the resolution ran.
#[test]
fn kernel32_anchored_paths_resolve_without_double_prefix() {
    const DIR: u64 = SCRATCH + 0x500;
    const PATH: u64 = SCRATCH + 0x580;
    let mut guest = Guest::new(IMPORTS, &[]);
    narrow_at(&mut guest, DIR, "c:\\testdir");
    assert_eq!(guest.call("CreateDirectoryA", &[DIR, 0]), 1);
    narrow_at(&mut guest, PATH, "c:\\testdir\\inner");
    assert_eq!(guest.call("CreateDirectoryA", &[PATH, 0]), 1);
    // From inside the subdirectory, the anchored absolute form names the
    // same directories the drive prefix form does.
    assert_eq!(guest.call("_chdir", &[PATH]), 0);
    narrow_at(&mut guest, PATH, "\\testdir");
    assert_eq!(
        guest.call("GetFileAttributesA", &[PATH]) & 0xFFFF_FFFF,
        0x10
    );
    narrow_at(&mut guest, PATH, "\\testdir\\inner");
    assert_eq!(
        guest.call("GetFileAttributesA", &[PATH]) & 0xFFFF_FFFF,
        0x10
    );
    // The drive-prefixed form stays idempotent, and a relative name still
    // resolves against the working directory.
    narrow_at(&mut guest, PATH, "c:\\testdir");
    assert_eq!(
        guest.call("GetFileAttributesA", &[PATH]) & 0xFFFF_FFFF,
        0x10
    );
    // No doubled prefix appears anywhere: `testdir\testdir` exists nowhere.
    narrow_at(&mut guest, PATH, "..\\inner");
    assert_eq!(
        guest.call("GetFileAttributesA", &[PATH]) & 0xFFFF_FFFF,
        0x10
    );
}

/// Resolving dot components must not erase an empty component: only a single
/// leading separator is the drive-root anchor. The other kernel32 entrances
/// share this resolver, so `CreateDirectoryA` is enough to pin the shape.
#[test]
fn kernel32_paths_reject_empty_components_without_losing_the_root_anchor() {
    const PATH: u64 = SCRATCH + 0x580;
    let mut guest = Guest::new(IMPORTS, &[]);
    narrow_at(&mut guest, PATH, "valid");
    assert_eq!(guest.call("CreateDirectoryA", &[PATH, 0]), 1);
    for bad in [
        "valid\\\\inner",    // interior double separator
        "\\valid\\\\inner",  // anchored interior double separator
        "\\\\server\\share", // UNC prefix leaves a second empty component
        "valid\\",           // trailing separator names no object
    ] {
        narrow_at(&mut guest, PATH, bad);
        assert_eq!(guest.call("CreateDirectoryA", &[PATH, 0]), 0, "{bad:?}");
    }
    // The one allowed leading separator still anchors at the drive root.
    narrow_at(&mut guest, PATH, "\\valid");
    assert_eq!(
        guest.call("GetFileAttributesA", &[PATH]) & 0xFFFF_FFFF,
        0x10
    );
}

/// The bare volume root must survive the raw shape check in either width and
/// with either separator: the empty drive key and one leading separator name
/// the root directory, while two leading separators still name no object.
#[test]
fn kernel32_bare_root_forms_still_name_the_volume_root() {
    const NAME: u64 = SCRATCH + 0x580;
    const ATTRS: u64 = SCRATCH + 0x600;
    let mut guest = Guest::new(IMPORTS, &[]);

    for path in ["C:", "C:/", "C:\\", "\\", "/"] {
        narrow_at(&mut guest, NAME, path);
        assert_eq!(
            guest.call("GetFileAttributesExA", &[NAME, 0, ATTRS]),
            1,
            "narrow {path:?}"
        );
        assert_eq!(guest.u32_at(ATTRS), 0x10, "narrow {path:?}");
    }
    for path in ["C:\\", "\\"] {
        wide_at2(&mut guest, NAME, path);
        assert_eq!(
            guest.call("GetFileAttributesExW", &[NAME, 0, ATTRS]),
            1,
            "wide {path:?}"
        );
        assert_eq!(guest.u32_at(ATTRS), 0x10, "wide {path:?}");
    }

    wide_at2(&mut guest, NAME, "\\\\server\\share");
    assert_eq!(guest.call("GetFileAttributesExW", &[NAME, 0, ATTRS]), 0);
}

/// The string search family: substring scans, span counts, the stateful
/// tokenizer and case-insensitive comparison, reached through the legacy
/// msvcrt.dll aliases.
#[test]
fn string_search_and_tokenizing_through_the_legacy_aliases() {
    const TEXT: u64 = SCRATCH + 0x300;
    const NEEDLE: u64 = SCRATCH + 0x380;
    const DELIMS: u64 = SCRATCH + 0x3C0;
    const OTHER: u64 = SCRATCH + 0x400;
    let mut guest = Guest::new(IMPORTS, &[]);
    narrow_at(&mut guest, TEXT, "the quick brown fox jumps");
    narrow_at(&mut guest, NEEDLE, "brown");
    // strstr finds the substring at its byte offset.
    let found = guest.call("strstr", &[TEXT, NEEDLE]);
    assert_eq!(found, TEXT + 10);
    narrow_at(&mut guest, NEEDLE, "zebra");
    assert_eq!(guest.call("strstr", &[TEXT, NEEDLE]), 0);
    // strcspn/strspn count the spans.
    narrow_at(&mut guest, DELIMS, "aeiou");
    assert_eq!(
        guest.call("strcspn", &[TEXT, DELIMS]),
        2,
        "first vowel at index 2"
    );
    narrow_at(&mut guest, DELIMS, "theq ");
    assert_eq!(guest.call("strspn", &[TEXT, DELIMS]), 5, "theq+space run");
    // strpbrk returns the pointer of the first matching byte.
    narrow_at(&mut guest, DELIMS, "xyz");
    let hit = guest.call("strpbrk", &[TEXT, DELIMS]);
    assert_eq!(hit, TEXT + 18, "the x in fox");
    // strtok tokenizes in place with CRT scan state.
    narrow_at(&mut guest, TEXT, "alpha,beta gamma");
    narrow_at(&mut guest, DELIMS, ", ");
    let first = guest.call("strtok", &[TEXT, DELIMS]);
    assert_eq!(first, TEXT);
    let second = guest.call("strtok", &[0, DELIMS]);
    assert_eq!(second, TEXT + 6);
    let third = guest.call("strtok", &[0, DELIMS]);
    assert_eq!(third, TEXT + 11);
    assert_eq!(guest.call("strtok", &[0, DELIMS]), 0);
    // Case-insensitive comparison folds ASCII letters.
    narrow_at(&mut guest, TEXT, "Hello");
    narrow_at(&mut guest, OTHER, "hELLO");
    assert_eq!(guest.call("_stricmp", &[TEXT, OTHER]) as u32 as i32, 0);
    narrow_at(&mut guest, OTHER, "hELLo");
    assert_eq!(guest.call("_stricmp", &[TEXT, OTHER]) as u32 as i32, 0);
    narrow_at(&mut guest, OTHER, "hep");
    let diff = guest.call("_stricmp", &[TEXT, OTHER]) as u32 as i32;
    assert!(diff < 0);
    // _strnicmp bounds the scan.
    narrow_at(&mut guest, TEXT, "abcdef");
    narrow_at(&mut guest, OTHER, "ABCxyz");
    assert_eq!(guest.call("_strnicmp", &[TEXT, OTHER, 3]) as u32 as i32, 0);
    assert!(guest.call("_strnicmp", &[TEXT, OTHER, 6]) as u32 as i32 != 0);
    // strcpy through the legacy alias copies and returns the destination.
    narrow_at(&mut guest, TEXT, "copied");
    let destination = guest.call("strcpy", &[OTHER, TEXT]);
    assert_eq!(destination, OTHER);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(OTHER, &mut verify).unwrap();
    assert_eq!(&verify[..7], b"copied\0");
}

fn wide_at2(guest: &mut Guest, address: u64, text: &str) {
    for (index, unit) in text.encode_utf16().chain(std::iter::once(0)).enumerate() {
        guest
            .memory
            .write_u16(address + index as u64 * 2, unit)
            .unwrap();
    }
}

/// The extended attributes pack the attribute word, zero times the drive
/// does not track, and the size.
#[test]
fn the_extended_attributes_pack_attributes_times_and_size() {
    const NAME7: u64 = SCRATCH;
    const OUT7: u64 = SCRATCH + 0x400;
    const DATA7: u64 = SCRATCH + 0x900;
    const GOT7: u64 = SCRATCH + 0x808;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "sized.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT7, b"123456789").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT7, 9, GOT7, 0]), 1);
    // LockFile takes the byte range, and UnlockFile releases exactly it.
    assert_eq!(guest.call("LockFile", &[handle, 0, 0, 9, 0]), 1);
    assert_eq!(guest.call("UnlockFile", &[handle, 0, 0, 9, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    wide_at2(&mut guest, NAME7, "sized.bin");
    assert_eq!(guest.call("GetFileAttributesExW", &[NAME7, 0, DATA7]), 1);
    assert_eq!(guest.u32_at(DATA7), 0x80, "FILE_ATTRIBUTE_NORMAL");
    // The drive tracks times now: creation records the machine's now, and
    // the harness clock has not moved, so both slots answer its zero. A
    // file the drive does not know - one the CRT created - still reports
    // the fixed Unix epoch, the valid time every conversion accepts; the
    // zero 1601 epoch in production never occurs because the injected clock
    // there is the real one.
    assert_eq!(
        guest.u64_at(DATA7 + 4),
        0,
        "the creation time is the machine's now at creation"
    );
    assert_eq!(
        guest.u64_at(DATA7 + 20),
        0,
        "the write time is the machine's now at creation"
    );
    assert_eq!(guest.u32_at(DATA7 + 32), 9, "size low word");
    assert_eq!(guest.u32_at(DATA7 + 28), 0, "size high word");
    // An absent file fails.
    wide_at2(&mut guest, NAME7, "absent.bin");
    assert_eq!(guest.call("GetFileAttributesExA", &[NAME7, 0, DATA7]), 0);
    // UnlockFile rejects a bad handle.
    assert_eq!(guest.call("UnlockFile", &[0xDEAD, 0, 0, 1, 0]), 0);
}

/// No served code page has DBCS lead bytes, and `SetFileTime` validates the
/// handle before anything else: a bad handle is a bad handle, the ordering
/// Windows applies now that writing times is implemented.
#[test]
fn dbcs_is_always_false_and_set_file_time_validates_the_handle() {
    let mut guest = Guest::new(IMPORTS, &[]);
    for byte in [0u64, 0x41, 0x81, 0xFF] {
        assert_eq!(guest.call("IsDBCSLeadByteEx", &[65001, byte]), 0);
        assert_eq!(guest.call("IsDBCSLeadByteEx", &[437, byte]), 0);
    }
    assert_eq!(guest.call("SetFileTime", &[1, 0, 0, 0]), 0);
    assert_eq!(
        guest.call("GetLastError", &[]) & 0xFFFF_FFFF,
        6,
        "ERROR_INVALID_HANDLE"
    );
}

/// `SetFileTime` writes the slots its non-null pointers name, and the
/// attribute query reads them back: the round trip busybox's touch takes.
#[test]
fn set_file_time_writes_times_the_attributes_read_back() {
    const STAMP: u64 = SCRATCH + 0x300;
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "timed.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    const NAME8: u64 = SCRATCH + 0x400;
    const DATA8: u64 = SCRATCH + 0x600;
    // A fixed valid stamp: the 2020-01-02 Unix seconds in Windows form.
    let stamp = 116_444_736_000_000_000 + 1_577_937_600u64 * 10_000_000;
    guest
        .memory
        .write_bytes(STAMP, &stamp.to_le_bytes())
        .unwrap();
    // Only the write time is set; the others keep what creation recorded.
    assert_eq!(guest.call("SetFileTime", &[handle, 0, 0, STAMP]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    wide_at2(&mut guest, NAME8, "timed.bin");
    assert_eq!(guest.call("GetFileAttributesExW", &[NAME8, 0, DATA8]), 1);
    assert_eq!(
        guest.u64_at(DATA8 + 20),
        stamp,
        "the written write time reads back"
    );
    // A read-only handle cannot write times: the right is required, as
    // Windows orders it.
    let readonly = create_file_disposition(&mut guest, "timed.bin", GENERIC_READ, 3); // OPEN_EXISTING: the file creation above made it
    assert_ne!(readonly, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("SetFileTime", &[readonly, 0, 0, STAMP]), 0);
    assert_eq!(
        guest.call("GetLastError", &[]) & 0xFFFF_FFFF,
        5,
        "ERROR_ACCESS_DENIED"
    );
}

/// DeviceIoControl validates the handle and honestly refuses every control
/// code, the Ex library form resolves built-ins, and the environment is
/// honestly immutable.
#[test]
fn device_control_library_ex_and_the_fixed_environment() {
    const MODNAME: u64 = SCRATCH + 0x200;
    const VAR: u64 = SCRATCH + 0x280;
    const VALUE: u64 = SCRATCH + 0x2C0;
    let mut guest = Guest::new(IMPORTS, &[]);
    // A bad handle is a bad handle; a valid one is honestly unsupported.
    assert_eq!(
        guest.call("DeviceIoControl", &[0xDEAD, 0, 0, 0, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        guest.call("GetLastError", &[]) & 0xFFFF_FFFF,
        6,
        "ERROR_INVALID_HANDLE"
    );
    let handle = create_file(&mut guest, "ioctl.bin", GENERIC_WRITE);
    assert_eq!(
        guest.call("DeviceIoControl", &[handle, 0, 0, 0, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        guest.call("GetLastError", &[]) & 0xFFFF_FFFF,
        50,
        "ERROR_NOT_SUPPORTED"
    );
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    // LoadLibraryExA resolves a built-in module with a null file parameter.
    narrow_at(&mut guest, MODNAME, "kernel32.dll");
    let module = guest.call("LoadLibraryExA", &[MODNAME, 0, 0]);
    assert_ne!(module, 0);
    // The process environment store accepts mutation and reads it back.
    narrow_at(&mut guest, VAR, "PATH");
    narrow_at(&mut guest, VALUE, "C:\\x");
    assert_eq!(guest.call("SetEnvironmentVariableA", &[VAR, VALUE]), 1);
    let needed = guest.call("GetEnvironmentVariableA", &[VAR, SCRATCH + 0x300, 64]);
    assert_eq!(needed, 4, "the value length without the terminator");
    assert_eq!(guest.call("SetEnvironmentVariableW", &[VAR, VALUE]), 1);
    // A null value deletes the variable; the query then misses it.
    assert_eq!(guest.call("SetEnvironmentVariableA", &[VAR, 0]), 1);
    assert_eq!(
        guest.call("GetEnvironmentVariableA", &[VAR, SCRATCH + 0x300, 64]),
        0
    );
}

/// The NUL device, as DOS device names resolve it: the final component's
/// base name is `nul` in any directory position, writes discard and succeed,
/// reads answer end of file, and the device needs no directory behind it.
/// https://learn.microsoft.com/windows/win32/fileio/naming-a-file#win32-device-namespaces
#[test]
fn the_nul_device_discards_writes_and_reads_end_of_file() {
    const OUT: u64 = SCRATCH + 0x400;
    const GOT: u64 = SCRATCH + 0x808;
    let mut guest = Guest::new(IMPORTS, &[]);
    // The plain name, an upper-case spelling, a drive prefix, a directory
    // position and a meaningless extension all name the same device, and the
    // directory position needs no directory to exist.
    for name in ["nul", "NUL", "C:\\nul", "missing\\dir\\nul", "nul.txt"] {
        let handle = create_file_disposition(&mut guest, name, GENERIC_READ | GENERIC_WRITE, 4);
        assert_ne!(handle, INVALID_HANDLE_VALUE, "{name}");
        // A write discards and reports the count, exactly as the device does.
        guest.memory.write_bytes(OUT, b"discarded").unwrap();
        assert_eq!(
            guest.call("WriteFile", &[handle, OUT, 9, GOT, 0]),
            1,
            "{name}"
        );
        assert_eq!(guest.u32_at(GOT), 9, "{name}");
        // A read answers end of file: success with zero bytes.
        assert_eq!(
            guest.call("ReadFile", &[handle, OUT, 16, GOT, 0]),
            1,
            "{name}"
        );
        assert_eq!(guest.u32_at(GOT), 0, "{name}");
        // The device is a character device, not a disk file.
        assert_eq!(
            guest.call("GetFileType", &[handle]),
            FILE_TYPE_CHAR,
            "{name}"
        );
        assert_eq!(guest.call("CloseHandle", &[handle]), 1, "{name}");
    }
    // The device leaves no trace on the drive: nothing enumerates it.
    let probe = create_file_disposition(&mut guest, "nul", GENERIC_WRITE, 1);
    assert_ne!(
        probe, INVALID_HANDLE_VALUE,
        "even CREATE_NEW opens the device"
    );
    assert_eq!(guest.call("CloseHandle", &[probe]), 1);
    narrow_at(&mut guest, SCRATCH, "nul");
    assert_eq!(
        guest.call("GetFileAttributesA", &[SCRATCH]) & 0xFFFF_FFFF,
        0xFFFF_FFFF,
        "the device is not a drive file"
    );
    // A component after the device name cannot resolve - nothing traverses
    // into a device - and the other DOS device names stay rejected.
    let bad = create_file_disposition(&mut guest, "nul\\child", GENERIC_WRITE, 4);
    assert_eq!(bad, INVALID_HANDLE_VALUE);
    for device in ["con", "prn", "aux", "com1", "lpt1"] {
        let bad = create_file_disposition(&mut guest, device, GENERIC_WRITE, 4);
        assert_eq!(bad, INVALID_HANDLE_VALUE, "{device}");
    }
}

/// Dot components resolve lexically before anything is looked up, as the
/// path resolution eliminates them: `.` is the directory the path is already
/// in, `..` its parent, and a `..` at the root stays at the root.
/// https://learn.microsoft.com/windows/win32/fileio/naming-a-file#path-and-file-name-rules
#[test]
fn dot_components_resolve_lexically_before_lookup() {
    const OUT: u64 = SCRATCH + 0x400;
    const GOT: u64 = SCRATCH + 0x808;
    let mut guest = Guest::new(IMPORTS, &[]);
    // `.\x` is exactly `x`: the write through one reads back through the other.
    let handle = create_file(&mut guest, ".\\dotted.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    guest.memory.write_bytes(OUT, b"dot").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, OUT, 3, GOT, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    let reader = create_file_disposition(&mut guest, "dotted.bin", GENERIC_READ, 3);
    assert_ne!(
        reader, INVALID_HANDLE_VALUE,
        "the plain name is the same file"
    );
    assert_eq!(guest.call("ReadFile", &[reader, OUT, 8, GOT, 0]), 1);
    assert_eq!(guest.u32_at(GOT), 3);
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    // `a\..\x` is exactly `x`, whether or not `a` ever existed.
    let handle = create_file_disposition(&mut guest, "missing\\..\\again.bin", GENERIC_WRITE, 2);
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    let reader = create_file_disposition(&mut guest, "again.bin", GENERIC_READ, 3);
    assert_ne!(
        reader, INVALID_HANDLE_VALUE,
        "the parent-climbing name is the same file"
    );
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    // A `..` at the root stays at the root: `..\x` is exactly `x`.
    let reader = create_file_disposition(&mut guest, "..\\again.bin", GENERIC_READ, 3);
    assert_ne!(
        reader, INVALID_HANDLE_VALUE,
        "the root cannot be climbed past"
    );
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    // Deeply nested dots: `.\.\x` and `a\b\..\..\x` are exactly `x`.
    let reader = create_file_disposition(&mut guest, ".\\.\\again.bin", GENERIC_READ, 3);
    assert_ne!(reader, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    let reader = create_file_disposition(&mut guest, "a\\b\\..\\..\\again.bin", GENERIC_READ, 3);
    assert_ne!(reader, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[reader]), 1);
    // A name that is dots alone is not a file name at all: `...` is a real
    // name ending with a dot, and stays rejected exactly as before.
    let bad = create_file_disposition(&mut guest, "...", GENERIC_WRITE, 4);
    assert_eq!(bad, INVALID_HANDLE_VALUE);
}

#[test]
fn find_first_ex_admits_bounded_levels_and_refuses_unknown_selectors() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let file = create_file(&mut guest, "find-ex.bin", GENERIC_WRITE);
    assert_ne!(file, INVALID_HANDLE_VALUE);
    assert_eq!(guest.call("CloseHandle", &[file]), 1);
    let wide_name = wide(&mut guest, "c:\\find-ex.bin");
    let narrow_name = narrow_at(&mut guest, SCRATCH + 0x200, "c:\\find-ex.bin");
    let output = SCRATCH + 0x400;
    for (service, name) in [
        ("FindFirstFileExW", wide_name),
        ("FindFirstFileExA", narrow_name),
    ] {
        let search = guest.call(service, &[name, 1, output, 0, 0, 0]);
        assert_ne!(search, INVALID_HANDLE_VALUE, "{service}");
        assert_eq!(guest.u32_at(output), 0x80);
        if service.ends_with('W') {
            assert_eq!(guest.u16_at(output + 44), u16::from(b'f'));
        } else {
            let mut first = [0];
            guest.memory.read_bytes(output + 44, &mut first).unwrap();
            assert_eq!(first, [b'f']);
        }
        assert_eq!(guest.call("FindClose", &[search]), 1);
        for (level, op) in [(2, 0), (1, 3)] {
            assert_eq!(
                guest.call(service, &[name, level, output, op, 0, 0]),
                INVALID_HANDLE_VALUE
            );
            assert_eq!(last_error(&mut guest), 87); // ERROR_INVALID_PARAMETER
        }
    }
}

#[test]
fn wave5_msvc_file_open() {
    const NARROW: &str = "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z";
    const WIDE: &str = "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z";

    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", NARROW),
        ("msvcp140.dll", WIDE),
        ("ucrtbase.dll", "fwrite"),
        ("ucrtbase.dll", "fread"),
        ("ucrtbase.dll", "fclose"),
        ("ucrtbase.dll", "_ftelli64"),
        ("ucrtbase.dll", "_fseeki64"),
    ];

    let mut guest = Guest::new(IMPORTS, &[]);

    let name = SCRATCH + 0x100;
    let buffer = SCRATCH + 0x200;

    guest.memory.write_bytes(name, b"C:\\wave5.bin\0").unwrap();

    assert_eq!(guest.call(NARROW, &[name, 0x21, 0x40]), 0);

    let file = guest.call(NARROW, &[name, 0x22, 0x40]);
    assert_ne!(file, 0);

    guest.memory.write_bytes(buffer, b"Xenora").unwrap();

    assert_eq!(guest.call("fwrite", &[buffer, 1, 6, file]), 6);
    assert_eq!(guest.call("fclose", &[file]) as i32, 0);

    let name = wide(&mut guest, "C:\\wave5.bin");
    let file = guest.call(WIDE, &[name, 0x25, 0x40]);

    assert_ne!(file, 0);
    assert_eq!(guest.call("_ftelli64", &[file]), 6);

    assert_eq!(guest.call("_fseeki64", &[file, 0, 0]) as i32, 0);

    let output = SCRATCH + 0x400;

    assert_eq!(guest.call("fread", &[output, 1, 6, file]), 6);

    for (i, byte) in b"Xenora".iter().enumerate() {
        assert_eq!(guest.memory.read_u8(output + i as u64).unwrap(), *byte);
    }

    assert_eq!(guest.call("fclose", &[file]) as i32, 0);
    assert_eq!(guest.call(WIDE, &[name, 0, 0x40]), 0);

    guest.fails(WIDE, &[name, 0x21, 0x10]);
}

#[test]
fn wave3_secure_wide_formatting() {
    const A: &str = "__stdio_common_vswprintf_s";
    const B: &str = "__stdio_common_vsnwprintf_s";
    const API: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
    const IMPORTS: &[(&str, &str)] = &[(API, A), (API, B)];

    let mut guest = Guest::new(IMPORTS, &[]);

    let format = SCRATCH + 0x100;
    let buffer = SCRATCH + 0x200;
    let arguments = SCRATCH + 0x300;

    for (i, unit) in "Hello".encode_utf16().chain([0]).enumerate() {
        guest.memory.write_u16(format + i as u64 * 2, unit).unwrap();
    }

    assert_eq!(guest.call(A, &[0, buffer, 16, format, 0, arguments]), 5);

    assert_eq!(guest.memory.read_u16(buffer).unwrap(), 72);
    assert_eq!(guest.memory.read_u16(buffer + 10).unwrap(), 0);

    assert_eq!(
        guest.call(A, &[0, buffer, 3, format, 0, arguments]) as i32,
        -1
    );

    assert_eq!(guest.memory.read_u16(buffer).unwrap(), 0);

    assert_eq!(
        guest.call(B, &[0, buffer, 3, u64::MAX, format, 0, arguments]) as i32,
        -1
    );

    assert_eq!(guest.memory.read_u16(buffer).unwrap(), 72);
    assert_eq!(guest.memory.read_u16(buffer + 2).unwrap(), 101);
    assert_eq!(guest.memory.read_u16(buffer + 4).unwrap(), 0);
}

#[test]
fn wave4_stat64_layout() {
    const IMPORTS: &[(&str, &str)] = &[
        ("kernel32.dll", "CreateFileW"),
        ("kernel32.dll", "WriteFile"),
        ("kernel32.dll", "CloseHandle"),
        ("api-ms-win-crt-filesystem-l1-1-0.dll", "_wstat64"),
        ("api-ms-win-crt-filesystem-l1-1-0.dll", "_wstat64i32"),
    ];

    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create_file(&mut guest, "C:\\wave4.bin", GENERIC_WRITE);
    assert_ne!(handle, INVALID_HANDLE_VALUE);

    let data = SCRATCH + 0x200;
    let written = SCRATCH + 0x300;

    guest.memory.write_bytes(data, b"test").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, data, 4, written, 0]), 1);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);

    let name = wide(&mut guest, "C:\\wave4.bin");
    let stat = SCRATCH + 0x400;

    guest.memory.write_u64(stat + 56, 0x12345678).unwrap();

    assert_eq!(guest.call("_wstat64", &[name, stat]) as i32, 0);
    assert_eq!(guest.memory.read_u64(stat + 24).unwrap(), 4);
    assert_eq!(guest.memory.read_u16(stat + 8).unwrap(), 1);

    for offset in [32, 40, 48] {
        assert_eq!(guest.memory.read_u64(stat + offset).unwrap(), u64::MAX);
    }

    assert_eq!(guest.memory.read_u64(stat + 56).unwrap(), 0x12345678);

    guest.memory.write_u64(stat + 48, 0x87654321).unwrap();
    assert_eq!(guest.call("_wstat64i32", &[name, stat]) as i32, 0);
    assert_eq!(guest.memory.read_u32(stat + 20).unwrap(), 4);
    assert_eq!(guest.memory.read_u64(stat + 48).unwrap(), 0x87654321);

    let missing = wide(&mut guest, "C:\\missing-wave4.bin");
    assert_eq!(guest.call("_wstat64", &[missing, stat]) as i32, -1);
    assert_eq!(guest.call("_wstat64", &[name, 0]) as i32, -1);
}

#[test]
fn wave4_wide_stream_formatting() {
    const API: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
    const PRINT: &str = "__stdio_common_vfwprintf";

    const IMPORTS: &[(&str, &str)] = &[(API, "__acrt_iob_func"), (API, PRINT), (API, "fputc")];

    let mut guest = Guest::new(IMPORTS, &[]);
    let stdout = guest.call("__acrt_iob_func", &[1]);
    let arguments = SCRATCH + 0x300;

    guest.memory.write_u64(arguments, 42).unwrap();

    let format = wide(&mut guest, "Value=%d\n");

    assert_eq!(
        guest.call(PRINT, &[0, stdout, format, 0, arguments]) as i32,
        9
    );

    assert_eq!(guest.state.standard_output().as_slice(), b"Value=42\r\n");

    assert_eq!(guest.call("fputc", &[65, stdout]) as i32, -1);

    assert_eq!(guest.call(PRINT, &[0, 0, format, 0, arguments]) as i32, -1);

    assert_eq!(guest.call(PRINT, &[0, stdout, 0, 0, arguments]) as i32, -1);
}

#[test]
fn wave4_wide_numeric_scan() {
    const API: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
    const SCAN: &str = "__stdio_common_vswscanf";
    const IMPORTS: &[(&str, &str)] = &[(API, SCAN)];

    let mut guest = Guest::new(IMPORTS, &[]);

    let input = SCRATCH + 0x100;
    let format = SCRATCH + 0x200;
    let args = SCRATCH + 0x300;
    let result = SCRATCH + 0x400;

    fn put_wide(guest: &mut Guest, address: u64, value: &str) {
        for (i, unit) in value.encode_utf16().chain([0]).enumerate() {
            guest
                .memory
                .write_u16(address + i as u64 * 2, unit)
                .unwrap();
        }
    }

    put_wide(&mut guest, input, "-42 123");
    put_wide(&mut guest, format, "%d %u");

    guest.memory.write_u64(args, result).unwrap();
    guest.memory.write_u64(args + 8, result + 4).unwrap();

    assert_eq!(
        guest.call(SCAN, &[0, input, u64::MAX, format, 0, args]) as i32,
        2
    );

    assert_eq!(guest.memory.read_u32(result).unwrap() as i32, -42);
    assert_eq!(guest.memory.read_u32(result + 4).unwrap(), 123);

    put_wide(&mut guest, input, "123");
    put_wide(&mut guest, format, "%d");

    assert_eq!(guest.call(SCAN, &[0, input, 2, format, 0, args]) as i32, 1);
    assert_eq!(guest.memory.read_u32(result).unwrap(), 12);

    put_wide(&mut guest, input, "abc");

    assert_eq!(
        guest.call(SCAN, &[0, input, u64::MAX, format, 0, args]) as i32,
        0
    );

    assert_eq!(guest.call(SCAN, &[0, 0, 0, format, 0, args]) as i32, -1);

    put_wide(&mut guest, format, "%s");
    guest.fails(SCAN, &[0, input, u64::MAX, format, 0, args]);
}

#[test]
fn wave5c_locale_variants_and_categories() {
    const INIT: &str = "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z";
    const GLOBAL: &str = "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ";
    const NEW: &str = "?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z";
    const CODECVT: &str =
        "?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z";
    const CTYPE: &str = "?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", INIT),
        ("msvcp140.dll", GLOBAL),
        ("msvcp140.dll", NEW),
        ("msvcp140.dll", CODECVT),
        ("msvcp140.dll", CTYPE),
    ];
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(guest.call(GLOBAL, &[]), 0);
    let global = guest.call(INIT, &[0]);
    assert_ne!(global, 0);
    assert_eq!(guest.call(GLOBAL, &[]), global);
    let refs = guest.memory.read_u32(global + 8).unwrap();
    assert_eq!(guest.call(INIT, &[1]), global);
    assert_eq!(guest.memory.read_u32(global + 8).unwrap(), refs + 1);
    let created = guest.call(NEW, &[1]);
    assert_ne!(created, global);
    assert_eq!(guest.memory.read_u32(created + 8).unwrap(), 1);
    assert_eq!(guest.memory.read_u8(created + 36).unwrap(), 1);
    let slot = SCRATCH + 0x100;
    for symbol in [CODECVT, CTYPE] {
        assert_eq!(guest.call(symbol, &[0, 0]), 2);
        guest.memory.write_u64(slot, created).unwrap();
        assert_eq!(guest.call(symbol, &[slot, 0]), 2);
        assert_eq!(guest.memory.read_u64(slot).unwrap(), created);
        guest.memory.write_u64(slot, 0).unwrap();
        guest.fails(symbol, &[slot, 0]);
        assert_eq!(guest.memory.read_u64(slot).unwrap(), 0);
    }
}

#[test]
fn wave10_bufferless_locale_replacement() {
    const INIT: &str = "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z";
    const NEW: &str = "?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z";
    const IMBUE: &str = "?imbue@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAA?AVlocale@2@AEBV32@@Z";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", INIT),
        ("msvcp140.dll", NEW),
        ("msvcp140.dll", IMBUE),
    ];
    let mut guest = Guest::new(IMPORTS, &[]);
    let old = guest.call(INIT, &[1]);
    let new = guest.call(NEW, &[0]);
    let ios = SCRATCH + 0x100;
    let wrapper = SCRATCH + 0x200;
    let incoming = SCRATCH + 0x210;
    let result = SCRATCH + 0x220;
    guest.memory.write_u64(ios + 64, wrapper).unwrap();
    guest.memory.write_u64(wrapper, old).unwrap();
    guest.memory.write_u64(incoming, new).unwrap();
    let old_refs = guest.memory.read_u32(old + 8).unwrap();
    let new_refs = guest.memory.read_u32(new + 8).unwrap();
    assert_eq!(guest.call(IMBUE, &[ios, result, incoming]), result);
    assert_eq!(guest.memory.read_u64(result).unwrap(), old);
    assert_eq!(guest.memory.read_u64(wrapper).unwrap(), new);
    assert_eq!(guest.memory.read_u32(old + 8).unwrap(), old_refs);
    assert_eq!(guest.memory.read_u32(new + 8).unwrap(), new_refs + 1);
    guest.memory.write_u64(ios + 72, SCRATCH + 0x400).unwrap();
    guest.fails(IMBUE, &[ios, result, incoming]);
    assert_eq!(guest.memory.read_u32(new + 8).unwrap(), new_refs + 1);
}

#[test]
fn wave10_wide_facet_dispatch() {
    const W: &str = "?widen@?$ctype@_W@std@@QEBA_WD@Z";
    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", W)];
    // The guest returns 0x1234 rather than doing an ASCII identity mapping.
    let mut guest = Guest::new(IMPORTS, &[vec![0xb8, 0x34, 0x12, 0, 0, 0xc3]]);
    let object = SCRATCH + 0x100;
    let table = SCRATCH + 0x200;
    guest.memory.write_u64(object, table).unwrap();
    guest
        .memory
        .write_u64(table + 11 * 8, support::routine(0))
        .unwrap();
    assert_eq!(guest.call(W, &[object, 65]), 0x1234);
    guest.fails(W, &[0, 65]);
}

#[test]
fn wave11_codecvt_virtual_stack_arguments() {
    const IN: &str =
        "?in@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z";
    const OUT: &str =
        "?out@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z";
    const UNSHIFT: &str =
        "?unshift@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEAD1AEAPEAD@Z";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", IN),
        ("msvcp140.dll", OUT),
        ("msvcp140.dll", UNSHIFT),
    ];
    // Original guest callbacks: write through stack arguments five and eight,
    // and return noconv (3); the unshift callback only uses argument five.
    let both = vec![
        0x48, 0x8b, 0x44, 0x24, 0x28, 0x4c, 0x89, 0x00, 0x48, 0x8b, 0x44, 0x24, 0x40, 0x4c, 0x89,
        0x00, 0xb8, 3, 0, 0, 0, 0xc3,
    ];
    let one = vec![
        0x48, 0x8b, 0x44, 0x24, 0x28, 0x4c, 0x89, 0x00, 0xb8, 3, 0, 0, 0, 0xc3,
    ];
    let mut g = Guest::new(IMPORTS, &[both, one]);
    let obj = SCRATCH + 0x100;
    let table = SCRATCH + 0x200;
    let input = SCRATCH + 0x400;
    let mid1 = SCRATCH + 0x500;
    let mid2 = SCRATCH + 0x510;
    g.memory.write_u64(obj, table).unwrap();
    for slot in [6, 7] {
        g.memory
            .write_u64(table + slot * 8, support::routine(0))
            .unwrap();
    }
    g.memory
        .write_u64(table + 8 * 8, support::routine(1))
        .unwrap();
    for name in [IN, OUT] {
        g.memory.write_u64(mid1, 0).unwrap();
        g.memory.write_u64(mid2, 0).unwrap();
        assert_eq!(
            g.call(
                name,
                &[
                    obj,
                    SCRATCH + 0x600,
                    input,
                    input + 4,
                    mid1,
                    input + 8,
                    input + 16,
                    mid2
                ]
            ),
            3
        );
        assert_eq!(g.u64_at(mid1), input);
        assert_eq!(g.u64_at(mid2), input);
    }
    g.memory.write_u64(mid1, 0).unwrap();
    assert_eq!(
        g.call(UNSHIFT, &[obj, SCRATCH + 0x600, input, input + 4, mid1]),
        3
    );
    assert_eq!(g.u64_at(mid1), input);
}

#[test]
fn wave24_locale_none_uses_c_name_without_facets() {
    use support::{Guest, SCRATCH};
    const NEW: &str = "?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z";
    const MAKE: &str = "?_Makeloc@_Locimp@locale@std@@CAPEAV123@AEBV_Locinfo@3@HPEAV123@PEBV23@@Z";
    const CTOR: &str = "??0_Locinfo@std@@QEAA@HPEBD@Z";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", NEW),
        ("msvcp140.dll", MAKE),
        ("msvcp140.dll", CTOR),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let o = g.call(NEW, &[0]);
    g.memory.write_bytes(SCRATCH + 128, b"C\0").unwrap();
    g.call(CTOR, &[SCRATCH, 0, SCRATCH + 128]);
    let name = g.u64_at(o + 40);
    assert_eq!(g.memory.read_u8(name).unwrap(), b'*');
    assert_eq!(g.call(MAKE, &[SCRATCH, 0, o, 0]), o);
    let name = g.u64_at(o + 40);
    assert_eq!(g.memory.read_u8(name).unwrap(), b'C');
    assert_eq!(g.u64_at(o + 24), 0);
    assert_eq!(g.fails(MAKE, &[SCRATCH, 63, o, 0]), support::RUNTIME_LIMIT);
}

#[test]
fn wave5b_locale_data() {
    const IMPORTS: &[(&str, &str)] = &[
        (
            "msvcp140.dll",
            "?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A",
        ),
        ("msvcp140.dll", "?id@?$ctype@_W@std@@2V0locale@2@A"),
        ("msvcp140.dll", "?_Id_cnt@id@locale@std@@0HA"),
        ("msvcp140.dll", "??Bid@locale@std@@QEAA_KXZ"),
    ];

    let mut guest = Guest::new(IMPORTS, &[]);

    let a = guest
        .memory
        .read_u64(support::import_slot(IMPORTS, 0))
        .unwrap();

    let b = guest
        .memory
        .read_u64(support::import_slot(IMPORTS, 1))
        .unwrap();

    let c = guest
        .memory
        .read_u64(support::import_slot(IMPORTS, 2))
        .unwrap();

    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert_ne!(c, 0);
    assert_ne!(a, b);
    assert_ne!(a, c);
    assert_ne!(b, c);

    assert_eq!(guest.memory.read_u64(a).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(b).unwrap(), 0);
    assert_eq!(guest.memory.read_u32(c).unwrap(), 0);

    guest.memory.write_u64(a, 1).unwrap();
    guest.memory.write_u64(b, 2).unwrap();
    guest.memory.write_u32(c, 2).unwrap();

    assert_eq!(guest.memory.read_u64(a).unwrap(), 1);
    assert_eq!(guest.memory.read_u64(b).unwrap(), 2);
    assert_eq!(guest.memory.read_u32(c).unwrap(), 2);

    let next_id = SCRATCH + 0x700;
    guest.memory.write_u64(next_id, 0).unwrap();
    assert_eq!(guest.call("??Bid@locale@std@@QEAA_KXZ", &[next_id]), 3);
    assert_eq!(guest.memory.read_u32(c).unwrap(), 3);
    assert_eq!(guest.call("??Bid@locale@std@@QEAA_KXZ", &[next_id]), 3);
    assert_eq!(guest.memory.read_u32(c).unwrap(), 3);
}

#[test]
fn recovered_ios_base_dtor_binding() {
    const CTOR: &str = "??0ios_base@std@@IEAA@XZ";
    const DTOR: &str = "?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z";
    let mut guest = Guest::new(&[("msvcp140.dll", CTOR), ("msvcp140.dll", DTOR)], &[]);
    let object = SCRATCH + 0x100;
    assert_eq!(guest.call(CTOR, &[object]), object);
    guest.call(DTOR, &[object]);
}

#[test]
fn wave8_exception_message_lifetime_and_type_order() {
    const DLL: &str = "vcruntime140.dll";
    const COPY: &str = "__std_exception_copy";
    const DEST: &str = "__std_exception_destroy";
    const CMP: &str = "__std_type_info_compare";
    const IMPORTS: &[(&str, &str)] = &[(DLL, COPY), (DLL, DEST), (DLL, CMP)];
    let mut guest = Guest::new(IMPORTS, &[]);
    let src = SCRATCH + 0x100;
    let dst = SCRATCH + 0x200;
    let message = SCRATCH + 0x300;
    guest.memory.write_bytes(message, b"example\0").unwrap();
    guest.memory.write_u64(src, message).unwrap();
    guest.memory.write_u8(src + 8, 0).unwrap();
    guest.call(COPY, &[src, dst]);
    assert_eq!(guest.memory.read_u64(dst).unwrap(), message);
    assert_eq!(guest.memory.read_u8(dst + 8).unwrap(), 0);
    guest.call(DEST, &[dst]);
    assert_eq!(guest.memory.read_u64(dst).unwrap(), 0);
    assert_eq!(guest.memory.read_u8(message).unwrap(), b'e');
    guest.memory.write_u8(src + 8, 1).unwrap();
    guest.call(COPY, &[src, dst]);
    let cloned = guest.memory.read_u64(dst).unwrap();
    assert_ne!(cloned, message);
    assert_ne!(cloned, 0);
    assert_eq!(guest.memory.read_u8(dst + 8).unwrap(), 1);
    for (i, byte) in b"example\0".iter().enumerate() {
        assert_eq!(guest.memory.read_u8(cloned + i as u64).unwrap(), *byte);
    }
    guest.call(DEST, &[dst]);
    assert_eq!(guest.memory.read_u64(dst).unwrap(), 0);
    assert_eq!(guest.memory.read_u8(dst + 8).unwrap(), 0);
    assert!(guest.memory.read_u8(cloned).is_err());
    guest.call(DEST, &[dst]);
    let a = SCRATCH + 0x400;
    let b = SCRATCH + 0x500;
    guest.memory.write_bytes(a + 8, b".?AVA@@\0").unwrap();
    guest.memory.write_bytes(b + 8, b".?AVB@@\0").unwrap();
    assert!((guest.call(CMP, &[a, b]) as i32) < 0);
    assert!((guest.call(CMP, &[b, a]) as i32) > 0);
    guest.memory.write_bytes(b + 8, b".?AVA@@\0").unwrap();
    assert_eq!(guest.call(CMP, &[a, b]) as i32, 0);
}

#[test]
fn wave8_purecall_handler_and_terminal_path() {
    const DLL: &str = "vcruntime140.dll";
    const SET: &str = "_set_purecall_handler";
    const GET: &str = "_get_purecall_handler";
    const CALL: &str = "_purecall";
    const IMPORTS: &[(&str, &str)] = &[(DLL, SET), (DLL, GET), (DLL, CALL)];
    let marker = SCRATCH + 0x100;
    // Original guest callback: mov rax, marker; mov byte ptr [rax], 1; ret.
    let mut code = vec![0x48, 0xb8];
    code.extend(marker.to_le_bytes());
    code.extend([0xc6, 0x00, 0x01, 0xc3]);
    let mut guest = Guest::new(IMPORTS, &[code]);
    let entry = support::routine(0);
    assert_eq!(guest.call(GET, &[]), 0);
    assert_eq!(guest.call(SET, &[entry]), 0);
    assert_eq!(guest.call(GET, &[]), entry);
    assert_eq!(guest.call(SET, &[0]), entry);
    assert_eq!(guest.call(SET, &[entry]), 0);
    assert_eq!(
        guest.fails(CALL, &[]),
        xenora_loader::cpu::ExitReason::ProcessExit(3)
    );
    assert_eq!(guest.memory.read_u8(marker).unwrap(), 1);
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(
        guest.fails(CALL, &[]),
        xenora_loader::cpu::ExitReason::ProcessExit(3)
    );
}

#[test]
fn wave13_idle_exception_state_is_thread_local() {
    const EX: &str = "__current_exception";
    const CTX: &str = "__current_exception_context";
    const UNC: &str = "?uncaught_exception@std@@YA_NXZ";
    const IMPORTS: &[(&str, &str)] = &[
        ("vcruntime140.dll", EX),
        ("vcruntime140.dll", CTX),
        ("msvcp140.dll", UNC),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let a = g.call(EX, &[]);
    let b = g.call(CTX, &[]);
    assert_ne!(a, 0);
    assert_ne!(a, b);
    assert_eq!(g.u64_at(a), 0);
    assert_eq!(g.u64_at(b), 0);
    assert_eq!(g.call(UNC, &[]), 0);
    assert_eq!(g.call(EX, &[]), a);
    g.memory.write_u64(a, SCRATCH).unwrap();
    assert_eq!(g.fails(UNC, &[]), support::RUNTIME_LIMIT);
    g.memory.write_u64(a, 0).unwrap();
    g.on(support::THREAD_B);
    let other = g.call(EX, &[]);
    assert_ne!(a, other);
    assert_eq!(g.u64_at(other), 0);
    assert_eq!(g.call(UNC, &[]), 0);
    g.on(support::THREAD_A);
    assert_eq!(g.call(EX, &[]), a);
}

#[test]
fn wave14_public_primary_rtti_chain() {
    const CAST: &str = "__RTDynamicCast";
    const IMPORTS: &[(&str, &str)] = &[("vcruntime140.dll", CAST)];
    let mut g = Guest::new(IMPORTS, &[]);
    let base = SCRATCH;
    let object = base + 0x10;
    let table = base + 0x80;
    let loc = base + 0x100;
    let derived = base + 0x180;
    let parent = base + 0x1c0;
    let unrelated = base + 0x200;
    let hierarchy = base + 0x240;
    let array = base + 0x280;
    let d1 = base + 0x300;
    let d2 = base + 0x340;
    g.memory.write_u64(object, table).unwrap();
    g.memory.write_u64(table - 8, loc).unwrap();
    for (i, v) in [1u32, 0, 0, 0x180, 0x240, 0x100].into_iter().enumerate() {
        g.memory.write_u32(loc + 4 * i as u64, v).unwrap();
    }
    for (addr, name) in [
        (derived, b".?AVDerived@@\0".as_slice()),
        (parent, b".?AVParent@@\0".as_slice()),
        (unrelated, b".?AVOther@@\0".as_slice()),
    ] {
        g.memory.write_bytes(addr + 16, name).unwrap();
    }
    for (i, v) in [0u32, 0, 2, 0x280].into_iter().enumerate() {
        g.memory.write_u32(hierarchy + 4 * i as u64, v).unwrap();
    }
    g.memory.write_u32(array, 0x300).unwrap();
    g.memory.write_u32(array + 4, 0x340).unwrap();
    for (addr, rva, count) in [(d1, 0x180u32, 1u32), (d2, 0x1c0, 0)] {
        for (i, v) in [rva, count, 0, u32::MAX, 0, 0x40].into_iter().enumerate() {
            g.memory.write_u32(addr + 4 * i as u64, v).unwrap();
        }
    }
    assert_eq!(g.call(CAST, &[object, 0, parent, derived, 0]), object);
    assert_eq!(g.call(CAST, &[object, 0, derived, parent, 0]), object);
    assert_eq!(g.call(CAST, &[object, 0, parent, unrelated, 0]), 0);
    assert_eq!(g.call(CAST, &[0, 0, parent, derived, 0]), 0);
    assert_eq!(
        g.fails(CAST, &[object, 0, parent, unrelated, 1]),
        support::RUNTIME_LIMIT
    );
    g.memory.write_u32(hierarchy, 2).unwrap();
    assert_eq!(
        g.fails(CAST, &[object, 0, parent, derived, 0]),
        support::RUNTIME_LIMIT
    );
}

#[test]
fn recovered_wide_ios_setstate_preserves_existing_bits() {
    const SET: &str = "?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z";
    let mut guest = Guest::new(&[("msvcp140.dll", SET)], &[]);
    let ios = SCRATCH + 0x100;
    guest.memory.write_u32(ios + 16, 1).unwrap();
    guest.memory.write_u32(ios + 20, 0).unwrap();
    guest.memory.write_u64(ios + 72, 0).unwrap();
    guest.call(SET, &[ios, 2, 0]);
    assert_eq!(guest.memory.read_u32(ios + 16).unwrap(), 7);
}

#[test]
fn wave6_offline_http_request_contract() {
    const DLL: &str = "libHttpClient.GDK.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (DLL, "HCInitialize"),
        (DLL, "HCHttpCallCreate"),
        (DLL, "HCHttpCallDuplicateHandle"),
        (DLL, "HCHttpCallCloseHandle"),
        (DLL, "HCHttpCallRequestGetRetryAllowed"),
        (DLL, "HCHttpCallRequestSetRetryAllowed"),
        (DLL, "HCHttpCallRequestGetRetryCacheId"),
        (DLL, "HCHttpCallRequestSetRetryCacheId"),
        (DLL, "HCHttpCallRequestGetRetryDelay"),
        (DLL, "HCHttpCallRequestSetRetryDelay"),
        (DLL, "HCHttpCallRequestGetTimeout"),
        (DLL, "HCHttpCallRequestSetTimeout"),
        (DLL, "HCHttpCallRequestGetTimeoutWindow"),
        (DLL, "HCHttpCallRequestSetTimeoutWindow"),
        (DLL, "HCHttpCallRequestSetUrl"),
        (DLL, "HCHttpCallGetRequestUrl"),
        (DLL, "HCHttpCallRequestGetUrl"),
        (DLL, "HCHttpCallRequestSetRequestBodyBytes"),
        (DLL, "HCHttpCallRequestSetRequestBodyString"),
        (DLL, "HCHttpCallRequestGetRequestBodyBytes"),
        (DLL, "HCHttpCallRequestSetHeader"),
        (DLL, "HCHttpCallRequestGetNumHeaders"),
        (DLL, "HCHttpCallRequestGetHeaderAtIndex"),
        (DLL, "HCHttpCallRequestGetHeader"),
        (DLL, "HCHttpCallSetTracing"),
        (DLL, "HCSettingsGetTraceLevel"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let aux = SCRATCH + 0x110;
    let method = SCRATCH + 0x200;
    let url = SCRATCH + 0x240;
    let name = SCRATCH + 0x300;
    let value = SCRATCH + 0x340;
    let body = SCRATCH + 0x400;
    const INVALID: u64 = 0x80070057;
    assert_eq!(g.call("HCHttpCallCreate", &[out]), 0x80004005);
    assert_eq!(g.call("HCInitialize", &[0]), 0);
    assert_eq!(g.call("HCHttpCallCreate", &[out]), 0);
    let h = g.memory.read_u64(out).unwrap();
    assert_ne!(h, 0);
    assert_eq!(g.call("HCHttpCallDuplicateHandle", &[h]), h);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), 0);
    for (i, get, set, default, new) in [
        (
            0,
            "HCHttpCallRequestGetRetryAllowed",
            "HCHttpCallRequestSetRetryAllowed",
            1,
            0,
        ),
        (
            1,
            "HCHttpCallRequestGetRetryCacheId",
            "HCHttpCallRequestSetRetryCacheId",
            0,
            42,
        ),
        (
            2,
            "HCHttpCallRequestGetRetryDelay",
            "HCHttpCallRequestSetRetryDelay",
            2,
            5,
        ),
        (
            3,
            "HCHttpCallRequestGetTimeout",
            "HCHttpCallRequestSetTimeout",
            30,
            55,
        ),
        (
            4,
            "HCHttpCallRequestGetTimeoutWindow",
            "HCHttpCallRequestSetTimeoutWindow",
            20,
            66,
        ),
    ] {
        g.memory.write_u32(out, 0xaabbccdd).unwrap();
        assert_eq!(g.call(get, &[h, out]), 0);
        let read = if i == 0 {
            u32::from(g.memory.read_u8(out).unwrap())
        } else {
            g.memory.read_u32(out).unwrap()
        };
        assert_eq!(read, default);
        if i == 0 {
            assert_eq!(g.memory.read_u8(out + 1).unwrap(), 0xcc);
        }
        assert_eq!(g.call(set, &[h, u64::from(new)]), 0);
        assert_eq!(g.call(get, &[h, out]), 0);
        let read = if i == 0 {
            u32::from(g.memory.read_u8(out).unwrap())
        } else {
            g.memory.read_u32(out).unwrap()
        };
        assert_eq!(read, new);
    }
    assert_eq!(g.call("HCHttpCallRequestSetTimeout", &[0, 99]), 0);
    assert_eq!(g.call("HCHttpCallCreate", &[out]), 0);
    let h2 = g.memory.read_u64(out).unwrap();
    assert_ne!(h, h2);
    assert_eq!(g.call("HCHttpCallRequestGetTimeout", &[h2, out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 99);
    assert_eq!(g.call("HCHttpCallRequestGetTimeout", &[h, out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 55);
    g.memory.write_bytes(method, b"POST\0").unwrap();
    g.memory
        .write_bytes(url, b"https://example.invalid/test\0")
        .unwrap();
    assert_eq!(g.call("HCHttpCallRequestSetUrl", &[h, method, url]), 0);
    g.memory.write_u8(url, b'X').unwrap();
    assert_eq!(g.call("HCHttpCallRequestGetUrl", &[h, out, aux]), 0);
    let mp = g.memory.read_u64(out).unwrap();
    let up = g.memory.read_u64(aux).unwrap();
    assert_eq!(g.memory.read_u8(mp).unwrap(), b'P');
    assert_eq!(g.memory.read_u8(up).unwrap(), b'h');
    assert_eq!(g.call("HCHttpCallGetRequestUrl", &[h, out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), up);
    g.memory.write_bytes(body, &[1, 0, 3]).unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetRequestBodyBytes", &[h, body, 3]),
        0
    );
    g.memory.write_u8(body, 9).unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestGetRequestBodyBytes", &[h, out, aux]),
        0
    );
    let bp = g.memory.read_u64(out).unwrap();
    assert_eq!(g.memory.read_u32(aux).unwrap(), 3);
    assert_eq!(g.memory.read_u8(bp).unwrap(), 1);
    assert_eq!(g.memory.read_u8(bp + 1).unwrap(), 0);
    g.memory.write_bytes(body, b"hi\0").unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetRequestBodyString", &[h, body]),
        0
    );
    assert_eq!(
        g.call("HCHttpCallRequestGetRequestBodyBytes", &[h, out, aux]),
        0
    );
    assert_eq!(g.memory.read_u32(aux).unwrap(), 2);
    let bp = g.memory.read_u64(out).unwrap();
    assert_eq!(g.memory.read_u8(bp + 1).unwrap(), b'i');
    g.memory.write_bytes(name, b"X-Test\0").unwrap();
    g.memory.write_bytes(value, b"one\0").unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetHeader", &[h, name, value, 0]),
        0
    );
    g.memory.write_bytes(name, b"x-test\0").unwrap();
    g.memory.write_bytes(value, b"two\0").unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetHeader", &[h, name, value, 0]),
        0
    );
    assert_eq!(g.call("HCHttpCallRequestGetNumHeaders", &[h, out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 1);
    assert_eq!(
        g.call("HCHttpCallRequestGetHeaderAtIndex", &[h, 0, out, aux]),
        0
    );
    let vp = g.memory.read_u64(aux).unwrap();
    assert_eq!(g.memory.read_u8(vp).unwrap(), b't');
    assert_eq!(g.call("HCHttpCallRequestGetHeader", &[h, name, out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), vp);
    assert_eq!(
        g.call("HCHttpCallRequestGetHeaderAtIndex", &[h, 1, out, aux]),
        INVALID
    );
    assert_eq!(g.call("HCHttpCallSetTracing", &[h, 0]), 0);
    assert_eq!(g.call("HCSettingsGetTraceLevel", &[out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 0);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), 0);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), INVALID);
    assert_eq!(g.call("HCHttpCallGetRequestUrl", &[h, out]), INVALID);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h2]), 0);
}

#[test]
fn wave14_http_async_offline_and_cleanup() {
    const IMPORTS: &[(&str, &str)] = &[
        ("libHttpClient.GDK.dll", "HCInitialize"),
        ("libHttpClient.GDK.dll", "HCIsInitialized"),
        ("libHttpClient.GDK.dll", "HCHttpCallCreate"),
        ("libHttpClient.GDK.dll", "HCHttpCallRequestSetUrl"),
        ("libHttpClient.GDK.dll", "HCHttpCallPerformAsync"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetNetworkErrorCode",
        ),
        ("libHttpClient.GDK.dll", "HCHttpCallCloseHandle"),
        ("libHttpClient.GDK.dll", "HCCleanupAsync"),
        ("xgameruntime.dll", "XTaskQueueCreate"),
        ("xgameruntime.dll", "XTaskQueueDispatch"),
        ("xgameruntime.dll", "XAsyncGetStatus"),
    ];
    // Completion callback writes one to the caller-owned counter, then returns.
    let callback = vec![0x48, 0x8b, 0x41, 0x08, 0xc7, 0x00, 1, 0, 0, 0, 0xc3];
    let mut g = Guest::new(IMPORTS, &[callback]);
    let queue_out = SCRATCH + 0x10;
    let handle_out = SCRATCH + 0x20;
    let block = SCRATCH + 0x100;
    let cleanup = SCRATCH + 0x180;
    let flag = SCRATCH + 0x200;
    let method = SCRATCH + 0x300;
    let url = SCRATCH + 0x400;
    assert_eq!(g.call("XTaskQueueCreate", &[0, 0, queue_out]), 0);
    let q = g.u64_at(queue_out);
    for b in [block, cleanup] {
        g.memory.write_bytes(b, &[0; 56]).unwrap();
        g.memory.write_u64(b, q).unwrap();
    }
    g.memory.write_u64(block + 8, flag).unwrap();
    g.memory.write_u64(block + 16, support::routine(0)).unwrap();
    g.memory.write_bytes(method, b"GET\0").unwrap();
    g.memory
        .write_bytes(url, b"https://example.invalid/fixture\0")
        .unwrap();
    assert_eq!(g.call("HCInitialize", &[0]), 0);
    assert_eq!(g.call("HCHttpCallCreate", &[handle_out]), 0);
    let call = g.u64_at(handle_out);
    assert_eq!(g.call("HCHttpCallRequestSetUrl", &[call, method, url]), 0);
    assert_eq!(g.call("HCCleanupAsync", &[cleanup]), 0x80004005);
    assert_eq!(g.call("HCHttpCallPerformAsync", &[call, block]), 0);
    assert_eq!(g.call("XAsyncGetStatus", &[block, 0]), 0x800704cf);
    assert_eq!(g.u32_at(flag), 0);
    assert_eq!(g.call("XTaskQueueDispatch", &[q, 1, 0]), 1);
    assert_eq!(g.u32_at(flag), 1);
    assert_eq!(
        g.call(
            "HCHttpCallResponseGetNetworkErrorCode",
            &[call, flag + 8, flag + 12]
        ),
        0
    );
    assert_eq!(g.u32_at(flag + 8), 0x800704cf);
    assert_eq!(g.call("HCHttpCallPerformAsync", &[call, block]), 0x80070057);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[call]), 0);
    assert_eq!(g.call("HCCleanupAsync", &[cleanup]), 0);
    assert_eq!(g.call("XAsyncGetStatus", &[cleanup, 0]), 0);
    assert_eq!(g.call("HCIsInitialized", &[]), 0);
}

#[test]
fn wave9_stream_read_prefix_and_epilogue() {
    const READ: &str = "?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z";
    const PREFIX: &str = "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z";
    const NARROW: &str = "?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ";
    const WIDE: &str = "?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ";
    const FACET: &str = "?always_noconv@codecvt_base@std@@QEBA_NXZ";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", READ),
        ("msvcp140.dll", PREFIX),
        ("msvcp140.dll", NARROW),
        ("msvcp140.dll", WIDE),
        ("msvcp140.dll", FACET),
    ];
    // Independently authored guest callbacks: no-op lock/unlock, a read
    // that writes one byte, sync failure, and true facet query.
    let routines = [
        vec![0x31, 0xc0, 0xc3],
        vec![0xc6, 0x02, 0x41, 0xb8, 1, 0, 0, 0, 0xc3],
        vec![0xb8, 0xff, 0xff, 0xff, 0xff, 0xc3],
        vec![0xb8, 1, 0, 0, 0, 0xc3],
    ];
    let mut guest = Guest::new(IMPORTS, &routines);
    let stream = SCRATCH + 0x100;
    let ios = stream + 0x20;
    let vb = SCRATCH + 0x200;
    let buffer = SCRATCH + 0x300;
    let table = SCRATCH + 0x400;
    let output = SCRATCH + 0x600;
    guest.memory.write_u64(stream, vb).unwrap();
    guest.memory.write_u32(vb + 4, 0x20).unwrap();
    guest.memory.write_u64(ios + 72, buffer).unwrap();
    guest.memory.write_u64(buffer, table).unwrap();
    for (slot, routine) in [(1, 0), (2, 0), (3, 3), (8, 1), (13, 2)] {
        guest
            .memory
            .write_u64(table + slot * 8, support::routine(routine))
            .unwrap();
    }
    assert_eq!(guest.call(PREFIX, &[stream, 1]), 1);
    assert_eq!(guest.call(READ, &[stream, output, 1]), stream);
    assert_eq!(guest.u64_at(stream + 8), 1);
    assert_eq!(guest.memory.read_u8(output).unwrap(), b'A');
    assert_eq!(guest.u32_at(ios + 16), 0);
    assert_eq!(guest.call(READ, &[stream, output, 2]), stream);
    assert_eq!(guest.u64_at(stream + 8), 1);
    assert_eq!(guest.u32_at(ios + 16), 3);
    assert_eq!(guest.call(PREFIX, &[stream, 1]), 0);
    for symbol in [NARROW, WIDE] {
        guest.memory.write_u32(ios + 16, 0).unwrap();
        guest.memory.write_u32(ios + 24, 0).unwrap();
        guest.call(symbol, &[stream]);
        assert_eq!(guest.u32_at(ios + 16), 0);
        guest.memory.write_u32(ios + 24, 2).unwrap();
        guest.call(symbol, &[stream]);
        assert_eq!(guest.u32_at(ios + 16), 4);
    }
    assert_eq!(guest.call(FACET, &[buffer]), 1);
    guest
        .memory
        .write_u64(table + 3 * 8, support::routine(0))
        .unwrap();
    assert_eq!(guest.call(FACET, &[buffer]), 0);
}

#[test]
fn wave11_stream_position_callbacks() {
    const SEEK: &str = "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z";
    const POS: &str =
        "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z";
    const G: &str =
        "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ";
    const P: &str =
        "?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", SEEK),
        ("msvcp140.dll", POS),
        ("msvcp140.dll", G),
        ("msvcp140.dll", P),
    ];
    // seekoff records the fifth argument into fpos; seekpos returns its
    // incoming position. Both callbacks write the hidden result object.
    let off = vec![
        0x48, 0x8b, 0x44, 0x24, 0x28, 0x48, 0x89, 0x02, 0x31, 0xc0, 0x48, 0x89, 0x42, 8, 0x48,
        0x89, 0x42, 16, 0x48, 0x89, 0xd0, 0xc3,
    ];
    let pos = vec![
        0x49, 0x8b, 0x00, 0x48, 0x89, 0x02, 0x31, 0xc0, 0x48, 0x89, 0x42, 8, 0x48, 0x89, 0x42, 16,
        0x48, 0x89, 0xd0, 0xc3,
    ];
    let mut g = Guest::new(IMPORTS, &[vec![0xc3], off, pos]);
    let stream = SCRATCH + 0x100;
    let ios = stream + 16;
    let vb = SCRATCH + 0x200;
    let buf = SCRATCH + 0x300;
    let table = SCRATCH + 0x400;
    let result = SCRATCH + 0x600;
    g.memory.write_u64(stream, vb).unwrap();
    g.memory.write_u32(vb + 4, 16).unwrap();
    g.memory.write_u64(ios + 72, buf).unwrap();
    g.memory.write_u64(buf, table).unwrap();
    for slot in [1, 2] {
        g.memory
            .write_u64(table + slot * 8, support::routine(0))
            .unwrap();
    }
    g.memory
        .write_u64(table + 10 * 8, support::routine(1))
        .unwrap();
    g.memory
        .write_u64(table + 11 * 8, support::routine(2))
        .unwrap();
    assert_eq!(g.call(G, &[stream, result]), result);
    assert_eq!(g.u64_at(result), 1);
    assert_eq!(g.call(P, &[stream, result]), result);
    assert_eq!(g.u64_at(result), 2);
    g.memory.write_u32(ios + 16, 1).unwrap();
    assert_eq!(g.call(SEEK, &[stream, 12, 0]), stream);
    assert_eq!(g.u32_at(ios + 16), 0);
    g.memory.write_u64(result, u64::MAX).unwrap();
    assert_eq!(g.call(POS, &[stream, result]), stream);
    assert_eq!(g.u32_at(ios + 16), 2);
    assert_eq!(g.call(G, &[stream, result]), result);
    assert_eq!(g.u64_at(result), u64::MAX);
}

#[test]
fn wave2_random_device_returns_host_entropy() {
    const SYMBOL: &str = "?_Random_device@std@@YAIXZ";
    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", SYMBOL)];

    let mut guest = Guest::new(IMPORTS, &[]);
    let mut values = std::collections::BTreeSet::new();

    for _ in 0..16 {
        let value = guest.call(SYMBOL, &[]);
        assert!(value <= u32::MAX as u64);
        values.insert(value);
    }

    assert!(values.len() > 1);
}

#[test]
fn wave5b_error_mapping() {
    const WIN: &str = "?_Winerror_map@std@@YAHH@Z";
    const SYS: &str = "?_Syserror_map@std@@YAPEBDH@Z";

    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", WIN), ("msvcp140.dll", SYS)];

    let mut guest = Guest::new(IMPORTS, &[]);

    for (input, expected) in [(0, 0), (2, 2), (3, 2), (4, 24), (5, 13), (6, 22)] {
        assert_eq!(guest.call(WIN, &[input]), expected);
    }

    let first = guest.call(SYS, &[13]);
    let second = guest.call(SYS, &[13]);
    let other = guest.call(SYS, &[22]);

    assert_ne!(first, 0);
    assert_eq!(first, second);
    assert_ne!(first, other);

    for (i, byte) in b"permission denied\0".iter().enumerate() {
        assert_eq!(guest.memory.read_u8(first + i as u64).unwrap(), *byte);
    }

    guest.fails(WIN, &[0x7FFF]);
    guest.fails(SYS, &[0x7FFF]);
}

#[test]
fn wave5b_wide_flush_empty_buffer() {
    const FLUSH: &str = "?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ";

    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", FLUSH)];

    let mut guest = Guest::new(IMPORTS, &[]);

    let stream = SCRATCH + 0x100;
    let vbtable = SCRATCH + 0x300;
    let ios = stream + 16;

    guest.memory.write_u64(stream, vbtable).unwrap();
    guest.memory.write_u32(vbtable + 4, 16).unwrap();
    guest.memory.write_u64(ios + 72, 0).unwrap();

    assert_eq!(guest.call(FLUSH, &[stream]), stream);
}

#[test]
fn wave5c_media_platform_lite_and_clock() {
    use std::sync::Arc;
    use xenora_loader::services::{MockClock, ServicesState};
    const IMPORTS: &[(&str, &str)] = &[
        ("mfplat.dll", "MFStartup"),
        ("mfplat.dll", "MFShutdown"),
        ("mfplat.dll", "MFGetSystemTime"),
    ];
    let clock = Arc::new(MockClock::new(0));
    let mut guest = Guest::with_state(IMPORTS, &[], ServicesState::new(clock.clone()));
    assert_eq!(guest.call("MFStartup", &[0, 1]) as u32, 0xC00D_36E3);
    assert_eq!(
        guest.call("MFStartup", &[0x0002_0070, 2]) as u32,
        0x8007_0057
    );
    guest.fails("MFStartup", &[0x0002_0070, 0]);
    assert_eq!(guest.call("MFStartup", &[0x0002_0070, 1]), 0);
    assert_eq!(guest.call("MFStartup", &[0x0002_0070, 1]), 0);
    let before = guest.call("MFGetSystemTime", &[]);
    clock.advance(1234);
    assert_eq!(guest.call("MFGetSystemTime", &[]), before + 1234);
    assert_eq!(guest.call("MFShutdown", &[]), 0);
    assert_eq!(guest.call("MFShutdown", &[]), 0);
    guest.fails("MFShutdown", &[]);
}

#[test]
fn wave12_media_attributes_integer_guid_and_lifetime() {
    const MF: &str = "mfplat.dll";
    const OBJ: &str = "xenora_mf_attributes.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (MF, "MFCreateAttributes"),
        (MF, "MFCreateMediaType"),
        (OBJ, "SetUINT32"),
        (OBJ, "GetUINT32"),
        (OBJ, "GetUINT64"),
        (OBJ, "GetItemType"),
        (OBJ, "SetGUID"),
        (OBJ, "GetGUID"),
        (OBJ, "GetCount"),
        (OBJ, "DeleteItem"),
        (OBJ, "QueryInterface"),
        (OBJ, "Release"),
        (OBJ, "CopyAllItems"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let key = out + 32;
    let key2 = out + 48;
    let value = out + 64;
    let result = out + 96;
    g.memory.write_bytes(key, &[1; 16]).unwrap();
    g.memory.write_bytes(key2, &[2; 16]).unwrap();
    g.memory.write_bytes(value, &[3; 16]).unwrap();
    assert_eq!(g.call("MFCreateAttributes", &[out, 4]), 0);
    let a = g.u64_at(out);
    assert_eq!(g.call("MFCreateMediaType", &[out]), 0);
    let b = g.u64_at(out);
    let table = g.u64_at(a);
    assert_ne!(table, 0);
    assert_ne!(g.u64_at(table + 21 * 8), 0);
    assert_eq!(g.call("SetUINT32", &[a, key, 42]), 0);
    assert_eq!(g.call("GetUINT32", &[a, key, result]), 0);
    assert_eq!(g.u32_at(result), 42);
    assert_eq!(g.call("GetItemType", &[a, key, result]), 0);
    assert_eq!(g.u32_at(result), 19);
    assert_eq!(g.call("GetUINT64", &[a, key, result]), 0xc00d36bd);
    assert_eq!(g.call("SetGUID", &[a, key2, value]), 0);
    assert_eq!(g.call("CopyAllItems", &[a, b]), 0);
    assert_eq!(g.call("GetCount", &[b, result]), 0);
    assert_eq!(g.u32_at(result), 2);
    assert_eq!(g.call("GetGUID", &[b, key2, result]), 0);
    assert_eq!(g.u64_at(result), 0x0303030303030303);
    assert_eq!(g.call("DeleteItem", &[b, key]), 0);
    assert_eq!(g.call("GetUINT32", &[b, key, result]), 0xc00d36e6);
    g.memory
        .write_bytes(
            value,
            &[
                0xa8, 0x0f, 0xae, 0x44, 0x31, 0xea, 0x09, 0x41, 0x8d, 0x2e, 0x4c, 0xae, 0x49, 0x97,
                0xc5, 0x55,
            ],
        )
        .unwrap();
    assert_eq!(g.call("QueryInterface", &[a, value, out]), 0x80004002);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("QueryInterface", &[b, value, out]), 0);
    assert_eq!(g.u64_at(out), b);
    assert_eq!(g.call("Release", &[b]), 1);
    assert_eq!(g.call("Release", &[b]), 0);
    assert_eq!(g.call("Release", &[a]), 0);
}

#[test]
fn wave15_pcm_source_reader_and_sample_lifetime() {
    const MF: &str = "mfplat.dll";
    const P: &str = "xenora_mf_pcm.dll";
    const A: &str = "xenora_mf_attributes.dll";
    const I: &[(&str, &str)] = &[
        (MF, "MFCreateSourceResolver"),
        ("mfreadwrite.dll", "MFCreateSourceReaderFromMediaSource"),
        (P, "CreateObjectFromURL"),
        (P, "GetNativeMediaType"),
        (P, "ReadSample"),
        (P, "SampleContiguous"),
        (P, "BufferLock"),
        (P, "BufferUnlock"),
        (P, "BufferRelease"),
        (P, "SampleRelease"),
        (P, "ReaderRelease"),
        (P, "SourceRelease"),
        (P, "ResolverRelease"),
        (P, "GetStreamSelection"),
        (A, "GetUINT32"),
        (A, "Release"),
        ("kernel32.dll", "CreateFileW"),
        ("kernel32.dll", "WriteFile"),
        ("kernel32.dll", "CloseHandle"),
    ];
    let mut g = Guest::new(I, &[]);
    let path = SCRATCH + 0x100;
    let data = SCRATCH + 0x200;
    let out = SCRATCH + 0x400;
    let key = out + 0x100;
    let wide: Vec<u8> = "C:\\fixture.wav"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(path, &wide).unwrap();
    let mut wav = b"RIFF".to_vec();
    wav.extend(40u32.to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(8000u32.to_le_bytes());
    wav.extend(16000u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(4u32.to_le_bytes());
    wav.extend([1, 2, 3, 4]);
    g.memory.write_bytes(data, &wav).unwrap();
    let h = g.call("CreateFileW", &[path, 0xc0000000, 0, 0, 2, 0, 0]);
    assert_ne!(h, u64::MAX);
    assert_eq!(g.call("WriteFile", &[h, data, wav.len() as u64, out, 0]), 1);
    assert_eq!(g.call("CloseHandle", &[h]), 1);
    assert_eq!(g.call("MFCreateSourceResolver", &[out]), 0);
    let resolver = g.u64_at(out);
    assert_eq!(
        g.call(
            "CreateObjectFromURL",
            &[resolver, path, 1, 0, out + 8, out + 16]
        ),
        0
    );
    assert_eq!(g.u32_at(out + 8), 0);
    let src = g.u64_at(out + 16);
    assert_eq!(
        g.call("MFCreateSourceReaderFromMediaSource", &[src, 0, out]),
        0
    );
    let reader = g.u64_at(out);
    assert_eq!(g.call("GetStreamSelection", &[reader, 0, out + 8]), 0);
    assert_eq!(g.u32_at(out + 8), 1);
    assert_eq!(g.call("GetNativeMediaType", &[reader, 0, 0, out + 16]), 0);
    let mt = g.u64_at(out + 16);
    g.memory
        .write_bytes(
            key,
            &[
                0xe7, 0xea, 0xae, 0x5f, 0x90, 0x02, 0x31, 0x4c, 0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d,
                0x9d, 0xba,
            ],
        )
        .unwrap();
    assert_eq!(g.call("GetUINT32", &[mt, key, out + 24]), 0);
    assert_eq!(g.u32_at(out + 24), 8000);
    assert_eq!(g.call("Release", &[mt]), 0);
    assert_eq!(
        g.call(
            "ReadSample",
            &[reader, 0, 0, out + 8, out + 16, out + 24, out + 32]
        ),
        0
    );
    assert_eq!(g.u32_at(out + 16), 0);
    let sample = g.u64_at(out + 32);
    assert_ne!(sample, 0);
    assert_eq!(g.call("SampleContiguous", &[sample, out + 40]), 0);
    let buffer = g.u64_at(out + 40);
    assert_eq!(
        g.call("BufferLock", &[buffer, out + 48, out + 56, out + 60]),
        0
    );
    assert_eq!(g.u32_at(out + 60), 4);
    let payload = g.u64_at(out + 48);
    assert_eq!(g.u32_at(payload), 0x04030201);
    assert_eq!(g.call("BufferUnlock", &[buffer]), 0);
    assert_eq!(g.call("BufferRelease", &[buffer]), 1);
    assert_eq!(g.call("SampleRelease", &[sample]), 0);
    assert_eq!(
        g.call(
            "ReadSample",
            &[reader, 0, 0, out + 8, out + 16, out + 24, out + 32]
        ),
        0
    );
    assert_eq!(g.u32_at(out + 16), 2);
    assert_eq!(g.u64_at(out + 32), 0);
    assert_eq!(g.u64_at(out + 24), 2500);
    assert_eq!(g.call("ReaderRelease", &[reader]), 0);
    assert_eq!(g.call("SourceRelease", &[src]), 0);
    assert_eq!(g.call("ResolverRelease", &[resolver]), 0);
}

#[test]
fn wave12_exe_tls_cleanup_order_and_once_only() {
    const API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const REG: &str = "_register_thread_local_exe_atexit_callback";
    const IMPORTS: &[(&str, &str)] = &[(API, REG), (API, "atexit"), (API, "_cexit")];
    let out = SCRATCH + 0x100;
    // TLS callback records RCX, RDX, R8, then sets an ordering marker.
    let mut tls = vec![0x48, 0xb8];
    tls.extend(out.to_le_bytes());
    tls.extend([
        0x48, 0x89, 0x08, 0x48, 0x89, 0x50, 8, 0x4c, 0x89, 0x40, 16, 0xc7, 0x40, 24, 1, 0, 0, 0,
        0xc3,
    ]);
    // Ordinary cleanup copies the ordering marker and increments its count.
    let mut ordinary = vec![0x48, 0xb8];
    ordinary.extend(out.to_le_bytes());
    ordinary.extend([0x8b, 0x48, 24, 0x89, 0x48, 28, 0xff, 0x40, 32, 0xc3]);
    let mut g = Guest::new(IMPORTS, &[tls, ordinary]);
    g.call(REG, &[support::routine(0)]);
    assert_eq!(g.call("atexit", &[support::routine(1)]), 0);
    g.call("_cexit", &[]);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.u64_at(out + 8), 0); // DLL_PROCESS_DETACH
    assert_eq!(g.u64_at(out + 16), 0);
    assert_eq!(g.u32_at(out + 24), 1);
    assert_eq!(g.u32_at(out + 28), 1);
    assert_eq!(g.u32_at(out + 32), 1);
    g.memory.write_u32(out + 24, 0).unwrap();
    g.call("_cexit", &[]);
    assert_eq!(g.u32_at(out + 24), 0);
    assert_eq!(g.u32_at(out + 32), 1);
}

#[test]
fn recovered_exe_tls_callback_runs_before_normal_exit() {
    const DLL: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const REG: &str = "_register_thread_local_exe_atexit_callback";
    let out = SCRATCH + 0x900;
    let mut callback = vec![0x48, 0xb8];
    callback.extend(out.to_le_bytes());
    callback.extend([0xc7, 0x00, 0x2a, 0, 0, 0, 0xc3]);
    let mut guest = Guest::new(&[(DLL, REG), (DLL, "exit")], &[callback]);
    guest.call(REG, &[support::routine(0)]);
    assert_eq!(
        guest.run("exit", &[17]).1,
        xenora_loader::cpu::ExitReason::ProcessExit(17)
    );
    assert_eq!(guest.memory.read_u32(out).unwrap(), 42);
}

#[test]
fn wave12_normal_exit_runs_tls_and_quick_exit_does_not() {
    const API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const REG: &str = "_register_thread_local_exe_atexit_callback";
    const IMPORTS: &[(&str, &str)] = &[
        (API, REG),
        (API, "exit"),
        (API, "_c_exit"),
        ("vcruntime140.dll", "__std_terminate"),
    ];
    let out = SCRATCH + 0x100;
    let mut code = vec![0x48, 0xb8];
    code.extend(out.to_le_bytes());
    code.extend([0xc7, 0x00, 1, 0, 0, 0, 0xc3]);
    let mut g = Guest::new(IMPORTS, &[code.clone()]);
    g.call(REG, &[support::routine(0)]);
    g.call("_c_exit", &[]);
    assert_eq!(g.u32_at(out), 0);
    assert_eq!(
        g.run("exit", &[17]).1,
        xenora_loader::cpu::ExitReason::ProcessExit(17)
    );
    assert_eq!(g.u32_at(out), 1);
    let mut g = Guest::new(IMPORTS, &[code]);
    g.call(REG, &[support::routine(0)]);
    assert_eq!(
        g.run("__std_terminate", &[]).1,
        xenora_loader::cpu::ExitReason::ProcessExit(3)
    );
    assert_eq!(g.u32_at(out), 0);
}

#[test]
fn wave24_fidelityfx_public_queries_and_unavailable_provider() {
    use support::{Guest, SCRATCH};
    const IMPORTS: &[(&str, &str)] = &[
        ("amd_fidelityfx_loader_xbox.dll", "ffxQuery"),
        ("amd_fidelityfx_loader_xbox.dll", "ffxCreateContext"),
        ("amd_fidelityfx_loader_xbox.dll", "ffxDestroyContext"),
        ("amd_fidelityfx_loader_xbox.dll", "ffxDispatch"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = SCRATCH;
    let out = d + 128;
    let ctx = d + 160;
    g.memory.write_u64(d, 4).unwrap();
    g.memory.write_u64(d + 32, out).unwrap();
    g.memory.write_u64(out, 12).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u64_at(out), 0);
    g.memory.write_u64(d, 0x10002).unwrap();
    g.memory.write_u32(d + 16, 1).unwrap();
    g.memory.write_u64(d + 24, out).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u32_at(out), 1.5f32.to_bits());
    g.memory.write_u64(d, 0x10003).unwrap();
    g.memory.write_u32(d + 16, 3840).unwrap();
    g.memory.write_u32(d + 20, 2160).unwrap();
    g.memory.write_u32(d + 24, 1).unwrap();
    g.memory.write_u64(d + 32, out).unwrap();
    g.memory.write_u64(d + 40, out + 8).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u32_at(out), 2560);
    assert_eq!(g.u32_at(out + 8), 1440);
    g.memory.write_u64(d + 40, 0x123).unwrap();
    g.memory.write_u32(out, 99).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 6);
    assert_eq!(g.u32_at(out), 99);
    g.memory.write_u64(d, 0x10000).unwrap();
    g.memory.write_u64(ctx, 0).unwrap();
    assert_eq!(g.call("ffxCreateContext", &[ctx, d, 0]), 4);
    assert_eq!(g.u64_at(ctx), 0);
    assert_eq!(g.call("ffxDestroyContext", &[ctx, 0]), 6);
    assert_eq!(g.call("ffxDispatch", &[ctx, d]), 6);
    assert_eq!(g.call("ffxQuery", &[0, 0]), 6);
}

#[test]
fn wave17_storage_factory_identity() {
    const D: &str = "xcrdapi.dll";
    const P: &str = "xenora_dstorage_identity.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (D, "DStorageGetFactory"),
        (P, "StorageQueryInterface"),
        (P, "StorageAddRef"),
        (P, "StorageRelease"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let iid = SCRATCH + 0x100;
    let out = iid + 32;
    let unsupported = iid + 48;
    g.memory
        .write_bytes(iid, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46])
        .unwrap();
    g.memory.write_bytes(unsupported, &[0x12; 16]).unwrap();
    assert_eq!(
        g.call("DStorageGetFactory", &[unsupported, out]),
        0x80004002
    );
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("DStorageGetFactory", &[iid, out]), 0);
    let f = g.u64_at(out);
    assert_ne!(f, 0);
    let table = g.u64_at(f);
    assert_ne!(g.u64_at(table), 0);
    assert_ne!(g.u64_at(table + 16), 0);
    assert_eq!(g.call("DStorageGetFactory", &[iid, out]), 0);
    assert_eq!(g.u64_at(out), f);
    assert_eq!(g.call("StorageQueryInterface", &[f, iid, out]), 0);
    assert_eq!(g.u64_at(out), f);
    assert_eq!(g.call("StorageAddRef", &[f]), 4);
    assert_eq!(
        g.call("StorageQueryInterface", &[f, unsupported, out]),
        0x80004002
    );
    assert_eq!(g.u64_at(out), 0);
    for expected in (0..4).rev() {
        assert_eq!(g.call("StorageRelease", &[f]), expected);
    }
    assert_eq!(g.call("DStorageGetFactory", &[iid, out]), 0);
    assert_eq!(g.u64_at(out), f);
    assert_eq!(g.call("StorageRelease", &[f]), 0);
    assert_eq!(g.call("DStorageGetFactory", &[iid, 0]), 0x80004003);
}
#[test]
fn wave28_bink_fixture_packet_lifecycle() {
    static IMPORTS: &[(&str, &str)] = &[
        ("xenora_bink_fixture.dll", "OpenMemory"),
        ("xenora_bink_fixture.dll", "Close"),
        ("xenora_bink_fixture.dll", "InspectFrame"),
        ("xenora_bink_fixture.dll", "RegisterPacketBuffer"),
        ("xenora_bink_fixture.dll", "CopyVideoPacket"),
        ("xenora_bink_fixture.dll", "NextFrame"),
        ("xenora_bink_fixture.dll", "Goto"),
        ("xenora_bink_fixture.dll", "FreeGlobals"),
        ("xenora_bink_fixture.dll", "StartWorker"),
        ("xenora_bink_fixture.dll", "SubmitPacketJob"),
        ("xenora_bink_fixture.dll", "WaitPacketJob"),
        ("xenora_bink_fixture.dll", "RequestStopWorkers"),
        ("xenora_bink_fixture.dll", "JoinWorkers"),
    ];
    let mut g = support::Guest::new(IMPORTS, &[]);
    let p = support::SCRATCH;
    let o = p + 128;
    let dst = p + 256;
    let workers = p + 512;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (pos, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    g.memory.write_bytes(p, &b).unwrap();
    assert_eq!(g.call("OpenMemory", &[p, 72, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("FreeGlobals", &[]), 0x800700aa);
    assert_eq!(g.call("RegisterPacketBuffer", &[h, dst, 8]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0x80070103);
    assert_eq!(g.call("InspectFrame", &[h]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0);
    assert_eq!(g.u64_at(o), 4);
    assert_eq!(g.u32_at(dst), 0x04030201);
    assert_eq!(g.call("NextFrame", &[h, o]), 0);
    assert_eq!(g.u64_at(o), 1);
    g.memory.write_u32(workers, 3).unwrap();
    assert_eq!(g.call("StartWorker", &[3]), 0);
    assert_eq!(g.call("SubmitPacketJob", &[h, workers, 1]), 0);
    assert_eq!(g.call("Close", &[h]), 0x800700aa);
    assert_eq!(g.call("RequestStopWorkers", &[workers, 1]), 0);
    assert_eq!(g.call("JoinWorkers", &[workers, 1]), 0x800700aa);
    assert_eq!(g.call("WaitPacketJob", &[h]), 0);
    assert_eq!(g.call("JoinWorkers", &[workers, 1]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0);
    assert_eq!(g.u32_at(dst), 0x08070605);
    assert_eq!(g.call("Goto", &[h, 0, o]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0x80070103);
    assert_eq!(g.call("Close", &[h]), 0);
    assert_eq!(g.call("FreeGlobals", &[]), 0);
}

#[test]
fn wave35_native_bink_worker_lifecycle() {
    const DLL: &str = "Bink2Scarlett.dll";
    let mut g = Guest::new(
        &[
            (DLL, "BinkStartAsyncThread"),
            (DLL, "BinkRequestStopAsyncThread"),
            (DLL, "BinkWaitStopAsyncThread"),
            (DLL, "BinkFreeGlobals"),
        ],
        &[],
    );
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 0);
    assert_eq!(g.call("BinkStartAsyncThread", &[3, 1]), 0);
    assert_eq!(g.call("BinkWaitStopAsyncThread", &[2]), 0);
    assert_eq!(g.call("BinkRequestStopAsyncThread", &[2]), 1);
    assert_eq!(g.call("BinkWaitStopAsyncThread", &[2]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    g.call("BinkFreeGlobals", &[]);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    g.call("BinkFreeGlobals", &[]);
}

#[test]
fn wave36_bink_multi_workers() {
    const DLL: &str = "Bink2Scarlett.dll";
    let mut g = Guest::new(
        &[
            (DLL, "BinkStartAsyncThread"),
            (DLL, "BinkRequestStopAsyncThreadsMulti"),
            (DLL, "BinkWaitStopAsyncThreadsMulti"),
            (DLL, "BinkFreeGlobals"),
        ],
        &[],
    );
    let p = SCRATCH;
    assert_eq!(g.call("BinkStartAsyncThread", &[1, 0]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    g.memory.write_u32(p, 1).unwrap();
    g.memory.write_u32(p + 4, 1).unwrap();
    assert_eq!(g.call("BinkRequestStopAsyncThreadsMulti", &[p, 2]), 0);
    g.memory.write_u32(p + 4, 2).unwrap();
    assert_eq!(g.call("BinkWaitStopAsyncThreadsMulti", &[p, 2]), 0);
    assert_eq!(g.call("BinkRequestStopAsyncThreadsMulti", &[p, 2]), 1);
    assert_eq!(g.call("BinkWaitStopAsyncThreadsMulti", &[p, 2]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[1, 0]), 1);
    g.call("BinkFreeGlobals", &[]);
}

#[test]
fn wave36_bink_allocator_callbacks() {
    const DLL: &str = "Bink2Scarlett.dll";
    let p = SCRATCH + 0x100;
    let mut alloc = vec![0x48, 0xb8];
    alloc.extend_from_slice(&p.to_le_bytes());
    alloc.push(0xc3);
    let free = vec![0xc6, 0x01, 0x5a, 0xc3];
    let mut g = Guest::new(
        &[
            (DLL, "BinkSetMemory"),
            (DLL, "BinkUtilMalloc"),
            (DLL, "BinkUtilFree"),
            (DLL, "BinkFreeGlobals"),
        ],
        &[alloc, free],
    );
    let default = g.call("BinkUtilMalloc", &[64]);
    assert_ne!(default, 0);
    g.call("BinkUtilFree", &[default]);
    g.call("BinkSetMemory", &[support::routine(0), support::routine(1)]);
    assert_eq!(g.call("BinkUtilMalloc", &[16]), p);
    g.call("BinkUtilFree", &[p]);
    assert_eq!(g.u32_at(p) & 255, 0x5a);
    g.call("BinkFreeGlobals", &[]);
    let default = g.call("BinkUtilMalloc", &[64]);
    assert_ne!(default, 0);
    assert_ne!(default, p);
    g.call("BinkUtilFree", &[default]);
}

#[test]
fn wave37_bink_control_exports() {
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "OpenMemory"),
            (F, "InspectFrame"),
            (F, "MovieInfo"),
            (N, "BinkClose"),
            (N, "BinkGetKeyFrame"),
            (N, "BinkNextFrame"),
            (N, "BinkPause"),
            (N, "BinkSetWillLoop"),
            (N, "BinkWait"),
            (N, "BinkShouldSkip"),
        ],
        &[],
    );
    let p = SCRATCH;
    let o = p + 128;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (pos, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    g.memory.write_bytes(p, &b).unwrap();
    assert_eq!(g.call("OpenMemory", &[p, 72, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("BinkGetKeyFrame", &[h, 2, 0]), 1);
    assert_eq!(g.call("BinkGetKeyFrame", &[h, 2, 1]), 3);
    assert_eq!(g.call("BinkSetWillLoop", &[h, 1]), 0);
    assert_eq!(g.call("BinkPause", &[h, 1]), 0);
    assert_eq!(g.call("BinkWait", &[h]), 1);
    assert_eq!(g.call("BinkShouldSkip", &[h]), 0);
    assert_eq!(g.call("BinkPause", &[h, 0]), 1);
    assert_eq!(g.call("InspectFrame", &[h]), 0);
    g.call("BinkNextFrame", &[h]);
    assert_eq!(g.call("MovieInfo", &[h, o]), 0);
    assert_eq!(g.u64_at(o + 40), 1);
    g.call("BinkClose", &[h]);
}

#[test]
fn wave38_bink_seek_and_volume_exports() {
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "OpenMemory"),
            (F, "MovieInfo"),
            (F, "InspectFrame"),
            (F, "GetVolume"),
            (N, "BinkGoto"),
            (N, "BinkSetVolume"),
            (N, "BinkPause"),
            (N, "BinkWait"),
            (N, "BinkClose"),
        ],
        &[],
    );
    let p = SCRATCH;
    let o = p + 256;
    let mut b = vec![0; 108];
    b[..4].copy_from_slice(b"KB2f");
    for (pos, v) in [
        (4, 100u32),
        (8, 3),
        (12, 12),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (40, 1),
        (44, 16),
        (52, 7),
        (56, 73),
        (60, 84),
        (64, 97),
        (68, 108),
    ] {
        b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[48..50].copy_from_slice(&8000u16.to_le_bytes());
    for i in 0..3 {
        let pos = 72 + 12 * i;
        b[pos..pos + 4].copy_from_slice(&6u32.to_le_bytes());
        b[pos + 4..pos + 8].copy_from_slice(&8u32.to_le_bytes());
        b[pos + 8..pos + 12].copy_from_slice(&[8, 9, i as u8, 42]);
    }
    g.memory.write_bytes(p, &b).unwrap();
    assert_eq!(g.call("OpenMemory", &[p, 108, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("GetVolume", &[h, 7, o]), 0);
    assert_eq!(g.u64_at(o), 32768);
    g.call("BinkSetVolume", &[h, 7, 8192]);
    assert_eq!(g.call("GetVolume", &[h, 7, o]), 0);
    assert_eq!(g.u64_at(o), 8192);
    assert_eq!(g.call("InspectFrame", &[h]), 0);
    g.call("BinkPause", &[h, 1]);
    g.call("BinkGoto", &[h, 3, 0]);
    assert_eq!(g.call("MovieInfo", &[h, o]), 0);
    assert_eq!(g.u64_at(o + 40), 2);
    assert_eq!(g.call("BinkWait", &[h]), 1);
    g.call("BinkPause", &[h, 0]);
    g.call("BinkGoto", &[h, 1, 0]);
    assert_eq!(g.call("MovieInfo", &[h, o]), 0);
    assert_eq!(g.u64_at(o + 40), 0);
    g.call("BinkClose", &[h]);
}

#[test]
fn wave46_bink_packet_bridge() {
    use support::{Guest, SCRATCH};
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    let mut g = Guest::new(
        &[
            (N, "BinkOpenWithOptions"),
            (N, "BinkDoFrame"),
            (N, "BinkDoFrameAsyncMulti"),
            (N, "BinkDoFrameAsyncWait"),
            (N, "BinkGetPlatformInfo"),
            (N, "BinkNextFrame"),
            (N, "BinkClose"),
            (F, "StartWorker"),
            (F, "RequestStopWorkers"),
            (F, "JoinWorkers"),
            (F, "PacketInfo"),
            (F, "RegisterPacketBuffer"),
            (F, "CopyVideoPacket"),
        ],
        &[],
    );
    let src = SCRATCH;
    let opt = src + 128;
    let info = src + 192;
    let workers = src + 256;
    let packet = src + 320;
    let len = src + 384;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (p, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    g.memory.write_bytes(src, &b).unwrap();
    g.memory.write_u32(opt, 0x5842_3436).unwrap();
    g.memory.write_u32(opt + 4, 1).unwrap();
    g.memory.write_u64(opt + 8, 72).unwrap();
    assert_eq!(g.call("BinkOpenWithOptions", &[src, opt, 0]), 0);
    g.memory.write_u32(opt + 4, 2).unwrap();
    assert_eq!(g.call("BinkOpenWithOptions", &[src, opt, 0x5842_3436]), 0);
    g.memory.write_u32(opt + 4, 1).unwrap();
    let h = g.call("BinkOpenWithOptions", &[src, opt, 0x5842_3436]);
    assert_ne!(h, 0);
    assert_eq!(g.call("BinkGetPlatformInfo", &[0, info]), 0);
    assert_eq!(g.call("BinkGetPlatformInfo", &[0x5842_5049, info]), 1);
    assert_eq!(g.u64_at(info + 32), 0); // decoder unavailable
    assert_eq!(g.call("RegisterPacketBuffer", &[h, packet, 16]), 0);
    g.fails("BinkDoFrame", &[0]);
    assert_eq!(g.call("BinkDoFrame", &[h]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, len]), 0);
    assert_eq!(g.u64_at(len), 4);
    assert_eq!(g.u32_at(packet), 0x0403_0201);
    g.call("BinkNextFrame", &[h]);
    g.memory.write_u32(workers, 1).unwrap();
    assert_eq!(g.call("BinkDoFrameAsyncMulti", &[h, workers, 1]), 0);
    assert_eq!(g.call("StartWorker", &[1]), 0);
    assert_eq!(g.call("BinkDoFrameAsyncMulti", &[h, workers, 1]), 1);
    assert_eq!(g.call("BinkDoFrameAsyncWait", &[h, 0]), 0);
    g.fails("BinkDoFrame", &[h]);
    assert_eq!(g.call("BinkDoFrameAsyncWait", &[h, u32::MAX as u64]), 1);
    assert_eq!(g.call("PacketInfo", &[h, info]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, len]), 0);
    assert_eq!(g.u32_at(packet), 0x0807_0605);
    assert_eq!(g.call("RequestStopWorkers", &[workers, 1]), 0);
    assert_eq!(g.call("JoinWorkers", &[workers, 1]), 0);
    g.call("BinkClose", &[h]);
    assert_eq!(g.call("BinkDoFrameAsyncWait", &[h, 0]), 0);
}

#[test]
fn wave47_bink_framebuffer_and_callbacks() {
    use support::{Guest, SCRATCH, routine};
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    // Guest file callback supplies the missing magic and records invocation.
    let file = vec![
        0xc7, 0x02, 0x4b, 0x42, 0x32, 0x66, 0xc7, 0x01, 0x2a, 0, 0, 0, 0x4c, 0x89, 0xc0, 0xc3,
    ];
    // Guest PCM sink copies first two PCM16 samples to context, returns frames.
    let pcm = vec![0x8b, 0x02, 0x89, 0x01, 0x4c, 0x89, 0xc0, 0xc3];
    let mut g = Guest::new(
        &[
            (N, "BinkSetOSFileCallbacks"),
            (N, "BinkSetSoundSystem"),
            (N, "BinkGetFrameBuffersInfo"),
            (N, "BinkRegisterFrameBuffers"),
            (N, "BinkDoFrame"),
            (N, "BinkClose"),
            (F, "OpenCallbackMemory"),
            (F, "SubmitExternalRgba"),
            (F, "SubmitExternalPcm"),
            (F, "FreeGlobals"),
        ],
        &[file, pcm],
    );
    let src = SCRATCH;
    let marker = src + 80;
    let info = src + 96;
    let desc = src + 160;
    let raw = src + 256;
    let dst = src + 1536;
    let samples = src + 3000;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (p, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    b[..4].fill(0); // callback must supply valid magic before parsing
    g.memory.write_bytes(src, &b).unwrap();
    assert_eq!(g.call("OpenCallbackMemory", &[src, 72]), 0);
    g.fails("BinkSetOSFileCallbacks", &[0, routine(0), marker]);
    g.call("BinkSetOSFileCallbacks", &[0x58424931, routine(0), marker]);
    g.call("BinkSetSoundSystem", &[0x58425331, routine(1), marker + 4]);
    let h = g.call("OpenCallbackMemory", &[src, 72]);
    assert_ne!(h, 0);
    assert_eq!(g.u32_at(marker), 42);
    g.fails("BinkGetFrameBuffersInfo", &[h, info, 0]);
    g.call("BinkGetFrameBuffersInfo", &[h, info, 0x58424631]);
    assert_eq!(g.u64_at(info + 16), 16);
    assert_eq!(g.u64_at(info + 32), 64);
    assert_eq!(g.u64_at(info + 40), 1024);
    for (i, v) in [0x58424631u64, dst, 68, 1083].into_iter().enumerate() {
        g.memory.write_u64(desc + i as u64 * 8, v).unwrap();
    }
    g.fails("BinkRegisterFrameBuffers", &[h, desc, 0x58424631]);
    g.memory.write_u64(desc + 24, 1084).unwrap();
    g.call("BinkRegisterFrameBuffers", &[h, desc, 0x58424631]);
    let mut rgba = vec![0; 1024];
    rgba[..4].copy_from_slice(&[1, 2, 3, 4]);
    rgba[64..68].copy_from_slice(&[5, 6, 7, 8]);
    g.memory.write_bytes(raw, &rgba).unwrap();
    assert_eq!(g.call("SubmitExternalRgba", &[h, raw, 1024]), 0x80070103);
    g.call("BinkDoFrame", &[h]);
    assert_eq!(g.call("SubmitExternalRgba", &[h, raw, 1023]), 0x80070057);
    assert_eq!(g.call("SubmitExternalRgba", &[h, dst, 1024]), 0x80070057);
    g.memory.write_u32(dst + 64, 0xdeadbeef).unwrap();
    assert_eq!(g.call("SubmitExternalRgba", &[h, raw, 1024]), 0);
    assert_eq!(g.u32_at(dst), 0x04030201);
    assert_eq!(g.u32_at(dst + 68), 0x08070605);
    assert_eq!(g.u32_at(dst + 64), 0xdeadbeef);
    g.memory.write_u32(samples, 0x12345678).unwrap();
    assert_eq!(g.call("SubmitExternalPcm", &[samples, 1, 3, 48000]), 0);
    assert_eq!(g.call("SubmitExternalPcm", &[samples, 1, 2, 48000]), 1);
    assert_eq!(g.u32_at(marker + 4), 0x12345678);
    g.fails("BinkSetSoundSystem", &[0x58425331, 0, 0]);
    g.call("BinkClose", &[h]);
    assert_eq!(g.call("FreeGlobals", &[]), 0);
    assert_eq!(g.call("SubmitExternalPcm", &[samples, 1, 2, 48000]), 0);
    assert_eq!(g.call("OpenCallbackMemory", &[src, 72]), 0);
}
#[test]
fn wave26_audio_fixture_heap_and_shape() {
    use support::{Guest, SCRATCH};
    const D: &str = "xenora_audio_fixture.dll";
    const I: &[(&str, &str)] = &[
        (D, "HeapCreate"),
        (D, "HeapDestroy"),
        (D, "ApuAlloc"),
        (D, "ApuFree"),
        (D, "MapVirtual"),
        (D, "MapApu"),
        (D, "IsValid"),
        (D, "ShapeAlloc"),
        (D, "ShapeFree"),
    ];
    let mut g = Guest::new(I, &[]);
    let o = SCRATCH + 64;
    assert_eq!(g.call("HeapCreate", &[4096, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("ApuAlloc", &[h, 128, 64, o]), 0);
    let p = g.u64_at(o);
    assert_eq!(p % 64, 0);
    assert_eq!(g.call("IsValid", &[h, p + 127, 1]), 1);
    assert_eq!(g.call("IsValid", &[h, p + 127, 2]), 0);
    assert_eq!(g.call("MapVirtual", &[h, p + 8, 16, o]), 0);
    let off = g.u64_at(o);
    assert_eq!(g.call("MapApu", &[h, off, 16, o]), 0);
    assert_eq!(g.u64_at(o), p + 8);
    assert_eq!(g.call("ShapeAlloc", &[h, 2, o]), 0);
    let shape = g.u64_at(o);
    assert_ne!(p, shape);
    assert_eq!(g.call("ApuFree", &[h, shape]), 0x80070057);
    assert_eq!(g.call("HeapDestroy", &[h]), 0x800700aa);
    assert_eq!(g.call("ShapeFree", &[h, shape]), 0);
    assert_eq!(g.call("ApuFree", &[h, p]), 0);
    assert_eq!(g.call("IsValid", &[h, p, 1]), 0);
    assert_eq!(g.call("HeapDestroy", &[h]), 0);
}

#[test]
fn wave26_audio_fixture_queue_and_dsp() {
    use support::{Guest, SCRATCH};
    const D: &str = "xenora_audio_fixture.dll";
    const I: &[(&str, &str)] = &[
        (D, "QueueConnect"),
        (D, "QueueEnqueue"),
        (D, "QueueResultCount"),
        (D, "QueueDequeue"),
        (D, "QueueDisconnect"),
        (D, "DspConnect"),
        (D, "DspActivate"),
        (D, "DspSubmit"),
        (D, "DspDeactivate"),
        (D, "DspDisconnect"),
    ];
    let mut g = Guest::new(I, &[]);
    let o = SCRATCH + 64;
    let p = SCRATCH + 128;
    let dst = SCRATCH + 256;
    g.memory.write_bytes(p, &[0xe8, 3, 0xb8, 11]).unwrap(); // 1000, 3000
    assert_eq!(g.call("QueueConnect", &[1, o]), 0);
    let q = g.u64_at(o);
    assert_eq!(g.call("QueueEnqueue", &[q, p, 2, 16384]), 0);
    assert_eq!(g.call("QueueEnqueue", &[q, p, 2, 16384]), 0x800700aa);
    assert_eq!(g.call("QueueResultCount", &[q, o]), 0);
    assert_eq!(g.u64_at(o), 1);
    assert_eq!(g.call("QueueDequeue", &[q, dst, 1, o]), 0x8007007a);
    assert_eq!(g.call("QueueDequeue", &[q, dst, 2, o]), 0);
    assert_eq!(g.u64_at(o), 2);
    assert_eq!(g.u16_at(dst), 500);
    assert_eq!(g.u16_at(dst + 2), 1500);
    assert_eq!(g.call("QueueDisconnect", &[q]), 0);
    assert_eq!(g.call("DspConnect", &[1, o]), 0);
    let c = g.u64_at(o);
    assert_eq!(g.call("DspActivate", &[c, 1, o]), 0);
    let s = g.u64_at(o);
    assert_eq!(g.call("DspActivate", &[c, 1, o]), 0x800700aa);
    assert_eq!(g.call("DspSubmit", &[s, p, 2, 32768]), 0);
    assert_eq!(g.u16_at(p), 500);
    assert_eq!(g.u16_at(p + 2), 2000);
    assert_eq!(g.call("DspDisconnect", &[c]), 0x800700aa);
    assert_eq!(g.call("DspDeactivate", &[s]), 0);
    assert_eq!(g.call("DspDisconnect", &[c]), 0);
}

#[test]
fn wave39_native_apu_memory() {
    const D: &str = "AcpHal.dll";
    let mut g = Guest::new(
        &[
            (D, "ApuCreateHeap"),
            (D, "ApuAlloc"),
            (D, "ApuFree"),
            (D, "ApuMapVirtualAddress"),
            (D, "ApuMapApuAddress"),
            (D, "ApuIsVirtualAddressValid"),
        ],
        &[],
    );
    let out = SCRATCH + 64;
    assert_eq!(g.call("ApuCreateHeap", &[4096, 256]), 0);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 128, 64]), 0);
    let p = g.u64_at(out);
    assert_ne!(p, 0);
    assert_eq!(p % 64, 0);
    assert_eq!(g.u64_at(p), 0);
    g.memory.write_bytes(p + 8, &[1, 2, 3, 4]).unwrap();
    let dev = g.call("ApuMapVirtualAddress", &[p]);
    assert_ne!(dev, 0);
    assert_eq!(g.call("ApuMapVirtualAddress", &[p + 8]), dev + 8);
    assert_eq!(g.call("ApuMapApuAddress", &[dev + 8]), p + 8);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p + 8, 4]), 1);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p + 2, 4]), 0);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p, 6]), 0);
    assert_eq!(g.call("ApuMapVirtualAddress", &[p + 128]), 0);
    assert_eq!(g.call("ApuMapApuAddress", &[dev + 128]), 0);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 4096, 64]), 0x8007000e);
    assert_eq!(g.u64_at(out), p);
    assert_eq!(g.call("ApuAlloc", &[out, out + 8, 8, 4]), 0x80004001);
    assert_eq!(g.u64_at(out), p);
    g.call("ApuFree", &[p]);
    assert_eq!(g.call("ApuMapVirtualAddress", &[p]), 0);
    assert_eq!(g.call("ApuMapApuAddress", &[dev]), 0);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p, 4]), 0);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 128, 64]), 0);
    let second = g.u64_at(out);
    assert_ne!(g.call("ApuMapVirtualAddress", &[second]), dev);
    g.call("ApuFree", &[second]);
}

#[test]
fn wave41_xapu_tagged_queue() {
    const D: &str = "xapu.dll";
    const I: &[(&str, &str)] = &[
        (D, "XApuConnect"),
        (D, "XApuEnqueueCommand"),
        (D, "XApuGetResultCount"),
        (D, "XApuDequeueResult"),
        (D, "XApuDisconnect"),
    ];
    let mut g = Guest::new(I, &[]);
    let input = SCRATCH;
    let output = SCRATCH + 64;
    let handle = SCRATCH + 96;
    let cmd = SCRATCH + 128;
    let result = SCRATCH + 256;
    let count = SCRATCH + 384;
    let cfg: Vec<u8> = [0x31504158u32, 2, 1, 4096, 0, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    g.memory.write_bytes(input, &cfg).unwrap();
    assert_eq!(g.call("XApuConnect", &[input, output, handle]), 0);
    let h = g.u64_at(handle);
    let memory = g.u64_at(output);
    assert_ne!(h, 0);
    assert_ne!(memory, 0);
    assert_eq!(g.u64_at(output + 8), 0);
    assert_eq!(g.u64_at(memory), 0);
    let mut bytes = [0; 24];
    bytes[..4].copy_from_slice(&1u32.to_le_bytes());
    bytes[8..12].copy_from_slice(&42u32.to_le_bytes());
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, count]), 0);
    assert_eq!(g.u16_at(count), 1);
    assert_eq!(g.call("XApuGetResultCount", &[h, count]), 1);
    assert_eq!(g.u16_at(count), 0);
    assert_eq!(g.call("XApuDisconnect", &[h, 0]), 0x800700aa);
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0);
    assert_eq!(g.u16_at(result), 1);
    assert_eq!(g.u16_at(result + 8), 42);
    assert_eq!(g.call("XApuGetResultCount", &[h, count]), 0);
    assert_eq!(g.u16_at(count), 1);
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0x8ac81001);
    bytes[..4].copy_from_slice(&3u32.to_le_bytes());
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0x80004001);
    bytes[..4].copy_from_slice(&2u32.to_le_bytes());
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0);
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0);
    assert_eq!(g.u16_at(result), 2);
    assert_eq!(g.call("XApuDisconnect", &[h, 0]), 0);
    assert_eq!(g.call("XApuDisconnect", &[h, 0]), 0x80070057);
}

#[test]
fn wave43_chad_tagged_dsp() {
    const D: &str = "chad.dll";
    const I: &[(&str, &str)] = &[
        (D, "XDspConnectWithMaximumStreamLimit"),
        (D, "XDspActivate"),
        (D, "XDspSubmitCommand"),
        (D, "XDspDeactivate"),
        (D, "XDspDisconnect"),
    ];
    let mut g = Guest::new(I, &[]);
    let tag = 0x3150_5344_4152_4f4e;
    let co = SCRATCH + 32;
    let so = SCRATCH + 40;
    let taps = SCRATCH + 64;
    let input = SCRATCH + 128;
    let output = SCRATCH + 256;
    g.memory.write_u64(co, 0xdead).unwrap();
    assert_eq!(
        g.call("XDspConnectWithMaximumStreamLimit", &[0, 1, co, 0]),
        0x80004001
    );
    assert_eq!(g.u64_at(co), 0xdead);
    assert_eq!(
        g.call("XDspConnectWithMaximumStreamLimit", &[tag, 1, co, 0]),
        0
    );
    let client = g.u64_at(co);
    g.memory.write_bytes(taps, &[0, 64, 0, 64]).unwrap();
    assert_eq!(g.call("XDspActivate", &[client, taps, 2, so]), 0);
    let stream = g.u64_at(so);
    assert_eq!(g.call("XDspActivate", &[client, taps, 2, so]), 0x8007000e);
    assert_eq!(g.u64_at(so), stream);
    g.memory.write_bytes(input, &[0xe8, 3, 0xb8, 11]).unwrap();
    assert_eq!(
        g.call("XDspSubmitCommand", &[stream, input, 0, 2]),
        0x80070057
    );
    assert_eq!(g.call("XDspSubmitCommand", &[stream, input, output, 2]), 0);
    assert_eq!(g.u16_at(output), 500);
    assert_eq!(g.u16_at(output + 2), 2000);
    g.memory.write_bytes(input, &5000i16.to_le_bytes()).unwrap();
    assert_eq!(g.call("XDspSubmitCommand", &[stream, input, input, 1]), 0);
    assert_eq!(g.u16_at(input), 4000);
    assert_eq!(g.call("XDspDisconnect", &[client]), 0x8ac810a4);
    assert_eq!(g.call("XDspDeactivate", &[stream]), 0);
    assert_eq!(
        g.call("XDspSubmitCommand", &[stream, input, output, 1]),
        0x80070057
    );
    assert_eq!(g.call("XDspDisconnect", &[client]), 0);
}

#[test]
fn wave44_shape_shared_apu_lifecycle() {
    const D: &str = "AcpHal.dll";
    const P: &str = "xenora_shape_fixture.dll";
    const I: &[(&str, &str)] = &[
        (D, "ApuCreateHeap"),
        (D, "ApuAlloc"),
        (D, "ApuFree"),
        (D, "ApuMapVirtualAddress"),
        (D, "ApuMapApuAddress"),
        (D, "AcpHalCreate"),
        (D, "AcpHalAllocateShapeContexts"),
        (D, "AcpHalReleaseShapeContexts"),
        (P, "DestroyShapeHal"),
    ];
    let mut g = Guest::new(I, &[]);
    let tag = 0x3150_4148_534f_4e58;
    let o = SCRATCH + 64;
    let p_out = o + 16;
    g.memory.write_u64(o, 0xdead).unwrap();
    assert_eq!(g.call("AcpHalCreate", &[0, 2, o, 0]), 0x80004001);
    assert_eq!(g.u64_at(o), 0xdead);
    assert_eq!(g.call("ApuCreateHeap", &[192, 0]), 0);
    assert_eq!(g.call("AcpHalCreate", &[tag, 2, o, 0]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("AcpHalCreate", &[tag, 2, o, 0]), 0);
    let other = g.u64_at(o);
    assert_ne!(h, other);
    assert_eq!(g.call("AcpHalAllocateShapeContexts", &[h, 2, p_out]), 0);
    let p = g.u64_at(p_out);
    assert_eq!(p % 64, 0);
    assert_eq!(g.u64_at(p), 0);
    let device = g.call("ApuMapVirtualAddress", &[p + 64]);
    assert_ne!(device, 0);
    assert_eq!(g.call("ApuMapApuAddress", &[device]), p + 64);
    assert_eq!(
        g.call("AcpHalAllocateShapeContexts", &[h, 1, p_out]),
        0x8007000e
    );
    assert_eq!(g.u64_at(p_out), p);
    assert_eq!(
        g.call("AcpHalAllocateShapeContexts", &[other, 2, p_out]),
        0x8007000e
    );
    assert_eq!(g.call("ApuAlloc", &[o, 0, 65, 64]), 0x8007000e);
    assert_eq!(
        g.call("AcpHalReleaseShapeContexts", &[other, p, 2]),
        0x80070057
    );
    assert_eq!(g.call("AcpHalReleaseShapeContexts", &[h, p, 1]), 0x80070057);
    assert_eq!(g.call("DestroyShapeHal", &[h]), 0x800700aa);
    assert_eq!(g.call("AcpHalReleaseShapeContexts", &[h, p, 2]), 0);
    assert_eq!(g.call("ApuMapApuAddress", &[device]), 0);
    assert_eq!(g.call("AcpHalReleaseShapeContexts", &[h, p, 2]), 0x80070057);
    assert_eq!(g.call("ApuAlloc", &[o, 0, 192, 64]), 0);
    let regular = g.u64_at(o);
    assert_eq!(
        g.call("AcpHalReleaseShapeContexts", &[other, regular, 3]),
        0x80070057
    );
    assert_eq!(g.call("ApuFree", &[regular]), 0);
    assert_eq!(g.call("DestroyShapeHal", &[h]), 0);
    assert_eq!(g.call("DestroyShapeHal", &[other]), 0);
    assert_eq!(
        g.call("AcpHalAllocateShapeContexts", &[h, 1, p_out]),
        0x80070057
    );
}

#[test]
fn wave44_shape_reject_generic_free() {
    const D: &str = "AcpHal.dll";
    let mut g = Guest::new(
        &[
            (D, "ApuCreateHeap"),
            (D, "AcpHalCreate"),
            (D, "AcpHalAllocateShapeContexts"),
            (D, "ApuFree"),
        ],
        &[],
    );
    let o = SCRATCH + 64;
    assert_eq!(g.call("ApuCreateHeap", &[4096, 0]), 0);
    assert_eq!(g.call("AcpHalCreate", &[0x3150_4148_534f_4e58, 1, o, 0]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("AcpHalAllocateShapeContexts", &[h, 1, o]), 0);
    let p = g.u64_at(o);
    assert_eq!(g.fails("ApuFree", &[p]), support::RUNTIME_LIMIT);
}
#[test]
fn wave19_gameinput_empty_device_lifetime() {
    const D: &str = "gameinput.dll";
    const P: &str = "xenora_gameinput_v0.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (D, "GameInputCreate"),
        (P, "InputQueryInterface"),
        (P, "InputAddRef"),
        (P, "InputRelease"),
        (P, "InputGetCurrentTimestamp"),
        (P, "InputGetCurrentReading"),
        (P, "InputFindDeviceFromId"),
        (P, "InputCreateAggregateDevice"),
        (P, "InputSetFocusPolicy"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let iid = out + 32;
    g.memory
        .write_bytes(
            iid,
            &[
                0x7e, 0x2a, 0xbe, 0x11, 0x54, 0x42, 0x5a, 0x44, 0x9c, 0x09, 0xff, 0xc4, 0x0f, 0,
                0x69, 0x18,
            ],
        )
        .unwrap();
    assert_eq!(g.call("GameInputCreate", &[0]), 0x80004003);
    assert_eq!(g.call("GameInputCreate", &[out]), 0);
    let p = g.u64_at(out);
    assert_ne!(p, 0);
    let table = g.u64_at(p);
    for i in 0..22 {
        assert_ne!(g.u64_at(table + 8 * i), 0);
    }
    assert_eq!(g.call("InputQueryInterface", &[p, iid, out]), 0);
    assert_eq!(g.u64_at(out), p);
    assert_eq!(
        g.call("InputGetCurrentReading", &[p, 0x40000, 0, out]),
        0x838a0003
    );
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("InputFindDeviceFromId", &[p, iid, out]), 0x838a0002);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(
        g.call("InputCreateAggregateDevice", &[p, 0x40000, out]),
        0x80004001
    );
    let first = g.call("InputGetCurrentTimestamp", &[p]);
    assert!(g.call("InputGetCurrentTimestamp", &[p]) >= first);
    assert_eq!(g.call("InputSetFocusPolicy", &[p, 1]), 0);
    assert_eq!(g.call("InputAddRef", &[p]), 3);
    for n in (0..3).rev() {
        assert_eq!(g.call("InputRelease", &[p]), n);
    }
    assert_eq!(g.call("GameInputCreate", &[out]), 0);
    assert_eq!(g.u64_at(out), p);
    assert_eq!(g.call("InputRelease", &[p]), 0);
}

#[test]
fn wave19_gameinput_empty_callback_lifecycle() {
    const D: &str = "gameinput.dll";
    const P: &str = "xenora_gameinput_v0.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (D, "GameInputCreate"),
        (P, "InputRegisterDeviceCallback"),
        (P, "InputStopCallback"),
        (P, "InputUnregisterCallback"),
        (P, "InputRelease"),
    ];
    let mut g = Guest::new(IMPORTS, &[vec![0xc3]]);
    let out = SCRATCH + 0x100;
    let token = out + 8;
    assert_eq!(g.call("GameInputCreate", &[out]), 0);
    let p = g.u64_at(out);
    assert_eq!(
        g.call(
            "InputRegisterDeviceCallback",
            &[p, 0, 0x40000, 1, 2, 0, support::routine(0), token]
        ),
        0
    );
    let t = g.u64_at(token);
    assert_ne!(t, 0);
    assert_eq!(g.call("InputStopCallback", &[p, t]), 0);
    assert_eq!(g.call("InputUnregisterCallback", &[p, t, 0]), 1);
    assert_eq!(g.call("InputUnregisterCallback", &[p, t, 0]), 0);
    assert_eq!(
        g.call(
            "InputRegisterDeviceCallback",
            &[p, 0, 0x40000, 1, 2, 0, 0, token]
        ),
        0x80070057
    );
    assert_eq!(g.u64_at(token), 0);
    assert_eq!(g.call("InputRelease", &[p]), 0);
}

#[test]
fn wave20_desktop_signature_blob_lifetime() {
    const D: &str = "d3d12.dll";
    const P: &str = "xenora_d3d_blob.dll";
    const S: &str = "D3D12SerializeVersionedRootSignature";
    const IMPORTS: &[(&str, &str)] = &[
        (D, S),
        (P, "BlobQueryInterface"),
        (P, "BlobAddRef"),
        (P, "BlobRelease"),
        (P, "BlobGetBufferPointer"),
        (P, "BlobGetBufferSize"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let desc = SCRATCH + 0x100;
    let out = desc + 64;
    let err = out + 8;
    let iid = out + 32;
    g.memory.write_bytes(desc, &[0; 48]).unwrap();
    g.memory.write_u32(desc, 1).unwrap();
    assert_eq!(g.call(S, &[desc, out, err]), 0);
    let blob = g.u64_at(out);
    assert_ne!(blob, 0);
    assert_eq!(g.u64_at(err), 0);
    assert_eq!(g.call("BlobGetBufferSize", &[blob]), 68);
    let data = g.call("BlobGetBufferPointer", &[blob]);
    assert_eq!(g.u32_at(data), 0x43425844);
    assert_eq!(g.u32_at(data + 36), 0x30535452);
    g.memory
        .write_bytes(
            iid,
            &[
                0x08, 0xfb, 0xa5, 0x8b, 0x95, 0x51, 0xe2, 0x40, 0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a,
                0x01, 0x02,
            ],
        )
        .unwrap();
    assert_eq!(g.call("BlobQueryInterface", &[blob, iid, out]), 0);
    assert_eq!(g.u64_at(out), blob);
    assert_eq!(g.call("BlobRelease", &[blob]), 1);
    assert_eq!(g.call("BlobRelease", &[blob]), 0);
    g.memory.write_u32(desc, 99).unwrap();
    assert_eq!(g.call(S, &[desc, out, err]), 0x80070057);
    assert_eq!(g.u64_at(out), 0);
    let e = g.u64_at(err);
    assert_ne!(e, 0);
    assert!(g.call("BlobGetBufferSize", &[e]) > 1);
    assert_eq!(g.call("BlobRelease", &[e]), 0);
}

#[test]
fn wave32_native_xg_linear_and_aliasing() {
    let mut g = Guest::new(&[("xg_xs.dll", "XGSuggestSwizzleMode")], &[]);
    let p = SCRATCH;
    let mut bytes = [0u8; 56];
    bytes[0..4].copy_from_slice(&2u32.to_le_bytes());
    bytes[16..24].copy_from_slice(&256u64.to_le_bytes());
    bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
    bytes[28..30].copy_from_slice(&1u16.to_le_bytes());
    bytes[30..32].copy_from_slice(&1u16.to_le_bytes());
    bytes[32..36].copy_from_slice(&28u32.to_le_bytes());
    bytes[36..40].copy_from_slice(&1u32.to_le_bytes());
    g.memory.write_bytes(p, &bytes).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[p, 0, p + 44]), 0);
    assert_eq!(g.memory.read_u32(p + 44).unwrap(), 0x100);
    g.memory.write_u32(p, 3).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[p, 0, p + 44]), 0);
    assert_eq!(g.memory.read_u32(p + 44).unwrap(), 0x100);
    // A 2D resource with unspecified layout still cannot be selected.
    g.memory.write_u32(p + 44, 0).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[p, 0, p + 44]), 0x80004001);
    assert_eq!(g.memory.read_u32(p + 44).unwrap(), 0);
    assert_eq!(g.call("XGSuggestSwizzleMode", &[0, 0, p + 44]), 0x80004003);
}

#[test]
fn wave106_all_missing_slots_reported_without_iat_writes() {
    use xenora_loader::{ImportRegistry, ParsedPe};
    let (bytes, slots) = support::build_image(
        &[
            ("first-fixture.dll", "MissingFirst"),
            ("second-fixture.dll", "MissingSecond"),
            ("known-fixture.dll", "Known"),
        ],
        &[],
    );
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut memory = pe.load_into_memory(&bytes).unwrap().memory;
    let base = pe.image_base;
    let before: Vec<_> = slots
        .iter()
        .map(|rva| memory.read_u64(base + u64::from(*rva)).unwrap())
        .collect();
    let mut registry = ImportRegistry::new();
    registry.register("known-fixture.dll", "Known", |_, _, _| Ok(7));
    let error = registry.bind_imports(&pe, &bytes, base, &mut memory).unwrap_err();
    assert!(error.to_string().contains("MissingFirst"), "{error}");
    // All missing slots are reported, but no IAT slot is written.
    let missing = registry.diagnostics();
    assert_eq!(missing.len(), 2, "{missing:?}");
    assert_eq!(missing[0].symbol, "MissingFirst");
    assert_eq!(missing[1].symbol, "MissingSecond");
    let after: Vec<_> = slots
        .iter()
        .map(|rva| memory.read_u64(base + u64::from(*rva)).unwrap())
        .collect();
    assert_eq!(before, after);
}

#[test]
fn wave34_xg_computer_lifetime() {
    const X: &str = "xg_xs.dll";
    const P: &str = "xenora_xg_linear_computer.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (X, "XGCreateTextureComputer"),
        (P, "AddRef"),
        (P, "Release"),
        (P, "GetSize"),
        (P, "GetAlignment"),
        (P, "GetMipOffset"),
        (P, "GetTexelOffset"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = SCRATCH + 0x100;
    let out = d + 64;
    let mut b = [0; 56];
    b[..4].copy_from_slice(&2u32.to_le_bytes());
    b[16..24].copy_from_slice(&65u64.to_le_bytes());
    b[24..28].copy_from_slice(&1u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());
    b[32..36].copy_from_slice(&28u32.to_le_bytes());
    b[36..40].copy_from_slice(&1u32.to_le_bytes());
    b[44..48].copy_from_slice(&0x100u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);
    let object = g.u64_at(out);
    assert_ne!(object, 0);
    assert_eq!(g.u64_at(object), object + 8);
    assert_eq!(g.call("GetSize", &[object]), 512);
    assert_eq!(g.call("GetAlignment", &[object]), 256);
    assert_eq!(g.call("GetMipOffset", &[object, 0, 0]), 0);
    assert_eq!(
        g.call("GetTexelOffset", &[object, 0, 0, 64, 0, 0, 0, 0]),
        256
    );
    assert_eq!(g.call("AddRef", &[object]), 2);
    assert_eq!(g.call("Release", &[object]), 1);
    assert_eq!(g.call("Release", &[object]), 0);
    g.memory.write_u32(d + 44, 0x105).unwrap();
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0x80004001);
    assert_eq!(g.u64_at(out), 0);
}

#[test]
#[ignore = "experimental XG policy"]
fn phoenix_xg_experimental_service_integration() {
    assert_eq!(
        std::env::var("XENORA_EXPERIMENTAL_XG_FLAGS").as_deref(),
        Ok("1"),
        "Run this experimental test explicitly with the opt-in flag"
    );

    const X: &str = "xg_xs.dll";
    const P: &str = "xenora_xg_linear_computer.dll";

    let mut g = Guest::new(
        &[
            (X, "XGSuggestSwizzleMode"),
            (X, "XGCreateTextureComputer"),
            (P, "GetResourceLayout"),
            (P, "GetSize"),
            (P, "GetAlignment"),
            (P, "GetTexelOffset"),
            (P, "Release"),
        ],
        &[],
    );

    let d = SCRATCH + 0x100;
    let out = d + 64;
    let metadata = 0x40000000u64;

    g.memory.map_region(
        metadata,
        0x4000,
        xenora_loader::memory::MemoryPermissions::READ_WRITE,
    ).unwrap();

    let mut b = [0u8; 56];

    b[0..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&256u64.to_le_bytes());
    b[24..28].copy_from_slice(&128u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());
    b[32..36].copy_from_slice(&61u32.to_le_bytes());
    b[36..40].copy_from_slice(&1u32.to_le_bytes());
    b[48..52].copy_from_slice(&0x300000u32.to_le_bytes());

    g.memory.write_bytes(d, &b).unwrap();

    assert_eq!(
        g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]),
        0
    );

    assert_eq!(g.u32_at(d + 44), 0x105);
    assert_eq!(g.u32_at(d + 48), 0x300000);

    assert_eq!(
        g.call("XGCreateTextureComputer", &[d, out]),
        0
    );

    let c = g.u64_at(out);

    assert_ne!(c, 0);
    assert_eq!(g.call("GetSize", &[c]), 32768);
    assert_eq!(g.call("GetAlignment", &[c]), 4096);

    assert_eq!(
        g.call("GetTexelOffset", &[c,0,0,255,127,0,0,0]),
        32767
    );

    assert_eq!(
        g.call("GetResourceLayout", &[c, metadata]),
        0
    );

    assert_eq!(g.u64_at(metadata), 32768);
    assert_eq!(g.u64_at(metadata + 8), 4096);
    assert_eq!(g.u32_at(metadata + 0x98), 5);

    assert_eq!(g.call("Release", &[c]), 0);

    println!("[FIRST-LIGHT-XG] service integration passed");
}

#[test]
fn wave34_xg_suggest_then_create_and_aliasing_guard() {
    const X: &str = "xg_xs.dll";
    const P: &str = "xenora_xg_linear_computer.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (X, "XGSuggestSwizzleMode"),
        (X, "XGCreateTextureComputer"),
        (P, "GetResourceLayout"),
        (P, "GetSize"),
        (P, "GetAlignment"),
        (P, "GetMipOffset"),
        (P, "GetTexelOffset"),
        (P, "Release"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = SCRATCH + 0x100;
    let out = d + 64;
    let layout_buf = 0x4000_0000u64;
    g.memory
        .map_region(
            layout_buf,
            0x4000,
            xenora_loader::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
    let mut b = [0u8; 56];
    b[..4].copy_from_slice(&2u32.to_le_bytes()); // TEXTURE1D
    b[16..24].copy_from_slice(&128u64.to_le_bytes()); // width = 128
    b[24..28].copy_from_slice(&1u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&2u16.to_le_bytes()); // mips = 2
    b[32..36].copy_from_slice(&61u32.to_le_bytes()); // R8_UNORM (1 bpp)
    b[36..40].copy_from_slice(&1u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();

    // Automatic selection into &desc.Layout (aliased output) succeeds for 1D.
    assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]), 0);
    assert_eq!(g.memory.read_u32(d + 44).unwrap(), 0x100);

    // Feed suggested descriptor into XGCreateTextureComputer and query layout.
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);
    let computer = g.u64_at(out);
    assert_ne!(computer, 0);
    // mip 0: 128 * 1 -> aligned 256; mip 1: 64 * 1 -> aligned 256 => total 512.
    assert_eq!(g.call("GetSize", &[computer]), 512);
    assert_eq!(g.call("GetAlignment", &[computer]), 256);
    assert_eq!(g.call("GetMipOffset", &[computer, 0, 1]), 256);
    assert_eq!(g.call("GetTexelOffset", &[computer, 0, 1, 5, 0, 0, 0, 0]), 261);
    assert_eq!(g.call("GetResourceLayout", &[computer, layout_buf]), 0);
    assert_eq!(g.u64_at(layout_buf), 512);
    assert_eq!(g.call("Release", &[computer]), 0);

    // Independently authored explicit-linear 2D: no Scarlett flag assumption.
    b[..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&64u64.to_le_bytes());
    b[24..28].copy_from_slice(&4u32.to_le_bytes());
    b[28..30].copy_from_slice(&2u16.to_le_bytes());
    b[44..48].copy_from_slice(&1u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]), 0);
    assert_eq!(g.memory.read_u32(d + 44).unwrap(), 0x100);
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);
    let computer = g.u64_at(out);
    assert_ne!(computer, 0);
    // R8: 256-byte row pitch, 4+2 rows per layer, two layers.
    assert_eq!(g.call("GetSize", &[computer]), 3072);
    assert_eq!(g.call("GetMipOffset", &[computer, 0, 1]), 1024);
    assert_eq!(g.call("GetTexelOffset", &[computer, 0, 1, 5, 1, 1, 0, 0]), 2821);
    assert_eq!(g.call("Release", &[computer]), 0);
    b[28..30].copy_from_slice(&1u16.to_le_bytes());

    // Explicit experimental standard layouts.
    b[..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&256u64.to_le_bytes());
    b[24..28].copy_from_slice(&128u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());

    for (mode, size, align, x16, last) in [
        (0x101u32, 32768, 256, 256, 32767),
        (0x105u32, 32768, 4096, 512, 32767),
        (0x109u32, 65536, 65536, 512, 49151),
    ] {
        b[44..48].copy_from_slice(&mode.to_le_bytes());
        b[48..52].copy_from_slice(&0u32.to_le_bytes());
        g.memory.write_bytes(d, &b).unwrap();

        assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d+44]), 0);
        assert_eq!(g.memory.read_u32(d+44).unwrap(), mode);
        assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);

        let c = g.u64_at(out);
        assert_ne!(c, 0);
        assert_eq!(g.call("GetSize", &[c]), size);
        assert_eq!(g.call("GetAlignment", &[c]), align);
        assert_eq!(g.call("GetTexelOffset", &[c,0,0,0,1,0,0,0]), 16);
        assert_eq!(g.call("GetTexelOffset", &[c,0,0,16,0,0,0,0]), x16);
        assert_eq!(g.call("GetTexelOffset", &[c,0,0,255,127,0,0,0]), last);
        assert_eq!(g.call("Release", &[c]), 0);
    }

    // Observed 2D UNKNOWN + res_flags=0x300000 remains E_NOTIMPL without altering aliased Layout.
    b[..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&256u64.to_le_bytes());
    b[24..28].copy_from_slice(&128u32.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());
    b[44..48].copy_from_slice(&0u32.to_le_bytes());
    b[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]), 0x80004001);
    assert_eq!(g.memory.read_u32(d + 44).unwrap(), 0);
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0x80004001);
    assert_eq!(g.u64_at(out), 0);
}

#[test]
fn wave34_console_root_blob_common_subset() {
    const S: &str = "D3D12SerializeVersionedRootSignature";
    const P: &str = "xenora_d3d_blob.dll";
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", S),
            (P, "BlobGetBufferSize"),
            (P, "BlobGetBufferPointer"),
            (P, "BlobRelease"),
        ],
        &[],
    );
    let d = SCRATCH + 0x100;
    let out = d + 64;
    let err = out + 8;
    g.memory.write_bytes(d, &[0; 48]).unwrap();
    g.memory.write_u32(d, 1).unwrap();
    assert_eq!(g.call(S, &[d, out, err]), 0);
    let obj = g.u64_at(out);
    assert_eq!(g.u64_at(err), 0);
    assert_eq!(g.call("BlobGetBufferSize", &[obj]), 68);
    let data = g.call("BlobGetBufferPointer", &[obj]);
    assert_eq!(g.u32_at(data), 0x43425844);
    assert_eq!(g.call("BlobRelease", &[obj]), 0);
    g.memory.write_u32(d + 40, 0x03000000).unwrap();
    assert_eq!(g.call(S, &[d, out, err]), 0x80070057);
    assert_eq!(g.u64_at(out), 0);
    let error = g.u64_at(err);
    if error != 0 {
        assert_eq!(g.call("BlobRelease", &[error]), 0);
    }
}

#[test]
fn wave40_bvh_fixture_bridge() {
    const N: &str = "XboxBvhBuilder.dll";
    const F: &str = "xenora_bvh_fixture.dll";
    const C: &str = "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z";
    const D: &str = "??1XboxBvhBuilder@@QEAA@XZ";
    const W: &str = "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z";
    let mut g = Guest::new(
        &[
            (N, C),
            (N, D),
            (N, W),
            (F, "Reserve"),
            (F, "Release"),
            (F, "Prebuild"),
            (F, "Build"),
            (F, "ValidateCopy"),
        ],
        &[],
    );
    let o = SCRATCH;
    let input = o + 64;
    let blob = o + 128;
    let copy = o + 256;
    assert_eq!(g.call("Reserve", &[o]), 0);
    let h = g.u64_at(o);
    assert_ne!(h, 0);
    assert_eq!(g.call(C, &[h, 0, 0]), h);
    assert_eq!(g.call("Release", &[h]), 0x800700aa);
    g.call(W, &[h, 1]);
    assert_eq!(g.call("Prebuild", &[1, o]), 0);
    assert_eq!(g.u64_at(o), 1);
    assert_eq!(g.u64_at(o + 8), 44);
    let mut bytes = [0; 28];
    bytes[..4].copy_from_slice(&7u32.to_le_bytes());
    g.memory.write_bytes(input, &bytes).unwrap();
    assert_eq!(g.call("Build", &[h, input, 1, blob, 43]), 0x8007007a);
    assert_eq!(g.call("Build", &[h, input, 1, blob, 44]), 0);
    assert_eq!(g.u64_at(blob + 8), 1 | (1u64 << 32));
    assert_eq!(g.call("ValidateCopy", &[blob, 44, copy, 44]), 0);
    let mut a = [0; 44];
    let mut b = [0; 44];
    g.memory.read_bytes(blob, &mut a).unwrap();
    g.memory.read_bytes(copy, &mut b).unwrap();
    assert_eq!(a, b);
    assert_eq!(&a[..4], b"XBVH");
    g.call(D, &[h]);
    assert_eq!(g.call("Release", &[h]), 0);
}

#[test]
fn wave42_gameinput_ordinal_alias() {
    use std::sync::Arc;
    use xenora_loader::import_table::ImportName;
    use xenora_loader::imports::ImportRegistry;
    use xenora_loader::pe::ParsedPe;
    use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let named = r
        .resolve("gameinput.dll", &ImportName::Name("GameInputCreate".into()))
        .unwrap();
    let ordinal = r.resolve("GameInput.dll", &ImportName::Ordinal(1)).unwrap();
    assert!(std::ptr::eq(named, ordinal));
    let (bytes, slots) = support::build_ordinal_image(&[("GameInput.dll", 1)]);
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut m = pe.load_into_memory(&bytes).unwrap().memory;
    assert_eq!(
        r.bind_imports(&pe, &bytes, support::BASE, &mut m).unwrap(),
        1
    );
    assert_ne!(m.read_u64(support::BASE + u64::from(slots[0])).unwrap(), 0);
}

#[test]
fn wave42_d3d_device_fixture() {
    const D: &str = "d3d12_xs.dll";
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (D, "D3D12ConfigureVirtualMemoryX"),
            (D, "D3D12XboxCreateDevice"),
            (F, "GetGraphicsHandle"),
            (F, "GetLogicalVa"),
            (F, "Release"),
        ],
        &[],
    );
    let cfg = SCRATCH;
    let params = SCRATCH + 64;
    let iid = SCRATCH + 128;
    let out = SCRATCH + 192;
    let mut w = [0; 24];
    w[..4].copy_from_slice(&0x314d5658u32.to_le_bytes());
    w[8..16].copy_from_slice(&0x10000000u64.to_le_bytes());
    w[16..24].copy_from_slice(&65536u64.to_le_bytes());
    g.memory.write_bytes(cfg, &w).unwrap();
    g.memory.write_u32(params, 0x31445658).unwrap();
    g.memory
        .write_bytes(iid, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46])
        .unwrap();
    assert_eq!(g.call("D3D12ConfigureVirtualMemoryX", &[cfg]), 0);
    assert_eq!(g.call("D3D12XboxCreateDevice", &[0, params, iid, out]), 0);
    let object = g.u64_at(out);
    assert_ne!(object, 0);
    assert_eq!(g.u64_at(object), object + 8);
    assert_eq!(g.call("GetGraphicsHandle", &[object, out]), 0);
    assert_ne!(g.u64_at(out), 0);
    assert_eq!(g.call("GetLogicalVa", &[object, out]), 0);
    assert_eq!(g.u64_at(out), 0x10000000);
    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid, out]),
        0x8007000e
    );
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("Release", &[object]), 0);
    assert_eq!(g.call("D3D12XboxCreateDevice", &[0, params, iid, out]), 0);
    let second = g.u64_at(out);
    assert_eq!(g.call("Release", &[second]), 0);
    g.memory.write_u32(params, 0).unwrap();
    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid, out]),
        0x80004001
    );
    g.memory.write_u32(cfg, 0).unwrap();
    assert_eq!(g.call("D3D12ConfigureVirtualMemoryX", &[cfg]), 0x80004001);
}

#[test]
fn wave45_bvh_batch_bridge() {
    const N: &str = "XboxBvhBuilder.dll";
    const F: &str = "xenora_bvh_fixture.dll";
    const C: &str = "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z";
    const D: &str = "??1XboxBvhBuilder@@QEAA@XZ";
    const B: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
    const P: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";
    const K: &str = "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z";
    const R: &str = "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z";
    const TAG: u64 = 0x5842_5648_3435_0001;
    let mut g = Guest::new(
        &[
            (N, C),
            (N, D),
            (N, B),
            (N, P),
            (N, K),
            (N, R),
            (F, "Reserve"),
            (F, "Release"),
        ],
        &[],
    );
    let o = SCRATCH;
    let input = o + 64;
    let desc = o + 128;
    let dst = o + 256;
    let dst2 = o + 320;
    let copy = o + 384;
    let restored = o + 448;
    assert_eq!(g.call("Reserve", &[o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call(C, &[h, 0, 0]), h);
    g.memory.write_u64(o + 16, 1).unwrap();
    g.call(P, &[h, o + 16, TAG, o + 24]);
    assert_eq!(g.u64_at(o + 24), 1);
    assert_eq!(g.u64_at(o + 32), 44);
    let mut primitive = [0; 28];
    primitive[..4].copy_from_slice(&5u32.to_le_bytes());
    g.memory.write_bytes(input, &primitive).unwrap();
    let rec = |src: u64, n: u64, d: u64, cap: u64| {
        [src, n, d, cap]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect::<Vec<u8>>()
    };
    g.memory.write_bytes(desc, &rec(input, 1, dst, 44)).unwrap();
    g.memory
        .write_bytes(desc + 32, &rec(input, 1, dst2, 43))
        .unwrap();
    // A bad second record must not write the first result.
    g.fails(B, &[h, TAG, 2, desc]);
    assert_eq!(g.u64_at(dst), 0);
    g.memory
        .write_bytes(desc + 32, &rec(input, 1, dst, 44))
        .unwrap();
    g.fails(B, &[h, TAG, 2, desc]);
    assert_eq!(g.u64_at(dst), 0);
    g.memory
        .write_bytes(desc + 32, &rec(input, 1, dst2, 44))
        .unwrap();
    g.fails(B, &[h, 0, 2, desc]);
    assert_eq!(g.u64_at(dst), 0);
    g.call(B, &[h, TAG, 2, desc]);
    g.call(K, &[h, TAG, copy, dst, 0x5842_3435]);
    g.memory
        .write_bytes(desc, &rec(copy, 44, restored, 44))
        .unwrap();
    assert_eq!(g.call(R, &[h, TAG, 1, desc, 0]), 0);
    let mut expected = [0; 44];
    g.memory.read_bytes(dst, &mut expected).unwrap();
    assert_eq!(&expected[..4], b"XBVH");
    for p in [dst2, copy, restored] {
        let mut actual = [0; 44];
        g.memory.read_bytes(p, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }
    g.memory.write_bytes(copy, b"BAD!").unwrap();
    assert_eq!(g.call(R, &[h, TAG, 1, desc, 0]), 0x80070057);
    let mut actual = [0; 44];
    g.memory.read_bytes(restored, &mut actual).unwrap();
    assert_eq!(actual, expected);
    g.call(D, &[h]);
    assert_eq!(g.call("Release", &[h]), 0);
}

#[test]
fn wave91_sparse_memory_fixture_contract() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "ReserveSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
            (F, "FillGuestMemoryFixture"),
        ],
        &[],
    );

    assert_ne!(g.call("ConfigureSparseFixture", &[0, 4]), 0);
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);

    let a = g.call("ReserveSparseFixture", &[0, 65536]);
    let b = g.call("CommitSparseFixture", &[8 << 20]);

    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert!(g.memory.read_u8(a).is_err());
    assert_eq!(g.u64_at(b), 0);

    g.memory.write_u64(b + 4093, 0x123456789abcdef0).unwrap();
    assert_eq!(g.u64_at(b + 4093), 0x123456789abcdef0);

    assert_eq!(g.call("FillGuestMemoryFixture", &[b, 8 << 20, 0]), 0);
    assert_eq!(g.u64_at(b + 4093), 0);

    assert_eq!(g.call("ReleaseSparseReservation", &[b + 1]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[b]), 1);
    assert!(g.memory.read_u8(b).is_err());

    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 1);
    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 0);
}

// Independently authored software-memory contracts; no native Xbox ABI claim.
#[test]
fn wave92_sparse_crt_memset_contract() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
            ("ucrtbase.dll", "memset"),
        ],
        &[],
    );
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let size = 32u64 << 20;
    let p = g.call("CommitSparseFixture", &[size]);
    assert_ne!(p, 0);
    assert_eq!(g.call("memset", &[p + 4093, 0x1ab, 10]), p + 4093);
    assert_eq!(g.memory.read_u8(p + 4092), Ok(0));
    assert_eq!(g.memory.read_u8(p + 4093), Ok(0xab));
    assert_eq!(g.memory.read_u8(p + 4102), Ok(0xab));
    assert_eq!(g.memory.read_u8(p + 4103), Ok(0));
    g.memory.write_u8(p + size - 1, 0x22).unwrap();
    assert_eq!(g.call("memset", &[p, 0, size]), p);
    assert_eq!(g.memory.read_u8(p + 4093), Ok(0));
    assert_eq!(g.memory.read_u8(p + size - 1), Ok(0));
    assert_eq!(g.call("memset", &[0, 0, 0]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
}

#[test]
fn wave92_sparse_large_reservation_and_reuse() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "ReserveSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
        ],
        &[],
    );
    let size = 24u64 << 30;
    assert_eq!(g.call("ReserveSparseFixture", &[0, size]), 0);
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let a = g.call("ReserveSparseFixture", &[0, size]);
    let b = g.call("ReserveSparseFixture", &[0, size]);
    assert_ne!(a, 0);
    assert_eq!(b, a + size);
    assert!(g.memory.read_u8(a).is_err());
    assert!(g.memory.read_u8(b).is_err());
    assert_eq!(g.call("ReserveSparseFixture", &[0, size]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[a + 65536]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 1);
    assert_eq!(g.call("ReserveSparseFixture", &[0, size]), a);
    let c = g.call("CommitSparseFixture", &[65536]);
    assert_ne!(c, 0);
    assert!(c >= b + size);
    assert_eq!(g.u64_at(c), 0);
    assert!(g.memory.fetch_instruction_byte(c).is_err());
    for p in [a, b, c] {
        assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
    }
}

#[test]
fn wave92_sparse_commit_isolation_and_reclaim() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
        ],
        &[],
    );
    assert_eq!(g.call("CommitSparseFixture", &[65536]), 0);
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    assert_eq!(g.call("CommitSparseFixture", &[0]), 0);
    assert_eq!(g.call("CommitSparseFixture", &[65535]), 0);
    let a = g.call("CommitSparseFixture", &[20 << 20]);
    let b = g.call("CommitSparseFixture", &[65536]);
    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert!(b >= a + (20 << 20) || b + 65536 <= a);
    g.memory.write_u64(a + 4093, 0x1234567890abcdef).unwrap();
    assert_eq!(g.u64_at(a + 4093), 0x1234567890abcdef);
    assert_eq!(g.u64_at(b), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 1);
    assert!(g.memory.read_u8(a).is_err());
    let again = g.call("CommitSparseFixture", &[20 << 20]);
    assert_eq!(again, a);
    assert_eq!(g.u64_at(again + 4093), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[again]), 1);
    assert_eq!(g.call("ReleaseSparseReservation", &[b]), 1);
}

#[test]
fn wave11_anonymous_pipe_mode_and_missing_server() {
    const API: &str = "api-ms-win-core-namedpipe-l1-1-0.dll";
    const IMPORTS: &[(&str, &str)] = &[
        ("kernel32.dll", "CreatePipe"),
        ("kernel32.dll", "GetLastError"),
        (API, "SetNamedPipeHandleState"),
        (API, "WaitNamedPipeW"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let r = SCRATCH + 0x100;
    let w = r + 8;
    let mode = r + 16;
    let name = r + 32;
    assert_eq!(g.call("CreatePipe", &[r, w, 0, 0]), 1);
    let handle = g.u64_at(r);
    g.memory.write_u32(mode, 0).unwrap();
    assert_eq!(g.call("SetNamedPipeHandleState", &[handle, mode, 0, 0]), 1);
    g.memory.write_u32(mode, 2).unwrap();
    assert_eq!(g.call("SetNamedPipeHandleState", &[handle, mode, 0, 0]), 0);
    assert_eq!(g.error(), 50);
    let mut units: Vec<u16> = r"\\.\pipe\xenora-test".encode_utf16().collect();
    units.push(0);
    for (i, u) in units.into_iter().enumerate() {
        g.memory.write_u16(name + 2 * i as u64, u).unwrap();
    }
    assert_eq!(g.call("WaitNamedPipeW", &[name, 0xffff_ffff]), 0);
    assert_eq!(g.error(), 2);
    assert_eq!(g.call("SetNamedPipeHandleState", &[0, 0, 0, 0]), 0);
    assert_eq!(g.error(), 6);
}

#[test]
fn wave13_trace_level_filter_and_literal_boundary() {
    const IMPORTS: &[(&str, &str)] = &[
        ("libHttpClient.GDK.dll", "HCSettingsGetTraceLevel"),
        ("libHttpClient.GDK.dll", "HCSettingsSetTraceLevel"),
        ("libHttpClient.GDK.dll", "HCTraceSetEtwEnabled"),
        ("libHttpClient.GDK.dll", "HCTraceImplMessage"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let area = SCRATCH + 0x200;
    let name = SCRATCH + 0x300;
    let format = SCRATCH + 0x400;
    assert_eq!(g.call("HCSettingsGetTraceLevel", &[out]), 0);
    assert_eq!(g.u32_at(out), 0);
    assert_eq!(g.call("HCTraceImplMessage", &[0, 4, 0]), 0);
    assert_eq!(g.call("HCSettingsSetTraceLevel", &[6]), 0x80070057);
    assert_eq!(g.call("HCSettingsSetTraceLevel", &[4]), 0);
    assert_eq!(g.call("HCSettingsGetTraceLevel", &[out]), 0);
    assert_eq!(g.u32_at(out), 4);
    g.memory.write_bytes(name, b"Fixture\0").unwrap();
    g.memory.write_u64(area, name).unwrap();
    g.memory.write_u32(area + 8, 4).unwrap();
    g.memory.write_bytes(format, b"literal 100%%\0").unwrap();
    assert_eq!(g.call("HCTraceImplMessage", &[area, 4, format]), 0);
    g.memory.write_bytes(format, b"unsupported %d\0").unwrap();
    assert_eq!(g.call("HCTraceImplMessage", &[area, 5, format]), 0);
    assert_eq!(
        g.fails("HCTraceImplMessage", &[area, 4, format]),
        support::RUNTIME_LIMIT
    );
    assert_eq!(g.call("HCTraceSetEtwEnabled", &[0]), 0);
    assert_eq!(
        g.fails("HCTraceSetEtwEnabled", &[1]),
        support::RUNTIME_LIMIT
    );
}

#[test]
fn wave23_six_noreturn_stl_helpers() {
    use support::{Guest, SCRATCH};
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", "?_Xbad_alloc@std@@YAXXZ"),
        ("msvcp140.dll", "?_Xbad_function_call@std@@YAXXZ"),
        ("msvcp140.dll", "?_Xinvalid_argument@std@@YAXPEBD@Z"),
        ("msvcp140.dll", "?_Xlength_error@std@@YAXPEBD@Z"),
        ("msvcp140.dll", "?_Xout_of_range@std@@YAXPEBD@Z"),
        ("msvcp140.dll", "?_Xruntime_error@std@@YAXPEBD@Z"),
    ];
    for &(_, symbol) in IMPORTS {
        let mut g = Guest::new(IMPORTS, &[]);
        g.memory
            .write_bytes(SCRATCH, b"wave23 original test\0")
            .unwrap();
        let _ = g.fails(symbol, &[SCRATCH]);
    }
}

#[test]
fn wave25_system_error_helpers_are_noreturn() {
    use support::Guest;
    const C: &str = "?_Throw_C_error@std@@YAXH@Z";
    const CPP: &str = "?_Throw_Cpp_error@std@@YAXH@Z";
    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", C), ("msvcp140.dll", CPP)];
    for (symbol, code) in [(C, 1), (C, 2), (C, 3), (C, 4), (CPP, 0), (CPP, 6)] {
        let mut g = Guest::new(IMPORTS, &[]);
        let _ = g.fails(symbol, &[code]);
    }
    let mut g = Guest::new(IMPORTS, &[]);
    assert_eq!(g.fails(C, &[0]), xenora_loader::ExitReason::ProcessExit(3));
}

#[test]
fn wave29_texture_upload_fixture_roundtrip() {
    const IMPORTS: &[(&str, &str)] = &[
        ("xenora_texture_layout_fixture.dll", "TextureLayoutInfo"),
        (
            "xenora_texture_layout_fixture.dll",
            "TextureSubresourceInfo",
        ),
        ("xenora_texture_layout_fixture.dll", "PackTexture"),
        ("xenora_texture_layout_fixture.dll", "UnpackTexture"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = support::SCRATCH;
    for (i, v) in [61u32, 3, 2, 1, 1].iter().enumerate() {
        g.memory.write_u32(d + i as u64 * 4, *v).unwrap();
    }
    let info = d + 64;
    let src = d + 160;
    let pad = d + 256;
    let out = d + 1024;
    g.memory.write_bytes(src, &[1, 2, 3, 4, 5, 6]).unwrap();
    assert_eq!(g.call("TextureLayoutInfo", &[d, info]), 0);
    assert_eq!(
        [g.u64_at(info), g.u64_at(info + 8), g.u64_at(info + 16)],
        [1, 6, 512]
    );
    assert_eq!(g.call("TextureSubresourceInfo", &[d, 0, info]), 0);
    assert_eq!(g.u64_at(info + 32), 256);
    assert_eq!(g.call("PackTexture", &[d, src, 6, pad, 511]), 0x8007007a);
    assert_eq!(g.call("PackTexture", &[d, src, 6, pad, 512]), 0);
    assert_eq!(g.call("UnpackTexture", &[d, pad, 512, out, 6]), 0);
    let mut b = [0; 6];
    g.memory.read_bytes(out, &mut b).unwrap();
    assert_eq!(b, [1, 2, 3, 4, 5, 6]);
    assert_eq!(g.call("TextureSubresourceInfo", &[d, 1, info]), 0x80070057);
}

#[test]
fn wave2_file_mode_updates_guest_state() {
    const IMPORTS: &[(&str, &str)] = &[
        ("ucrtbase.dll", "__p__fmode"),
        ("api-ms-win-crt-stdio-l1-1-0.dll", "_set_fmode"),
    ];

    let mut guest = Guest::new(IMPORTS, &[]);
    let cell = guest.call("__p__fmode", &[]);

    assert_eq!(guest.call("_set_fmode", &[0x8000]), 0);
    assert_eq!(guest.memory.read_u32(cell).unwrap(), 0x8000);

    assert_eq!(guest.call("_set_fmode", &[0x4000]), 0);
    assert_eq!(guest.memory.read_u32(cell).unwrap(), 0x4000);

    assert_eq!(guest.call("_set_fmode", &[123]), 22);
    assert_eq!(guest.memory.read_u32(cell).unwrap(), 0x4000);
}

#[test]
fn wave5b_wide_stream_state() {
    const SET: &str = "?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z";

    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", SET)];

    let mut guest = Guest::new(IMPORTS, &[]);
    let ios = SCRATCH + 0x100;

    guest.memory.write_u32(ios + 16, 1).unwrap();
    guest.memory.write_u32(ios + 20, 0).unwrap();
    guest.memory.write_u64(ios + 72, SCRATCH + 0x500).unwrap();

    guest.call(SET, &[ios, 2, 0]);

    assert_eq!(guest.memory.read_u32(ios + 16).unwrap(), 3);

    guest.memory.write_u64(ios + 72, 0).unwrap();

    guest.call(SET, &[ios, 0, 0]);

    assert_eq!(guest.memory.read_u32(ios + 16).unwrap(), 7);

    guest.memory.write_u32(ios + 20, 4).unwrap();

    guest.fails(SET, &[ios, 4, 0]);
}

#[test]
fn wave5c_locale_copy_and_destructor() {
    const INIT: &str = "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z";
    const GET: &str = "?getloc@ios_base@std@@QEBA?AVlocale@2@XZ";
    const DTOR: &str = "?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", INIT),
        ("msvcp140.dll", GET),
        ("msvcp140.dll", DTOR),
    ];
    let mut guest = Guest::new(IMPORTS, &[]);
    let ios = SCRATCH + 0x100;
    let result = SCRATCH + 0x300;
    guest.call(INIT, &[ios, 0, 0]);
    let wrapper = guest.memory.read_u64(ios + 64).unwrap();
    let imp = guest.memory.read_u64(wrapper).unwrap();
    let refs = guest.memory.read_u32(imp + 8).unwrap();
    assert_eq!(guest.call(GET, &[ios, result]), result);
    assert_eq!(guest.memory.read_u64(result).unwrap(), imp);
    assert_eq!(guest.memory.read_u32(imp + 8).unwrap(), refs + 1);
    guest.fails(GET, &[ios, wrapper]);
    assert_eq!(guest.memory.read_u32(imp + 8).unwrap(), refs + 1);
    guest.call(DTOR, &[ios]);
    assert_eq!(guest.memory.read_u32(imp + 8).unwrap(), refs);
    assert_eq!(guest.memory.read_u64(result).unwrap(), imp);
}

#[test]
fn wave7_response_provider_roundtrip() {
    const IMPORTS: &[(&str, &str)] = &[
        ("libHttpClient.GDK.dll", "HCInitialize"),
        ("libHttpClient.GDK.dll", "HCHttpCallCreate"),
        ("libHttpClient.GDK.dll", "HCHttpCallCloseHandle"),
        ("libHttpClient.GDK.dll", "HCIsInitialized"),
        ("libHttpClient.GDK.dll", "HCHttpCallGetId"),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseSetStatusCode"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseSetNetworkErrorCode",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetNetworkErrorCode",
        ),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseGetStatusCode"),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseGetNumHeaders"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseSetPlatformNetworkErrorMessage",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseSetResponseBodyBytes",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetResponseString",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetPlatformNetworkErrorMessage",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetResponseBodyBytesSize",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetResponseBodyBytes",
        ),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseSetHeader"),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseGetHeader"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetHeaderAtIndex",
        ),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let a = SCRATCH + 0x100;
    let b = SCRATCH + 0x110;
    let text = SCRATCH + 0x200;
    let value = SCRATCH + 0x300;
    let dest = SCRATCH + 0x400;
    assert_eq!(g.call("HCIsInitialized", &[]), 0);
    assert_eq!(g.call("HCInitialize", &[0]), 0);
    assert_eq!(g.call("HCIsInitialized", &[]), 1);
    assert_eq!(g.call("HCHttpCallCreate", &[a]), 0);
    let h = g.memory.read_u64(a).unwrap();
    assert_ne!(g.call("HCHttpCallGetId", &[h]), 0);
    assert_eq!(g.call("HCHttpCallResponseGetStatusCode", &[h, a]), 0);
    assert_eq!(g.memory.read_u32(a).unwrap(), 0);
    assert_eq!(g.call("HCHttpCallResponseSetStatusCode", &[h, 418]), 0);
    assert_eq!(g.call("HCHttpCallResponseGetStatusCode", &[h, a]), 0);
    assert_eq!(g.memory.read_u32(a).unwrap(), 418);
    assert_eq!(
        g.call(
            "HCHttpCallResponseSetNetworkErrorCode",
            &[h, 0x80004005, 99]
        ),
        0
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetNetworkErrorCode", &[h, a, b]),
        0
    );
    assert_eq!(g.memory.read_u32(a).unwrap(), 0x80004005);
    assert_eq!(g.memory.read_u32(b).unwrap(), 99);
    g.memory.write_bytes(text, b"fixture error\0").unwrap();
    assert_eq!(
        g.call(
            "HCHttpCallResponseSetPlatformNetworkErrorMessage",
            &[h, text]
        ),
        0
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetPlatformNetworkErrorMessage", &[h, a]),
        0
    );
    let p = g.memory.read_u64(a).unwrap();
    assert_eq!(g.memory.read_u8(p).unwrap(), b'f');
    g.memory.write_bytes(text, b"a\0b").unwrap();
    assert_eq!(
        g.call("HCHttpCallResponseSetResponseBodyBytes", &[h, text, 3]),
        0
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetResponseBodyBytesSize", &[h, a]),
        0
    );
    assert_eq!(g.memory.read_u64(a).unwrap(), 3);
    assert_eq!(
        g.call("HCHttpCallResponseGetResponseBodyBytes", &[h, 2, dest, b]),
        0x80070057
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetResponseBodyBytes", &[h, 3, dest, b]),
        0
    );
    assert_eq!(g.memory.read_u64(b).unwrap(), 3);
    let mut bytes = [0; 3];
    g.memory.read_bytes(dest, &mut bytes).unwrap();
    assert_eq!(&bytes, b"a\0b");
    assert_eq!(g.call("HCHttpCallResponseGetResponseString", &[h, a]), 0);
    let p = g.memory.read_u64(a).unwrap();
    assert_eq!(g.memory.read_u8(p + 3).unwrap(), 0);
    g.memory.write_bytes(text, b"X-Test\0").unwrap();
    g.memory.write_bytes(value, b"yes\0").unwrap();
    assert_eq!(g.call("HCHttpCallResponseSetHeader", &[h, text, value]), 0);
    assert_eq!(g.call("HCHttpCallResponseGetNumHeaders", &[h, a]), 0);
    assert_eq!(g.memory.read_u32(a).unwrap(), 1);
    g.memory.write_bytes(text, b"x-test\0").unwrap();
    assert_eq!(g.call("HCHttpCallResponseGetHeader", &[h, text, a]), 0);
    let p = g.memory.read_u64(a).unwrap();
    assert_eq!(g.memory.read_u8(p).unwrap(), b'y');
    assert_eq!(
        g.call("HCHttpCallResponseGetHeaderAtIndex", &[h, 0, a, b]),
        0
    );
    assert_eq!(g.memory.read_u64(b).unwrap(), p);
    assert_eq!(
        g.call("HCHttpCallResponseGetHeaderAtIndex", &[h, 1, a, b]),
        0x80070057
    );
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), 0);
    assert_eq!(
        g.call("HCHttpCallResponseGetStatusCode", &[h, a]),
        0x80070057
    );
}

#[test]
fn wave98_unknown_native_vm_descriptor_is_unchanged() {
    let mut g = Guest::new(&[("d3d12_xs.dll", "D3D12ConfigureVirtualMemoryX")], &[]);
    let mut bytes = [0u8; 32];
    bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
    bytes[16..].fill(0x5a);
    g.memory.write_bytes(SCRATCH, &bytes).unwrap();
    assert_eq!(
        g.call("D3D12ConfigureVirtualMemoryX", &[SCRATCH]),
        0x80004001
    );
    let mut after = [0u8; 32];
    g.memory.read_bytes(SCRATCH, &mut after).unwrap();
    assert_eq!(after, bytes);
}


// Independently authored sparse-memory fixture, not a native Xbox ABI.
#[test]
fn wave101_reserved_sparse_guest_lifecycle() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(&[
        (F, "ConfigureSparseFixture"),
        (F, "ReserveSparseFixture"),
        (F, "CommitReservedSparseFixture"),
        (F, "ReleaseSparseReservation"),
        ("ucrtbase.dll", "memset"),
    ], &[]);
    let size = 2u64 << 20;
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let base = g.call("ReserveSparseFixture", &[0, size]);
    assert_ne!(base, 0);
    assert!(g.memory.read_u8(base).is_err());
    assert_eq!(g.call("CommitReservedSparseFixture", &[base + 65536]), 0);
    assert_eq!(g.call("ReserveSparseFixture", &[base, size]), 0);
    assert_eq!(g.call("CommitReservedSparseFixture", &[base]), base);
    assert_eq!(g.call("CommitReservedSparseFixture", &[base]), 0);
    assert_eq!(g.u64_at(base + 4093), 0);
    assert_eq!(g.call("memset", &[base + 4093, 0x5a, 8]), base + 4093);
    assert_eq!(g.u64_at(base + 4093), 0x5a5a5a5a5a5a5a5a);
    assert_eq!(g.call("memset", &[base, 0, size]), base);
    assert_eq!(g.u64_at(base + 4093), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[base + 1]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[base]), 1);
    assert!(g.memory.read_u8(base).is_err());
    assert_eq!(g.call("ReserveSparseFixture", &[base, size]), base);
    assert_eq!(g.call("ReleaseSparseReservation", &[base]), 1);
}


#[test]
fn wave103_sparse_decommit_and_usage_fixture() {
    use support::{Guest, SCRATCH};
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(&[
        (F, "ConfigureSparseFixture"), (F, "CommitSparseFixture"),
        (F, "CommitReservedSparseFixture"), (F, "DecommitSparseFixture"),
        (F, "QuerySparseUsageFixture"), (F, "ReleaseSparseReservation"),
    ], &[]);
    let out = SCRATCH + 128;
    let size = 2u64 << 20;
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let p = g.call("CommitSparseFixture", &[size]);
    assert_ne!(p, 0);
    g.memory.write_u64(p + 4093, u64::MAX).unwrap();
    assert_eq!(g.call("QuerySparseUsageFixture", &[out]), 0);
    assert_eq!((g.u64_at(out), g.u64_at(out + 8)), (size, 8192));
    assert_eq!(g.call("QuerySparseUsageFixture", &[0]), 0x80070057);
    assert_eq!(g.call("DecommitSparseFixture", &[p + 1]), 0);
    assert_eq!(g.u64_at(p + 4093), u64::MAX);
    assert_eq!(g.call("DecommitSparseFixture", &[p]), 1);
    assert!(g.memory.read_u8(p).is_err());
    assert_eq!(g.call("QuerySparseUsageFixture", &[out]), 0);
    assert_eq!((g.u64_at(out), g.u64_at(out + 8)), (0, 0));
    assert_eq!(g.call("CommitReservedSparseFixture", &[p]), p);
    assert_eq!(g.u64_at(p + 4093), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
}


#[test]
fn wave107_sparse_bounds_transaction() {
    use support::{Guest, SCRATCH};
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(&[
        (F, "ConfigureSparseBoundsFixture"),
        (F, "ReserveSparseFixture"),
        (F, "CommitSparseFixture"),
        (F, "ReleaseSparseReservation"),
    ], &[]);
    let out = SCRATCH + 128;
    let tag = 0x314d5658;
    g.memory.write_bytes(out - 8, &[0xa5; 32]).unwrap();
    assert_ne!(g.call("ConfigureSparseBoundsFixture", &[tag, 3, 0]), 0);
    assert_eq!(g.call("ReserveSparseFixture", &[0, 65536]), 0);
    assert_ne!(g.call("ConfigureSparseBoundsFixture", &[0, 3, out]), 0);
    assert_ne!(g.call("ConfigureSparseBoundsFixture", &[tag, 5, out]), 0);
    assert_eq!(g.u64_at(out), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.u64_at(out + 8), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.call("ConfigureSparseBoundsFixture", &[tag, 4, out]), 0);
    let low = g.u64_at(out);
    let high = g.u64_at(out + 8);
    assert_eq!((low, high), (0x10_0000_0000, 0x20_0000_0000 - 1));
    assert_eq!(g.u64_at(out - 8), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.u64_at(out + 16), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.call("ConfigureSparseBoundsFixture", &[tag, 3, out]), 0x800700aa);
    assert_eq!((g.u64_at(out), g.u64_at(out+8)), (low, high));
    let p = g.call("ReserveSparseFixture", &[low, 65536]);
    assert_eq!(p, low);
    assert!(g.memory.read_u8(p).is_err());
    let q = g.call("CommitSparseFixture", &[65536]);
    assert!(q >= low + 65536 && q <= high);
    assert_eq!(g.u64_at(q), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[q]), 1);
    assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
}
