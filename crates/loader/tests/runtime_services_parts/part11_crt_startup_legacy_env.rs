/// `_set_new_mode` (new.h) and `_configthreadlocale` (locale.h), from their
/// Microsoft Learn pages: each returns the setting before the call, and -1 for
/// an argument outside its documented set, with `errno` set to `EINVAL`.
#[test]
fn crt_startup_modes_return_the_previous_setting() {
    let mut guest = Guest::new();
    let result = |value: u64| value & 0xFFFF_FFFF;
    // malloc does not call the new handler by default, so the first mode is 0.
    assert_eq!(result(guest.call("_set_new_mode", &[1])), 0);
    assert_eq!(result(guest.call("_set_new_mode", &[1])), 1);
    assert_eq!(result(guest.call("_set_new_mode", &[JUNK])), 1);
    assert_eq!(result(guest.call("_set_new_mode", &[JUNK | 1])), 0);
    guest.set_errno(0);
    for invalid in [2, 3, MINUS_ONE, 0x8000_0000] {
        assert_eq!(result(guest.call("_set_new_mode", &[invalid])), MINUS_ONE);
        assert_eq!(guest.errno(), EINVAL, "{invalid:#x}");
        guest.set_errno(0);
    }
    // A refused mode changes nothing, and a valid call leaves errno alone.
    assert_eq!(result(guest.call("_set_new_mode", &[0])), 1);
    assert_eq!(guest.errno(), 0);

    // _ENABLE_PER_THREAD_LOCALE is 1, _DISABLE_PER_THREAD_LOCALE is 2, and 0
    // only asks. A program starts with the global locale.
    let locale =
        |guest: &mut Guest, request: u64| result(guest.call("_configthreadlocale", &[request]));
    assert_eq!(locale(&mut guest, 0), 2);
    assert_eq!(locale(&mut guest, 0), 2);
    assert_eq!(locale(&mut guest, 1), 2);
    assert_eq!(locale(&mut guest, 0), 1);
    assert_eq!(locale(&mut guest, JUNK | 2), 1);
    assert_eq!(locale(&mut guest, JUNK), 2);
    assert_eq!(locale(&mut guest, 1), 2);
    assert_eq!(guest.errno(), 0);
    for invalid in [3, 4, MINUS_ONE, 0x8000_0001] {
        assert_eq!(locale(&mut guest, invalid), MINUS_ONE, "{invalid:#x}");
        assert_eq!(guest.errno(), EINVAL, "{invalid:#x}");
        guest.set_errno(0);
    }
    // A refused request changes nothing, and a valid one leaves errno alone.
    assert_eq!(locale(&mut guest, 0), 1);
    assert_eq!(guest.errno(), 0);
    // The two settings are separate.
    assert_eq!(result(guest.call("_set_new_mode", &[0])), 0);
}

