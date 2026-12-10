#[test]
fn identity_services_return_documented_pseudo_handles_and_ids() {
    let mut guest = Guest::new();
    assert_eq!(guest.call("GetCurrentProcess", &[]), PROCESS);
    assert_eq!(guest.call("GetCurrentThread", &[]), THREAD);
    let id = guest.call("GetCurrentProcessId", &[]);
    assert!(id != 0 && id <= u64::from(u32::MAX));
    assert_ne!(guest.call("GetCurrentThreadId", &[]), id);
    assert_eq!(guest.call("GetProcessId", &[PROCESS]), id);
    assert_eq!(guest.call("GetProcessId", &[THREAD]), 0);
    assert_eq!(guest.last_error(), 6); // ERROR_INVALID_HANDLE
}

#[test]
fn priority_boost_round_trips_and_checks_its_handle() {
    let mut guest = Guest::new();
    let read = |guest: &mut Guest| {
        guest.memory.write_u64(SCRATCH, u64::MAX).unwrap();
        assert_eq!(
            guest.call("GetProcessPriorityBoost", &[PROCESS, SCRATCH]),
            1
        );
        // A BOOL is four bytes; the next four stay untouched.
        assert_eq!(guest.memory.read_u32(SCRATCH + 4).unwrap(), u32::MAX);
        guest.memory.read_u32(SCRATCH).unwrap()
    };
    assert_eq!(read(&mut guest), 0);
    // Any nonzero BOOL disables; bits above 32 are not part of the argument.
    assert_eq!(
        guest.call("SetProcessPriorityBoost", &[PROCESS, 0xFFFF_FFFF_0000_0002]),
        1
    );
    assert_eq!(read(&mut guest), 1);
    assert_eq!(
        guest.call("SetProcessPriorityBoost", &[PROCESS, 0xFFFF_FFFF_0000_0000]),
        1
    );
    assert_eq!(read(&mut guest), 0);
    assert_eq!(guest.call("SetProcessPriorityBoost", &[THREAD, 1]), 0);
    assert_eq!(guest.last_error(), 6);
    assert_eq!(
        guest.call("GetProcessPriorityBoost", &[PROCESS, 0x9000_0000]),
        0
    );
    assert_eq!(guest.last_error(), 998); // ERROR_NOACCESS
}

#[test]
fn thread_handles_check_access_and_are_rejected_once_closed() {
    let mut guest = Guest::new();
    let id = guest.call("GetCurrentThreadId", &[]);
    // THREAD_QUERY_INFORMATION only.
    let query = guest.call("OpenThread", &[0x40, 0, id]);
    assert_ne!(query, 0);
    assert_eq!(guest.call("GetThreadPriority", &[query]), 0);
    assert_eq!(guest.call("SetThreadPriority", &[query, 1]), 0);
    assert_eq!(guest.last_error(), 5); // ERROR_ACCESS_DENIED
    assert_eq!(guest.call("GetThreadPriority", &[query]), 0);
    // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION.
    let full = guest.call("OpenThread", &[0x60, 0, id]);
    assert_ne!(full, query);
    // A negative int is returned in EAX with the upper half clear.
    assert_eq!(
        guest.call("SetThreadPriority", &[full, 0xABCD_0000_FFFF_FFFE]),
        1
    );
    assert_eq!(guest.call("GetThreadPriority", &[full]), 0xFFFF_FFFE);
    assert_eq!(guest.call("SetThreadPriority", &[full, 3]), 0);
    assert_eq!(guest.last_error(), 87); // ERROR_INVALID_PARAMETER
    assert_eq!(guest.call("CloseHandle", &[full]), 1);
    assert_eq!(guest.call("GetThreadPriority", &[full]), 0x7FFF_FFFF);
    assert_eq!(guest.last_error(), 6);
    assert_eq!(guest.call("CloseHandle", &[full]), 0);
    assert_eq!(guest.call("OpenThread", &[0x40, 0, id + 1]), 0);
    assert_eq!(guest.last_error(), 87);
    assert_eq!(guest.call("OpenThread", &[0x40, 1, id]), 0);
    assert_eq!(guest.last_error(), 50); // ERROR_NOT_SUPPORTED
    assert_ne!(
        guest.call("OpenThread", &[0x40, 0, id]),
        full,
        "handles are not reused"
    );
}

