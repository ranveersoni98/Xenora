#[test]
fn guard_acquire_once_release_and_second_acquire_returns_zero() {
    let mut guest = Guest::new();
    guest.memory.write_u8(SCRATCH, 0).unwrap();

    assert_eq!(guest.call("__cxa_guard_acquire", &[SCRATCH]), 1);
    // Acquiring ownership does not write the initialized byte.
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);
    guest.call("__cxa_guard_release", &[SCRATCH]);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 1);
    assert_eq!(guest.call("__cxa_guard_acquire", &[SCRATCH]), 0);

    // A null, unaligned or unmapped guard stops the guest: no answer can
    // both refuse the initialization and satisfy the ABI's errorless
    // contract.
    for guard in [0, SCRATCH + 1, 0x7000_0000] {
        let (_, exit) = guest.run("__cxa_guard_acquire", &[guard]);
        assert_eq!(exit, LIMIT, "guard {guard:#x}");
    }
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 1);
}

#[test]
fn contended_and_reentrant_guard_acquire_stop_without_mutating() {
    let mut guest = Guest::new();
    guest.memory.write_u8(SCRATCH, 0).unwrap();
    assert_eq!(guest.call("__cxa_guard_acquire", &[SCRATCH]), 1);

    // A different guest thread cannot wait on this single-threaded machine,
    // and no nonzero answer may leave the handler: a compiler-generated
    // caller would read it as permission to initialize a second time.
    guest.teb = 0x10000;
    let (_, exit) = guest.run("__cxa_guard_acquire", &[SCRATCH]);
    assert_eq!(exit, LIMIT);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);

    // The owning thread cannot recursively acquire its own guard either.
    guest.teb = 0;
    let (_, exit) = guest.run("__cxa_guard_acquire", &[SCRATCH]);
    assert_eq!(exit, LIMIT);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);

    // The refused acquisitions leave the original owner in charge.
    guest.call("__cxa_guard_release", &[SCRATCH]);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 1);
    assert_eq!(guest.call("__cxa_guard_acquire", &[SCRATCH]), 0);
}

#[test]
fn invalid_guard_release_and_abort_fail_closed() {
    let mut guest = Guest::new();
    guest.memory.write_u8(SCRATCH, 0).unwrap();

    let (_, exit) = guest.run("__cxa_guard_release", &[SCRATCH]);
    assert_eq!(exit, LIMIT);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);

    let (_, exit) = guest.run("__cxa_guard_abort", &[SCRATCH]);
    assert_eq!(exit, LIMIT);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);

    assert_eq!(guest.call("__cxa_guard_acquire", &[SCRATCH]), 1);
    guest.teb = 0x10000;
    let (_, exit) = guest.run("__cxa_guard_release", &[SCRATCH]);
    assert_eq!(exit, LIMIT, "a different thread cannot release the guard");
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);
    guest.teb = 0;
    guest.call("__cxa_guard_abort", &[SCRATCH]);
    assert_eq!(guest.memory.read_u8(SCRATCH).unwrap(), 0);
    assert_eq!(guest.call("__cxa_guard_acquire", &[SCRATCH]), 1);
}

/// E_POINTER for a null out pointer, E_NOTIMPL for a nonzero flag, and a
/// null out pointer after a call that failed.
#[test]
fn xaudio2_create_reports_pointer_and_flag_failures() {
    let mut guest = Guest::new();
    assert_eq!(
        guest.call("XAudio2Create", &[0, 0, 1]) as u32,
        0x8000_4003,
        "a null out pointer"
    );
    guest.memory.write_u64(SCRATCH, 0x1234).unwrap();
    assert_eq!(
        guest.call("XAudio2Create", &[SCRATCH, 1, 1]) as u32,
        0x8000_4001,
        "a nonzero flag"
    );
    assert_eq!(guest.memory.read_u64(SCRATCH).unwrap(), 0);
    assert_eq!(guest.call("XAudio2Create", &[SCRATCH, 0, 1]) as u32, 0);
    assert_ne!(guest.memory.read_u64(SCRATCH).unwrap(), 0);
}

/// The version argument of XAudio2CreateWithVersionInfo is accepted and
/// recorded with the engine it created.
#[test]
fn xaudio2_create_with_version_info_records_the_version_argument() {
    let mut guest = Guest::new();
    guest.memory.write_u64(SCRATCH, 0).unwrap();
    assert_eq!(
        guest.call(
            "XAudio2CreateWithVersionInfo",
            &[SCRATCH, 0, 1, 0x0A00_0000]
        ) as u32,
        0
    );
    let engine = guest.memory.read_u64(SCRATCH).unwrap();
    assert_ne!(engine, 0);
    assert_eq!(
        guest.state.xaudio2_engine_version(engine),
        Some(0x0A00_0000)
    );
}

/// `waitpid` is the POSIX-order spelling of the `_cwait` child collection:
/// the handle is the first argument there and the second one here, with the
/// status pointer mirrored. The shared collector is covered end to end by
/// the guest spawn fixture; this dispatch proves the adapter wiring binds
/// the POSIX order to the same machine state.
#[test]
fn waitpid_collects_with_the_handle_in_the_posix_position() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let handle = state.finish_spawn_child(42);
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));

    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut cpu = CpuState::default();
    cpu.set(Register::Rcx, handle);
    cpu.set(Register::Rdx, 0x1800);
    cpu.set(Register::R8, 0);
    let descriptor = registry
        .resolve("msvcrt.dll", &ImportName::Name("waitpid".to_owned()))
        .expect("waitpid resolves through the legacy CRT");
    let result = (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory)
        .expect("a waiting child collects without a fault");
    assert_eq!(result, handle, "the return is the collected handle itself");
    assert_eq!(
        memory.read_u32(0x1800).expect("the status lands"),
        42,
        "the status lands at the second-argument pointer"
    );
}
