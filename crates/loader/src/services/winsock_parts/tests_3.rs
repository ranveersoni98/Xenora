#[cfg(test)]
#[test]
fn wsaaccept_prevalidates_output_and_matches_legacy_accept() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    let listener = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(call(&mut memory, "bind", &[listener, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "listen", &[listener, 4]), 0);

    // A too-small output is rejected without consuming the pending endpoint.
    let first = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(call(&mut memory, "connect", &[first, 0x1200, 16]), 0);
    memory.write_u32(0x1300, 8).unwrap();
    assert_eq!(
        call(&mut memory, "WSAAccept", &[listener, 0x1400, 0x1300, 0, 0]),
        INVALID_SOCKET
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    memory.write_u32(0x1300, 16).unwrap();
    let server = call(&mut memory, "WSAAccept", &[listener, 0x1400, 0x1300, 0, 0]);
    assert_ne!(server, INVALID_SOCKET);
    assert_eq!(memory.read_u32(0x1300).unwrap(), 16);
    let mut peer = [0; 8];
    memory.read_bytes(0x1400, &mut peer).unwrap();
    assert_eq!(&peer[..2], &2_u16.to_le_bytes());
    assert_eq!(&peer[4..8], &[127, 0, 0, 1]);

    // Null condition/callback is the supported subset; legacy accept remains
    // on the same backlog path.
    let second = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(call(&mut memory, "connect", &[second, 0x1200, 16]), 0);
    assert_ne!(
        call(&mut memory, "accept", &[listener, 0, 0]),
        INVALID_SOCKET
    );
    for args in [[listener, 0, 0, 1, 0], [listener, 0, 0, 0, 1]] {
        assert_eq!(call(&mut memory, "WSAAccept", &args), INVALID_SOCKET);
        assert_eq!(
            call(&mut memory, "WSAGetLastError", &[]),
            u64::from(WSAEINVAL)
        );
    }
    assert_eq!(
        call(&mut memory, "WSAAccept", &[listener, 0, 0, 0, 0]),
        INVALID_SOCKET
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEWOULDBLOCK)
    );
}

#[cfg(test)]
#[test]
fn wsaconnect_reuses_loopback_connect_semantics() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();

    // Stream connect reaches the listener exactly like legacy connect.
    let listener = call(&mut memory, "socket", &[2, 1, 6]);
    let stream_client = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(call(&mut memory, "bind", &[listener, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "listen", &[listener, 4]), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSAConnect",
            &[stream_client, 0x1200, 16, 0, 0, 0, 0]
        ),
        0
    );
    assert_ne!(
        call(&mut memory, "accept", &[listener, 0, 0]),
        INVALID_SOCKET
    );

    // Datagram connect preserves the connected-peer send path.
    address[2..4].copy_from_slice(&[0x13, 0x89]);
    memory.write_bytes(0x1200, &address).unwrap();
    let udp_server = call(&mut memory, "socket", &[2, 2, 17]);
    let udp_client = call(&mut memory, "socket", &[2, 2, 17]);
    assert_eq!(call(&mut memory, "bind", &[udp_server, 0x1200, 16]), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSAConnect",
            &[udp_client, 0x1200, 16, 0, 0, 0, 0]
        ),
        0
    );
    memory.write_bytes(0x1500, b"ok").unwrap();
    assert_eq!(call(&mut memory, "send", &[udp_client, 0x1500, 2, 0]), 2);
    assert_eq!(call(&mut memory, "recv", &[udp_server, 0x1600, 2, 0]), 2);

    // Caller/callee data and QoS extensions are outside this bounded subset.
    for args in [
        [udp_client, 0x1200, 16, 1, 0, 0, 0],
        [udp_client, 0x1200, 16, 0, 1, 0, 0],
        [udp_client, 0x1200, 16, 0, 0, 1, 0],
        [udp_client, 0x1200, 16, 0, 0, 0, 1],
    ] {
        assert_eq!(call(&mut memory, "WSAConnect", &args), SOCKET_ERROR);
        assert_eq!(
            call(&mut memory, "WSAGetLastError", &[]),
            u64::from(WSAEINVAL)
        );
    }
}

