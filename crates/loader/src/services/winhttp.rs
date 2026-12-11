// SPDX-License-Identifier: GPL-3.0-or-later

//! A bounded synchronous subset of the publicly documented WinHTTP API.
//!
//! The object layer models sessions, connections and requests. The transport
//! layer performs one cleartext HTTP/1.1 request/response exchange per connection
//! with `Connection: close`, limited to loopback addresses and `localhost`.
//! No DNS resolution is performed. TLS, asynchronous callbacks,
//! cancellation, authentication, proxying and connection reuse remain
//! unsupported. Requests can follow supported cleartext redirects or expose
//! the original redirect response when automatic following is disabled.

use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus,
    callback_first_stack_argument,
};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod request_headers;
mod url;

/// The caller-owned opaque value Windows stores on every WinHTTP handle
/// (Microsoft Learn, WINHTTP_OPTION_CONTEXT_VALUE in "Option Flags").
const WINHTTP_OPTION_CONTEXT_VALUE: u32 = 78;
// Request-only DWORD option and its supported flag (Windows SDK winhttp.h).
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_DISABLE_REDIRECTS: u32 = 0x0000_0002;
// Public WinHTTP status bits from winhttp.h.
const HANDLE_CREATED: u32 = 0x0000_0400;
const HANDLE_CLOSING: u32 = 0x0000_0800;
const HANDLE_NOTIFICATION_FLAGS: u32 = HANDLE_CREATED | HANDLE_CLOSING;
const INVALID_STATUS_CALLBACK: u64 = u64::MAX;

const MODULE: &str = "winhttp.dll";
const MAX_HANDLES: usize = 256;
const MAX_WIDE_UNITS: usize = 512;
const MAX_ACCEPT_TYPES: usize = 32;
const ERROR_OUTOFMEMORY: u32 = 14;
const ERROR_WINHTTP_INVALID_URL: u32 = 12005;
const ERROR_WINHTTP_INVALID_OPTION: u32 = 12009;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_WINHTTP_TIMEOUT: u32 = 12002;
const ERROR_WINHTTP_INCORRECT_HANDLE_TYPE: u32 = 12018;
const ERROR_WINHTTP_INCORRECT_HANDLE_STATE: u32 = 12019;
const ERROR_WINHTTP_CANNOT_CONNECT: u32 = 12029;
const ERROR_WINHTTP_CONNECTION_ERROR: u32 = 12030;
const ERROR_WINHTTP_INVALID_SERVER_RESPONSE: u32 = 12152;
const ERROR_WINHTTP_HEADER_SIZE_OVERFLOW: u32 = 12182;
const WINHTTP_QUERY_CONTENT_TYPE: u32 = 1;
const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_STATUS_TEXT: u32 = 20;
const WINHTTP_QUERY_SERVER: u32 = 37;
const WINHTTP_QUERY_DATE: u32 = 9;
const WINHTTP_QUERY_EXPIRES: u32 = 10;
const WINHTTP_QUERY_LAST_MODIFIED: u32 = 11;
const WINHTTP_QUERY_RAW_HEADERS: u32 = 21;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_CUSTOM: u32 = 65535;
const WINHTTP_QUERY_FLAG_SYSTEMTIME: u32 = 0x4000_0000;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_OPTION_RESOLVE_TIMEOUT: u32 = 2;
const WINHTTP_OPTION_CONNECT_TIMEOUT: u32 = 3;
const WINHTTP_OPTION_SEND_TIMEOUT: u32 = 5;
const WINHTTP_OPTION_RECEIVE_TIMEOUT: u32 = 6;
const ERROR_WINHTTP_HEADER_NOT_FOUND: u32 = 12150;
const ERROR_WINHTTP_REDIRECT_FAILED: u32 = 12156;
const MAX_ADDITIONAL_HEADER_UNITS: usize = 4096;
const MAX_HEADER_LINE_BYTES: usize = 8192;
const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;
const MAX_READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_OPTIONAL_BODY_BYTES: u32 = 16 * 1024 * 1024;

const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
const WINHTTP_FLAG_ASYNC: u32 = 0x1000_0000;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const DOCUMENTED_REQUEST_FLAGS: u32 = 0x0000_01cc | WINHTTP_FLAG_SECURE;

include!("winhttp_parts/session.rs");

include!("winhttp_parts/request.rs");

include!("winhttp_parts/response.rs");

fn fail_handle_call(
    state: &ServicesState,
    teb: u64,
    error: u32,
) -> Result<CallbackStart, ExitReason> {
    state.fail(teb, error, 0).map(CallbackStart::Return)
}

include!("winhttp_parts/http_date.rs");

