#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimeoutSettings {
    resolve: u32,
    connect: u32,
    send: u32,
    receive: u32,
}

impl Default for TimeoutSettings {
    fn default() -> Self {
        Self {
            resolve: 0,
            connect: 60_000,
            send: 30_000,
            receive: 30_000,
        }
    }
}

impl TimeoutSettings {
    fn option_mut(&mut self, option: u32) -> Option<&mut u32> {
        match option {
            WINHTTP_OPTION_RESOLVE_TIMEOUT => Some(&mut self.resolve),
            WINHTTP_OPTION_CONNECT_TIMEOUT => Some(&mut self.connect),
            WINHTTP_OPTION_SEND_TIMEOUT => Some(&mut self.send),
            WINHTTP_OPTION_RECEIVE_TIMEOUT => Some(&mut self.receive),
            _ => None,
        }
    }
}

fn timeout_duration(timeout: u32) -> Option<Duration> {
    (timeout != 0 && timeout != u32::MAX).then(|| Duration::from_millis(u64::from(timeout)))
}

enum HandleKind {
    Session {
        agent: Option<String>,
        timeouts: Arc<Mutex<TimeoutSettings>>,
    },
    Connection {
        agent: Option<String>,
        server: String,
        port: u32,
        session_timeouts: Arc<Mutex<TimeoutSettings>>,
    },
    Request {
        server: String,
        port: u32,
        verb: String,
        object_name: String,
        version: String,
        secure: bool,
        timeouts: Arc<Mutex<TimeoutSettings>>,
        transport: Arc<Mutex<TransportState>>,
    },
}

