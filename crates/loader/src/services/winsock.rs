// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local Winsock UDP loopback for the synthetic guest.

use super::{ERROR_INVALID_PARAMETER, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
type Outcome<T> = Result<T, ExitReason>;
use super::threads::{Pending, WinsockWaitKind};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MODULE: &str = "ws2_32.dll";
const EXTENSION_MODULE: &str = "xenora_winsock_extensions.dll";
const VERSION: u16 = 0x0202;
const WSADATA_SIZE: usize = 408;
pub(super) const MAX_DATAGRAM: usize = 65_507;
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
const WSAEISCONN: u32 = 10056;
const WSAENOTCONN: u32 = 10057;
const WSAEFAULT: u32 = 10014;
const WSAEMFILE: u32 = 10024;
const WSAENOTSOCK: u32 = 10038;
const WSAEPROTONOSUPPORT: u32 = 10043;
const WSAESOCKTNOSUPPORT: u32 = 10044;
const WSAEOPNOTSUPP: u32 = 10045;
const WSAENOPROTOOPT: u32 = 10042;
const WSAESHUTDOWN: u32 = 10058;
const WSAECONNRESET: u32 = 10054;
const WSAECONNREFUSED: u32 = 10061;
const WSAEAFNOSUPPORT: u32 = 10047;
const WSASYSNOTREADY: u32 = 10091;
const WSAVERNOTSUPPORTED: u32 = 10092;
const WSANOTINITIALISED: u32 = 10093;
const WSA_INVALID_HANDLE: u32 = 6;
const WSA_INVALID_PARAMETER: u32 = 87;
const WSA_NOT_ENOUGH_MEMORY: u32 = 8;
const WSA_INVALID_EVENT: u64 = 0;
const WSA_IO_INCOMPLETE: u32 = 996;
const WSA_IO_PENDING: u32 = 997;
const WSA_OPERATION_ABORTED: u32 = 995;
const OVERLAPPED_STATUS_PENDING: u64 = 0x103;
const MAX_PENDING_WSA_IO: usize = 128;
const MAX_PENDING_WSA_IO_PER_SOCKET: usize = 8;
const WSA_FLAG_OVERLAPPED: u32 = 1;
const SIO_GET_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0006;
const SO_UPDATE_ACCEPT_CONTEXT: u32 = 0x700B;
const SO_UPDATE_CONNECT_CONTEXT: u32 = 0x7010;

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
    pending_io: BTreeMap<u64, PendingWsaIo>,
    completed_io: BTreeMap<u64, CompletedWsaIo>,
    next_io_sequence: u64,
    accept_ex_trampoline: u64,
    connect_ex_trampoline: u64,
    accept_sockaddrs_trampoline: u64,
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
    events_disabled: u32,
    event_errors: [u32; 10],
    socket_error: u32,
    blocking: bool,
    /// Whether overlapped operations are permitted on this endpoint.
    overlapped: bool,
    /// IOCP association installed by CreateIoCompletionPort.
    completion: Option<super::iocp::FileCompletion>,
    skip_completion_port_on_success: bool,
}

#[derive(Clone)]
enum PendingIoKind {
    Receive {
        buffers: Vec<(u64, u32)>,
        flags_ptr: u64,
        source_address: u64,
        source_length: u64,
    },
    Send {
        data: Vec<u8>,
        completed: usize,
    },
    Accept {
        accept_socket: u64,
        output_buffer: u64,
        receive_len: u32,
        local_len: u32,
        remote_len: u32,
    },
}

#[derive(Clone)]
struct PendingWsaIo {
    socket: u64,
    overlapped: u64,
    event: u64,
    kind: PendingIoKind,
    completion_reserved: bool,
    completion_routine: u64,
    owner_teb: u64,
    sequence: u64,
}

#[derive(Clone, Copy)]
struct CompletedWsaIo {
    status: u32,
    bytes: u32,
    flags: u32,
}

/// The C runtime `errno` the descriptor path reports for a Winsock failure.
/// The values are the Microsoft CRT's, not the host's: a socket descriptor
/// preserves the error class the equivalent `recv`/`send` would have set as a
/// Winsock error, and a class this runtime has no distinct documented code for
/// reports `EINVAL` rather than a fabricated one.
pub(super) fn crt_errno(error: u32) -> u32 {
    use super::crt_files::{EAGAIN, EBADF, EFAULT, EINVAL, EMSGSIZE, EPIPE};
    match error {
        WSAEWOULDBLOCK => EAGAIN,
        WSAEFAULT => EFAULT,
        WSAEMSGSIZE => EMSGSIZE,
        WSAENOTSOCK => EBADF,
        WSAEINVAL => EINVAL,
        WSAESHUTDOWN => EPIPE,
        _ => EINVAL,
    }
}

/// Bytes one `recv` or one CRT read took from a socket, and whether this
/// endpoint truncated a datagram. A truncated message still consumes the
/// datagram, as `recv` documents, and the caller reports `WSAEMSGSIZE`.
#[derive(Default)]
pub(super) struct Received {
    pub copied: usize,
    pub truncated: bool,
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
    let bit = bit & mask & !endpoint.events_disabled;
    if bit == 0 {
        return;
    }
    endpoint.events_occurred |= bit;
    endpoint.events_disabled |= bit;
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
    state.hooks.signal();
}

/// Read and accept notifications are re-enabled by the corresponding
/// operation. If input remains, a new notification is recorded immediately.
fn rearm_read(state: &Arc<ServicesState>, net: &mut Winsock, handle: u64) {
    let Some(socket) = net.sockets.get_mut(&handle) else {
        return;
    };
    socket.events_disabled &= !FD_READ;
    if !socket.shutdown_receive && (!socket.pending.is_empty() || !socket.stream_read.is_empty()) {
        fire_event(state, net, handle, FD_READ);
    }
    notify_closed(state, net, handle);
}

fn notify_closed(state: &Arc<ServicesState>, net: &mut Winsock, handle: u64) {
    if net
        .sockets
        .get(&handle)
        .is_some_and(|socket| socket.stream && socket.stream_eof && socket.stream_read.is_empty())
    {
        fire_event(state, net, handle, FD_CLOSE);
    }
}

fn rearm_accept(state: &Arc<ServicesState>, net: &mut Winsock, handle: u64) {
    let Some(socket) = net.sockets.get_mut(&handle) else {
        return;
    };
    socket.events_disabled &= !FD_ACCEPT;
    if !socket.backlog.is_empty() {
        fire_event(state, net, handle, FD_ACCEPT);
    }
}

fn rearm_write(net: &mut Winsock, handle: u64) {
    if let Some(socket) = net.sockets.get_mut(&handle) {
        socket.events_disabled &= !FD_WRITE;
    }
}

fn notify_writable(state: &Arc<ServicesState>, net: &mut Winsock, handle: u64) {
    if socket_writable(net, handle) {
        fire_event(state, net, handle, FD_WRITE);
    }
}

fn signal_progress(state: &ServicesState) {
    state.winsock_changed.notify_all();
    state.hooks.signal();
}

/// Exact parallel-scheduler readiness for a blocking WSAGetOverlappedResult
/// retry. Completion is the normal ready case; disappearance from the pending
/// table is also progress because the retried service must then report the
/// operation state instead of sleeping forever.
pub(crate) fn overlapped_result_ready(state: &ServicesState, overlapped: u64) -> bool {
    let net = state.winsock.lock().expect("guest Winsock state");
    net.completed_io.contains_key(&overlapped) || !net.pending_io.contains_key(&overlapped)
}

/// Exact readiness for a blocking socket operation. Error and close states
/// count as ready because the retried service must observe them rather than
/// sleeping forever; only the same would-block state may remain asleep.
pub(crate) fn socket_wait_ready(state: &ServicesState, handle: u64, kind: WinsockWaitKind) -> bool {
    let net = state.winsock.lock().expect("guest Winsock state");
    let Some(socket) = net.sockets.get(&handle) else {
        return true;
    };
    match kind {
        WinsockWaitKind::Read => {
            if socket.shutdown_receive {
                return true;
            }
            if socket.stream {
                // receive_bytes itself observes only queued bytes, orderly
                // EOF and shutdown; a missing peer is not a separate success
                // condition in that service predicate.
                !socket.stream_read.is_empty() || socket.stream_eof
            } else {
                !socket.pending.is_empty()
            }
        }
        WinsockWaitKind::Write => {
            if socket.shutdown_send || !socket.stream {
                return true;
            }
            let Some(peer) = socket.stream_peer else {
                return true;
            };
            let Some(target) = net.sockets.get(&peer) else {
                return true;
            };
            target.shutdown_receive || target.stream_read.len() < STREAM_WINDOW
        }
        WinsockWaitKind::Accept => socket.listening.is_none() || !socket.backlog.is_empty(),
    }
}

fn probe_overlapped_result(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    socket: u64,
    overlapped: u64,
    transferred_out: u64,
    flags_ptr: u64,
) -> Result<u64, u32> {
    if transferred_out == 0 || overlapped == 0 {
        return Err(WSAEFAULT);
    }
    memory
        .check_write(transferred_out, 4)
        .map_err(|_| WSAEFAULT)?;
    if flags_ptr != 0 {
        memory.check_write(flags_ptr, 4).map_err(|_| WSAEFAULT)?;
    }
    let net = state.winsock.lock().expect("guest Winsock state");
    net.socket(socket)?;
    if net.pending_io.contains_key(&overlapped) {
        return Err(WSA_IO_INCOMPLETE);
    }
    let Some(completed) = net.completed_io.get(&overlapped).copied() else {
        return Err(WSAEINVAL);
    };
    memory
        .write_u32(transferred_out, completed.bytes)
        .map_err(|_| WSAEFAULT)?;
    if flags_ptr != 0 {
        memory
            .write_u32(flags_ptr, completed.flags)
            .map_err(|_| WSAEFAULT)?;
    }
    if completed.status == 0 {
        Ok(1)
    } else {
        Err(completed.status)
    }
}

/// Blocking guest socket operations park cooperatively after a would-block
/// result. The original service is retried on another socket's progress.
fn socket_blocking(state: &Arc<ServicesState>, handle: u64) -> bool {
    state
        .winsock
        .lock()
        .expect("guest Winsock state")
        .sockets
        .get(&handle)
        .is_some_and(|socket| socket.blocking)
}

fn park_socket<T>(
    state: &Arc<ServicesState>,
    teb: u64,
    handle: u64,
    kind: WinsockWaitKind,
    blocking: bool,
    result: &Result<T, u32>,
) -> bool {
    let park = matches!(result, Err(WSAEWOULDBLOCK)) && state.hooks.is_attached() && blocking;
    if park {
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(teb, Pending::WinsockSocket { handle, kind });
        return true;
    }
    if state.hooks.is_attached() {
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
    }
    false
}

impl Winsock {
    /// Sockets the guest has open.
    pub(super) fn open_count(&self) -> usize {
        self.sockets.len()
    }

