#[cfg(test)]
#[test]
fn loopback_datagrams_preserve_boundaries_and_reject_external_addresses() {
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
    let server = call(&mut memory, "socket", &[2, 2, 17]);
    let client = call(&mut memory, "socket", &[2, 2, 17]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[server, 0x1200, 16]), 0);
    assert_eq!(
        call(&mut memory, "bind", &[client, 0x1200, 16]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEADDRINUSE)
    );
    memory.write_u8(0x1204, 192).unwrap();
    assert_eq!(
        call(&mut memory, "connect", &[client, 0x1200, 16]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEACCES)
    );
    memory.write_u8(0x1204, 127).unwrap();
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    memory.write_bytes(0x1300, b"hello").unwrap();
    assert_eq!(call(&mut memory, "send", &[client, 0x1300, 5, 0]), 5);
    assert_eq!(call(&mut memory, "send", &[client, 0x1300, 2, 0]), 2);
    assert_eq!(
        call(&mut memory, "recv", &[server, 0xff, 4, 0]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    assert_eq!(
        call(&mut memory, "recv", &[server, 0x1400, 4, 0]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEMSGSIZE)
    );
    let mut received = [0; 4];
    memory.read_bytes(0x1400, &mut received).unwrap();
    assert_eq!(&received, b"hell");
    assert_eq!(call(&mut memory, "recv", &[server, 0x1400, 4, 0]), 2);
    assert_eq!(
        call(&mut memory, "recv", &[server, 0x1400, 4, 0]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEWOULDBLOCK)
    );

    let mut polling_memory = memory.clone();
    polling_memory.write_u64(0x1500, server).unwrap();
    polling_memory.write_u16(0x1508, 0x0100).unwrap();
    std::thread::scope(|scope| {
        let (finished, completion) = std::sync::mpsc::channel();
        let polling_memory = &mut polling_memory;
        scope.spawn(move || {
            let ready = call(polling_memory, "WSAPoll", &[0x1500, 1, 1000]);
            finished.send(ready).unwrap();
        });
        let deadline = Instant::now() + Duration::from_millis(500);
        while state.winsock.lock().unwrap().poll_waiters == 0 {
            assert!(Instant::now() < deadline, "poll did not enter its wait");
            std::thread::yield_now();
        }
        assert_eq!(call(&mut memory, "send", &[client, 0x1300, 5, 0]), 5);
        assert_eq!(
            completion.recv_timeout(Duration::from_millis(400)).unwrap(),
            1
        );
    });
    assert_eq!(polling_memory.read_u16(0x150a).unwrap(), 0x0100);
}

#[cfg(test)]
#[test]
fn sendto_recvfrom_hostname_and_inet_addr() {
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
        // Parameters past the fourth arrive on the stack per the Win64
        // calling convention.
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
    let server = call(&mut memory, "socket", &[2, 2, 17]);
    let client = call(&mut memory, "socket", &[2, 2, 17]);
    // Bind the server; the client stays unbound and auto-binds on sendto.
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[server, 0x1200, 16]), 0);
    memory.write_bytes(0x1300, b"ping").unwrap();
    // sendto with the destination in the stack parameters.
    assert_eq!(
        call(&mut memory, "sendto", &[client, 0x1300, 4, 0, 0x1200, 16]),
        4
    );
    // The legacy ioctl reports the first pending datagram's size.
    const FIONREAD: u64 = 0x4004_667F;
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONREAD, 0x1504]),
        0
    );
    assert_eq!(memory.read_u32(0x1504).unwrap(), 4);
    // recvfrom reports the source address of the datagram.
    // A too-small source output is rejected before the pending datagram is
    // consumed; correcting the capacity receives the same message.
    memory.write_u32(0x1500, 8).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "recvfrom",
            &[server, 0x1400, 8, 0, 0x1600, 0x1500]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    memory.write_u32(0x1500, 16).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "recvfrom",
            &[server, 0x1400, 8, 0, 0x1600, 0x1500]
        ),
        4
    );
    let mut received = [0; 4];
    memory.read_bytes(0x1400, &mut received).unwrap();
    assert_eq!(&received, b"ping");
    let mut source = [0; 8];
    memory.read_bytes(0x1600, &mut source).unwrap();
    assert_eq!(&source[..2], &2_u16.to_le_bytes(), "AF_INET source");
    assert_eq!(&source[4..8], &[127, 0, 0, 1]);
    // The auto-bound client port is ephemeral.
    let source_port = u16::from_be_bytes([source[2], source[3]]);
    assert!(source_port >= 49152);
    // gethostname writes the fixed machine name.
    assert_eq!(call(&mut memory, "gethostname", &[0x1700, 32]), 0);
    let mut name = [0; 7];
    memory.read_bytes(0x1700, &mut name).unwrap();
    assert_eq!(&name, b"XENORA\0");
    // inet_addr parses dotted decimal into network order, or all-ones on
    // a failure - the documented ambiguity.
    memory.write_bytes(0x1800, b"127.0.0.1\0").unwrap();
    assert_eq!(
        call(&mut memory, "inet_addr", &[0x1800]),
        u64::from(u32::from_le_bytes([127, 0, 0, 1]))
    );
    memory.write_bytes(0x1800, b"not-an-address\0").unwrap();
    assert_eq!(
        call(&mut memory, "inet_addr", &[0x1800]),
        u64::from(u32::MAX)
    );
    // The legacy grammar accepts hexadecimal and shortened classful forms.
    for (text, bytes) in [
        ("0x7f000001", [127, 0, 0, 1]),
        ("127.1", [127, 0, 0, 1]),
        ("1.2.3", [1, 2, 0, 3]),
        ("0300.1", [192, 0, 0, 1]),
    ] {
        memory.write_bytes(0x1800, text.as_bytes()).unwrap();
        memory.write_u8(0x1800 + text.len() as u64, 0).unwrap();
        assert_eq!(
            call(&mut memory, "inet_addr", &[0x1800]),
            u64::from(u32::from_le_bytes(bytes)),
            "{text}"
        );
    }
    memory.write_bytes(0x1800, b"1.2.3.010\0").unwrap();
    assert_eq!(
        call(&mut memory, "inet_addr", &[0x1800]),
        u64::from(u32::from_le_bytes([1, 2, 3, 8]))
    );
    memory.write_bytes(0x1800, b"1.2.3.256\0").unwrap();
    assert_eq!(
        call(&mut memory, "inet_addr", &[0x1800]),
        u64::from(u32::MAX)
    );

    // InetPton/Ntop handle strict IPv6 presentation in both ANSI and Unicode forms.
    memory
        .write_bytes(0x1800, b"2001:db8::ff00:42:8329\0")
        .unwrap();
    assert_eq!(call(&mut memory, "inet_pton", &[23, 0x1800, 0x1900]), 1);
    let expected = "2001:db8::ff00:42:8329"
        .parse::<std::net::Ipv6Addr>()
        .unwrap()
        .octets();
    let mut actual = [0; 16];
    memory.read_bytes(0x1900, &mut actual).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(
        call(&mut memory, "inet_ntop", &[23, 0x1900, 0x1a00, 46]),
        0x1a00
    );
    let mut formatted = Vec::new();
    for index in 0..23u64 {
        let byte = memory.read_u8(0x1a00 + index).unwrap();
        if byte == 0 {
            break;
        }
        formatted.push(byte);
    }
    assert_eq!(formatted, b"2001:db8::ff00:42:8329");
    for (index, unit) in "2001:db8::ff00:42:8329"
        .encode_utf16()
        .chain([0])
        .enumerate()
    {
        memory.write_u16(0x1800 + index as u64 * 2, unit).unwrap();
    }
    assert_eq!(call(&mut memory, "InetPtonW", &[23, 0x1800, 0x1900]), 1);
    memory.read_bytes(0x1900, &mut actual).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(
        call(&mut memory, "InetNtopW", &[23, 0x1900, 0x1c00, 23]),
        0x1c00
    );
    for (index, unit) in "2001:db8::ff00:42:8329"
        .encode_utf16()
        .chain([0])
        .enumerate()
    {
        assert_eq!(memory.read_u16(0x1c00 + index as u64 * 2).unwrap(), unit);
    }
    assert_eq!(call(&mut memory, "InetNtopW", &[23, 0x1900, 0x1c00, 22]), 0);
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(ERROR_INVALID_PARAMETER)
    );
    for (index, unit) in "2001:::1".encode_utf16().chain([0]).enumerate() {
        memory.write_u16(0x1800 + index as u64 * 2, unit).unwrap();
    }
    assert_eq!(call(&mut memory, "InetPtonW", &[23, 0x1800, 0x1900]), 0);
}