#[cfg(test)]
#[test]
fn wsasocket_widths_create_bounded_loopback_sockets() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };

    assert_eq!(
        call(&mut memory, "WSASocketA", &[2, 2, 17, 0, 0, 0]),
        INVALID_SOCKET
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSANOTINITIALISED)
    );
    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    for symbol in ["WSASocketA", "WSASocketW"] {
        let udp = call(&mut memory, symbol, &[2, 2, 17, 0, 0, 0]);
        let tcp = call(&mut memory, symbol, &[2, 1, 6, 0, 0, 0]);
        assert_ne!(udp, INVALID_SOCKET);
        assert_ne!(tcp, INVALID_SOCKET);
        assert_ne!(udp, tcp);
        const GROUP_PADDING: u64 = 0xa5a5_a5a5_0000_0000;
        const FLAGS_PADDING: u64 = 0x5a5a_5a5a_0000_0000;
        for args in [
            [2, 2, 17, 0, GROUP_PADDING, 0],
            [2, 1, 6, 0, 0, FLAGS_PADDING],
            [2, 2, 17, 0, GROUP_PADDING, FLAGS_PADDING],
        ] {
            let socket = call(&mut memory, symbol, &args);
            assert_ne!(socket, INVALID_SOCKET);
            assert_ne!(socket, udp);
            assert_ne!(socket, tcp);
            assert_eq!(call(&mut memory, "closesocket", &[socket]), 0);
        }
        for (args, error) in [
            ([3, 2, 17, 0, 0, 0], WSAEAFNOSUPPORT),
            ([2, 2, 6, 0, 0, 0], WSAEPROTONOSUPPORT),
            ([2, 2, 17, 1, 0, 0], WSAEINVAL),
            ([2, 2, 17, 0, 1, 0], WSAEINVAL),
            ([2, 2, 17, 0, 0, 1], WSAEOPNOTSUPP),
            ([2, 2, 17, 1 << 32, 0, 0], WSAEINVAL),
            ([2, 2, 17, 0, GROUP_PADDING | 1, 0], WSAEINVAL),
            ([2, 2, 17, 0, 0, FLAGS_PADDING | 1], WSAEOPNOTSUPP),
        ] {
            assert_eq!(call(&mut memory, symbol, &args), INVALID_SOCKET);
            assert_eq!(call(&mut memory, "WSAGetLastError", &[]), u64::from(error));
        }
    }
}

