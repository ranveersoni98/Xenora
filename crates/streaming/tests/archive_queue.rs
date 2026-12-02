// SPDX-License-Identifier: GPL-3.0-or-later

//! Original file-backed archive requests and deterministic completion witnesses.
//! The expected bytes and scheduling order are derived from the authored
//! file contents, independently of the archive decoder and queue implementation.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use xenora_streaming::DecodeError;
use xenora_streaming::asset_file::{AssetFile, AssetReadError};
use xenora_streaming::queue::{
    ArchiveQueueFactory, ArchiveRequest, Completion, MAX_PENDING_ENCODED_BYTES, MAX_QUEUE_CAPACITY,
    MAX_QUEUES, Priority, QueueError, RequestError,
};
use xenora_streaming::signal::{EventMode, StreamEvent, StreamFence};

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
const SPARSE_OFFSET: u64 = (4u64 << 30) + 257;

struct TempAsset {
    path: PathBuf,
}

impl TempAsset {
    fn create() -> (Self, File) {
        for _ in 0..32 {
            let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("xenora-archive-queue-{}-{id}", std::process::id()));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return (Self { path }, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create asset fixture: {error}"),
            }
        }
        panic!("could not create unique asset fixture")
    }

    fn at_offset(offset: u64, bytes: &[u8]) -> (Self, Arc<AssetFile>) {
        let (asset, mut file) = Self::create();
        file.seek(SeekFrom::Start(offset)).expect("fixture seek");
        file.write_all(bytes).expect("fixture write");
        file.flush().expect("fixture flush");
        let read_only = File::open(&asset.path).expect("open asset read-only");
        let handle = Arc::new(AssetFile::from_file(read_only).expect("open asset file"));
        assert_eq!(handle.len(), offset + bytes.len() as u64);
        (asset, handle)
    }
}

impl Drop for TempAsset {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn header(count: u32) -> Vec<u8> {
    let mut bytes = b"XSTRM01\0".to_vec();
    bytes.extend_from_slice(&count.to_le_bytes());
    bytes
}

fn append_chunk(bytes: &mut Vec<u8>, codec: u8, decoded: usize, encoded: &[u8]) {
    bytes.extend_from_slice(&[codec, 0, 0, 0]);
    bytes.extend_from_slice(&(decoded as u32).to_le_bytes());
    bytes.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    bytes.extend_from_slice(encoded);
}

/// Original RFC 1951 final stored block with an independently derived LEN and NLEN.
fn deflate_stored(payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).expect("fixture fits one stored block");
    let mut block = vec![1];
    block.extend_from_slice(&len.to_le_bytes());
    block.extend_from_slice(&(!len).to_le_bytes());
    block.extend_from_slice(payload);
    block
}

/// RFC 1950 wrapper with no preset dictionary and the authored Adler-32.
fn wrap_zlib(payload: &[u8]) -> Vec<u8> {
    let mut wrapped = vec![0x78, 0x01];
    wrapped.extend_from_slice(&deflate_stored(payload));
    let mut sum1 = 1u32;
    let mut sum2 = 0u32;
    for &byte in payload {
        sum1 = (sum1 + u32::from(byte)) % 65521;
        sum2 = (sum2 + sum1) % 65521;
    }
    wrapped.extend_from_slice(&((sum2 << 16) | sum1).to_be_bytes());
    wrapped
}

fn mixed_archive() -> (Vec<u8>, Vec<u8>) {
    let mut archive = header(4);
    let stored = b"file\0";
    let wrapped = b"wrapped\xff";
    let raw = b"raw!";
    // Three literals and an eight-byte match at distance three, then five
    // literal-only bytes. The overlap expands abc to abcabcabcab.
    let lz4 = b"\x34abc\x03\x00\x50ABCDE";
    append_chunk(&mut archive, 0, stored.len(), stored);
    append_chunk(&mut archive, 1, wrapped.len(), &wrap_zlib(wrapped));
    append_chunk(&mut archive, 2, raw.len(), &deflate_stored(raw));
    append_chunk(&mut archive, 3, 16, lz4);
    let expected = b"file\0wrapped\xffraw!abcabcabcabABCDE".to_vec();
    (archive, expected)
}

