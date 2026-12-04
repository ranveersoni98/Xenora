// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use xenora_loader::com_rpc::{RpcError, RpcServer, RpcSessionId, RpcTransportConfig, local_pair};

fn config(workers: usize, pending: usize) -> RpcTransportConfig {
    RpcTransportConfig {
        max_payload: 256,
        max_pending_requests: pending,
        worker_threads: workers,
        default_timeout: Duration::from_secs(2),
    }
}

fn wait_for(flag: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !flag.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for transport state"
        );
        thread::yield_now();
    }
}

#[test]
fn transport_configuration_bounds_are_enforced() {
    let cases: [fn(&mut RpcTransportConfig); 5] = [
        |config| config.max_payload = 0,
        |config| config.max_payload = usize::MAX,
        |config| config.max_pending_requests = 0,
        |config| config.worker_threads = 0,
        |config| config.default_timeout = Duration::ZERO,
    ];
    for configure in cases {
        let mut invalid = config(1, 1);
        configure(&mut invalid);
        assert!(matches!(
            local_pair(invalid, |payload, _| Ok(payload)),
            Err(RpcError::InvalidConfig(_))
        ));
    }
}

#[test]
fn echo_round_trip_and_oversized_local_rejection() {
    let (client, server) = local_pair(config(2, 4), |payload, context| {
        assert!(!context.is_cancelled());
        Ok(payload)
    })
    .unwrap();
    assert_eq!(client.session(), server.session());
    assert_eq!(client.call(b"echo").unwrap(), b"echo");
    assert_eq!(client.call(&[0u8; 257]), Err(RpcError::InvalidPayload));
    client.close();
    server.shutdown();
}

#[test]
fn concurrent_requests_are_multiplexed_by_call_identifier() {
    let barrier = Arc::new(Barrier::new(4));
    let handler_barrier = Arc::clone(&barrier);
    let (client, server) = local_pair(config(4, 16), move |payload, _| {
        handler_barrier.wait();
        let mut response = b"reply:".to_vec();
        response.extend_from_slice(&payload);
        Ok(response)
    })
    .unwrap();
    let client = Arc::new(client);
    let mut threads = Vec::new();
    for index in 0..16u8 {
        let client = Arc::clone(&client);
        threads.push(thread::spawn(move || client.call(&[index]).unwrap()));
    }
    for (index, thread) in threads.into_iter().enumerate() {
        assert_eq!(
            thread.join().unwrap(),
            [b"reply:".as_slice(), &[index as u8]].concat()
        );
    }
    client.close();
    server.shutdown();
}

#[test]
fn timeout_sends_cooperative_cancellation() {
    let entered = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let handler_entered = Arc::clone(&entered);
    let handler_cancelled = Arc::clone(&cancelled);
    let (client, server) = local_pair(config(1, 2), move |_, context| {
        handler_entered.store(true, Ordering::SeqCst);
        for _ in 0..200 {
            if context.is_cancelled() {
                handler_cancelled.store(true, Ordering::SeqCst);
                return Err(b"late cancellation".to_vec());
            }
            thread::sleep(Duration::from_millis(5));
        }
        Ok(Vec::new())
    })
    .unwrap();

    assert_eq!(
        client.call_with_timeout(b"wait", Duration::from_millis(25)),
        Err(RpcError::Timeout)
    );
    wait_for(&entered);
    wait_for(&cancelled);
    client.close();
    server.shutdown();
}

#[test]
fn server_pending_bound_rejects_immediately_with_server_busy() {
    let entered = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let handler_entered = Arc::clone(&entered);
    let handler_gate = Arc::clone(&gate);
    let (client, server) = local_pair(config(1, 1), move |payload, context| {
        assert!(!context.is_cancelled());
        handler_entered.store(true, Ordering::SeqCst);
        let (lock, ready) = &*handler_gate;
        let mut open = lock.lock().unwrap();
        while !*open {
            open = ready.wait(open).unwrap();
        }
        Ok(payload)
    })
    .unwrap();
    let client = Arc::new(client);
    let first_client = Arc::clone(&client);
    let first = thread::spawn(move || first_client.call(b"first"));
    wait_for(&entered);

    assert_eq!(client.call(b"busy"), Err(RpcError::ServerBusy));
    let (lock, ready) = &*gate;
    *lock.lock().unwrap() = true;
    ready.notify_all();
    assert_eq!(first.join().unwrap().unwrap(), b"first");
    client.close();
    server.shutdown();
}