include!("winhttp_parts/pac207.rs");

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    url::register(registry, state);

    // PHOENIX 207: query the configured constant PAC subset, or report the
    // documented discovery/download failure without inventing a proxy result.
    let pac = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpGetProxyForUrl",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            {
                let t = pac.winhttp.lock().expect("WinHTTP handle table");
                match t.kind(a.rcx) {
                    None => return pac.fail(teb, ERROR_INVALID_HANDLE, 0),
                    Some(HandleKind::Session { .. }) => {}
                    _ => return pac.fail(teb, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE, 0),
                }
            }
            let target = match read_wide_string(m, a.rdx, 2049) {
                Ok(s) if pac_url207(&s) => s,
                _ => return pac.fail(teb, ERROR_WINHTTP_INVALID_URL, 0),
            };
            let _ = target;
            if a.r8 == 0 || a.r9 == 0 || !m.can_read(a.r8, 32) || !m.can_write(a.r9, 24) {
                return pac.fail(teb, ERROR_INVALID_PARAMETER, 0);
            }
            let mut opt = [0u8; 32];
            m.read_bytes(a.r8, &mut opt)
                .map_err(ExitReason::MemoryFault)?;
            let flags = u32::from_le_bytes(opt[0..4].try_into().unwrap());
            let detect = u32::from_le_bytes(opt[4..8].try_into().unwrap());
            let config = u64::from_le_bytes(opt[8..16].try_into().unwrap());
            if opt[16..28].iter().any(|&v| v != 0)
                || flags == 0
                || flags & !3 != 0
                || (flags & 1 != 0 && (detect == 0 || detect & !3 != 0))
                || (flags & 1 == 0 && detect != 0)
                || (flags & 2 != 0 && config == 0)
                || (flags & 2 == 0 && config != 0)
            {
                return pac.fail(teb, ERROR_INVALID_PARAMETER, 0);
            }
            if flags & 2 == 0 {
                return pac.fail(teb, 12180, 0);
            }
            let url = match read_wide_string(m, config, 2049) {
                Ok(s) if pac_url207(&s) => s,
                _ => return pac.fail(teb, ERROR_WINHTTP_INVALID_URL, 0),
            };
            // Explicitly supplied PAC may be used after failed auto-discovery.
            if !pac
                .winhttp
                .lock()
                .expect("WinHTTP handle table")
                .pac207
                .contains_key(&url)
            {
                return pac.fail(teb, 12167, 0);
            }
            let mut out = [0u8; 24];
            out[..4].copy_from_slice(&WINHTTP_ACCESS_TYPE_NO_PROXY.to_le_bytes());
            m.write_bytes(a.r9, &out).map_err(ExitReason::MemoryFault)?;
            Ok(1)
        },
    );

    let open = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpOpen",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let agent = match read_optional_wide_string(memory, args.rcx) {
                Ok(value) => value,
                Err(error) => return open.fail(cpu.gs_base, error, 0),
            };
            let access_type = args.rdx as u32;
            match access_type {
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY | WINHTTP_ACCESS_TYPE_NO_PROXY => {}
                3 | 4 => return open.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0),
                _ => return open.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
            }
            // Proxy strings are inputs to WINHTTP_ACCESS_TYPE_NAMED_PROXY.
            // That access type is refused above; direct and default modes do
            // not consume them, so they are deliberately not dereferenced.
            let flags = args.get(4, memory).map_err(memory_fault)? as u32;
            if flags == WINHTTP_FLAG_ASYNC {
                return open.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            if flags != 0 {
                return open.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut handles = open.winhttp.lock().expect("WinHTTP handle table");
            match handles.insert(
                None,
                HandleKind::Session {
                    agent,
                    timeouts: Arc::new(Mutex::new(TimeoutSettings::default())),
                },
            ) {
                Ok(handle) => Ok(handle),
                Err(error) => open.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let status_callback = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpSetStatusCallback",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let flags = args.r8 as u32;
            if args.r9 != 0
                || (args.rdx != 0
                    && (flags & !HANDLE_NOTIFICATION_FLAGS != 0
                        || memory.fetch_instruction_byte(args.rdx).is_err()))
            {
                return status_callback.fail(
                    cpu.gs_base,
                    ERROR_INVALID_PARAMETER,
                    INVALID_STATUS_CALLBACK,
                );
            }
            let mut handles = status_callback
                .winhttp
                .lock()
                .expect("WinHTTP handle table");
            let entry = match handles.live_handle_mut(args.rcx) {
                Ok(entry) => entry,
                Err(error) => {
                    return status_callback.fail(cpu.gs_base, error, INVALID_STATUS_CALLBACK);
                }
            };
            let callback = (args.rdx != 0).then_some(StatusCallback {
                entry: args.rdx,
                flags,
            });
            let previous = std::mem::replace(&mut entry.callback, callback);
            Ok(previous.map_or(0, |callback| callback.entry))
        },
    );

    let connect = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "WinHttpConnect",
        ServiceStatus::Partial,
        move |args, teb, memory, scratch| {
            if args.r9 != 0 {
                return fail_handle_call(&connect, teb, ERROR_INVALID_PARAMETER);
            }
            let server = match read_wide_string(memory, args.rdx, MAX_WIDE_UNITS) {
                Ok(server) if valid_server_name(&server) => server,
                Ok(_) | Err(_) => {
                    return fail_handle_call(&connect, teb, ERROR_WINHTTP_INVALID_URL);
                }
            };
            // INTERNET_PORT is a WORD. As in the Win64 ABI, only the low
            // sixteen bits of the register carry the argument.
            let port = u32::from(args.r8 as u16);
            let mut handles = connect.winhttp.lock().expect("WinHTTP handle table");
            let (agent, session_timeouts) = match handles.kind(args.rcx) {
                Some(HandleKind::Session { agent, timeouts }) => {
                    (agent.clone(), Arc::clone(timeouts))
                }
                Some(_) => {
                    return fail_handle_call(&connect, teb, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE);
                }
                None => return fail_handle_call(&connect, teb, ERROR_INVALID_HANDLE),
            };
            let result = handles.derive(
                args.rcx,
                HandleKind::Connection {
                    agent,
                    server,
                    port,
                    session_timeouts,
                },
            );
            drop(handles);
            match result {
                Ok((handle, event)) => notify_handle(event, handle, memory, scratch),
                Err(error) => fail_handle_call(&connect, teb, error),
            }
        },
    );

    let request = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "WinHttpOpenRequest",
        ServiceStatus::Partial,
        move |args, teb, memory, scratch| {
            let verb = match read_optional_wide_string(memory, args.rdx) {
                Ok(Some(verb)) if valid_token(&verb) => verb,
                Ok(Some(_)) | Err(_) => {
                    return fail_handle_call(&request, teb, ERROR_INVALID_PARAMETER);
                }
                Ok(None) => "GET".to_owned(),
            };
            let object_name = match read_optional_wide_string(memory, args.r8) {
                Ok(Some(object)) => object,
                // Microsoft's examples pass NULL successfully but do not
                // specify an expansion. Retain the absent target honestly;
                // a transport slice must define wire behavior separately.
                Ok(None) => String::new(),
                Err(_) => return fail_handle_call(&request, teb, ERROR_INVALID_PARAMETER),
            };
            let version = match read_optional_wide_string(memory, args.r9) {
                Ok(Some(version)) if valid_token(&version) => version,
                Ok(Some(_)) | Err(_) => {
                    return fail_handle_call(&request, teb, ERROR_INVALID_PARAMETER);
                }
                Ok(None) => "HTTP/1.1".to_owned(),
            };
            let referrer_ptr = args.get(4, memory).map_err(memory_fault)?;
            let referrer = match read_optional_wide_string(memory, referrer_ptr) {
                Ok(value) => value,
                Err(error) => return fail_handle_call(&request, teb, error),
            };
            let accept_ptr = args.get(5, memory).map_err(memory_fault)?;
            let mut accept_types = Vec::new();
            if accept_ptr != 0 {
                let mut terminated = false;
                for index in 0..MAX_ACCEPT_TYPES {
                    let pointer = memory
                        .read_u64(accept_ptr + 8 * index as u64)
                        .map_err(|_| ERROR_INVALID_PARAMETER);
                    let pointer = match pointer {
                        Ok(pointer) => pointer,
                        Err(error) => return fail_handle_call(&request, teb, error),
                    };
                    if pointer == 0 {
                        terminated = true;
                        break;
                    }
                    let Ok(text) = read_wide_string(memory, pointer, MAX_WIDE_UNITS) else {
                        return fail_handle_call(&request, teb, ERROR_INVALID_PARAMETER);
                    };
                    accept_types.push(text);
                }
                if !terminated {
                    return fail_handle_call(&request, teb, ERROR_INVALID_PARAMETER);
                }
            }
            let flags = args.get(6, memory).map_err(memory_fault)? as u32;
            if flags & !DOCUMENTED_REQUEST_FLAGS != 0 {
                return fail_handle_call(&request, teb, ERROR_INVALID_PARAMETER);
            }
            if flags & !WINHTTP_FLAG_SECURE != 0 {
                return fail_handle_call(&request, teb, ERROR_NOT_SUPPORTED);
            }
            let mut handles = request.winhttp.lock().expect("WinHTTP handle table");
            let (agent, server, port, session_timeouts) = match handles.kind(args.rcx) {
                Some(HandleKind::Connection {
                    agent,
                    server,
                    port,
                    session_timeouts,
                }) => (
                    agent.clone(),
                    server.clone(),
                    *port,
                    Arc::clone(session_timeouts),
                ),
                Some(_) => {
                    return fail_handle_call(&request, teb, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE);
                }
                None => return fail_handle_call(&request, teb, ERROR_INVALID_HANDLE),
            };
            let result = handles.derive(
                args.rcx,
                HandleKind::Request {
                    server,
                    port,
                    verb,
                    object_name,
                    version,
                    secure: flags & WINHTTP_FLAG_SECURE != 0,
                    timeouts: Arc::new(Mutex::new(
                        *session_timeouts.lock().expect("WinHTTP timeouts"),
                    )),
                    transport: Arc::new(Mutex::new(TransportState::new(
                        agent,
                        referrer,
                        accept_types,
                    ))),
                },
            );
            drop(handles);
            match result {
                Ok((handle, event)) => notify_handle(event, handle, memory, scratch),
                Err(error) => fail_handle_call(&request, teb, error),
            }
        },
    );

    let set_timeouts = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpSetTimeouts",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let values = [
                args.rdx as i32,
                args.r8 as i32,
                args.r9 as i32,
                args.get(4, memory).map_err(memory_fault)? as i32,
            ];
            if values.iter().any(|&timeout| timeout < -1) {
                return set_timeouts.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let [resolve, connect, send, receive] = values.map(|timeout| timeout as u32);
            let handles = set_timeouts.winhttp.lock().expect("WinHTTP handle table");
            match handles.configure_timeouts(args.rcx, |timeouts| {
                *timeouts = TimeoutSettings {
                    resolve,
                    connect,
                    send,
                    receive,
                };
                Ok(())
            }) {
                Ok(()) => Ok(1),
                Err(error) => set_timeouts.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let set_option = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpSetOption",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            // WINHTTP_OPTION_CONTEXT_VALUE carries a DWORD_PTR, eight bytes
            // here; the timeouts are four. The size is part of the option's
            // own contract (Microsoft Learn, "Option Flags").
            if args.rdx as u32 == WINHTTP_OPTION_CONTEXT_VALUE {
                if args.r8 == 0 || args.r9 as u32 != 8 {
                    return set_option.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                }
                let value = match memory.read_u64(args.r8) {
                    Ok(value) => value,
                    Err(_) => return set_option.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
                };
                let mut handles = set_option.winhttp.lock().expect("WinHTTP handle table");
                return match handles.set_context(args.rcx, value) {
                    Ok(()) => Ok(1),
                    Err(error) => set_option.fail(cpu.gs_base, error, 0),
                };
            }
            if args.r8 == 0 || args.r9 as u32 != 4 {
                return set_option.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let value = match memory.read_u32(args.r8) {
                Ok(value) => value,
                Err(_) => return set_option.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
            };
            let handles = set_option.winhttp.lock().expect("WinHTTP handle table");
            if args.rdx as u32 == WINHTTP_OPTION_DISABLE_FEATURE {
                let transport = match request_transport(&handles, args.rcx) {
                    Ok(transport) => transport,
                    Err(error) => return set_option.fail(cpu.gs_base, error, 0),
                };
                let mut request = transport.lock().expect("WinHTTP transport");
                if request.phase != TransportPhase::New {
                    return set_option.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
                }
                if value == 0 {
                    return set_option.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                }
                if value != WINHTTP_DISABLE_REDIRECTS {
                    return set_option.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
                }
                request.redirects_disabled = true;
                return Ok(1);
            }
            match handles.configure_timeouts(args.rcx, |timeouts| {
                let timeout = timeouts
                    .option_mut(args.rdx as u32)
                    .ok_or(ERROR_WINHTTP_INVALID_OPTION)?;
                *timeout = value;
                Ok(())
            }) {
                Ok(()) => Ok(1),
                Err(error) => set_option.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let add_headers = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpAddRequestHeaders",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let headers = match read_request_headers(memory, args.rdx, args.r8 as u32, false) {
                Ok(headers) if !headers.is_empty() => headers,
                Ok(_) => return add_headers.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
                Err(error) => return add_headers.fail(cpu.gs_base, error, 0),
            };
            let handles = add_headers.winhttp.lock().expect("WinHTTP handle table");
            let transport = match request_transport(&handles, args.rcx) {
                Ok(transport) => transport,
                Err(error) => return add_headers.fail(cpu.gs_base, error, 0),
            };
            let mut request = transport.lock().expect("WinHTTP transport");
            if request.phase != TransportPhase::New {
                return add_headers.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            }
            match request_headers::update(&mut request.request_headers, headers, args.r9 as u32) {
                Ok(()) => Ok(1),
                Err(error) => add_headers.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let send = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpSendRequest",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            {
                let handles = send.winhttp.lock().expect("WinHTTP handle table");
                match handles.kind(args.rcx) {
                    Some(HandleKind::Request { secure: false, .. }) => {}
                    Some(HandleKind::Request { secure: true, .. }) => {
                        return send.fail(cpu.gs_base, ERROR_WINHTTP_CANNOT_CONNECT, 0);
                    }
                    Some(_) => {
                        return send.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE, 0);
                    }
                    None => return send.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0),
                }
            }
            let additional = match read_request_headers(memory, args.rdx, args.r8 as u32, true) {
                Ok(headers) => headers,
                Err(error) => return send.fail(cpu.gs_base, error, 0),
            };
            let optional_length = args.get(4, memory).map_err(memory_fault)? as u32;
            let total_length = args.get(5, memory).map_err(memory_fault)? as u32;
            let context = args.get(6, memory).map_err(memory_fault)?;
            if total_length < optional_length {
                return send.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            if optional_length > MAX_OPTIONAL_BODY_BYTES {
                return send.fail(cpu.gs_base, ERROR_OUTOFMEMORY, 0);
            }
            let mut body = vec![0; optional_length as usize];
            if optional_length != 0 {
                if args.r9 == 0 {
                    return send.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                }
                if memory.read_bytes(args.r9, &mut body).is_err() {
                    return send.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                }
            }
            let (snapshot, transport, mut wire) = {
                // Hold the table across the timeout snapshot and phase change.
                // Configuration changes either run first or see a started request.
                let mut handles = send.winhttp.lock().expect("WinHTTP handle table");
                let (snapshot, transport) = match request_parts(&handles, args.rcx) {
                    Ok(parts) => parts,
                    Err(error) => return send.fail(cpu.gs_base, error, 0),
                };
                let wire = {
                    let mut request = transport.lock().expect("WinHTTP transport");
                    if request.phase != TransportPhase::New {
                        return send.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
                    }
                    let chunked_upload = additional
                        .iter()
                        .chain(request.request_headers.iter())
                        .any(|(name, value)| {
                            name.eq_ignore_ascii_case("transfer-encoding")
                                && value.eq_ignore_ascii_case("chunked")
                        });
                    // The public contract requires absent optional data when
                    // the Transfer-Encoding header is present, and the
                    // Content-Length that dwTotalLength specifies cannot
                    // combine with it.
                    if chunked_upload && (optional_length != 0 || total_length != 0) {
                        return send.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                    }
                    let wire = match build_request_wire(
                        &snapshot,
                        &request.request_headers,
                        &additional,
                        total_length,
                    ) {
                        Ok(wire) => wire,
                        Err(error) => return send.fail(cpu.gs_base, error, 0),
                    };
                    request.phase = TransportPhase::Busy;
                    request.chunked_upload = chunked_upload;
                    request.write_remaining = u64::from(total_length - optional_length);
                    request.server = snapshot.server.clone();
                    request.port = u32::from(effective_port(snapshot.port, snapshot.secure));
                    request.secure = snapshot.secure;
                    request.object_name = snapshot.object_name.clone();
                    request.verb = snapshot.verb.clone();
                    request.timeouts = snapshot.timeouts;
                    request.total_length = total_length;
                    request.request_headers.extend(additional.iter().cloned());
                    request.replay_body = body.clone();
                    wire
                };
                if context != 0 {
                    // The request was validated under the same handle-table lock.
                    handles
                        .handles
                        .get_mut(&args.rcx)
                        .expect("live WinHTTP request")
                        .context = context;
                }
                (snapshot, transport, wire)
            };
            wire.extend_from_slice(&body);
            let port = effective_port(snapshot.port, snapshot.secure);
            let result =
                connect_tcp(&snapshot.server, port, snapshot.timeouts).and_then(|mut stream| {
                    stream.write_all(&wire).map_err(io_winhttp_error)?;
                    Ok(stream)
                });
            match result {
                Ok(stream) => {
                    let mut transport_guard = transport.lock().expect("WinHTTP transport");
                    transport_guard.phase = if transport_guard.write_remaining == 0
                        && !transport_guard.chunked_upload
                    {
                        TransportPhase::Sent
                    } else {
                        TransportPhase::Writing
                    };
                    transport_guard.verb = snapshot.verb;
                    transport_guard.stream = Some(BufReader::new(stream));
                    Ok(1)
                }
                Err(error) => {
                    fail_transport(&transport);
                    send.fail(cpu.gs_base, error, 0)
                }
            }
        },
    );

    let write_data = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpWriteData",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if args.r9 == 0 {
                return write_data.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            memory.write_u32(args.r9, 0).map_err(memory_fault)?;
            let wanted = args.r8 as u32;
            if wanted > MAX_OPTIONAL_BODY_BYTES {
                return write_data.fail(cpu.gs_base, ERROR_OUTOFMEMORY, 0);
            }
            if wanted != 0 && args.rdx == 0 {
                return write_data.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut bytes = vec![0; wanted as usize];
            if wanted != 0 && memory.read_bytes(args.rdx, &mut bytes).is_err() {
                return write_data.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let transport = {
                let handles = write_data.winhttp.lock().expect("WinHTTP handle table");
                match request_transport(&handles, args.rcx) {
                    Ok(transport) => transport,
                    Err(error) => return write_data.fail(cpu.gs_base, error, 0),
                }
            };
            let mut transport_guard = transport.lock().expect("WinHTTP transport");
            if transport_guard.phase != TransportPhase::Writing {
                return write_data.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            }
            if !transport_guard.chunked_upload
                && u64::from(wanted) > transport_guard.write_remaining
            {
                return write_data.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let result = match transport_guard.stream.as_mut() {
                Some(reader) => reader.get_mut().write_all(&bytes).map_err(io_winhttp_error),
                None => Err(ERROR_WINHTTP_INCORRECT_HANDLE_STATE),
            };
            match result {
                Ok(()) => {
                    if !transport_guard.chunked_upload {
                        transport_guard.write_remaining -= u64::from(wanted);
                        if transport_guard.write_remaining == 0 {
                            transport_guard.phase = TransportPhase::Sent;
                        }
                    }
                    if transport_guard.replay_body.len() + bytes.len()
                        <= MAX_OPTIONAL_BODY_BYTES as usize
                    {
                        transport_guard.replay_body.extend_from_slice(&bytes);
                    } else {
                        transport_guard.replay_overflow = true;
                    }
                    memory.write_u32(args.r9, wanted).map_err(memory_fault)?;
                    Ok(1)
                }
                Err(error) => {
                    transport_guard.phase = TransportPhase::Failed;
                    write_data.fail(cpu.gs_base, error, 0)
                }
            }
        },
    );

    let receive = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpReceiveResponse",
        ServiceStatus::Partial,
        move |args, cpu, _| {
            if args.rdx != 0 {
                return receive.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let transport = {
                let handles = receive.winhttp.lock().expect("WinHTTP handle table");
                match request_transport(&handles, args.rcx) {
                    Ok(transport) => transport,
                    Err(error) => return receive.fail(cpu.gs_base, error, 0),
                }
            };
            let mut transport_guard = transport.lock().expect("WinHTTP transport");
            let acceptable = transport_guard.phase == TransportPhase::Sent
                || (transport_guard.phase == TransportPhase::Writing
                    && transport_guard.chunked_upload);
            if !acceptable {
                return receive.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            }
            loop {
                let verb = transport_guard.verb.clone();
                let result = match transport_guard.stream.as_mut() {
                    Some(reader) => parse_response(reader, &verb),
                    None => Err(ERROR_WINHTTP_INCORRECT_HANDLE_STATE),
                };
                let (head, body) = match result {
                    Ok(parts) => parts,
                    Err(error) => {
                        transport_guard.phase = TransportPhase::Failed;
                        return receive.fail(cpu.gs_base, error, 0);
                    }
                };
                if transport_guard.redirects_disabled
                    || !matches!(head.status, 301 | 302 | 307 | 308)
                {
                    transport_guard.response = Some(head);
                    transport_guard.body = body;
                    transport_guard.phase = TransportPhase::Ready;
                    return Ok(1);
                }
                // Redirect: the connection closes anyway, so the old stream is
                // simply dropped and the target rewritten before resending.
                transport_guard.redirects += 1;
                if transport_guard.redirects > MAX_REDIRECTS {
                    transport_guard.phase = TransportPhase::Failed;
                    return receive.fail(cpu.gs_base, ERROR_WINHTTP_REDIRECT_FAILED, 0);
                }
                let Some((_, location)) = head
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("location"))
                else {
                    transport_guard.phase = TransportPhase::Failed;
                    return receive.fail(cpu.gs_base, ERROR_WINHTTP_HEADER_NOT_FOUND, 0);
                };
                let location = location.clone();
                transport_guard.stream = None;
                if let Err(error) = resolve_redirect(&mut transport_guard, &location) {
                    transport_guard.phase = TransportPhase::Failed;
                    return receive.fail(cpu.gs_base, error, 0);
                }
                // POST rewrites to GET and drops its body for the historical
                // statuses only; 307 and 308 preserve the verb and body.
                if !matches!(head.status, 307 | 308)
                    && transport_guard.verb.eq_ignore_ascii_case("POST")
                {
                    transport_guard.verb = "GET".to_owned();
                    transport_guard.replay_body.clear();
                    transport_guard.replay_overflow = false;
                    transport_guard.total_length = 0;
                }
                if transport_guard.replay_overflow {
                    transport_guard.phase = TransportPhase::Failed;
                    return receive.fail(cpu.gs_base, ERROR_WINHTTP_REDIRECT_FAILED, 0);
                }
                let snapshot = RequestSnapshot {
                    server: transport_guard.server.clone(),
                    port: transport_guard.port,
                    verb: transport_guard.verb.clone(),
                    object_name: transport_guard.object_name.clone(),
                    version: "HTTP/1.1".to_owned(),
                    secure: transport_guard.secure,
                    timeouts: transport_guard.timeouts,
                };
                let wire = match build_request_wire(
                    &snapshot,
                    &[],
                    &transport_guard.request_headers,
                    transport_guard.total_length,
                ) {
                    Ok(wire) => wire,
                    Err(error) => {
                        transport_guard.phase = TransportPhase::Failed;
                        return receive.fail(cpu.gs_base, error, 0);
                    }
                };
                let port = effective_port(snapshot.port, snapshot.secure);
                let result = connect_tcp(&snapshot.server, port, snapshot.timeouts).and_then(
                    |mut stream| {
                        stream.write_all(&wire).map_err(io_winhttp_error)?;
                        stream
                            .write_all(&transport_guard.replay_body)
                            .map_err(io_winhttp_error)?;
                        Ok(stream)
                    },
                );
                match result {
                    Ok(stream) => {
                        transport_guard.stream = Some(BufReader::new(stream));
                    }
                    Err(error) => {
                        transport_guard.phase = TransportPhase::Failed;
                        return receive.fail(cpu.gs_base, error, 0);
                    }
                }
            }
        },
    );

    let query_available = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpQueryDataAvailable",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if args.rdx == 0 {
                return query_available.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let transport = {
                let handles = query_available
                    .winhttp
                    .lock()
                    .expect("WinHTTP handle table");
                match request_transport(&handles, args.rcx) {
                    Ok(transport) => transport,
                    Err(error) => return query_available.fail(cpu.gs_base, error, 0),
                }
            };
            let mut transport_guard = transport.lock().expect("WinHTTP transport");
            if transport_guard.phase != TransportPhase::Ready {
                return query_available.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            }
            let body = transport_guard.body;
            let mut mark_eof = false;
            let TransportState {
                stream, chunked, ..
            } = &mut *transport_guard;
            let result = match stream.as_mut() {
                Some(reader) => match body {
                    BodyKind::Empty | BodyKind::Fixed(0) => Ok(0_usize),
                    BodyKind::Fixed(remaining) => match reader.fill_buf() {
                        Ok([]) => Err(ERROR_WINHTTP_CONNECTION_ERROR),
                        Ok(buffer) => Ok(buffer.len().min(remaining as usize)),
                        Err(error) => Err(io_winhttp_error(error)),
                    },
                    BodyKind::UntilClose { eof: true } => Ok(0_usize),
                    BodyKind::UntilClose { eof: false } => match reader.fill_buf() {
                        Ok(buffer) => {
                            if buffer.is_empty() {
                                mark_eof = true;
                            }
                            Ok(buffer.len())
                        }
                        Err(error) => Err(io_winhttp_error(error)),
                    },
                    BodyKind::Chunked => fill_chunked_queue(reader, chunked, MAX_READ_CHUNK_BYTES)
                        .map(|()| chunked.queued.len()),
                },
                None => Err(ERROR_WINHTTP_INCORRECT_HANDLE_STATE),
            };
            if mark_eof {
                transport_guard.body = BodyKind::UntilClose { eof: true };
            }
            match result {
                Ok(available) => {
                    memory
                        .write_u32(args.rdx, available as u32)
                        .map_err(memory_fault)?;
                    Ok(1)
                }
                Err(error) => {
                    transport_guard.phase = TransportPhase::Failed;
                    query_available.fail(cpu.gs_base, error, 0)
                }
            }
        },
    );

    let read_data = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpReadData",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if args.r9 == 0 {
                return read_data.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            memory.write_u32(args.r9, 0).map_err(memory_fault)?;
            let wanted = args.r8 as u32;
            if wanted != 0 {
                memory
                    .check_write(args.rdx, wanted as usize)
                    .map_err(memory_fault)?;
            }
            let transport = {
                let handles = read_data.winhttp.lock().expect("WinHTTP handle table");
                match request_transport(&handles, args.rcx) {
                    Ok(transport) => transport,
                    Err(error) => return read_data.fail(cpu.gs_base, error, 0),
                }
            };
            let mut transport_guard = transport.lock().expect("WinHTTP transport");
            if transport_guard.phase != TransportPhase::Ready {
                return read_data.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            }
            let body = transport_guard.body;
            let limit = match body {
                BodyKind::Empty | BodyKind::Fixed(0) => 0_usize,
                BodyKind::Fixed(remaining) => (remaining as usize)
                    .min(wanted as usize)
                    .min(MAX_READ_CHUNK_BYTES),
                BodyKind::UntilClose { eof: true } => 0_usize,
                BodyKind::UntilClose { eof: false } => (wanted as usize).min(MAX_READ_CHUNK_BYTES),
                BodyKind::Chunked => (wanted as usize).min(MAX_READ_CHUNK_BYTES),
            };
            let mut bytes = vec![0; limit];
            let result = if limit == 0 {
                Ok(0_usize)
            } else {
                let TransportState {
                    stream, chunked, ..
                } = &mut *transport_guard;
                match stream.as_mut() {
                    Some(reader) if matches!(body, BodyKind::Chunked) => {
                        fill_chunked_queue(reader, chunked, limit).map(|()| {
                            let mut count = 0;
                            while count < limit {
                                let Some(byte) = chunked.queued.pop_front() else {
                                    break;
                                };
                                bytes[count] = byte;
                                count += 1;
                            }
                            count
                        })
                    }
                    Some(reader) => reader.read(&mut bytes).map_err(io_winhttp_error),
                    None => Err(ERROR_WINHTTP_INCORRECT_HANDLE_STATE),
                }
            };
            match result {
                Ok(count) => {
                    match body {
                        BodyKind::Fixed(remaining) => {
                            if count == 0 && remaining != 0 {
                                transport_guard.phase = TransportPhase::Failed;
                                return read_data.fail(
                                    cpu.gs_base,
                                    ERROR_WINHTTP_CONNECTION_ERROR,
                                    0,
                                );
                            }
                            transport_guard.body = BodyKind::Fixed(remaining - count as u64);
                        }
                        BodyKind::UntilClose { eof: false } if count == 0 => {
                            transport_guard.body = BodyKind::UntilClose { eof: true };
                        }
                        _ => {}
                    }
                    bytes.truncate(count);
                    memory.write_bytes(args.rdx, &bytes).map_err(memory_fault)?;
                    memory
                        .write_u32(args.r9, count as u32)
                        .map_err(memory_fault)?;
                    Ok(1)
                }
                Err(error) => {
                    transport_guard.phase = TransportPhase::Failed;
                    read_data.fail(cpu.gs_base, error, 0)
                }
            }
        },
    );

    let query_headers = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpQueryHeaders",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let info_level = args.rdx as u32;
            let length_ptr = args.get(4, memory).map_err(memory_fault)?;
            let index_ptr = args.get(5, memory).map_err(memory_fault)?;
            if length_ptr == 0 || (args.r8 != 0) != (info_level == WINHTTP_QUERY_CUSTOM) {
                return query_headers.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let custom_name = if info_level == WINHTTP_QUERY_CUSTOM {
                match read_wide_string(memory, args.r8, MAX_HEADER_LINE_BYTES) {
                    Ok(name) if !name.is_empty() && name.is_ascii() && valid_header_name(&name) => {
                        Some(name)
                    }
                    _ => return query_headers.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
                }
            } else {
                None
            };
            let requested_index = if index_ptr != 0 {
                memory.read_u32(index_ptr).map_err(memory_fault)?
            } else {
                0
            };
            let systemtime_date = info_level & WINHTTP_QUERY_FLAG_SYSTEMTIME != 0;
            let date_header = match info_level & !WINHTTP_QUERY_FLAG_SYSTEMTIME {
                WINHTTP_QUERY_DATE => Some("date"),
                WINHTTP_QUERY_EXPIRES => Some("expires"),
                WINHTTP_QUERY_LAST_MODIFIED => Some("last-modified"),
                _ => None,
            };
            let numeric_status =
                info_level == (WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER);
            let numeric_length =
                info_level == (WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER);
            let textual_status = info_level == WINHTTP_QUERY_STATUS_CODE;
            let textual_status_text = info_level == WINHTTP_QUERY_STATUS_TEXT;
            let textual_content_type = info_level == WINHTTP_QUERY_CONTENT_TYPE;
            let textual_content_length = info_level == WINHTTP_QUERY_CONTENT_LENGTH;
            let textual_server = info_level == WINHTTP_QUERY_SERVER;
            let raw_nul = info_level == WINHTTP_QUERY_RAW_HEADERS;
            let raw_crlf = info_level == WINHTTP_QUERY_RAW_HEADERS_CRLF;
            let custom = info_level == WINHTTP_QUERY_CUSTOM;
            let textual_date = matches!(
                info_level,
                WINHTTP_QUERY_DATE | WINHTTP_QUERY_EXPIRES | WINHTTP_QUERY_LAST_MODIFIED
            );
            let supported = (systemtime_date && date_header.is_some())
                || (textual_date && date_header.is_some())
                || numeric_status
                || numeric_length
                || textual_status
                || textual_status_text
                || textual_content_type
                || textual_content_length
                || textual_server
                || raw_nul
                || raw_crlf
                || custom;
            if !supported {
                return query_headers.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            let transport = {
                let handles = query_headers.winhttp.lock().expect("WinHTTP handle table");
                match request_transport(&handles, args.rcx) {
                    Ok(transport) => transport,
                    Err(error) => return query_headers.fail(cpu.gs_base, error, 0),
                }
            };
            let transport_guard = transport.lock().expect("WinHTTP transport");
            if transport_guard.phase != TransportPhase::Ready {
                return query_headers.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            }
            let Some(response) = &transport_guard.response else {
                return query_headers.fail(cpu.gs_base, ERROR_WINHTTP_INCORRECT_HANDLE_STATE, 0);
            };
            let named_header = if custom {
                custom_name.as_deref()
            } else if systemtime_date || textual_date {
                date_header
            } else if textual_content_type {
                Some("content-type")
            } else if textual_content_length || numeric_length {
                Some("content-length")
            } else if textual_server {
                Some("server")
            } else {
                None
            };
            // The index parameter selects the zero-based occurrence of a
            // duplicate-named header, as the public implementation evidence
            // counts matches down; an index past the last occurrence is the
            // same not-found error as a missing header.
            let header_value = named_header.map(|wanted| {
                response
                    .headers
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
                    .nth(requested_index as usize)
                    .map(|(_, value)| value.as_str())
            });
            if matches!(header_value, Some(None)) {
                return query_headers.fail(cpu.gs_base, ERROR_WINHTTP_HEADER_NOT_FOUND, 0);
            }
            let (contents, success_length) = if systemtime_date {
                let value = header_value.and_then(|value| value).expect("date header");
                let Some(current_year) = http_filetime_year(query_headers.clock.now_filetime())
                else {
                    return query_headers.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                };
                let Some(time) = parse_http_date(value, current_year) else {
                    return query_headers.fail(
                        cpu.gs_base,
                        ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
                        0,
                    );
                };
                (http_system_time_bytes(time).to_vec(), 16_u32)
            } else if numeric_status {
                (response.status.to_le_bytes().to_vec(), 4_u32)
            } else if numeric_length {
                let value = header_value
                    .and_then(|value| value)
                    .expect("content-length");
                let Ok(value) = value.parse::<u32>() else {
                    return query_headers.fail(
                        cpu.gs_base,
                        ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
                        0,
                    );
                };
                (value.to_le_bytes().to_vec(), 4_u32)
            } else {
                let text = if textual_status {
                    response.status.to_string()
                } else if textual_status_text {
                    response.status_text.clone()
                } else if raw_crlf {
                    response.raw.clone()
                } else if raw_nul {
                    // The NUL-separated form is the same head with every line
                    // ending transcribed to a terminator: the capture ends
                    // CRLF-terminated, so the transcription ends with the last
                    // header's terminator and the encoding path appends the
                    // empty string's own, exactly as the public implementation
                    // evidence lays the form out.
                    response.raw.replace("\r\n", "\0")
                } else {
                    header_value
                        .and_then(|value| value)
                        .expect("named header")
                        .to_owned()
                };
                let unit_count = text.encode_utf16().count();
                let mut bytes = Vec::with_capacity((unit_count + 1) * 2);
                for unit in text.encode_utf16().chain([0]) {
                    bytes.extend(unit.to_le_bytes());
                }
                (bytes, (unit_count * 2) as u32)
            };
            let required = contents.len() as u32;
            let capacity = memory.read_u32(length_ptr).map_err(memory_fault)?;
            memory
                .write_u32(length_ptr, required)
                .map_err(memory_fault)?;
            if args.r9 == 0 || capacity < required {
                return query_headers.fail(cpu.gs_base, ERROR_INSUFFICIENT_BUFFER, 0);
            }
            memory
                .write_bytes(args.r9, &contents)
                .map_err(memory_fault)?;
            memory
                .write_u32(length_ptr, success_length)
                .map_err(memory_fault)?;
            if index_ptr != 0 {
                memory
                    .write_u32(index_ptr, requested_index.wrapping_add(1))
                    .map_err(memory_fault)?;
            }
            Ok(1)
        },
    );

    let query_option = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpQueryOption",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if args.r9 == 0 {
                return query_option.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let length_ptr = args.r9;
            let capacity = memory.read_u32(length_ptr).map_err(memory_fault)?;
            if args.rdx as u32 == WINHTTP_OPTION_CONTEXT_VALUE {
                let value = {
                    let handles = query_option.winhttp.lock().expect("WinHTTP handle table");
                    match handles.context(args.rcx) {
                        Some(value) => value,
                        None => {
                            return query_option.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
                        }
                    }
                };
                memory.write_u32(length_ptr, 8).map_err(memory_fault)?;
                if args.r8 == 0 || capacity < 8 {
                    return query_option.fail(cpu.gs_base, ERROR_INSUFFICIENT_BUFFER, 0);
                }
                memory.write_u64(args.r8, value).map_err(memory_fault)?;
                return Ok(1);
            }
            let mut timeouts = {
                let handles = query_option.winhttp.lock().expect("WinHTTP handle table");
                match handles.kind(args.rcx) {
                    Some(HandleKind::Session { timeouts, .. })
                    | Some(HandleKind::Request { timeouts, .. }) => {
                        *timeouts.lock().expect("WinHTTP timeouts")
                    }
                    Some(_) => {
                        return query_option.fail(
                            cpu.gs_base,
                            ERROR_WINHTTP_INCORRECT_HANDLE_TYPE,
                            0,
                        );
                    }
                    None => return query_option.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0),
                }
            };
            let Some(&mut value) = timeouts.option_mut(args.rdx as u32) else {
                return query_option.fail(cpu.gs_base, ERROR_WINHTTP_INVALID_OPTION, 0);
            };
            memory.write_u32(length_ptr, 4).map_err(memory_fault)?;
            if args.r8 == 0 || capacity < 4 {
                return query_option.fail(cpu.gs_base, ERROR_INSUFFICIENT_BUFFER, 0);
            }
            memory.write_u32(args.r8, value).map_err(memory_fault)?;
            Ok(1)
        },
    );

    let time_to = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpTimeToSystemTime",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let text = read_wide_string(memory, args.rcx, MAX_WIDE_UNITS)?;
                let current_year = http_filetime_year(time_to.clock.now_filetime())
                    .ok_or(ERROR_INVALID_PARAMETER)?;
                let time = parse_http_date(&text, current_year).ok_or(ERROR_INVALID_PARAMETER)?;
                write_http_system_time(memory, args.rdx, time)
            })();
            match result {
                Ok(()) => Ok(1),
                Err(error) => time_to.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let time_from = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "WinHttpTimeFromSystemTime",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                let input = read_http_system_time(memory, args.rcx)?;
                if !valid_http_system_date(input) {
                    return Err(ERROR_INVALID_PARAMETER);
                }
                let time = HttpSystemTime {
                    day_of_week: http_day_of_week(input.year, input.month, input.day),
                    ..input
                };
                write_http_date_string(memory, args.rdx, time)
            })();
            match result {
                Ok(()) => Ok(1),
                Err(error) => time_from.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let close = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "WinHttpCloseHandle",
        ServiceStatus::Partial,
        move |args, teb, memory, scratch| {
            // Permit explicit close even after an ancestor was closed.
            let entry = close
                .winhttp
                .lock()
                .expect("WinHTTP handle table")
                .handles
                .remove(&args.rcx);
            let Some(entry) = entry else {
                return fail_handle_call(&close, teb, ERROR_INVALID_HANDLE);
            };
            let event = if entry.context == 0 {
                None
            } else {
                entry.notification(args.rcx, HANDLE_CLOSING, args.rcx)
            };
            notify_handle(event, 1, memory, scratch)
        },
    );
}

// The service handlers return `Result<_, ExitReason>`; keeping the conversion
// in one place avoids exposing memory faults as successful handle values.
fn memory_fault(error: crate::memory::MemoryError) -> crate::cpu::ExitReason {
    crate::cpu::ExitReason::MemoryFault(error)
}

include!("winhttp_parts/tests.rs");
