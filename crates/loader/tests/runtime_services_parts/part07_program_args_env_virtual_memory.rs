/// The arguments a host supplies are what the guest finds in `__argc` and
/// `__argv` after `_configure_narrow_argv`, the way the mingw-w64 startup code
/// reads them before `main`. `__argc` and `__argv` are documented globals; ISO
/// C (5.1.2.2.1) puts a null pointer after the last argument, lets the program
/// modify the strings, and makes `argv[0]` the empty string when no program
/// name is available. Expected values are the strings this test supplied.
#[test]
fn program_arguments_reach_the_guest_as_argc_and_argv() {
    let mut guest = Guest::new();
    let supplied = ["gate-a2.exe", "one", "two words", "", "caf\u{e9} \u{2713}"];
    guest.state.set_program_arguments(&supplied).unwrap();

    // Before the runtime configures them there are no arguments.
    let argc = guest.call("__p___argc", &[]);
    let argv = guest.call("__p___argv", &[]);
    assert!(argc != 0 && argv != 0 && argc.abs_diff(argv) >= 8);
    assert_eq!(guest.memory.read_u32(argc).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(argv).unwrap(), 0);
    // A mode other than 0, 1 or 2 is refused with EINVAL; mode 0 asks for no
    // arguments. Neither builds anything. The mode is an int.
    for (mode, result) in [(3, 22), (0xFFFF_FFFF, 22), (0x8000_0001, 22), (0, 0)] {
        let returned = guest.call("_configure_narrow_argv", &[JUNK_HIGH | mode]);
        assert_eq!(returned & 0xFFFF_FFFF, result, "mode {mode:#x}");
        assert_eq!(guest.memory.read_u32(argc).unwrap(), 0, "mode {mode:#x}");
        assert_eq!(guest.memory.read_u64(argv).unwrap(), 0, "mode {mode:#x}");
    }

    // _crt_argv_unexpanded_arguments is 1.
    assert_eq!(
        guest.call("_configure_narrow_argv", &[JUNK_HIGH | 1]) & 0xFFFF_FFFF,
        0
    );
    let (count, arguments, after) = guest_arguments(&mut guest);
    assert_eq!(count, 5);
    let wanted: Vec<Vec<u8>> = supplied
        .iter()
        .map(|text| text.as_bytes().to_vec())
        .collect();
    assert_eq!(arguments, wanted);
    assert_eq!(after, 0, "argv[argc] is a null pointer");
    // The variables did not move, and each argument has its own storage.
    assert_eq!(guest.call("__p___argc", &[]), argc);
    assert_eq!(guest.call("__p___argv", &[]), argv);
    let table = guest.memory.read_u64(argv).unwrap();
    let mut starts: Vec<u64> = (0..5)
        .map(|index| guest.memory.read_u64(table + 8 * index).unwrap())
        .collect();
    for (start, argument) in starts.iter().zip(&wanted) {
        assert!(*start >= table + 8 * 6, "a string inside the pointer table");
        // The terminator is the byte after the argument.
        assert_eq!(
            guest.memory.read_u8(start + argument.len() as u64).unwrap(),
            0
        );
    }
    starts.sort_unstable();
    for (pair, argument) in starts.windows(2).zip(&wanted) {
        assert!(pair[1] - pair[0] > argument.len() as u64, "strings overlap");
    }

    // The program may modify its arguments; a second configuration, in either
    // mode, does not rebuild them.
    let first = guest.memory.read_u64(table).unwrap();
    guest.memory.write_u8(first, b'G').unwrap();
    for mode in [1, 2, 0, 3] {
        guest.call("_configure_narrow_argv", &[mode]);
        assert_eq!(guest.memory.read_u64(argv).unwrap(), table, "mode {mode}");
        assert_eq!(guest.memory.read_u8(first).unwrap(), b'G', "mode {mode}");
        assert_eq!(guest.memory.read_u32(argc).unwrap(), 5, "mode {mode}");
    }
    // Once built, the host can no longer change them.
    assert_eq!(
        guest.state.set_program_arguments(&["late"]),
        Err(ProgramArgumentsError::AlreadyConfigured)
    );
    assert_eq!(guest_arguments(&mut guest).0, 5);
}

