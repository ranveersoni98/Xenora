// select uses the Winsock fd_set layout: a u32 count followed by the socket
// handles at offset 8, filtered in place. Readiness mirrors WSAPoll.
fn register_select(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    const MAX_SELECT_MS: u64 = 1_000;
    const FD_SETSIZE: usize = 64;

    let select_state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "select",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let mut net = select_state.winsock.lock().expect("guest Winsock state");
                if net.refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                let read_set = args.rdx;
                let write_set = args.r8;
                if read_set == 0 && write_set == 0 {
                    return Err(WSAEINVAL);
                }
                // The timeout is seconds and microseconds, null meaning
                // infinite - which the single-executor machine caps like
                // WSAPoll does rather than deadlocking the guest.
                let mut timeout_ms = MAX_SELECT_MS;
                let timeout_address = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                if timeout_address != 0 {
                    let seconds = memory.read_u64(timeout_address).map_err(|_| WSAEFAULT)?;
                    let micros = memory
                        .read_u64(timeout_address + 8)
                        .map_err(|_| WSAEFAULT)?;
                    timeout_ms = (seconds * 1_000 + micros / 1_000).min(MAX_SELECT_MS);
                }
                let read_handles = |memory: &GuestMemory| -> Result<Vec<u64>, u32> {
                    if read_set == 0 {
                        return Ok(Vec::new());
                    }
                    let count = memory.read_u32(read_set).map_err(|_| WSAEFAULT)? as usize;
                    if count > FD_SETSIZE {
                        return Err(WSAEINVAL);
                    }
                    let mut handles = Vec::with_capacity(count);
                    for index in 0..count {
                        handles.push(
                            memory
                                .read_u64(read_set + 8 + index as u64 * 8)
                                .map_err(|_| WSAEFAULT)?,
                        );
                    }
                    Ok(handles)
                };
                let write_handles = |memory: &GuestMemory| -> Result<Vec<u64>, u32> {
                    if write_set == 0 {
                        return Ok(Vec::new());
                    }
                    let count = memory.read_u32(write_set).map_err(|_| WSAEFAULT)? as usize;
                    if count > FD_SETSIZE {
                        return Err(WSAEINVAL);
                    }
                    let mut handles = Vec::with_capacity(count);
                    for index in 0..count {
                        handles.push(
                            memory
                                .read_u64(write_set + 8 + index as u64 * 8)
                                .map_err(|_| WSAEFAULT)?,
                        );
                    }
                    Ok(handles)
                };
                let reads = read_handles(memory)?;
                let writes = write_handles(memory)?;
                if read_set != 0 {
                    memory
                        .check_write(read_set, 8 + reads.len() * 8)
                        .map_err(|_| WSAEFAULT)?;
                }
                if write_set != 0 {
                    memory
                        .check_write(write_set, 8 + writes.len() * 8)
                        .map_err(|_| WSAEFAULT)?;
                }
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                let (ready_reads, ready_writes) = loop {
                    let readable = |net: &Winsock, handle: u64| {
                        net.sockets.get(&handle).is_some_and(|socket| {
                            !socket.pending.is_empty() && !socket.shutdown_receive
                        })
                    };
                    let writable = |net: &Winsock, handle: u64| {
                        net.sockets.get(&handle).is_some_and(|socket| {
                            !socket.shutdown_send
                                && socket.peer.is_none_or(|peer| {
                                    !net.sockets.values().any(|target| {
                                        target.port == Some(peer)
                                            && target.pending.len() == MAX_PENDING_DATAGRAMS
                                    })
                                })
                        })
                    };
                    let ready_reads: Vec<u64> = reads
                        .iter()
                        .copied()
                        .filter(|&h| readable(&net, h))
                        .collect();
                    let ready_writes: Vec<u64> = writes
                        .iter()
                        .copied()
                        .filter(|&h| writable(&net, h))
                        .collect();
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !ready_reads.is_empty() || !ready_writes.is_empty() || remaining.is_zero() {
                        break (ready_reads, ready_writes);
                    }
                    (net, _) = select_state
                        .winsock_changed
                        .wait_timeout(net, remaining)
                        .expect("guest Winsock state");
                };
                // Each set reports only its ready sockets, in place.
                if read_set != 0 {
                    memory
                        .write_u32(read_set, ready_reads.len() as u32)
                        .map_err(|_| WSAEFAULT)?;
                    for (index, handle) in ready_reads.iter().enumerate() {
                        memory
                            .write_u64(read_set + 8 + index as u64 * 8, *handle)
                            .map_err(|_| WSAEFAULT)?;
                    }
                }
                if write_set != 0 {
                    memory
                        .write_u32(write_set, ready_writes.len() as u32)
                        .map_err(|_| WSAEFAULT)?;
                    for (index, handle) in ready_writes.iter().enumerate() {
                        memory
                            .write_u64(write_set + 8 + index as u64 * 8, *handle)
                            .map_err(|_| WSAEFAULT)?;
                    }
                }
                Ok((ready_reads.len() + ready_writes.len()) as u64)
            })();
            socket_result(&select_state, cpu.gs_base, result)
        },
    );
}

