// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded offline libHttpClient request-object services and explicit synthetic
//! loopback mocks. No network transport, ETW or authentication.
//! Public contract: Microsoft libHttpClient httpClient/httpProvider/trace APIs.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "libHttpClient.GDK.dll";
const INVALID: u64 = 0x8007_0057;
const FAIL: u64 = 0x8000_4005;
const OOM: u64 = 0x8007_000e;
const MAX_TEXT: usize = 16384;
const MAX_BODY: usize = 1024 * 1024;
const MAX_CALLS: usize = 64;
const MAX_HEADERS: usize = 32;
const MAX_MOCKS: usize = 64;

#[derive(Clone, Copy)]
struct Settings {
    values: [u32; 5],
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            values: [1, 0, 2, 30, 20],
        }
    }
}
#[derive(Default)]
struct Blob {
    ptr: u64,
    len: usize,
}
impl Blob {
    fn create(memory: &mut GuestMemory, bytes: &[u8], nul: bool) -> Result<Self, ExitReason> {
        if bytes.is_empty() && !nul {
            return Ok(Self::default());
        }
        let mut data = bytes.to_vec();
        if nul {
            data.push(0);
        }
        let ptr = memory
            .map_heap_allocation(PROCESS_HEAP, data.len())
            .map_err(ExitReason::MemoryFault)?;
        if let Err(err) = memory.write_bytes(ptr, &data) {
            memory.release_heap_allocation(PROCESS_HEAP, ptr);
            return Err(ExitReason::MemoryFault(err));
        }
        Ok(Self {
            ptr,
            len: bytes.len(),
        })
    }
    fn read(&self, memory: &GuestMemory) -> Result<Vec<u8>, ExitReason> {
        let mut bytes = vec![0; self.len];
        if !bytes.is_empty() {
            memory
                .read_bytes(self.ptr, &mut bytes)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(bytes)
    }
    fn release(&self, memory: &mut GuestMemory) {
        if self.ptr != 0 {
            memory.release_heap_allocation(PROCESS_HEAP, self.ptr);
        }
    }
}
struct Header {
    key: Vec<u8>,
    name: Blob,
    value: Blob,
    _trace: bool,
}
struct Call {
    performed: bool,
    refs: u32,
    settings: Settings,
    method: Blob,
    url: Blob,
    body: Blob,
    headers: Vec<Header>,
    tracing: bool,
    response: Response,
}
impl Call {
    fn new(memory: &mut GuestMemory, settings: Settings) -> Result<Self, ExitReason> {
        let method = Blob::create(memory, b"", true)?;
        let url = match Blob::create(memory, b"", true) {
            Ok(v) => v,
            Err(e) => {
                method.release(memory);
                return Err(e);
            }
        };
        Ok(Self {
            performed: false,
            refs: 1,
            settings,
            method,
            url,
            body: Blob::default(),
            headers: Vec::new(),
            tracing: true,
            response: Response::default(),
        })
    }
    fn release(&self, memory: &mut GuestMemory) {
        self.method.release(memory);
        self.url.release(memory);
        self.body.release(memory);
        self.response.release(memory);
        for h in &self.headers {
            h.name.release(memory);
            h.value.release(memory);
        }
    }
}
#[derive(Default)]
struct Client {
    initialized: u32,
    next: u64,
    defaults: Settings,
    calls: BTreeMap<u64, Call>,
    next_mock: u64,
    mocks: BTreeMap<u64, MockCall>,
    registrations: Vec<MockRegistration>,
}

#[derive(Default)]
struct MockResponse {
    body: Vec<u8>,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    status: u32,
    network_error: u32,
    platform_error: u32,
}
impl MockResponse {
    fn copy_to_guest(&self, memory: &mut GuestMemory) -> Result<Response, ExitReason> {
        let mut response = Response {
            body: Blob::create(memory, &self.body, true)?,
            status: self.status,
            network_error: self.network_error,
            platform_error: self.platform_error,
            ..Response::default()
        };
        for (name, value) in &self.headers {
            let header = (|| {
                let n = Blob::create(memory, name, true)?;
                let v = match Blob::create(memory, value, true) {
                    Ok(v) => v,
                    Err(error) => {
                        n.release(memory);
                        return Err(error);
                    }
                };
                Ok(Header {
                    key: name.to_ascii_lowercase(),
                    name: n,
                    value: v,
                    _trace: false,
                })
            })();
            match header {
                Ok(header) => response.headers.push(header),
                Err(error) => {
                    response.release(memory);
                    return Err(error);
                }
            }
        }
        Ok(response)
    }
}

struct MockCall {
    refs: u32,
    response: MockResponse,
}

struct MockRegistration {
    handle: u64,
    method: Option<Vec<u8>>,
    url: Option<Vec<u8>>,
    body: Option<Vec<u8>>,
    consumed: bool,
}
impl MockRegistration {
    fn matches(&self, method: &[u8], url: &[u8], body: &[u8]) -> bool {
        self.method.as_deref().is_none_or(|v| v == method)
            && self.url.as_deref().is_none_or(|v| v == url)
            && self.body.as_deref().is_none_or(|v| v == body)
    }
}

// Literal authorities only. No resolution, socket access or URL rewriting.
fn loopback_target(url: &[u8]) -> bool {
    let Ok(url) = std::str::from_utf8(url) else {
        return false;
    };
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    if rest
        .bytes()
        .any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let valid_port = |port: &str| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|n| n != 0)
    };
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, suffix)) = bracketed.split_once(']') else {
            return false;
        };
        return host
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback())
            && (suffix.is_empty() || suffix.strip_prefix(':').is_some_and(valid_port));
    }
    let host = if let Some((host, port)) = authority.split_once(':') {
        if !valid_port(port) {
            return false;
        }
        host
    } else {
        authority
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn matching_mock(
    client: &Client,
    call: &Call,
    memory: &GuestMemory,
) -> Result<Option<usize>, ExitReason> {
    if client.registrations.is_empty() {
        return Ok(None);
    }
    let url = call.url.read(memory)?;
    if !loopback_target(&url) {
        return Ok(None);
    }
    let method = call.method.read(memory)?;
    let body = call.body.read(memory)?;
    let mut last_match = None;
    for (index, registration) in client.registrations.iter().enumerate() {
        if registration.matches(&method, &url, &body) {
            if !registration.consumed {
                return Ok(Some(index));
            }
            last_match = Some(index);
        }
    }
    Ok(last_match)
}

fn string(memory: &GuestMemory, address: u64, limit: usize) -> Result<Option<Vec<u8>>, ExitReason> {
    if address == 0 {
        return Ok(None);
    }
    let mut out = Vec::new();
    for index in 0..=limit {
        let at = address
            .checked_add(index as u64)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let byte = memory.read_u8(at).map_err(ExitReason::MemoryFault)?;
        if byte == 0 {
            return Ok(Some(out));
        }
        if index == limit {
            return Ok(None);
        }
        out.push(byte);
    }
    Ok(None)
}
fn output(memory: &GuestMemory, ptr: u64, size: usize) -> Result<bool, ExitReason> {
    if ptr == 0 {
        return Ok(false);
    }
    memory
        .validate_access(ptr, size, "write")
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}
fn w64(memory: &mut GuestMemory, ptr: u64, value: u64) -> Result<(), ExitReason> {
    memory
        .write_u64(ptr, value)
        .map_err(ExitReason::MemoryFault)
}
fn w32(memory: &mut GuestMemory, ptr: u64, value: u32) -> Result<(), ExitReason> {
    memory
        .write_u32(ptr, value)
        .map_err(ExitReason::MemoryFault)
}
fn token(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
}

pub(super) fn register(registry: &mut ImportRegistry, runtime: &Arc<super::ServicesState>) {
    let shared = Arc::new(Mutex::new(Client::default()));
    register_wave14_async(registry, &shared, runtime);
    register_response(registry, &shared);
    register_mocks(registry, &shared);
    // Lifecycle plus the explicitly supported, pre-transport request surface.
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCInitialize",
        ServiceStatus::Partial,
        move |args, _, _| {
            if args.rcx != 0 {
                return Ok(INVALID);
            }
            let mut s = state.lock().expect("HTTP state");
            let Some(n) = s.initialized.checked_add(1) else {
                return Ok(FAIL);
            };
            s.initialized = n;
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallCreate",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rcx, 8)? {
                return Ok(INVALID);
            }
            let mut s = state.lock().expect("HTTP state");
            if s.initialized == 0 {
                return Ok(FAIL);
            }
            if s.calls.len() >= MAX_CALLS {
                return Ok(OOM);
            }
            let Some(id) = s.next.checked_add(1) else {
                return Ok(OOM);
            };
            let Some(handle) = 0x4843_0000_0000u64.checked_add(id) else {
                return Ok(OOM);
            };
            let call = Call::new(memory, s.defaults)?;
            if let Err(e) = w64(memory, args.rcx, handle) {
                call.release(memory);
                return Err(e);
            }
            s.next = id;
            s.calls.insert(handle, call);
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallDuplicateHandle",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(0);
            };
            let Some(n) = c.refs.checked_add(1) else {
                return Ok(0);
            };
            c.refs = n;
            Ok(args.rcx)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallCloseHandle",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            c.refs -= 1;
            if c.refs == 0 {
                s.calls
                    .remove(&args.rcx)
                    .expect("live call")
                    .release(memory);
            }
            Ok(0)
        },
    );

    // Getters and setters share the same per-call/default settings store.
    for (index, get, set) in [
        (
            0,
            "HCHttpCallRequestGetRetryAllowed",
            "HCHttpCallRequestSetRetryAllowed",
        ),
        (
            1,
            "HCHttpCallRequestGetRetryCacheId",
            "HCHttpCallRequestSetRetryCacheId",
        ),
        (
            2,
            "HCHttpCallRequestGetRetryDelay",
            "HCHttpCallRequestSetRetryDelay",
        ),
        (
            3,
            "HCHttpCallRequestGetTimeout",
            "HCHttpCallRequestSetTimeout",
        ),
        (
            4,
            "HCHttpCallRequestGetTimeoutWindow",
            "HCHttpCallRequestSetTimeoutWindow",
        ),
    ] {
        let state = Arc::clone(&shared);
        registry.register_with_status(DLL, get, ServiceStatus::Partial, move |args, _, memory| {
            if !output(memory, args.rdx, if index == 0 { 1 } else { 4 })? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            if s.initialized == 0 {
                return Ok(FAIL);
            }
            let settings = if args.rcx == 0 && index != 1 {
                s.defaults
            } else if let Some(c) = s.calls.get(&args.rcx) {
                c.settings
            } else {
                return Ok(INVALID);
            };
            let v = settings.values[index];
            if index == 0 {
                memory
                    .write_u8(args.rdx, v as u8)
                    .map_err(ExitReason::MemoryFault)?;
            } else {
                w32(memory, args.rdx, v)?;
            }
            Ok(0)
        });
        let state = Arc::clone(&shared);
        registry.register_with_status(DLL, set, ServiceStatus::Partial, move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            if s.initialized == 0 {
                return Ok(FAIL);
            }
            let v = if index == 0 {
                u32::from(args.rdx as u8 != 0)
            } else if index == 2 {
                (args.rdx as u32).max(2)
            } else {
                args.rdx as u32
            };
            let settings = if args.rcx == 0 {
                &mut s.defaults
            } else if let Some(c) = s.calls.get_mut(&args.rcx) {
                &mut c.settings
            } else {
                return Ok(INVALID);
            };
            settings.values[index] = v;
            Ok(0)
        });
    }
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallRequestSetUrl",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(method) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let Some(url) = string(memory, args.r8, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            if !token(&method)
                || url.is_empty()
                || url.iter().any(|b| b.is_ascii_control() || *b == b' ')
                || std::str::from_utf8(&url).is_err()
            {
                return Ok(INVALID);
            }
            let m = Blob::create(memory, &method, true)?;
            let u = match Blob::create(memory, &url, true) {
                Ok(v) => v,
                Err(e) => {
                    m.release(memory);
                    return Err(e);
                }
            };
            c.method.release(memory);
            c.url.release(memory);
            c.method = m;
            c.url = u;
            Ok(0)
        },
    );
    for (name, both) in [
        ("HCHttpCallGetRequestUrl", false),
        ("HCHttpCallRequestGetUrl", true),
    ] {
        let state = Arc::clone(&shared);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, memory| {
            if !output(memory, args.rdx, 8)? || (both && !output(memory, args.r8, 8)?) {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            if both {
                w64(memory, args.rdx, c.method.ptr)?;
                w64(memory, args.r8, c.url.ptr)?;
            } else {
                w64(memory, args.rdx, c.url.ptr)?;
            }
            Ok(0)
        });
    }
    for (name, is_string) in [
        ("HCHttpCallRequestSetRequestBodyBytes", false),
        ("HCHttpCallRequestSetRequestBodyString", true),
    ] {
        let state = Arc::clone(&shared);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let bytes = if is_string {
                let Some(b) = string(memory, args.rdx, MAX_BODY)? else {
                    return Ok(INVALID);
                };
                b
            } else {
                let len = args.r8 as u32 as usize;
                if len > MAX_BODY || (len != 0 && args.rdx == 0) {
                    return Ok(INVALID);
                }
                let mut b = vec![0; len];
                if len != 0 {
                    memory
                        .read_bytes(args.rdx, &mut b)
                        .map_err(ExitReason::MemoryFault)?;
                }
                b
            };
            let blob = Blob::create(memory, &bytes, false)?;
            c.body.release(memory);
            c.body = blob;
            Ok(0)
        });
    }
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallRequestGetRequestBodyBytes",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rdx, 8)? || !output(memory, args.r8, 4)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            w64(memory, args.rdx, c.body.ptr)?;
            w32(memory, args.r8, c.body.len as u32)?;
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallRequestSetHeader",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(name) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let Some(value) = string(memory, args.r8, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            if !token(&name) || value.iter().any(|b| b.is_ascii_control() && *b != b'\t') {
                return Ok(INVALID);
            }
            let key = name.to_ascii_lowercase();
            let existing = c.headers.iter().position(|h| h.key == key);
            if existing.is_none() && c.headers.len() >= MAX_HEADERS {
                return Ok(OOM);
            }
            let n = Blob::create(memory, &name, true)?;
            let v = match Blob::create(memory, &value, true) {
                Ok(v) => v,
                Err(e) => {
                    n.release(memory);
                    return Err(e);
                }
            };
            let h = Header {
                key,
                name: n,
                value: v,
                _trace: args.r9 as u8 != 0,
            };
            if let Some(i) = existing {
                let old = std::mem::replace(&mut c.headers[i], h);
                old.name.release(memory);
                old.value.release(memory);
            } else {
                c.headers.push(h);
            }
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallRequestGetNumHeaders",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rdx, 4)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            w32(memory, args.rdx, c.headers.len() as u32)?;
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallRequestGetHeaderAtIndex",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.r8, 8)? || !output(memory, args.r9, 8)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(h) = c.headers.get(args.rdx as u32 as usize) else {
                return Ok(INVALID);
            };
            w64(memory, args.r8, h.name.ptr)?;
            w64(memory, args.r9, h.value.ptr)?;
            Ok(0)
        },
    );
    // Extra provider-side lookup, useful for synthetic HTTP provider tests.
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallRequestGetHeader",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.r8, 8)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(name) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let key = name.to_ascii_lowercase();
            let value = c
                .headers
                .iter()
                .find(|h| h.key == key)
                .map_or(0, |h| h.value.ptr);
            w64(memory, args.r8, value)?;
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallSetTracing",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            c.tracing = args.rdx as u8 != 0;
            Ok(0)
        },
    );
    // Bounded local trace configuration and diagnostics.
    register_wave13_trace(registry);
}

