fn connect_loopback(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    memory: &GuestMemory,
    handle: u64,
    address: u64,
    address_len: u32,
) -> Result<(), u32> {
    let socket = net.socket(handle)?;
    let is_stream = socket.stream;
    let existing = socket.port;
    let requested = loopback_port(memory, address, address_len)?;
    if is_stream {
        if socket.stream_peer.is_some() {
            return Err(WSAEINVAL);
        }
        let listener = net
            .sockets
            .values()
            .any(|socket| socket.listening.is_some() && socket.port == Some(requested));
        if !listener {
            return Err(WSAECONNREFUSED);
        }
        let backlog_full = net.sockets.values().any(|socket| {
            socket.listening.is_some()
                && socket.port == Some(requested)
                && socket.backlog.len() >= socket.listening.unwrap_or(1)
        });
        if backlog_full {
            return Err(WSAECONNREFUSED);
        }
        if net.sockets.len() + 1 >= MAX_SOCKETS {
            return Err(WSAEMFILE);
        }
        let local = match existing {
            Some(port) => port,
            None => net.port(0)?,
        };
        net.serial += 1;
        let server = 0x5300_0000_0000_0000 | u64::from(net.serial);
        net.sockets.insert(
            server,
            Socket {
                stream: true,
                port: Some(requested),
                stream_peer: Some(handle),
                ..Socket::default()
            },
        );
        let client = net.sockets.get_mut(&handle).expect("validated socket");
        client.port = Some(local);
        client.stream_peer = Some(server);
        let listener_handle = net.sockets.iter().find_map(|(candidate, socket)| {
            (socket.listening.is_some() && socket.port == Some(requested)).then_some(*candidate)
        });
        if let Some(listening) = net
            .sockets
            .values_mut()
            .find(|socket| socket.listening.is_some() && socket.port == Some(requested))
        {
            listening.backlog.push_back(server);
        }
        if let Some(listener) = listener_handle {
            fire_event(state, net, listener, FD_ACCEPT);
        }
        fire_event(state, net, handle, FD_CONNECT | FD_WRITE);
        state.winsock_changed.notify_all();
        return Ok(());
    }
    if socket.stream_peer.is_some() || requested == 0 {
        return Err(WSAEINVAL);
    }
    let local = match existing {
        Some(port) => port,
        None => net.port(0)?,
    };
    let socket = net.sockets.get_mut(&handle).expect("validated socket");
    socket.port = Some(local);
    socket.peer = Some(requested);
    socket.pending.retain(|(source, _)| *source == requested);
    state.winsock_changed.notify_all();
    Ok(())
}