#[cfg(test)]
#[test]
fn select_readiness_shutdown_and_socket_options() {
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
    let server = call(&mut memory, "socket", &[2, 2, 17]);
    let client = call(&mut memory, "socket", &[2, 2, 17]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[server, 0x1200, 16]), 0);
    // select on an idle socket times out to zero ready within the cap.
    memory.write_bytes(0x1800, b"go").unwrap();
    // The read set: count 1, then the server handle at offset 8.
    memory.write_u32(0x1900, 1).unwrap();
    memory.write_u64(0x1908, server).unwrap();
    memory.write_u64(0x1a00, 0).unwrap(); // timeout: 0 sec 0 usec = poll once
    memory.write_u64(0x1a08, 0).unwrap();
    assert_eq!(call(&mut memory, "select", &[0, 0x1900, 0, 0, 0x1a00]), 0);
    // A datagram arriving makes the server readable.
    assert_eq!(
        call(&mut memory, "sendto", &[client, 0x1800, 2, 0, 0x1200, 16]),
        2
    );
    memory.write_u32(0x1900, 1).unwrap();
    memory.write_u64(0x1908, server).unwrap();
    assert_eq!(call(&mut memory, "select", &[0, 0x1900, 0, 0, 0x1a00]), 1);
    assert_eq!(
        memory.read_u32(0x1900).unwrap(),
        1,
        "one ready handle reported"
    );
    assert_eq!(memory.read_u64(0x1908).unwrap(), server);
    // shutdown requires a connected socket.
    assert_eq!(call(&mut memory, "shutdown", &[server, 2]), SOCKET_ERROR);
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAENOTCONN)
    );
    // Connect the client, then shutdown both directions.
    memory.write_u8(0x1202, 0x13).unwrap();
    memory.write_u8(0x1203, 0x88).unwrap();
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "shutdown", &[client, 1]), 0);
    memory.write_bytes(0x1800, b"xx").unwrap();
    assert_eq!(
        call(&mut memory, "send", &[client, 0x1800, 2, 0]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAESHUTDOWN)
    );
    // setsockopt stores the vacuous options and refuses the rest.
    memory.write_u32(0x1b00, 1).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "setsockopt",
            &[client, 0xffff, 0x20, 0x1b00, 4]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            "setsockopt",
            &[client, 0xffff, 0x9999, 0x1b00, 4]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAENOPROTOOPT)
    );
}