// Response values are supplied by a guest-side synthetic provider or mock.
#[derive(Default)]
struct Response {
    body: Blob,
    message: Blob,
    headers: Vec<Header>,
    status: u32,
    network_error: u32,
    platform_error: u32,
}
impl Response {
    fn release(&self, memory: &mut GuestMemory) {
        self.body.release(memory);
        self.message.release(memory);
        for header in &self.headers {
            header.name.release(memory);
            header.value.release(memory);
        }
    }
}

fn register_response(registry: &mut ImportRegistry, shared: &Arc<Mutex<Client>>) {
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCIsInitialized",
        ServiceStatus::Partial,
        move |_, _, _| {
            Ok(u64::from(
                state.lock().expect("HTTP state").initialized != 0,
            ))
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallGetId",
        ServiceStatus::Partial,
        move |args, _, _| {
            let s = state.lock().expect("HTTP state");
            Ok(if s.calls.contains_key(&args.rcx) {
                args.rcx - 0x4843_0000_0000
            } else {
                0
            })
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseSetStatusCode",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            c.response.status = args.rdx as u32;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseSetNetworkErrorCode",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            c.response.network_error = args.rdx as u32;
            c.response.platform_error = args.r8 as u32;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseGetNetworkErrorCode",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rdx, 4)? || !output(memory, args.r8, 4)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            w32(memory, args.rdx, c.response.network_error)?;
            w32(memory, args.r8, c.response.platform_error)?;
            Ok(0)
        },
    );
    for (name, headers) in [
        ("HCHttpCallResponseGetStatusCode", false),
        ("HCHttpCallResponseGetNumHeaders", true),
    ] {
        let state = Arc::clone(shared);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, memory| {
            if !output(memory, args.rdx, 4)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            w32(
                memory,
                args.rdx,
                if headers {
                    c.response.headers.len() as u32
                } else {
                    c.response.status
                },
            )?;
            Ok(0)
        });
    }
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseSetPlatformNetworkErrorMessage",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(bytes) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let blob = Blob::create(memory, &bytes, true)?;
            c.response.message.release(memory);
            c.response.message = blob;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseSetResponseBodyBytes",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            if args.r8 > MAX_BODY as u64 || (args.r8 != 0 && args.rdx == 0) {
                return Ok(INVALID);
            }
            let mut bytes = vec![0; args.r8 as usize];
            if !bytes.is_empty() {
                memory
                    .read_bytes(args.rdx, &mut bytes)
                    .map_err(ExitReason::MemoryFault)?;
            }
            let blob = Blob::create(memory, &bytes, true)?;
            c.response.body.release(memory);
            c.response.body = blob;
            Ok(0)
        },
    );
    for (name, body) in [
        ("HCHttpCallResponseGetResponseString", true),
        ("HCHttpCallResponseGetPlatformNetworkErrorMessage", false),
    ] {
        let state = Arc::clone(shared);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, memory| {
            if !output(memory, args.rdx, 8)? {
                return Ok(INVALID);
            }
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let blob = if body {
                &mut c.response.body
            } else {
                &mut c.response.message
            };
            if blob.ptr == 0 {
                *blob = Blob::create(memory, b"", true)?;
            }
            w64(memory, args.rdx, blob.ptr)?;
            Ok(0)
        });
    }
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseGetResponseBodyBytesSize",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rdx, 8)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            w64(memory, args.rdx, c.response.body.len as u64)?;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseGetResponseBodyBytes",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            let len = c.response.body.len;
            if args.rdx < len as u64 {
                return Ok(INVALID);
            }
            if len != 0 && !output(memory, args.r8, len)? {
                return Ok(INVALID);
            }
            if args.r9 != 0 {
                output(memory, args.r9, 8)?;
            }
            let mut bytes = vec![0; len];
            if len != 0 {
                memory
                    .read_bytes(c.response.body.ptr, &mut bytes)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_bytes(args.r8, &bytes)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if args.r9 != 0 {
                w64(memory, args.r9, len as u64)?;
            }
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseSetHeader",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(name) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let Some(value) = string(memory, args.r8, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            if !token(&name) || value.iter().any(|b| b.is_ascii_control() && *b != b'\t') {
                return Ok(INVALID);
            }
            let key = name.to_ascii_lowercase();
            // Duplicate-header combination is outside this bounded provider slice.
            if c.response.headers.iter().any(|h| h.key == key) {
                return Ok(FAIL);
            }
            if c.response.headers.len() >= MAX_HEADERS {
                return Ok(OOM);
            }
            let n = Blob::create(memory, &name, true)?;
            let v = match Blob::create(memory, &value, true) {
                Ok(v) => v,
                Err(e) => {
                    n.release(memory);
                    return Err(e);
                }
            };
            c.response.headers.push(Header {
                key,
                name: n,
                value: v,
                _trace: false,
            });
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseGetHeader",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.r8, 8)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(name) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let key = name.to_ascii_lowercase();
            let ptr = c
                .response
                .headers
                .iter()
                .find(|h| h.key == key)
                .map_or(0, |h| h.value.ptr);
            w64(memory, args.r8, ptr)?;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCHttpCallResponseGetHeaderAtIndex",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.r8, 8)? || !output(memory, args.r9, 8)? {
                return Ok(INVALID);
            }
            let s = state.lock().expect("HTTP state");
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(h) = c.response.headers.get(args.rdx as u32 as usize) else {
                return Ok(INVALID);
            };
            w64(memory, args.r8, h.name.ptr)?;
            w64(memory, args.r9, h.value.ptr)?;
            Ok(0)
        },
    );
}

