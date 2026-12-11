// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded local IPC transport for future COM remoting.
//!
//! This module implements only Xenora's internal framed transport over Unix
//! domain stream sockets. It is not Microsoft RPC, does not parse or produce
//! OBJREF/ORPC/NDR data, and does not expose a network listener. A connection
//! is explicitly established by the host and isolated by carrying a random
//! 128-bit session identifier in every frame. The identifier is not a secret
//! authentication credential or an access-control mechanism.
//!
//! The wire format is intentionally small. Every frame has a 36-byte header:
//! bytes 0-3 are `XRPC`, bytes 4-5 the little-endian protocol version, byte 6
//! the frame kind, byte 7 zero flags, bytes 8-15 the little-endian call ID,
//! bytes 16-31 the session identifier, and bytes 32-35 the little-endian
//! payload length. Frames with another version, flags, session, kind or an
//! oversized payload terminate the connection.

use crate::tasks::{QOS_CLASS_UTILITY, apply_host_qos};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Current Xenora local RPC transport version.
pub const PROTOCOL_VERSION: u16 = 1;
/// Largest payload a caller may configure. The default is much smaller.
pub const MAX_PAYLOAD_LIMIT: usize = 1024 * 1024;
const DEFAULT_MAX_PAYLOAD: usize = 64 * 1024;
const DEFAULT_PENDING: usize = 64;
const DEFAULT_WORKERS: usize = 4;
const MAX_WORKERS: usize = 16;
const MAX_PENDING: usize = 256;
const HEADER_LEN: usize = 36;
const MAGIC: [u8; 4] = *b"XRPC";

const KIND_REQUEST: u8 = 1;
const KIND_RESPONSE: u8 = 2;
const KIND_CANCEL: u8 = 3;
const KIND_SHUTDOWN: u8 = 4;
const KIND_ERROR: u8 = 5;

const ERROR_APPLICATION: u8 = 1;
const ERROR_SERVER_BUSY: u8 = 2;
const ERROR_CANCELLED: u8 = 3;
const ERROR_SHUTDOWN: u8 = 4;
const ERROR_PROTOCOL: u8 = 5;

/// Result type used by the local transport.
pub type RpcResult<T> = Result<T, RpcError>;

/// Errors visible to local transport users.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcError {
    /// The supplied transport configuration is outside the supported bounds.
    InvalidConfig(&'static str),
    /// The payload exceeded the configured or protocol maximum.
    InvalidPayload,
    /// The host Unix socket operation failed.
    Io(String),
    /// The peer violated the framed transport protocol.
    Protocol(String),
    /// The call did not finish within its caller-selected timeout.
    Timeout,
    /// The server acknowledged cancellation before completing the call.
    Cancelled,
    /// The connection closed before a response arrived.
    Disconnected,
    /// The endpoint is shutting down and cannot accept the call.
    Shutdown,
    /// The server-side bounded queue was full.
    ServerBusy,
    /// The endpoint was closed locally.
    Closed,
    /// The remote handler returned an application-defined error payload.
    Remote(Vec<u8>),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => {
                write!(f, "invalid RPC transport configuration: {message}")
            }
            Self::InvalidPayload => write!(f, "RPC payload exceeds the configured bound"),
            Self::Io(message) => write!(f, "RPC socket operation failed: {message}"),
            Self::Protocol(message) => write!(f, "RPC protocol violation: {message}"),
            Self::Timeout => write!(f, "RPC call timed out"),
            Self::Cancelled => write!(f, "RPC call was cancelled"),
            Self::Disconnected => write!(f, "RPC connection disconnected"),
            Self::Shutdown => write!(f, "RPC endpoint is shutting down"),
            Self::ServerBusy => write!(f, "RPC server queue is full"),
            Self::Closed => write!(f, "RPC endpoint is closed"),
            Self::Remote(payload) => write!(
                f,
                "remote RPC handler returned {} error bytes",
                payload.len()
            ),
        }
    }
}

impl std::error::Error for RpcError {}

/// Random identifier isolating one explicitly established local session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RpcSessionId([u8; 16]);

impl RpcSessionId {
    /// Construct an identifier from host cryptographic entropy.
    pub fn random() -> RpcResult<Self> {
        let mut bytes = [0u8; 16];
        // SAFETY: `bytes` is a live writable buffer of the exact length passed.
        if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
            return Err(RpcError::Io(io::Error::last_os_error().to_string()));
        }
        Ok(Self(bytes))
    }

    /// Construct an identifier from explicitly supplied bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Raw identifier bytes.
    pub const fn bytes(self) -> [u8; 16] {
        self.0
    }
}