#[cfg(test)]
#[test]
fn wsasocket_adapter_fdisset_and_address_formatting() {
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
    // WSASocketA with zero flags creates; nonzero refuses honestly.
    let handle = call(&mut memory, "WSASocketA", &[2, 2, 17, 0, 0, 0]);
    assert!(handle != INVALID_SOCKET && handle != 0);
    assert_eq!(
        call(&mut memory, "WSASocketA", &[2, 2, 17, 1, 0, 0]),
        INVALID_SOCKET
    );
    // __WSAFDIsSet scans the count-prefixed array.
    memory.write_u32(0x1900, 2).unwrap();
    memory.write_u64(0x1908, 111).unwrap();
    memory.write_u64(0x1910, handle).unwrap();
    assert_eq!(call(&mut memory, "__WSAFDIsSet", &[handle, 0x1900]), 1);
    assert_eq!(call(&mut memory, "__WSAFDIsSet", &[222, 0x1900]), 0);
    // WSAAddressToStringA formats family, dotted decimal and port.
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    memory.write_u32(0x1a00, 64).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAAddressToStringA",
            &[0x1200, 16, 0, 0x1b00, 0x1a00]
        ),
        0
    );
    let mut text = [0; 14];
    memory.read_bytes(0x1b00, &mut text).unwrap();
    assert_eq!(&text, b"127.0.0.1:5000");
    assert_eq!(memory.read_u32(0x1a00).unwrap(), 15);

    // The Unicode form uses WCHAR units, not bytes, and reports the required
    // count even when the capacity is insufficient.
    memory.write_u32(0x1a00, 15).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAAddressToStringW",
            &[0x1200, 16, 0, 0x1c00, 0x1a00]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1a00).unwrap(), 15);
    for (index, unit) in "127.0.0.1:5000".encode_utf16().chain([0]).enumerate() {
        assert_eq!(memory.read_u16(0x1c00 + index as u64 * 2).unwrap(), unit);
    }
    memory.write_u32(0x1a00, 14).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAAddressToStringW",
            &[0x1200, 16, 0, 0x1c00, 0x1a00]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    assert_eq!(memory.read_u32(0x1a00).unwrap(), 15);
    for args in [
        [0x1200, 15, 0, 0x1c00, 0x1a00],
        [0x1200, 16, 1, 0x1c00, 0x1a00],
    ] {
        memory.write_u32(0x1a00, 15).unwrap();
        assert_eq!(
            call(&mut memory, "WSAAddressToStringW", &args),
            SOCKET_ERROR
        );
        assert_eq!(
            call(&mut memory, "WSAGetLastError", &[]),
            u64::from(WSAEINVAL)
        );
    }

    // String-to-address round trips use strict dotted decimal plus optional
    // decimal port in both widths.
    memory.write_bytes(0x1d00, b"127.0.0.1:5000\0").unwrap();
    memory.write_u32(0x1a00, 16).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAStringToAddressA",
            &[0x1d00, 2, 0, 0x1e00, 0x1a00]
        ),
        0
    );
    let mut parsed = [0; 8];
    memory.read_bytes(0x1e00, &mut parsed).unwrap();
    assert_eq!(&parsed[..2], &2_u16.to_le_bytes());
    assert_eq!(&parsed[2..4], &[0x13, 0x88]);
    assert_eq!(&parsed[4..8], &[127, 0, 0, 1]);
    assert_eq!(memory.read_u32(0x1a00).unwrap(), 16);

    for (index, unit) in "127.0.0.1".encode_utf16().chain([0]).enumerate() {
        memory.write_u16(0x1d40 + index as u64 * 2, unit).unwrap();
    }
    memory.write_u32(0x1a00, 16).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAStringToAddressW",
            &[0x1d40, 2, 0, 0x1e00, 0x1a00]
        ),
        0
    );
    memory.read_bytes(0x1e00, &mut parsed).unwrap();
    assert_eq!(&parsed[2..4], &[0, 0], "missing port defaults to zero");
    assert_eq!(&parsed[4..8], &[127, 0, 0, 1]);

    // Byte capacity is enforced before writing and the required size is 16.
    memory.write_u32(0x1a00, 8).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSAStringToAddressW",
            &[0x1d40, 2, 0, 0x1e00, 0x1a00]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    assert_eq!(memory.read_u32(0x1a00).unwrap(), 16);

    for text in [
        b"127.0.0.1:65536\0".as_slice(),
        b"127.0.0.1 junk\0".as_slice(),
        b"127.0.0.1:5000:1\0".as_slice(),
    ] {
        memory.write_bytes(0x1d00, text).unwrap();
        memory.write_u32(0x1a00, 16).unwrap();
        assert_eq!(
            call(
                &mut memory,
                "WSAStringToAddressA",
                &[0x1d00, 2, 0, 0x1e00, 0x1a00]
            ),
            SOCKET_ERROR
        );
        assert_eq!(
            call(&mut memory, "WSAGetLastError", &[]),
            u64::from(WSAEINVAL)
        );
    }
}