fn request(file: &Arc<AssetFile>, offset: u64, length: usize, tag: u64) -> ArchiveRequest {
    ArchiveRequest {
        file: Arc::clone(file),
        offset,
        encoded_len: length,
        tag,
    }
}

#[test]
fn explicit_submission_priority_fifo_and_signal_order_at_sparse_file_offset() {
    let (archive, expected) = mixed_archive();
    let (_asset, file) = TempAsset::at_offset(SPARSE_OFFSET, &archive);
    assert!(file.len() > u64::from(u32::MAX));

    let mut factory = ArchiveQueueFactory::new();
    let low = factory.create_queue(Priority::Low, 4).expect("low queue");
    let first_normal = factory
        .create_queue(Priority::Normal, 4)
        .expect("first normal queue");
    let second_normal = factory
        .create_queue(Priority::Normal, 4)
        .expect("second normal queue");
    let high = factory.create_queue(Priority::High, 4).expect("high queue");
    let realtime = factory
        .create_queue(Priority::Realtime, 4)
        .expect("realtime queue");

    let fence = Arc::new(StreamFence::new(2));
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));

    for (queue, tag) in [
        (low, 10),
        (first_normal, 20),
        (second_normal, 30),
        (high, 40),
        (realtime, 50),
    ] {
        factory
            .enqueue_request(queue, request(&file, SPARSE_OFFSET, archive.len(), tag))
            .expect("stage request");
    }
    factory
        .enqueue_signal(high, Arc::clone(&fence), 9)
        .expect("stage fence");
    factory
        .enqueue_set_event(high, Arc::clone(&event))
        .expect("stage event");
    let info = factory.query_queue(high).expect("query staged queue");
    assert_eq!(info.capacity, 4);
    assert_eq!(info.priority, Priority::High);
    assert_eq!(info.staged, 3);
    assert_eq!(info.submitted, 0);
    assert_eq!(factory.pending_encoded_bytes(), archive.len() * 5);
    assert!(factory.next_ready_queue().is_none());
    assert!(factory.process_next_cpu().is_none());
    assert_eq!(fence.value(), 2);
    assert!(!event.is_set());

    // The second normal queue was created later but submitted first.
    assert_eq!(factory.submit(low).expect("submit low"), 1);
    assert_eq!(
        factory.submit(second_normal).expect("submit second normal"),
        1
    );
    assert_eq!(
        factory.submit(first_normal).expect("submit first normal"),
        1
    );
    factory
        .enqueue_request(
            second_normal,
            request(&file, SPARSE_OFFSET, archive.len(), 31),
        )
        .expect("stage a later equal-priority operation");
    assert_eq!(factory.submit(second_normal).expect("second batch"), 1);
    assert_eq!(factory.submit(high).expect("submit high"), 3);
    assert_eq!(factory.submit(realtime).expect("submit realtime"), 1);
    assert_eq!(factory.submit(high).expect("empty submission"), 0);
    factory
        .enqueue_request(high, request(&file, SPARSE_OFFSET, archive.len(), 41))
        .expect("stage after submit");
    let info = factory.query_queue(high).expect("query high queue");
    assert_eq!((info.staged, info.submitted), (1, 3));

    assert_eq!(factory.next_ready_queue(), Some(realtime));
    match factory.process_next_cpu().expect("realtime request") {
        Completion::Request { queue, tag, result } => {
            assert_eq!((queue, tag), (realtime, 50));
            assert_eq!(result.expect("realtime payload"), expected);
        }
        _ => panic!("highest-priority request must execute first"),
    }
    assert_eq!(factory.pending_encoded_bytes(), archive.len() * 6);

    assert_eq!(factory.next_ready_queue(), Some(high));
    match factory.process_next_cpu().expect("high request") {
        Completion::Request { queue, tag, result } => {
            assert_eq!((queue, tag), (high, 40));
            assert_eq!(result.expect("high payload"), expected);
        }
        _ => panic!("request must precede its fence and event"),
    }
    assert_eq!(fence.value(), 2);
    assert!(!event.is_set());
    match factory.process_next_cpu().expect("high fence") {
        Completion::Fence { queue, value } => {
            assert_eq!((queue, value), (high, 9));
        }
        _ => panic!("fence must follow its preceding request"),
    }
    assert_eq!(fence.value(), 9);
    assert!(fence.wait_at_least(9, Duration::ZERO).expect("fence query"));
    assert!(!event.is_set());
    match factory.process_next_cpu().expect("high event") {
        Completion::Event { queue } => assert_eq!(queue, high),
        _ => panic!("event must follow the fence"),
    }
    assert!(event.wait(Duration::ZERO).expect("manual event"));
    assert!(event.is_set());

    for (wanted_queue, wanted_tag) in [
        (second_normal, 30),
        (first_normal, 20),
        (second_normal, 31),
        (low, 10),
    ] {
        match factory.process_next_cpu().expect("submitted request") {
            Completion::Request { queue, tag, result } => {
                assert_eq!((queue, tag), (wanted_queue, wanted_tag));
                assert_eq!(result.expect("decoded payload"), expected);
            }
            _ => panic!("expected a request completion"),
        }
    }
    assert_eq!(factory.pending_encoded_bytes(), archive.len());
    assert!(factory.process_next_cpu().is_none());
    assert_eq!(factory.submit(high).expect("submit remaining"), 1);
    match factory.process_next_cpu().expect("remaining request") {
        Completion::Request { queue, tag, result } => {
            assert_eq!((queue, tag), (high, 41));
            assert_eq!(result.expect("remaining payload"), expected);
        }
        _ => panic!("expected the remaining staged request"),
    }
    assert_eq!(factory.pending_encoded_bytes(), 0);
    assert!(factory.process_next_cpu().is_none());
    assert_eq!(factory.query_queue(high).expect("empty queue").submitted, 0);
}