/// What a guest gets when the host supplies nothing, supplies no arguments at
/// all, or uses `_crt_argv_expanded_arguments` (2), and what a host may not
/// supply.
#[test]
fn program_arguments_have_defaults_and_limits() {
    // No host input: the program name is not available, so ISO C makes
    // argv[0] the empty string.
    let mut guest = Guest::new();
    assert_eq!(guest.call("_configure_narrow_argv", &[1]), 0);
    assert_eq!(guest_arguments(&mut guest), (1, vec![Vec::new()], 0));

    // An empty list is zero arguments: argv is one null pointer.
    let mut guest = Guest::new();
    guest.state.set_program_arguments(&[]).unwrap();
    assert_eq!(guest.call("_configure_narrow_argv", &[1]), 0);
    assert_eq!(guest_arguments(&mut guest), (0, Vec::new(), 0));
    let argv = guest.call("__p___argv", &[]);
    assert_ne!(guest.memory.read_u64(argv).unwrap(), 0);

    // Mode 2 asks for wildcard expansion, which is not performed: a pattern
    // arrives as it was supplied. The last list supplied before configuration
    // is the one used, and configuring first and asking for the pointers
    // afterwards works too.
    let mut guest = Guest::new();
    guest.state.set_program_arguments(&["first"]).unwrap();
    guest
        .state
        .set_program_arguments(&["prog", "*.txt", "a?c"])
        .unwrap();
    assert_eq!(guest.call("_configure_narrow_argv", &[2]), 0);
    let wanted = vec![b"prog".to_vec(), b"*.txt".to_vec(), b"a?c".to_vec()];
    assert_eq!(guest_arguments(&mut guest), (3, wanted, 0));

    // A NUL byte would end the argument early in the guest.
    let guest = Guest::new();
    let state = &guest.state;
    assert_eq!(
        state.set_program_arguments(&["ok", "a\0b"]),
        Err(ProgramArgumentsError::ContainsNul)
    );
    // The bound counts each argument with its terminator, and is inclusive.
    assert_eq!(MAX_PROGRAM_ARGUMENT_BYTES, 32_767);
    let longest = "x".repeat(MAX_PROGRAM_ARGUMENT_BYTES - 1);
    assert_eq!(state.set_program_arguments(&[&longest]), Ok(()));
    let too_long = "x".repeat(MAX_PROGRAM_ARGUMENT_BYTES);
    assert_eq!(
        state.set_program_arguments(&[&too_long]),
        Err(ProgramArgumentsError::TooLong)
    );
    // Two arguments of 16,383 and 16,382 bytes take 32,767 with their
    // terminators; one more empty argument is one byte too many.
    let (half, rest) = ("y".repeat(16_383), "z".repeat(16_382));
    assert_eq!(state.set_program_arguments(&[&half, &rest]), Ok(()));
    assert_eq!(
        state.set_program_arguments(&[&half, &rest, ""]),
        Err(ProgramArgumentsError::TooLong)
    );
    // A refused list replaces nothing: the last accepted one is still used.
    let mut guest = guest;
    assert_eq!(guest.call("_configure_narrow_argv", &[1]), 0);
    let (count, arguments, after) = guest_arguments(&mut guest);
    assert_eq!((count, after), (2, 0));
    assert_eq!(arguments, [half.as_bytes(), rest.as_bytes()]);
}