/// Bounds and concurrency choices for one transport endpoint pair.
#[derive(Clone, Debug)]
pub struct RpcTransportConfig {
    /// Maximum request or response payload in bytes.
    pub max_payload: usize,
    /// Maximum calls awaiting or executing on the server.
    pub max_pending_requests: usize,
    /// Number of server handler workers for one connection.
    pub worker_threads: usize,
    /// Timeout used by `RpcClient::call`.
    pub default_timeout: Duration,
}

impl Default for RpcTransportConfig {
    fn default() -> Self {
        Self {
            max_payload: DEFAULT_MAX_PAYLOAD,
            max_pending_requests: DEFAULT_PENDING,
            worker_threads: DEFAULT_WORKERS,
            default_timeout: Duration::from_secs(5),
        }
    }
}

impl RpcTransportConfig {
    fn validate(&self) -> RpcResult<()> {
        if self.max_payload == 0 || self.max_payload > MAX_PAYLOAD_LIMIT {
            return Err(RpcError::InvalidConfig(
                "payload bound must be 1 byte through 1 MiB",
            ));
        }
        if self.max_pending_requests == 0 || self.max_pending_requests > MAX_PENDING {
            return Err(RpcError::InvalidConfig(
                "pending bound must be 1 through 256",
            ));
        }
        if self.worker_threads == 0 || self.worker_threads > MAX_WORKERS {
            return Err(RpcError::InvalidConfig("worker count must be 1 through 16"));
        }
        if self.default_timeout.is_zero() || self.default_timeout > Duration::from_secs(60) {
            return Err(RpcError::InvalidConfig(
                "default timeout must be positive and at most 60 seconds",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameKind {
    Request,
    Response,
    Cancel,
    Shutdown,
    Error,
}

impl FrameKind {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            KIND_REQUEST => Some(Self::Request),
            KIND_RESPONSE => Some(Self::Response),
            KIND_CANCEL => Some(Self::Cancel),
            KIND_SHUTDOWN => Some(Self::Shutdown),
            KIND_ERROR => Some(Self::Error),
            _ => None,
        }
    }

    const fn byte(self) -> u8 {
        match self {
            Self::Request => KIND_REQUEST,
            Self::Response => KIND_RESPONSE,
            Self::Cancel => KIND_CANCEL,
            Self::Shutdown => KIND_SHUTDOWN,
            Self::Error => KIND_ERROR,
        }
    }
}

#[derive(Debug)]
struct Frame {
    kind: FrameKind,
    call_id: u64,
    payload: Vec<u8>,
}

#[derive(Debug)]
enum FrameRead {
    Frame(Frame),
    Oversized {
        kind: FrameKind,
        call_id: u64,
        len: usize,
    },
}

#[derive(Debug)]
enum FrameReadError {
    Io(io::Error),
    Protocol(&'static str),
}

impl FrameReadError {
    fn rpc_error(&self) -> RpcError {
        match self {
            Self::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                RpcError::Disconnected
            }
            Self::Io(error) => RpcError::Io(error.to_string()),
            Self::Protocol(message) => RpcError::Protocol((*message).to_owned()),
        }
    }
}

fn write_frame(
    stream: &mut UnixStream,
    session: RpcSessionId,
    kind: FrameKind,
    call_id: u64,
    payload: &[u8],
) -> io::Result<()> {
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(&MAGIC);
    frame.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    frame.push(kind.byte());
    frame.push(0);
    frame.extend_from_slice(&call_id.to_le_bytes());
    frame.extend_from_slice(&session.bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}

fn write_frame_locked(
    stream: &Mutex<UnixStream>,
    session: RpcSessionId,
    kind: FrameKind,
    call_id: u64,
    payload: &[u8],
) -> io::Result<()> {
    let mut stream = lock(stream, "RPC writer");
    write_frame(&mut stream, session, kind, call_id, payload)
}

fn read_frame(
    stream: &mut UnixStream,
    session: RpcSessionId,
    max_payload: usize,
) -> Result<FrameRead, FrameReadError> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).map_err(FrameReadError::Io)?;
    if header[..4] != MAGIC {
        return Err(FrameReadError::Protocol("bad frame magic"));
    }
    if u16::from_le_bytes([header[4], header[5]]) != PROTOCOL_VERSION {
        return Err(FrameReadError::Protocol("unsupported protocol version"));
    }
    if header[7] != 0 {
        return Err(FrameReadError::Protocol("nonzero frame flags"));
    }
    let Some(kind) = FrameKind::from_byte(header[6]) else {
        return Err(FrameReadError::Protocol("unknown frame kind"));
    };
    if header[16..32] != session.bytes() {
        return Err(FrameReadError::Protocol("wrong session identifier"));
    }
    let call_id = u64::from_le_bytes(header[8..16].try_into().expect("call ID field"));
    let len = u32::from_le_bytes(header[32..36].try_into().expect("length field")) as usize;
    if len > max_payload {
        return Ok(FrameRead::Oversized { kind, call_id, len });
    }
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(FrameReadError::Io)?;
    Ok(FrameRead::Frame(Frame {
        kind,
        call_id,
        payload,
    }))
}

fn lock<'a, T>(mutex: &'a Mutex<T>, name: &'static str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        debug_assert!(false, "{name} mutex poisoned");
        poisoned.into_inner()
    })
}

