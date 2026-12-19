fn register_wsa_events(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    use super::GuestObject;
    use super::events::{EVENT_ALL_ACCESS, EVENT_MODIFY_STATE, SYNCHRONIZE, Waitable};

    let create = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSACreateEvent",
        ServiceStatus::Partial,
        move |_, cpu, _| {
            let result = (|| {
                if create.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                let mut objects = create.objects.lock().expect("guest object state");
                let Some(handle) = objects.next_handle() else {
                    return Err(WSA_NOT_ENOUGH_MEMORY);
                };
                objects.insert_handle(
                    handle,
                    GuestObject::Waitable {
                        state: Arc::new(std::sync::Mutex::new(Waitable::Event {
                            manual_reset: true,
                            signaled: false,
                            pending: 0,
                            pulse_epoch: 0,
                        })),
                        access: EVENT_ALL_ACCESS,
                    },
                );
                Ok(handle)
            })();
            match result {
                Ok(handle) => Ok(handle),
                Err(error) => create.fail(cpu.gs_base, error, WSA_INVALID_EVENT),
            }
        },
    );

    for (symbol, signaled) in [("WSASetEvent", true), ("WSAResetEvent", false)] {
        let set = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, _| {
                let result = (|| {
                    if set.winsock.lock().expect("guest Winsock state").refs == 0 {
                        return Err(WSANOTINITIALISED);
                    }
                    let objects = set.objects.lock().expect("guest object state");
                    let Some(GuestObject::Waitable {
                        state: waitable,
                        access,
                    }) = objects.handles.get(&args.rcx)
                    else {
                        return Err(WSA_INVALID_HANDLE);
                    };
                    let mut inner = waitable.lock().expect("guest waitable state");
                    let Waitable::Event {
                        signaled: current, ..
                    } = &mut *inner
                    else {
                        return Err(WSA_INVALID_HANDLE);
                    };
                    if access & EVENT_MODIFY_STATE == 0 {
                        return Err(WSA_INVALID_HANDLE);
                    }
                    *current = signaled;
                    drop(inner);
                    drop(objects);
                    if signaled {
                        set.hooks.signal();
                        set.hooks.bump_wake_generation();
                    }
                    Ok(1)
                })();
                bool_socket_result(&set, cpu.gs_base, result)
            },
        );
    }

    let close = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSACloseEvent",
        ServiceStatus::Partial,
        move |args, cpu, _| {
            let result = (|| {
                if close.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                let mut objects = close.objects.lock().expect("guest object state");
                let valid = matches!(
                    objects.handles.get(&args.rcx),
                    Some(GuestObject::Waitable { state: waitable, .. })
                        if matches!(*waitable.lock().expect("guest waitable state"), Waitable::Event { .. })
                );
                if !valid {
                    return Err(WSA_INVALID_HANDLE);
                }
                objects.handles.remove(&args.rcx);
                Ok(1)
            })();
            bool_socket_result(&close, cpu.gs_base, result)
        },
    );

    let wait = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAWaitForMultipleEvents",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if let Some(result) = super::events::resume_wait(&wait, cpu.gs_base) {
                return result;
            }
            let result = (|| {
                if wait.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                let count = args.rcx as u32;
                let all = args.r8 as u32 != 0;
                let timeout = args.r9 as u32;
                let alertable = args.get(4, memory).map_err(|_| WSAEFAULT)? as u32 != 0;
                if alertable || !(1..=64).contains(&count) || args.rdx == 0 {
                    return Err(WSAEINVAL);
                }
                let mut handles = [0; 64];
                let handles = &mut handles[..count as usize];
                for (index, handle) in handles.iter_mut().enumerate() {
                    *handle = memory
                        .read_u64(args.rdx + index as u64 * 8)
                        .map_err(|_| WSAEFAULT)?;
                }
                {
                    let objects = wait.objects.lock().expect("guest object state");
                    for (index, handle) in handles.iter().enumerate() {
                        if all && handles[..index].contains(handle) {
                            return Err(WSAEINVAL);
                        }
                        let valid = matches!(
                            objects.handles.get(handle),
                            Some(GuestObject::Waitable { state: waitable, access })
                                if *access & SYNCHRONIZE != 0
                                    && matches!(
                                        *waitable.lock().expect("guest waitable state"),
                                        Waitable::Event { .. }
                                    )
                        );
                        if !valid {
                            return Err(WSA_INVALID_HANDLE);
                        }
                    }
                }
                if timeout != 0 && !wait.hooks.is_attached() {
                    return Err(WSAEOPNOTSUPP);
                }
                Ok(handles.to_vec())
            })();
            let handles = match result {
                Ok(handles) => handles,
                Err(error) => return socket_result(&wait, cpu.gs_base, Err(error)),
            };
            super::events::wait_for_objects(
                &wait,
                cpu.gs_base,
                &handles,
                args.r8 as u32 != 0,
                args.r9 as u32,
            )
        },
    );
}