/// `_environ` is a documented global: a pointer to the array of environment
/// strings. Xenora's environment is empty, so after
/// `_initialize_narrow_environment` the table is one null pointer, the usual
/// end of such a table. Before that call `_environ` is null.
#[test]
fn the_environment_table_is_empty_and_ends_with_a_null_pointer() {
    let mut guest = Guest::new();
    let environ = guest.call("__p__environ", &[]);
    assert_ne!(environ, 0);
    assert_eq!(guest.memory.read_u64(environ).unwrap(), 0);
    assert_eq!(guest.call("_initialize_narrow_environment", &[]), 0);
    let table = guest.memory.read_u64(environ).unwrap();
    assert_ne!(table, 0);
    assert_eq!(guest.memory.read_u64(table).unwrap(), 0);
    // A second call keeps the table, and the pointer does not move.
    assert_eq!(guest.call("_initialize_narrow_environment", &[]), 0);
    assert_eq!(guest.call("__p__environ", &[]), environ);
    assert_eq!(guest.memory.read_u64(environ).unwrap(), table);

    // The three variables are separate, and neither initialization touches
    // the other's: the order the mingw-w64 startup uses is environment first.
    let argc = guest.call("__p___argc", &[]);
    let argv = guest.call("__p___argv", &[]);
    let mut cells = [argc, argv, environ];
    cells.sort_unstable();
    assert!(cells[1] - cells[0] >= 8 && cells[2] - cells[1] >= 8);
    assert_eq!(guest.memory.read_u32(argc).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(argv).unwrap(), 0);
    assert_eq!(guest.call("_configure_narrow_argv", &[1]), 0);
    assert_eq!(guest.memory.read_u64(environ).unwrap(), table);
    assert_eq!(guest.memory.read_u64(table).unwrap(), 0);
    assert_eq!(guest_arguments(&mut guest).0, 1);

    // Arguments first, environment second, on a fresh guest.
    let mut other = Guest::new();
    assert_eq!(other.call("_configure_narrow_argv", &[1]), 0);
    let environ = other.call("__p__environ", &[]);
    assert_eq!(other.memory.read_u64(environ).unwrap(), 0);
    assert_eq!(other.call("_initialize_narrow_environment", &[]), 0);
    let table = other.memory.read_u64(environ).unwrap();
    assert_eq!(other.memory.read_u64(table).unwrap(), 0);
    assert_eq!(guest_arguments(&mut other), (1, vec![Vec::new()], 0));
}

/// `_initialize_narrow_environment` snapshots the process environment block,
/// as the CRT does at startup: variables set before the call reach `_environ`
/// as `NAME=value` strings behind the pointer table, in the block's order.
#[test]
fn the_environment_table_snapshots_the_process_environment() {
    let mut guest = Guest::new();
    guest.state.set_environment_variable("alpha", Some("one"));
    guest.state.set_environment_variable("Beta", Some("two"));
    assert_eq!(guest.call("_initialize_narrow_environment", &[]), 0);
    let environ = guest.call("__p__environ", &[]);
    let table = guest.memory.read_u64(environ).unwrap();
    let first = guest.memory.read_u64(table).unwrap();
    let second = guest.memory.read_u64(table + 8).unwrap();
    assert_ne!((first, second), (0, 0));
    assert_eq!(guest.memory.read_u64(table + 16).unwrap(), 0);
    let read = |guest: &Guest, at: u64| {
        let mut bytes = Vec::new();
        let mut cursor = at;
        loop {
            let mut cell = [0u8; 1];
            guest.memory.read_bytes(cursor, &mut cell).unwrap();
            let byte = cell[0];
            if byte == 0 {
                break String::from_utf8(bytes).unwrap();
            }
            bytes.push(byte);
            cursor += 1;
        }
    };
    let entries: Vec<String> = [first, second].iter().map(|at| read(&guest, *at)).collect();
    // The block order follows the upper-cased names, as the narrow
    // environment block service documents it.
    assert_eq!(entries, ["alpha=one", "Beta=two"]);

    // The startup snapshot seeds the CRT's own environment, as the CRT
    // copies the process block at startup: `getenv` resolves the variables
    // against it, answering a pointer to the value inside the CRT-owned
    // `NAME=value` string.
    let mut probe = Guest::new();
    probe.state.set_environment_variable("gamma", Some("three"));
    assert_eq!(probe.call("_initialize_narrow_environment", &[]), 0);
    probe.memory.write_bytes(SCRATCH, b"gamma\0").unwrap();
    let answer = probe.call("getenv", &[SCRATCH]);
    assert_ne!(answer, 0);
    assert_eq!(guest_string(&probe.memory, answer), b"three");
    probe.memory.write_bytes(SCRATCH, b"absent\0").unwrap();
    assert_eq!(probe.call("getenv", &[SCRATCH]), 0);
}

