// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest import witnesses derived from RFC 6455 sections 4, 5 and 7
//! (https://www.rfc-editor.org/rfc/rfc6455) and the
//! Microsoft WinHTTP WebSocket API documentation:
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketcompleteupgrade
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketsend
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketreceive
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketshutdown
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketclose
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketqueryclosestatus
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpsetoption
//! Only synchronous, unfragmented wire messages are covered.

mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use support::{Guest, SCRATCH};

const IMPORTS: &[(&str, &str)] = &[
    ("winhttp.dll", "WinHttpOpen"),
    ("winhttp.dll", "WinHttpConnect"),
    ("winhttp.dll", "WinHttpOpenRequest"),
    ("winhttp.dll", "WinHttpSetOption"),
    ("winhttp.dll", "WinHttpSetTimeouts"),
    ("winhttp.dll", "WinHttpSendRequest"),
    ("winhttp.dll", "WinHttpReceiveResponse"),
    ("winhttp.dll", "WinHttpQueryHeaders"),
    ("winhttp.dll", "WinHttpReadData"),
    ("winhttp.dll", "WinHttpQueryDataAvailable"),
    ("winhttp.dll", "WinHttpSetStatusCallback"),
    ("winhttp.dll", "WinHttpWebSocketCompleteUpgrade"),
    ("winhttp.dll", "WinHttpWebSocketSend"),
    ("winhttp.dll", "WinHttpWebSocketReceive"),
    ("winhttp.dll", "WinHttpWebSocketShutdown"),
    ("winhttp.dll", "WinHttpWebSocketClose"),
    ("winhttp.dll", "WinHttpWebSocketQueryCloseStatus"),
    ("winhttp.dll", "WinHttpCloseHandle"),
    ("kernel32.dll", "GetLastError"),
];
const HOST: u64 = SCRATCH;
const PATH: u64 = SCRATCH + 32;
const DATA: u64 = SCRATCH + 128;
const COUNT: u64 = SCRATCH + 256;
const KIND: u64 = SCRATCH + 264;
const STATUS: u64 = SCRATCH + 272;
const EVENT: u64 = SCRATCH + 0x300;
const ERROR_INCORRECT_HANDLE_STATE: u64 = 12019;
const OPTION_UPGRADE: u64 = 114;
const BINARY_MESSAGE: u64 = 0;
const BINARY_FRAGMENT: u64 = 1;
const UTF8_MESSAGE: u64 = 2;
const UTF8_FRAGMENT: u64 = 3;
const CLOSE_BUFFER: u64 = 4;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_INSUFFICIENT_BUFFER: u64 = 122;
const ERROR_INVALID_OPERATION: u64 = 4317;
const ERROR_INVALID_HANDLE: u64 = 6;
const TIMEOUT: Duration = Duration::from_secs(5);
const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

// Independently implement the SHA-1 compression equations from RFC 3174,
// section 6.1, for the RFC 6455 handshake oracle. The runtime hash code and
// encoder are intentionally not dependencies of this witness.
fn sha1(input: &[u8]) -> [u8; 20] {
    let mut message = input.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(input.len() as u64 * 8).to_be_bytes());
    let mut state = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in message.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in words.into_iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (old, new) in state.iter_mut().zip([a, b, c, d, e]) {
            *old = old.wrapping_add(new);
        }
    }
    let mut output = [0; 20];
    for (bytes, word) in output.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    output
}

fn accept_value(key: &str) -> String {
    let input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let hash = sha1(input.as_bytes());
    let mut output = String::new();
    let mut accumulator = 0u32;
    let mut bits = 0;
    for byte in hash {
        accumulator = (accumulator << 8) | u32::from(byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            output.push(char::from(BASE64[((accumulator >> bits) & 63) as usize]));
        }
    }
    if bits != 0 {
        output.push(char::from(
            BASE64[((accumulator << (6 - bits)) & 63) as usize],
        ));
    }
    while !output.len().is_multiple_of(4) {
        output.push('=');
    }
    output
}