fn register_event_select(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    use super::GuestObject;
    use super::events::Waitable;

    // WSAEventSelect associates a socket with an event object and a mask.
    // Registering re-evaluates the current state - a connected stream is
    // writable now, pending bytes are readable now - posting those events
    // immediately, exactly the level the guest's first wait observes.
    let select = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAEventSelect",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let _ = memory;
                let mut net = select.winsock.lock().expect("guest Winsock state");
                if net.socket(args.rcx).is_err() {
                    return Err(WSAENOTSOCK);
                }
                let known = FD_READ | FD_WRITE | FD_ACCEPT | FD_CONNECT | FD_CLOSE;
                let mask = args.r8 as u32;
                if mask & !known != 0 {
                    return Err(WSAEINVAL);
                }
                if mask == 0 {
                    // Zero mask cancels the association.
                    let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                    socket.event_select = None;
                    return Ok(0);
                }
                {
                    let objects = select.objects.lock().expect("guest object state");
                    let valid = matches!(
                        objects.handles.get(&args.rdx),
                        Some(GuestObject::Waitable { state: waitable, .. })
                            if matches!(*waitable.lock().expect("waitable"), Waitable::Event { .. })
                    );
                    if !valid {
                        return Err(WSAENOTSOCK);
                    }
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                socket.event_select = Some((args.rdx, mask));
                socket.events_occurred = 0;
                // Level evaluation at registration: post what is already true.
                let mut post = 0;
                if !socket.stream_read.is_empty() || !socket.pending.is_empty() {
                    post |= FD_READ;
                }
                if socket.stream_peer.is_some() {
                    post |= FD_WRITE;
                }
                if !socket.backlog.is_empty() {
                    post |= FD_ACCEPT;
                }
                if socket.stream_eof {
                    post |= FD_CLOSE;
                }
                let bits: Vec<u32> = [FD_READ, FD_WRITE, FD_ACCEPT, FD_CLOSE]
                    .into_iter()
                    .filter(|bit| post & bit != 0)
                    .collect();
                for bit in bits {
                    fire_event(&select, &mut net, args.rcx, bit);
                }
                Ok(0)
            })();
            socket_result(&select, cpu.gs_base, result)
        },
    );

    // WSAEnumNetworkEvents reports the occurred bits through the network
    // events structure, clears them, and resets the event object - the
    // report-and-drain contract of the form.
    let enumerate = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAEnumNetworkEvents",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let mut net = enumerate.winsock.lock().expect("guest Winsock state");
                if net.socket(args.rcx).is_err() {
                    return Err(WSAENOTSOCK);
                }
                if args.r8 == 0 {
                    return Err(WSAEFAULT);
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                let occurred = socket.events_occurred;
                socket.events_occurred = 0;
                // Structure: i32 events bitmask then ten i32 error codes.
                memory.write_u32(args.r8, occurred).map_err(|_| WSAEFAULT)?;
                for index in 0..10 {
                    memory
                        .write_u32(args.r8 + 4 + index * 4, 0)
                        .map_err(|_| WSAEFAULT)?;
                }
                // The form resets the event object it reports against.
                if args.rdx != 0 {
                    let objects = enumerate.objects.lock().expect("guest object state");
                    if let Some(GuestObject::Waitable {
                        state: waitable, ..
                    }) = objects.handles.get(&args.rdx)
                        && let Ok(mut inner) = waitable.lock()
                        && let Waitable::Event { signaled, .. } = &mut *inner
                    {
                        *signaled = false;
                    }
                }
                enumerate.winsock_changed.notify_all();
                Ok(0)
            })();
            socket_result(&enumerate, cpu.gs_base, result)
        },
    );
}