// Mock configuration and filters own their input bytes independently of guest
// buffers. Explicit removal or clearing is required before the final close.
fn register_mocks(registry: &mut ImportRegistry, shared: &Arc<Mutex<Client>>) {
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockCallCreate",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rcx, 8)? {
                return Ok(INVALID);
            }
            let mut s = state.lock().expect("HTTP state");
            if s.initialized == 0 {
                return Ok(FAIL);
            }
            if s.mocks.len() >= MAX_MOCKS {
                return Ok(OOM);
            }
            let Some(id) = s.next_mock.checked_add(1) else {
                return Ok(OOM);
            };
            let Some(handle) = 0x484d_0000_0000u64.checked_add(id) else {
                return Ok(OOM);
            };
            w64(memory, args.rcx, handle)?;
            s.next_mock = id;
            s.mocks.insert(
                handle,
                MockCall {
                    refs: 1,
                    response: MockResponse::default(),
                },
            );
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockCallDuplicateHandle",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(mock) = s.mocks.get_mut(&args.rcx) else {
                return Ok(0);
            };
            let Some(refs) = mock.refs.checked_add(1) else {
                return Ok(0);
            };
            mock.refs = refs;
            Ok(args.rcx)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockCallCloseHandle",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(mock) = s.mocks.get(&args.rcx) else {
                return Ok(INVALID);
            };
            if mock.refs == 1 {
                if s.registrations.iter().any(|r| r.handle == args.rcx) {
                    return Ok(FAIL);
                }
                s.mocks.remove(&args.rcx);
            } else {
                s.mocks.get_mut(&args.rcx).expect("live mock").refs -= 1;
            }
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockAddMock",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            if !s.mocks.contains_key(&args.rcx) {
                return Ok(INVALID);
            }
            if s.registrations.iter().any(|r| r.handle == args.rcx) {
                return Ok(FAIL);
            }
            let len = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32 as usize;
            if len > MAX_BODY || (args.r9 == 0 && len != 0) {
                return Ok(INVALID);
            }
            let method = string(memory, args.rdx, MAX_TEXT)?;
            let url = string(memory, args.r8, MAX_TEXT)?;
            if (args.rdx != 0 && method.as_deref().is_none_or(|m| !token(m)))
                || (args.r8 != 0
                    && url.as_ref().is_none_or(|u| {
                        u.is_empty()
                            || u.iter().any(|b| b.is_ascii_control() || *b == b' ')
                            || std::str::from_utf8(u).is_err()
                    }))
            {
                return Ok(INVALID);
            }
            let body = if args.r9 == 0 {
                None
            } else {
                let mut bytes = vec![0; len];
                memory
                    .read_bytes(args.r9, &mut bytes)
                    .map_err(ExitReason::MemoryFault)?;
                Some(bytes)
            };
            s.registrations.push(MockRegistration {
                handle: args.rcx,
                method,
                url,
                body,
                consumed: false,
            });
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockRemoveMock",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(index) = s.registrations.iter().position(|r| r.handle == args.rcx) else {
                return Ok(FAIL);
            };
            s.registrations.remove(index);
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockClearMocks",
        ServiceStatus::Partial,
        move |_, _, _| {
            let mut s = state.lock().expect("HTTP state");
            if s.initialized == 0 {
                return Ok(FAIL);
            }
            s.registrations.clear();
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockSetMockMatchedCallback",
        ServiceStatus::Partial,
        move |args, _, _| {
            let s = state.lock().expect("HTTP state");
            if !s.mocks.contains_key(&args.rcx) {
                return Ok(INVALID);
            }
            if args.rdx == 0 {
                return Ok(INVALID);
            }
            Ok(0x8000_4001) // E_NOTIMPL: no mock-match callback dispatch
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockResponseSetResponseBodyBytes",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(mock) = s.mocks.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let len = args.r8 as u32 as usize;
            if len > MAX_BODY || (args.rdx == 0 && len != 0) {
                return Ok(INVALID);
            }
            let mut body = vec![0; len];
            if len != 0 {
                memory
                    .read_bytes(args.rdx, &mut body)
                    .map_err(ExitReason::MemoryFault)?;
            }
            mock.response.body = body;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockResponseSetStatusCode",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(mock) = s.mocks.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            mock.response.status = args.rdx as u32;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockResponseSetNetworkErrorCode",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut s = state.lock().expect("HTTP state");
            let Some(mock) = s.mocks.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            mock.response.network_error = args.rdx as u32;
            mock.response.platform_error = args.r8 as u32;
            Ok(0)
        },
    );
    let state = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "HCMockResponseSetHeader",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            let Some(mock) = s.mocks.get_mut(&args.rcx) else {
                return Ok(INVALID);
            };
            let Some(name) = string(memory, args.rdx, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            let Some(value) = string(memory, args.r8, MAX_TEXT)? else {
                return Ok(INVALID);
            };
            if !token(&name)
                || std::str::from_utf8(&value).is_err()
                || value.iter().any(|b| b.is_ascii_control() && *b != b'\t')
            {
                return Ok(INVALID);
            }
            if mock
                .response
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(&name))
            {
                return Ok(FAIL);
            }
            if mock.response.headers.len() >= MAX_HEADERS {
                return Ok(OOM);
            }
            mock.response.headers.push((name, value));
            Ok(0)
        },
    );
}