#[cfg(test)]
#[test]
fn loopback_name_resolution_round_trips() {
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
    // localhost:80 resolves to one addrinfo over the loopback address.
    memory.write_bytes(0x1100, b"localhost\0").unwrap();
    memory.write_bytes(0x1120, b"80\0").unwrap();
    assert_eq!(
        call(&mut memory, "getaddrinfo", &[0x1100, 0x1120, 0, 0x1140]),
        0
    );
    let info = memory.read_u64(0x1140).unwrap();
    assert_ne!(info, 0);
    assert_eq!(memory.read_u64(info + 4).unwrap() as u32, 2, "AF_INET");
    let sockaddr = memory.read_u64(info + 32).unwrap();
    let port = u16::from(memory.read_u8(sockaddr + 2).unwrap()) * 256
        + u16::from(memory.read_u8(sockaddr + 3).unwrap());
    assert_eq!(port, 80);
    assert_eq!(memory.read_u8(sockaddr + 4).unwrap(), 127);
    // A name that is not the machine's one address is an honest no-name.
    memory.write_bytes(0x1100, b"example.com\0").unwrap();
    assert_ne!(call(&mut memory, "getaddrinfo", &[0x1100, 0, 0, 0x1140]), 0);
    // freeaddrinfo releases the allocation without fault.
    assert_eq!(call(&mut memory, "freeaddrinfo", &[info]), 0);
    // getnameinfo reverses the same sockaddr.
    let mut sa = [0; 16];
    sa[..8].copy_from_slice(&[2, 0, 0x00, 0x50, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &sa).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "getnameinfo",
            &[0x1200, 16, 0x1300, 32, 0x1340, 16, 0]
        ),
        0
    );
    let mut host = [0; 10];
    memory.read_bytes(0x1300, &mut host).unwrap();
    assert_eq!(&host[..10], b"127.0.0.1\0");
    let mut service = [0; 3];
    memory.read_bytes(0x1340, &mut service).unwrap();
    assert_eq!(&service, b"80\0");
    // inet_ntoa formats into reusable storage.
    let first = call(
        &mut memory,
        "inet_ntoa",
        &[u64::from(u32::from_le_bytes([127, 0, 0, 1]))],
    );
    assert_ne!(first, 0);
    let mut text = [0; 10];
    memory.read_bytes(first, &mut text).unwrap();
    assert_eq!(&text[..10], b"127.0.0.1\0");
}