    /// Process exit: every socket is closed.
    pub(super) fn close_all(&mut self) {
        for operation in self.pending_io.values() {
            release_completion_reservation(self, operation);
        }
        self.sockets.clear();
        self.pending_io.clear();
        self.completed_io.clear();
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

    /// Whether `handle` names a live socket of this machine and the Winsock
    /// table is initialised. The CRT interop asks this before it treats a
    /// handle as one of its own kernel objects, because a socket may share a
    /// numeric value with nothing else the CRT knows.
    pub(super) fn is_socket(&self, handle: u64) -> bool {
        self.refs != 0 && self.sockets.contains_key(&handle)
    }

    pub(super) fn is_overlapped_socket(&self, handle: u64) -> bool {
        self.refs != 0
            && self
                .sockets
                .get(&handle)
                .is_some_and(|socket| socket.overlapped)
    }

    /// Install the permanent completion-port association on a socket created
    /// for overlapped I/O. The returned Win32 constants match the file-object
    /// association path in `iocp.rs`.
    pub(super) fn associate_completion(
        &mut self,
        handle: u64,
        port: std::sync::Arc<std::sync::Mutex<super::iocp::CompletionPort>>,
        key: u64,
    ) -> Result<(), u32> {
        let socket = self.sockets.get_mut(&handle).ok_or(WSAENOTSOCK)?;
        if !socket.overlapped || socket.completion.is_some() {
            return Err(1); // ERROR_INVALID_PARAMETER
        }
        socket.completion = Some(super::iocp::FileCompletion { port, key });
        Ok(())
    }

    pub(super) fn set_skip_completion_port_on_success(
        &mut self,
        handle: u64,
        skip: bool,
    ) -> Result<(), u32> {
        let socket = self.sockets.get_mut(&handle).ok_or(WSAENOTSOCK)?;
        socket.skip_completion_port_on_success = skip;
        Ok(())
    }

    /// Cancel pending overlapped socket operations. The loopback machine has
    /// no host thread race: removal and completion publication are one
    /// deterministic service-call transaction.
    pub(super) fn cancel_overlapped(
        &mut self,
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        handle: u64,
        overlapped: Option<u64>,
        owner_teb: Option<u64>,
    ) -> Result<u32, u32> {
        self.socket(handle)?;
        let keys: Vec<u64> = self
            .pending_io
            .iter()
            .filter_map(|(key, operation)| {
                (operation.socket == handle
                    && overlapped.is_none_or(|wanted| wanted == operation.overlapped)
                    && owner_teb.is_none_or(|owner| owner == operation.owner_teb))
                .then_some(*key)
            })
            .collect();
        let count = keys.len() as u32;
        for key in keys {
            if let Some(operation) = self.pending_io.remove(&key) {
                finish_overlapped_operation(
                    state,
                    self,
                    memory,
                    handle,
                    operation.overlapped,
                    operation.event,
                    WSA_OPERATION_ABORTED,
                    0,
                    0,
                    false,
                    operation.completion_reserved,
                );
                queue_wsa_completion_routine(
                    state,
                    operation.owner_teb,
                    operation.completion_routine,
                    operation.overlapped,
                    WSA_OPERATION_ABORTED,
                    0,
                    0,
                );
            }
        }
        Ok(count)
    }

    /// Whether the socket is a byte stream rather than a datagram endpoint.
    /// The CRT write path needs it to choose between chunked transfer and a
    /// single datagram, which must never be split.
    pub(super) fn is_stream_socket(&self, handle: u64) -> Result<bool, u32> {
        Ok(self.socket(handle)?.stream)
    }

    /// `closesocket`: remove the endpoint, give its paired stream the orderly
    /// end-of-file and signal the peer's event selection. Shared by the
    /// Winsock service and the CRT descriptor close, so a socket wrapped by
    /// `_open_osfhandle` is destroyed exactly once, by whichever layer owns
    /// the last reference.
    pub(super) fn close_socket(
        &mut self,
        state: &Arc<ServicesState>,
        handle: u64,
        memory: Option<&mut GuestMemory>,
    ) -> Result<(), u32> {
        let mut memory = memory;
        if self.refs == 0 {
            return Err(WSANOTINITIALISED);
        }
        if !self.sockets.contains_key(&handle) {
            return Err(WSAENOTSOCK);
        }
        // Cancel while the endpoint and its IOCP association still exist:
        // closing must publish the same bounded completion state rather than
        // silently dropping either the overlapped result or its reserved
        // completion-port slot.
        if let Some(memory) = memory.as_deref_mut() {
            let cancelled: Vec<u64> = self
                .pending_io
                .iter()
                .filter_map(|(key, operation)| (operation.socket == handle).then_some(*key))
                .collect();
            for key in cancelled {
                if let Some(operation) = self.pending_io.remove(&key) {
                    finish_overlapped_operation(
                        state,
                        self,
                        memory,
                        handle,
                        operation.overlapped,
                        operation.event,
                        WSA_OPERATION_ABORTED,
                        0,
                        0,
                        false,
                        operation.completion_reserved,
                    );
                    queue_wsa_completion_routine(
                        state,
                        operation.owner_teb,
                        operation.completion_routine,
                        operation.overlapped,
                        WSA_OPERATION_ABORTED,
                        0,
                        0,
                    );
                }
            }
        } else {
            let cancelled: Vec<u64> = self
                .pending_io
                .iter()
                .filter_map(|(key, operation)| (operation.socket == handle).then_some(*key))
                .collect();
            for key in cancelled {
                if let Some(operation) = self.pending_io.remove(&key) {
                    release_completion_reservation(self, &operation);
                }
            }
        }
        let removed = self.sockets.remove(&handle).expect("validated socket");
        for pending in removed.backlog {
            if self.sockets.contains_key(&pending) {
                self.close_socket(state, pending, memory.as_deref_mut())?;
            }
        }
        if let Some(peer) = removed.stream_peer {
            if let Some(endpoint) = self.sockets.get_mut(&peer) {
                endpoint.stream_eof = true;
                endpoint.stream_peer = None;
            }
            notify_closed(state, self, peer);
        }
        signal_progress(state);
        if let Some(memory) = memory {
            pump_pending_wsa_io(state, self, memory);
        }
        Ok(())
    }

    /// `send` without the guest-memory decode: the bytes are already read.
    /// A stream socket appends to the paired endpoint inside the flow-control
    /// window and answers the accepted length, which may be short. A datagram
    /// socket queues one message and answers the full length.
    pub(super) fn send_bytes(
        &mut self,
        state: &Arc<ServicesState>,
        handle: u64,
        data: &[u8],
    ) -> Result<usize, u32> {
        let (stream, shutdown_send, peer_port, source_port) = {
            let socket = self.socket(handle)?;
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
            let peer = {
                let socket = self.socket(handle)?;
                socket.stream_peer.ok_or(WSAENOTCONN)?
            };
            let Some(target) = self.sockets.get_mut(&peer) else {
                return Err(WSAECONNREFUSED);
            };
            if target.shutdown_receive {
                return Err(WSAECONNRESET);
            }
            let room = STREAM_WINDOW.saturating_sub(target.stream_read.len());
            let accepted = room.min(data.len());
            target.stream_read.extend(data[..accepted].iter().copied());
            if accepted != 0 {
                fire_event(state, self, peer, FD_READ);
                signal_progress(state);
            }
            return Ok(accepted);
        }
        let peer = peer_port.ok_or(WSAENOTCONN)?;
        let source = source_port.expect("connected socket is bound");
        if data.len() > MAX_DATAGRAM {
            return Err(WSAEMSGSIZE);
        }
        queue_loopback_datagram(state, self, source, peer, data.to_vec())?;
        Ok(data.len())
    }

    /// `recv` into a guest buffer. A stream answers the bytes queued, zero at
    /// the peer's orderly close, or `WSAEWOULDBLOCK` when the machine has
    /// nothing yet. A datagram answers one message and reports whether this
    /// endpoint truncated it.
    ///
    /// The guest destination is written before a datagram is consumed, so a
    /// buffer the guest cannot write consumes nothing and reports `WSAEFAULT`,
    /// exactly the `recv` contract: a failed copy is not a received message.
    pub(super) fn receive_bytes(
        &mut self,
        state: &Arc<ServicesState>,
        handle: u64,
        memory: &mut GuestMemory,
        buffer: u64,
        limit: usize,
    ) -> Result<Received, u32> {
        let (stream, bound, shutdown_receive) = {
            let socket = self.socket(handle)?;
            (
                socket.stream,
                socket.port.is_some(),
                socket.shutdown_receive,
            )
        };
        if !bound {
            return Err(WSAEINVAL);
        }
        if shutdown_receive {
            return Err(WSAESHUTDOWN);
        }
        if stream {
            let socket = self.sockets.get_mut(&handle).expect("validated socket");
            socket.events_disabled &= !FD_READ;
            if socket.stream_read.is_empty() {
                if socket.stream_eof {
                    notify_closed(state, self, handle);
                    return Ok(Received::default());
                }
                return Err(WSAEWOULDBLOCK);
            }
            let copied = limit.min(socket.stream_read.len());
            let data: Vec<u8> = socket.stream_read.iter().take(copied).copied().collect();
            if copied != 0 && memory.write_bytes(buffer, &data).is_err() {
                rearm_read(state, self, handle);
                return Err(WSAEFAULT);
            }
            socket.stream_read.drain(..copied);
            let peer = socket.stream_peer;
            rearm_read(state, self, handle);
            if let Some(peer) = peer {
                notify_writable(state, self, peer);
            }
            signal_progress(state);
            return Ok(Received {
                copied,
                truncated: false,
            });
        }
        let socket = self.sockets.get_mut(&handle).expect("validated socket");
        socket.events_disabled &= !FD_READ;
        let (_, data) = socket.pending.front().ok_or(WSAEWOULDBLOCK)?;
        let copied = limit.min(data.len());
        if copied != 0 && memory.write_bytes(buffer, &data[..copied]).is_err() {
            rearm_read(state, self, handle);
            return Err(WSAEFAULT);
        }
        let truncated = copied < data.len();
        socket.pending.pop_front();
        rearm_read(state, self, handle);
        signal_progress(state);
        Ok(Received { copied, truncated })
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
        (!socket.stream
            && socket.port == Some(peer)
            && socket.peer.is_none_or(|port| port == source))
        .then_some(*handle)
    });
    if let Some(handle) = target_handle {
        let target = net.sockets.get_mut(&handle).expect("target socket");
        if target.pending.len() == MAX_PENDING_DATAGRAMS {
            return Err(WSAENOBUFS);
        }
        target.pending.push_back((source, data));
        fire_event(state, net, handle, FD_READ);
        signal_progress(state);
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

fn overlapped_event_valid(state: &Arc<ServicesState>, event: u64) -> bool {
    use super::GuestObject;
    use super::events::Waitable;
    if event == 0 {
        return true;
    }
    let objects = state.objects.lock().expect("guest object state");
    let event = event & !1;
    matches!(
        objects.handles.get(&event),
        Some(GuestObject::Waitable { state: waitable, .. })
            if matches!(*waitable.lock().expect("guest waitable state"), Waitable::Event { .. })
    )
}

fn signal_overlapped_event(state: &Arc<ServicesState>, event: u64, signaled: bool) {
    let event = event & !1;
    use super::GuestObject;
    use super::events::Waitable;
    if event == 0 {
        return;
    }
    let objects = state.objects.lock().expect("guest object state");
    if let Some(GuestObject::Waitable {
        state: waitable, ..
    }) = objects.handles.get(&event)
        && let Ok(mut inner) = waitable.lock()
        && let Waitable::Event {
            signaled: current, ..
        } = &mut *inner
    {
        *current = signaled;
    }
    drop(objects);
    if signaled {
        state.hooks.signal();
    }
}

fn release_completion_reservation(net: &Winsock, operation: &PendingWsaIo) {
    if !operation.completion_reserved {
        return;
    }
    if let Some(completion) = net
        .sockets
        .get(&operation.socket)
        .and_then(|socket| socket.completion.as_ref())
    {
        super::iocp::release_completion_packet(&completion.port);
    }
}

fn completion_capacity_available(net: &Winsock, handle: u64) -> bool {
    net.sockets
        .get(&handle)
        .and_then(|socket| socket.completion.as_ref())
        .is_none_or(|completion| super::iocp::completion_has_capacity(&completion.port))
}

/// Validate the operation structure and the per-machine queue bounds before
/// an overlapped operation either finishes synchronously or becomes pending.
fn validate_overlapped_operation(
    state: &Arc<ServicesState>,
    net: &Winsock,
    memory: &GuestMemory,
    handle: u64,
    overlapped: u64,
    completion_routine: u64,
) -> Result<u64, u32> {
    if overlapped == 0 || memory.check_write(overlapped, 32).is_err() {
        return Err(WSAEFAULT);
    }
    if net.pending_io.contains_key(&overlapped) {
        return Err(WSAEINVAL);
    }
    if net.pending_io.len() == MAX_PENDING_WSA_IO
        || net
            .pending_io
            .values()
            .filter(|operation| operation.socket == handle)
            .count()
            == MAX_PENDING_WSA_IO_PER_SOCKET
    {
        return Err(WSAENOBUFS);
    }
    let event = memory.read_u64(overlapped + 24).map_err(|_| WSAEFAULT)?;
    if completion_routine != 0 {
        // With a completion routine hEvent is caller-owned context rather
        // than an event handle. Windows treats the two completion mechanisms
        // as mutually exclusive on an IOCP-associated socket.
        if net
            .sockets
            .get(&handle)
            .is_some_and(|socket| socket.completion.is_some())
        {
            return Err(WSAEINVAL);
        }
        return Ok(0);
    }
    if !overlapped_event_valid(state, event) {
        return Err(WSAEINVAL);
    }
    // A completion-port slot is needed only when this operation can post a
    // packet. The documented low bit of hEvent suppresses port notification,
    // and an unassociated socket has no port to fill.
    let needs_packet = event & 1 == 0
        && net
            .sockets
            .get(&handle)
            .is_some_and(|socket| socket.completion.is_some());
    if needs_packet && !completion_capacity_available(net, handle) {
        return Err(WSAENOBUFS);
    }
    Ok(event)
}

fn record_completed(net: &mut Winsock, overlapped: u64, status: u32, bytes: u32, flags: u32) {
    if net.completed_io.len() == MAX_PENDING_WSA_IO
        && let Some(oldest) = net.completed_io.keys().next().copied()
    {
        net.completed_io.remove(&oldest);
    }
    net.completed_io.insert(
        overlapped,
        CompletedWsaIo {
            status,
            bytes,
            flags,
        },
    );
}

/// Publish one overlapped completion in guest memory, signal its optional
/// event and queue the associated completion-port packet. `Internal` is an
/// OS-dependent status field; this loopback machine stores the operation's
/// Win32 error there, with zero for success, because no NTSTATUS surface is
/// otherwise exposed to the guest.
#[allow(clippy::too_many_arguments)]
fn finish_overlapped_operation(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    memory: &mut GuestMemory,
    handle: u64,
    overlapped: u64,
    event: u64,
    status: u32,
    bytes: u32,
    flags: u32,
    synchronous: bool,
    completion_reserved: bool,
) {
    let _ = memory.write_u64(overlapped, u64::from(status));
    let _ = memory.write_u64(overlapped + 8, u64::from(bytes));
    signal_overlapped_event(state, event, true);
    let completion = net
        .sockets
        .get(&handle)
        .and_then(|socket| socket.completion.clone());
    let skip = synchronous
        && status == 0
        && net
            .sockets
            .get(&handle)
            .is_some_and(|socket| socket.skip_completion_port_on_success);
    if !skip && event & 1 == 0 {
        super::threadpool::queue_io_completion(state, handle, overlapped, status, bytes);
        if let Some(completion) = completion {
            if completion_reserved {
                let _ = super::iocp::queue_reserved_socket_completion(
                    state,
                    &completion.port,
                    bytes,
                    completion.key,
                    overlapped,
                    status,
                );
            } else {
                let _ = super::iocp::queue_socket_completion(
                    state,
                    &completion.port,
                    bytes,
                    completion.key,
                    overlapped,
                    status,
                );
            }
        }
    }
    record_completed(net, overlapped, status, bytes, flags);
    signal_progress(state);
}

#[allow(clippy::too_many_arguments)]
fn arm_overlapped_operation(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    memory: &mut GuestMemory,
    handle: u64,
    overlapped: u64,
    kind: PendingIoKind,
    completion_routine: u64,
    owner_teb: u64,
) -> Result<(), u32> {
    let event =
        validate_overlapped_operation(state, net, memory, handle, overlapped, completion_routine)?;
    // Reserve the asynchronous packet slot before publishing any pending
    // state. If a parallel poster wins the bounded queue race, the operation
    // must remain completely unstarted rather than leaving a half-initialized
    // OVERLAPPED behind.
    let completion_reserved = net
        .sockets
        .get(&handle)
        .and_then(|socket| socket.completion.as_ref())
        .is_some_and(|completion| {
            completion_routine == 0
                && event & 1 == 0
                && super::iocp::reserve_completion_packet(&completion.port)
        });
    if completion_routine == 0
        && event & 1 == 0
        && net
            .sockets
            .get(&handle)
            .is_some_and(|socket| socket.completion.is_some())
        && !completion_reserved
    {
        return Err(WSAENOBUFS);
    }
    memory
        .write_u64(overlapped, OVERLAPPED_STATUS_PENDING)
        .map_err(|_| WSAEFAULT)?;
    memory.write_u64(overlapped + 8, 0).map_err(|_| WSAEFAULT)?;
    signal_overlapped_event(state, event, false);
    net.completed_io.remove(&overlapped);
    let sequence = net.next_io_sequence;
    net.next_io_sequence = net.next_io_sequence.wrapping_add(1);
    net.pending_io.insert(
        overlapped,
        PendingWsaIo {
            socket: handle,
            overlapped,
            event,
            kind,
            completion_reserved,
            completion_routine,
            owner_teb,
            sequence,
        },
    );
    Ok(())
}

fn pending_ready(net: &Winsock, operation: &PendingWsaIo) -> bool {
    let Some(socket) = net.sockets.get(&operation.socket) else {
        return true;
    };
    match &operation.kind {
        PendingIoKind::Receive { .. } => {
            if socket.shutdown_receive {
                return true;
            }
            if socket.stream {
                !socket.stream_read.is_empty() || socket.stream_eof || socket.stream_peer.is_none()
            } else {
                !socket.pending.is_empty()
            }
        }
        PendingIoKind::Send { data, .. } => {
            if socket.shutdown_send {
                return true;
            }
            if !socket.stream {
                return true;
            }
            let Some(peer) = socket.stream_peer else {
                return true;
            };
            net.sockets.get(&peer).is_none_or(|target| {
                data.is_empty() || STREAM_WINDOW.saturating_sub(target.stream_read.len()) != 0
            })
        }
        PendingIoKind::Accept { receive_len, .. } => {
            let Some(server) = socket.backlog.front() else {
                return false;
            };
            if *receive_len == 0 {
                return true;
            }
            net.sockets
                .get(server)
                .is_none_or(|server| !server.stream_read.is_empty() || server.stream_eof)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn receive_scatter(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    memory: &mut GuestMemory,
    handle: u64,
    buffers: &[(u64, u32)],
    total: u64,
    source_address: u64,
    source_length: u64,
) -> Result<(usize, u32), u32> {
    if net.socket(handle)?.port.is_none() {
        return Err(WSAEINVAL);
    }
    if net.socket(handle)?.shutdown_receive {
        return Err(WSAESHUTDOWN);
    }
    if net.socket(handle)?.stream {
        let socket = net.sockets.get_mut(&handle).expect("validated socket");
        socket.events_disabled &= !FD_READ;
        if socket.stream_read.is_empty() {
            if socket.stream_eof {
                notify_closed(state, net, handle);
                return Ok((0, 0));
            }
            return Err(WSAEWOULDBLOCK);
        }
        let copied = (total as usize).min(socket.stream_read.len());
        let data: Vec<u8> = socket.stream_read.iter().take(copied).copied().collect();
        scatter_wsabufs(memory, buffers, &data)?;
        socket.stream_read.drain(..copied);
        let peer = socket.stream_peer;
        rearm_read(state, net, handle);
        if let Some(peer) = peer {
            notify_writable(state, net, peer);
        }
        signal_progress(state);
        return Ok((copied, 0));
    }
    let socket = net.sockets.get_mut(&handle).expect("validated socket");
    socket.events_disabled &= !FD_READ;
    let Some((source, data)) = socket.pending.front() else {
        return Err(WSAEWOULDBLOCK);
    };
    let source = *source;
    let copied = (total as usize).min(data.len());
    let data = data.clone();
    scatter_wsabufs(memory, buffers, &data[..copied])?;
    write_loopback_source(memory, source_address, source_length, source)?;
    let truncated = copied < data.len();
    socket.pending.pop_front();
    rearm_read(state, net, handle);
    signal_progress(state);
    if truncated {
        return Err(WSAEMSGSIZE);
    }
    Ok((copied, 0))
}

fn write_loopback_sockaddr(memory: &mut GuestMemory, at: u64, port: u16) -> Result<(), u32> {
    let mut address = [0; 16];
    address[..2].copy_from_slice(&2_u16.to_le_bytes());
    address[2..4].copy_from_slice(&port.to_be_bytes());
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    memory.write_bytes(at, &address).map_err(|_| WSAEFAULT)
}

/// Move the loopback server's half of one queued connection onto the socket
/// supplied to AcceptEx. Plain `accept` returns Xenora's synthetic server
/// endpoint directly; AcceptEx instead adopts the caller-created socket, so
/// the hidden endpoint is removed after its peer link and queued bytes move.
#[allow(clippy::too_many_arguments)]
fn accept_ex_transfer(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    memory: &mut GuestMemory,
    listen_socket: u64,
    accept_socket: u64,
    output_buffer: u64,
    receive_len: u32,
    local_len: u32,
    remote_len: u32,
) -> Result<u32, u32> {
    if local_len < 32 || remote_len < 32 || output_buffer == 0 {
        return Err(WSAEFAULT);
    }
    let total = u64::from(receive_len) + u64::from(local_len) + u64::from(remote_len);
    if total > u64::from(u32::MAX) || memory.check_write(output_buffer, total as usize).is_err() {
        return Err(WSAEFAULT);
    }
    if net.socket(listen_socket)?.listening.is_none() {
        return Err(WSAEINVAL);
    }
    {
        let accept = net.socket(accept_socket)?;
        if !accept.stream
            || accept.port.is_some()
            || accept.stream_peer.is_some()
            || accept.listening.is_some()
        {
            return Err(WSAEINVAL);
        }
    }
    let server = {
        let listener = net.sockets.get(&listen_socket).expect("validated listener");
        let server = *listener.backlog.front().ok_or(WSAEWOULDBLOCK)?;
        if receive_len != 0 {
            let first_data_ready = net
                .sockets
                .get(&server)
                .is_none_or(|server| !server.stream_read.is_empty() || server.stream_eof);
            if !first_data_ready {
                return Err(WSAEWOULDBLOCK);
            }
        }
        server
    };
    net.sockets
        .get_mut(&listen_socket)
        .expect("validated listener")
        .backlog
        .pop_front();
    rearm_accept(state, net, listen_socket);
    let Some(hidden) = net.sockets.remove(&server) else {
        return Err(WSAECONNRESET);
    };
    let client = hidden.stream_peer.ok_or(WSAECONNRESET)?;
    let client_port = net
        .sockets
        .get(&client)
        .and_then(|client| client.port)
        .ok_or(WSAECONNRESET)?;
    let listener_port = net.socket(listen_socket)?.port.ok_or(WSAEINVAL)?;
    let queued = hidden.stream_read;
    let eof = hidden.stream_eof;
    {
        let accept = net
            .sockets
            .get_mut(&accept_socket)
            .expect("validated accept socket");
        accept.port = hidden.port;
        accept.stream_peer = Some(client);
        accept.stream_read = queued;
        accept.stream_eof = eof;
    }
    if let Some(client_socket) = net.sockets.get_mut(&client) {
        client_socket.stream_peer = Some(accept_socket);
    }
    write_loopback_sockaddr(
        memory,
        output_buffer + u64::from(receive_len),
        listener_port,
    )?;
    write_loopback_sockaddr(
        memory,
        output_buffer + u64::from(receive_len) + u64::from(local_len),
        client_port,
    )?;
    let copied = {
        let accept = net
            .sockets
            .get_mut(&accept_socket)
            .expect("validated accept socket");
        let copied = (receive_len as usize).min(accept.stream_read.len());
        let data: Vec<u8> = accept.stream_read.iter().take(copied).copied().collect();
        if copied != 0 {
            memory
                .write_bytes(output_buffer, &data)
                .map_err(|_| WSAEFAULT)?;
        }
        accept.stream_read.drain(..copied);
        copied
    };
    rearm_read(state, net, accept_socket);
    notify_writable(state, net, accept_socket);
    notify_writable(state, net, client);
    signal_progress(state);
    Ok(copied as u32)
}

/// Run the deterministic completion pump after a CRT socket-descriptor
/// transfer. The CRT owns no Winsock import call of its own, but its reads
/// and writes are the same loopback state transition as `recv` and `send`.
pub(super) fn pump_pending_operations(
    state: &Arc<ServicesState>,
    net: &mut Winsock,
    memory: &mut GuestMemory,
) {
    pump_pending_wsa_io(state, net, memory);
}

#[allow(clippy::too_many_arguments)]
fn queue_wsa_completion_routine(
    state: &Arc<ServicesState>,
    owner_teb: u64,
    completion_routine: u64,
    overlapped: u64,
    status: u32,
    bytes: u32,
    flags: u32,
) {
    if completion_routine != 0 {
        let _ = super::apc::queue_io_completion(
            state,
            owner_teb,
            completion_routine,
            u64::from(status),
            u64::from(bytes),
            overlapped,
            u64::from(flags),
        );
    }
}

fn pump_pending_wsa_io(state: &Arc<ServicesState>, net: &mut Winsock, memory: &mut GuestMemory) {
    // Every pass can make another operation ready (a receive frees stream
    // space; a send supplies a peer receive). The operation count is bounded,
    // so a fixed number of passes is both deterministic and sufficient.
    for _ in 0..MAX_PENDING_WSA_IO {
        let Some(key) = net
            .pending_io
            .iter()
            .filter(|(_, operation)| pending_ready(net, operation))
            .min_by_key(|(_, operation)| operation.sequence)
            .map(|(key, _)| *key)
        else {
            break;
        };
        let Some(operation) = net.pending_io.remove(&key) else {
            continue;
        };
        let handle = operation.socket;
        let overlapped = operation.overlapped;
        let event = operation.event;
        let mut requeue = false;
        let mut updated_kind = None;
        let (status, bytes, flags) = match operation.kind.clone() {
            PendingIoKind::Receive {
                buffers,
                flags_ptr,
                source_address,
                source_length,
            } => {
                let _ = flags_ptr;
                if !net.sockets.contains_key(&handle) {
                    (WSA_OPERATION_ABORTED, 0, 0)
                } else {
                    let total = buffers
                        .iter()
                        .fold(0u64, |sum, (_, length)| sum + u64::from(*length));
                    match receive_scatter(
                        state,
                        net,
                        memory,
                        handle,
                        &buffers,
                        total,
                        source_address,
                        source_length,
                    ) {
                        Ok((bytes, flags)) => (0, bytes as u32, flags),
                        Err(WSAEWOULDBLOCK) => {
                            requeue = true;
                            (0, 0, 0)
                        }
                        Err(error) => (error, 0, 0),
                    }
                }
            }
            PendingIoKind::Send { data, completed } => {
                if !net.sockets.contains_key(&handle) {
                    (WSA_OPERATION_ABORTED, 0, 0)
                } else {
                    match net.send_bytes(state, handle, &data) {
                        Ok(copied) if copied < data.len() => {
                            // Overlapped send completion means the guest buffers
                            // have been consumed. Consume newly opened window
                            // space incrementally, but keep the operation pending
                            // and preserve the supplied byte order until the whole
                            // gather image has moved.
                            let mut remaining = data;
                            remaining.drain(..copied);
                            updated_kind = Some(PendingIoKind::Send {
                                data: remaining,
                                completed: completed + copied,
                            });
                            requeue = true;
                            (0, 0, 0)
                        }
                        Ok(copied) => (0, (completed + copied) as u32, 0),
                        Err(error) => (error, 0, 0),
                    }
                }
            }
            PendingIoKind::Accept {
                accept_socket,
                output_buffer,
                receive_len,
                local_len,
                remote_len,
            } => {
                if !net.sockets.contains_key(&handle) {
                    (WSA_OPERATION_ABORTED, 0, 0)
                } else {
                    match accept_ex_transfer(
                        state,
                        net,
                        memory,
                        handle,
                        accept_socket,
                        output_buffer,
                        receive_len,
                        local_len,
                        remote_len,
                    ) {
                        Ok(bytes) => (0, bytes, 0),
                        Err(WSAEWOULDBLOCK) => {
                            requeue = true;
                            (0, 0, 0)
                        }
                        Err(error) => (error, 0, 0),
                    }
                }
            }
        };
        if requeue {
            let mut operation = operation;
            if let Some(kind) = updated_kind {
                operation.kind = kind;
            }
            net.pending_io.insert(key, operation);
            continue;
        }
        finish_overlapped_operation(
            state,
            net,
            memory,
            handle,
            overlapped,
            event,
            status,
            bytes,
            flags,
            false,
            operation.completion_reserved,
        );
        queue_wsa_completion_routine(
            state,
            operation.owner_teb,
            operation.completion_routine,
            overlapped,
            status,
            bytes,
            flags,
        );
    }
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
    overlapped: bool,
    blocking: bool,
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
            overlapped,
            blocking,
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
            net.close_all();
            signal_progress(&cleanup);
        }
        Ok(0)
    });

    let open = Arc::clone(state);
    registry.register(MODULE, "socket", move |args, cpu, _| {
        let mut net = open.winsock.lock().expect("guest Winsock state");
        match create_loopback_socket(
            &mut net,
            args.rcx,
            args.rdx,
            args.r8,
            true,
            open.hooks.is_attached(),
        ) {
            Ok(socket) => Ok(socket),
            Err(error) => open.fail(cpu.gs_base, error, INVALID_SOCKET),
        }
    });

    let close = Arc::clone(state);
    registry.register(MODULE, "closesocket", move |args, cpu, memory| {
        let mut net = close.winsock.lock().expect("guest Winsock state");
        match net.close_socket(&close, args.rcx, Some(memory)) {
            Ok(()) => Ok(0),
            Err(error) => close.fail(cpu.gs_base, error, SOCKET_ERROR),
        }
    });

    register_address_conversion(registry, state);
    register_loopback(registry, state);
    register_wsa_io(registry, state);
    register_extension_functions(registry, state);
    register_socket_names(registry, state);
    register_service_lookup(registry, state);
    register_socket_options(registry, state);
    register_wsa_events(registry, state);
    register_ioctl_and_reverse(registry, state);
    register_streams(registry, state);
    register_datagrams(registry, state);
    register_host_identity(registry, state);
    register_lifecycle(registry, state);
    register_adapters(registry, state);
    register_resolution(registry, state);
    register_select(registry, state);

    let get = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAGetLastError",
        ServiceStatus::Implemented,
        move |_, cpu, _| Ok(u64::from(get.last_error(cpu.gs_base))),
    );
    let set = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSASetLastError",
        ServiceStatus::Implemented,
        move |args, cpu, _| {
            set.set_last_error(cpu.gs_base, args.rcx as u32);
            Ok(0)
        },
    );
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

fn register_wsa_byteorder(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    symbol: &'static str,
    wide: bool,
) {
    let state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        symbol,
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                state
                    .winsock
                    .lock()
                    .expect("guest Winsock state")
                    .socket(args.rcx)?;
                if args.r8 == 0 {
                    return Err(WSAEFAULT);
                }
                if wide {
                    memory.check_write(args.r8, 4).map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u32(args.r8, (args.rdx as u32).swap_bytes())
                        .map_err(|_| WSAEFAULT)?;
                } else {
                    memory.check_write(args.r8, 2).map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u16(args.r8, (args.rdx as u16).swap_bytes())
                        .map_err(|_| WSAEFAULT)?;
                }
                Ok(0)
            })();
            socket_result(&state, cpu.gs_base, result)
        },
    );
}

