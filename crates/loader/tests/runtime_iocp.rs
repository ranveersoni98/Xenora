// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime tests for manual I/O completion ports.

mod support;

use support::{Guest, SCRATCH};

const IMPORTS: &[(&str, &str)] = &[
    ("kernel32.dll", "CreateIoCompletionPort"),
    ("kernel32.dll", "PostQueuedCompletionStatus"),
    ("kernel32.dll", "GetQueuedCompletionStatus"),
    ("kernel32.dll", "GetQueuedCompletionStatusEx"),
    ("kernel32.dll", "CloseHandle"),
    ("kernel32.dll", "GetLastError"),
];

fn guest() -> Guest {
    Guest::new(IMPORTS, &[])
}

#[test]
fn manual_completion_packets_dequeue_in_fifo_order() {
    let mut guest = guest();
    let port = guest.call("CreateIoCompletionPort", &[u64::MAX, 0, 0x5150, 0]);
    assert_ne!(port, 0);
    assert_ne!(port, u64::MAX);

    assert_eq!(
        guest.call("PostQueuedCompletionStatus", &[port, 4, 0x11, 0x21]),
        1
    );
    assert_eq!(
        guest.call("PostQueuedCompletionStatus", &[port, 8, 0x12, 0x22]),
        1
    );

    for (bytes, key, overlapped) in [(4, 0x11, 0x21), (8, 0x12, 0x22)] {
        let out = SCRATCH + 0x80;
        assert_eq!(
            guest.call(
                "GetQueuedCompletionStatus",
                &[port, out, out + 8, out + 16, 0]
            ),
            1
        );
        assert_eq!(guest.u32_at(out), bytes);
        assert_eq!(guest.u64_at(out + 8), key);
        assert_eq!(guest.u64_at(out + 16), overlapped);
    }
    assert_eq!(guest.call("CloseHandle", &[port]), 1);
}

#[test]
fn manual_completion_packets_dequeue_as_a_fifo_batch() {
    let mut guest = guest();
    let port = guest.call("CreateIoCompletionPort", &[u64::MAX, 0, 0, 0]);
    assert_ne!(port, 0);
    for (bytes, key, overlapped) in [(4, 0x11, 0x21), (8, 0x12, 0x22), (12, 0x13, 0x23)] {
        assert_eq!(
            guest.call(
                "PostQueuedCompletionStatus",
                &[port, bytes, key, overlapped]
            ),
            1
        );
    }

    let entries = SCRATCH + 0x100;
    let removed = SCRATCH;
    assert_eq!(
        guest.call(
            "GetQueuedCompletionStatusEx",
            &[port, entries, 2, removed, 0, 0]
        ),
        1
    );
    assert_eq!(guest.u32_at(removed), 2);
    for (index, (bytes, key, overlapped)) in [(4, 0x11, 0x21), (8, 0x12, 0x22)].iter().enumerate() {
        let at = entries + index as u64 * 32;
        assert_eq!(guest.u64_at(at), *key);
        assert_eq!(guest.u64_at(at + 8), *overlapped);
        assert_eq!(guest.u32_at(at + 24), *bytes);
        assert_eq!(guest.u64_at(at + 16), 0);
    }

    assert_eq!(
        guest.call(
            "GetQueuedCompletionStatusEx",
            &[port, entries, 4, removed, 0, 0]
        ),
        1
    );
    assert_eq!(guest.u32_at(removed), 1);
    assert_eq!(guest.u64_at(entries), 0x13);
    assert_eq!(guest.u64_at(entries + 8), 0x23);
    assert_eq!(guest.u32_at(entries + 24), 12);
    assert_eq!(guest.call("CloseHandle", &[port]), 1);
}

#[test]
fn empty_port_timeout_writes_null_overlapped_and_reports_wait_timeout() {
    let mut guest = guest();
    let port = guest.call("CreateIoCompletionPort", &[u64::MAX, 0, 0, 0]);
    let out = SCRATCH + 0x100;
    for (at, value) in [(out, 0xAAAAu64), (out + 8, 0xBBBB), (out + 16, 0xCCCC)] {
        guest.memory.write_u64(at, value).unwrap();
    }

    assert_eq!(
        guest.call(
            "GetQueuedCompletionStatus",
            &[port, out, out + 8, out + 16, 0]
        ),
        0
    );
    assert_eq!(guest.error(), 258);
    assert_eq!(guest.u64_at(out) & 0xFFFF_FFFF, 0xAAAA);
    assert_eq!(guest.u64_at(out + 8), 0xBBBB);
    assert_eq!(guest.u64_at(out + 16), 0);
}

#[test]
fn association_and_bad_retrieval_outputs_are_explicit_errors() {
    let mut guest = guest();
    assert_eq!(guest.call("CreateIoCompletionPort", &[0xDEAD, 0, 0, 0]), 0);
    assert_eq!(guest.error(), 6);

    let port = guest.call("CreateIoCompletionPort", &[u64::MAX, 0, 0, 0]);
    assert_ne!(port, 0);
    assert_eq!(
        guest.call("PostQueuedCompletionStatus", &[port, 1, 2, 3]),
        1
    );
    assert_eq!(
        guest.call(
            "GetQueuedCompletionStatus",
            &[port, 0, SCRATCH, SCRATCH + 8, 0]
        ),
        0
    );
    assert_eq!(guest.error(), 998);

    // The packet was not consumed by the failed retrieval.
    assert_eq!(
        guest.call(
            "GetQueuedCompletionStatus",
            &[port, SCRATCH, SCRATCH + 8, SCRATCH + 16, 0]
        ),
        1
    );
    assert_eq!(guest.u32_at(SCRATCH), 1);
    assert_eq!(guest.u64_at(SCRATCH + 8), 2);
    assert_eq!(guest.u64_at(SCRATCH + 16), 3);
}