#[test]
fn errors_are_counted_first_failure_is_retained_and_retrieval_resets_event() {
    let (archive, expected) = mixed_archive();
    let (_valid_asset, valid) = TempAsset::at_offset(0, &archive);
    let (short_asset, short) = TempAsset::at_offset(0, &archive);

    let mut invalid_archive = header(1);
    // Structurally valid framing, but declared stored output is too short.
    append_chunk(&mut invalid_archive, 0, 2, b"bad");
    let (_invalid_asset, invalid) = TempAsset::at_offset(0, &invalid_archive);

    let mut factory = ArchiveQueueFactory::new();
    let queue = factory.create_queue(Priority::Normal, 4).expect("queue");
    let error_event = factory.error_event(queue).expect("queue error event");
    assert!(!error_event.is_set());
    factory
        .enqueue_request(queue, request(&invalid, 0, invalid_archive.len(), 100))
        .expect("stage malformed data");
    factory
        .enqueue_request(queue, request(&short, 0, archive.len(), 101))
        .expect("stage readable request");
    factory
        .enqueue_request(queue, request(&valid, 0, archive.len(), 102))
        .expect("stage later request");
    let fence = Arc::new(StreamFence::new(0));
    factory
        .enqueue_signal(queue, Arc::clone(&fence), 4)
        .expect("stage fence after possible failures");
    assert_eq!(factory.submit(queue).expect("submit"), 4);
    // A queued range which was valid when staged now cannot be read in full.
    OpenOptions::new()
        .write(true)
        .open(&short_asset.path)
        .expect("open for fixture truncation")
        .set_len(1)
        .expect("truncate file");

    match factory.process_next_cpu().expect("decode failure") {
        Completion::Request {
            queue: completed,
            tag,
            result: Err(RequestError::Decode(DecodeError::InvalidChunkData { chunk: 0 })),
        } => assert_eq!((completed, tag), (queue, 100)),
        _ => panic!("first request must report its exact decode failure"),
    }
    assert!(error_event.wait(Duration::ZERO).expect("error event wait"));
    assert!(error_event.is_set(), "error event must be manual reset");

    match factory.process_next_cpu().expect("read failure") {
        Completion::Request {
            queue: completed,
            tag,
            result: Err(RequestError::Read(AssetReadError::Io(std::io::ErrorKind::UnexpectedEof))),
        } => assert_eq!((completed, tag), (queue, 101)),
        _ => panic!("second request must distinguish an incomplete file read"),
    }
    assert!(error_event.is_set());
    assert_eq!(fence.value(), 0);
    match factory.process_next_cpu().expect("later request") {
        Completion::Request {
            queue: completed,
            tag,
            result,
        } => {
            assert_eq!((completed, tag), (queue, 102));
            assert_eq!(result.expect("later payload"), expected);
        }
        _ => panic!("later submitted work must survive individual request failures"),
    }
    assert_eq!(factory.pending_encoded_bytes(), 0);
    assert_eq!(fence.value(), 0);
    match factory.process_next_cpu().expect("marker after failures") {
        Completion::Fence {
            queue: completed,
            value,
        } => {
            assert_eq!((completed, value), (queue, 4));
        }
        _ => panic!("request failures must not prevent later marker completion"),
    }
    assert_eq!(fence.value(), 4);
    let record = factory.retrieve_error_record(queue).expect("error record");
    assert_eq!(record.failure_count, 2);
    let first = record.first_failure.expect("first recorded failure");
    assert_eq!(first.tag, 100);
    assert!(matches!(
        first.error,
        RequestError::Decode(DecodeError::InvalidChunkData { chunk: 0 })
    ));
    assert!(!error_event.is_set());
    assert!(!error_event.wait(Duration::ZERO).expect("reset error event"));
    let empty = factory.retrieve_error_record(queue).expect("empty record");
    assert_eq!(empty.failure_count, 0);
    assert!(empty.first_failure.is_none());
}

