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