/// `_set_invalid_parameter_handler` (stdlib.h), `SetUnhandledExceptionFilter`
/// (errhandlingapi.h) and `signal` (signal.h), from their Microsoft Learn
/// pages: each returns the handler it replaces. The first two start with none,
/// which is a null pointer; a signal starts at `SIG_DFL`, which is zero.
/// `signal` returns `SIG_ERR`, which is -1 as a pointer, and sets `errno` to
/// `EINVAL` for a signal that is not one of the six its page lists.
#[test]
fn crt_startup_handlers_return_the_previous_handler() {
    let mut guest = Guest::new();
    const A: u64 = 0x1_4000_1230;
    const B: u64 = 0x7FFF_FFFF_FFFF_FFF0;
    for symbol in [
        "_set_invalid_parameter_handler",
        "SetUnhandledExceptionFilter",
    ] {
        assert_eq!(guest.call(symbol, &[A]), 0, "{symbol}");
        assert_eq!(guest.call(symbol, &[B]), A, "{symbol}");
        assert_eq!(guest.call(symbol, &[0]), B, "{symbol}");
        assert_eq!(guest.call(symbol, &[0]), 0, "{symbol}");
    }
    // One does not see the other's handler.
    assert_eq!(guest.call("_set_invalid_parameter_handler", &[A]), 0);
    assert_eq!(guest.call("SetUnhandledExceptionFilter", &[B]), 0);
    assert_eq!(guest.call("_set_invalid_parameter_handler", &[0]), A);
    assert_eq!(guest.call("SetUnhandledExceptionFilter", &[0]), B);

    // SIGINT 2, SIGILL 4, SIGFPE 8, SIGSEGV 11, SIGTERM 15, SIGABRT 22.
    const SIGNALS: [u64; 6] = [2, 4, 8, 11, 15, 22];
    guest.set_errno(0);
    for signal in SIGNALS {
        assert_eq!(guest.call("signal", &[signal, A + signal]), 0, "{signal}");
    }
    // Each signal has its own handler, and the number is an int.
    for signal in SIGNALS {
        assert_eq!(
            guest.call("signal", &[JUNK | signal, B]),
            A + signal,
            "{signal}"
        );
    }
    // SIG_DFL is 0 and SIG_IGN is 1; either is stored like a function.
    assert_eq!(guest.call("signal", &[2, 1]), B);
    assert_eq!(guest.call("signal", &[2, 0]), 1);
    assert_eq!(guest.call("signal", &[2, A]), 0);
    assert_eq!(guest.errno(), 0);
    for unlisted in [
        0,
        1,
        3,
        5,
        7,
        9,
        10,
        12,
        14,
        16,
        23,
        64,
        MINUS_ONE,
        0x8000_0002,
    ] {
        assert_eq!(
            guest.call("signal", &[unlisted, B]),
            u64::MAX,
            "{unlisted:#x}"
        );
        assert_eq!(guest.errno(), EINVAL, "{unlisted:#x}");
        guest.set_errno(0);
    }
    // A refused call changed no handler.
    assert_eq!(guest.call("signal", &[2, 0]), A);
    for signal in &SIGNALS[1..] {
        assert_eq!(guest.call("signal", &[*signal, 0]), B, "{signal}");
    }
}

/// `__p__fmode` and `__p__commode`, from their Microsoft Learn pages: each
/// returns a pointer to a global `int`, `_fmode` and `_commode`. The `_fmode`
/// page gives its default as `_O_TEXT`, which fcntl.h defines as 0x4000. No
/// page gives `_commode` an initial value; zero, "no commit", is Xenora's.
#[test]
fn crt_file_mode_variables_are_guest_memory() {
    let mut guest = Guest::new();
    let fmode = guest.call("__p__fmode", &[]);
    let commode = guest.call("__p__commode", &[]);
    assert_ne!(fmode, 0);
    assert_ne!(commode, 0);
    // Two ints that do not overlap.
    assert!(fmode.abs_diff(commode) >= 4);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x4000);
    assert_eq!(guest.memory.read_u32(commode).unwrap(), 0);
    // The program assigns through the pointers: _O_BINARY is 0x8000 and
    // _IOCOMMIT is 0x4000.
    guest.memory.write_u32(fmode, 0x8000).unwrap();
    assert_eq!(guest.memory.read_u32(commode).unwrap(), 0);
    guest.memory.write_u32(commode, 0x4000).unwrap();
    // The variables stay where they are and keep what was stored.
    assert_eq!(guest.call("__p__fmode", &[]), fmode);
    assert_eq!(guest.call("__p__commode", &[]), commode);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x8000);
    assert_eq!(guest.memory.read_u32(commode).unwrap(), 0x4000);

    // The order of the first calls does not matter.
    let mut other = Guest::new();
    let commode = other.call("__p__commode", &[]);
    assert_eq!(other.memory.read_u32(commode).unwrap(), 0);
    let fmode = other.call("__p__fmode", &[]);
    assert_eq!(other.memory.read_u32(fmode).unwrap(), 0x4000);
    assert!(fmode.abs_diff(commode) >= 4);
}