#[test]
fn server_shutdown_cancels_active_calls_and_disconnects_future_calls() {
    let entered = Arc::new(AtomicBool::new(false));
    let handler_entered = Arc::clone(&entered);
    let (client, server) = local_pair(config(1, 2), move |payload, context| {
        handler_entered.store(true, Ordering::SeqCst);
        while !context.is_cancelled() {
            thread::sleep(Duration::from_millis(2));
        }
        Err(payload)
    })
    .unwrap();
    let client = Arc::new(client);
    let active_client = Arc::clone(&client);
    let active = thread::spawn(move || active_client.call(b"active"));
    wait_for(&entered);

    server.shutdown();
    assert_eq!(active.join().unwrap(), Err(RpcError::Cancelled));
    let after = client.call(b"after shutdown");
    assert!(
        matches!(
            after,
            Err(RpcError::Disconnected) | Err(RpcError::Shutdown) | Err(RpcError::Closed)
        ),
        "unexpected post-shutdown result: {after:?}"
    );
    client.close();
}

fn write_raw_header(
    stream: &mut UnixStream,
    version: u16,
    kind: u8,
    session: [u8; 16],
    call_id: u64,
    payload_len: u32,
) {
    let mut header = Vec::new();
    header.extend_from_slice(b"XRPC");
    header.extend_from_slice(&version.to_le_bytes());
    header.push(kind);
    header.push(0);
    header.extend_from_slice(&call_id.to_le_bytes());
    header.extend_from_slice(&session);
    header.extend_from_slice(&payload_len.to_le_bytes());
    stream.write_all(&header).unwrap();
}

fn read_raw_frame(stream: &mut UnixStream) -> (u8, u64, Vec<u8>) {
    let mut header = [0u8; 36];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header[..4], b"XRPC");
    assert_eq!(u16::from_le_bytes([header[4], header[5]]), 1);
    let len = u32::from_le_bytes(header[32..36].try_into().unwrap()) as usize;
    assert!(len <= 1024);
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    (
        header[6],
        u64::from_le_bytes(header[8..16].try_into().unwrap()),
        payload,
    )
}

fn protocol_rejection(version: u16, session_delta: u8, payload_len: u32) -> (u64, Vec<u8>) {
    let session = RpcSessionId::from_bytes([0x41; 16]);
    let (mut raw, server_stream) = UnixStream::pair().unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let server = RpcServer::from_stream(server_stream, session, config(1, 2), |payload, _| {
        Ok(payload)
    })
    .unwrap();
    let mut wrong_session = session.bytes();
    wrong_session[0] ^= session_delta;
    write_raw_header(&mut raw, version, 1, wrong_session, 77, payload_len);
    let result = read_raw_frame(&mut raw);
    drop(raw);
    server.shutdown();
    (result.1, result.2)
}

#[test]
fn malformed_version_wrong_session_and_oversized_frames_are_rejected() {
    for (version, session_delta, len) in [(99, 0, 0), (1, 1, 0), (1, 0, 257)] {
        let (call_id, payload) = protocol_rejection(version, session_delta, len);
        assert_eq!(payload.first(), Some(&5), "transport protocol error class");
        if len == 257 {
            assert_eq!(call_id, 77);
            assert!(String::from_utf8_lossy(&payload[1..]).contains("oversized"));
        }
    }
}

#[test]
fn duplicate_call_identifiers_are_protocol_violations() {
    let session = RpcSessionId::from_bytes([0x51; 16]);
    let (mut raw, server_stream) = UnixStream::pair().unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let server = RpcServer::from_stream(server_stream, session, config(1, 2), move |_, context| {
        while !context.is_cancelled() {
            thread::sleep(Duration::from_millis(1));
        }
        Err(Vec::new())
    })
    .unwrap();
    write_raw_header(&mut raw, 1, 1, session.bytes(), 51, 0);
    write_raw_header(&mut raw, 1, 1, session.bytes(), 51, 0);
    let (kind, call_id, payload) = read_raw_frame(&mut raw);
    assert_eq!(kind, 5);
    assert_eq!(call_id, 51);
    assert_eq!(payload.first(), Some(&5));
    assert!(String::from_utf8_lossy(&payload[1..]).contains("duplicate"));
    drop(raw);
    server.shutdown();
}

#[test]
fn oversized_handler_responses_do_not_escape_the_payload_bound() {
    let (client, server) = local_pair(config(1, 2), |_, _| Ok(vec![0; 257])).unwrap();
    let result = client.call(b"small request");
    assert!(
        matches!(result, Err(RpcError::Protocol(ref message)) if message.contains("oversized response")),
        "unexpected result: {result:?}"
    );
    client.close();
    server.shutdown();
}
