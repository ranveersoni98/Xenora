#[cfg(test)]
#[test]
fn wsasend_and_wsarecv_gather_scatter_stream_bytes() {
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
    let wsabuf = |memory: &mut GuestMemory, base: u64, entries: &[(u64, u32)]| {
        for (index, &(pointer, length)) in entries.iter().enumerate() {
            let entry = base + index as u64 * 16;
            memory.write_u32(entry, length).unwrap();
            memory.write_u64(entry + 8, pointer).unwrap();
        }
    };

    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    let listener = call(&mut memory, "socket", &[2, 1, 6]);
    let client = call(&mut memory, "socket", &[2, 1, 6]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x1F, 0x92, 127, 0, 0, 1]); // port 8082
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[listener, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "listen", &[listener, 4]), 0);
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    memory.write_u32(0x1300, 16).unwrap();
    let server = call(&mut memory, "accept", &[listener, 0, 0x1300]);

    memory.write_bytes(0x1500, b"hel").unwrap();
    memory.write_bytes(0x1520, b"lo stream").unwrap();
    wsabuf(&mut memory, 0x1700, &[(0x1500, 3), (0, 0), (0x1520, 9)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 3, 0x1800, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 12);

    wsabuf(&mut memory, 0x1780, &[(0x1900, 5), (0x1910, 7)]);
    memory.write_u32(0x1840, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 12);
    assert_eq!(memory.read_u32(0x1840).unwrap(), 0);
    let mut first = [0; 5];
    let mut second = [0; 7];
    memory.read_bytes(0x1900, &mut first).unwrap();
    memory.read_bytes(0x1910, &mut second).unwrap();
    assert_eq!(&first, b"hello");
    assert_eq!(&second, b" stream");

    // Zero-length gathers complete without making the peer readable.
    wsabuf(&mut memory, 0x1700, &[(0, 0)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEWOULDBLOCK)
    );

    // A full flow-control window accepts only the room that remains.
    memory.write_bytes(0x1500, &[0x5a; 1024]).unwrap();
    assert_eq!(call(&mut memory, "send", &[client, 0x1500, 10, 0]), 10);
    for index in 0..64_u64 {
        let entry = 0x1700 + index * 16;
        memory.write_u32(entry, 1024).unwrap();
        memory.write_u64(entry + 8, 0x1500).unwrap();
    }
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 64, 0x1800, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), STREAM_WINDOW as u32 - 10);
}

#[cfg(test)]
#[test]
fn wsasend_and_wsarecv_preserve_datagram_boundaries() {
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
    let wsabuf = |memory: &mut GuestMemory, base: u64, entries: &[(u64, u32)]| {
        for (index, &(pointer, length)) in entries.iter().enumerate() {
            let entry = base + index as u64 * 16;
            memory.write_u32(entry, length).unwrap();
            memory.write_u64(entry + 8, pointer).unwrap();
        }
    };

    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    let server = call(&mut memory, "socket", &[2, 2, 17]);
    let client = call(&mut memory, "socket", &[2, 2, 17]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[server, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);

    memory.write_bytes(0x1500, b"pi").unwrap();
    memory.write_bytes(0x1510, b"ng").unwrap();
    memory.write_bytes(0x1520, b"!").unwrap();
    wsabuf(
        &mut memory,
        0x1700,
        &[(0x1500, 2), (0, 0), (0x1510, 2), (0x1520, 1)],
    );
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 4, 0x1800, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 5);
    wsabuf(
        &mut memory,
        0x1780,
        &[(0x1900, 2), (0x1910, 2), (0x1920, 2)],
    );
    memory.write_u32(0x1840, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1780, 3, 0x1800, 0x1840, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 5);
    assert_eq!(memory.read_u32(0x1840).unwrap(), 0);
    let mut first = [0; 2];
    let mut middle = [0; 2];
    let mut last = [0; 1];
    memory.read_bytes(0x1900, &mut first).unwrap();
    memory.read_bytes(0x1910, &mut middle).unwrap();
    memory.read_bytes(0x1920, &mut last).unwrap();
    assert_eq!(&first, b"pi");
    assert_eq!(&middle, b"ng");
    assert_eq!(&last, b"!");

    // Truncation copies the prefix, discards the datagram remainder and
    // reports WSAEMSGSIZE rather than blending bytes into the next datagram.
    memory.write_bytes(0x1500, b"abcdef").unwrap();
    wsabuf(&mut memory, 0x1700, &[(0x1500, 6)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        0
    );
    wsabuf(&mut memory, 0x1780, &[(0x1900, 2), (0x1910, 1)]);
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEMSGSIZE)
    );
    memory.read_bytes(0x1900, &mut first).unwrap();
    memory.read_bytes(0x1910, &mut last[..1]).unwrap();
    assert_eq!(&first, b"ab");
    assert_eq!(&last[..1], b"c");
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEWOULDBLOCK)
    );

    // A zero-length datagram remains a boundary and completes with zero bytes.
    wsabuf(&mut memory, 0x1700, &[(0, 0)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 0);
}