/// `_set_fmode` (Microsoft Learn) writes the same process `_fmode` cell that
/// `__p__fmode` exposes. The page accepts `_O_TEXT`, `_O_BINARY` and
/// `_O_WTEXT`; success returns zero, and an unsupported value returns `EINVAL`
/// with `errno` set after leaving the cell untouched. The high halves of the
/// Win64 argument registers are not part of the `int`.
#[test]
fn set_fmode_updates_the_guest_file_mode_cell() {
    let mut guest = Guest::new();
    let fmode = guest.call("__p__fmode", &[]);
    let commode = guest.call("__p__commode", &[]);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x4000);
    assert_eq!(guest.errno(), 0);

    assert_eq!(guest.call("_set_fmode", &[0x8000 | JUNK_HIGH]), 0);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x8000);
    assert_eq!(guest.memory.read_u32(commode).unwrap(), 0);
    assert_eq!(guest.errno(), 0);

    assert_eq!(guest.call("_set_fmode", &[0x4000]), 0);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x4000);

    assert_eq!(guest.call("_set_fmode", &[0x1_0000]), 0);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x1_0000);

    guest.set_errno(0);
    let before = guest.memory.read_u32(fmode).unwrap();
    assert_eq!(guest.call("_set_fmode", &[0x1234 | JUNK_HIGH]), 22);
    assert_eq!(guest.errno(), 22);
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), before);
    assert_eq!(guest.memory.read_u32(commode).unwrap(), 0);

    let (registry, _) = standard(0);
    let canonical = registry
        .resolve("ucrtbase.dll", &named("_set_fmode"))
        .unwrap();
    let api_set = registry
        .resolve("api-ms-win-crt-stdio-l1-1-0.dll", &named("_set_fmode"))
        .unwrap();
    assert!(std::ptr::eq(api_set, canonical));
    assert_eq!(canonical.status, ServiceStatus::Partial);
}

/// `_set_app_type` and `__setusermatherr` (corecrt_startup.h) return nothing.
/// What they were given is visible to the host only.
#[test]
fn crt_app_type_and_math_error_handler_are_recorded() {
    let mut guest = Guest::new();
    assert_eq!(guest.state.crt_app_type(), 0); // _crt_unknown_app
    assert_eq!(guest.state.crt_user_math_error(), 0);
    guest.call("_set_app_type", &[JUNK | 1]); // _crt_console_app
    assert_eq!(guest.state.crt_app_type(), 1);
    assert_eq!(guest.state.crt_user_math_error(), 0);
    guest.call("__setusermatherr", &[0x1_4000_2340]);
    assert_eq!(guest.state.crt_user_math_error(), 0x1_4000_2340);
    assert_eq!(guest.state.crt_app_type(), 1);
    guest.call("_set_app_type", &[2]); // _crt_gui_app
    guest.call("__setusermatherr", &[0]);
    assert_eq!(guest.state.crt_app_type(), 2);
    assert_eq!(guest.state.crt_user_math_error(), 0);
    // Neither touched errno or the last error.
    assert_eq!(guest.errno(), 0);
    assert_eq!(guest.last_error(), 0);
}

#[test]
fn legacy_startup_records_the_app_type() {
    let mut guest = Guest::new();
    assert_eq!(guest.state.crt_app_type(), 0);
    guest.call("__set_app_type", &[JUNK | 1]);
    assert_eq!(guest.state.crt_app_type(), 1);
    // The legacy entry and the modern one record in the same place.
    guest.call("_set_app_type", &[2]);
    assert_eq!(guest.state.crt_app_type(), 2);
    assert_eq!(guest.errno(), 0);
}