fn error_payload(kind: u8, detail: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + detail.len());
    payload.push(kind);
    payload.extend_from_slice(detail);
    payload
}

fn write_failure(error: io::Error) -> RpcError {
    match error.kind() {
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::NotConnected => RpcError::Disconnected,
        _ => RpcError::Io(error.to_string()),
    }
}

fn decode_error_payload(payload: Vec<u8>) -> RpcError {
    let Some((&kind, detail)) = payload.split_first() else {
        return RpcError::Protocol("empty error frame".to_owned());
    };
    match kind {
        ERROR_APPLICATION => RpcError::Remote(detail.to_vec()),
        ERROR_SERVER_BUSY => RpcError::ServerBusy,
        ERROR_CANCELLED => RpcError::Cancelled,
        ERROR_SHUTDOWN => RpcError::Shutdown,
        ERROR_PROTOCOL => RpcError::Protocol(String::from_utf8_lossy(detail).into_owned()),
        _ => RpcError::Protocol("unknown transport error class".to_owned()),
    }
}

struct ClientState {
    terminal: Option<RpcError>,
    pending: BTreeMap<u64, Sender<RpcResult<Vec<u8>>>>,
}

struct ClientShared {
    session: RpcSessionId,
    max_payload: usize,
    write: Mutex<UnixStream>,
    state: Mutex<ClientState>,
    next_call: AtomicU64,
}

fn fail_client(shared: &ClientShared, error: RpcError) {
    let mut state = lock(&shared.state, "RPC client state");
    if state.terminal.is_none() {
        state.terminal = Some(error.clone());
    }
    let failure = state.terminal.clone().unwrap_or(error);
    for (_, sender) in std::mem::take(&mut state.pending) {
        let _ = sender.send(Err(failure.clone()));
    }
}

fn client_reader(mut stream: UnixStream, shared: Arc<ClientShared>) {
    loop {
        let frame = match read_frame(&mut stream, shared.session, shared.max_payload) {
            Ok(FrameRead::Frame(frame)) => frame,
            Ok(FrameRead::Oversized { kind, len, .. }) => {
                fail_client(
                    &shared,
                    RpcError::Protocol(format!("oversized {kind:?} frame: {len} bytes")),
                );
                break;
            }
            Err(error) => {
                fail_client(&shared, error.rpc_error());
                break;
            }
        };
        match frame.kind {
            FrameKind::Response | FrameKind::Error => {
                let result = if frame.kind == FrameKind::Response {
                    Ok(frame.payload)
                } else {
                    Err(decode_error_payload(frame.payload))
                };
                let sender = lock(&shared.state, "RPC client state")
                    .pending
                    .remove(&frame.call_id);
                if let Some(sender) = sender {
                    let _ = sender.send(result);
                }
            }
            FrameKind::Shutdown => {
                fail_client(&shared, RpcError::Shutdown);
                break;
            }
            FrameKind::Request | FrameKind::Cancel => {
                fail_client(
                    &shared,
                    RpcError::Protocol("server sent a client-only frame".to_owned()),
                );
                break;
            }
        }
    }
}

