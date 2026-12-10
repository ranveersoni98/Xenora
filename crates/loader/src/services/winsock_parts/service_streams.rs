fn register_service_lookup(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // getservbyname resolves a service name and protocol to its port from
    // the services database. The machine carries the standard Internet
    // assignment table the way Windows ships system32\\drivers\\etc\\services:
    // a fixed, documented list. An unknown name is an honest null. busybox
    // binds the import for its networking applets; callers that never look
    // a service up are undisturbed. Ports leave in network byte order, per
    // the documented contract.
    let lookup = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "getservbyname",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            use crate::memory::PROCESS_HEAP;
            let fail = |error: u32| {
                let _ = lookup.fail(cpu.gs_base, error, 0);
                Ok(0)
            };
            if lookup.winsock.lock().expect("guest Winsock state").refs == 0 {
                return fail(WSANOTINITIALISED);
            }
            let name_ptr = args.rcx;
            let proto_ptr = args.rdx;
            if name_ptr == 0 {
                return fail(WSAEFAULT);
            }
            // Read the name byte by byte, case-insensitively compared.
            let mut name = Vec::new();
            for offset in 0..32u64 {
                let mut one = [0u8; 1];
                if memory.read_bytes(name_ptr + offset, &mut one).is_err() {
                    return fail(WSAEFAULT);
                }
                if one[0] == 0 {
                    break;
                }
                name.push(one[0].to_ascii_lowercase());
            }
            let mut proto = Vec::new();
            if proto_ptr != 0 {
                for offset in 0..8u64 {
                    let mut one = [0u8; 1];
                    if memory.read_bytes(proto_ptr + offset, &mut one).is_err() {
                        return fail(WSAEFAULT);
                    }
                    if one[0] == 0 {
                        break;
                    }
                    proto.push(one[0].to_ascii_lowercase());
                }
            }
            let found = SERVICES.iter().find(|(service, _, transport)| {
                let service_name: Vec<u8> = service
                    .iter()
                    .take_while(|byte| **byte != 0)
                    .copied()
                    .collect();
                let transport_name: Vec<u8> = transport
                    .iter()
                    .take_while(|byte| **byte != 0)
                    .copied()
                    .collect();
                service_name == name && (proto.is_empty() || transport_name == proto)
            });
            let Some((service, port, transport)) = found else {
                return fail(11001); // WSANO_DATA: no such service is known.
            };
            // servent: name ptr, aliases ptr, port (u16 at +16), proto ptr (+24).
            let base = match memory.map_heap_allocation(PROCESS_HEAP, 80) {
                Ok(base) => base,
                Err(_) => return fail(WSAENOBUFS),
            };
            let write = memory.write_bytes(base + 32, service);
            if write.is_err() {
                return fail(WSAEFAULT);
            }
            if memory.write_bytes(base + 48, transport).is_err() {
                return fail(WSAEFAULT);
            }
            if memory.write_u64(base, base + 32).is_err() // s_name
                || memory.write_u64(base + 8, 0).is_err() // s_aliases: none
                || memory.write_u16(base + 16, port.to_be()).is_err() // network order
                || memory.write_u64(base + 24, base + 48).is_err()
            {
                return fail(WSAEFAULT);
            }
            Ok(base)
        },
    );
}

fn accept_loopback(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    handle: u64,
    address: u64,
    address_len: u64,
) -> Result<u64, u32> {
    let mut net = state.winsock.lock().expect("guest Winsock state");
    if net.socket(handle)?.listening.is_none() {
        return Err(WSAEINVAL);
    }
    if address != 0 {
        if address_len == 0 {
            return Err(WSAEFAULT);
        }
        let capacity = memory.read_u32(address_len).map_err(|_| WSAEFAULT)? as i32;
        if capacity < 16 {
            return Err(WSAEFAULT);
        }
        memory.check_write(address, 16).map_err(|_| WSAEFAULT)?;
        memory.check_write(address_len, 4).map_err(|_| WSAEFAULT)?;
    }
    let socket = net.sockets.get_mut(&handle).expect("validated socket");
    let server = socket.backlog.pop_front().ok_or(WSAEWOULDBLOCK)?;
    state.winsock_changed.notify_all();
    if address != 0 {
        let client_port = net
            .sockets
            .get(&server)
            .and_then(|endpoint| endpoint.stream_peer)
            .and_then(|client| net.sockets.get(&client))
            .and_then(|client| client.port)
            .unwrap_or(0);
        let mut bytes = [0; 16];
        bytes[..2].copy_from_slice(&2_u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&client_port.to_be_bytes());
        bytes[4..8].copy_from_slice(&[127, 0, 0, 1]);
        memory.write_bytes(address, &bytes).map_err(|_| WSAEFAULT)?;
        memory.write_u32(address_len, 16).map_err(|_| WSAEFAULT)?;
    }
    Ok(server)
}