#[test]
fn legacy_startup_builds_the_main_arguments() {
    let mut guest = Guest::new();
    let supplied = ["gate-a2.exe", "one", "two words"];
    guest.state.set_program_arguments(&supplied).unwrap();
    // Null output pointers are refused with EINVAL.
    for args in [
        [0, SCRATCH, SCRATCH + 16, 0, 0],
        [SCRATCH, 0, SCRATCH + 16, 0, 0],
        [SCRATCH, SCRATCH + 16, 0, 0, 0],
    ] {
        guest.memory.write_u64(SCRATCH, 0xDEAD).unwrap();
        assert_eq!(
            guest.call("__getmainargs", &args) & 0xFFFF_FFFF,
            u64::from(u32::MAX)
        );
        assert_eq!(guest.memory.read_u64(SCRATCH).unwrap(), 0xDEAD, "untouched");
        assert_eq!(guest.errno(), 22);
    }
    guest.memory.write_u64(SCRATCH, 0).unwrap();
    guest.memory.write_u64(SCRATCH + 8, 0).unwrap();
    guest.memory.write_u64(SCRATCH + 16, 0).unwrap();
    assert_eq!(
        guest.call(
            "__getmainargs",
            &[SCRATCH, SCRATCH + 8, SCRATCH + 16, 0, 0xBAD]
        ) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(guest.memory.read_u32(SCRATCH).unwrap(), 3);
    let table = guest.memory.read_u64(SCRATCH + 8).unwrap();
    assert!(table != 0);
    // The same table the modern accessors reach.
    let modern = guest.call("__p___argv", &[]);
    assert_eq!(guest.memory.read_u64(modern).unwrap(), table);
    let mut first = guest.memory.read_u64(table).unwrap();
    let mut bytes = Vec::new();
    loop {
        match guest.memory.read_u8(first).unwrap() {
            0 => break,
            byte => bytes.push(byte),
        }
        first += 1;
    }
    assert_eq!(bytes, b"gate-a2.exe");
    // The environment is the empty table `_initialize_narrow_environment` builds.
    let environ = guest.memory.read_u64(SCRATCH + 16).unwrap();
    assert_eq!(guest.memory.read_u64(environ).unwrap(), 0);
    // A second call returns the same table: the arguments configure once.
    assert_eq!(
        guest.call("__getmainargs", &[SCRATCH, SCRATCH + 8, SCRATCH + 16, 1, 0]) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(guest.memory.read_u64(SCRATCH + 8).unwrap(), table);
}

#[test]
fn legacy_mb_cur_max_is_one_byte() {
    let mut guest = Guest::new();
    assert_eq!(guest.call("___mb_cur_max_func", &[]) & 0xFFFF_FFFF, 1);
    assert_eq!(guest.errno(), 0);
}

#[test]
fn legacy_amsg_exit_ends_the_process() {
    let mut guest = Guest::new();
    let (_, exit) = guest.run("_amsg_exit", &[JUNK | 7]);
    assert_eq!(exit, ExitReason::ProcessExit(7));
    let (_, again) = guest.run("_amsg_exit", &[3]);
    assert_eq!(
        again,
        ExitReason::ProcessExit(7),
        "the first exit status wins"
    );
}

#[test]
fn environment_variables_round_trip_and_miss_the_undefined_ones() {
    let mut guest = Guest::new();

    // A fresh environment answers every query with the documented miss.
    guest.memory.write_bytes(SCRATCH, b"PATH\0").unwrap();
    for symbol in ["GetEnvironmentVariableA", "GetEnvironmentVariableW"] {
        assert_eq!(
            guest.call(symbol, &[SCRATCH, SCRATCH + 0x40, 32]) & 0xFFFF_FFFF,
            0
        );
        assert_eq!(guest.last_error(), 203, "{symbol} ERROR_ENVVAR_NOT_FOUND");
    }

    // A defined variable round-trips through both widths, case-insensitively.
    guest
        .state
        .set_environment_variable("XenoraProbe", Some("answer-42"));
    guest.memory.write_bytes(SCRATCH, b"xenoraprobe\0").unwrap();
    let got = guest.call("GetEnvironmentVariableA", &[SCRATCH, SCRATCH + 0x20, 32]) & 0xFFFF_FFFF;
    assert_eq!(got, 9, "the length without the terminator");
    let mut bytes = [0u8; 10];
    guest.memory.read_bytes(SCRATCH + 0x20, &mut bytes).unwrap();
    assert_eq!(&bytes, b"answer-42\0");

    let wide_name: Vec<u16> = "XENORAPROBE".encode_utf16().collect();
    for (index, unit) in wide_name.iter().enumerate() {
        guest
            .memory
            .write_u16(SCRATCH + 2 * index as u64, *unit)
            .unwrap();
    }
    guest
        .memory
        .write_u16(SCRATCH + 2 * wide_name.len() as u64, 0)
        .unwrap();
    let got = guest.call("GetEnvironmentVariableW", &[SCRATCH, SCRATCH + 0x60, 32]) & 0xFFFF_FFFF;
    assert_eq!(got, 9);
    assert_eq!(
        guest.memory.read_u16(SCRATCH + 0x60).unwrap(),
        u16::from(b'a')
    );

    // A small buffer answers the size it needs, terminator included.
    guest.memory.write_bytes(SCRATCH, b"xenoraprobe\0").unwrap();
    assert_eq!(
        guest.call("GetEnvironmentVariableA", &[SCRATCH, SCRATCH + 0x40, 4]) & 0xFFFF_FFFF,
        10,
        "length 9 plus the terminator"
    );
    for (index, unit) in wide_name.iter().enumerate() {
        guest
            .memory
            .write_u16(SCRATCH + 2 * index as u64, *unit)
            .unwrap();
    }
    guest
        .memory
        .write_u16(SCRATCH + 2 * wide_name.len() as u64, 0)
        .unwrap();
    assert_eq!(
        guest.call("GetEnvironmentVariableW", &[SCRATCH, SCRATCH + 0x40, 4]) & 0xFFFF_FFFF,
        10
    );
    guest.memory.write_bytes(SCRATCH, b"xenoraprobe\0").unwrap();

    // A deleted variable misses again.
    guest.state.set_environment_variable("XenoraProbe", None);
    assert_eq!(
        guest.call("GetEnvironmentVariableA", &[SCRATCH, SCRATCH + 0x20, 32]) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(guest.last_error(), 203);
}

#[test]
fn the_hosted_console_has_no_window_and_its_title_round_trips() {
    let mut guest = Guest::new();
    assert_eq!(guest.call("GetConsoleWindow", &[]), 0);

    // Null titles and invalid outputs are refused.
    assert_eq!(guest.call("SetConsoleTitleW", &[0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.last_error(), 87);
    assert_eq!(guest.call("GetConsoleTitleW", &[0, 32]) & 0xFFFF_FFFF, 0);
    assert_eq!(
        guest.call("GetConsoleTitleW", &[SCRATCH, 0]) & 0xFFFF_FFFF,
        0
    );

    // The title starts empty: length zero, just the terminator written.
    assert_eq!(
        guest.call("GetConsoleTitleW", &[SCRATCH, 32]) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(guest.memory.read_u16(SCRATCH).unwrap(), 0);

    // A wide round trip. "titre é" is 7 characters.
    let wide: Vec<u16> = "titre é".encode_utf16().collect();
    for (index, unit) in wide.iter().enumerate() {
        guest
            .memory
            .write_u16(SCRATCH + 2 * index as u64, *unit)
            .unwrap();
    }
    guest
        .memory
        .write_u16(SCRATCH + 2 * wide.len() as u64, 0)
        .unwrap();
    assert_eq!(guest.call("SetConsoleTitleW", &[SCRATCH]) & 0xFFFF_FFFF, 1);
    guest.memory.write_bytes(SCRATCH, &[0xCC; 0x40]).unwrap();
    assert_eq!(
        guest.call("GetConsoleTitleW", &[SCRATCH, 32]) & 0xFFFF_FFFF,
        7
    );
    for (index, unit) in wide.iter().enumerate() {
        assert_eq!(
            guest.memory.read_u16(SCRATCH + 2 * index as u64).unwrap(),
            *unit
        );
    }
    assert_eq!(
        guest.memory.read_u16(SCRATCH + 14).unwrap(),
        0,
        "terminated"
    );

    // A short buffer holds less, yet the answer is the full length.
    assert_eq!(
        guest.call("GetConsoleTitleW", &[SCRATCH, 4]) & 0xFFFF_FFFF,
        7
    );
    assert_eq!(
        guest.memory.read_u16(SCRATCH + 6).unwrap(),
        0,
        "terminated at size - 1"
    );

    // The narrow form converts with the UTF-8 console code page.
    assert_eq!(
        guest.call("GetConsoleTitleA", &[SCRATCH, 32]) & 0xFFFF_FFFF,
        8,
        "é is two bytes"
    );
    assert_eq!(guest.memory.read_u8(SCRATCH + 6).unwrap(), 0xC3);
    assert_eq!(guest.memory.read_u8(SCRATCH + 7).unwrap(), 0xA9);
    // A narrow round trip too.
    guest
        .memory
        .write_bytes(SCRATCH, "café".as_bytes())
        .unwrap();
    guest.memory.write_u8(SCRATCH + 5, 0).unwrap();
    assert_eq!(guest.call("SetConsoleTitleA", &[SCRATCH]) & 0xFFFF_FFFF, 1);
    assert_eq!(
        guest.call("GetConsoleTitleW", &[SCRATCH, 32]) & 0xFFFF_FFFF,
        4,
        "café is 4 wide characters"
    );
    assert_eq!(
        guest.last_error(),
        87,
        "successes leave the last error alone"
    );
}

#[test]
fn legacy_data_imports_bind_the_crt_variable_cells() {
    let mut guest = Guest::new();
    let supplied = ["prog.exe", "alpha", "beta"];
    guest.state.set_program_arguments(&supplied).unwrap();
    // The slot of each data import, in the order of LEGACY_DATA_SYMBOLS.
    let base = SERVICES.len() + 1;
    let cell = |guest: &Guest, position: usize| {
        guest
            .memory
            .read_u64(BASE + u64::from(guest.slots[base + position]))
            .unwrap()
    };
    let argc = cell(&guest, 0);
    let argv = cell(&guest, 1);
    let environ = cell(&guest, 2);
    let initenv = cell(&guest, 3);
    let fmode = cell(&guest, 4);
    let commode = cell(&guest, 5);
    let timezone = cell(&guest, 6);
    // None of them is a dispatch trampoline: a data import binds the
    // variable itself, below the trampoline range.
    for address in [argc, argv, environ, initenv, fmode, commode, timezone] {
        assert!(address != 0, "bound");
        assert!(
            address < IMPORT_TRAMPOLINE_BASE_VA,
            "{address:#x} is no trampoline"
        );
    }
    // `_fmode` starts as _O_TEXT, `_commode` and `_timezone` as zero.
    assert_eq!(guest.memory.read_u32(fmode).unwrap(), 0x4000);
    assert_eq!(guest.memory.read_u32(commode).unwrap(), 0);
    assert_eq!(guest.memory.read_u32(timezone).unwrap(), 0);
    // `_fmode` and `_commode` are adjacent ints, `_commode` after `_fmode`.
    assert_eq!(commode, fmode + 4);
    // Before the runtime configures the arguments the cells are zero.
    assert_eq!(guest.memory.read_u32(argc).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(argv).unwrap(), 0);

    // The modern configuration fills the same cells the data imports bound.
    assert_eq!(guest.call("_configure_narrow_argv", &[1]) & 0xFFFF_FFFF, 0);
    let modern_argv = guest.call("__p___argv", &[]);
    let modern_argc = guest.call("__p___argc", &[]);
    assert_eq!(argv, modern_argv, "the data import is the modern cell");
    assert_eq!(argc, modern_argc);
    let table = guest.memory.read_u64(argv).unwrap();
    assert_ne!(table, 0);
    assert_eq!(guest.memory.read_u32(argc).unwrap(), 3);
    // The modern accessor and the data cell read one table.
    assert_eq!(guest.memory.read_u64(modern_argv).unwrap(), table);
    // `_environ` and `__initenv` bind one cell, the one `_initialize_narrow_environment` fills.
    assert_eq!(environ, initenv);
    assert_eq!(environ, guest.call("__p__environ", &[]));
}

/// The module and symbol pairs a program built with mingw-w64 14.0.0 (UCRT)
/// imports these services by, read from such a program's import table.
#[test]
fn crt_startup_services_resolve_as_mingw_w64_imports_them() {
    let (registry, _) = standard(0);
    for (module, symbol, canonical) in [
        (
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "_set_app_type",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-heap-l1-1-0.dll",
            "_set_new_mode",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-locale-l1-1-0.dll",
            "_configthreadlocale",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-math-l1-1-0.dll",
            "__setusermatherr",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "_set_invalid_parameter_handler",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-stdio-l1-1-0.dll",
            "__p__fmode",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-stdio-l1-1-0.dll",
            "__p__commode",
            "ucrtbase.dll",
        ),
        (
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "signal",
            "ucrtbase.dll",
        ),
        (
            "KERNEL32.dll",
            "SetUnhandledExceptionFilter",
            "kernel32.dll",
        ),
        (
            "api-ms-win-crt-private-l1-1-0.dll",
            "memcpy",
            "ucrtbase.dll",
        ),
    ] {
        let service = registry
            .resolve(module, &named(symbol))
            .unwrap_or_else(|| panic!("{module}!{symbol}"));
        let target = registry.resolve(canonical, &named(symbol)).unwrap();
        assert!(std::ptr::eq(service, target), "{module}!{symbol}");
        assert_eq!(service.status, ServiceStatus::Partial, "{symbol}");
    }
    // An API set forwards only the symbols listed for it.
    for (module, symbol) in [
        ("api-ms-win-crt-heap-l1-1-0.dll", "_set_app_type"),
        ("api-ms-win-crt-runtime-l1-1-0.dll", "_set_new_mode"),
        ("api-ms-win-crt-stdio-l1-1-0.dll", "signal"),
        ("api-ms-win-crt-private-l1-1-0.dll", "_set_app_type"),
    ] {
        assert!(
            registry.resolve(module, &named(symbol)).is_none(),
            "{module}!{symbol}"
        );
    }
}