#[cfg(test)]
#[test]
fn wsa_byteorder_conversions_validate_socket_and_output() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    let socket = call(&mut memory, "socket", &[2, 2, 17]);
    for (symbol, input, output, bytes) in [
        ("WSAHtonl", 0x1234_5678_u64, 0x7856_3412_u64, 4_u64),
        ("WSANtohl", 0x7856_3412, 0x1234_5678, 4),
        ("WSAHtons", 0x1234, 0x3412, 2),
        ("WSANtohs", 0x3412, 0x1234, 2),
    ] {
        memory.write_u64(0x1800, 0).unwrap();
        assert_eq!(call(&mut memory, symbol, &[socket, input, 0x1800]), 0);
        assert_eq!(
            memory.read_u64(0x1800).unwrap() & (u64::MAX >> (64 - bytes * 8)),
            output
        );
    }
    assert_eq!(
        call(&mut memory, "WSAHtonl", &[INVALID_SOCKET, 1, 0x1800]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAENOTSOCK)
    );
    assert_eq!(call(&mut memory, "WSAHtons", &[socket, 1, 0]), SOCKET_ERROR);
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    assert_eq!(
        call(&mut memory, "WSANtohl", &[socket, 1, 0x6000]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
}

#[cfg(test)]
#[test]
fn wsioctl_fionread_and_reverse_lookup() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    // FIONREAD reports the stream fifo length.
    let listener = call(&mut memory, "socket", &[2, 1, 6]);
    let client = call(&mut memory, "socket", &[2, 1, 6]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x1F, 0x92, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[listener, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "listen", &[listener, 4]), 0);
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    let server = call(&mut memory, "accept", &[listener, 0, 0]);
    memory.write_bytes(0x1500, b"12345").unwrap();
    assert_eq!(call(&mut memory, "send", &[client, 0x1500, 5, 0]), 5);
    const FIONREAD: u64 = 0x4004_667F;
    assert_eq!(
        call(
            &mut memory,
            "WSAIoctl",
            &[server, FIONREAD, 0, 0, 0x1700, 4, 0x1710, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1700).unwrap(), 5, "fifo length reported");
    memory.write_u32(0x1700, 0).unwrap();
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONREAD, 0x1700]),
        0
    );
    assert_eq!(memory.read_u32(0x1700).unwrap(), 5);
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONREAD, 0]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(
            &mut memory,
            "ioctlsocket",
            &[INVALID_SOCKET, FIONREAD, 0x1700]
        ),
        SOCKET_ERROR
    );
    // FIONBIO enabling is the truth; disabling is honest refusal.
    const FIONBIO: u64 = 0x8004_667E;
    memory.write_u32(0x1710, 1).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAIoctl",
            &[server, FIONBIO, 0x1710, 4, 0x1720, 4, 0x1730, 0, 0]
        ),
        0
    );
    memory.write_u32(0x1710, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAIoctl",
            &[server, FIONBIO, 0x1710, 4, 0x1720, 4, 0x1730, 0, 0]
        ),
        SOCKET_ERROR
    );
    memory.write_u32(0x1710, 1).unwrap();
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONBIO, 0x1710]),
        0
    );
    memory.write_u32(0x1710, 0).unwrap();
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONBIO, 0x1710]),
        SOCKET_ERROR
    );
    // The loopback reverses into the machine's one name.
    memory.write_bytes(0x1800, &[127, 0, 0, 1]).unwrap();
    let hostent = call(&mut memory, "gethostbyaddr", &[0x1800, 4, 2]);
    assert_ne!(hostent, 0);
    let name_ptr = memory.read_u64(hostent).unwrap();
    let mut name = [0; 7];
    memory.read_bytes(name_ptr, &mut name).unwrap();
    assert_eq!(&name, b"XENORA\0");
    for text in [
        b"localhost\0".as_slice(),
        b"127.0.0.1\0".as_slice(),
        b"XENORA\0".as_slice(),
    ] {
        memory.write_bytes(0x1900, text).unwrap();
        let hostent = call(&mut memory, "gethostbyname", &[0x1900]);
        assert_ne!(hostent, 0);
        assert_eq!(memory.read_u64(hostent + 24).unwrap() - hostent, 48);
        let address_list = memory.read_u64(hostent + 24).unwrap();
        let address_ptr = memory.read_u64(address_list).unwrap();
        let mut loopback = [0; 4];
        memory.read_bytes(address_ptr, &mut loopback).unwrap();
        assert_eq!(loopback, [127, 0, 0, 1]);
    }
    memory.write_bytes(0x1900, b"example.invalid\0").unwrap();
    assert_eq!(call(&mut memory, "gethostbyname", &[0x1900]), 0);
    assert_eq!(call(&mut memory, "gethostbyname", &[0]), 0);
    // A foreign address is an honest no-host.
    memory.write_bytes(0x1800, &[8, 8, 8, 8]).unwrap();
    assert_eq!(call(&mut memory, "gethostbyaddr", &[0x1800, 4, 2]), 0);
}