fn serve<T: Send + 'static>(
    handler: impl FnOnce(TcpStream, u16) -> T + Send + 'static,
) -> (u16, JoinHandle<T>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let thread = thread::spawn(move || {
        let start = Instant::now();
        let socket = loop {
            match listener.accept() {
                Ok((socket, peer)) => {
                    assert!(peer.ip().is_loopback());
                    break socket;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(start.elapsed() < TIMEOUT, "guest never connected");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        socket.set_write_timeout(Some(TIMEOUT)).unwrap();
        handler(socket, port)
    });
    (port, thread)
}

fn request_headers(socket: &mut TcpStream, port: u16) -> BTreeMap<String, Vec<String>> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        assert!(bytes.len() < 4096);
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
    }
    let request = std::str::from_utf8(&bytes).unwrap();
    let mut lines = request.strip_suffix("\r\n\r\n").unwrap().split("\r\n");
    assert_eq!(lines.next().unwrap(), "GET /chat HTTP/1.1");
    let mut headers = BTreeMap::<String, Vec<String>>::new();
    for line in lines {
        let (name, value) = line.split_once(':').unwrap();
        headers
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(value.trim().to_owned());
    }
    assert_eq!(headers["host"], [format!("127.0.0.1:{port}")]);
    headers
}

fn upgrade(socket: &mut TcpStream, port: u16, valid: bool, initial_frames: &[u8]) -> String {
    let headers = request_headers(socket, port);
    assert_eq!(headers["upgrade"].len(), 1);
    assert!(headers["upgrade"][0].eq_ignore_ascii_case("websocket"));
    assert_eq!(headers["connection"].len(), 1);
    assert!(
        headers["connection"][0]
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
    );
    assert_eq!(headers["sec-websocket-version"], ["13"]);
    assert_eq!(headers["sec-websocket-key"].len(), 1);
    let key = &headers["sec-websocket-key"][0];
    // A canonical 16-byte nonce has exactly 22 base64 digits and two pads.
    assert_eq!(key.len(), 24);
    assert_eq!(&key[22..], "==");
    assert!(
        key.as_bytes()[..22]
            .iter()
            .all(|byte| BASE64.contains(byte))
    );
    assert!(b"AQgw".contains(&key.as_bytes()[21]));
    let mut accept = accept_value(key);
    if !valid {
        accept.replace_range(..1, if &accept[..1] == "A" { "B" } else { "A" });
    }
    let mut response = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").into_bytes();
    response.extend_from_slice(initial_frames);
    socket.write_all(&response).unwrap();
    key.clone()
}

fn expect_frame(socket: &mut TcpStream, opcode: u8, expected: &[u8]) {
    let mut header = [0; 2];
    socket.read_exact(&mut header).unwrap();
    assert_eq!(header, [0x80 | opcode, 0x80 | expected.len() as u8]);
    let mut mask = [0; 4];
    socket.read_exact(&mut mask).unwrap();
    let mut payload = vec![0; expected.len()];
    socket.read_exact(&mut payload).unwrap();
    let decoded: Vec<_> = payload
        .into_iter()
        .zip(mask.into_iter().cycle())
        .map(|(byte, key)| byte ^ key)
        .collect();
    assert_eq!(decoded, expected);
}

fn new_request(port: u16) -> (Guest, u64, u64, u64) {
    // Original Win64 callback writes each argument and the pointed-to handle
    // into the guest's scratch record. The fifth argument is at RSP+40.
    let mut callback = vec![0x48, 0xb8]; // mov rax, EVENT
    callback.extend_from_slice(&EVENT.to_le_bytes());
    callback.extend_from_slice(&[
        0x48, 0x89, 0x08, // mov [rax], rcx
        0x48, 0x89, 0x50, 8, // mov [rax+8], rdx
        0x44, 0x89, 0x40, 16, // mov [rax+16], r8d
        0x4d, 0x8b, 0x11, // mov r10, [r9]
        0x4c, 0x89, 0x50, 24, // mov [rax+24], r10
        0x44, 0x8b, 0x54, 0x24, 40, // mov r10d, [rsp+40]
        0x44, 0x89, 0x50, 32,   // mov [rax+32], r10d
        0xc3, // ret
    ]);
    let mut guest = Guest::new(IMPORTS, &[callback]);
    for (base, value) in [(HOST, "127.0.0.1"), (PATH, "/chat")] {
        for (index, unit) in value.encode_utf16().chain([0]).enumerate() {
            guest
                .memory
                .write_u16(base + index as u64 * 2, unit)
                .unwrap();
        }
    }
    let session = guest.call("WinHttpOpen", &[0, 1, 0, 0, 0]);
    assert_ne!(session, 0);
    assert_eq!(
        guest.call("WinHttpSetTimeouts", &[session, 2000, 2000, 2000, 2000]),
        1
    );
    let connection = guest.call("WinHttpConnect", &[session, HOST, port.into(), 0]);
    assert_ne!(connection, 0);
    let request = guest.call("WinHttpOpenRequest", &[connection, 0, PATH, 0, 0, 0, 0]);
    assert_ne!(request, 0);
    (guest, session, connection, request)
}

fn request_upgrade(guest: &mut Guest, request: u64) {
    assert_eq!(
        guest.call("WinHttpSetOption", &[request, OPTION_UPGRADE, 0, 0]),
        1
    );
    send_request(guest, request);
}

fn send_request(guest: &mut Guest, request: u64) {
    assert_eq!(
        guest.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
        1
    );
    assert_eq!(guest.call("WinHttpReceiveResponse", &[request, 0]), 1);
}

fn status(guest: &mut Guest, request: u64, expected: u32) {
    guest.memory.write_u32(COUNT, 4).unwrap();
    assert_eq!(
        guest.call(
            "WinHttpQueryHeaders",
            &[request, 0x2000_0013, 0, STATUS, COUNT, 0]
        ),
        1
    );
    assert_eq!(guest.u32_at(STATUS), expected);
}

fn complete(guest: &mut Guest, request: u64) -> u64 {
    status(guest, request, 101);
    let websocket = guest.call("WinHttpWebSocketCompleteUpgrade", &[request, 0x5773]);
    assert_ne!(websocket, 0);
    assert_ne!(websocket, request);
    assert_eq!(
        guest.call("WinHttpWebSocketCompleteUpgrade", &[request, 0]),
        0
    );
    assert_consumed_request(guest, request);
    close_handle(guest, request);
    websocket
}

fn assert_consumed_request(guest: &mut Guest, request: u64) {
    assert_eq!(
        guest.call("WinHttpReadData", &[request, DATA, 16, COUNT]),
        0
    );
    assert_eq!(guest.error(), ERROR_INCORRECT_HANDLE_STATE);
    assert_eq!(
        guest.call("WinHttpQueryDataAvailable", &[request, COUNT]),
        0
    );
    assert_eq!(guest.error(), ERROR_INCORRECT_HANDLE_STATE);
    status(guest, request, 101);
}

fn close_handle(guest: &mut Guest, handle: u64) {
    assert_eq!(guest.call("WinHttpCloseHandle", &[handle]), 1);
}

fn expect_bytes(guest: &Guest, address: u64, expected: &[u8]) {
    let mut bytes = vec![0; expected.len()];
    guest.memory.read_bytes(address, &mut bytes).unwrap();
    assert_eq!(bytes, expected);
}

fn receive(guest: &mut Guest, websocket: u64, capacity: u64, kind: u64, expected: &[u8]) {
    guest.memory.write_bytes(DATA, &[0xcc; 16]).unwrap();
    guest.memory.write_u32(COUNT, u32::MAX).unwrap();
    guest.memory.write_u32(KIND, u32::MAX).unwrap();
    assert_eq!(
        guest.call(
            "WinHttpWebSocketReceive",
            &[websocket, DATA, capacity, COUNT, KIND]
        ),
        0
    );
    assert_eq!(guest.u32_at(COUNT), expected.len() as u32);
    assert_eq!(guest.u32_at(KIND) as u64, kind);
    expect_bytes(guest, DATA, expected);
    expect_bytes(guest, DATA + expected.len() as u64, &[0xcc]);
}

fn query_close(guest: &mut Guest, websocket: u64, code: u16, reason: &[u8]) {
    guest.memory.write_u32(STATUS, 0xffff_ffff).unwrap();
    guest.memory.write_bytes(DATA, &[0xcc; 16]).unwrap();
    assert_eq!(
        guest.call(
            "WinHttpWebSocketQueryCloseStatus",
            &[websocket, STATUS, DATA, 1, COUNT]
        ),
        ERROR_INSUFFICIENT_BUFFER
    );
    assert_eq!(guest.u32_at(COUNT), reason.len() as u32);
    let size_result = guest.call(
        "WinHttpWebSocketQueryCloseStatus",
        &[websocket, STATUS, 0, 0, COUNT],
    );
    // Microsoft specifies the required size for a null/zero buffer. Xenora
    // returns the same insufficient-buffer error as for a nonnull short buffer.
    assert_eq!(size_result, ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(guest.u32_at(COUNT), reason.len() as u32);
    assert_eq!(
        guest.call(
            "WinHttpWebSocketQueryCloseStatus",
            &[websocket, STATUS, DATA, 16, COUNT]
        ),
        0
    );
    assert_eq!(guest.u32_at(COUNT), reason.len() as u32);
    // The API writes a USHORT, not a DWORD.
    assert_eq!(guest.u32_at(STATUS) >> 16, 0xffff);
    assert_eq!(guest.u32_at(STATUS) as u16, code);
    expect_bytes(guest, DATA, reason);
    expect_bytes(guest, DATA + reason.len() as u64, &[0xcc]);
}

#[test]
fn guest_upgrades_exchanges_messages_and_shuts_down_send_channel() {
    assert_eq!(
        accept_value("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    let (port, peer) = serve(|mut socket, port| {
        let key = upgrade(
            &mut socket,
            port,
            true,
            b"\x81\x05a\0bcd\x82\x05\xff\0\x80\x01\x02",
        );
        expect_frame(&mut socket, 1, b"x\0y");
        expect_frame(&mut socket, 2, b"\xff\0\x80");
        socket
            .write_all(b"\x89\x02\0!\x81\x02ok\x82\x01\xfe")
            .unwrap();
        expect_frame(&mut socket, 0xa, b"\0!");
        expect_frame(&mut socket, 8, b"\x03\xe8done");
        // The binary frame is already queued when the client shuts down.
        socket.write_all(b"\x88\x05\x03\xe9bye").unwrap();
        let mut extra = [0];
        assert_eq!(socket.read(&mut extra).unwrap(), 0);
        key
    });
    let (mut guest, session, connection, request) = new_request(port);
    request_upgrade(&mut guest, request);
    let websocket = complete(&mut guest, request);
    assert_eq!(
        guest.call(
            "WinHttpWebSocketQueryCloseStatus",
            &[websocket, STATUS, DATA, 16, COUNT]
        ),
        ERROR_INVALID_OPERATION
    );
    assert_eq!(
        guest.call("WinHttpWebSocketSend", &[websocket, CLOSE_BUFFER, 0, 0]),
        ERROR_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("WinHttpWebSocketSend", &[websocket, UTF8_MESSAGE, 0, 1]),
        ERROR_INVALID_PARAMETER
    );

    guest.memory.write_bytes(DATA, b"x\0y").unwrap();
    assert_eq!(
        guest.call("WinHttpWebSocketSend", &[websocket, UTF8_MESSAGE, DATA, 3]),
        0
    );
    guest.memory.write_bytes(DATA, b"\xff\0\x80").unwrap();
    assert_eq!(
        guest.call(
            "WinHttpWebSocketSend",
            &[websocket, BINARY_MESSAGE, DATA, 3]
        ),
        0
    );
    receive(&mut guest, websocket, 2, UTF8_FRAGMENT, b"a\0");
    receive(&mut guest, websocket, 16, UTF8_MESSAGE, b"bcd");
    receive(&mut guest, websocket, 2, BINARY_FRAGMENT, b"\xff\0");
    receive(&mut guest, websocket, 16, BINARY_MESSAGE, b"\x80\x01\x02");
    receive(&mut guest, websocket, 16, UTF8_MESSAGE, b"ok");

    guest.memory.write_bytes(DATA, b"done").unwrap();
    assert_eq!(
        guest.call("WinHttpWebSocketShutdown", &[websocket, 1000, DATA, 4]),
        0
    );
    assert_eq!(
        guest.call("WinHttpWebSocketSend", &[websocket, BINARY_MESSAGE, 0, 0]),
        ERROR_INVALID_OPERATION
    );
    receive(&mut guest, websocket, 16, BINARY_MESSAGE, b"\xfe");
    receive(&mut guest, websocket, 16, CLOSE_BUFFER, b"");
    query_close(&mut guest, websocket, 1001, b"bye");
    assert_eq!(
        guest.call(
            "WinHttpWebSocketReceive",
            &[websocket, DATA, 16, COUNT, KIND]
        ),
        ERROR_INVALID_OPERATION
    );
    close_handle(&mut guest, websocket);
    assert_eq!(
        guest.call("WinHttpWebSocketSend", &[websocket, BINARY_MESSAGE, 0, 0]),
        ERROR_INVALID_HANDLE
    );
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);
    assert_eq!(guest.state.open_handle_count(), 0);
    let key = peer.join().unwrap();

    let (port, peer) = serve(|mut socket, port| {
        let key = upgrade(&mut socket, port, true, b"");
        expect_frame(&mut socket, 8, b"\x03\xe8");
        socket.write_all(b"\x88\x06\x03\xe8done").unwrap();
        key
    });
    let (mut guest, session, connection, request) = new_request(port);
    request_upgrade(&mut guest, request);
    let websocket = complete(&mut guest, request);
    assert_eq!(
        guest.call("WinHttpWebSocketClose", &[websocket, 1000, 0, 0]),
        0
    );
    query_close(&mut guest, websocket, 1000, b"done");
    assert_eq!(
        guest.call(
            "WinHttpWebSocketReceive",
            &[websocket, DATA, 16, COUNT, KIND]
        ),
        ERROR_INVALID_OPERATION
    );
    close_handle(&mut guest, websocket);
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);
    assert_ne!(key, peer.join().unwrap(), "fresh nonce per upgrade");
}