fn register_loopback(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (symbol, connect) in [("bind", false), ("connect", true)] {
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let mut net = state.winsock.lock().expect("guest Winsock state");
                let result = (|| {
                    if connect {
                        connect_loopback(
                            &state,
                            &mut net,
                            memory,
                            args.rcx,
                            args.rdx,
                            args.r8 as u32,
                        )?;
                        return Ok(0);
                    }
                    let socket = net.socket(args.rcx)?;
                    let existing = socket.port;
                    let requested = loopback_port(memory, args.rdx, args.r8 as u32)?;
                    if existing.is_some() {
                        return Err(WSAEINVAL);
                    }
                    let local = net.port(requested)?;
                    let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                    socket.port = Some(local);
                    state.winsock_changed.notify_all();
                    Ok(0)
                })();
                socket_result(&state, cpu.gs_base, result)
            },
        );
    }

    let wsa_connect = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAConnect",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                if args.r9 != 0
                    || args.get(4, memory).map_err(|_| WSAEFAULT)? != 0
                    || args.get(5, memory).map_err(|_| WSAEFAULT)? != 0
                    || args.get(6, memory).map_err(|_| WSAEFAULT)? != 0
                {
                    return Err(WSAEINVAL);
                }
                let mut net = wsa_connect.winsock.lock().expect("guest Winsock state");
                connect_loopback(
                    &wsa_connect,
                    &mut net,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                )
                .map(|_| 0)
            })();
            socket_result(&wsa_connect, cpu.gs_base, result)
        },
    );

    let send = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "send",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let mut net = send.winsock.lock().expect("guest Winsock state");
            let result = (|| {
                let socket = net.socket(args.rcx)?;
                if socket.shutdown_send {
                    return Err(WSAESHUTDOWN);
                }
                if socket.stream {
                    // Byte stream: bytes append to the paired endpoint's
                    // fifo within the flow-control window, no boundaries.
                    let peer_handle = socket.stream_peer.ok_or(WSAENOTCONN)?;
                    let length = args.r8 as i32;
                    if length < 0 || args.r9 as u32 != 0 {
                        return Err(WSAEINVAL);
                    }
                    let length = length as usize;
                    let mut data = vec![0; length];
                    if length != 0 {
                        memory
                            .read_bytes(args.rdx, &mut data)
                            .map_err(|_| WSAEFAULT)?;
                    }
                    let Some(target) = net.sockets.get_mut(&peer_handle) else {
                        return Err(WSAECONNREFUSED);
                    };
                    let room = STREAM_WINDOW.saturating_sub(target.stream_read.len());
                    let accepted = room.min(length);
                    target.stream_read.extend(data[..accepted].iter().copied());
                    if accepted != 0 {
                        fire_event(&send, &mut net, peer_handle, FD_READ);
                        send.winsock_changed.notify_all();
                    }
                    return Ok(accepted as u64);
                }
                let peer = socket.peer.ok_or(WSAENOTCONN)?;
                let source = socket.port.expect("connected socket is bound");
                let length = args.r8 as i32;
                if length < 0 || args.r9 as u32 != 0 {
                    return Err(WSAEINVAL);
                }
                let length = length as usize;
                if length > MAX_DATAGRAM {
                    return Err(WSAEMSGSIZE);
                }
                let mut data = vec![0; length];
                if length != 0 {
                    memory
                        .read_bytes(args.rdx, &mut data)
                        .map_err(|_| WSAEFAULT)?;
                }
                queue_loopback_datagram(&send, &mut net, source, peer, data)?;
                Ok(length as u64)
            })();
            socket_result(&send, cpu.gs_base, result)
        },
    );

    let recv = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "recv",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let mut net = recv.winsock.lock().expect("guest Winsock state");
            let result = (|| {
                if net.socket(args.rcx)?.port.is_none() {
                    return Err(WSAEINVAL);
                }
                if net.socket(args.rcx)?.shutdown_receive {
                    return Err(WSAESHUTDOWN);
                }
                let length = args.r8 as i32;
                if length < 0 || args.r9 as u32 != 0 {
                    return Err(WSAEINVAL);
                }
                if net.socket(args.rcx)?.stream {
                    let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                    if socket.stream_read.is_empty() {
                        if socket.stream_eof {
                            // Orderly shutdown: zero bytes is the eof.
                            return Ok(0);
                        }
                        return Err(WSAEWOULDBLOCK);
                    }
                    let copied = (length as usize).min(socket.stream_read.len());
                    let data: Vec<u8> = socket.stream_read.drain(..copied).collect();
                    if copied != 0 {
                        memory.write_bytes(args.rdx, &data).map_err(|_| WSAEFAULT)?;
                    }
                    recv.winsock_changed.notify_all();
                    return Ok(copied as u64);
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                let (_, data) = socket.pending.front().ok_or(WSAEWOULDBLOCK)?;
                let copied = (length as usize).min(data.len());
                if copied != 0 {
                    memory
                        .write_bytes(args.rdx, &data[..copied])
                        .map_err(|_| WSAEFAULT)?;
                }
                let truncated = copied < data.len();
                socket.pending.pop_front();
                recv.winsock_changed.notify_all();
                if truncated {
                    return Err(WSAEMSGSIZE);
                }
                Ok(copied as u64)
            })();
            socket_result(&recv, cpu.gs_base, result)
        },
    );
}