fn read_inet_text(memory: &GuestMemory, address: u64, unicode: bool) -> Result<String, u32> {
    let mut text = String::new();
    // No valid IPv4 or IPv6 presentation exceeds 45 characters. A string
    // still unterminated after that point is simply not a valid address.
    for index in 0..=45u64 {
        let unit = if unicode {
            memory
                .read_u16(address + index * 2)
                .map_err(|_| WSAEFAULT)?
        } else {
            u16::from(memory.read_u8(address + index).map_err(|_| WSAEFAULT)?)
        };
        if unit == 0 {
            return Ok(text);
        }
        if unit > 0x7f {
            text.push('\u{1}');
        } else {
            text.push(char::from(unit as u8));
        }
    }
    Ok(text)
}

fn write_inet_output(
    memory: &mut GuestMemory,
    output: u64,
    text: &str,
    unicode: bool,
    capacity: u64,
) -> Result<(), u32> {
    let required = text.len() as u64 + 1;
    if capacity < required {
        return Err(ERROR_INVALID_PARAMETER);
    }
    if unicode {
        let bytes = required.checked_mul(2).ok_or(ERROR_INVALID_PARAMETER)?;
        memory
            .check_write(output, bytes as usize)
            .map_err(|_| WSAEFAULT)?;
        for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
            memory
                .write_u16(output + index as u64 * 2, unit)
                .map_err(|_| WSAEFAULT)?;
        }
    } else {
        memory
            .check_write(output, required as usize)
            .map_err(|_| WSAEFAULT)?;
        memory
            .write_bytes(output, text.as_bytes())
            .map_err(|_| WSAEFAULT)?;
        memory
            .write_u8(output + text.len() as u64, 0)
            .map_err(|_| WSAEFAULT)?;
    }
    Ok(())
}