#[test]
fn invalid_upgrade_is_rejected_and_plain_http_still_reads_body() {
    let (port, peer) = serve(|mut socket, port| {
        upgrade(&mut socket, port, false, b"");
        let mut extra = [0];
        assert_eq!(socket.read(&mut extra).unwrap(), 0);
    });
    let (mut guest, session, connection, request) = new_request(port);
    assert_eq!(
        guest.call("WinHttpSetOption", &[request, OPTION_UPGRADE, 0, 0]),
        1
    );
    assert_eq!(
        guest.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
        1
    );
    // Invalid accept may be rejected while receiving the handshake, or when
    // completing it. Neither path may create a usable WebSocket handle.
    if guest.call("WinHttpReceiveResponse", &[request, 0]) != 0 {
        assert_eq!(
            guest.call("WinHttpWebSocketCompleteUpgrade", &[request, 0]),
            0
        );
    }
    assert_ne!(guest.error(), 0);
    // A failed handshake releases the TCP transport before handle disposal.
    peer.join().unwrap();
    close_handle(&mut guest, request);
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);

    let (port, peer) = serve(|mut socket, port| {
        let headers = request_headers(&mut socket, port);
        assert_eq!(headers["connection"], ["close"]);
        for name in ["upgrade", "sec-websocket-key", "sec-websocket-version"] {
            assert!(!headers.contains_key(name));
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\na\0bc")
            .unwrap();
    });
    let (mut guest, session, connection, request) = new_request(port);
    send_request(&mut guest, request);
    status(&mut guest, request, 200);
    assert_eq!(
        guest.call("WinHttpWebSocketCompleteUpgrade", &[request, 0]),
        0
    );
    assert_ne!(guest.error(), 0);
    assert_eq!(
        guest.call("WinHttpReadData", &[request, DATA, 16, COUNT]),
        1
    );
    assert_eq!(guest.u32_at(COUNT), 4);
    expect_bytes(&guest, DATA, b"a\0bc");
    close_handle(&mut guest, request);
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);
    peer.join().unwrap();
}