#[test]
fn capacity_range_and_queue_count_failures_leave_state_unchanged() {
    let (archive, expected) = mixed_archive();
    let (_asset, file) = TempAsset::at_offset(0, &archive);
    let mut factory = ArchiveQueueFactory::new();

    for capacity in [0, MAX_QUEUE_CAPACITY + 1] {
        assert!(matches!(
            factory.create_queue(Priority::Low, capacity),
            Err(QueueError::InvalidCapacity)
        ));
    }
    let queue = factory.create_queue(Priority::Low, 1).expect("queue");
    assert!(matches!(
        factory.enqueue_request(queue, request(&file, u64::MAX, 2, 1)),
        Err(QueueError::InvalidRange(AssetReadError::Range))
    ));
    assert!(matches!(
        factory.enqueue_request(queue, request(&file, 0, 0, 1)),
        Err(QueueError::InvalidRange(AssetReadError::Range))
    ));
    assert_eq!(factory.pending_encoded_bytes(), 0);
    assert_eq!(factory.query_queue(queue).expect("query").staged, 0);
    assert!(
        !factory
            .error_event(queue)
            .expect("validation error event")
            .is_set()
    );
    assert_eq!(
        factory
            .retrieve_error_record(queue)
            .expect("error record")
            .failure_count,
        0
    );

    factory
        .enqueue_request(queue, request(&file, 0, archive.len(), 2))
        .expect("stage one request");
    let fence = Arc::new(StreamFence::new(0));
    assert!(matches!(
        factory.enqueue_signal(queue, Arc::clone(&fence), 7),
        Err(QueueError::QueueFull)
    ));
    assert_eq!(factory.pending_encoded_bytes(), archive.len());
    assert!(matches!(
        factory.close_queue(queue),
        Err(QueueError::QueueBusy)
    ));
    assert_eq!(factory.submit(queue).expect("submit"), 1);
    assert!(matches!(
        factory.enqueue_request(queue, request(&file, 0, archive.len(), 3)),
        Err(QueueError::QueueFull)
    ));
    assert_eq!(factory.pending_encoded_bytes(), archive.len());
    let info = factory.query_queue(queue).expect("query");
    assert_eq!((info.staged, info.submitted), (0, 1));
    assert!(matches!(
        factory.close_queue(queue),
        Err(QueueError::QueueBusy)
    ));

    match factory.process_next_cpu().expect("one request") {
        Completion::Request { tag: 2, result, .. } => {
            assert_eq!(result.expect("payload"), expected);
        }
        _ => panic!("rejected submissions must not replace staged work"),
    }
    assert_eq!(factory.pending_encoded_bytes(), 0);
    assert_eq!(fence.value(), 0);
    factory.close_queue(queue).expect("close drained queue");
    assert!(matches!(
        factory.query_queue(queue),
        Err(QueueError::UnknownQueue)
    ));

    let mut queues = Vec::new();
    for _ in 0..MAX_QUEUES {
        queues.push(
            factory
                .create_queue(Priority::Normal, 1)
                .expect("create queue"),
        );
    }
    assert!(matches!(
        factory.create_queue(Priority::Normal, 1),
        Err(QueueError::QueueLimit)
    ));
    factory.close_queue(queues[0]).expect("close empty queue");
    factory
        .create_queue(Priority::Normal, 1)
        .expect("reuse queue capacity");
}