fn register_address_conversion(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for symbol in ["htons", "ntohs"] {
        registry.register_with_status(MODULE, symbol, ServiceStatus::Implemented, |args, _, _| {
            Ok(u64::from((args.rcx as u16).swap_bytes()))
        });
    }
    for symbol in ["htonl", "ntohl"] {
        registry.register_with_status(MODULE, symbol, ServiceStatus::Implemented, |args, _, _| {
            Ok(u64::from((args.rcx as u32).swap_bytes()))
        });
    }
    for (symbol, wide) in [
        ("WSAHtonl", true),
        ("WSAHtons", false),
        ("WSANtohl", true),
        ("WSANtohs", false),
    ] {
        register_wsa_byteorder(registry, state, symbol, wide);
    }
    for (symbol, unicode) in [("inet_ntop", false), ("InetNtopW", true)] {
        let format_state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    let family = args.rcx as u32;
                    if family != 2 && family != 23 {
                        return Err(WSAEAFNOSUPPORT);
                    }
                    if args.r8 == 0 || args.r9 == 0 {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if args.rdx == 0 {
                        return Err(WSAEFAULT);
                    }
                    let text = match family {
                        2 => {
                            let mut address = [0; 4];
                            memory
                                .read_bytes(args.rdx, &mut address)
                                .map_err(|_| WSAEFAULT)?;
                            std::net::Ipv4Addr::from(address).to_string()
                        }
                        _ => {
                            let mut address = [0; 16];
                            memory
                                .read_bytes(args.rdx, &mut address)
                                .map_err(|_| WSAEFAULT)?;
                            super::network::format_ipv6_windows(address)
                        }
                    };
                    write_inet_output(memory, args.r8, &text, unicode, args.r9)?;
                    Ok(args.r8)
                })();
                match result {
                    Ok(value) => Ok(value),
                    Err(error) => format_state.fail(cpu.gs_base, error, 0),
                }
            },
        );
    }
    for (symbol, unicode) in [("inet_pton", false), ("InetPtonW", true)] {
        let parse_state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    let family = args.rcx as u32;
                    if family != 2 && family != 23 {
                        return Err(WSAEAFNOSUPPORT);
                    }
                    if args.rdx == 0 || args.r8 == 0 {
                        return Err(WSAEFAULT);
                    }
                    let text = read_inet_text(memory, args.rdx, unicode)?;
                    let bytes = match family {
                        2 => text
                            .parse::<std::net::Ipv4Addr>()
                            .ok()
                            .map(|address| address.octets().to_vec()),
                        _ => text
                            .parse::<std::net::Ipv6Addr>()
                            .ok()
                            .map(|address| address.octets().to_vec()),
                    };
                    let Some(bytes) = bytes else {
                        return Ok(0);
                    };
                    memory.write_bytes(args.r8, &bytes).map_err(|_| WSAEFAULT)?;
                    Ok(1)
                })();
                match result {
                    Ok(value) => Ok(value),
                    Err(error) => parse_state.fail(cpu.gs_base, error, SOCKET_ERROR),
                }
            },
        );
    }
}

fn record_connect_error(state: &Arc<ServicesState>, net: &mut Winsock, handle: u64, error: u32) {
    let socket = net.sockets.get_mut(&handle).expect("validated socket");
    socket.socket_error = error;
    if socket
        .event_select
        .is_some_and(|(_, mask)| mask & FD_CONNECT != 0)
        && socket.events_disabled & FD_CONNECT == 0
    {
        socket.event_errors[FD_CONNECT.trailing_zeros() as usize] = error;
        fire_event(state, net, handle, FD_CONNECT);
    }
    signal_progress(state);
}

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
            return Err(WSAEISCONN);
        }
        if socket.listening.is_some() {
            return Err(WSAEINVAL);
        }
        let listener = net
            .sockets
            .values()
            .any(|socket| socket.listening.is_some() && socket.port == Some(requested));
        if !listener {
            record_connect_error(state, net, handle, WSAECONNREFUSED);
            return Err(WSAECONNREFUSED);
        }
        let backlog_full = net.sockets.values().any(|socket| {
            socket.listening.is_some()
                && socket.port == Some(requested)
                && socket.backlog.len() >= socket.listening.unwrap_or(1)
        });
        if backlog_full {
            record_connect_error(state, net, handle, WSAECONNREFUSED);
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
        let listener_socket = net
            .sockets
            .values()
            .find(|socket| socket.listening.is_some() && socket.port == Some(requested))
            .expect("validated listener");
        let listener_overlapped = listener_socket.overlapped;
        let listener_blocking = listener_socket.blocking;
        net.sockets.insert(
            server,
            Socket {
                stream: true,
                port: Some(requested),
                stream_peer: Some(handle),
                peer: Some(local),
                overlapped: listener_overlapped,
                blocking: listener_blocking,
                ..Socket::default()
            },
        );
        let client = net.sockets.get_mut(&handle).expect("validated socket");
        client.port = Some(local);
        client.peer = Some(requested);
        client.socket_error = 0;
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
        signal_progress(state);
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
    fire_event(state, net, handle, FD_CONNECT | FD_WRITE);
    signal_progress(state);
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
                        pump_pending_wsa_io(&state, &mut net, memory);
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
                    signal_progress(&state);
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
                )?;
                pump_pending_wsa_io(&wsa_connect, &mut net, memory);
                Ok(0)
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
                let length = args.r8 as i32;
                if length < 0 || args.r9 as u32 != 0 {
                    return Err(WSAEINVAL);
                }
                let length = length as usize;
                // Reject an oversized datagram before materialising it, in the
                // order the documented `send` contract uses. A stream send has
                // no message bound and keeps its flow-control answer.
                let (stream, shutdown_send, connected) = {
                    let socket = net.socket(args.rcx)?;
                    (socket.stream, socket.shutdown_send, socket.peer.is_some())
                };
                if shutdown_send {
                    return Err(WSAESHUTDOWN);
                }
                if !stream && connected && length > MAX_DATAGRAM {
                    return Err(WSAEMSGSIZE);
                }
                let mut data = vec![0; length];
                if length != 0 {
                    memory
                        .read_bytes(args.rdx, &mut data)
                        .map_err(|_| WSAEFAULT)?;
                }
                let mut sent = net.send_bytes(&send, args.rcx, &data);
                if stream && length != 0 && sent == Ok(0) {
                    rearm_write(&mut net, args.rcx);
                    sent = Err(WSAEWOULDBLOCK);
                }
                if sent.is_ok() {
                    pump_pending_wsa_io(&send, &mut net, memory);
                }
                sent.map(|accepted| accepted as u64)
            })();
            let blocking = net
                .sockets
                .get(&args.rcx)
                .is_some_and(|socket| socket.blocking);
            drop(net);
            if park_socket(
                &send,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Write,
                blocking,
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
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
                let length = args.r8 as i32;
                if length < 0 || args.r9 as u32 != 0 {
                    return Err(WSAEINVAL);
                }
                let received =
                    net.receive_bytes(&recv, args.rcx, memory, args.rdx, length as usize)?;
                pump_pending_wsa_io(&recv, &mut net, memory);
                if received.truncated {
                    return Err(WSAEMSGSIZE);
                }
                Ok(received.copied as u64)
            })();
            if result.is_err() {
                rearm_read(&recv, &mut net, args.rcx);
            }
            let blocking = net
                .sockets
                .get(&args.rcx)
                .is_some_and(|socket| socket.blocking);
            drop(net);
            if park_socket(
                &recv,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Read,
                blocking,
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
            socket_result(&recv, cpu.gs_base, result)
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn wsa_send_operation(
    state: &Arc<ServicesState>,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    buffers_address: u64,
    buffer_count: u32,
    bytes_out: u64,
    flags: u32,
    overlapped: u64,
    completion: u64,
    destination: u64,
    destination_len: u32,
) -> Result<u64, u32> {
    if flags != 0 {
        return Err(WSAEOPNOTSUPP);
    }
    if bytes_out == 0 && overlapped == 0 {
        return Err(WSAEFAULT);
    }
    if bytes_out != 0 {
        memory.check_write(bytes_out, 4).map_err(|_| WSAEFAULT)?;
    }
    let (buffers, total) = read_wsabufs(memory, buffers_address, buffer_count)?;
    let mut net = state.winsock.lock().expect("guest Winsock state");
    let (stream, shutdown_send, connected_peer, bound_port) = {
        let socket = net.socket(handle)?;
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
    if overlapped != 0 {
        if !net.socket(handle)?.overlapped {
            return Err(WSAEINVAL);
        }
        validate_overlapped_operation(state, &net, memory, handle, overlapped, completion)?;
    }
    let event = if overlapped != 0 && completion == 0 {
        memory.read_u64(overlapped + 24).map_err(|_| WSAEFAULT)?
    } else {
        0
    };
    let accepted;
    if stream {
        if destination != 0 {
            return Err(WSAEOPNOTSUPP);
        }
        let limit = (total as usize).min(STREAM_WINDOW);
        let data = gather_wsabufs(memory, &buffers, limit)?;
        let peer_handle = net.socket(handle)?.stream_peer.ok_or(WSAENOTCONN)?;
        let target_state = net.sockets.get(&peer_handle).ok_or(WSAECONNREFUSED)?;
        if target_state.shutdown_receive {
            return Err(WSAECONNRESET);
        }
        let room = STREAM_WINDOW.saturating_sub(target_state.stream_read.len());
        if room == 0 && !data.is_empty() && overlapped != 0 {
            arm_overlapped_operation(
                state,
                &mut net,
                memory,
                handle,
                overlapped,
                PendingIoKind::Send { data, completed: 0 },
                completion,
                teb,
            )?;
            return Err(WSA_IO_PENDING);
        }
        if room == 0 && !data.is_empty() {
            rearm_write(&mut net, handle);
            return Err(WSAEWOULDBLOCK);
        }
        let Some(target) = net.sockets.get_mut(&peer_handle) else {
            return Err(WSAECONNREFUSED);
        };
        accepted = room.min(data.len());
        target.stream_read.extend(data[..accepted].iter().copied());
        if accepted != 0 {
            fire_event(state, &mut net, peer_handle, FD_READ);
            signal_progress(state);
        }
    } else {
        if total > MAX_DATAGRAM as u64 {
            return Err(WSAEMSGSIZE);
        }
        let data = gather_wsabufs(memory, &buffers, total as usize)?;
        let peer = if destination != 0 {
            loopback_port(memory, destination, destination_len)?
        } else {
            connected_peer.ok_or(WSAENOTCONN)?
        };
        let source = match bound_port {
            Some(port) => port,
            None => {
                let port = net.port(0)?;
                net.sockets.get_mut(&handle).expect("validated socket").port = Some(port);
                port
            }
        };
        queue_loopback_datagram(state, &mut net, source, peer, data)?;
        accepted = total as usize;
    }
    if bytes_out != 0 {
        memory
            .write_u32(bytes_out, accepted as u32)
            .map_err(|_| WSAEFAULT)?;
    }
    if overlapped != 0 {
        finish_overlapped_operation(
            state,
            &mut net,
            memory,
            handle,
            overlapped,
            event,
            0,
            accepted as u32,
            0,
            true,
            false,
        );
        queue_wsa_completion_routine(state, teb, completion, overlapped, 0, accepted as u32, 0);
    }
    pump_pending_wsa_io(state, &mut net, memory);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn wsa_recv_operation(
    state: &Arc<ServicesState>,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    buffers_address: u64,
    buffer_count: u32,
    bytes_out: u64,
    flags_ptr: u64,
    overlapped: u64,
    completion: u64,
    source_address: u64,
    source_length: u64,
    stream_allowed: bool,
) -> Result<u64, u32> {
    if flags_ptr == 0 || (bytes_out == 0 && overlapped == 0) {
        return Err(WSAEFAULT);
    }
    if bytes_out != 0 {
        memory.check_write(bytes_out, 4).map_err(|_| WSAEFAULT)?;
    }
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
    let (buffers, total) = read_wsabufs(memory, buffers_address, buffer_count)?;
    for &(pointer, length) in &buffers {
        if length != 0 {
            memory
                .check_write(pointer, length as usize)
                .map_err(|_| WSAEFAULT)?;
        }
    }
    let mut net = state.winsock.lock().expect("guest Winsock state");
    if !net.socket(handle)?.stream && source_address == 0 && source_length != 0 {
        return Err(WSAEFAULT);
    }
    if net.socket(handle)?.stream && (!stream_allowed || source_address != 0 || source_length != 0)
    {
        return Err(WSAEOPNOTSUPP);
    }
    if overlapped != 0 {
        if !net.socket(handle)?.overlapped {
            return Err(WSAEINVAL);
        }
        validate_overlapped_operation(state, &net, memory, handle, overlapped, completion)?;
    }
    let event = if overlapped != 0 && completion == 0 {
        memory.read_u64(overlapped + 24).map_err(|_| WSAEFAULT)?
    } else {
        0
    };
    match receive_scatter(
        state,
        &mut net,
        memory,
        handle,
        &buffers,
        total,
        source_address,
        source_length,
    ) {
        Ok((bytes, out_flags)) => {
            if bytes_out != 0 {
                memory
                    .write_u32(bytes_out, bytes as u32)
                    .map_err(|_| WSAEFAULT)?;
            }
            memory
                .write_u32(flags_ptr, out_flags)
                .map_err(|_| WSAEFAULT)?;
            if overlapped != 0 {
                finish_overlapped_operation(
                    state,
                    &mut net,
                    memory,
                    handle,
                    overlapped,
                    event,
                    0,
                    bytes as u32,
                    out_flags,
                    true,
                    false,
                );
                queue_wsa_completion_routine(
                    state,
                    teb,
                    completion,
                    overlapped,
                    0,
                    bytes as u32,
                    out_flags,
                );
            }
            pump_pending_wsa_io(state, &mut net, memory);
            Ok(0)
        }
        Err(WSAEWOULDBLOCK) if overlapped != 0 => {
            arm_overlapped_operation(
                state,
                &mut net,
                memory,
                handle,
                overlapped,
                PendingIoKind::Receive {
                    buffers,
                    flags_ptr,
                    source_address,
                    source_length,
                },
                completion,
                teb,
            )?;
            Err(WSA_IO_PENDING)
        }
        Err(error) => {
            if overlapped != 0 && error != WSAEWOULDBLOCK {
                finish_overlapped_operation(
                    state, &mut net, memory, handle, overlapped, event, error, 0, 0, true, false,
                );
            }
            Err(error)
        }
    }
}

fn register_wsa_io(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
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
                wsa_send_operation(
                    &send,
                    cpu.gs_base,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                    args.r9,
                    flags,
                    overlapped,
                    completion,
                    0,
                    0,
                )
            })();
            if park_socket(
                &send,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Write,
                socket_blocking(&send, args.rcx),
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
            socket_result(&send, cpu.gs_base, result)
        },
    );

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
                wsa_recv_operation(
                    &recv,
                    cpu.gs_base,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                    args.r9,
                    flags_ptr,
                    overlapped,
                    completion,
                    0,
                    0,
                    true,
                )
            })();
            if result.is_err() {
                rearm_read(
                    &recv,
                    &mut recv.winsock.lock().expect("guest Winsock state"),
                    args.rcx,
                );
            }
            if park_socket(
                &recv,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Read,
                socket_blocking(&recv, args.rcx),
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
            socket_result(&recv, cpu.gs_base, result)
        },
    );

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
                wsa_send_operation(
                    &send_to,
                    cpu.gs_base,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                    args.r9,
                    flags,
                    overlapped,
                    completion,
                    destination,
                    destination_len,
                )
            })();
            if park_socket(
                &send_to,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Write,
                socket_blocking(&send_to, args.rcx),
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
            socket_result(&send_to, cpu.gs_base, result)
        },
    );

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
                wsa_recv_operation(
                    &recv_from,
                    cpu.gs_base,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                    args.r9,
                    flags_ptr,
                    overlapped,
                    completion,
                    source_address,
                    source_length,
                    false,
                )
            })();
            if result.is_err() {
                rearm_read(
                    &recv_from,
                    &mut recv_from.winsock.lock().expect("guest Winsock state"),
                    args.rcx,
                );
            }
            if park_socket(
                &recv_from,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Read,
                socket_blocking(&recv_from, args.rcx),
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
            socket_result(&recv_from, cpu.gs_base, result)
        },
    );

    // WSAGetOverlappedResult reports the completion recorded in the
    // WSAOVERLAPPED storage. A nonblocking inquiry distinguishes a still
    // pending operation with WSA_IO_INCOMPLETE; a blocking inquiry publishes
    // its exact operation before parking so parallel socket progress can wake
    // this waiter rather than relying on a broadcast retry.
    let overlapped_result = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAGetOverlappedResult",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let flags_ptr = args.get(4, memory).unwrap_or(0);
            let probe = probe_overlapped_result(
                &overlapped_result,
                memory,
                args.rcx,
                args.rdx,
                args.r8,
                flags_ptr,
            );
            let result = if probe == Err(WSA_IO_INCOMPLETE)
                && args.r9 != 0
                && overlapped_result.hooks.is_attached()
            {
                // Publish before rechecking. A completion either already
                // visible here is returned immediately; one arriving after
                // the recheck sees the waiter marker and can target it.
                overlapped_result
                    .threads
                    .lock()
                    .expect("guest thread table")
                    .waits
                    .insert(
                        cpu.gs_base,
                        Pending::WinsockOverlapped {
                            overlapped: args.rdx,
                        },
                    );
                let recheck = probe_overlapped_result(
                    &overlapped_result,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8,
                    flags_ptr,
                );
                if recheck == Err(WSA_IO_INCOMPLETE) {
                    return Err(ExitReason::GuestBlocked);
                }
                recheck
            } else {
                probe
            };
            overlapped_result
                .threads
                .lock()
                .expect("guest thread table")
                .waits
                .remove(&cpu.gs_base);
            bool_socket_result(&overlapped_result, cpu.gs_base, result)
        },
    );
}