// Public libHttpClient trace-level values (Off through Verbose). ETW has no
// host equivalent here; local diagnostic output is a separate bounded sink.
fn register_wave13_trace(registry: &mut ImportRegistry) {
    use std::sync::atomic::{AtomicU32, Ordering};
    let level = Arc::new(AtomicU32::new(0));
    let current = Arc::clone(&level);
    registry.register_with_status(
        DLL,
        "HCSettingsGetTraceLevel",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !output(memory, args.rcx, 4)? {
                return Ok(INVALID);
            }
            w32(memory, args.rcx, current.load(Ordering::Relaxed))?;
            Ok(0)
        },
    );
    let current = Arc::clone(&level);
    registry.register_with_status(
        DLL,
        "HCSettingsSetTraceLevel",
        ServiceStatus::Partial,
        move |args, _, _| {
            let value = args.rcx as u32;
            if value > 5 {
                return Ok(INVALID);
            }
            current.store(value, Ordering::Relaxed);
            Ok(0)
        },
    );
    let etw_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let etw_current = Arc::clone(&etw_enabled);
    registry.register_with_status(
        DLL,
        "HCTraceSetEtwEnabled",
        ServiceStatus::Partial,
        move |args, _, _| {
            // ETW emission has no host consumer (the modelled trace sink
            // is the trace-level path above), but the toggle itself is
            // ordinary logging initialisation real titles perform at
            // startup: record the requested state and answer success
            // for both values instead of trapping the enabling call.
            etw_current.store(args.rcx as u8 != 0, Ordering::Relaxed);
            Ok(0)
        },
    );
    registry.register_with_status(
        DLL,
        "HCTraceImplMessage",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let severity = args.rdx as u32;
            if severity > 5 {
                return Err(ExitReason::IllegalInstruction(0xFE));
            }
            if severity == 0 || severity > level.load(Ordering::Relaxed) {
                return Ok(0);
            }
            if args.rcx == 0 {
                return Err(ExitReason::IllegalInstruction(0xFE));
            }
            let name = memory.read_u64(args.rcx).map_err(ExitReason::MemoryFault)?;
            let verbosity = memory
                .read_u32(
                    args.rcx
                        .checked_add(8)
                        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
                )
                .map_err(ExitReason::MemoryFault)?;
            if verbosity > 5 {
                return Err(ExitReason::IllegalInstruction(0xFE));
            }
            if severity > verbosity {
                return Ok(0);
            }
            let area = string(memory, name, 128)?.ok_or(ExitReason::IllegalInstruction(0xFE))?;
            let format =
                string(memory, args.r8, 4096)?.ok_or(ExitReason::IllegalInstruction(0xFE))?;
            let mut literal = Vec::with_capacity(format.len());
            let mut it = format.into_iter();
            while let Some(byte) = it.next() {
                if byte == b'%' && it.next() != Some(b'%') {
                    // No variadic formatting claims until Win64 varargs are wired.
                    return Err(ExitReason::IllegalInstruction(0xFE));
                }
                literal.push(byte);
            }
            // Debug formatting escapes guest control characters in host diagnostics.
            eprintln!(
                "xenora-hc-trace {} {:?}: {:?}",
                severity,
                String::from_utf8_lossy(&area),
                String::from_utf8_lossy(&literal)
            );
            Ok(0)
        },
    );
}