#[cfg(test)]
#[test]
fn event_select_posts_and_enumeration_drains() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    crate::runtime_table::register(&mut registry, &state);
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, module: &str, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(module, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    assert_eq!(call(&mut memory, MODULE, "WSACreateEvent", &[]), 0);
    assert_eq!(
        call(&mut memory, MODULE, "WSAGetLastError", &[]),
        u64::from(WSANOTINITIALISED)
    );
    assert_eq!(
        call(&mut memory, MODULE, "WSAStartup", &[0x0202, 0x1000]),
        0
    );
    // WSA events are manual-reset and initially nonsignaled. Zero-timeout
    // waits poll them without needing a scheduler.
    let event = call(&mut memory, MODULE, "WSACreateEvent", &[]);
    assert_ne!(event, 0);
    memory.write_u64(0x1600, event).unwrap();
    for args in [[0, 0x1600, 0, 0, 0], [1, 0x1600, 0, 0, 1], [1, 0, 0, 0, 0]] {
        assert_eq!(
            call(&mut memory, MODULE, "WSAWaitForMultipleEvents", &args),
            SOCKET_ERROR
        );
        assert_eq!(
            call(&mut memory, MODULE, "WSAGetLastError", &[]),
            u64::from(WSAEINVAL)
        );
    }
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAWaitForMultipleEvents",
            &[1, 0x1600, 0, 0, 0]
        ),
        258
    );
    assert_eq!(call(&mut memory, MODULE, "WSASetEvent", &[event]), 1);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAWaitForMultipleEvents",
            &[1, 0x1600, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAWaitForMultipleEvents",
            &[1, 0x1600, 0, 0, 0]
        ),
        0,
        "manual-reset events stay signaled until reset"
    );
    assert_eq!(call(&mut memory, MODULE, "WSAResetEvent", &[event]), 1);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAWaitForMultipleEvents",
            &[1, 0x1600, 0, 0, 0]
        ),
        258
    );
    // A listener, a client with event selection covering connect.
    let listener = call(&mut memory, MODULE, "socket", &[2, 1, 6]);
    let client = call(&mut memory, MODULE, "socket", &[2, 1, 6]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x1F, 0x94, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(
        call(&mut memory, MODULE, "bind", &[listener, 0x1200, 16]),
        0
    );
    assert_eq!(call(&mut memory, MODULE, "listen", &[listener, 4]), 0);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEventSelect",
            &[
                client,
                event,
                FD_CONNECT as u64 | FD_WRITE as u64 | FD_READ as u64
            ]
        ),
        0
    );
    assert_eq!(
        call(&mut memory, MODULE, "connect", &[client, 0x1200, 16]),
        0
    );
    // The connect completion posted FD_CONNECT|FD_WRITE and signaled.
    let server = call(&mut memory, MODULE, "accept", &[listener, 0, 0]);
    assert!(server != INVALID_SOCKET);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[client, event, 0x1300]
        ),
        0
    );
    let occurred = memory.read_u32(0x1300).unwrap();
    assert_eq!(
        occurred & (FD_CONNECT | FD_WRITE),
        FD_CONNECT | FD_WRITE,
        "connect posted its events"
    );
    // Drained: a second enumeration reports nothing.
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[client, event, 0x1300]
        ),
        0
    );
    assert_eq!(
        memory.read_u32(0x1300).unwrap() & (FD_CONNECT | FD_WRITE),
        0
    );
    // Inbound bytes post FD_READ on the receiving endpoint.
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEventSelect",
            &[server, event, FD_READ as u64 | FD_CLOSE as u64]
        ),
        0
    );
    memory.write_bytes(0x1500, b"wake").unwrap();
    assert_eq!(
        call(&mut memory, MODULE, "send", &[client, 0x1500, 4, 0]),
        4
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[server, event, 0x1300]
        ),
        0
    );
    assert_ne!(
        memory.read_u32(0x1300).unwrap() & FD_READ,
        0,
        "bytes posted read"
    );
    // Zero-length stream sends are no-ops: neither the legacy form nor the
    // gather form manufactures a read edge on the peer.
    assert_eq!(
        call(&mut memory, MODULE, "send", &[client, 0x1500, 0, 0]),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[server, event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap() & FD_READ, 0);
    memory.write_u32(0x1700, 0).unwrap();
    memory.write_u64(0x1708, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 0);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[server, event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap() & FD_READ, 0);
    // Closing the client posts FD_CLOSE on the server.
    assert_eq!(call(&mut memory, MODULE, "closesocket", &[client]), 0);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[server, event, 0x1300]
        ),
        0
    );
    let final_bits = memory.read_u32(0x1300).unwrap();
    assert_ne!(final_bits & FD_CLOSE, 0, "close posted");
    assert_eq!(call(&mut memory, MODULE, "WSACloseEvent", &[event]), 1);
    assert_eq!(call(&mut memory, MODULE, "WSACloseEvent", &[event]), 0);
    assert_eq!(
        call(&mut memory, MODULE, "WSAGetLastError", &[]),
        u64::from(WSA_INVALID_HANDLE)
    );
}

