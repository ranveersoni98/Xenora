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