#[test]
fn marked_request_cannot_upgrade_non_switching_response() {
    let (port, peer) = serve(|mut socket, port| {
        let headers = request_headers(&mut socket, port);
        assert_eq!(headers["sec-websocket-version"], ["13"]);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let (mut guest, session, connection, request) = new_request(port);
    request_upgrade(&mut guest, request);
    status(&mut guest, request, 200);
    assert_eq!(
        guest.call("WinHttpWebSocketCompleteUpgrade", &[request, 0]),
        0
    );
    assert_ne!(guest.error(), 0);
    close_handle(&mut guest, request);
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);
    peer.join().unwrap();
}

#[test]
fn peer_empty_close_reports_no_status_without_sending_reserved_code() {
    let (received, received_by_peer) = mpsc::channel();
    let (checked, checked_by_guest) = mpsc::channel();
    let (port, peer) = serve(move |mut socket, port| {
        upgrade(&mut socket, port, true, b"\x88\x00");
        received_by_peer.recv_timeout(TIMEOUT).unwrap();
        // The guest has observed the peer's close and queried its status,
        // but has not yet called Close. No close reply is allowed yet.
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut byte = [0];
        let error = socket.read(&mut byte).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        checked.send(()).unwrap();
        expect_frame(&mut socket, 8, b"\x03\xe8done");
        let mut extra = [0];
        assert_eq!(socket.read(&mut extra).unwrap(), 0);
    });
    let (mut guest, session, connection, request) = new_request(port);
    request_upgrade(&mut guest, request);
    let websocket = complete(&mut guest, request);
    receive(&mut guest, websocket, 16, CLOSE_BUFFER, b"");
    guest.memory.write_u32(STATUS, u32::MAX).unwrap();
    guest.memory.write_u32(COUNT, u32::MAX).unwrap();
    assert_eq!(
        guest.call(
            "WinHttpWebSocketQueryCloseStatus",
            &[websocket, STATUS, 0, 0, COUNT]
        ),
        0
    );
    assert_eq!(guest.u32_at(STATUS), 0xffff_03ed);
    assert_eq!(guest.u32_at(COUNT), 0);
    received.send(()).unwrap();
    checked_by_guest.recv_timeout(TIMEOUT).unwrap();
    guest.memory.write_bytes(DATA, b"done").unwrap();
    assert_eq!(
        guest.call("WinHttpWebSocketClose", &[websocket, 1000, DATA, 4]),
        0
    );
    close_handle(&mut guest, websocket);
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);
    peer.join().unwrap();
}