#[cfg(test)]
#[test]
fn servbyname_resolves_the_standard_ports_and_misses_honestly() {
    use super::ServicesState;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;
    use std::sync::Arc;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, module: &str, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(module, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };

    // Winsock must be started before the lookup answers.
    assert_eq!(call(&mut memory, MODULE, "WSAStartup", &[0x202, 0x1800]), 0);
    memory.write_bytes(0x1100, b"http\0").unwrap();
    memory.write_bytes(0x1120, b"tcp\0").unwrap();
    let servent = call(&mut memory, MODULE, "getservbyname", &[0x1100, 0x1120]);
    assert_ne!(servent, 0, "http/tcp is in the assignment table");
    let port = memory.read_u16(servent + 16).unwrap();
    assert_eq!(port, 80u16.to_be(), "the port leaves in network byte order");
    let name_ptr = memory.read_u64(servent).unwrap();
    let mut name = [0u8; 5];
    memory.read_bytes(name_ptr, &mut name).unwrap();
    assert_eq!(&name[..], b"http\0");
    // A null protocol accepts the first matching entry.
    let servent = call(&mut memory, MODULE, "getservbyname", &[0x1100, 0]);
    assert_ne!(servent, 0);
    // An unknown service is the honest miss: null, not an invention.
    memory.write_bytes(0x1100, b"nosuchsvc\0").unwrap();
    assert_eq!(call(&mut memory, MODULE, "getservbyname", &[0x1100, 0]), 0);

    // The reverse lookup takes its port in network byte order and uses the
    // same fixed table and servent layout.
    memory.write_bytes(0x1120, b"tcp\0").unwrap();
    let servent = call(
        &mut memory,
        MODULE,
        "getservbyport",
        &[u64::from(80u16.to_be()), 0x1120],
    );
    assert_ne!(servent, 0, "port 80/tcp is in the assignment table");
    let name_ptr = memory.read_u64(servent).unwrap();
    let mut name = [0u8; 5];
    memory.read_bytes(name_ptr, &mut name).unwrap();
    assert_eq!(&name[..], b"http\0");
    assert_eq!(memory.read_u16(servent + 16).unwrap(), 80u16.to_be());
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "getservbyport",
            &[u64::from(9u16.to_be()), 0]
        ),
        0,
        "unknown ports are honest misses"
    );
    assert!(registry.resolve(MODULE, &ImportName::Ordinal(55)).is_some());
    assert!(registry.resolve(MODULE, &ImportName::Ordinal(56)).is_some());

    memory.write_bytes(0x1100, b"tcp\0").unwrap();
    let protoent = call(&mut memory, MODULE, "getprotobyname", &[0x1100]);
    assert_ne!(protoent, 0);
    assert_eq!(memory.read_u16(protoent + 16).unwrap(), 6);
    let protoent = call(&mut memory, MODULE, "getprotobynumber", &[17]);
    assert_ne!(protoent, 0);
    let name_ptr = memory.read_u64(protoent).unwrap();
    let mut name = [0u8; 4];
    memory.read_bytes(name_ptr, &mut name).unwrap();
    assert_eq!(&name[..], b"udp\0");
    assert_eq!(call(&mut memory, MODULE, "getprotobynumber", &[1]), 0);
    assert!(registry.resolve(MODULE, &ImportName::Ordinal(53)).is_some());
    assert!(registry.resolve(MODULE, &ImportName::Ordinal(54)).is_some());
}