/// Client endpoint of one local framed RPC connection.
pub struct RpcClient {
    shared: Arc<ClientShared>,
    closer: UnixStream,
    default_timeout: Duration,
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl RpcClient {
    /// Construct a client over an already established Unix stream.
    pub fn from_stream(
        stream: UnixStream,
        session: RpcSessionId,
        config: RpcTransportConfig,
    ) -> RpcResult<Self> {
        config.validate()?;
        let reader_stream = stream
            .try_clone()
            .map_err(|error| RpcError::Io(error.to_string()))?;
        let writer = stream
            .try_clone()
            .map_err(|error| RpcError::Io(error.to_string()))?;
        let shared = Arc::new(ClientShared {
            session,
            max_payload: config.max_payload,
            write: Mutex::new(writer),
            state: Mutex::new(ClientState {
                terminal: None,
                pending: BTreeMap::new(),
            }),
            next_call: AtomicU64::new(1),
        });
        let reader_shared = Arc::clone(&shared);
        let reader = thread::Builder::new()
            .name("xenora-rpc-client".to_owned())
            .spawn(move || {
                // UTILITY, not BACKGROUND: prompt wakeup delivers responses
                // to callers waiting with timeouts.
                apply_host_qos(QOS_CLASS_UTILITY);
                client_reader(reader_stream, reader_shared)
            })
            .map_err(|error| RpcError::Io(error.to_string()))?;
        Ok(Self {
            shared,
            closer: stream,
            default_timeout: config.default_timeout,
            reader: Mutex::new(Some(reader)),
        })
    }

    /// Session identifier accepted by this endpoint.
    pub fn session(&self) -> RpcSessionId {
        self.shared.session
    }

    /// Send one request and wait using the configured default timeout.
    pub fn call(&self, payload: &[u8]) -> RpcResult<Vec<u8>> {
        self.call_with_timeout(payload, self.default_timeout)
    }

    /// Send one request and wait up to `timeout`.
    ///
    /// A timeout removes the client-side waiter and sends a cancellation frame.
    /// Cancellation is cooperative: the server handler observes it through its
    /// call context and the transport suppresses a late successful response.
    pub fn call_with_timeout(&self, payload: &[u8], timeout: Duration) -> RpcResult<Vec<u8>> {
        if payload.len() > self.shared.max_payload {
            return Err(RpcError::InvalidPayload);
        }
        if timeout.is_zero() {
            return Err(RpcError::Timeout);
        }
        let call_id = self.shared.next_call.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel();
        {
            let mut state = lock(&self.shared.state, "RPC client state");
            if let Some(error) = &state.terminal {
                return Err(error.clone());
            }
            state.pending.insert(call_id, sender);
        }
        if let Err(error) = write_frame_locked(
            &self.shared.write,
            self.shared.session,
            FrameKind::Request,
            call_id,
            payload,
        ) {
            let failure = write_failure(error);
            fail_client(&self.shared, failure.clone());
            return Err(failure);
        }
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.shared.state, "RPC client state")
                    .pending
                    .remove(&call_id);
                let _ = write_frame_locked(
                    &self.shared.write,
                    self.shared.session,
                    FrameKind::Cancel,
                    call_id,
                    &[],
                );
                Err(RpcError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let terminal = lock(&self.shared.state, "RPC client state")
                    .terminal
                    .clone();
                Err(terminal.unwrap_or(RpcError::Disconnected))
            }
        }
    }

    /// Close the endpoint. In-flight callers receive a terminal error.
    pub fn close(&self) {
        {
            let state = lock(&self.shared.state, "RPC client state");
            if state.terminal.is_some() {
                drop(state);
                let _ = self.closer.shutdown(std::net::Shutdown::Both);
                self.join_reader();
                return;
            }
        }
        let _ = write_frame_locked(
            &self.shared.write,
            self.shared.session,
            FrameKind::Shutdown,
            0,
            &[],
        );
        fail_client(&self.shared, RpcError::Closed);
        let _ = self.closer.shutdown(std::net::Shutdown::Both);
        self.join_reader();
    }

    fn join_reader(&self) {
        let handle = lock(&self.reader, "RPC client reader").take();
        if let Some(handle) = handle
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.close();
    }
}

/// Cooperative cancellation and identity context supplied to a server handler.
#[derive(Clone)]
pub struct RpcCallContext {
    session: RpcSessionId,
    call_id: u64,
    cancelled: Arc<AtomicBool>,
}

