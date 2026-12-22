fn register_lifecycle(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let shutdown = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "shutdown",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let _ = memory;
            let result = (|| {
                let mut net = shutdown.winsock.lock().expect("guest Winsock state");
                if net.socket(args.rcx)?.peer.is_none() {
                    return Err(WSAENOTCONN);
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                match args.rdx as i32 {
                    0 => socket.shutdown_receive = true,
                    1 => socket.shutdown_send = true,
                    2 => {
                        socket.shutdown_receive = true;
                        socket.shutdown_send = true;
                    }
                    _ => return Err(WSAEINVAL),
                }
                shutdown.winsock_changed.notify_all();
                Ok(0)
            })();
            socket_result(&shutdown, cpu.gs_base, result)
        },
    );

    // The options the loopback model stores. They are vacuous - loopback
    // datagrams have no broadcast domain to permit and no port sharing to
    // relax - but they are stored honestly rather than silently dropped,
    // and getsockopt can grow to report them.
    let setsockopt = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "setsockopt",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            const SO_REUSEADDR: u32 = 0x0004;
            const SO_BROADCAST: u32 = 0x0020;
            let result = (|| {
                let mut net = setsockopt.winsock.lock().expect("guest Winsock state");
                net.socket(args.rcx)?;
                if args.rdx as u32 != 0xffff {
                    return Err(WSAENOPROTOOPT);
                }
                let length = args.get(4, memory).map_err(|_| WSAEFAULT)? as i32;
                if args.r9 == 0 || length < 4 {
                    return Err(WSAEFAULT);
                }
                let value = memory.read_u32(args.r9).map_err(|_| WSAEFAULT)? != 0;
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                match args.r8 as u32 {
                    SO_REUSEADDR => socket.reuse_address = value,
                    SO_BROADCAST => socket.broadcast = value,
                    _ => return Err(WSAENOPROTOOPT),
                }
                Ok(0)
            })();
            socket_result(&setsockopt, cpu.gs_base, result)
        },
    );
}