struct RequestSnapshot {
    server: String,
    port: u32,
    verb: String,
    object_name: String,
    version: String,
    secure: bool,
    timeouts: TimeoutSettings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransportPhase {
    New,
    Busy,
    Writing,
    Sent,
    Ready,
    Failed,
}

#[derive(Clone, Copy)]
enum BodyKind {
    Empty,
    Fixed(u64),
    UntilClose { eof: bool },
    Chunked,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkedPosition {
    SizeLine,
    Data,
    DataCrLf,
    Trailers,
    Eof,
}

struct ChunkedState {
    position: ChunkedPosition,
    chunk_remaining: u64,
    queued: VecDeque<u8>,
    trailer_bytes: usize,
}

impl ChunkedState {
    fn new() -> Self {
        Self {
            position: ChunkedPosition::SizeLine,
            chunk_remaining: 0,
            queued: VecDeque::new(),
            trailer_bytes: 0,
        }
    }
}

struct ResponseHead {
    status: u32,
    status_text: String,
    headers: Vec<(String, String)>,
    /// Exact wire text of the final response head: the status line and each
    /// header line in received order, every line CRLF-terminated, with no
    /// trailing blank line.
    raw: String,
}

struct TransportState {
    phase: TransportPhase,
    request_headers: Vec<(String, String)>,
    verb: String,
    stream: Option<BufReader<TcpStream>>,
    response: Option<ResponseHead>,
    write_remaining: u64,
    chunked_upload: bool,
    body: BodyKind,
    chunked: ChunkedState,
    /// The current redirect target. Initialized from the request snapshot at
    /// send time and rewritten by each followed redirect.
    server: String,
    port: u32,
    secure: bool,
    object_name: String,
    timeouts: TimeoutSettings,
    /// Content-Length declared at send time; zero means none. A POST-to-GET
    /// redirect rewrite clears it together with the replay body.
    total_length: u32,
    /// All body bytes sent so far, retained so a verb-preserving redirect can
    /// replay them exactly. Bounded; overflow fails a verb-preserving redirect.
    replay_body: Vec<u8>,
    replay_overflow: bool,
    redirects: u32,
    redirects_disabled: bool,
}

impl TransportState {
    fn new(agent: Option<String>, referrer: Option<String>, accept_types: Vec<String>) -> Self {
        let mut request_headers = Vec::new();
        if let Some(agent) = agent.filter(|agent| !agent.is_empty()) {
            request_headers.push(("User-Agent".to_owned(), agent));
        }
        if !accept_types.is_empty() {
            request_headers.push(("Accept".to_owned(), accept_types.join(", ")));
        }
        if let Some(referrer) = referrer {
            request_headers.push(("Referer".to_owned(), referrer));
        }
        Self {
            phase: TransportPhase::New,
            request_headers,
            verb: String::new(),
            stream: None,
            response: None,
            write_remaining: 0,
            chunked_upload: false,
            body: BodyKind::Empty,
            chunked: ChunkedState::new(),
            server: String::new(),
            port: 0,
            secure: false,
            object_name: String::new(),
            timeouts: TimeoutSettings::default(),
            total_length: 0,
            replay_body: Vec::new(),
            replay_overflow: false,
            redirects: 0,
            redirects_disabled: false,
        }
    }
}

/// The bounded redirect count Xenora follows inside one receive call. The
/// public text does not document a default maximum; ten is a Xenora choice.
const MAX_REDIRECTS: u32 = 10;

/// Resolves a redirect `Location` against the transport target, rewriting the
/// target fields in place. Absolute URLs crack through the same parser the
/// public cracking service uses with credentials forbidden. A colon in the
/// first path segment identifies an absolute URI, which must parse successfully.
/// A `/`-rooted relative location replaces the path, and other relative paths
/// resolve against the parent directory of the current path. Network-path
/// references are unsupported because they identify a different authority.
fn resolve_redirect(transport: &mut TransportState, location: &str) -> Result<(), u32> {
    if location.starts_with("//") || location.contains('\\') {
        return Err(ERROR_WINHTTP_REDIRECT_FAILED);
    }
    let absolute = location
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|segment| segment.contains(':'));
    if absolute {
        let wide: Vec<u16> = location.encode_utf16().collect();
        let parsed = url::parser::parse(&wide, true).map_err(|_| ERROR_WINHTTP_REDIRECT_FAILED)?;
        if parsed.scheme_id != 1 {
            // HTTPS targets need TLS, which the transport does not implement.
            return Err(ERROR_WINHTTP_REDIRECT_FAILED);
        }
        let text = |range: &std::ops::Range<usize>| -> String {
            wide[range.clone()]
                .iter()
                .map(|&unit| char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'))
                .collect()
        };
        let host = text(&parsed.host);
        if host.is_empty() || parsed.port == 0 {
            return Err(ERROR_WINHTTP_REDIRECT_FAILED);
        }
        let mut path = text(&parsed.path);
        if path.is_empty() {
            path.push('/');
        }
        path.push_str(&text(&parsed.extra));
        transport.server = host;
        transport.port = u32::from(parsed.port);
        transport.object_name = path;
        return Ok(());
    }
    let object = if location.starts_with('/') {
        location.to_owned()
    } else {
        let current = &transport.object_name;
        let parent = current.rfind('/').map_or(0, |index| index + 1);
        format!("{}{}", &current[..parent], location)
    };
    if !object.starts_with('/')
        || !object.is_ascii()
        || object.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
    {
        return Err(ERROR_WINHTTP_REDIRECT_FAILED);
    }
    transport.object_name = object;
    Ok(())
}

#[derive(Clone, Copy)]
struct StatusCallback {
    entry: u64,
    flags: u32,
}

struct WinHttpHandle {
    kind: HandleKind,
    parent: Option<u64>,
    context: u64,
    callback: Option<StatusCallback>,
}

impl WinHttpHandle {
    fn notification(&self, handle: u64, status: u32, payload: u64) -> Option<HandleNotification> {
        let callback = self
            .callback
            .filter(|callback| callback.flags & status != 0)?;
        Some(HandleNotification {
            entry: callback.entry,
            handle,
            context: self.context,
            status,
            payload,
        })
    }
}

struct HandleNotification {
    entry: u64,
    handle: u64,
    context: u64,
    status: u32,
    payload: u64,
}

struct CompleteHandleCall(u64);

impl CallbackTask for CompleteHandleCall {
    fn resume(
        &mut self,
        _callback_result: u64,
        _teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(self.0))
    }
}

fn notify_handle(
    event: Option<HandleNotification>,
    result: u64,
    memory: &mut GuestMemory,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    let Some(event) = event else {
        return Ok(CallbackStart::Return(result));
    };
    // The fifth Win64 argument (the information length) is at callback
    // RSP+40, which is scratch-40 in this dispatcher's frame layout. The
    // scratch slot after it holds an HINTERNET for the callback's lifetime.
    let stack_argument = callback_first_stack_argument(scratch).map_err(memory_fault)?;
    memory.write_u64(stack_argument, 8).map_err(memory_fault)?;
    let payload = scratch + 8;
    memory
        .write_u64(payload, event.payload)
        .map_err(memory_fault)?;
    Ok(CallbackStart::Call {
        task: Box::new(CompleteHandleCall(result)),
        entry: event.entry,
        args: [
            event.handle,
            event.context,
            u64::from(event.status),
            payload,
        ],
    })
}

/// The WinHTTP handle table owns all copied strings and request settings.
/// Later guest-memory writes cannot mutate an existing object.
#[derive(Default)]
pub(super) struct WinHttpHandles {
    pac207: BTreeMap<String, ()>,
    next: u64,
    handles: BTreeMap<u64, WinHttpHandle>,
}

impl WinHttpHandles {
    pub(super) fn open_count(&self) -> usize {
        self.handles.len()
    }