impl RpcCallContext {
    /// Session carrying this call.
    pub fn session(&self) -> RpcSessionId {
        self.session
    }

    /// Transport call identifier.
    pub fn call_id(&self) -> u64 {
        self.call_id
    }

    /// Whether the client timed out or server shutdown requested cancellation.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

struct QueuedCall {
    call_id: u64,
    payload: Vec<u8>,
    cancelled: Arc<AtomicBool>,
}

struct QueueState {
    accepting: bool,
    calls: VecDeque<QueuedCall>,
}

struct ServerShared {
    session: RpcSessionId,
    max_payload: usize,
    max_pending_requests: usize,
    write: Mutex<UnixStream>,
    read_closer: UnixStream,
    queue: Mutex<QueueState>,
    queue_ready: Condvar,
    active: Mutex<BTreeMap<u64, Arc<AtomicBool>>>,
    shutting_down: AtomicBool,
}

type RpcHandler = Arc<dyn Fn(Vec<u8>, RpcCallContext) -> Result<Vec<u8>, Vec<u8>> + Send + Sync>;

fn send_transport_error(
    shared: &ServerShared,
    call_id: u64,
    class: u8,
    detail: &[u8],
) -> io::Result<()> {
    write_frame_locked(
        &shared.write,
        shared.session,
        FrameKind::Error,
        call_id,
        &error_payload(class, detail),
    )
}

fn initiate_server_shutdown(shared: &ServerShared) {
    {
        // Closing admission and setting the shutdown flag are ordered through
        // the queue lock. Once a worker can observe shutdown, no request can
        // still enter behind it and become orphaned.
        let mut queue = lock(&shared.queue, "RPC queue");
        if !queue.accepting {
            return;
        }
        queue.accepting = false;
    }
    shared.shutting_down.store(true, Ordering::SeqCst);
    for cancellation in lock(&shared.active, "RPC active calls").values() {
        cancellation.store(true, Ordering::SeqCst);
    }
    shared.queue_ready.notify_all();
    let _ = shared.read_closer.shutdown(std::net::Shutdown::Read);
}

fn enqueue_call(shared: &ServerShared, payload: Vec<u8>, call_id: u64) {
    enum Admission {
        Accepted,
        Busy,
        InvalidCallId,
        Shutdown,
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let admission = {
        let mut queue = lock(&shared.queue, "RPC queue");
        if !queue.accepting {
            Admission::Shutdown
        } else {
            let mut active = lock(&shared.active, "RPC active calls");
            if call_id == 0 || active.contains_key(&call_id) {
                Admission::InvalidCallId
            } else if active.len() >= shared.max_pending_requests {
                Admission::Busy
            } else {
                active.insert(call_id, Arc::clone(&cancelled));
                queue.calls.push_back(QueuedCall {
                    call_id,
                    payload,
                    cancelled,
                });
                Admission::Accepted
            }
        }
    };
    match admission {
        Admission::Accepted => shared.queue_ready.notify_one(),
        Admission::Busy => {
            let _ = send_transport_error(shared, call_id, ERROR_SERVER_BUSY, b"server queue full");
        }
        Admission::InvalidCallId => {
            let _ = send_transport_error(
                shared,
                call_id,
                ERROR_PROTOCOL,
                b"duplicate or reserved call identifier",
            );
            initiate_server_shutdown(shared);
        }
        Admission::Shutdown => {
            let _ = send_transport_error(shared, call_id, ERROR_SHUTDOWN, b"server shutting down");
        }
    }
}

fn server_reader(mut stream: UnixStream, shared: Arc<ServerShared>) {
    loop {
        let frame = match read_frame(&mut stream, shared.session, shared.max_payload) {
            Ok(FrameRead::Frame(frame)) => frame,
            Ok(FrameRead::Oversized { kind, call_id, len }) => {
                let detail = format!("oversized {kind:?} frame: {len} bytes");
                let _ = send_transport_error(&shared, call_id, ERROR_PROTOCOL, detail.as_bytes());
                initiate_server_shutdown(&shared);
                break;
            }
            Err(error) => {
                if let FrameReadError::Protocol(message) = error {
                    let _ = send_transport_error(&shared, 0, ERROR_PROTOCOL, message.as_bytes());
                }
                initiate_server_shutdown(&shared);
                break;
            }
        };
        match frame.kind {
            FrameKind::Request => enqueue_call(&shared, frame.payload, frame.call_id),
            FrameKind::Cancel => {
                if let Some(cancelled) =
                    lock(&shared.active, "RPC active calls").get(&frame.call_id)
                {
                    cancelled.store(true, Ordering::SeqCst);
                }
            }
            FrameKind::Shutdown => {
                initiate_server_shutdown(&shared);
                break;
            }
            FrameKind::Response | FrameKind::Error => {
                let _ = send_transport_error(
                    &shared,
                    frame.call_id,
                    ERROR_PROTOCOL,
                    b"client-only frame on server",
                );
                initiate_server_shutdown(&shared);
                break;
            }
        }
    }
}

fn worker(shared: Arc<ServerShared>, handler: RpcHandler) {
    loop {
        let queued = {
            let mut queue = lock(&shared.queue, "RPC queue");
            loop {
                if let Some(queued) = queue.calls.pop_front() {
                    break Some(queued);
                }
                if shared.shutting_down.load(Ordering::SeqCst) {
                    break None;
                }
                queue = shared
                    .queue_ready
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(queued) = queued else {
            break;
        };
        let result = if queued.cancelled.load(Ordering::SeqCst) {
            Err(RpcError::Cancelled)
        } else {
            let context = RpcCallContext {
                session: shared.session,
                call_id: queued.call_id,
                cancelled: Arc::clone(&queued.cancelled),
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handler(queued.payload, context)
            }));
            match outcome {
                Ok(Ok(response)) if !queued.cancelled.load(Ordering::SeqCst) => Ok(response),
                Ok(Ok(_)) => Err(RpcError::Cancelled),
                Ok(Err(payload)) if !queued.cancelled.load(Ordering::SeqCst) => {
                    Err(RpcError::Remote(payload))
                }
                Ok(Err(_)) => Err(RpcError::Cancelled),
                Err(_) if !queued.cancelled.load(Ordering::SeqCst) => {
                    Err(RpcError::Remote(b"handler panicked".to_vec()))
                }
                Err(_) => Err(RpcError::Cancelled),
            }
        };
        let send = match result {
            Ok(response) if response.len() <= shared.max_payload => write_frame_locked(
                &shared.write,
                shared.session,
                FrameKind::Response,
                queued.call_id,
                &response,
            ),
            Ok(_) => write_frame_locked(
                &shared.write,
                shared.session,
                FrameKind::Error,
                queued.call_id,
                &error_payload(ERROR_PROTOCOL, b"oversized response"),
            ),
            Err(error) => {
                let (class, detail) = match error {
                    RpcError::Remote(payload) => (ERROR_APPLICATION, payload),
                    RpcError::Cancelled => (ERROR_CANCELLED, Vec::new()),
                    _ => (ERROR_SHUTDOWN, Vec::new()),
                };
                if detail.len() < shared.max_payload {
                    write_frame_locked(
                        &shared.write,
                        shared.session,
                        FrameKind::Error,
                        queued.call_id,
                        &error_payload(class, &detail),
                    )
                } else {
                    write_frame_locked(
                        &shared.write,
                        shared.session,
                        FrameKind::Error,
                        queued.call_id,
                        &error_payload(ERROR_PROTOCOL, b"oversized error response"),
                    )
                }
            }
        };
        lock(&shared.active, "RPC active calls").remove(&queued.call_id);
        if send.is_err() {
            initiate_server_shutdown(&shared);
        }
    }
}

/// Server endpoint of one local framed RPC connection.
///
/// Shutdown is cooperative. It stops reads, marks every active call cancelled,
/// lets workers observe that state, and then joins the endpoint threads. A
/// handler that never inspects `RpcCallContext::is_cancelled` cannot be
/// preempted safely by this transport.
pub struct RpcServer {
    shared: Arc<ServerShared>,
    closer: UnixStream,
    reader: Mutex<Option<JoinHandle<()>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl RpcServer {
    /// Construct a server over an already established Unix stream.
    pub fn from_stream<F>(
        stream: UnixStream,
        session: RpcSessionId,
        config: RpcTransportConfig,
        handler: F,
    ) -> RpcResult<Self>
    where
        F: Fn(Vec<u8>, RpcCallContext) -> Result<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
    {
        config.validate()?;
        let reader_stream = stream
            .try_clone()
            .map_err(|error| RpcError::Io(error.to_string()))?;
        let writer = stream
            .try_clone()
            .map_err(|error| RpcError::Io(error.to_string()))?;
        let read_closer = stream
            .try_clone()
            .map_err(|error| RpcError::Io(error.to_string()))?;
        let shared = Arc::new(ServerShared {
            session,
            max_payload: config.max_payload,
            max_pending_requests: config.max_pending_requests,
            write: Mutex::new(writer),
            read_closer,
            queue: Mutex::new(QueueState {
                accepting: true,
                calls: VecDeque::new(),
            }),
            queue_ready: Condvar::new(),
            active: Mutex::new(BTreeMap::new()),
            shutting_down: AtomicBool::new(false),
        });
        let handler: RpcHandler = Arc::new(handler);
        let mut workers = Vec::with_capacity(config.worker_threads);
        for index in 0..config.worker_threads {
            let worker_shared = Arc::clone(&shared);
            let worker_handler = Arc::clone(&handler);
            let spawned = thread::Builder::new()
                .name(format!("xenora-rpc-worker-{index}"))
                .spawn(move || {
                    // UTILITY, not BACKGROUND: handlers produce replies that
                    // callers block on, so keep them promptly schedulable.
                    apply_host_qos(QOS_CLASS_UTILITY);
                    worker(worker_shared, worker_handler)
                });
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(error) => {
                    initiate_server_shutdown(&shared);
                    for worker in workers.drain(..) {
                        let _ = worker.join();
                    }
                    return Err(RpcError::Io(error.to_string()));
                }
            }
        }
        let reader_shared = Arc::clone(&shared);
        let reader = match thread::Builder::new()
            .name("xenora-rpc-server".to_owned())
            .spawn(move || {
                // UTILITY, not BACKGROUND: delays here postpone dispatch of
                // every queued request to the workers.
                apply_host_qos(QOS_CLASS_UTILITY);
                server_reader(reader_stream, reader_shared)
            }) {
            Ok(reader) => reader,
            Err(error) => {
                initiate_server_shutdown(&shared);
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                return Err(RpcError::Io(error.to_string()));
            }
        };
        Ok(Self {
            shared,
            closer: stream,
            reader: Mutex::new(Some(reader)),
            workers: Mutex::new(workers),
        })
    }

    /// Session identifier accepted by this endpoint.
    pub fn session(&self) -> RpcSessionId {
        self.shared.session
    }

    /// Stop accepting input, cooperatively cancel active calls and join endpoint threads.
    pub fn shutdown(&self) {
        initiate_server_shutdown(&self.shared);
        let reader = lock(&self.reader, "RPC server reader").take();
        if let Some(reader) = reader
            && reader.thread().id() != thread::current().id()
        {
            let _ = reader.join();
        }
        let workers = std::mem::take(&mut *lock(&self.workers, "RPC server workers"));
        for worker in workers {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
        // Responses to accepted calls have been written at this point. The
        // explicit shutdown frame gives the peer a terminal state even on
        // Unix implementations where duplicated stream descriptors do not
        // propagate a timely EOF after `shutdown`.
        let _ = write_frame_locked(
            &self.shared.write,
            self.shared.session,
            FrameKind::Shutdown,
            0,
            &[],
        );
        let _ = self.closer.shutdown(std::net::Shutdown::Both);
    }
}

impl Drop for RpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Establish a client/server pair on a Unix-domain stream socket pair.
pub fn local_pair_with_session<F>(
    session: RpcSessionId,
    config: RpcTransportConfig,
    handler: F,
) -> RpcResult<(RpcClient, RpcServer)>
where
    F: Fn(Vec<u8>, RpcCallContext) -> Result<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
{
    config.validate()?;
    let (client_stream, server_stream) =
        UnixStream::pair().map_err(|error| RpcError::Io(error.to_string()))?;
    let server = RpcServer::from_stream(server_stream, session, config.clone(), handler)?;
    let client = RpcClient::from_stream(client_stream, session, config)?;
    Ok((client, server))
}

/// Establish a client/server pair with a random session identifier.
pub fn local_pair<F>(config: RpcTransportConfig, handler: F) -> RpcResult<(RpcClient, RpcServer)>
where
    F: Fn(Vec<u8>, RpcCallContext) -> Result<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
{
    local_pair_with_session(RpcSessionId::random()?, config, handler)
}