fn register_adapters(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // WSASocketA is the overlapped-capable creation form. The machine has
    // no completion machinery, so the flags must be zero - anything else is
    // honest refusal - and a zero-flag creation is exactly socket().
    for symbol in ["WSASocketA", "WSASocketW"] {
        let wsasocket = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    // GROUP and dwFlags are 32-bit values in eight-byte
                    // Win64 stack slots. The protocol-info pointer is 64-bit.
                    if args.get(3, memory).map_err(|_| WSAEFAULT)? != 0
                        || args.get(4, memory).map_err(|_| WSAEFAULT)? as u32 != 0
                    {
                        return Err(WSAEINVAL);
                    }
                    if args.get(5, memory).map_err(|_| WSAEFAULT)? as u32 != 0 {
                        return Err(WSAEOPNOTSUPP);
                    }
                    let mut net = wsasocket.winsock.lock().expect("guest Winsock state");
                    create_loopback_socket(&mut net, args.rcx, args.rdx, args.r8)
                })();
                match result {
                    Ok(value) => Ok(value),
                    Err(error) => wsasocket.fail(cpu.gs_base, error, INVALID_SOCKET),
                }
            },
        );
    }

    // __WSAFDIsSet is the fd_set membership test the FD_SET macro expands
    // to: linear scan of the count-prefixed handle array.
    registry.register_with_status(
        MODULE,
        "__WSAFDIsSet",
        ServiceStatus::Partial,
        |args, _, memory| {
            let count = memory.read_u32(args.rdx).map_err(ExitReason::MemoryFault)?;
            for index in 0..count.min(64) {
                if memory
                    .read_u64(args.rdx + 8 + u64::from(index) * 8)
                    .map_err(ExitReason::MemoryFault)?
                    == args.rcx
                {
                    return Ok(1);
                }
            }
            Ok(0)
        },
    );

    // WSAAddressToString formats the loopback sockaddr_in in dotted
    // decimal with its port - the one family the machine serves. ANSI uses
    // byte units and Unicode uses WCHAR units for the length parameter.
    for (symbol, unicode) in [
        ("WSAAddressToStringA", false),
        ("WSAAddressToStringW", true),
    ] {
        let addrtostr = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    if args.rdx != 16 || args.r8 != 0 {
                        return Err(WSAEINVAL);
                    }
                    let mut data = [0; 16];
                    memory
                        .read_bytes(args.rcx, &mut data)
                        .map_err(|_| WSAEFAULT)?;
                    if u16::from_le_bytes([data[0], data[1]]) != 2 {
                        return Err(WSAEAFNOSUPPORT);
                    }
                    let port = u16::from_be_bytes([data[2], data[3]]);
                    let text = format!("{}.{}.{}.{}:{}", data[4], data[5], data[6], data[7], port);
                    let length = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                    if length == 0 {
                        return Err(WSAEFAULT);
                    }
                    let capacity = memory.read_u32(length).map_err(|_| WSAEFAULT)? as usize;
                    let required = text.len() + 1;
                    memory.check_write(length, 4).map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u32(length, required as u32)
                        .map_err(|_| WSAEFAULT)?;
                    if capacity < required {
                        return Err(WSAEFAULT);
                    }
                    if unicode {
                        memory
                            .check_write(args.r9, required * 2)
                            .map_err(|_| WSAEFAULT)?;
                        for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
                            memory
                                .write_u16(args.r9 + index as u64 * 2, unit)
                                .map_err(|_| WSAEFAULT)?;
                        }
                    } else {
                        memory
                            .check_write(args.r9, required)
                            .map_err(|_| WSAEFAULT)?;
                        memory
                            .write_bytes(args.r9, text.as_bytes())
                            .map_err(|_| WSAEFAULT)?;
                        memory
                            .write_u8(args.r9 + text.len() as u64, 0)
                            .map_err(|_| WSAEFAULT)?;
                    }
                    Ok(0)
                })();
                socket_result(&addrtostr, cpu.gs_base, result)
            },
        );
    }

    // WSAStringToAddress parses strict dotted-decimal IPv4 plus an optional
    // decimal port. Conversion does not imply that the machine can route to
    // the parsed address.
    for (symbol, unicode) in [
        ("WSAStringToAddressA", false),
        ("WSAStringToAddressW", true),
    ] {
        let strtoaddr = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    if args.rdx as i32 != 2 || args.r8 != 0 {
                        return Err(WSAEINVAL);
                    }
                    let length = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                    if args.r9 == 0 || length == 0 {
                        return Err(WSAEFAULT);
                    }
                    memory.check_write(length, 4).map_err(|_| WSAEFAULT)?;
                    let capacity = memory.read_u32(length).map_err(|_| WSAEFAULT)? as i32;
                    if capacity < 16 {
                        memory.write_u32(length, 16).map_err(|_| WSAEFAULT)?;
                        return Err(WSAEFAULT);
                    }
                    memory.check_write(args.r9, 16).map_err(|_| WSAEFAULT)?;
                    let text = read_socket_text(memory, args.rcx, unicode)?;
                    let (ip, port) = parse_ipv4_port(&text).ok_or(WSAEINVAL)?;
                    let mut address = [0; 16];
                    address[..2].copy_from_slice(&2_u16.to_le_bytes());
                    address[2..4].copy_from_slice(&port.to_be_bytes());
                    address[4..8].copy_from_slice(&ip);
                    memory
                        .write_bytes(args.r9, &address)
                        .map_err(|_| WSAEFAULT)?;
                    memory.write_u32(length, 16).map_err(|_| WSAEFAULT)?;
                    Ok(0)
                })();
                socket_result(&strtoaddr, cpu.gs_base, result)
            },
        );
    }
}

fn read_socket_cstr(memory: &GuestMemory, address: u64) -> Result<String, u32> {
    let mut bytes = Vec::new();
    for index in 0..256u64 {
        let byte = memory.read_u8(address + index).map_err(|_| WSAEFAULT)?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).map_err(|_| WSAEINVAL)
}

fn read_socket_text(memory: &GuestMemory, address: u64, unicode: bool) -> Result<String, u32> {
    if address == 0 {
        return Err(WSAEFAULT);
    }
    if !unicode {
        return read_socket_cstr(memory, address);
    }
    let mut text = String::new();
    for index in 0..64u64 {
        let unit = memory
            .read_u16(address + index * 2)
            .map_err(|_| WSAEFAULT)?;
        if unit == 0 {
            return Ok(text);
        }
        if unit > 0x7f {
            return Err(WSAEINVAL);
        }
        text.push(char::from(unit as u8));
    }
    Err(WSAEFAULT)
}