#[cfg(test)]
#[test]
fn loopback_streams_connect_accept_exchange_and_close() {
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
    // Stream sockets create; the listener binds and listens.
    let listener = call(&mut memory, "socket", &[2, 1, 6]);
    assert!(listener != INVALID_SOCKET && listener != 0);
    let client = call(&mut memory, "socket", &[2, 1, 6]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x1F, 0x90, 127, 0, 0, 1]); // port 8080
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[listener, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "listen", &[listener, 4]), 0);
    // connect before listen was impossible; now it pairs and queues.
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    // accept dequeues the server endpoint and reports the client.
    memory.write_u32(0x1300, 16).unwrap();
    let server = call(&mut memory, "accept", &[listener, 0x1400, 0x1300]);
    assert!(server != INVALID_SOCKET && server != 0 && server != client);
    let mut peer = [0; 8];
    memory.read_bytes(0x1400, &mut peer).unwrap();
    assert_eq!(&peer[4..8], &[127, 0, 0, 1]);
    // A second accept on the empty queue is would-block.
    assert_eq!(
        call(&mut memory, "accept", &[listener, 0, 0]),
        INVALID_SOCKET
    );
    // Byte streams flow both ways without datagram boundaries.
    memory.write_bytes(0x1500, b"hello ").unwrap();
    assert_eq!(call(&mut memory, "send", &[client, 0x1500, 6, 0]), 6);
    memory.write_bytes(0x1500, b"stream").unwrap();
    assert_eq!(call(&mut memory, "send", &[client, 0x1500, 6, 0]), 6);
    // Two sends merge into one byte fifo: a 12-byte read gets both.
    assert_eq!(call(&mut memory, "recv", &[server, 0x1600, 12, 0]), 12);
    let mut received = [0; 12];
    memory.read_bytes(0x1600, &mut received).unwrap();
    assert_eq!(&received, b"hello stream");
    // A partial read consumes only what it reads.
    memory.write_bytes(0x1500, b"partial!").unwrap();
    assert_eq!(call(&mut memory, "send", &[client, 0x1500, 8, 0]), 8);
    assert_eq!(call(&mut memory, "recv", &[server, 0x1600, 3, 0]), 3);
    assert_eq!(call(&mut memory, "recv", &[server, 0x1600, 5, 0]), 5);
    // Server-to-client works symmetrically.
    memory.write_bytes(0x1500, b"reply").unwrap();
    assert_eq!(call(&mut memory, "send", &[server, 0x1500, 5, 0]), 5);
    assert_eq!(call(&mut memory, "recv", &[client, 0x1600, 5, 0]), 5);
    // Closing the client signals eof: the server's recv returns zero.
    assert_eq!(call(&mut memory, "closesocket", &[client]), 0);
    assert_eq!(call(&mut memory, "recv", &[server, 0x1600, 5, 0]), 0);
    // Connecting where nothing listens is refused.
    memory.write_bytes(0x1200, &address).unwrap();
    memory.write_u8(0x1202, 0x1F).unwrap();
    memory.write_u8(0x1203, 0x91).unwrap(); // port 8081
    let orphan = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(
        call(&mut memory, "connect", &[orphan, 0x1200, 16]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAECONNREFUSED)
    );
}