/// The module and symbol pairs a program built with mingw-w64 14.0.0 (UCRT)
/// imports these five services by, read from such a program's import table.
#[test]
fn program_argument_services_resolve_as_mingw_w64_imports_them() {
    let (registry, _) = standard(0);
    let named = |name: &str| ImportName::Name(name.to_owned());
    const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const ENVIRONMENT: &str = "api-ms-win-crt-environment-l1-1-0.dll";
    for (module, symbol) in [
        (RUNTIME, "__p___argc"),
        (RUNTIME, "__p___argv"),
        (ENVIRONMENT, "__p__environ"),
        (RUNTIME, "_configure_narrow_argv"),
        (RUNTIME, "_initialize_narrow_environment"),
    ] {
        let service = registry
            .resolve(module, &named(symbol))
            .unwrap_or_else(|| panic!("{module}!{symbol}"));
        let target = registry.resolve("ucrtbase.dll", &named(symbol)).unwrap();
        assert!(std::ptr::eq(service, target), "{module}!{symbol}");
        assert_eq!(service.status, ServiceStatus::Partial, "{symbol}");
    }
    // An API set forwards only the symbols listed for it.
    assert!(
        registry
            .resolve(ENVIRONMENT, &named("__p___argc"))
            .is_none()
    );
    assert!(registry.resolve(RUNTIME, &named("__p__environ")).is_none());
}

#[test]
fn virtual_memory_is_mapped_released_and_bounded() {
    let mut guest = Guest::new();
    const COMMIT_RESERVE: u64 = 0x3000;
    const RELEASE: u64 = 0x8000;
    let address = guest.call("VirtualAlloc", &[0, 5000, COMMIT_RESERVE, 0x04]);
    assert!(address != 0 && address.is_multiple_of(0x1_0000));
    assert_eq!(
        guest.memory.read_u64(address + 8184).unwrap(),
        0,
        "zeroed, whole pages"
    );
    assert!(guest.memory.read_u8(address + 8192).is_err());
    guest.memory.write_u64(address, 7).unwrap();
    for (args, error) in [
        ([0, 0, COMMIT_RESERVE, 0x04], 87),
        ([0, 4096, 0x1000, 0x04], 487),
        ([0, 4096, 0x4000, 0x04], 87),
        ([0, 4096, COMMIT_RESERVE, 0x40], 87),
        ([address, 4096, COMMIT_RESERVE, 0x04], 487),
        ([0, u64::MAX, COMMIT_RESERVE, 0x04], 87),
        ([0, 1 << 40, COMMIT_RESERVE, 0x04], 8),
    ] {
        assert_eq!(guest.call("VirtualAlloc", &args), 0, "{args:x?}");
        assert_eq!(guest.last_error(), error, "{args:x?}");
    }
    for (args, error) in [
        ([address, 4096, RELEASE], 87),
        ([address, 0, 0x1000], 87),
        ([address + 4096, 0, RELEASE], 487),
    ] {
        assert_eq!(guest.call("VirtualFree", &args), 0, "{args:x?}");
        assert_eq!(guest.last_error(), error, "{args:x?}");
    }
    assert_eq!(guest.call("VirtualFree", &[address, 0, RELEASE]), 1);
    assert!(guest.memory.read_u8(address).is_err());
    assert_eq!(guest.call("VirtualFree", &[address, 0, RELEASE]), 0);
}