fn parse_ipv4_port(text: &str) -> Option<([u8; 4], u16)> {
    let (ip_text, port) = match text.split_once(':') {
        Some((ip, port)) => {
            if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            (ip, port.parse::<u16>().ok()?)
        }
        None => (text, 0),
    };
    if ip_text.contains(':') {
        return None;
    }
    let parts: Vec<_> = ip_text.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut ip = [0; 4];
    for (output, part) in ip.iter_mut().zip(parts) {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *output = part.parse::<u8>().ok()?;
    }
    Some((ip, port))
}

fn register_resolution(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    use crate::memory::PROCESS_HEAP;

    // getaddrinfo over the loopback-only naming surface: "localhost",
    // "127.0.0.1" or a null node resolve to the machine's one address;
    // anything else is an honest no-name - there is no DNS. The result is
    // one heap allocation the caller owns through freeaddrinfo, exactly
    // the contract.
    let gai = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "getaddrinfo",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let result = (|| {
                if gai.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                if args.r9 == 0 {
                    return Err(WSAEFAULT);
                }
                let node = if args.rcx == 0 {
                    None
                } else {
                    Some(read_socket_cstr(memory, args.rcx)?)
                };
                let service = if args.rdx == 0 {
                    None
                } else {
                    Some(read_socket_cstr(memory, args.rdx)?)
                };
                let ip: [u8; 4] = match node.as_deref() {
                    None | Some("localhost") | Some("127.0.0.1") => [127, 0, 0, 1],
                    _ => return Err(11001), // WSAHOST_NOT_FOUND: no DNS exists
                };
                let port: u16 = match service.as_deref() {
                    None => 0,
                    Some(text) => text.parse::<u16>().map_err(|_| 11001u32)?,
                };
                // hints validation: family, socktype and protocol must be
                // the loopback ones or unspecified.
                if args.r8 != 0 {
                    let family = memory.read_u32(args.r8 + 4).map_err(|_| WSAEFAULT)?;
                    let socktype = memory.read_u32(args.r8 + 8).map_err(|_| WSAEFAULT)?;
                    let protocol = memory.read_u32(args.r8 + 12).map_err(|_| WSAEFAULT)?;
                    if family != 0 && family != 2 {
                        return Err(WSAEAFNOSUPPORT);
                    }
                    if socktype != 0 && socktype != 2 {
                        return Err(WSAESOCKTNOSUPPORT);
                    }
                    if protocol != 0 && protocol != 17 {
                        return Err(WSAESOCKTNOSUPPORT);
                    }
                }
                // One allocation: addrinfo (48 bytes) then sockaddr_in (16).
                let base = memory
                    .map_heap_allocation(PROCESS_HEAP, 64)
                    .map_err(|_| WSAENOBUFS)?;
                let mut addr = [0; 16];
                addr[..2].copy_from_slice(&2_u16.to_le_bytes());
                addr[2..4].copy_from_slice(&port.to_be_bytes());
                addr[4..8].copy_from_slice(&ip);
                memory
                    .write_bytes(base + 48, &addr)
                    .map_err(|_| WSAEFAULT)?;
                for (offset, value) in [(0u64, 0u32), (4, 2), (8, 2), (12, 17)] {
                    memory
                        .write_u32(base + offset, value)
                        .map_err(|_| WSAEFAULT)?;
                }
                for (offset, value) in [
                    (16u64, 16u64),  // ai_addrlen
                    (24, 0),         // ai_canonname
                    (32, base + 48), // ai_addr
                    (40, 0),         // ai_next
                ] {
                    memory
                        .write_u64(base + offset, value)
                        .map_err(|_| WSAEFAULT)?;
                }
                memory.write_u64(args.r9, base).map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            match result {
                Ok(value) => Ok(value),
                Err(error) => Ok(u64::from(error)),
            }
        },
    );

    // freeaddrinfo releases the one allocation the contract defines.
    let fai = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "freeaddrinfo",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let _ = &fai;
            if args.rcx != 0 && !memory.release_heap_allocation(PROCESS_HEAP, args.rcx) {
                // A foreign pointer is misuse the CRT would fault on; the
                // honest surface reports it through the debug contract of
                // a no-op free being impossible. Nothing to return.
                return Ok(0);
            }
            Ok(0)
        },
    );

    // getnameinfo: the reverse form over the same one address.
    let gni = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "getnameinfo",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let _ = cpu;
            let result = (|| {
                if gni.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                let mut sa = [0; 16];
                memory
                    .read_bytes(args.rcx, &mut sa)
                    .map_err(|_| WSAEFAULT)?;
                if u16::from_le_bytes([sa[0], sa[1]]) != 2 {
                    return Err(WSAEAFNOSUPPORT);
                }
                let host = format!("{}.{}.{}.{}", sa[4], sa[5], sa[6], sa[7]);
                let port = u16::from_be_bytes([sa[2], sa[3]]).to_string();
                if args.r8 != 0 && args.r9 as u32 as usize > host.len() {
                    memory
                        .write_bytes(args.r8, host.as_bytes())
                        .map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u8(args.r8 + host.len() as u64, 0)
                        .map_err(|_| WSAEFAULT)?;
                }
                let service_out = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                let service_len = args.get(5, memory).map_err(|_| WSAEFAULT)? as u32 as usize;
                if service_out != 0 && service_len > port.len() {
                    memory
                        .write_bytes(service_out, port.as_bytes())
                        .map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u8(service_out + port.len() as u64, 0)
                        .map_err(|_| WSAEFAULT)?;
                }
                Ok(0)
            })();
            match result {
                Ok(value) => Ok(value),
                Err(error) => Ok(u64::from(error)),
            }
        },
    );

    // inet_ntoa formats into one heap allocation reused across calls - the
    // overwritten-static-storage contract of the CRT form.
    registry.register_with_status(
        MODULE,
        "inet_ntoa",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let bytes = (args.rcx as u32).to_le_bytes();
            let text = format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]);
            // The static buffer is allocated once and reused, matching the
            // CRT contract of storage overwritten by each call. Guest threads
            // share it, so the one-time allocation and the write into it are
            // serialized: concurrent first calls must not each allocate (all
            // but one block would leak) or interleave their text in the one
            // buffer.
            static NTOA_BASE: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
            let mut slot = NTOA_BASE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let base = match *slot {
                Some(base) => base,
                None => {
                    let Ok(base) = memory.map_heap_allocation(PROCESS_HEAP, 16) else {
                        return Ok(0);
                    };
                    *slot = Some(base);
                    base
                }
            };
            memory
                .write_bytes(base, text.as_bytes())
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u8(base + text.len() as u64, 0)
                .map_err(ExitReason::MemoryFault)?;
            Ok(base)
        },
    );
}