fn register_socket_names(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (symbol, peer) in [("getsockname", false), ("getpeername", true)] {
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    let net = state.winsock.lock().expect("guest Winsock state");
                    let socket = net.socket(args.rcx)?;
                    let port = if peer {
                        socket.peer.ok_or(WSAENOTCONN)?
                    } else {
                        socket.port.ok_or(WSAEINVAL)?
                    };
                    if args.rdx == 0 || args.r8 == 0 {
                        return Err(WSAEFAULT);
                    }
                    let length = memory.read_u32(args.r8).map_err(|_| WSAEFAULT)? as i32;
                    let mut address = [0; 16];
                    if length < address.len() as i32 {
                        return Err(WSAEFAULT);
                    }
                    memory
                        .check_write(args.rdx, address.len())
                        .map_err(|_| WSAEFAULT)?;
                    memory.check_write(args.r8, 4).map_err(|_| WSAEFAULT)?;
                    address[..2].copy_from_slice(&2_u16.to_le_bytes());
                    address[2..4].copy_from_slice(&port.to_be_bytes());
                    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
                    memory
                        .write_bytes(args.rdx, &address)
                        .map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u32(args.r8, address.len() as u32)
                        .map_err(|_| WSAEFAULT)?;
                    Ok(0)
                })();
                socket_result(&state, cpu.gs_base, result)
            },
        );
    }

    let byport = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "getservbyport",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            use crate::memory::PROCESS_HEAP;
            let fail = |error: u32| {
                let _ = byport.fail(cpu.gs_base, error, 0);
                Ok(0)
            };
            if byport.winsock.lock().expect("guest Winsock state").refs == 0 {
                return fail(WSANOTINITIALISED);
            }
            let port = u16::from_be(args.rcx as u16);
            let proto_ptr = args.rdx;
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
            let found = SERVICES.iter().find(|(_, service_port, transport)| {
                *service_port == port
                    && (proto.is_empty()
                        || transport
                            .iter()
                            .take_while(|byte| **byte != 0)
                            .copied()
                            .eq(proto.iter().copied()))
            });
            let Some((service, port, transport)) = found else {
                return fail(11001);
            };
            let base = match memory.map_heap_allocation(PROCESS_HEAP, 80) {
                Ok(base) => base,
                Err(_) => return fail(WSAENOBUFS),
            };
            if memory.write_bytes(base + 32, service).is_err()
                || memory.write_bytes(base + 48, transport).is_err()
                || memory.write_u64(base, base + 32).is_err()
                || memory.write_u64(base + 8, 0).is_err()
                || memory.write_u16(base + 16, port.to_be()).is_err()
                || memory.write_u64(base + 24, base + 48).is_err()
            {
                return fail(WSAEFAULT);
            }
            Ok(base)
        },
    );

    for (symbol, by_name) in [("getprotobyname", true), ("getprotobynumber", false)] {
        let lookup = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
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
                let found = if by_name {
                    if args.rcx == 0 {
                        return fail(WSAEFAULT);
                    }
                    let mut name = Vec::new();
                    for offset in 0..16u64 {
                        let byte = memory.read_u8(args.rcx + offset).map_err(|_| WSAEFAULT);
                        let Ok(byte) = byte else {
                            return fail(WSAEFAULT);
                        };
                        if byte == 0 {
                            break;
                        }
                        name.push(byte.to_ascii_lowercase());
                    }
                    PROTOCOLS.iter().find(|(proto, _)| {
                        proto
                            .iter()
                            .take_while(|byte| **byte != 0)
                            .copied()
                            .eq(name.iter().copied())
                    })
                } else {
                    PROTOCOLS
                        .iter()
                        .find(|(_, number)| *number == args.rcx as u16)
                };
                let Some((proto, number)) = found else {
                    return fail(11001);
                };
                let base = match memory.map_heap_allocation(PROCESS_HEAP, 48) {
                    Ok(base) => base,
                    Err(_) => return fail(WSAENOBUFS),
                };
                if memory.write_bytes(base + 24, proto).is_err()
                    || memory.write_u64(base, base + 24).is_err()
                    || memory.write_u64(base + 8, 0).is_err()
                    || memory.write_u16(base + 16, *number).is_err()
                {
                    return fail(WSAEFAULT);
                }
                Ok(base)
            },
        );
    }
}

