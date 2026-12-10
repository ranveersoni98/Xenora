fn register_wsa_io(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // The synchronous non-overlapped gather form. The sockets of this
    // machine are nonblocking by construction; stream sends therefore keep
    // the existing partial-flow-control result in the byte-count output.
    let send = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSASend",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let flags = args.get(4, memory).map_err(|_| WSAEFAULT)? as u32;
                let overlapped = args.get(5, memory).map_err(|_| WSAEFAULT)?;
                let completion = args.get(6, memory).map_err(|_| WSAEFAULT)?;
                if flags != 0 || overlapped != 0 || completion != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
                if args.r9 == 0 {
                    return Err(WSAEFAULT);
                }
                memory.check_write(args.r9, 4).map_err(|_| WSAEFAULT)?;
                let (buffers, total) = read_wsabufs(memory, args.rdx, args.r8 as u32)?;
                let limit = (total as usize).min(STREAM_WINDOW);
                let data = gather_wsabufs(memory, &buffers, limit)?;
                let mut net = send.winsock.lock().expect("guest Winsock state");
                let socket = net.socket(args.rcx)?;
                if socket.shutdown_send {
                    return Err(WSAESHUTDOWN);
                }
                if socket.stream {
                    let peer_handle = socket.stream_peer.ok_or(WSAENOTCONN)?;
                    let Some(target) = net.sockets.get_mut(&peer_handle) else {
                        return Err(WSAECONNREFUSED);
                    };
                    let room = STREAM_WINDOW.saturating_sub(target.stream_read.len());
                    let accepted = room.min(data.len());
                    target.stream_read.extend(data[..accepted].iter().copied());
                    if accepted != 0 {
                        fire_event(&send, &mut net, peer_handle, FD_READ);
                        send.winsock_changed.notify_all();
                    }
                    memory
                        .write_u32(args.r9, accepted as u32)
                        .map_err(|_| WSAEFAULT)?;
                    return Ok(0);
                }
                if total > MAX_DATAGRAM as u64 {
                    return Err(WSAEMSGSIZE);
                }
                let peer = socket.peer.ok_or(WSAENOTCONN)?;
                let source = socket.port.expect("connected socket is bound");
                queue_loopback_datagram(&send, &mut net, source, peer, data)?;
                memory
                    .write_u32(args.r9, total as u32)
                    .map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            socket_result(&send, cpu.gs_base, result)
        },
    );

    // Scatter receive. Datagram truncation follows the documented unreliable
    // protocol rule: the excess is discarded and WSAEMSGSIZE is reported.
    let recv = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSARecv",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let flags_ptr = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                let overlapped = args.get(5, memory).map_err(|_| WSAEFAULT)?;
                let completion = args.get(6, memory).map_err(|_| WSAEFAULT)?;
                if overlapped != 0 || completion != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
                if args.r9 == 0 || flags_ptr == 0 {
                    return Err(WSAEFAULT);
                }
                memory.check_write(args.r9, 4).map_err(|_| WSAEFAULT)?;
                memory.check_write(flags_ptr, 4).map_err(|_| WSAEFAULT)?;
                let flags = memory.read_u32(flags_ptr).map_err(|_| WSAEFAULT)?;
                if flags != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
                let (buffers, total) = read_wsabufs(memory, args.rdx, args.r8 as u32)?;
                for &(pointer, length) in &buffers {
                    if length != 0 {
                        memory
                            .check_write(pointer, length as usize)
                            .map_err(|_| WSAEFAULT)?;
                    }
                }
                let mut net = recv.winsock.lock().expect("guest Winsock state");
                if net.socket(args.rcx)?.port.is_none() {
                    return Err(WSAEINVAL);
                }
                if net.socket(args.rcx)?.shutdown_receive {
                    return Err(WSAESHUTDOWN);
                }
                if net.socket(args.rcx)?.stream {
                    let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                    if socket.stream_read.is_empty() {
                        if socket.stream_eof {
                            memory.write_u32(args.r9, 0).map_err(|_| WSAEFAULT)?;
                            memory.write_u32(flags_ptr, 0).map_err(|_| WSAEFAULT)?;
                            return Ok(0);
                        }
                        return Err(WSAEWOULDBLOCK);
                    }
                    let copied = (total as usize).min(socket.stream_read.len());
                    let data: Vec<u8> = socket.stream_read.drain(..copied).collect();
                    scatter_wsabufs(memory, &buffers, &data)?;
                    memory
                        .write_u32(args.r9, copied as u32)
                        .map_err(|_| WSAEFAULT)?;
                    memory.write_u32(flags_ptr, 0).map_err(|_| WSAEFAULT)?;
                    recv.winsock_changed.notify_all();
                    return Ok(0);
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                let Some((_, data)) = socket.pending.front() else {
                    return Err(WSAEWOULDBLOCK);
                };
                let copied = (total as usize).min(data.len());
                let data = data.clone();
                scatter_wsabufs(memory, &buffers, &data[..copied])?;
                let truncated = copied < data.len();
                socket.pending.pop_front();
                recv.winsock_changed.notify_all();
                if truncated {
                    return Err(WSAEMSGSIZE);
                }
                memory
                    .write_u32(args.r9, copied as u32)
                    .map_err(|_| WSAEFAULT)?;
                memory.write_u32(flags_ptr, 0).map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            socket_result(&recv, cpu.gs_base, result)
        },
    );

    // Addressed datagram gather send. A null destination is the connected
    // datagram form; an explicit destination uses the same loopback-only
    // sockaddr validation as sendto.
    let send_to = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSASendTo",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let flags = args.get(4, memory).map_err(|_| WSAEFAULT)? as u32;
                let destination = args.get(5, memory).map_err(|_| WSAEFAULT)?;
                let destination_len = args.get(6, memory).map_err(|_| WSAEFAULT)? as u32;
                let overlapped = args.get(7, memory).map_err(|_| WSAEFAULT)?;
                let completion = args.get(8, memory).map_err(|_| WSAEFAULT)?;
                if flags != 0 || overlapped != 0 || completion != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
                if args.r9 == 0 {
                    return Err(WSAEFAULT);
                }
                memory.check_write(args.r9, 4).map_err(|_| WSAEFAULT)?;
                let (buffers, total) = read_wsabufs(memory, args.rdx, args.r8 as u32)?;
                if total > MAX_DATAGRAM as u64 {
                    return Err(WSAEMSGSIZE);
                }
                let data = gather_wsabufs(memory, &buffers, total as usize)?;
                let mut net = send_to.winsock.lock().expect("guest Winsock state");
                let (stream, shutdown_send, connected_peer, bound_port) = {
                    let socket = net.socket(args.rcx)?;
                    (
                        socket.stream,
                        socket.shutdown_send,
                        socket.peer,
                        socket.port,
                    )
                };
                if shutdown_send {
                    return Err(WSAESHUTDOWN);
                }
                if stream {
                    return Err(WSAEOPNOTSUPP);
                }
                let peer = if destination != 0 {
                    loopback_port(memory, destination, destination_len)?
                } else {
                    connected_peer.ok_or(WSAENOTCONN)?
                };
                let source = match bound_port {
                    Some(port) => port,
                    None => {
                        let port = net.port(0)?;
                        net.sockets
                            .get_mut(&args.rcx)
                            .expect("validated socket")
                            .port = Some(port);
                        port
                    }
                };
                queue_loopback_datagram(&send_to, &mut net, source, peer, data)?;
                memory
                    .write_u32(args.r9, total as u32)
                    .map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            socket_result(&send_to, cpu.gs_base, result)
        },
    );

    // Addressed datagram scatter receive. The complete output shape is
    // validated before the datagram is consumed, so a bad source-address
    // pointer cannot lose a pending message.
    let recv_from = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSARecvFrom",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let flags_ptr = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                let source_address = args.get(5, memory).map_err(|_| WSAEFAULT)?;
                let source_length = args.get(6, memory).map_err(|_| WSAEFAULT)?;
                let overlapped = args.get(7, memory).map_err(|_| WSAEFAULT)?;
                let completion = args.get(8, memory).map_err(|_| WSAEFAULT)?;
                if overlapped != 0 || completion != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
                if args.r9 == 0 || flags_ptr == 0 {
                    return Err(WSAEFAULT);
                }
                memory.check_write(args.r9, 4).map_err(|_| WSAEFAULT)?;
                memory.check_write(flags_ptr, 4).map_err(|_| WSAEFAULT)?;
                let flags = memory.read_u32(flags_ptr).map_err(|_| WSAEFAULT)?;
                if flags != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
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
                let (buffers, total) = read_wsabufs(memory, args.rdx, args.r8 as u32)?;
                for &(pointer, length) in &buffers {
                    if length != 0 {
                        memory
                            .check_write(pointer, length as usize)
                            .map_err(|_| WSAEFAULT)?;
                    }
                }
                let mut net = recv_from.winsock.lock().expect("guest Winsock state");
                let (stream, port, shutdown_receive) = {
                    let socket = net.socket(args.rcx)?;
                    (socket.stream, socket.port, socket.shutdown_receive)
                };
                if stream {
                    return Err(WSAEOPNOTSUPP);
                }
                if port.is_none() {
                    return Err(WSAEINVAL);
                }
                if shutdown_receive {
                    return Err(WSAESHUTDOWN);
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                let Some((source, data)) = socket.pending.front() else {
                    return Err(WSAEWOULDBLOCK);
                };
                let source = *source;
                let copied = (total as usize).min(data.len());
                let data = data.clone();
                scatter_wsabufs(memory, &buffers, &data[..copied])?;
                let truncated = copied < data.len();
                write_loopback_source(memory, source_address, source_length, source)?;
                socket.pending.pop_front();
                recv_from.winsock_changed.notify_all();
                if truncated {
                    return Err(WSAEMSGSIZE);
                }
                memory
                    .write_u32(args.r9, copied as u32)
                    .map_err(|_| WSAEFAULT)?;
                memory.write_u32(flags_ptr, 0).map_err(|_| WSAEFAULT)?;
                Ok(0)
            })();
            socket_result(&recv_from, cpu.gs_base, result)
        },
    );
}