#[test]
fn global_encoded_byte_budget_is_atomic_and_released_after_completion() {
    const REQUEST_BYTES: usize = 1024 * 1024;
    let (_asset, file) = TempAsset::create();
    file.set_len(REQUEST_BYTES as u64)
        .expect("create sparse range");
    let handle = Arc::new(AssetFile::from_file(file).expect("open sparse range"));
    assert_eq!(MAX_PENDING_ENCODED_BYTES % REQUEST_BYTES, 0);
    let count = MAX_PENDING_ENCODED_BYTES / REQUEST_BYTES;
    assert!(count <= MAX_QUEUE_CAPACITY);

    let mut factory = ArchiveQueueFactory::new();
    let first = factory
        .create_queue(Priority::Normal, MAX_QUEUE_CAPACITY)
        .expect("queue");
    let second = factory
        .create_queue(Priority::Normal, 1)
        .expect("second queue");
    for tag in 0..count {
        factory
            .enqueue_request(first, request(&handle, 0, REQUEST_BYTES, tag as u64))
            .expect("budgeted request");
    }
    assert_eq!(factory.pending_encoded_bytes(), MAX_PENDING_ENCODED_BYTES);
    assert!(matches!(
        factory.enqueue_request(second, request(&handle, 0, REQUEST_BYTES, 999)),
        Err(QueueError::ByteBudget)
    ));
    assert_eq!(factory.pending_encoded_bytes(), MAX_PENDING_ENCODED_BYTES);
    assert_eq!(factory.query_queue(second).expect("query").staged, 0);
    assert_eq!(factory.submit(first).expect("submit"), count);
    match factory.process_next_cpu().expect("first completed request") {
        Completion::Request {
            tag: 0,
            result: Err(RequestError::Decode(DecodeError::InvalidHeader)),
            ..
        } => {}
        _ => panic!("sparse zeros fail the archive header after a real file read"),
    }
    assert_eq!(
        factory.pending_encoded_bytes(),
        MAX_PENDING_ENCODED_BYTES - REQUEST_BYTES
    );
    factory
        .enqueue_request(second, request(&handle, 0, REQUEST_BYTES, 999))
        .expect("freed budget is available to another queue");
    assert_eq!(factory.pending_encoded_bytes(), MAX_PENDING_ENCODED_BYTES);
}

