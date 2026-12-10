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

