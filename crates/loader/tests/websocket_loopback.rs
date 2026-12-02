// SPDX-License-Identifier: GPL-3.0-or-later

//! Original loopback vectors derived from RFC 6455 sections 4.1, 5.1–5.7,
//! 7.1, 7.4, 8.1 and 10.4 (https://www.rfc-editor.org/rfc/rfc6455).
//! WinHTTP distinguishes sent/received data types and closing operations:
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketsend
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketreceive
//! https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketclose
//! Fragmentation rejection and the 1 MiB cap are Xenora's bounded subset.

#[path = "../src/services/winhttp/websocket.rs"]
mod websocket;

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::time::Duration;
use websocket::{Error, Message, WebSocket};

const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
const HEADERS: &[(&str, &str)] = &[
    ("uPgRaDe", "WebSocket"),
    ("Connection", "keep-alive, UpGrAdE"),
    ("Sec-WebSocket-Accept", ACCEPT),
];
const TIMEOUT: Duration = Duration::from_secs(2);

fn pair() -> (BufReader<TcpStream>, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = TcpStream::connect_timeout(&listener.local_addr().unwrap(), TIMEOUT).unwrap();
    let (server, _) = listener.accept().unwrap();
    for stream in [&client, &server] {
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    }
    (BufReader::new(client), server)
}

fn upgraded() -> (WebSocket, TcpStream) {
    let (reader, server) = pair();
    let socket = WebSocket::from_upgrade(reader, 101, HEADERS, KEY, TIMEOUT).unwrap();
    (socket, server)
}

// The fixture parses the client's wire bytes independently. The random mask
// is deliberately not fixed or compared across frames (collisions are legal).
fn assert_client_frame(server: &mut TcpStream, first_byte: u8, expected: &[u8]) {
    let mut prefix = [0; 2];
    server.read_exact(&mut prefix).unwrap();
    assert_eq!(prefix[0], first_byte);
    assert_eq!(prefix[1] & 0x80, 0x80, "client frames must be masked");
    match expected.len() {
        0..=125 => assert_eq!(prefix[1] & 0x7f, expected.len() as u8),
        126..=65535 => {
            assert_eq!(prefix[1] & 0x7f, 126);
            let mut length = [0; 2];
            server.read_exact(&mut length).unwrap();
            assert_eq!(u16::from_be_bytes(length) as usize, expected.len());
        }
        _ => {
            assert_eq!(prefix[1] & 0x7f, 127);
            let mut length = [0; 8];
            server.read_exact(&mut length).unwrap();
            assert_eq!(u64::from_be_bytes(length), expected.len() as u64);
        }
    }
    let mut key = [0; 4];
    server.read_exact(&mut key).unwrap();
    let mut payload = vec![0; expected.len()];
    server.read_exact(&mut payload).unwrap();
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= key[index % 4];
    }
    assert_eq!(payload, expected);
}

fn assert_server_eof(server: &mut TcpStream) {
    let mut extra = [0; 1];
    assert_eq!(
        server.read(&mut extra).unwrap(),
        0,
        "unexpected extra frame"
    );
}

#[test]
fn upgrade_retains_buffered_frame_and_checks_rfc_sample_accept() {
    let (mut reader, mut server) = pair();
    let response = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n\x81\x05Hello";
    server.write_all(response).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 101 Switching Protocols\r\n");
    let mut fields = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.trim_end().split_once(':').unwrap();
        fields.push((name.to_owned(), value.trim().to_owned()));
    }
    // Make the transport handoff specifically exercise an unread buffered byte,
    // regardless of how the operating system divides the TCP write into reads.
    assert_eq!(reader.fill_buf().unwrap()[0], 0x81);
    let headers: Vec<_> = fields
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    let mut socket = WebSocket::from_upgrade(reader, 101, &headers, KEY, TIMEOUT).unwrap();
    assert_eq!(socket.receive().unwrap(), Message::Text("Hello".into()));
}