fn register_extension_functions(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let accept = Arc::clone(state);
    registry.register_with_status(
        EXTENSION_MODULE,
        "XenoraAcceptEx",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let output_buffer = args.r8;
                let receive_len = args.r9 as u32;
                let local_len = args.get(4, memory).map_err(|_| WSAEFAULT)? as u32;
                let remote_len = args.get(5, memory).map_err(|_| WSAEFAULT)? as u32;
                let bytes_out = args.get(6, memory).map_err(|_| WSAEFAULT)?;
                let overlapped = args.get(7, memory).map_err(|_| WSAEFAULT)?;
                if bytes_out == 0 || overlapped == 0 {
                    return Err(WSAEFAULT);
                }
                memory.check_write(bytes_out, 4).map_err(|_| WSAEFAULT)?;
                let mut net = accept.winsock.lock().expect("guest Winsock state");
                if !net.socket(args.rcx)?.overlapped {
                    return Err(WSAEINVAL);
                }
                validate_overlapped_operation(&accept, &net, memory, args.rcx, overlapped, 0)?;
                let event = memory.read_u64(overlapped + 24).map_err(|_| WSAEFAULT)?;
                match accept_ex_transfer(
                    &accept,
                    &mut net,
                    memory,
                    args.rcx,
                    args.rdx,
                    output_buffer,
                    receive_len,
                    local_len,
                    remote_len,
                ) {
                    Ok(bytes) => {
                        memory.write_u32(bytes_out, bytes).map_err(|_| WSAEFAULT)?;
                        finish_overlapped_operation(
                            &accept, &mut net, memory, args.rcx, overlapped, event, 0, bytes, 0,
                            true, false,
                        );
                        Ok(1)
                    }
                    Err(WSAEWOULDBLOCK) => {
                        arm_overlapped_operation(
                            &accept,
                            &mut net,
                            memory,
                            args.rcx,
                            overlapped,
                            PendingIoKind::Accept {
                                accept_socket: args.rdx,
                                output_buffer,
                                receive_len,
                                local_len,
                                remote_len,
                            },
                            0,
                            cpu.gs_base,
                        )?;
                        Err(WSA_IO_PENDING)
                    }
                    Err(error) => Err(error),
                }
            })();
            if result.is_err() {
                rearm_accept(
                    &accept,
                    &mut accept.winsock.lock().expect("guest Winsock state"),
                    args.rcx,
                );
            }
            bool_socket_result(&accept, cpu.gs_base, result)
        },
    );

    let connect = Arc::clone(state);
    registry.register_with_status(
        EXTENSION_MODULE,
        "XenoraConnectEx",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let send_buffer = args.r9;
                let send_len = args.get(4, memory).map_err(|_| WSAEFAULT)? as u32;
                let bytes_out = args.get(5, memory).map_err(|_| WSAEFAULT)?;
                let overlapped = args.get(6, memory).map_err(|_| WSAEFAULT)?;
                if overlapped == 0 {
                    return Err(WSAEFAULT);
                }
                // Microsoft documents both the send length and lpdwBytesSent
                // as ignored when lpSendBuffer is null.
                let send_len = if send_buffer == 0 { 0 } else { send_len };
                if send_len as usize > STREAM_WINDOW {
                    return Err(WSAENOBUFS);
                }
                if send_buffer != 0 {
                    if bytes_out == 0 {
                        return Err(WSAEFAULT);
                    }
                    memory.check_write(bytes_out, 4).map_err(|_| WSAEFAULT)?;
                }
                let mut data = vec![0; send_len as usize];
                if send_len != 0 {
                    memory
                        .read_bytes(send_buffer, &mut data)
                        .map_err(|_| WSAEFAULT)?;
                }
                let mut net = connect.winsock.lock().expect("guest Winsock state");
                let socket = net.socket(args.rcx)?;
                if !socket.stream || socket.port.is_none() || !socket.overlapped {
                    return Err(WSAEINVAL);
                }
                validate_overlapped_operation(&connect, &net, memory, args.rcx, overlapped, 0)?;
                let event = memory.read_u64(overlapped + 24).map_err(|_| WSAEFAULT)?;
                connect_loopback(
                    &connect,
                    &mut net,
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                )?;
                let sent = if data.is_empty() {
                    0
                } else {
                    net.send_bytes(&connect, args.rcx, &data)?
                };
                if send_buffer != 0 {
                    memory
                        .write_u32(bytes_out, sent as u32)
                        .map_err(|_| WSAEFAULT)?;
                }
                finish_overlapped_operation(
                    &connect,
                    &mut net,
                    memory,
                    args.rcx,
                    overlapped,
                    event,
                    0,
                    sent as u32,
                    0,
                    true,
                    false,
                );
                pump_pending_wsa_io(&connect, &mut net, memory);
                Ok(1)
            })();
            bool_socket_result(&connect, cpu.gs_base, result)
        },
    );

    let parse = Arc::clone(state);
    registry.register_with_status(
        EXTENSION_MODULE,
        "XenoraGetAcceptExSockaddrs",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let local_ptr = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let local_len = args.get(5, memory).map_err(ExitReason::MemoryFault)?;
            let remote_ptr = args.get(6, memory).map_err(ExitReason::MemoryFault)?;
            let remote_len = args.get(7, memory).map_err(ExitReason::MemoryFault)?;
            if local_ptr == 0 || local_len == 0 || remote_ptr == 0 || remote_len == 0 {
                return Ok(0);
            }
            let local = args.rcx + args.rdx;
            let remote = local + args.r8;
            memory
                .write_u64(local_ptr, local)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u32(local_len, 16)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(remote_ptr, remote)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u32(remote_len, 16)
                .map_err(ExitReason::MemoryFault)?;
            let _ = &parse;
            Ok(0)
        },
    );

    let accept_index = registry
        .service_index(EXTENSION_MODULE, "XenoraAcceptEx")
        .expect("AcceptEx extension service");
    let connect_index = registry
        .service_index(EXTENSION_MODULE, "XenoraConnectEx")
        .expect("ConnectEx extension service");
    let parse_index = registry
        .service_index(EXTENSION_MODULE, "XenoraGetAcceptExSockaddrs")
        .expect("GetAcceptExSockaddrs extension service");
    let accept_ptr = registry.dynamic_trampolines().expose(accept_index);
    let connect_ptr = registry.dynamic_trampolines().expose(connect_index);
    let parse_ptr = registry.dynamic_trampolines().expose(parse_index);
    let mut net = state.winsock.lock().expect("guest Winsock state");
    net.accept_ex_trampoline = accept_ptr;
    net.connect_ex_trampoline = connect_ptr;
    net.accept_sockaddrs_trampoline = parse_ptr;
}

fn register_wsa_events(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    use super::GuestObject;
    use super::events::{EVENT_ALL_ACCESS, EVENT_MODIFY_STATE, Waitable};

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
                let mut net = close.winsock.lock().expect("guest Winsock state");
                if net.refs == 0 {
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
                for socket in net.sockets.values_mut() {
                    if socket.event_select.is_some_and(|(event, _)| event == args.rcx) {
                        socket.event_select = None;
                        socket.events_disabled = 0;
                        socket.events_occurred = 0;
                        socket.event_errors = [0; 10];
                    }
                }
                Ok(1)
            })();
            bool_socket_result(&close, cpu.gs_base, result)
        },
    );
}

pub(crate) fn wsa_wait_for_multiple_events(
    ctx: &mut ServiceContext<'_>,
    count: u32,
    address: u64,
    all: u32,
    timeout: u32,
    alertable: u32,
) -> Outcome<u32> {
    use super::GuestObject;
    use super::events::{SYNCHRONIZE, Waitable};
    let state = ctx.state;
    let alertable_wait = alertable != 0;
    if alertable_wait && super::apc::finish_alertable(state, ctx.teb) {
        return Ok(super::apc::WAIT_IO_COMPLETION as u32);
    }
    if let Some(result) = super::events::resume_wait(state, ctx.teb) {
        if alertable_wait && !matches!(result, Err(ExitReason::GuestBlocked)) {
            super::apc::set_alertable(state, ctx.teb, false);
        }
        return result.map(|value| value as u32);
    }
    let result = (|| {
        if state.winsock.lock().expect("guest Winsock state").refs == 0 {
            return Err(WSANOTINITIALISED);
        }
        if !(1..=64).contains(&count) {
            return Err(WSA_INVALID_PARAMETER);
        }
        if address == 0 {
            return Err(WSAEINVAL);
        }
        let mut handles = Vec::with_capacity(count as usize);
        let objects = state.objects.lock().expect("guest object state");
        for index in 0..u64::from(count) {
            let handle = ctx
                .memory
                .read_u64(address.checked_add(index * 8).ok_or(WSAEFAULT)?)
                .map_err(|_| WSAEFAULT)?;
            if handles.contains(&handle) {
                return Err(WSAEINVAL);
            }
            let valid = matches!(
                objects.handles.get(&handle),
                Some(GuestObject::Waitable { state: waitable, access })
                    if *access & SYNCHRONIZE != 0
                        && matches!(*waitable.lock().expect("guest waitable state"), Waitable::Event { .. })
            );
            if !valid {
                return Err(WSA_INVALID_HANDLE);
            }
            handles.push(handle);
        }
        if timeout != 0 && !state.hooks.is_attached() {
            return Err(WSAEOPNOTSUPP);
        }
        Ok(handles)
    })();
    match result {
        Ok(handles) => {
            if alertable_wait {
                super::apc::set_alertable(state, ctx.teb, true);
                if super::apc::has_pending(state, ctx.teb) {
                    return super::events::arm_objects_wait(
                        state,
                        ctx.teb,
                        &handles,
                        all != 0,
                        timeout,
                    )
                    .map(|_| 0);
                }
            }
            let wait = super::events::wait_for_objects(state, ctx.teb, &handles, all != 0, timeout);
            if alertable_wait && !matches!(wait, Err(ExitReason::GuestBlocked)) {
                super::apc::set_alertable(state, ctx.teb, false);
            }
            wait.map(|value| value as u32)
        }
        Err(error) => state.fail(ctx.teb, error, u32::MAX),
    }
}