    pub(super) fn close_all(&mut self) {
        self.handles.clear();
    }

    fn insert(&mut self, parent: Option<u64>, kind: HandleKind) -> Result<u64, u32> {
        if self.handles.len() >= MAX_HANDLES {
            return Err(ERROR_OUTOFMEMORY);
        }
        let callback = match parent {
            Some(parent) => {
                self.live_handle(parent)
                    .ok_or(ERROR_INVALID_HANDLE)?
                    .callback
            }
            None => None,
        };
        self.next = self
            .next
            .checked_add(1)
            .filter(|next| *next < (1 << 32))
            .ok_or(ERROR_OUTOFMEMORY)?;
        let handle = 0x5748_0000_0000_0000 | self.next;
        self.handles.insert(
            handle,
            WinHttpHandle {
                kind,
                parent,
                context: 0,
                callback,
            },
        );
        Ok(handle)
    }

    fn derive(
        &mut self,
        parent: u64,
        kind: HandleKind,
    ) -> Result<(u64, Option<HandleNotification>), u32> {
        let child = self.insert(Some(parent), kind)?;
        let event = self.handles[&parent].notification(parent, HANDLE_CREATED, child);
        Ok((child, event))
    }

    fn configure_timeouts(
        &self,
        handle: u64,
        update: impl FnOnce(&mut TimeoutSettings) -> Result<(), u32>,
    ) -> Result<(), u32> {
        match self.kind(handle) {
            Some(HandleKind::Session { timeouts, .. }) => {
                update(&mut timeouts.lock().expect("WinHTTP timeouts"))
            }
            Some(HandleKind::Request {
                timeouts,
                transport,
                ..
            }) => {
                let request = transport.lock().expect("WinHTTP transport");
                if request.phase != TransportPhase::New {
                    return Err(ERROR_WINHTTP_INCORRECT_HANDLE_STATE);
                }
                update(&mut timeouts.lock().expect("WinHTTP timeouts"))
            }
            Some(_) => Err(ERROR_WINHTTP_INCORRECT_HANDLE_TYPE),
            None => Err(ERROR_INVALID_HANDLE),
        }
    }

    fn live_handle(&self, handle: u64) -> Option<&WinHttpHandle> {
        let entry = self.handles.get(&handle)?;
        let mut parent = entry.parent;
        while let Some(ancestor) = parent {
            parent = self.handles.get(&ancestor)?.parent;
        }
        Some(entry)
    }

    fn kind(&self, handle: u64) -> Option<&HandleKind> {
        self.live_handle(handle).map(|entry| &entry.kind)
    }

    fn context(&self, handle: u64) -> Option<u64> {
        self.live_handle(handle).map(|entry| entry.context)
    }

    fn live_handle_mut(&mut self, handle: u64) -> Result<&mut WinHttpHandle, u32> {
        self.live_handle(handle).ok_or(ERROR_INVALID_HANDLE)?;
        Ok(self
            .handles
            .get_mut(&handle)
            .expect("validated WinHTTP handle"))
    }

    fn set_context(&mut self, handle: u64, value: u64) -> Result<(), u32> {
        self.live_handle_mut(handle)?.context = value;
        Ok(())
    }
}
