// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local Winsock UDP loopback for the synthetic guest.

use super::{ERROR_INVALID_PARAMETER, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MODULE: &str = "ws2_32.dll";
const VERSION: u16 = 0x0202;
const WSADATA_SIZE: usize = 408;
const MAX_DATAGRAM: usize = 65_507;
const MAX_PENDING_DATAGRAMS: usize = 16;
const STREAM_WINDOW: usize = 65_536;
const MAX_WSABUF_COUNT: u32 = 64;
const WSABUF_SIZE: u64 = 16;
const MAX_SOCKETS: usize = 64;
const SOCKET_ERROR: u64 = u32::MAX as u64;
const INVALID_SOCKET: u64 = u64::MAX;
const WSAEACCES: u32 = 10013;
const WSAEINVAL: u32 = 10022;
const WSAEWOULDBLOCK: u32 = 10035;
const WSAEMSGSIZE: u32 = 10040;
const WSAEADDRINUSE: u32 = 10048;
const WSAENOBUFS: u32 = 10055;
const WSAENOTCONN: u32 = 10057;
const WSAEFAULT: u32 = 10014;
const WSAEMFILE: u32 = 10024;
const WSAENOTSOCK: u32 = 10038;
const WSAEPROTONOSUPPORT: u32 = 10043;
const WSAESOCKTNOSUPPORT: u32 = 10044;
const WSAEOPNOTSUPP: u32 = 10045;
const WSAENOPROTOOPT: u32 = 10042;
const WSAESHUTDOWN: u32 = 10058;
const WSAECONNREFUSED: u32 = 10061;
const WSAEAFNOSUPPORT: u32 = 10047;
const WSASYSNOTREADY: u32 = 10091;
const WSAVERNOTSUPPORTED: u32 = 10092;
const WSANOTINITIALISED: u32 = 10093;
const WSA_INVALID_HANDLE: u32 = 6;
const WSA_NOT_ENOUGH_MEMORY: u32 = 8;
const WSA_INVALID_EVENT: u64 = 0;

const PROTOCOLS: [(&[u8], u16); 2] = [(b"tcp\0", 6), (b"udp\0", 17)];

const SERVICES: [(&[u8], u16, &[u8]); 10] = [
    (b"ftp\0", 21, b"tcp\0"),
    (b"ssh\0", 22, b"tcp\0"),
    (b"telnet\0", 23, b"tcp\0"),
    (b"smtp\0", 25, b"tcp\0"),
    (b"domain\0", 53, b"tcp\0"),
    (b"domain\0", 53, b"udp\0"),
    (b"http\0", 80, b"tcp\0"),
    (b"ntp\0", 123, b"udp\0"),
    (b"https\0", 443, b"tcp\0"),
    (b"bootps\0", 67, b"udp\0"),
];

#[derive(Default)]
pub(crate) struct Winsock {
    refs: u32,
    serial: u32,
    sockets: BTreeMap<u64, Socket>,
    #[cfg(test)]
    poll_waiters: usize,
}

#[derive(Default)]
struct Socket {
    port: Option<u16>,
    peer: Option<u16>,
    pending: VecDeque<(u16, Vec<u8>)>,
    shutdown_receive: bool,
    shutdown_send: bool,
    reuse_address: bool,
    broadcast: bool,
    /// True for a byte-stream (TCP) socket rather than a datagram one.
    stream: bool,
    /// Backlog limit while listening, and the server-side handles waiting
    /// for accept - in connect order, exactly the queue semantics.
    listening: Option<usize>,
    backlog: VecDeque<u64>,
    /// The paired endpoint of a connected stream, its byte fifo, and the
    /// orderly-shutdown flag the peer's close or shutdown raises.
    stream_peer: Option<u64>,
    stream_read: VecDeque<u8>,
    stream_eof: bool,
    /// WSAEventSelect association: the event handle and its mask, plus
    /// the occurred-event bits EnumNetworkEvents reports and clears.
    event_select: Option<(u64, u32)>,
    events_occurred: u32,
}

pub(super) const FD_READ: u32 = 0x01;
pub(super) const FD_WRITE: u32 = 0x02;
pub(super) const FD_ACCEPT: u32 = 0x08;
pub(super) const FD_CONNECT: u32 = 0x10;
pub(super) const FD_CLOSE: u32 = 0x20;

/// Record an occurred network event on the socket and signal the
/// associated event object - the edge the guest waits on.
fn fire_event(state: &Arc<ServicesState>, net: &mut Winsock, socket: u64, bit: u32) {
    use super::GuestObject;
    use super::events::Waitable;
    let Some(endpoint) = net.sockets.get_mut(&socket) else {
        return;
    };
    let Some((event, mask)) = endpoint.event_select else {
        return;
    };
    if mask & bit == 0 {
        return;
    }
    endpoint.events_occurred |= bit;
    let objects = state.objects.lock().expect("guest object state");
    if let Some(GuestObject::Waitable {
        state: waitable, ..
    }) = objects.handles.get(&event)
        && let Ok(mut inner) = waitable.lock()
        && let Waitable::Event { signaled, .. } = &mut *inner
    {
        *signaled = true;
    }
    drop(objects);
    // Pair signal with a wake-generation bump, as events::wake_object_waiters
    // does: `signal` alone sets the cooperative switch flag another call may
    // consume via `take_switch`, leaving a parked waiter to the scheduler's
    // rate-limited probe pass. The bump is never consumed, so the retry
    // survives. (`wake_object_waiters` is private to the events module.)
    state.hooks.signal();
    state.hooks.bump_wake_generation();
}

#[cfg(test)]
#[test]
fn fire_event_bumps_wake_generation_so_parked_waiter_retries_promptly() {
    use super::events::Waitable;
    use super::{GuestObject, MockClock};
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let main = CpuState {
        gs_base: 1,
        ..CpuState::default()
    };
    state.attach_scheduler(&main, &memory).unwrap();

    // One manual-reset event handle and one socket associated with it.
    let event_state = Arc::new(std::sync::Mutex::new(Waitable::Event {
        manual_reset: true,
        signaled: false,
        pending: 0,
        pulse_epoch: 0,
    }));
    {
        let mut objects = state.objects.lock().expect("guest object state");
        objects.handles.insert(
            0x1600,
            GuestObject::Waitable {
                state: Arc::clone(&event_state),
                access: 0x001F_0003,
            },
        );
    }
    let socket = 0x5300_0000_0000_0001;
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.sockets.insert(
            socket,
            Socket {
                event_select: Some((0x1600, FD_READ)),
                ..Socket::default()
            },
        );
    }

    let generation = state.hooks.wake_generation();
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        fire_event(&state, &mut net, socket, FD_READ);
    }
    // The event is signaled and the scheduler-visible wake generation moved:
    // a waiter parked on this event is retried on the generation sample,
    // not only on the rate-limited probe pass.
    assert!(matches!(
        &*event_state.lock().expect("event state"),
        Waitable::Event { signaled: true, .. }
    ));
    assert!(
        state.hooks.wake_generation() > generation,
        "fire_event must bump the wake generation alongside signal()"
    );
    assert!(state.hooks.switch_requested(), "fire_event must signal()");
    // Consuming the switch flag must not lose the generation bump.
    let bumped = state.hooks.wake_generation();
    state.hooks.take_switch();
    assert_eq!(state.hooks.wake_generation(), bumped);
    state.detach_scheduler(&mut memory, None);
}