#[test]
fn malformed_and_truncated_upgrade_response_releases_transport() {
    for response in [
        b"HTTP/1.1 101 Switching Protocols\r\ninvalid-header\r\n\r\n".as_slice(),
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: web".as_slice(),
    ] {
        let (port, peer) = serve(move |mut socket, port| {
            let headers = request_headers(&mut socket, port);
            assert_eq!(headers["sec-websocket-version"], ["13"]);
            socket.write_all(response).unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            let mut extra = [0];
            assert_eq!(socket.read(&mut extra).unwrap(), 0);
        });
        let (mut guest, session, connection, request) = new_request(port);
        assert_eq!(
            guest.call("WinHttpSetOption", &[request, OPTION_UPGRADE, 0, 0]),
            1
        );
        assert_eq!(
            guest.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(guest.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_ne!(guest.error(), 0);
        // Observe EOF with every guest handle still open.
        peer.join().unwrap();
        close_handle(&mut guest, request);
        close_handle(&mut guest, connection);
        close_handle(&mut guest, session);
    }
}

fn expect_event(guest: &Guest, handle: u64, context: u64, status: u32, information: u64) {
    assert_eq!(guest.u64_at(EVENT), handle);
    assert_eq!(guest.u64_at(EVENT + 8), context);
    assert_eq!(guest.u32_at(EVENT + 16), status);
    assert_eq!(guest.u64_at(EVENT + 24), information);
    assert_eq!(guest.u32_at(EVENT + 32), 8);
}

#[test]
fn websocket_inherits_request_local_callback_and_has_its_own_context() {
    let (port, peer) = serve(|mut socket, port| {
        upgrade(&mut socket, port, true, b"");
        let mut extra = [0];
        assert_eq!(socket.read(&mut extra).unwrap(), 0);
    });
    let (mut guest, session, connection, request) = new_request(port);
    request_upgrade(&mut guest, request);
    let request_context = 0x1234_5678_99ab_cdef;
    guest.memory.write_u64(DATA, request_context).unwrap();
    assert_eq!(guest.call("WinHttpSetOption", &[request, 78, DATA, 8]), 1);
    assert_eq!(
        guest.call(
            "WinHttpSetStatusCallback",
            &[request, support::routine(0), 0xc00, 0]
        ),
        0
    );
    let websocket = guest.call("WinHttpWebSocketCompleteUpgrade", &[request, 0x5773]);
    assert_ne!(websocket, 0);
    expect_event(&guest, request, request_context, 0x400, websocket);
    assert_consumed_request(&mut guest, request);
    close_handle(&mut guest, request);
    expect_event(&guest, request, request_context, 0x800, request);
    close_handle(&mut guest, websocket);
    expect_event(&guest, websocket, 0x5773, 0x800, websocket);
    close_handle(&mut guest, connection);
    close_handle(&mut guest, session);
    assert_eq!(guest.state.open_handle_count(), 0);
    peer.join().unwrap();
}