#[cfg(test)]
#[test]
fn wsasend_and_wsarecv_reject_unsupported_forms_and_bad_inputs() {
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
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    memory.write_bytes(0x1500, b"x").unwrap();
    memory.write_u32(0x1700, 1).unwrap();
    memory.write_u64(0x1708, 0x1500).unwrap();
    memory.write_u32(0x1840, 0).unwrap();

    for (symbol, args, error) in [
        (
            "WSASend",
            [client, 0x1700, 1, 0x1800, 1, 0, 0],
            WSAEOPNOTSUPP,
        ),
        (
            "WSASend",
            [client, 0x1700, 1, 0x1800, 0, 1, 0],
            WSAEOPNOTSUPP,
        ),
        (
            "WSASend",
            [client, 0x1700, 1, 0x1800, 0, 0, 1],
            WSAEOPNOTSUPP,
        ),
        ("WSASend", [client, 0x1700, 0, 0x1800, 0, 0, 0], WSAEINVAL),
        ("WSASend", [client, 0x1700, 65, 0x1800, 0, 0, 0], WSAEINVAL),
        ("WSASend", [client, 0, 1, 0x1800, 0, 0, 0], WSAEFAULT),
        ("WSASend", [client, 0x1700, 1, 0, 0, 0, 0], WSAEFAULT),
        ("WSARecv", [server, 0x1700, 1, 0x1800, 0, 0, 0], WSAEFAULT),
    ] {
        assert_eq!(
            call(&mut memory, symbol, &args),
            SOCKET_ERROR,
            "{symbol} {args:?}"
        );
        assert_eq!(call(&mut memory, "WSAGetLastError", &[]), u64::from(error));
    }

    memory.write_u32(0x1840, 1).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1700, 1, 0x1800, 0x1840, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEOPNOTSUPP)
    );
    memory.write_u32(0x1840, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[server, 0x1700, 1, 0x1800, 0x1840, 1, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEOPNOTSUPP)
    );

    memory.write_u32(0x1700, 1).unwrap();
    memory.write_u64(0x1708, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    memory.write_u64(0x1708, 0x1500).unwrap();
    assert_eq!(
        call(&mut memory, "WSASend", &[9999, 0x1700, 1, 0x1800, 0, 0, 0]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAENOTSOCK)
    );

    assert_eq!(call(&mut memory, "shutdown", &[client, 1]), 0);
    memory.write_u64(0x1708, 0x1500).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAESHUTDOWN)
    );
    assert_eq!(call(&mut memory, "shutdown", &[client, 0]), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[client, 0x1700, 1, 0x1800, 0x1840, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAESHUTDOWN)
    );
}

#[cfg(test)]
#[test]
fn wsasendto_and_wsarecvfrom_gather_scatter_loopback_datagrams() {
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
    let wsabuf = |memory: &mut GuestMemory, base: u64, entries: &[(u64, u32)]| {
        for (index, &(pointer, length)) in entries.iter().enumerate() {
            let entry = base + index as u64 * 16;
            memory.write_u32(entry, length).unwrap();
            memory.write_u64(entry + 8, pointer).unwrap();
        }
    };

    assert_eq!(call(&mut memory, "WSAStartup", &[0x0202, 0x1000]), 0);
    let server = call(&mut memory, "socket", &[2, 2, 17]);
    let client = call(&mut memory, "socket", &[2, 2, 17]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, "bind", &[server, 0x1200, 16]), 0);

    memory.write_bytes(0x1500, b"pi").unwrap();
    memory.write_bytes(0x1510, b"ng").unwrap();
    memory.write_bytes(0x1520, b"!").unwrap();
    wsabuf(
        &mut memory,
        0x1700,
        &[(0x1500, 2), (0, 0), (0x1510, 2), (0x1520, 1)],
    );
    // The unbound client auto-binds an ephemeral port on its first send.
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 4, 0x1800, 0, 0x1200, 16, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 5);

    wsabuf(
        &mut memory,
        0x1780,
        &[(0x1900, 2), (0x1910, 2), (0x1920, 2)],
    );
    memory.write_u32(0x1840, 0).unwrap();
    memory.write_u32(0x1a20, 16).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1780, 3, 0x1800, 0x1840, 0x1a00, 0x1a20, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 5);
    assert_eq!(memory.read_u32(0x1840).unwrap(), 0);
    assert_eq!(memory.read_u32(0x1a20).unwrap(), 16);
    let mut first = [0; 2];
    let mut middle = [0; 2];
    let mut last = [0; 1];
    memory.read_bytes(0x1900, &mut first).unwrap();
    memory.read_bytes(0x1910, &mut middle).unwrap();
    memory.read_bytes(0x1920, &mut last).unwrap();
    assert_eq!(&first, b"pi");
    assert_eq!(&middle, b"ng");
    assert_eq!(&last, b"!");
    let mut source = [0; 8];
    memory.read_bytes(0x1a00, &mut source).unwrap();
    assert_eq!(&source[..2], &2_u16.to_le_bytes());
    assert_eq!(&source[4..8], &[127, 0, 0, 1]);
    let source_port = u16::from_be_bytes([source[2], source[3]]);
    assert!(source_port >= 49152, "auto-bound ephemeral source");

    // A null destination uses the connected peer; a null source output is allowed.
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    memory.write_bytes(0x1500, b"connected").unwrap();
    wsabuf(&mut memory, 0x1700, &[(0x1500, 9)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 9);
    wsabuf(&mut memory, 0x1780, &[(0x1900, 9)]);
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1780, 1, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 9);
    let mut connected = [0; 9];
    memory.read_bytes(0x1900, &mut connected).unwrap();
    assert_eq!(&connected, b"connected");

    // A zero-length datagram remains a real datagram boundary.
    wsabuf(&mut memory, 0x1700, &[(0, 0)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1780, 1, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 0);

    // Truncation copies the prefix, discards the remainder and never blends
    // the next datagram into this receive.
    memory.write_bytes(0x1500, b"abcdef").unwrap();
    wsabuf(&mut memory, 0x1700, &[(0x1500, 6)]);
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0, 0, 0]
        ),
        0
    );
    wsabuf(&mut memory, 0x1780, &[(0x1900, 2), (0x1910, 1)]);
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEMSGSIZE)
    );
    memory.read_bytes(0x1900, &mut first).unwrap();
    memory.read_bytes(0x1910, &mut last).unwrap();
    assert_eq!(&first, b"ab");
    assert_eq!(&last, b"c");
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1780, 2, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEWOULDBLOCK)
    );
}