// The synthetic HTTP client has no network transport. Only explicit matching
// loopback mock responses complete successfully. Every other configured request
// completes with ERROR_NETWORK_UNREACHABLE. Cleanup requires closing handles.
fn register_wave14_async(
    registry: &mut ImportRegistry,
    shared: &Arc<Mutex<Client>>,
    runtime: &Arc<super::ServicesState>,
) {
    let state = Arc::clone(shared);
    let services = Arc::clone(runtime);
    registry.register_with_status(
        DLL,
        "HCHttpCallPerformAsync",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            if s.initialized == 0 {
                return Ok(FAIL);
            }
            let Some(c) = s.calls.get(&args.rcx) else {
                return Ok(INVALID);
            };
            if c.method.len == 0 || c.url.len == 0 || c.performed {
                return Ok(INVALID);
            }
            const OFFLINE: u64 = 0x8007_04cf; // HRESULT_FROM_WIN32(ERROR_NETWORK_UNREACHABLE)
            let matched = matching_mock(&s, c, memory)?;
            let (response, status) = if let Some(index) = matched {
                // Validate the full XAsyncBlock before staging guest allocations.
                if !output(memory, args.rdx, 56)? {
                    return Ok(INVALID);
                }
                let mock = s
                    .mocks
                    .get(&s.registrations[index].handle)
                    .expect("registered mock");
                (mock.response.copy_to_guest(memory)?, 0)
            } else {
                (
                    Response {
                        network_error: OFFLINE as u32,
                        platform_error: 1231,
                        ..Response::default()
                    },
                    OFFLINE,
                )
            };
            match super::xasync::complete_native_offline(&services, memory, args.rdx, status) {
                Ok(0) => {
                    let c = s.calls.get_mut(&args.rcx).expect("live call");
                    c.response.release(memory);
                    c.response = response;
                    c.performed = true;
                    if let Some(index) = matched {
                        s.registrations[index].consumed = true;
                    }
                    Ok(0)
                }
                result => {
                    response.release(memory);
                    result
                }
            }
        },
    );
    let state = Arc::clone(shared);
    let services = Arc::clone(runtime);
    registry.register_with_status(
        DLL,
        "HCCleanupAsync",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut s = state.lock().expect("HTTP state");
            if s.initialized == 0 || !s.calls.is_empty() || !s.mocks.is_empty() {
                return Ok(FAIL);
            }
            let result = super::xasync::complete_native_offline(&services, memory, args.rcx, 0)?;
            if result == 0 {
                s.initialized -= 1;
                if s.initialized == 0 {
                    s.defaults = Settings::default();
                }
            }
            Ok(result)
        },
    );
}