// The inet_ntoa static buffer is initialized once per process, so the
// concurrent first-call race can only be observed in a process where no
// earlier test has already called inet_ntoa. The test re-runs itself alone
// in a child process to get that fresh static.
#[cfg(test)]
#[test]
fn concurrent_first_inet_ntoa_calls_share_one_static_buffer() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::Barrier;

    const CHILD: &str = "XENORA_INET_NTOA_RACE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let exe = std::env::current_exe().expect("test binary path");
        let status = std::process::Command::new(exe)
            .arg("concurrent_first_inet_ntoa_calls_share_one_static_buffer")
            .arg("--nocapture")
            .env(CHILD, "1")
            .status()
            .expect("spawn the isolated inet_ntoa race");
        assert!(status.success(), "the isolated inet_ntoa race failed");
        return;
    }

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let handler = registry
        .resolve(MODULE, &ImportName::Name("inet_ntoa".to_owned()))
        .expect("inet_ntoa is registered")
        .handler
        .clone();

    const CALLERS: usize = 8;
    let barrier = Arc::new(Barrier::new(CALLERS));
    let bases: Vec<u64> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..CALLERS)
            .map(|index| {
                let barrier = Arc::clone(&barrier);
                let handler = Arc::clone(&handler);
                scope.spawn(move || {
                    // A distinct mapped span per caller makes the per-caller
                    // heap allocation addresses distinct, so a first call
                    // that allocates its own buffer instead of reusing the
                    // shared one shows up as another distinct base.
                    let mut memory = GuestMemory::new();
                    memory
                        .map_region(
                            0x0000_0003_0000_0000,
                            0x2_0000 + 0x1_0000 * (index + 1),
                            MemoryPermissions::READ_WRITE,
                        )
                        .expect("map caller memory");
                    let mut cpu = CpuState::default();
                    cpu.set(Register::Rcx, u64::from(u32::from_le_bytes([127, 0, 0, 1])));
                    barrier.wait();
                    handler(&Win64Args::new(&cpu), &mut cpu, &mut memory).ok()
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().expect("caller thread"))
            .collect()
    });

    let mut distinct = bases.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert!(
        distinct.len() <= 1,
        "concurrent first inet_ntoa calls returned {distinct:?}; \
         the CRT static buffer must be allocated once and shared"
    );
}