#[cfg(test)]
#[test]
fn wsasendto_and_wsarecvfrom_reject_bad_forms_without_losing_datagrams() {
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
    memory.write_bytes(0x1500, b"x").unwrap();
    memory.write_u32(0x1700, 1).unwrap();
    memory.write_u64(0x1708, 0x1500).unwrap();
    memory.write_u32(0x1840, 0).unwrap();

    // Null destinations require a connected datagram socket.
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAENOTCONN)
    );
    // Non-loopback destinations and short addresses are rejected exactly.
    memory.write_u8(0x1204, 192).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0x1200, 16, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEACCES)
    );
    memory.write_u8(0x1204, 127).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0x1200, 15, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );

    for (args, error) in [
        (
            [client, 0x1700, 1, 0x1800, 1, 0x1200, 16, 0, 0],
            WSAEOPNOTSUPP,
        ),
        (
            [client, 0x1700, 1, 0x1800, 0, 0x1200, 16, 1, 0],
            WSAEOPNOTSUPP,
        ),
        (
            [client, 0x1700, 1, 0x1800, 0, 0x1200, 16, 0, 1],
            WSAEOPNOTSUPP,
        ),
        ([client, 0x1700, 0, 0x1800, 0, 0x1200, 16, 0, 0], WSAEINVAL),
        ([client, 0x1700, 1, 0, 0, 0x1200, 16, 0, 0], WSAEFAULT),
    ] {
        assert_eq!(call(&mut memory, "WSASendTo", &args), SOCKET_ERROR);
        assert_eq!(call(&mut memory, "WSAGetLastError", &[]), u64::from(error));
    }

    // The addressed forms are datagram-only in this bounded implementation.
    let stream = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[stream, 0x1700, 1, 0x1800, 0, 0x1200, 16, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEOPNOTSUPP)
    );
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[stream, 0x1700, 1, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEOPNOTSUPP)
    );

    // Queue one datagram, then prove a too-small source-address output does
    // not consume it.
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0x1200, 16, 0, 0]
        ),
        0
    );
    memory.write_u32(0x1a20, 8).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1700, 1, 0x1800, 0x1840, 0x1a00, 0x1a20, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    memory.write_u32(0x1a20, 16).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1700, 1, 0x1800, 0x1840, 0x1a00, 0x1a20, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 1);
    assert_eq!(memory.read_u32(0x1a20).unwrap(), 16);

    // Unsupported receive forms fail before consuming anything.
    memory.write_u32(0x1840, 1).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1700, 1, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEOPNOTSUPP)
    );
    memory.write_u32(0x1840, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[server, 0x1700, 1, 0x1800, 0x1840, 0, 0, 1, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEOPNOTSUPP)
    );

    // Shutdown state is honored in both directions on a connected socket.
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "shutdown", &[client, 1]), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSASendTo",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAESHUTDOWN)
    );
    assert_eq!(call(&mut memory, "shutdown", &[client, 0]), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSARecvFrom",
            &[client, 0x1700, 1, 0x1800, 0x1840, 0, 0, 0, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAESHUTDOWN)
    );
}