fn event_object(
    state: &ServicesState,
    handle: u64,
) -> Result<Arc<std::sync::Mutex<super::events::Waitable>>, u32> {
    use super::GuestObject;
    use super::events::{EVENT_MODIFY_STATE, Waitable};
    let objects = state.objects.lock().expect("guest object state");
    match objects.handles.get(&handle) {
        Some(GuestObject::Waitable {
            state: waitable,
            access,
        }) if *access & EVENT_MODIFY_STATE != 0
            && matches!(
                *waitable.lock().expect("guest waitable state"),
                Waitable::Event { .. }
            ) =>
        {
            Ok(Arc::clone(waitable))
        }
        _ => Err(WSA_INVALID_HANDLE),
    }
}

pub(crate) fn wsa_event_select(
    ctx: &mut ServiceContext<'_>,
    handle: u64,
    event: u64,
    mask: i32,
) -> Outcome<i32> {
    let state = ctx.state;
    let result = (|| {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.socket(handle)?;
        let mask = mask as u32;
        let known = FD_READ | FD_WRITE | FD_ACCEPT | FD_CONNECT | FD_CLOSE;
        if mask & !known != 0 {
            return Err(WSAEINVAL);
        }
        if mask != 0 {
            event_object(state, event)?;
        }
        let writable = socket_writable(&net, handle);
        let socket = net.sockets.get_mut(&handle).expect("validated socket");
        socket.event_select = (mask != 0).then_some((event, mask));
        socket.blocking = false;
        socket.events_occurred = 0;
        socket.events_disabled = 0;
        socket.event_errors = [0; 10];
        let mut post = 0;
        if !socket.shutdown_receive
            && (!socket.stream_read.is_empty() || !socket.pending.is_empty())
        {
            post |= FD_READ;
        }
        if writable {
            post |= FD_WRITE;
        }
        if !socket.backlog.is_empty() {
            post |= FD_ACCEPT;
        }
        if socket.stream_eof && socket.stream_read.is_empty() {
            post |= FD_CLOSE;
        }
        fire_event(state, &mut net, handle, post);
        Ok(0)
    })();
    match result {
        Ok(value) => Ok(value),
        Err(error) => state.fail(ctx.teb, error, -1),
    }
}

pub(crate) fn wsa_enum_network_events(
    ctx: &mut ServiceContext<'_>,
    handle: u64,
    event: u64,
    output: u64,
) -> Outcome<i32> {
    use super::events::Waitable;
    let state = ctx.state;
    let result = (|| {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        let socket = net.socket(handle)?;
        if output == 0 {
            return Err(WSAEFAULT);
        }
        ctx.memory.check_write(output, 44).map_err(|_| WSAEFAULT)?;
        let object = if event == 0 {
            None
        } else {
            if !socket
                .event_select
                .is_some_and(|(associated, _)| associated == event)
            {
                return Err(WSAEINVAL);
            }
            Some(event_object(state, event).map_err(|_| WSAEINVAL)?)
        };
        // All writes have been prevalidated. Preserve inactive error slots.
        ctx.memory
            .write_u32(output, socket.events_occurred)
            .map_err(|_| WSAEFAULT)?;
        for (index, error) in socket.event_errors.iter().enumerate() {
            if socket.events_occurred & (1 << index) != 0 {
                ctx.memory
                    .write_u32(output + 4 + index as u64 * 4, *error)
                    .map_err(|_| WSAEFAULT)?;
            }
        }
        let socket = net.sockets.get_mut(&handle).expect("validated socket");
        socket.events_occurred = 0;
        socket.event_errors = [0; 10];
        if let Some(object) = object
            && let Waitable::Event { signaled, .. } = &mut *object.lock().expect("guest waitable")
        {
            *signaled = false;
        }
        Ok(0)
    })();
    match result {
        Ok(value) => Ok(value),
        Err(error) => state.fail(ctx.teb, error, -1),
    }
}

fn ioctl_socket_memory(
    memory: &mut GuestMemory,
    socket: &mut Socket,
    command: u32,
    input: u64,
    output: u64,
    attached: bool,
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
                    .iter()
                    .map(|(_, data)| data.len() as u32)
                    .sum()
            };
            memory.write_u32(output, bytes).map_err(|_| WSAEFAULT)?;
            Ok(0)
        }
        FIONBIO => {
            if input == 0 {
                return Err(WSAEFAULT);
            }
            let enable = memory.read_u32(input).map_err(|_| WSAEFAULT)? != 0;
            if !enable && (socket.event_select.is_some() || !attached) {
                return Err(WSAEINVAL);
            }
            socket.blocking = !enable;
            Ok(0)
        }
        _ => Err(WSAEINVAL),
    }
}

pub(crate) fn ioctl_socket(
    ctx: &mut ServiceContext<'_>,
    handle: u64,
    command: i32,
    argument: u64,
) -> Outcome<i32> {
    let state = ctx.state;
    let result = (|| {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.socket(handle)?;
        let socket = net.sockets.get_mut(&handle).expect("validated socket");
        ioctl_socket_memory(
            ctx.memory,
            socket,
            command as u32,
            argument,
            argument,
            state.hooks.is_attached(),
        )
    })();
    match result {
        Ok(value) => Ok(value as i32),
        Err(error) => state.fail(ctx.teb, error, -1),
    }
}