/// Query a committed allocation, change its protection at page granularity,
/// and verify that the memory model enforces the result. Expected values are
/// the public MEMORY_BASIC_INFORMATION layout and memory protection constants.
#[test]
fn virtual_memory_query_and_protect_committed_pages() {
    let mut guest = Guest::new();
    const COMMIT_RESERVE: u64 = 0x3000;
    const NO_ACCESS: u64 = 0x01;
    const READ_ONLY: u64 = 0x02;
    const READ_WRITE: u64 = 0x04;
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_PRIVATE: u32 = 0x2_0000;

    let address = guest.call("VirtualAlloc", &[0, 0x2000, COMMIT_RESERVE, READ_WRITE]);
    assert_ne!(address, 0);
    guest.memory.write_u8(address, 0x11).unwrap();
    guest.memory.write_u8(address + 0x1000, 0x22).unwrap();

    assert_eq!(
        guest.call("VirtualQuery", &[address + 0x123, SCRATCH, 48]),
        48
    );
    assert_eq!(guest.memory.read_u64(SCRATCH).unwrap(), address);
    assert_eq!(guest.memory.read_u64(SCRATCH + 8).unwrap(), address);
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 16).unwrap(),
        READ_WRITE as u32
    );
    assert_eq!(guest.memory.read_u64(SCRATCH + 24).unwrap(), 0x2000);
    assert_eq!(guest.memory.read_u32(SCRATCH + 32).unwrap(), MEM_COMMIT);
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 36).unwrap(),
        READ_WRITE as u32
    );
    assert_eq!(guest.memory.read_u32(SCRATCH + 40).unwrap(), MEM_PRIVATE);

    // A short output buffer receives only the requested prefix and returns
    // the number of bytes actually copied.
    guest.memory.write_bytes(SCRATCH, &[0xA5; 48]).unwrap();
    assert_eq!(guest.call("VirtualQuery", &[address, SCRATCH, 20]), 20);
    assert_eq!(guest.memory.read_u64(SCRATCH).unwrap(), address);
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 16).unwrap(),
        READ_WRITE as u32
    );

    // A range ending one byte into the second page covers both pages.
    assert_eq!(
        guest.call(
            "VirtualProtect",
            &[address + 0xfff, 2, NO_ACCESS, SCRATCH + 0x40],
        ),
        1
    );
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 0x40).unwrap(),
        READ_WRITE as u32
    );
    assert!(guest.memory.read_u8(address).is_err());
    assert!(guest.memory.write_u8(address + 0x1000, 0x33).is_err());

    // Committed no-access memory is still queryable.
    assert_eq!(guest.call("VirtualQuery", &[address, SCRATCH, 48]), 48);
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 36).unwrap(),
        NO_ACCESS as u32
    );

    // Restore read-write through the same service, then split the allocation
    // into a read-only first page and a read-write second page.
    assert_eq!(
        guest.call(
            "VirtualProtect",
            &[address, 0x2000, READ_WRITE, SCRATCH + 0x40],
        ),
        1
    );
    assert_eq!(
        guest.call(
            "VirtualProtect",
            &[address, 0x1000, READ_ONLY, SCRATCH + 0x40],
        ),
        1
    );
    assert!(guest.memory.write_u8(address, 0x44).is_err());
    assert_eq!(guest.memory.read_u8(address).unwrap(), 0x11);
    guest.memory.write_u8(address + 0x1000, 0x55).unwrap();
    assert_eq!(guest.call("VirtualQuery", &[address, SCRATCH, 48]), 48);
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 36).unwrap(),
        READ_ONLY as u32
    );
    assert_eq!(
        guest.call("VirtualQuery", &[address + 0x1000, SCRATCH, 48]),
        48
    );
    assert_eq!(
        guest.memory.read_u32(SCRATCH + 36).unwrap(),
        READ_WRITE as u32
    );

    // Releasing the original base removes every split piece of the virtual
    // allocation, not only the piece that still starts at that base.
    assert_eq!(guest.call("VirtualFree", &[address, 0, 0x8000]), 1);
    assert!(guest.memory.read_u8(address).is_err());
    assert!(guest.memory.read_u8(address + 0x1000).is_err());
}