impl Winsock {
    /// Sockets the guest has open.
    pub(super) fn open_count(&self) -> usize {
        self.sockets.len()
    }

    /// Process exit: every socket is closed.
    pub(super) fn close_all(&mut self) {
        self.sockets.clear();
    }

    /// Bound UDP ports in ascending handle order for the IP Helper table.
    pub(super) fn udp_ports(&self) -> Vec<u16> {
        self.sockets
            .values()
            .filter(|socket| !socket.stream)
            .filter_map(|socket| socket.port)
            .collect()
    }

    fn socket(&self, handle: u64) -> Result<&Socket, u32> {
        if self.refs == 0 {
            return Err(WSANOTINITIALISED);
        }
        self.sockets.get(&handle).ok_or(WSAENOTSOCK)
    }

    fn port(&self, requested: u16) -> Result<u16, u32> {
        let available = |port| {
            self.sockets
                .values()
                .all(|socket| socket.port != Some(port))
        };
        if requested != 0 {
            return available(requested)
                .then_some(requested)
                .ok_or(WSAEADDRINUSE);
        }
        (49152..=65535)
            .find(|&port| available(port))
            .ok_or(WSAEADDRINUSE)
    }
}

fn loopback_port(memory: &GuestMemory, address: u64, size: u32) -> Result<u16, u32> {
    let mut data = [0; 16];
    if (size as i32) < 16 || address == 0 || memory.read_bytes(address, &mut data).is_err() {
        return Err(WSAEFAULT);
    }
    if u16::from_le_bytes([data[0], data[1]]) != 2 {
        return Err(WSAEAFNOSUPPORT);
    }
    if data[4..8] != [127, 0, 0, 1] {
        return Err(WSAEACCES);
    }
    Ok(u16::from_be_bytes([data[2], data[3]]))
}