#[cfg(feature = "gpu-tests")]
fn large_mixed_archive() -> (Vec<u8>, Vec<u8>) {
    const CHUNKS: usize = 64;
    const CHUNK_BYTES: usize = 64 * 1024;
    let mut archive = header(CHUNKS as u32);
    let mut expected = Vec::with_capacity(CHUNKS * CHUNK_BYTES);

    for index in 0..CHUNKS {
        let codec = (index % 4) as u8;
        if codec == 3 {
            // Three distinct initial literals, an overlapping match at distance
            // three, and five final literal bytes. Generate the expected output
            // as a repeating motif rather than replaying the match decoder.
            let motif = [index as u8, 0xa7, (index * 13) as u8];
            let tail = [0, 255, 128, (index * 3) as u8, 10];
            let match_len = CHUNK_BYTES - motif.len() - tail.len();
            let remaining = match_len - 19;
            let mut encoded = vec![0x3f];
            encoded.extend_from_slice(&motif);
            encoded.extend_from_slice(&[3, 0]);
            encoded.extend(std::iter::repeat_n(255, remaining / 255));
            encoded.push((remaining % 255) as u8);
            encoded.push(0x50);
            encoded.extend_from_slice(&tail);
            append_chunk(&mut archive, codec, CHUNK_BYTES, &encoded);
            expected.extend((0..CHUNK_BYTES - tail.len()).map(|i| motif[i % motif.len()]));
            expected.extend_from_slice(&tail);
            continue;
        }

        let payload: Vec<u8> = (0..CHUNK_BYTES)
            .map(|offset| ((offset * 31 + index * 17) ^ (offset >> 5) ^ (index << 2)) as u8)
            .collect();
        if codec == 0 {
            append_chunk(&mut archive, codec, CHUNK_BYTES, &payload);
        } else {
            // RFC 1951 stored blocks have a 16-bit LEN, so the authored 64 KiB
            // payload takes two 32 KiB blocks. Only the second is final.
            let (first, last) = payload.split_at(CHUNK_BYTES / 2);
            let mut raw = deflate_stored(first);
            raw[0] = 0; // BFINAL=0, BTYPE=00, then byte alignment padding.
            raw.extend_from_slice(&deflate_stored(last));
            if codec == 1 {
                let mut wrapped = vec![0x78, 0x01];
                wrapped.extend_from_slice(&raw);
                let mut sum1 = 1u32;
                let mut sum2 = 0u32;
                for &byte in &payload {
                    sum1 = (sum1 + u32::from(byte)) % 65521;
                    sum2 = (sum2 + sum1) % 65521;
                }
                wrapped.extend_from_slice(&((sum2 << 16) | sum1).to_be_bytes());
                append_chunk(&mut archive, codec, CHUNK_BYTES, &wrapped);
            } else {
                append_chunk(&mut archive, codec, CHUNK_BYTES, &raw);
            }
        }
        expected.extend_from_slice(&payload);
    }
    (archive, expected)
}

#[cfg(feature = "gpu-tests")]
#[test]
fn queued_gpu_and_uma_requests_use_file_data_and_exact_outputs() {
    use std::sync::Barrier;
    use xenora_metal::NativeCompute;

    let (archive, expected) = large_mixed_archive();
    assert_eq!(expected.len(), 4 * 1024 * 1024);
    let (_asset, file) = TempAsset::at_offset(SPARSE_OFFSET, &archive);
    assert!(file.len() > u64::from(u32::MAX));
    let compute = NativeCompute::new().expect("native Metal context");
    let mut factory = ArchiveQueueFactory::new();
    let queue = factory.create_queue(Priority::High, 5).expect("queue");
    let fence = Arc::new(StreamFence::new(0));
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));
    for tag in [69, 70, 71] {
        factory
            .enqueue_request(queue, request(&file, SPARSE_OFFSET, archive.len(), tag))
            .expect("file-backed request");
    }
    factory
        .enqueue_signal(queue, Arc::clone(&fence), 1)
        .expect("fence");
    factory
        .enqueue_set_event(queue, Arc::clone(&event))
        .expect("event");
    assert_eq!(factory.submit(queue).expect("submit"), 5);

    std::thread::scope(|scope| {
        let ready = Arc::new(Barrier::new(2));
        let waiter_ready = Arc::clone(&ready);
        let waiter_event = Arc::clone(&event);
        let waiter = scope.spawn(move || {
            waiter_ready.wait();
            waiter_event.wait(Duration::from_secs(10))
        });
        ready.wait();
        match factory.process_next_cpu().expect("CPU request") {
            Completion::Request {
                queue: completed,
                tag,
                result,
            } => {
                assert_eq!((completed, tag), (queue, 69));
                let decoded = result.expect("CPU codec output");
                assert_eq!(decoded.len(), 4 * 1024 * 1024);
                assert_eq!(decoded, expected);
            }
            _ => panic!("expected CPU decode"),
        }
        assert_eq!(fence.value(), 0);
        assert!(!event.is_set());
        match factory.process_next_gpu(&compute).expect("GPU request") {
            Completion::Request {
                queue: completed,
                tag,
                result,
            } => {
                assert_eq!((completed, tag), (queue, 70));
                let decoded = result.expect("GPU codec output");
                assert_eq!(decoded.len(), 4 * 1024 * 1024);
                assert_eq!(decoded, expected);
            }
            _ => panic!("expected native GPU decode"),
        }
        assert_eq!(fence.value(), 0);
        assert!(!event.is_set());
        match factory.process_next_uma(&compute).expect("UMA request") {
            Completion::Request {
                queue: completed,
                tag,
                result,
            } => {
                assert_eq!((completed, tag), (queue, 71));
                let staged = result.expect("UMA staging output");
                assert_eq!(staged.logical_bytes(), 4 * 1024 * 1024);
                assert_eq!(staged.as_bytes(), expected.as_slice());
                assert_eq!(staged.host_address(), staged.metal_address());
            }
            _ => panic!("expected native UMA staging"),
        }
        assert_eq!(factory.pending_encoded_bytes(), 0);
        assert_eq!(fence.value(), 0);
        assert!(!event.is_set());

        match factory
            .process_next_gpu(&compute)
            .expect("fence completion")
        {
            Completion::Fence {
                queue: completed,
                value,
            } => {
                assert_eq!((completed, value), (queue, 1));
            }
            _ => panic!("expected fence after all three requests"),
        }
        assert_eq!(fence.value(), 1);
        assert!(!event.is_set());
        match factory
            .process_next_uma(&compute)
            .expect("event completion")
        {
            Completion::Event { queue: completed } => assert_eq!(completed, queue),
            _ => panic!("expected event after the fence"),
        }
        assert!(
            waiter
                .join()
                .expect("independent waiter")
                .expect("bounded event wait")
        );
        assert!(
            event.is_set(),
            "manual event remains set after the waiter exits"
        );
    });
    assert!(factory.process_next_cpu().is_none());
}