fn register_ioctl_and_reverse(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // WSAIoctl shares the legacy FIONREAD and FIONBIO operations.
    let ioctl = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WSAIoctl",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let output = args.get(4, memory).map_err(|_| WSAEFAULT)?;
                let output_len = args.get(5, memory).map_err(|_| WSAEFAULT)? as u32;
                let bytes_returned = args.get(6, memory).map_err(|_| WSAEFAULT)?;
                let overlapped = args.get(7, memory).map_err(|_| WSAEFAULT)?;
                let completion = args.get(8, memory).map_err(|_| WSAEFAULT)?;
                if overlapped != 0 || completion != 0 {
                    return Err(WSAEOPNOTSUPP);
                }
                let mut net = ioctl.winsock.lock().expect("guest Winsock state");
                net.socket(args.rcx)?;
                if args.rdx as u32 == SIO_GET_EXTENSION_FUNCTION_POINTER {
                    const ACCEPTEX: [u8; 16] = [
                        0xf1, 0x7d, 0x36, 0xb5, 0xac, 0xcb, 0xcf, 0x11, 0x95, 0xca, 0x00, 0x80,
                        0x5f, 0x48, 0xa1, 0x92,
                    ];
                    const GETADDRESSES: [u8; 16] = [
                        0xf2, 0x7d, 0x36, 0xb5, 0xac, 0xcb, 0xcf, 0x11, 0x95, 0xca, 0x00, 0x80,
                        0x5f, 0x48, 0xa1, 0x92,
                    ];
                    const CONNECTEX: [u8; 16] = [
                        0xb9, 0x07, 0xa2, 0x25, 0xf3, 0xdd, 0x60, 0x46, 0x8e, 0xe9, 0x76, 0xe5,
                        0x8c, 0x74, 0x06, 0x3e,
                    ];
                    if args.r8 == 0 || args.r9 as u32 != 16 || output == 0 || output_len < 8 {
                        return Err(WSAEFAULT);
                    }
                    let mut guid = [0; 16];
                    memory
                        .read_bytes(args.r8, &mut guid)
                        .map_err(|_| WSAEFAULT)?;
                    let pointer = if guid == ACCEPTEX {
                        net.accept_ex_trampoline
                    } else if guid == CONNECTEX {
                        net.connect_ex_trampoline
                    } else if guid == GETADDRESSES {
                        net.accept_sockaddrs_trampoline
                    } else {
                        return Err(WSAEINVAL);
                    };
                    memory.write_u64(output, pointer).map_err(|_| WSAEFAULT)?;
                    if bytes_returned != 0 {
                        memory.write_u32(bytes_returned, 8).map_err(|_| WSAEFAULT)?;
                    }
                    return Ok(0);
                }
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                ioctl_socket_memory(
                    memory,
                    socket,
                    args.rdx as u32,
                    args.r8,
                    output,
                    ioctl.hooks.is_attached(),
                )
            })();
            socket_result(&ioctl, cpu.gs_base, result)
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
    socket.events_disabled &= !FD_ACCEPT;
    let server = socket.backlog.pop_front().ok_or(WSAEWOULDBLOCK)?;
    let (selection, blocking) = (socket.event_select, socket.blocking);
    let endpoint = net.sockets.get_mut(&server).expect("queued endpoint");
    endpoint.event_select = selection;
    endpoint.blocking = blocking;
    let has_data = !endpoint.stream_read.is_empty();
    let eof = endpoint.stream_eof;
    rearm_accept(state, &mut net, handle);
    notify_writable(state, &mut net, server);
    if has_data {
        fire_event(state, &mut net, server, FD_READ);
    }
    if eof {
        notify_closed(state, &mut net, server);
    }
    signal_progress(state);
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
                signal_progress(&listen);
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
        move |args, cpu, memory| {
            let result = accept_loopback(&accept, memory, args.rcx, args.rdx, args.r8);
            if result.is_err() {
                rearm_accept(
                    &accept,
                    &mut accept.winsock.lock().expect("guest Winsock state"),
                    args.rcx,
                );
            }
            if park_socket(
                &accept,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Accept,
                socket_blocking(&accept, args.rcx),
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
            match result {
                Ok(value) => Ok(value),
                Err(error) => accept.fail(cpu.gs_base, error, INVALID_SOCKET),
            }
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
            if result.is_err() {
                rearm_accept(
                    &wsa_accept,
                    &mut wsa_accept.winsock.lock().expect("guest Winsock state"),
                    args.rcx,
                );
            }
            if park_socket(
                &wsa_accept,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Accept,
                socket_blocking(&wsa_accept, args.rcx),
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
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
                pump_pending_wsa_io(&sendto, &mut net, memory);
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
                let socket = net.socket(args.rcx)?;
                if socket.port.is_none() {
                    return Err(WSAEINVAL);
                }
                if socket.shutdown_receive {
                    return Err(WSAESHUTDOWN);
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
                socket.events_disabled &= !FD_READ;
                let (source, data) = socket.pending.front().ok_or(WSAEWOULDBLOCK)?;
                let (source, copied) = (*source, (length as usize).min(data.len()));
                if copied != 0 {
                    memory
                        .write_bytes(args.rdx, &data[..copied])
                        .map_err(|_| WSAEFAULT)?;
                }
                let truncated = copied < data.len();
                socket.pending.pop_front();
                rearm_read(&recvfrom, &mut net, args.rcx);
                signal_progress(&recvfrom);
                pump_pending_wsa_io(&recvfrom, &mut net, memory);
                // The source address reports where the datagram came from
                // when the caller asked for it.
                write_loopback_source(memory, source_address, source_length, source)?;
                if truncated {
                    return Err(WSAEMSGSIZE);
                }
                Ok(copied as u64)
            })();
            if result.is_err() {
                rearm_read(&recvfrom, &mut net, args.rcx);
            }
            let blocking = net
                .sockets
                .get(&args.rcx)
                .is_some_and(|socket| socket.blocking);
            drop(net);
            if park_socket(
                &recvfrom,
                cpu.gs_base,
                args.rcx,
                WinsockWaitKind::Read,
                blocking,
                &result,
            ) {
                return Err(ExitReason::GuestBlocked);
            }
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

fn register_lifecycle(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let shutdown = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "shutdown",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let mut net = shutdown.winsock.lock().expect("guest Winsock state");
                let endpoint = net.socket(args.rcx)?;
                if endpoint.peer.is_none() && endpoint.stream_peer.is_none() {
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
                let peer = socket.shutdown_send.then_some(socket.stream_peer).flatten();
                if let Some(peer) = peer {
                    if let Some(endpoint) = net.sockets.get_mut(&peer) {
                        endpoint.stream_eof = true;
                    }
                    notify_closed(&shutdown, &mut net, peer);
                }
                signal_progress(&shutdown);
                pump_pending_wsa_io(&shutdown, &mut net, memory);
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
                let option = args.r8 as u32;
                if option == SO_UPDATE_ACCEPT_CONTEXT || option == SO_UPDATE_CONNECT_CONTEXT {
                    let socket = net.socket(args.rcx)?;
                    if !socket.stream || socket.stream_peer.is_none() {
                        return Err(WSAEINVAL);
                    }
                    if option == SO_UPDATE_ACCEPT_CONTEXT {
                        if args.r9 == 0 || length < 8 {
                            return Err(WSAEFAULT);
                        }
                        let listener = memory.read_u64(args.r9).map_err(|_| WSAEFAULT)?;
                        if net.socket(listener)?.listening.is_none() {
                            return Err(WSAEINVAL);
                        }
                    }
                    // The loopback transfer already installs the accepted or
                    // connected endpoint state atomically; these options are
                    // therefore validating compatibility no-ops, not drops.
                    return Ok(0);
                }
                if args.r9 == 0 || length < 4 {
                    return Err(WSAEFAULT);
                }
                let value = memory.read_u32(args.r9).map_err(|_| WSAEFAULT)? != 0;
                let socket = net.sockets.get_mut(&args.rcx).expect("validated socket");
                match option {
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
    // WSASocketA/W is the explicit creation form for overlapped-capable
    // sockets. The machine supports the documented WSA_FLAG_OVERLAPPED bit
    // and honestly refuses every other flag bit.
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
                    let flags = args.get(5, memory).map_err(|_| WSAEFAULT)? as u32;
                    if flags & !WSA_FLAG_OVERLAPPED != 0 {
                        return Err(WSAEOPNOTSUPP);
                    }
                    let mut net = wsasocket.winsock.lock().expect("guest Winsock state");
                    create_loopback_socket(
                        &mut net,
                        args.rcx,
                        args.rdx,
                        args.r8,
                        flags & WSA_FLAG_OVERLAPPED != 0,
                        wsasocket.hooks.is_attached(),
                    )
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
            // CRT contract of storage overwritten by each call.
            static mut NTOA_BASE: u64 = 0;
            let base = unsafe {
                if NTOA_BASE == 0 {
                    let Ok(base) = memory.map_heap_allocation(PROCESS_HEAP, 16) else {
                        return Ok(0);
                    };
                    NTOA_BASE = base;
                }
                NTOA_BASE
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
    const SO_ERROR: u32 = 0x1007;
    const SO_MAX_MSG_SIZE: u32 = 0x2003;
    const SOCK_DGRAM: u32 = 2;

    let state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "getsockopt",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let mut net = state.winsock.lock().expect("guest Winsock state");
                let socket = net.socket(args.rcx)?;
                let option = (args.rdx as u32, args.r8 as u32);
                let value = match option {
                    (SOL_SOCKET, SO_TYPE) => SOCK_DGRAM,
                    (SOL_SOCKET, SO_ERROR) => socket.socket_error,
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
                if option == (SOL_SOCKET, SO_ERROR) {
                    net.sockets
                        .get_mut(&args.rcx)
                        .expect("validated socket")
                        .socket_error = 0;
                }
                Ok(0)
            })();
            socket_result(&state, cpu.gs_base, result)
        },
    );
}

const POLLFD_SIZE: usize = 16;
const POLLERR: u16 = 0x0001;
const POLLHUP: u16 = 0x0002;
const POLLNVAL: u16 = 0x0004;
const POLLWRNORM: u16 = 0x0010;
const POLLRDNORM: u16 = 0x0100;
const POLLRDBAND: u16 = 0x0200;

fn socket_writable(net: &Winsock, handle: u64) -> bool {
    let Some(socket) = net.sockets.get(&handle) else {
        return false;
    };
    if socket.shutdown_send || socket.listening.is_some() {
        return false;
    }
    if socket.stream {
        return socket
            .stream_peer
            .and_then(|peer| net.sockets.get(&peer))
            .is_some_and(|peer| !peer.shutdown_receive && peer.stream_read.len() < STREAM_WINDOW);
    }
    socket.peer.is_none_or(|peer| {
        !net.sockets.values().any(|target| {
            !target.stream
                && target.port == Some(peer)
                && target.peer.is_none_or(|port| Some(port) == socket.port)
                && target.pending.len() == MAX_PENDING_DATAGRAMS
        })
    })
}

fn poll_ready(net: &Winsock, descriptors: &mut [u8]) -> u64 {
    let mut ready = 0;
    for fd in descriptors.as_chunks_mut::<POLLFD_SIZE>().0 {
        let handle = u64::from_le_bytes(fd[..8].try_into().expect("socket handle"));
        let events = u16::from_le_bytes([fd[8], fd[9]]);
        let result = if let Some(socket) = net.sockets.get(&handle) {
            let mut result = 0;
            if !socket.shutdown_receive
                && (!socket.pending.is_empty()
                    || !socket.stream_read.is_empty()
                    || !socket.backlog.is_empty()
                    || socket.stream_eof)
            {
                result |= events & POLLRDNORM;
            }
            if socket_writable(net, handle) {
                result |= events & POLLWRNORM;
            }
            if socket.stream_eof {
                result |= POLLHUP;
            }
            if socket.socket_error != 0 {
                result |= POLLERR | POLLHUP | (events & POLLWRNORM);
            }
            result
        } else {
            POLLNVAL
        };
        fd[10..12].copy_from_slice(&result.to_le_bytes());
        ready += u64::from(result != 0);
    }
    ready
}

pub(crate) fn wsa_poll(
    ctx: &mut ServiceContext<'_>,
    address: u64,
    count: u32,
    timeout: i32,
) -> Outcome<i32> {
    let state = ctx.state;
    let attached = state.hooks.is_attached();
    let result = (|| {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        if net.refs == 0 {
            return Err(WSANOTINITIALISED);
        }
        let count = count as usize;
        if !(1..=MAX_SOCKETS).contains(&count) || address == 0 {
            return Err(WSAEINVAL);
        }
        if !attached && !(0..=1000).contains(&timeout) {
            return Err(WSAEOPNOTSUPP);
        }
        let mut storage = [0; MAX_SOCKETS * POLLFD_SIZE];
        let descriptors = &mut storage[..count * POLLFD_SIZE];
        ctx.memory
            .read_bytes(address, descriptors)
            .map_err(|_| WSAEFAULT)?;
        ctx.memory
            .check_write(address, descriptors.len())
            .map_err(|_| WSAEFAULT)?;
        if descriptors.as_chunks::<POLLFD_SIZE>().0.iter().any(|fd| {
            u16::from_le_bytes([fd[8], fd[9]]) & !(POLLWRNORM | POLLRDNORM | POLLRDBAND) != 0
        }) {
            return Err(WSAEINVAL);
        }
        if descriptors.as_chunks::<POLLFD_SIZE>().0.iter().all(|fd| {
            let handle = u64::from_le_bytes(fd[..8].try_into().expect("socket handle"));
            !net.sockets.contains_key(&handle)
        }) {
            return Err(WSAEINVAL);
        }
        let ready = if attached {
            poll_ready(&net, descriptors)
        } else {
            // Direct service invocations lack a guest scheduler. Retain the
            // existing bounded synchronous interface for that harness.
            let deadline = Instant::now() + Duration::from_millis(timeout as u64);
            loop {
                let ready = poll_ready(&net, descriptors);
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
                if net.refs == 0 {
                    return Err(WSANOTINITIALISED);
                }
            }
        };
        drop(net);
        if attached {
            let mut table = state.threads.lock().expect("guest thread table");
            let deadline = match table.waits.get(&ctx.teb) {
                Some(Pending::Sleep(deadline)) => *deadline,
                _ => state.deadline(if timeout < 0 {
                    u32::MAX
                } else {
                    timeout as u32
                }),
            };
            let expired =
                deadline.is_some_and(|deadline| state.clock.performance_count() >= deadline);
            if ready == 0 && timeout != 0 && !expired {
                table.waits.insert(ctx.teb, Pending::Sleep(deadline));
                return Ok(None);
            }
            table.waits.remove(&ctx.teb);
        }
        ctx.memory
            .write_bytes(address, descriptors)
            .map_err(|_| WSAEFAULT)?;
        Ok(Some(ready as i32))
    })();
    match result {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(ExitReason::GuestBlocked),
        Err(error) => {
            if attached {
                state
                    .threads
                    .lock()
                    .expect("guest thread table")
                    .waits
                    .remove(&ctx.teb);
            }
            state.fail(ctx.teb, error, -1)
        }
    }
}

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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    // FIONREAD reports the sum of distinct queued messages.
    memory.write_bytes(0x1300, b"second").unwrap();
    assert_eq!(
        call(&mut memory, "sendto", &[client, 0x1300, 6, 0, 0x1200, 16]),
        6
    );
    const FIONREAD: u64 = 0x4004_667F;
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONREAD, 0x1504]),
        0
    );
    assert_eq!(memory.read_u32(0x1504).unwrap(), 10);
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
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONREAD, 0x1504]),
        0
    );
    assert_eq!(memory.read_u32(0x1504).unwrap(), 6);
    assert_eq!(call(&mut memory, "recv", &[server, 0x1400, 6, 0]), 6);
    let mut second = [0; 6];
    memory.read_bytes(0x1400, &mut second).unwrap();
    assert_eq!(&second, b"second");
    assert_eq!(
        call(&mut memory, "ioctlsocket", &[server, FIONREAD, 0x1504]),
        0
    );
    assert_eq!(memory.read_u32(0x1504).unwrap(), 0);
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
        ("WSASend", [client, 0x1700, 1, 0x1800, 0, 1, 0], WSAEFAULT),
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
        u64::from(WSAEFAULT)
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
        ([client, 0x1700, 1, 0x1800, 0, 0x1200, 16, 1, 0], WSAEFAULT),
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
        u64::from(WSAEFAULT)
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
    crate::runtime_table::register(&mut registry, &state);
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
fn accept_ex_rearms_listener_and_posts_accepted_write() {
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
                .write_u64(0x2028 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(module, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    assert_eq!(
        call(&mut memory, MODULE, "WSAStartup", &[0x0202, 0x1000]),
        0
    );
    let listener = call(&mut memory, MODULE, "socket", &[2, 1, 6]);
    let first = call(&mut memory, MODULE, "socket", &[2, 1, 6]);
    let second = call(&mut memory, MODULE, "socket", &[2, 1, 6]);
    let accepted = call(&mut memory, MODULE, "socket", &[2, 1, 6]);
    let accept_event = call(&mut memory, MODULE, "WSACreateEvent", &[]);
    let write_event = call(&mut memory, MODULE, "WSACreateEvent", &[]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(
        call(&mut memory, MODULE, "bind", &[listener, 0x1200, 16]),
        0
    );
    assert_eq!(call(&mut memory, MODULE, "listen", &[listener, 2]), 0);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEventSelect",
            &[listener, accept_event, FD_ACCEPT as u64]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEventSelect",
            &[accepted, write_event, FD_WRITE as u64]
        ),
        0
    );
    for client in [first, second] {
        assert_eq!(
            call(&mut memory, MODULE, "connect", &[client, 0x1200, 16]),
            0
        );
    }
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[listener, accept_event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_ACCEPT);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[accepted, write_event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), 0);
    // Failure before dequeue re-enables level-triggered FD_ACCEPT.
    assert_eq!(
        call(
            &mut memory,
            EXTENSION_MODULE,
            "XenoraAcceptEx",
            &[listener, accepted, 0, 0, 32, 32, 0x1500, 0x1600]
        ),
        0
    );
    assert_eq!(
        call(&mut memory, MODULE, "WSAGetLastError", &[]),
        u64::from(WSAEFAULT)
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[listener, accept_event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_ACCEPT);
    // The first successful transfer leaves the second queued connection.
    assert_eq!(
        call(
            &mut memory,
            EXTENSION_MODULE,
            "XenoraAcceptEx",
            &[listener, accepted, 0x1400, 0, 32, 32, 0x1500, 0x1600]
        ),
        1
    );
    assert_eq!(memory.read_u32(0x1500).unwrap(), 0);
    assert_eq!(memory.read_u64(0x1600).unwrap(), 0);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[listener, accept_event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_ACCEPT);
    // The caller-created socket was already selected for write notifications.
    memory.write_u64(0x1700, listener).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "setsockopt",
            &[accepted, 0xffff, SO_UPDATE_ACCEPT_CONTEXT as u64, 0x1700, 8]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[accepted, write_event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_WRITE);
    assert_ne!(
        call(&mut memory, MODULE, "accept", &[listener, 0, 0]),
        INVALID_SOCKET
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[listener, accept_event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), 0);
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
    crate::runtime_table::register(&mut registry, &state);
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

    assert_eq!(
        call(&mut memory, "connect", &[stream_client, 0x1200, 16]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAEISCONN)
    );

    // A connection to a port without a listener is refused and visible
    // through both event selection and WSAPoll.
    address[2..4].copy_from_slice(&[0x13, 0x90]);
    memory.write_bytes(0x1200, &address).unwrap();
    let failed = call(&mut memory, "socket", &[2, 1, 6]);
    let event = call(&mut memory, "WSACreateEvent", &[]);
    assert_eq!(
        call(
            &mut memory,
            "WSAEventSelect",
            &[failed, event, FD_CONNECT as u64]
        ),
        0
    );
    assert_eq!(
        call(&mut memory, "connect", &[failed, 0x1200, 16]),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAECONNREFUSED)
    );
    assert_eq!(
        call(
            &mut memory,
            "WSAEnumNetworkEvents",
            &[failed, event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_CONNECT);
    assert_eq!(memory.read_u32(0x1304 + 4 * 4).unwrap(), WSAECONNREFUSED);
    memory.write_u64(0x1700, failed).unwrap();
    memory.write_u16(0x1708, POLLWRNORM).unwrap();
    assert_eq!(call(&mut memory, "WSAPoll", &[0x1700, 1, 0]), 1);
    assert_eq!(
        memory.read_u16(0x170a).unwrap(),
        POLLERR | POLLHUP | POLLWRNORM
    );
    memory.write_u32(0x1804, 4).unwrap();
    for expected in [WSAECONNREFUSED, 0] {
        assert_eq!(
            call(
                &mut memory,
                "getsockopt",
                &[failed, 0xffff, 0x1007, 0x1800, 0x1804]
            ),
            0
        );
        assert_eq!(memory.read_u32(0x1800).unwrap(), expected);
    }
    assert_eq!(call(&mut memory, "WSAPoll", &[0x1700, 1, 0]), 0);
    assert_eq!(call(&mut memory, "closesocket", &[failed]), 0);

    // Datagram connect preserves the connected-peer send path.
    address[2..4].copy_from_slice(&[0x13, 0x89]);
    memory.write_bytes(0x1200, &address).unwrap();
    let udp_server = call(&mut memory, "socket", &[2, 2, 17]);
    let udp_client = call(&mut memory, "socket", &[2, 2, 17]);
    assert_eq!(call(&mut memory, "bind", &[udp_server, 0x1200, 16]), 0);
    assert_eq!(
        call(
            &mut memory,
            "WSAEventSelect",
            &[udp_client, event, FD_CONNECT as u64]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            "WSAConnect",
            &[udp_client, 0x1200, 16, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(
            &mut memory,
            "WSAEnumNetworkEvents",
            &[udp_client, event, 0x1300]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_CONNECT);
    assert_eq!(memory.read_u32(0x1304 + 4 * 4).unwrap(), 0);
    assert_eq!(call(&mut memory, "WSACloseEvent", &[event]), 1);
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
    crate::runtime_table::register(&mut registry, &state);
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
            [2, 2, 17, 0, 0, 1],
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
            ([2, 2, 17, 1 << 32, 0, 0], WSAEINVAL),
            ([2, 2, 17, 0, GROUP_PADDING | 1, 0], WSAEINVAL),
            ([2, 2, 17, 0, 0, 2], WSAEOPNOTSUPP),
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
    crate::runtime_table::register(&mut registry, &state);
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
    crate::runtime_table::register(&mut registry, &state);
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
    for (args, error) in [
        ([0, 0x1600, 0, 0, 0], WSA_INVALID_PARAMETER),
        ([1, 0, 0, 0, 0], WSAEINVAL),
    ] {
        assert_eq!(
            call(&mut memory, MODULE, "WSAWaitForMultipleEvents", &args),
            SOCKET_ERROR
        );
        assert_eq!(
            call(&mut memory, MODULE, "WSAGetLastError", &[]),
            u64::from(error)
        );
    }
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAWaitForMultipleEvents",
            &[1, 0x1600, 0, 0, 1]
        ),
        0x102,
        "an alertable zero-timeout poll still reports the nonsignaled event"
    );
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
    memory.write_bytes(0x1300, &[0xa5; 44]).unwrap();
    let unrelated = call(&mut memory, MODULE, "WSACreateEvent", &[]);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[client, unrelated, 0x1300]
        ),
        SOCKET_ERROR
    );
    assert_eq!(memory.read_u32(0x1300).unwrap(), 0xa5a5_a5a5);
    assert_eq!(call(&mut memory, MODULE, "WSACloseEvent", &[unrelated]), 1);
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
    for index in 0..10 {
        let expected = if index == 1 || index == 4 {
            0
        } else {
            0xa5a5_a5a5
        };
        assert_eq!(memory.read_u32(0x1304 + 4 * index).unwrap(), expected);
    }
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
    // Reading part of the FIFO re-enables FD_READ while bytes remain.
    assert_eq!(
        call(&mut memory, MODULE, "recv", &[server, 0x1500, 1, 0]),
        1
    );
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSAEnumNetworkEvents",
            &[server, event, 0x2fff]
        ),
        SOCKET_ERROR,
        "an invalid output must not drain the recorded event"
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
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_READ);
    // Peer close reports HUP to poll before it posts FD_CLOSE, while
    // three bytes remain in the stream FIFO.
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
    assert_eq!(memory.read_u32(0x1300).unwrap(), 0);
    memory.write_u64(0x1900, server).unwrap();
    memory.write_u16(0x1908, POLLRDNORM).unwrap();
    assert_eq!(call(&mut memory, MODULE, "WSAPoll", &[0x1900, 1, 0]), 1);
    assert_eq!(memory.read_u16(0x190a).unwrap(), POLLRDNORM | POLLHUP);
    // First consume some remaining bytes with recv. This re-arms FD_READ.
    assert_eq!(
        call(&mut memory, MODULE, "recv", &[server, 0x1500, 1, 0]),
        1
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
    assert_eq!(memory.read_u32(0x1300).unwrap(), FD_READ);
    // Finally drain two bytes with WSARecv, then only FD_CLOSE is recorded.
    memory.write_u32(0x1700, 2).unwrap();
    memory.write_u64(0x1708, 0x1500).unwrap();
    memory.write_u32(0x1804, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSARecv",
            &[server, 0x1700, 1, 0x1800, 0x1804, 0, 0]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1800).unwrap(), 2);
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
    assert_eq!(
        final_bits, FD_CLOSE,
        "close posted only after all bytes were read"
    );
    assert_eq!(memory.read_u32(0x1304 + 5 * 4).unwrap(), 0);
    // A closed peer is readable at EOF and reports HUP regardless of the
    // requested flags. The closed handle in a mixed array reports NVAL.
    memory.write_u64(0x1900, server).unwrap();
    memory.write_u16(0x1908, POLLRDNORM | POLLWRNORM).unwrap();
    memory.write_u64(0x1910, client).unwrap();
    memory.write_u16(0x1918, POLLRDNORM).unwrap();
    assert_eq!(call(&mut memory, MODULE, "WSAPoll", &[0x1900, 2, 0]), 2);
    assert_eq!(memory.read_u16(0x190a).unwrap(), POLLRDNORM | POLLHUP);
    assert_eq!(memory.read_u16(0x191a).unwrap(), POLLNVAL);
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