fn ioctl_socket_memory(
    memory: &mut GuestMemory,
    socket: &Socket,
    command: u32,
    input: u64,
    output: u64,
) -> Result<u64, u32> {
    const FIONREAD: u32 = 0x4004_667F;
    const FIONBIO: u32 = 0x8004_667E;
    match command {
        FIONREAD => {
            if output == 0 {
                return Err(WSAEFAULT);
            }
            let bytes = if socket.stream {
                socket.stream_read.len() as u32
            } else {
                socket
                    .pending
                    .front()
                    .map_or(0, |(_, data)| data.len() as u32)
            };
            memory.write_u32(output, bytes).map_err(|_| WSAEFAULT)?;
            Ok(0)
        }
        FIONBIO => {
            if input == 0 {
                return Err(WSAEFAULT);
            }
            let enable = memory.read_u32(input).map_err(|_| WSAEFAULT)? != 0;
            // Every socket of the machine is nonblocking by construction:
            // enabling is the truth, disabling cannot be served.
            if enable { Ok(0) } else { Err(WSAEINVAL) }
        }
        _ => Err(WSAEINVAL),
    }
}

fn register_ioctl_and_reverse(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // WSAIoctl serves the queries with real answers in this model: FIONREAD
    // reports the bytes a recv could return now - the stream fifo length or
    // the first pending datagram's size. FIONBIO is vacuous: every socket
    // of the machine is already nonblocking, so enabling is success and
    // disabling is honestly impossible. Everything else refuses.
    let ioctl = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAIoctl",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let net = ioctl.winsock.lock().expect("guest Winsock state");
                let socket = net.socket(args.rcx)?;
                let output = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                ioctl_socket_memory(memory, socket, args.rdx as u32, args.r8, output)
            })();
            socket_result(&ioctl, cpu.gs_base, result)
        },
    );

    // ioctlsocket is the legacy three-argument form of the same bounded
    // socket ioctl surface: socket, command and one argument pointer.
    let legacy_ioctl = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "ioctlsocket",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let net = legacy_ioctl.winsock.lock().expect("guest Winsock state");
                let socket = net.socket(args.rcx)?;
                ioctl_socket_memory(memory, socket, args.rdx as u32, args.r8, args.r8)
            })();
            socket_result(&legacy_ioctl, cpu.gs_base, result)
        },
    );

    // gethostbyaddr reverses the loopback address into the machine's one
    // name, in heap-owned storage reused across calls - the static-storage
    // contract of the legacy form. Anything but the loopback is an honest
    // no-host.
    let reverse = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "gethostbyaddr",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            use crate::memory::PROCESS_HEAP;
            let result = (|| {
                if reverse.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                if args.rcx == 0 || args.rdx != 4 || args.r8 as u32 != 2 {
                    return Err(WSAEFAULT);
                }
                let mut ip = [0; 4];
                memory
                    .read_bytes(args.rcx, &mut ip)
                    .map_err(|_| WSAEFAULT)?;
                if ip != [127, 0, 0, 1] {
                    return Err(11001); // WSAHOST_NOT_FOUND
                }
                // hostent: name ptr, aliases, addrtype, length, addr_list.
                // One reused allocation: struct, name, address, list.
                let needs = 64;
                let base = memory
                    .map_heap_allocation(PROCESS_HEAP, needs)
                    .map_err(|_| WSAENOBUFS)?;
                let name = b"XENORA\0";
                memory.write_bytes(base + 32, name).map_err(|_| WSAEFAULT)?;
                memory
                    .write_bytes(base + 40, &[127, 0, 0, 1])
                    .map_err(|_| WSAEFAULT)?;
                // addr_list: pointer at base+48 then null at base+56.
                memory
                    .write_u64(base + 48, base + 40)
                    .map_err(|_| WSAEFAULT)?;
                memory.write_u64(base + 56, 0).map_err(|_| WSAEFAULT)?;
                memory.write_u64(base, base + 32).map_err(|_| WSAEFAULT)?; // h_name
                memory
                    .write_u64(base + 8, base + 56)
                    .map_err(|_| WSAEFAULT)?; // aliases: null list
                memory.write_u64(base + 16, 2).map_err(|_| WSAEFAULT)?; // addrtype AF_INET (+length packed)
                memory
                    .write_u64(base + 24, base + 48)
                    .map_err(|_| WSAEFAULT)?; // h_addr_list
                Ok(base)
            })();
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    let _ = reverse.fail(cpu.gs_base, error, 0);
                    Ok(0)
                }
            }
        },
    );

    // gethostbyname resolves only names true in this loopback machine. Every
    // other name is host-not-found because there is no external DNS.
    let byname = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "gethostbyname",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            use crate::memory::PROCESS_HEAP;
            let result = (|| {
                if byname.winsock.lock().expect("guest Winsock state").refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
                if args.rcx == 0 {
                    return Err(WSAEFAULT);
                }
                let name = read_socket_cstr(memory, args.rcx)?;
                if !matches!(name.as_str(), "localhost" | "127.0.0.1" | "XENORA") {
                    return Err(11001); // WSAHOST_NOT_FOUND
                }
                let needs = 64;
                let base = memory
                    .map_heap_allocation(PROCESS_HEAP, needs)
                    .map_err(|_| WSAENOBUFS)?;
                memory
                    .write_bytes(base + 32, b"XENORA\0")
                    .map_err(|_| WSAEFAULT)?;
                memory
                    .write_bytes(base + 40, &[127, 0, 0, 1])
                    .map_err(|_| WSAEFAULT)?;
                memory
                    .write_u64(base + 48, base + 40)
                    .map_err(|_| WSAEFAULT)?;
                memory.write_u64(base + 56, 0).map_err(|_| WSAEFAULT)?;
                memory.write_u64(base, base + 32).map_err(|_| WSAEFAULT)?;
                memory
                    .write_u64(base + 8, base + 56)
                    .map_err(|_| WSAEFAULT)?;
                memory.write_u64(base + 16, 2).map_err(|_| WSAEFAULT)?;
                memory
                    .write_u64(base + 24, base + 48)
                    .map_err(|_| WSAEFAULT)?;
                Ok(base)
            })();
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    let _ = byname.fail(cpu.gs_base, error, 0);
                    Ok(0)
                }
            }
        },
    );
}