#[test]
fn system_time_comes_from_the_injected_clock() {
    let mut guest = Guest::new();
    guest.call("GetSystemTimeAsFileTime", &[SCRATCH + 3]);
    assert_eq!(
        guest.memory.read_u64(SCRATCH + 3).unwrap(),
        0x01DA_0000_1234_5678
    );
    guest.clock.advance(10);
    guest.call("GetSystemTimeAsFileTime", &[SCRATCH]);
    assert_eq!(
        guest.memory.read_u64(SCRATCH).unwrap(),
        0x01DA_0000_1234_5682
    );
    for pointer in [0, SCRATCH + 0xFC] {
        let before = guest.memory.read_u32(SCRATCH + 0xFC).unwrap();
        let (_, exit) = guest.run("GetSystemTimeAsFileTime", &[pointer]);
        assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
        assert_eq!(guest.memory.read_u32(SCRATCH + 0xFC).unwrap(), before);
    }
}

#[test]
fn guest_udp_loopback_delivers_datagrams_through_bound_imports() {
    let symbols = [
        "WSAStartup",
        "socket",
        "bind",
        "connect",
        "send",
        "recv",
        "WSAGetLastError",
        "WSACleanup",
        "WSAPoll",
        "getsockname",
        "getpeername",
        "getsockopt",
        "inet_pton",
        "inet_ntop",
        "htons",
    ];
    let imports = symbols.map(|symbol| ("ws2_32.dll", Symbol::Name(symbol)));
    let image = build(&imports);
    let pe = ParsedPe::parse(&image.bytes).unwrap();
    let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
    memory
        .map_region(SCRATCH, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(STACK, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let (mut registry, _) = standard(0);
    assert_eq!(
        registry
            .bind_imports(&pe, &image.bytes, BASE, &mut memory)
            .unwrap(),
        symbols.len()
    );
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_import_registry(registry);
    let mut call = |memory: &mut GuestMemory, symbol, args: &[u64]| {
        let index = symbols.iter().position(|&name| symbol == name).unwrap() as u64;
        let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA) + 16 * index, STACK_TOP);
        for (register, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, value);
        }
        if let Some(&fifth) = args.get(4) {
            memory.write_u64(STACK_TOP + 32, fifth).unwrap();
        }
        let result = engine.run(&mut cpu, memory, 8);
        assert_eq!(result.exit_reason, ExitReason::Halt, "{symbol}");
        cpu.get(Register::Rax)
    };
    let address = SCRATCH + 0x200;
    let outgoing = SCRATCH + 0x220;
    let incoming = SCRATCH + 0x240;
    let text = SCRATCH + 0x260;
    let poll = SCRATCH + 0x280;
    let formatted = SCRATCH + 0x2a0;
    let address_length = SCRATCH + 0x2b0;
    let peer_address = SCRATCH + 0x2c0;
    memory.write_u16(address, 2).unwrap();
    let port = call(&mut memory, "htons", &[5000]);
    assert_eq!(port, 0x8813);
    memory.write_bytes(text, b"127.0.0.1\0").unwrap();
    assert_eq!(call(&mut memory, "inet_pton", &[2, text, address + 4]), 1);
    assert_eq!(
        memory.read_u32(address + 4).unwrap().to_le_bytes(),
        [127, 0, 0, 1]
    );
    memory.write_bytes(text, b"127.0.0.999\0").unwrap();
    assert_eq!(call(&mut memory, "inet_pton", &[2, text, address + 4]), 0);
    assert_eq!(
        memory.read_u32(address + 4).unwrap().to_le_bytes(),
        [127, 0, 0, 1]
    );
    // AF_INET6 (23) is a supported strict presentation family since the
    // Winsock wave; family 6 (AF_IPX) stays outside the bounded subset and
    // must keep failing with WSAEAFNOSUPPORT.
    assert_eq!(
        call(&mut memory, "inet_pton", &[6, text, address + 4]),
        u64::from(u32::MAX)
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 10047);
    memory.write_u8(formatted, 0xaa).unwrap();
    assert_eq!(
        call(&mut memory, "inet_ntop", &[2, address + 4, formatted, 9]),
        0
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 87);
    assert_eq!(memory.read_u8(formatted).unwrap(), 0xaa);
    assert_eq!(
        call(&mut memory, "inet_ntop", &[2, address + 4, formatted, 10]),
        formatted
    );
    let mut formatted_address = [0; 10];
    memory
        .read_bytes(formatted, &mut formatted_address)
        .unwrap();
    assert_eq!(&formatted_address, b"127.0.0.1\0");
    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, SCRATCH]), 0);
    let receiver = call(&mut memory, "socket", &[2, 2, 17]);
    let sender = call(&mut memory, "socket", &[2, 2, 17]);
    assert_ne!(receiver, u64::MAX);
    assert_ne!(sender, u64::MAX);
    assert_ne!(sender, receiver);
    for (option, expected) in [(0x1008, 2), (0x2003, 65_507)] {
        memory.write_u32(address_length, 8).unwrap();
        assert_eq!(
            call(
                &mut memory,
                "getsockopt",
                &[sender, 0xffff, option, incoming, address_length]
            ),
            0
        );
        assert_eq!(memory.read_u32(incoming).unwrap(), expected);
        assert_eq!(memory.read_u32(address_length).unwrap(), 4);
    }
    memory.write_u32(address_length, 3).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "getsockopt",
            &[sender, 0xffff, 0x1008, incoming, address_length]
        ),
        u64::from(u32::MAX)
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 10014);
    assert_eq!(memory.read_u32(incoming).unwrap(), 65_507);
    assert_eq!(call(&mut memory, "bind", &[receiver, address, 16]), 0);
    memory.write_u32(address_length, 15).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "getsockname",
            &[receiver, address, address_length]
        ),
        u64::from(u32::MAX)
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 10014);
    assert_eq!(memory.read_u16(address + 2).unwrap(), 0);
    memory.write_u32(address_length, 32).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "getsockname",
            &[receiver, address, address_length]
        ),
        0
    );
    assert_eq!(memory.read_u32(address_length).unwrap(), 16);
    assert_eq!(memory.read_u16(address + 2).unwrap().swap_bytes(), 49152);
    assert_eq!(call(&mut memory, "connect", &[sender, address, 16]), 0);
    assert_eq!(
        call(
            &mut memory,
            "getpeername",
            &[sender, peer_address, address_length]
        ),
        0
    );
    assert_eq!(
        memory.read_u64(peer_address).unwrap(),
        memory.read_u64(address).unwrap()
    );
    memory.write_u64(poll, receiver).unwrap();
    memory.write_u16(poll + 8, 0x0100).unwrap();
    memory.write_u64(poll + 16, sender).unwrap();
    memory.write_u16(poll + 24, 0x0010).unwrap();
    assert_eq!(call(&mut memory, "WSAPoll", &[poll, 2, 0]), 1);
    assert_eq!(memory.read_u16(poll + 10).unwrap(), 0);
    assert_eq!(memory.read_u16(poll + 26).unwrap(), 0x0010);
    memory.write_bytes(outgoing, b"loop").unwrap();
    for _ in 0..16 {
        assert_eq!(call(&mut memory, "send", &[sender, outgoing, 4, 0]), 4);
    }
    assert_eq!(
        call(&mut memory, "send", &[sender, outgoing, 4, 0]),
        u64::from(u32::MAX)
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 10055);
    assert_eq!(call(&mut memory, "WSAPoll", &[poll, 2, 0]), 1);
    assert_eq!(memory.read_u16(poll + 10).unwrap(), 0x0100);
    assert_eq!(memory.read_u16(poll + 26).unwrap(), 0);
    for _ in 0..16 {
        assert_eq!(call(&mut memory, "recv", &[receiver, incoming, 4, 0]), 4);
        let mut received = [0; 4];
        memory.read_bytes(incoming, &mut received).unwrap();
        assert_eq!(&received, b"loop");
        memory.write_u32(incoming, 0).unwrap();
    }
    assert_eq!(
        call(&mut memory, "recv", &[receiver, incoming, 4, 0]),
        u64::from(u32::MAX)
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 10035);
    assert_eq!(call(&mut memory, "WSAPoll", &[poll, 2, 0]), 1);
    assert_eq!(memory.read_u16(poll + 10).unwrap(), 0);
    assert_eq!(memory.read_u16(poll + 26).unwrap(), 0x0010);
    let started = std::time::Instant::now();
    assert_eq!(call(&mut memory, "WSAPoll", &[poll, 1, 10]), 0);
    assert!(started.elapsed() >= std::time::Duration::from_millis(10));
    assert_eq!(memory.read_u16(poll + 10).unwrap(), 0);
    assert_eq!(
        call(&mut memory, "WSAPoll", &[poll, 1, 1001]),
        u64::from(u32::MAX)
    );
    assert_eq!(call(&mut memory, "WSAGetLastError", &[]), 10045);
    assert_eq!(call(&mut memory, "WSACleanup", &[]), 0);
}