#[test]
fn rejects_invalid_or_unnegotiated_upgrades() {
    let bad_accept = [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", "wrong"),
    ];
    let bad_upgrade = [
        ("Upgrade", "http"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
    ];
    let bad_connection = [
        ("Upgrade", "websocket"),
        ("Connection", "notupgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
    ];
    let extension = [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
        ("Sec-WebSocket-Extensions", "example"),
    ];
    let protocol = [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
        ("Sec-WebSocket-Protocol", "example"),
    ];
    let upgrade_list = [
        ("Upgrade", "h2c, websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
    ];
    let duplicate_upgrade = [
        ("Upgrade", "websocket"),
        ("upgrade", "h2c"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
    ];
    let duplicate_accept = [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", ACCEPT),
        ("sec-websocket-accept", ACCEPT),
    ];
    for (status, headers) in [
        (200, HEADERS),
        (101, &HEADERS[..2]),
        (101, &bad_accept[..]),
        (101, &bad_upgrade[..]),
        (101, &bad_connection[..]),
        (101, &extension[..]),
        (101, &protocol[..]),
        (101, &upgrade_list[..]),
        (101, &duplicate_upgrade[..]),
        (101, &duplicate_accept[..]),
    ] {
        let (reader, _server) = pair();
        assert!(WebSocket::from_upgrade(reader, status, headers, KEY, TIMEOUT).is_err());
    }
}

#[test]
fn upgrade_rejects_headers_above_bounded_count_and_byte_budget() {
    let mut many_fields = HEADERS.to_vec();
    many_fields.resize(257, ("X-Example", "value"));
    let (reader, _server) = pair();
    assert!(WebSocket::from_upgrade(reader, 101, &many_fields, KEY, TIMEOUT).is_err());

    let large_value = "x".repeat(64 * 1024);
    let mut large_fields = HEADERS.to_vec();
    large_fields.push(("X-Example", &large_value));
    let (reader, _server) = pair();
    assert!(WebSocket::from_upgrade(reader, 101, &large_fields, KEY, TIMEOUT).is_err());
}

#[test]
fn exchanges_text_binary_and_ping_pong_with_exact_payloads() {
    let (mut socket, mut server) = upgraded();
    socket.send_text("clé 🐈").unwrap();
    assert_client_frame(&mut server, 0x81, "clé 🐈".as_bytes());
    socket.send_binary(&[0, 0xff, 0x80, 0]).unwrap();
    assert_client_frame(&mut server, 0x82, &[0, 0xff, 0x80, 0]);
    socket.send_binary(&[]).unwrap();
    assert_client_frame(&mut server, 0x82, &[]);

    // Ping payload is opaque binary, whereas the next message is UTF-8 text.
    server
        .write_all(b"\x8a\x01?\x89\x03\x00\xff!\x81\x03cat")
        .unwrap();
    assert_eq!(socket.receive().unwrap(), Message::Text("cat".into()));
    assert_client_frame(&mut server, 0x8a, &[0, 0xff, b'!']);
    server.write_all(b"\x82\x04\xff\x00\x80\x00").unwrap();
    assert_eq!(
        socket.receive().unwrap(),
        Message::Binary(vec![0xff, 0, 0x80, 0])
    );
}

#[test]
fn exchanges_canonical_extended_lengths() {
    let (mut socket, mut server) = upgraded();
    for size in [125usize, 126, 65535, 65536] {
        let payload = vec![0x5a; size];
        socket.send_binary(&payload).unwrap();
        assert_client_frame(&mut server, 0x82, &payload);
    }
    let mut frame = vec![0x82, 126, 0, 126];
    frame.extend_from_slice(&[0x37; 126]);
    server.write_all(&frame).unwrap();
    assert_eq!(socket.receive().unwrap(), Message::Binary(vec![0x37; 126]));
    let mut frame = vec![0x82, 127, 0, 0, 0, 0, 0, 1, 0, 0];
    frame.resize(10 + 65536, 0x4a);
    server.write_all(&frame).unwrap();
    assert_eq!(
        socket.receive().unwrap(),
        Message::Binary(vec![0x4a; 65536])
    );
}

#[test]
fn client_initiates_close_without_second_close_after_peer_reply() {
    let (mut socket, mut server) = upgraded();
    socket.send_close(Some(1000), "done").unwrap();
    assert_client_frame(&mut server, 0x88, b"\x03\xe8done");
    assert!(matches!(socket.send_text("late"), Err(Error::Closed)));
    server.write_all(b"\x88\x05\x03\xe8bye").unwrap();
    assert_eq!(
        socket.receive().unwrap(),
        Message::Close {
            code: Some(1000),
            reason: "bye".into()
        }
    );
    assert!(matches!(socket.receive(), Err(Error::Closed)));
    assert_server_eof(&mut server);
}

#[test]
fn client_replies_once_to_peer_close() {
    let (mut socket, mut server) = upgraded();
    server.write_all(b"\x88\x00").unwrap();
    assert_eq!(
        socket.receive().unwrap(),
        Message::Close {
            code: None,
            reason: String::new()
        }
    );
    assert_client_frame(&mut server, 0x88, &[]);
    assert!(matches!(socket.send_binary(&[1]), Err(Error::Closed)));
    assert!(matches!(socket.receive(), Err(Error::Closed)));
    assert_server_eof(&mut server);
}

#[test]
fn invalid_frames_fail_explicitly_and_terminate_receive() {
    type FrameCase = (&'static str, &'static [u8], fn(&Error) -> bool, u16);
    let cases: &[FrameCase] = &[
        (
            "masked server frame",
            b"\x81\x81\x01\x02\x03\x04x",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "unnegotiated RSV1",
            b"\xc1\x00",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "reserved opcode",
            b"\x83\x00",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "nonminimal 16-bit length",
            b"\x82\x7e\x00\x01x",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "nonminimal 64-bit length",
            b"\x82\x7f\x00\x00\x00\x00\x00\x00\x00\x01x",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "sign bit in length",
            b"\x82\x7f\x80\x00\x00\x00\x00\x00\x00\x00",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "declared length above cap",
            b"\x82\x7f\x00\x00\x00\x00\x00\x10\x00\x01",
            |e| matches!(e, Error::MessageTooLarge),
            1009,
        ),
        (
            "invalid UTF-8",
            b"\x81\x02\xc0\x80",
            |e| matches!(e, Error::InvalidUtf8),
            1007,
        ),
        (
            "fragmentation outside subset",
            b"\x01\x01x",
            |e| matches!(e, Error::Unsupported),
            1003,
        ),
        (
            "orphan continuation",
            b"\x80\x00",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "fragmented ping",
            b"\x09\x00",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "oversized control",
            b"\x89\x7e\x00\x7e",
            |e| matches!(e, Error::Protocol),
            1002,
        ),
        (
            "one-byte close payload",
            b"\x88\x01x",
            |e| matches!(e, Error::Protocol | Error::InvalidClose),
            1002,
        ),
        (
            "reserved close code 1005",
            b"\x88\x02\x03\xed",
            |e| matches!(e, Error::Protocol | Error::InvalidClose),
            1002,
        ),
        (
            "invalid close reason UTF-8",
            b"\x88\x04\x03\xe8\xc0\x80",
            |e| matches!(e, Error::InvalidUtf8),
            1007,
        ),
    ];
    for (description, bytes, expected, close_code) in cases {
        let (mut socket, mut server) = upgraded();
        server.write_all(bytes).unwrap();
        // Keep the server connected: a declared oversized frame must fail by
        // validation, not by attempting to read its absent payload to EOF.
        let error = socket.receive().unwrap_err();
        assert!(expected(&error), "{description}: {error:?}");
        assert_client_frame(&mut server, 0x88, &close_code.to_be_bytes());
        assert!(
            matches!(socket.receive(), Err(Error::Closed)),
            "{description}"
        );
        assert_server_eof(&mut server);
    }
}

#[test]
fn incomplete_frame_times_out_and_cannot_be_resumed() {
    for bytes in [b"\x81".as_slice(), b"\x81\x03a".as_slice()] {
        let (reader, mut server) = pair();
        let mut socket =
            WebSocket::from_upgrade(reader, 101, HEADERS, KEY, Duration::from_millis(100)).unwrap();
        server.write_all(bytes).unwrap();
        assert!(matches!(socket.receive(), Err(Error::Timeout)));
        assert!(matches!(socket.receive(), Err(Error::Closed)));
        assert!(matches!(socket.send_text("late"), Err(Error::Closed)));
        assert_server_eof(&mut server);
    }
}

#[test]
fn repeated_ping_frames_do_not_extend_receive_deadline() {
    let (reader, mut server) = pair();
    let mut socket =
        WebSocket::from_upgrade(reader, 101, HEADERS, KEY, Duration::from_millis(250)).unwrap();
    server.write_all(b"\x89\x00").unwrap();
    let peer = std::thread::spawn(move || {
        // Every interval is shorter than the operation deadline, but the full
        // sequence lasts longer. Resetting the deadline after each Ping would
        // eventually see EOF instead of Timeout from the receive operation.
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(20));
            if server.write_all(b"\x89\x00").is_err() {
                return;
            }
        }
        let _ = server.shutdown(Shutdown::Write);
    });
    let result = socket.receive();
    peer.join().unwrap();
    assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
    assert!(matches!(socket.receive(), Err(Error::Closed)));
    assert!(matches!(socket.send_text("late"), Err(Error::Closed)));
}

#[test]
fn truncated_frame_reports_eof_and_cannot_be_resumed() {
    for bytes in [b"\x81".as_slice(), b"\x81\x03a".as_slice()] {
        let (mut socket, mut server) = upgraded();
        server.write_all(bytes).unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        assert!(
            matches!(socket.receive(), Err(Error::Io(error)) if error.kind() == ErrorKind::UnexpectedEof)
        );
        assert!(matches!(socket.receive(), Err(Error::Closed)));
        assert!(matches!(socket.send_text("late"), Err(Error::Closed)));
        assert_server_eof(&mut server);
    }
}

#[test]
fn rejects_invalid_outbound_payloads_without_emitting_frames() {
    let (mut socket, mut server) = upgraded();
    assert!(matches!(
        socket.send_close(Some(1005), ""),
        Err(Error::InvalidClose)
    ));
    assert!(matches!(
        socket.send_close(None, "reason"),
        Err(Error::InvalidClose)
    ));
    assert!(matches!(
        socket.send_close(Some(1000), &"x".repeat(124)),
        Err(Error::InvalidClose)
    ));
    assert!(matches!(
        socket.send_binary(&vec![0; 1024 * 1024 + 1]),
        Err(Error::MessageTooLarge)
    ));
    socket.send_text("still open").unwrap();
    assert_client_frame(&mut server, 0x81, b"still open");
    socket.send_close(None, "").unwrap();
    assert_client_frame(&mut server, 0x88, &[]);
}