fn register_socket_options(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    const SOL_SOCKET: u32 = 0xffff;
    const SO_TYPE: u32 = 0x1008;
    const SO_MAX_MSG_SIZE: u32 = 0x2003;
    const SOCK_DGRAM: u32 = 2;

    let state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "getsockopt",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let net = state.winsock.lock().expect("guest Winsock state");
                net.socket(args.rcx)?;
                let value = match (args.rdx as u32, args.r8 as u32) {
                    (SOL_SOCKET, SO_TYPE) => SOCK_DGRAM,
                    (SOL_SOCKET, SO_MAX_MSG_SIZE) => MAX_DATAGRAM as u32,
                    _ => return Err(WSAENOPROTOOPT),
                };
                let length = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                if args.r9 == 0 || length == 0 {
                    return Err(WSAEFAULT);
                }
                if (memory.read_u32(length).map_err(|_| WSAEFAULT)? as i32) < 4 {
                    return Err(WSAEFAULT);
                }
                memory.check_write(args.r9, 4).map_err(|_| WSAEFAULT)?;
                memory.check_write(length, 4).map_err(|_| WSAEFAULT)?;
                memory.write_u32(args.r9, value).map_err(|_| WSAEFAULT)?;
                memory.write_u32(length, 4).map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            socket_result(&state, cpu.gs_base, result)
        },
    );
}

fn register_poll(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    const MAX_POLL_MS: i32 = 1_000;
    const POLLFD_SIZE: usize = 16;
    const POLLNVAL: u16 = 0x0004;
    const POLLWRNORM: u16 = 0x0010;
    const POLLRDNORM: u16 = 0x0100;
    const POLLRDBAND: u16 = 0x0200;

    let state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAPoll",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let mut net = state.winsock.lock().expect("guest Winsock state");
                if net.refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                let count = args.rdx as u32 as usize;
                if !(1..=MAX_SOCKETS).contains(&count) {
                    return Err(WSAEINVAL);
                }
                let timeout = args.r8 as i32;
                if !(0..=MAX_POLL_MS).contains(&timeout) {
                    return Err(WSAEOPNOTSUPP);
                }
                if args.rcx == 0 {
                    return Err(WSAEFAULT);
                }
                let mut storage = [0; MAX_SOCKETS * POLLFD_SIZE];
                let descriptors = &mut storage[..count * POLLFD_SIZE];
                memory
                    .read_bytes(args.rcx, descriptors)
                    .map_err(|_| WSAEFAULT)?;
                memory
                    .check_write(args.rcx, descriptors.len())
                    .map_err(|_| WSAEFAULT)?;
                let deadline = Instant::now() + Duration::from_millis(timeout as u64);
                let ready = loop {
                    if net.refs == 0 {
                        return Err(WSANOTINITIALISED);
                    }
                    let mut ready = 0;
                    for fd in descriptors.as_chunks_mut::<POLLFD_SIZE>().0 {
                        let handle = u64::from_le_bytes(fd[..8].try_into().expect("socket handle"));
                        let events = u16::from_le_bytes([fd[8], fd[9]]);
                        if events & !(POLLWRNORM | POLLRDNORM | POLLRDBAND) != 0 {
                            return Err(WSAEINVAL);
                        }
                        let mut result = POLLNVAL;
                        if let Some(socket) = net.sockets.get(&handle) {
                            result = 0;
                            if !socket.pending.is_empty() {
                                result |= events & POLLRDNORM;
                            }
                            if let Some(peer) = socket.peer
                                && !net.sockets.values().any(|target| {
                                    target.port == Some(peer)
                                        && target.peer.is_none_or(|port| Some(port) == socket.port)
                                        && target.pending.len() == MAX_PENDING_DATAGRAMS
                                })
                            {
                                result |= events & POLLWRNORM;
                            }
                        }
                        fd[10..12].copy_from_slice(&result.to_le_bytes());
                        ready += u64::from(result != 0);
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if ready != 0 || remaining.is_zero() {
                        break ready;
                    }
                    #[cfg(test)]
                    {
                        net.poll_waiters += 1;
                    }
                    (net, _) = state
                        .winsock_changed
                        .wait_timeout(net, remaining)
                        .expect("guest Winsock state");
                    #[cfg(test)]
                    {
                        net.poll_waiters -= 1;
                    }
                };
                memory
                    .write_bytes(args.rcx, descriptors)
                    .map_err(|_| WSAEFAULT)?;
                Ok(ready)
            })();
            socket_result(&state, cpu.gs_base, result)
        },
    );
}