#[cfg(test)]
mod lost_wakeup_events_ioctl_tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    #[test]
    fn parked_wait_wakes_on_wsa_set_event() {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        crate::runtime_table::register(&mut registry, &state);
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
            .unwrap();
        let main = CpuState::default();
        state.attach_scheduler(&main, &memory).unwrap();

        let call =
            |memory: &mut GuestMemory, symbol: &str, args: &[u64]| -> Result<u64, ExitReason> {
                let descriptor = registry
                    .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
                    .unwrap();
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
                (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
            };

        assert_eq!(
            call(&mut memory, "WSAStartup", &[0x0202, 0x1000]).unwrap(),
            0
        );
        let event = call(&mut memory, "WSACreateEvent", &[]).unwrap();
        assert_ne!(event, 0);
        memory.write_u64(0x1600, event).unwrap();

        // Park: infinite wait on the unsignaled manual-reset event.
        let wait_args = [1, 0x1600, 0, u64::from(u32::MAX), 0];
        assert!(matches!(
            call(&mut memory, "WSAWaitForMultipleEvents", &wait_args),
            Err(ExitReason::GuestBlocked)
        ));

        let generation = state.hooks.wake_generation();
        assert_eq!(call(&mut memory, "WSASetEvent", &[event]).unwrap(), 1);
        assert!(
            state.hooks.wake_generation() > generation,
            "WSASetEvent writes signaled=true directly, so its signal() must bump the loss-free wake generation"
        );
        assert_eq!(
            call(&mut memory, "WSAWaitForMultipleEvents", &wait_args).unwrap(),
            0,
            "parked waiter wakes on the next turn after WSASetEvent"
        );
        state.detach_scheduler(&mut memory, None);
    }
}