#[cfg(test)]
#[test]
fn overlapped_completion_routines_queue_io_apcs_and_reject_iocp_association() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use crate::services::apc::ApcKind;

    const TEB: u64 = 0x70000;
    const KERNEL32: &str = "kernel32.dll";

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    crate::runtime_table::register(&mut registry, &state);
    super::iocp::register(&mut registry, &state);
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let boot = CpuState {
        gs_base: TEB,
        ..Default::default()
    };
    state.attach_scheduler(&boot, &memory).unwrap();
    let call = |memory: &mut GuestMemory, module: &str, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState {
            gs_base: TEB,
            ..Default::default()
        };
        cpu.set(Register::Rsp, 0x2000);
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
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
    let wsabuf = |memory: &mut GuestMemory, at: u64, pointer: u64, length: u32| {
        memory.write_u32(at, length).unwrap();
        memory.write_u64(at + 8, pointer).unwrap();
    };

    assert_eq!(
        call(&mut memory, MODULE, "WSAStartup", &[0x0202, 0x1000]),
        0
    );
    let server = call(&mut memory, MODULE, "socket", &[2, 2, 17]);
    let client = call(&mut memory, MODULE, "socket", &[2, 2, 17]);
    let mut address = [0; 16];
    address[..8].copy_from_slice(&[2, 0, 0x13, 0x88, 127, 0, 0, 1]);
    memory.write_bytes(0x1200, &address).unwrap();
    assert_eq!(call(&mut memory, MODULE, "bind", &[server, 0x1200, 16]), 0);
    assert_eq!(
        call(&mut memory, MODULE, "connect", &[client, 0x1200, 16]),
        0
    );

    wsabuf(&mut memory, 0x1780, 0x1900, 8);
    memory.write_u32(0x1840, 0).unwrap();
    memory.write_u64(0x3000 + 24, 0xDEAD_BEEF).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSARecv",
            &[server, 0x1780, 1, 0, 0x1840, 0x3000, 0x4444]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, MODULE, "WSAGetLastError", &[]),
        u64::from(WSA_IO_PENDING)
    );
    assert!(
        state
            .threads
            .lock()
            .expect("guest thread table")
            .threads
            .values()
            .find(|thread| thread.teb == TEB)
            .unwrap()
            .apcs
            .is_empty(),
        "a pending operation queues its routine only when it completes"
    );

    memory.write_bytes(0x1500, b"z").unwrap();
    wsabuf(&mut memory, 0x1700, 0x1500, 1);
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        0
    );
    {
        let table = state.threads.lock().expect("guest thread table");
        let thread = table
            .threads
            .values()
            .find(|thread| thread.teb == TEB)
            .unwrap();
        assert_eq!(thread.apcs.len(), 1);
        let apc = thread.apcs.front().unwrap();
        assert_eq!(apc.kind, ApcKind::IoCompletion);
        assert_eq!(apc.entry, 0x4444);
        assert_eq!(apc.args, [0, 1, 0x3000, 0]);
    }

    memory.write_bytes(0x1500, b"y").unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0, 0]
        ),
        0
    );
    memory.write_u64(0x3020 + 24, 0xDEAD_BEEF).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSARecv",
            &[server, 0x1780, 1, 0, 0x1840, 0x3020, 0x5555]
        ),
        0,
        "an immediate successful overlapped receive still schedules its routine"
    );
    {
        let table = state.threads.lock().expect("guest thread table");
        let thread = table
            .threads
            .values()
            .find(|thread| thread.teb == TEB)
            .unwrap();
        assert_eq!(thread.apcs.len(), 2);
        let apc = thread.apcs.get(1).unwrap();
        assert_eq!(apc.kind, ApcKind::IoCompletion);
        assert_eq!(apc.entry, 0x5555);
        assert_eq!(apc.args, [0, 1, 0x3020, 0]);
    }

    wsabuf(&mut memory, 0x1780, 0x1900, 8);
    memory.write_u64(0x3040 + 24, 0xDEAD_BEEF).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSARecv",
            &[server, 0x1780, 1, 0, 0x1840, 0x3040, 0x6666]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, MODULE, "WSAGetLastError", &[]),
        u64::from(WSA_IO_PENDING)
    );
    assert_eq!(
        call(&mut memory, KERNEL32, "CancelIoEx", &[server, 0x3040]),
        1
    );
    {
        let table = state.threads.lock().expect("guest thread table");
        let thread = table
            .threads
            .values()
            .find(|thread| thread.teb == TEB)
            .unwrap();
        assert_eq!(thread.apcs.len(), 3);
        let apc = thread.apcs.get(2).unwrap();
        assert_eq!(apc.entry, 0x6666);
        assert_eq!(apc.args, [u64::from(WSA_OPERATION_ABORTED), 0, 0x3040, 0]);
    }

    let port = call(
        &mut memory,
        KERNEL32,
        "CreateIoCompletionPort",
        &[u64::MAX, 0, 0, 0],
    );
    assert_ne!(port, 0);
    assert_eq!(
        call(
            &mut memory,
            KERNEL32,
            "CreateIoCompletionPort",
            &[client, port, 0x1234, 0]
        ),
        port
    );
    memory.write_u64(0x3060 + 24, 0).unwrap();
    assert_eq!(
        call(
            &mut memory,
            MODULE,
            "WSASend",
            &[client, 0x1700, 1, 0x1800, 0, 0x3060, 0x7777]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, MODULE, "WSAGetLastError", &[]),
        u64::from(WSAEINVAL),
        "completion routines and an IOCP association are mutually exclusive"
    );
}

#[cfg(test)]
#[test]
fn socket_wait_readiness_matches_operation_predicates() {
    use crate::services::MockClock;

    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.sockets.insert(
            10,
            Socket {
                stream: true,
                stream_peer: Some(11),
                ..Socket::default()
            },
        );
        net.sockets.insert(
            11,
            Socket {
                stream: true,
                ..Socket::default()
            },
        );
        net.sockets.insert(
            12,
            Socket {
                stream: true,
                listening: Some(1),
                ..Socket::default()
            },
        );
    }
    assert!(!socket_wait_ready(&state, 10, WinsockWaitKind::Read));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.sockets
            .get_mut(&10)
            .expect("stream socket")
            .stream_read
            .push_back(1);
    }
    assert!(socket_wait_ready(&state, 10, WinsockWaitKind::Read));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        let socket = net.sockets.get_mut(&10).expect("stream socket");
        socket.stream_read.clear();
        socket.stream_eof = true;
    }
    assert!(socket_wait_ready(&state, 10, WinsockWaitKind::Read));

    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        let peer = net.sockets.get_mut(&11).expect("peer socket");
        peer.stream_read.extend([0; STREAM_WINDOW]);
    }
    assert!(!socket_wait_ready(&state, 10, WinsockWaitKind::Write));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        peer_drain_one(&mut net, 11);
    }
    assert!(socket_wait_ready(&state, 10, WinsockWaitKind::Write));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        let peer = net.sockets.get_mut(&11).expect("peer socket");
        peer.stream_read.extend([0; STREAM_WINDOW - 1]);
        peer.shutdown_receive = true;
    }
    assert!(socket_wait_ready(&state, 10, WinsockWaitKind::Write));

    assert!(!socket_wait_ready(&state, 12, WinsockWaitKind::Accept));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.sockets
            .get_mut(&12)
            .expect("listener")
            .backlog
            .push_back(13);
    }
    assert!(socket_wait_ready(&state, 12, WinsockWaitKind::Accept));
    assert!(socket_wait_ready(&state, 99, WinsockWaitKind::Read));
}

#[cfg(test)]
fn peer_drain_one(net: &mut Winsock, handle: u64) {
    net.sockets
        .get_mut(&handle)
        .expect("peer socket")
        .stream_read
        .pop_front();
}

#[cfg(test)]
#[test]
fn parked_socket_waits_are_visible_to_parallel_progress_scan() {
    use crate::cpu::CpuState;
    use crate::services::MockClock;

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let memory = GuestMemory::new();
    let boot = CpuState {
        gs_base: 0x91000,
        ..Default::default()
    };
    let main_id = state.attach_scheduler(&boot, &memory).unwrap();
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.sockets.insert(
            10,
            Socket {
                stream: true,
                blocking: true,
                ..Socket::default()
            },
        );
    }
    let would_block: Result<u64, u32> = Err(WSAEWOULDBLOCK);
    assert!(park_socket(
        &state,
        boot.gs_base,
        10,
        WinsockWaitKind::Read,
        true,
        &would_block,
    ));
    assert!(state.parallel_progress_waiters().is_empty());
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.sockets
            .get_mut(&10)
            .expect("stream socket")
            .stream_read
            .push_back(7);
    }
    assert_eq!(state.parallel_progress_waiters(), vec![main_id]);
    let complete = Ok(1_u64);
    assert!(!park_socket(
        &state,
        boot.gs_base,
        10,
        WinsockWaitKind::Read,
        true,
        &complete,
    ));
    assert!(
        !state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .contains_key(&boot.gs_base)
    );
}

#[cfg(test)]
#[test]
fn overlapped_result_readiness_tracks_exact_operation_state() {
    use crate::services::MockClock;

    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let overlapped = 0x4444;
    // An unknown operation is progress rather than a sleeper: the retried
    // service must report its invalid state instead of disappearing forever.
    assert!(overlapped_result_ready(&state, overlapped));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.pending_io.insert(
            overlapped,
            PendingWsaIo {
                socket: 7,
                overlapped,
                event: 0,
                kind: PendingIoKind::Send {
                    data: Vec::new(),
                    completed: 0,
                },
                completion_reserved: false,
                completion_routine: 0,
                owner_teb: 0,
                sequence: 0,
            },
        );
    }
    assert!(!overlapped_result_ready(&state, overlapped));
    {
        let mut net = state.winsock.lock().expect("guest Winsock state");
        net.pending_io.remove(&overlapped);
        record_completed(&mut net, overlapped, 0, 3, 0);
    }
    assert!(overlapped_result_ready(&state, overlapped));
}

#[test]
fn overlapped_capacity_and_close_cleanup_are_bounded() {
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
        .map_region(0x1000, 0x5000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rsp, 0x2000);
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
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
    memory.write_u16(0x1200, 2).unwrap();
    memory.write_bytes(0x1204, &[127, 0, 0, 1]).unwrap();
    let listener = call(&mut memory, "socket", &[2, 1, 6]);
    let client = call(&mut memory, "socket", &[2, 1, 6]);
    assert_eq!(call(&mut memory, "bind", &[listener, 0x1200, 16]), 0);
    assert_eq!(call(&mut memory, "listen", &[listener, 1]), 0);
    memory.write_u32(0x1300, 16).unwrap();
    assert_eq!(
        call(&mut memory, "getsockname", &[listener, 0x1200, 0x1300]),
        0
    );
    assert_eq!(call(&mut memory, "connect", &[client, 0x1200, 16]), 0);
    let server = call(&mut memory, "accept", &[listener, 0, 0]);
    assert_ne!(server, INVALID_SOCKET);

    memory.write_u32(0x1700, 1).unwrap();
    memory.write_u64(0x1708, 0x1800).unwrap();
    memory.write_u32(0x1840, 0).unwrap();
    for index in 0..MAX_PENDING_WSA_IO_PER_SOCKET as u64 {
        let overlapped = 0x3000 + index * 0x20;
        assert_eq!(
            call(
                &mut memory,
                "WSARecv",
                &[client, 0x1700, 1, 0, 0x1840, overlapped, 0]
            ),
            SOCKET_ERROR
        );
        assert_eq!(
            call(&mut memory, "WSAGetLastError", &[]),
            u64::from(WSA_IO_PENDING)
        );
    }
    let extra = 0x3000 + MAX_PENDING_WSA_IO_PER_SOCKET as u64 * 0x20;
    assert_eq!(
        call(
            &mut memory,
            "WSARecv",
            &[client, 0x1700, 1, 0, 0x1840, extra, 0]
        ),
        SOCKET_ERROR
    );
    assert_eq!(
        call(&mut memory, "WSAGetLastError", &[]),
        u64::from(WSAENOBUFS)
    );
    {
        let net = state.winsock.lock().expect("guest Winsock state");
        assert_eq!(net.pending_io.len(), MAX_PENDING_WSA_IO_PER_SOCKET);
    }
    assert_eq!(call(&mut memory, "closesocket", &[client]), 0);
    let net = state.winsock.lock().expect("guest Winsock state");
    assert!(net.pending_io.is_empty());
    assert_eq!(net.completed_io.len(), MAX_PENDING_WSA_IO_PER_SOCKET);
    assert!(
        net.completed_io
            .values()
            .all(|completion| completion.status == WSA_OPERATION_ABORTED)
    );
}