#[test]
fn last_error_isolated_across_guest_thread_switches() {
    let mut guest = Guest::new();
    guest.teb = 0x10000;
    guest.call("SetLastError", &[123]);
    guest.teb = 0x20000;
    assert_eq!(guest.last_error(), 0);
    assert_eq!(guest.call("CloseHandle", &[123]), 0);
    assert_eq!(guest.last_error(), 6);
    guest.teb = 0x10000;
    guest.call("GetCurrentProcessId", &[]);
    assert_eq!(guest.last_error(), 123);
    guest.call("SetLastError", &[0]);
    assert_eq!(guest.last_error(), 0);
    guest.teb = 0x20000;
    assert_eq!(guest.last_error(), 6);
}

/// The last-error code is documented as kept per thread, and most functions
/// set it only when they fail (errhandlingapi.h GetLastError).
#[test]
fn a_successful_call_keeps_another_threads_error_and_its_own() {
    let mut guest = Guest::new();
    guest.teb = 0x10000;
    assert_eq!(guest.call("VirtualAlloc", &[0, 0, 0x3000, 4]), 0);
    assert_eq!(guest.last_error(), 87); // ERROR_INVALID_PARAMETER
    guest.teb = 0x20000;
    guest.call("SetLastError", &[0xFFFF_FFFF]);
    assert_eq!(guest.call("GetCurrentProcess", &[]), PROCESS);
    assert_eq!(guest.call("GetCurrentThreadId", &[]), 0x4104);
    assert_eq!(
        guest.last_error(),
        0xFFFF_FFFF,
        "success keeps a nonzero error"
    );
    guest.teb = 0x10000;
    assert_eq!(guest.last_error(), 87);
}

#[test]
fn a_retired_thread_starts_clean_when_its_teb_address_is_reused() {
    let mut guest = Guest::new();
    guest.teb = 0x10000;
    guest.call("SetLastError", &[998]);
    guest.teb = 0x20000;
    guest.call("CloseHandle", &[0x1234]);

    assert!(guest.state.retire_thread_last_error(0x10000));
    assert!(!guest.state.retire_thread_last_error(0x10000));
    assert!(
        !guest.state.retire_thread_last_error(0x30000),
        "a thread that never failed holds no value"
    );
    assert_eq!(guest.last_error(), 6, "the other thread is untouched");
    guest.teb = 0x10000;
    assert_eq!(guest.last_error(), 0);
    guest.call("SetLastError", &[5]);
    assert_eq!(guest.last_error(), 5);
}