/// Invalid protection changes neither write the old-protection output nor
/// partially change the committed pages they overlap.
#[test]
fn virtual_memory_protect_failures_leave_memory_unchanged() {
    let mut guest = Guest::new();
    const COMMIT_RESERVE: u64 = 0x3000;
    const NO_ACCESS: u64 = 0x01;
    const READ_WRITE: u64 = 0x04;
    const EXECUTE_READWRITE: u64 = 0x40;
    let address = guest.call("VirtualAlloc", &[0, 0x2000, COMMIT_RESERVE, READ_WRITE]);
    assert_ne!(address, 0);
    guest.memory.write_u8(address, 0x77).unwrap();

    for (args, error) in [
        // Zero size and a null output pointer are invalid parameters.
        ([address, 0, READ_WRITE, SCRATCH + 0x40], 87),
        ([address, 0x1000, READ_WRITE, 0], 87),
        // Executable translations need cache invalidation and are explicitly
        // outside this non-executable protection slice.
        ([address, 0x1000, EXECUTE_READWRITE, SCRATCH + 0x40], 50),
        ([address, 0x1000, 0xffff, SCRATCH + 0x40], 87),
        // The second page is committed but the third page is a hole, so this
        // range is not completely committed.
        ([address + 0x1000, 0x1001, NO_ACCESS, SCRATCH + 0x40], 487),
        // The old-protection output itself must be writable.
        ([address, 0x1000, READ_WRITE, 0x9000_0000], 487),
    ] {
        guest.memory.write_u32(SCRATCH + 0x40, 0xA5A5_A5A5).unwrap();
        assert_eq!(guest.call("VirtualProtect", &args), 0, "{args:x?}");
        assert_eq!(guest.last_error(), error, "{args:x?}");
        assert_eq!(
            guest.memory.read_u32(SCRATCH + 0x40).unwrap(),
            0xA5A5_A5A5,
            "{args:x?}"
        );
        assert_eq!(guest.memory.read_u8(address).unwrap(), 0x77, "{args:x?}");
        guest.memory.write_u8(address + 0x1000, 0x66).unwrap();
    }

    assert_eq!(
        guest.call("VirtualQuery", &[address + 0x2000, SCRATCH, 48]),
        48
    );
    assert_eq!(guest.memory.read_u32(SCRATCH + 32).unwrap(), 0x10000);
    assert_eq!(
        guest.call("VirtualQuery", &[0x8000_0000_0000, SCRATCH, 48]),
        0
    );
    assert_eq!(guest.last_error(), 487);
    assert_eq!(guest.call("VirtualQuery", &[address, SCRATCH, 0]), 0);
    assert_eq!(guest.last_error(), 87);
}

/// Static image-style memory is committed guest memory too. It can be queried
/// and protected when the page-rounded range is completely backed.
#[test]
fn virtual_memory_services_cover_static_committed_regions() {
    let mut guest = Guest::new();
    const STATIC: u64 = 0x70000;
    const NO_ACCESS: u64 = 0x01;
    guest
        .memory
        .map_region(STATIC, 0x2000, MemoryPermissions::READ_WRITE)
        .unwrap();
    assert_eq!(guest.call("VirtualQuery", &[STATIC + 1, SCRATCH, 48]), 48);
    assert_eq!(guest.memory.read_u64(SCRATCH).unwrap(), STATIC);
    assert_eq!(guest.memory.read_u32(SCRATCH + 40).unwrap(), 0x2_0000);
    assert_eq!(
        guest.call(
            "VirtualProtect",
            &[STATIC, 0x1000, NO_ACCESS, SCRATCH + 0x40]
        ),
        1
    );
    assert!(guest.memory.read_u8(STATIC).is_err());
    guest.memory.write_u8(STATIC + 0x1000, 1).unwrap();
}