fn queue_loopback_datagram(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    source: u16,
    peer: u16,
    data: Vec<u8>,
) -> Result<(), u32> {
    let target_handle = net.sockets.iter().find_map(|(handle, socket)| {
        (socket.port == Some(peer) && socket.peer.is_none_or(|port| port == source))
            .then_some(*handle)
    });
    if let Some(handle) = target_handle {
        let target = net.sockets.get_mut(&handle).expect("target socket");
        if target.pending.len() == MAX_PENDING_DATAGRAMS {
            return Err(WSAENOBUFS);
        }
        target.pending.push_back((source, data));
        fire_event(state, net, handle, FD_READ);
        state.winsock_changed.notify_all();
    }
    Ok(())
}

fn write_loopback_source(
    memory: &mut GuestMemory,
    source_address: u64,
    source_length: u64,
    source: u16,
) -> Result<(), u32> {
    if source_address == 0 {
        return Ok(());
    }
    if source_length == 0 {
        return Err(WSAEFAULT);
    }
    let capacity = memory.read_u32(source_length).map_err(|_| WSAEFAULT)? as i32;
    if capacity < 16 {
        return Err(WSAEFAULT);
    }
    let mut address = [0; 16];
    address[..2].copy_from_slice(&2_u16.to_le_bytes());
    address[2..4].copy_from_slice(&source.to_be_bytes());
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    memory
        .write_bytes(source_address, &address)
        .map_err(|_| WSAEFAULT)?;
    memory.write_u32(source_length, 16).map_err(|_| WSAEFAULT)?;
    Ok(())
}

fn read_wsabufs(
    memory: &GuestMemory,
    address: u64,
    count: u32,
) -> Result<(Vec<(u64, u32)>, u64), u32> {
    if address == 0 {
        return Err(WSAEFAULT);
    }
    if count == 0 || count > MAX_WSABUF_COUNT {
        return Err(WSAEINVAL);
    }
    let mut buffers = Vec::with_capacity(count as usize);
    let mut total = 0_u64;
    for index in 0..u64::from(count) {
        let base = address.checked_add(index * WSABUF_SIZE).ok_or(WSAEFAULT)?;
        let length = memory.read_u32(base).map_err(|_| WSAEFAULT)?;
        let pointer = memory.read_u64(base + 8).map_err(|_| WSAEFAULT)?;
        if length != 0 && pointer == 0 {
            return Err(WSAEFAULT);
        }
        total = total.checked_add(u64::from(length)).ok_or(WSAEINVAL)?;
        buffers.push((pointer, length));
    }
    Ok((buffers, total))
}

fn gather_wsabufs(
    memory: &GuestMemory,
    buffers: &[(u64, u32)],
    limit: usize,
) -> Result<Vec<u8>, u32> {
    let mut gathered = Vec::with_capacity(limit);
    for &(pointer, length) in buffers {
        let remaining = limit - gathered.len();
        if remaining == 0 {
            break;
        }
        let count = (length as usize).min(remaining);
        if count == 0 {
            continue;
        }
        let start = gathered.len();
        gathered.resize(start + count, 0);
        memory
            .read_bytes(pointer, &mut gathered[start..])
            .map_err(|_| WSAEFAULT)?;
    }
    Ok(gathered)
}