#[test]
fn foreign_queue_ids_do_not_alias_another_factory() {
    let mut first = ArchiveQueueFactory::new();
    let mut second = ArchiveQueueFactory::new();
    let a = first.create_queue(Priority::Normal, 1).unwrap();
    let b = second.create_queue(Priority::Normal, 1).unwrap();
    assert_ne!(a, b);
    assert_eq!(second.query_queue(a), Err(QueueError::UnknownQueue));
    assert_eq!(first.submit(b), Err(QueueError::UnknownQueue));
    first.close_queue(a).unwrap();
    let replacement = first.create_queue(Priority::Normal, 1).unwrap();
    assert_ne!(a, replacement);
    assert_eq!(first.query_queue(a), Err(QueueError::UnknownQueue));
}

#[test]
fn queued_file_and_marker_references_release_on_completion_or_factory_drop() {
    let (archive, expected) = mixed_archive();
    let (_asset, file) = TempAsset::at_offset(SPARSE_OFFSET, &archive);
    let weak_file = Arc::downgrade(&file);
    let mut factory = ArchiveQueueFactory::new();
    let queue = factory.create_queue(Priority::Normal, 3).unwrap();
    factory
        .enqueue_request(queue, request(&file, SPARSE_OFFSET, archive.len(), 1))
        .unwrap();
    drop(file);
    assert!(
        weak_file.upgrade().is_some(),
        "queued request retains its file"
    );
    factory.submit(queue).unwrap();
    match factory.process_next_cpu().unwrap() {
        Completion::Request { result, .. } => assert_eq!(result.unwrap(), expected),
        _ => panic!("expected decoded request"),
    }
    assert!(
        weak_file.upgrade().is_none(),
        "completion releases its file"
    );

    let (_asset, file) = TempAsset::at_offset(0, &archive);
    let weak_file = Arc::downgrade(&file);
    let fence = Arc::new(StreamFence::new(0));
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));
    factory
        .enqueue_request(queue, request(&file, 0, archive.len(), 2))
        .unwrap();
    factory
        .enqueue_signal(queue, Arc::clone(&fence), 1)
        .unwrap();
    factory
        .enqueue_set_event(queue, Arc::clone(&event))
        .unwrap();
    drop(file);
    assert!(weak_file.upgrade().is_some());
    assert_eq!(Arc::strong_count(&fence), 2);
    assert_eq!(Arc::strong_count(&event), 2);
    drop(factory);
    assert!(
        weak_file.upgrade().is_none(),
        "factory drop releases staged work"
    );
    assert_eq!(Arc::strong_count(&fence), 1);
    assert_eq!(Arc::strong_count(&event), 1);
    assert_eq!(fence.value(), 0);
    assert!(!event.is_set());
}