fn register_streams(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // listen marks a bound stream socket with its backlog limit. The queue
    // is real: connect enqueues, accept dequeues, in order.
    let listen = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "listen",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let _ = memory;
            let result = (|| {
                let mut net = listen.winsock.lock().expect("guest Winsock state");
                let socket = net.socket(args.rcx)?;
                if !socket.stream {
                    return Err(WSAEOPNOTSUPP);
                }
                if socket.port.is_none() {
                    return Err(WSAEINVAL);
                }
                if socket.stream_peer.is_some() {
                    return Err(WSAEINVAL);
                }
                let backlog = (args.rdx as i32).clamp(1, 16) as usize;
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                socket.listening = Some(backlog);
                listen.winsock_changed.notify_all();
                Ok(0)
            })();
            socket_result(&listen, cpu.gs_base, result)
        },
    );

    // accept dequeues the oldest pending server endpoint, reporting the
    // client address when asked.
    let accept = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "accept",
        ServiceStatus::Partial,
        move |args, cpu, memory| match accept_loopback(&accept, memory, args.rcx, args.rdx, args.r8)
        {
            Ok(value) => Ok(value),
            Err(error) => accept.fail(cpu.gs_base, error, INVALID_SOCKET),
        },
    );

    let wsa_accept = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAAccept",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                if args.r9 != 0 || args.get(4, memory).map_err(|_| WSAEFAULT)? != 0 {
                    return Err(WSAEINVAL);
                }
                accept_loopback(&wsa_accept, memory, args.rcx, args.rdx, args.r8)
            })();
            match result {
                Ok(value) => Ok(value),
                Err(error) => wsa_accept.fail(cpu.gs_base, error, INVALID_SOCKET),
            }
        },
    );
}

fn register_datagrams(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let sendto = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "sendto",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let mut net = sendto.winsock.lock().expect("guest Winsock state");
            let result = (|| {
                let length = args.r8 as i32;
                if length < 0 || args.r9 as u32 != 0 {
                    return Err(WSAEINVAL);
                }
                let length = length as usize;
                if length > MAX_DATAGRAM {
                    return Err(WSAEMSGSIZE);
                }
                // The destination is explicit: an absent address is the
                // connected form, which send already serves.
                if args.get(4, memory).map_err(|_| WSAEFAULT)? == 0 {
                    return Err(WSAEINVAL);
                }
                let peer = loopback_port(memory, args.get(4, memory).map_err(|_| WSAEFAULT)?, {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        args.get(5, memory).map_err(|_| WSAEFAULT)? as u32
                    }
                })?;
                // An unbound socket auto-binds an ephemeral port, as the
                // real stack does on its first send.
                if net.socket(args.rcx)?.port.is_none() {
                    let port = net.port(0)?;
                    net.sockets
                        .get_mut(&args.rcx)
                        .expect("validated socket")
                        .port = Some(port);
                }
                let source = net.socket(args.rcx)?.port.expect("bound above");
                let mut data = vec![0; length];
                if length != 0 {
                    memory
                        .read_bytes(args.rdx, &mut data)
                        .map_err(|_| WSAEFAULT)?;
                }
                queue_loopback_datagram(&sendto, &mut net, source, peer, data)?;
                Ok(length as u64)
            })();
            socket_result(&sendto, cpu.gs_base, result)
        },
    );

    let recvfrom = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "recvfrom",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let mut net = recvfrom.winsock.lock().expect("guest Winsock state");
            let result = (|| {
                if net.socket(args.rcx)?.port.is_none() {
                    return Err(WSAEINVAL);
                }
                let length = args.r8 as i32;
                if length < 0 || args.r9 as u32 != 0 {
                    return Err(WSAEINVAL);
                }
                let source_address = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                let source_length = args.get(5, memory).map_err(|_| WSAEFAULT)?;
                if source_address != 0 {
                    if source_length == 0 {
                        return Err(WSAEFAULT);
                    }
                    let capacity = memory.read_u32(source_length).map_err(|_| WSAEFAULT)? as i32;
                    if capacity < 16 {
                        return Err(WSAEFAULT);
                    }
                    memory
                        .check_write(source_address, 16)
                        .map_err(|_| WSAEFAULT)?;
                    memory
                        .check_write(source_length, 4)
                        .map_err(|_| WSAEFAULT)?;
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                let (source, data) = socket.pending.front().ok_or(WSAEWOULDBLOCK)?;
                let (source, copied) = (*source, (length as usize).min(data.len()));
                if copied != 0 {
                    memory
                        .write_bytes(args.rdx, &data[..copied])
                        .map_err(|_| WSAEFAULT)?;
                }
                let truncated = copied < data.len();
                socket.pending.pop_front();
                recvfrom.winsock_changed.notify_all();
                // The source address reports where the datagram came from
                // when the caller asked for it.
                write_loopback_source(memory, source_address, source_length, source)?;
                if truncated {
                    return Err(WSAEMSGSIZE);
                }
                Ok(copied as u64)
            })();
            socket_result(&recvfrom, cpu.gs_base, result)
        },
    );
}

fn register_host_identity(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let hostname = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "gethostname",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                if hostname.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                // The machine has one fixed name on its simulated LAN.
                let name = b"XENORA\0";
                if (args.rdx as i32) < name.len() as i32 {
                    return Err(WSAEFAULT);
                }
                memory.write_bytes(args.rcx, name).map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            socket_result(&hostname, cpu.gs_base, result)
        },
    );

    // inet_addr is the legacy parse-only form: decimal/octal/hexadecimal
    // numbers in one to four classful parts, or 255.255.255.255 on failure.
    let inet = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "inet_addr",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let _ = &inet;
            let mut bytes = Vec::new();
            for len in 0..64u64 {
                let byte = memory
                    .read_u8(args.rcx + len)
                    .map_err(ExitReason::MemoryFault)?;
                if byte == 0 {
                    break;
                }
                bytes.push(byte);
                if len == 63 {
                    return Ok(u64::from(u32::MAX));
                }
            }
            let units: Vec<u16> = bytes.iter().map(|byte| u16::from(*byte)).collect();
            match super::network::parse_ipv4_legacy_exact(&units) {
                Some(bytes) => Ok(u64::from(u32::from_le_bytes(bytes))),
                None => Ok(u64::from(u32::MAX)),
            }
        },
    );
}