fn scatter_wsabufs(
    memory: &mut GuestMemory,
    buffers: &[(u64, u32)],
    data: &[u8],
) -> Result<(), u32> {
    let mut offset = 0;
    for &(pointer, length) in buffers {
        if offset == data.len() {
            break;
        }
        let count = (length as usize).min(data.len() - offset);
        if count == 0 {
            continue;
        }
        memory
            .write_bytes(pointer, &data[offset..offset + count])
            .map_err(|_| WSAEFAULT)?;
        offset += count;
    }
    if offset == data.len() {
        Ok(())
    } else {
        Err(WSAEFAULT)
    }
}

fn socket_result(
    state: &ServicesState,
    teb: u64,
    result: Result<u64, u32>,
) -> Result<u64, ExitReason> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => state.fail(teb, error, SOCKET_ERROR),
    }
}

fn bool_socket_result(
    state: &ServicesState,
    teb: u64,
    result: Result<u64, u32>,
) -> Result<u64, ExitReason> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => state.fail(teb, error, 0),
    }
}

fn create_loopback_socket(
    net: &mut Winsock,
    af: u64,
    kind: u64,
    protocol: u64,
) -> Result<u64, u32> {
    if net.refs == 0 {
        return Err(WSANOTINITIALISED);
    }
    if af as u32 != 2 {
        return Err(WSAEAFNOSUPPORT);
    }
    let stream = match (kind as u32, protocol as u32) {
        (2, 0 | 17) => false,
        (1, 0 | 6) => true,
        (1, _) | (2, _) => return Err(WSAEPROTONOSUPPORT),
        _ => return Err(WSAESOCKTNOSUPPORT),
    };
    if net.sockets.len() >= MAX_SOCKETS {
        return Err(WSAEMFILE);
    }
    let Some(next) = net.serial.checked_add(1) else {
        return Err(WSAEMFILE);
    };
    net.serial = next;
    let socket = 0x5300_0000_0000_0000 | u64::from(next);
    net.sockets.insert(
        socket,
        Socket {
            stream,
            ..Socket::default()
        },
    );
    Ok(socket)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let startup = Arc::clone(state);
    registry.register(MODULE, "WSAStartup", move |args, _, memory| {
        let requested = args.rcx as u16;
        let negotiated = match requested.to_le_bytes() {
            [2, minor] => u16::from_le_bytes([2, minor.min(2)]),
            _ => return Ok(u64::from(WSAVERNOTSUPPORTED)),
        };
        let mut net = startup.winsock.lock().expect("guest Winsock state");
        let Some(next) = net.refs.checked_add(1) else {
            return Ok(u64::from(WSASYSNOTREADY));
        };
        let mut data = [0; WSADATA_SIZE];
        data[..2].copy_from_slice(&negotiated.to_le_bytes());
        data[2..4].copy_from_slice(&VERSION.to_le_bytes());
        let description = b"Xenora synthetic Winsock";
        data[16..16 + description.len()].copy_from_slice(description);
        if args.rdx == 0 || memory.write_bytes(args.rdx, &data).is_err() {
            return Ok(u64::from(WSAEFAULT));
        }
        net.refs = next;
        Ok(0)
    });

    let cleanup = Arc::clone(state);
    registry.register(MODULE, "WSACleanup", move |_, cpu, _| {
        let mut net = cleanup.winsock.lock().expect("guest Winsock state");
        if net.refs == 0 {
            return cleanup.fail(cpu.gs_base, WSANOTINITIALISED, SOCKET_ERROR);
        }
        net.refs -= 1;
        if net.refs == 0 {
            net.sockets.clear();
            cleanup.winsock_changed.notify_all();
        }
        Ok(0)
    });

    let open = Arc::clone(state);
    registry.register(MODULE, "socket", move |args, cpu, _| {
        let mut net = open.winsock.lock().expect("guest Winsock state");
        match create_loopback_socket(&mut net, args.rcx, args.rdx, args.r8) {
            Ok(socket) => Ok(socket),
            Err(error) => open.fail(cpu.gs_base, error, INVALID_SOCKET),
        }
    });

    let close = Arc::clone(state);
    registry.register(MODULE, "closesocket", move |args, cpu, _| {
        let mut net = close.winsock.lock().expect("guest Winsock state");
        if net.refs == 0 {
            return close.fail(cpu.gs_base, WSANOTINITIALISED, SOCKET_ERROR);
        }
        let Some(removed) = net.sockets.remove(&args.rcx) else {
            return close.fail(cpu.gs_base, WSAENOTSOCK, SOCKET_ERROR);
        };
        if let Some(peer) = removed.stream_peer
            && let Some(endpoint) = net.sockets.get_mut(&peer)
        {
            endpoint.stream_eof = true;
            endpoint.stream_peer = None;
        }
        if let Some(peer) = removed.stream_peer {
            fire_event(&close, &mut net, peer, FD_CLOSE);
        }
        close.winsock_changed.notify_all();
        Ok(0)
    });

    register_address_conversion(registry, state);
    register_loopback(registry, state);
    register_wsa_io(registry, state);
    register_socket_names(registry, state);
    register_service_lookup(registry, state);
    register_socket_options(registry, state);
    register_wsa_events(registry, state);
    register_event_select(registry, state);
    register_ioctl_and_reverse(registry, state);
    register_streams(registry, state);
    register_datagrams(registry, state);
    register_host_identity(registry, state);
    register_lifecycle(registry, state);
    register_adapters(registry, state);
    register_resolution(registry, state);
    register_select(registry, state);
    register_poll(registry, state);

    let get = Arc::clone(state);
    registry.register(MODULE, "WSAGetLastError", move |_, cpu, _| {
        Ok(u64::from(get.last_error(cpu.gs_base)))
    });
    let set = Arc::clone(state);
    registry.register(MODULE, "WSASetLastError", move |args, cpu, _| {
        set.set_last_error(cpu.gs_base, args.rcx as u32);
        Ok(0)
    });
    // Published desktop AMD64 export tables agree on these ordinal slots.
    // They are aliases of the same named implementations, not separate ABI
    // surfaces; ordinals without a named implementation stay unresolved.
    for (symbol, ordinal) in [
        ("accept", 1),
        ("bind", 2),
        ("closesocket", 3),
        ("connect", 4),
        ("getpeername", 5),
        ("getsockname", 6),
        ("getsockopt", 7),
        ("htonl", 8),
        ("htons", 9),
        ("ioctlsocket", 10),
        ("inet_addr", 11),
        ("inet_ntoa", 12),
        ("listen", 13),
        ("ntohl", 14),
        ("ntohs", 15),
        ("recv", 16),
        ("recvfrom", 17),
        ("select", 18),
        ("send", 19),
        ("sendto", 20),
        ("setsockopt", 21),
        ("shutdown", 22),
        ("socket", 23),
        ("gethostbyname", 52),
        ("getprotobyname", 53),
        ("getprotobynumber", 54),
        ("getservbyname", 55),
        ("getservbyport", 56),
        ("gethostbyaddr", 51),
        ("gethostname", 57),
        ("WSAGetLastError", 111),
        ("WSASetLastError", 112),
        ("WSAStartup", 115),
        ("WSACleanup", 116),
        ("__WSAFDIsSet", 151),
    ] {
        registry
            .try_ordinal_alias(MODULE, symbol, ordinal)
            .expect("documented Winsock ordinal alias");
    }
    // The higher WSA gather/scatter ordinals are deliberately absent:
    // published desktop assignments for those slots vary by Windows version,
    // and there is no public Xbox-specific ordinal evidence to choose one.
    for symbol in ["WSAStartup", "WSACleanup", "socket", "closesocket"] {
        registry.set_status(MODULE, symbol, ServiceStatus::Partial);
    }
}

include!("winsock_parts/address_conversion.rs");
include!("winsock_parts/loopback.rs");
include!("winsock_parts/wsa_io.rs");
include!("winsock_parts/events_ioctl.rs");
include!("winsock_parts/service_streams.rs");
include!("winsock_parts/lifecycle_resolution.rs");
include!("winsock_parts/select_poll.rs");
include!("winsock_parts/tests_1.rs");
include!("winsock_parts/tests_2.rs");
include!("winsock_parts/tests_3.rs");
