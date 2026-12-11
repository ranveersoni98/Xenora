// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded DirectStorage-style host queue behavior. Expected request bytes are
//! independently authored in each test rather than copied from implementation
//! output.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use xenora_streaming::dstorage::{
    Compression, MAX_STORAGE_OUTPUT_BYTES, MAX_STORAGE_PENDING_OUTPUT_BYTES, SourceType,
    StorageCompletion, StorageError, StorageFactory, StorageFailure, StorageFile, StorageQueueDesc,
    StorageRequest,
};
use xenora_streaming::queue::Priority;
use xenora_streaming::signal::{EventMode, StreamEvent, StreamFence};

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

struct TempAsset {
    path: PathBuf,
}

impl TempAsset {
    fn create(bytes: &[u8], offset: u64) -> (Self, StorageFile) {
        for _ in 0..32 {
            let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("xenora-dstorage-{}-{id}", std::process::id()));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    file.set_len(offset).expect("fixture offset");
                    file.seek(SeekFrom::Start(offset)).expect("fixture seek");
                    file.write_all(bytes).expect("fixture write");
                    file.flush().expect("fixture flush");
                    let read_only = File::open(&path).expect("read-only fixture");
                    let storage = StorageFile::from_file(read_only).expect("storage file");
                    return (Self { path }, storage);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create fixture: {error}"),
            }
        }
        panic!("could not create unique fixture")
    }
}

impl Drop for TempAsset {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn memory(bytes: &[u8]) -> Arc<[u8]> {
    Arc::from(bytes)
}

fn plain_memory(bytes: &[u8], tag: u64) -> StorageRequest {
    StorageRequest::memory(
        memory(bytes),
        0,
        bytes.len(),
        Compression::None,
        bytes.len(),
    )
    .with_cancellation_tag(tag)
}

fn queue(priority: Priority, capacity: usize, source_type: SourceType) -> StorageQueueDesc {
    StorageQueueDesc {
        source_type,
        capacity,
        priority,
    }
}

fn uncompressed_lz4_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::from([0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82]);
    for chunk in payload.chunks(64 * 1024) {
        frame.extend_from_slice(&(chunk.len() as u32 | 0x8000_0000).to_le_bytes());
        frame.extend_from_slice(chunk);
    }
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame
}

fn deflate_stored(payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).expect("fixture fits");
    let mut out = vec![1];
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn zlib_stored(payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    out.extend_from_slice(&deflate_stored(payload));
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in payload {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

fn process_single_memory_request(
    bytes: Arc<[u8]>,
    compression: Compression,
    output_size: usize,
) -> Result<Vec<u8>, StorageFailure> {
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::Normal, 1, SourceType::Memory))
        .unwrap();
    let len = bytes.len();
    factory
        .enqueue_request(
            queue,
            StorageRequest::memory(bytes, 0, len, compression, output_size),
        )
        .unwrap();
    factory.submit(queue).unwrap();
    let (_, result) = take_request(factory.process_next());
    result
}

fn take_request(
    completion: Option<StorageCompletion>,
) -> (
    u64,
    Result<Vec<u8>, xenora_streaming::dstorage::StorageFailure>,
) {
    match completion.expect("submitted completion") {
        StorageCompletion::Request { tag, result, .. } => (tag, result),
        other => panic!("expected request completion, got {other:?}"),
    }
}

#[test]
fn priority_fifo_half_capacity_submission_and_ordered_markers() {
    let mut factory = StorageFactory::new();
    let low = factory
        .create_queue(queue(Priority::Low, 8, SourceType::Memory))
        .unwrap();
    let high = factory
        .create_queue(queue(Priority::High, 4, SourceType::Memory))
        .unwrap();
    let status = factory.create_status_array(2).unwrap();
    let fence = Arc::new(StreamFence::new(0));
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));

    factory
        .enqueue_request(low, plain_memory(b"low", 1))
        .unwrap();
    factory.submit(low).unwrap();
    factory
        .enqueue_request(high, plain_memory(b"first", 2))
        .unwrap();
    assert_eq!(factory.query_queue(high).unwrap().staged, 1);
    factory
        .enqueue_request(high, plain_memory(b"second", 3))
        .unwrap();
    // Two requests are half of capacity four, so the second request was
    // automatically submitted as public documentation describes.
    assert_eq!(
        (
            factory.query_queue(high).unwrap().staged,
            factory.query_queue(high).unwrap().submitted
        ),
        (0, 2)
    );
    factory
        .enqueue_signal(high, Arc::clone(&fence), 77)
        .unwrap();
    factory.enqueue_set_event(high, Arc::clone(&event)).unwrap();
    assert_eq!(factory.submit(high).unwrap(), 2);
    let info = factory.query_queue(high).unwrap();
    assert_eq!((info.staged, info.submitted), (0, 4));

    std::thread::scope(|scope| {
        let waiter_event = Arc::clone(&event);
        let waiter = scope.spawn(move || waiter_event.wait(Duration::from_secs(5)));
        let (tag, result) = take_request(factory.process_next());
        assert_eq!((tag, result.unwrap()), (2, b"first".to_vec()));
        let (tag, result) = take_request(factory.process_next());
        assert_eq!((tag, result.unwrap()), (3, b"second".to_vec()));
        match factory.process_next().unwrap() {
            StorageCompletion::Fence { queue, value } => assert_eq!((queue, value), (high, 77)),
            other => panic!("expected fence: {other:?}"),
        }
        assert_eq!(fence.value(), 77);
        match factory.process_next().unwrap() {
            StorageCompletion::Event { queue } => assert_eq!(queue, high),
            other => panic!("expected event: {other:?}"),
        }
        assert!(waiter.join().unwrap().expect("event wait completed"));
        let (tag, result) = take_request(factory.process_next());
        assert_eq!((tag, result.unwrap()), (1, b"low".to_vec()));
    });

    factory
        .enqueue_status(high, Arc::clone(&status), 0)
        .unwrap();
    factory.submit(high).unwrap();
    match factory.process_next().unwrap() {
        StorageCompletion::Status { index, failed, .. } => assert_eq!((index, failed), (0, false)),
        other => panic!("expected status: {other:?}"),
    }
    assert!(status.snapshot(0).unwrap().complete);
}

#[test]
fn cancellation_mask_removes_staged_and_submitted_requests_without_failure() {
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::Normal, 8, SourceType::Memory))
        .unwrap();
    for tag in [0x11, 0x21, 0x31, 0x42] {
        factory
            .enqueue_request(queue, plain_memory(b"x", tag))
            .unwrap();
    }
    assert_eq!(factory.submit(queue).unwrap(), 0); // already auto-submitted at half capacity
    assert_eq!(
        factory.cancel_requests_with_tag(queue, 0x0f, 0x01).unwrap(),
        3
    );
    assert_eq!(
        factory.cancel_requests_with_tag(queue, 0x0f, 0x11).unwrap(),
        0,
        "mask bits outside the tag do not make the value equal under the documented formula"
    );
    let (tag, result) = take_request(factory.process_next());
    assert_eq!((tag, result.unwrap()), (0x42, b"x".to_vec()));
    assert!(factory.process_next().is_none());
    let record = factory.retrieve_error_record(queue).unwrap();
    assert_eq!(record.failure_count, 0);
}

#[test]
fn failures_feed_status_and_error_records_then_reset_independently() {
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::Normal, 4, SourceType::Memory))
        .unwrap();
    let status = factory.create_status_array(2).unwrap();
    let bad =
        StorageRequest::memory(memory(b"bad"), 0, 3, Compression::Zlib, 8).with_cancellation_tag(9);
    factory.enqueue_request(queue, bad).unwrap();
    factory
        .enqueue_status(queue, Arc::clone(&status), 1)
        .unwrap();
    factory.submit(queue).unwrap();

    let (tag, result) = take_request(factory.process_next());
    assert_eq!(tag, 9);
    assert!(matches!(
        result,
        Err(xenora_streaming::dstorage::StorageFailure::ZlibOrDeflate)
    ));
    assert!(factory.error_event(queue).unwrap().is_set());
    match factory.process_next().unwrap() {
        StorageCompletion::Status { index, failed, .. } => assert_eq!((index, failed), (1, true)),
        other => panic!("expected failed status: {other:?}"),
    }
    let snapshot = status.snapshot(1).unwrap();
    assert!(snapshot.complete);
    assert!(snapshot.failure.is_some());
    let record = factory.retrieve_error_record(queue).unwrap();
    assert_eq!(record.failure_count, 1);
    assert!(record.first_failure.is_some());
    assert!(!factory.error_event(queue).unwrap().is_set());
    assert_eq!(
        factory.retrieve_error_record(queue).unwrap().failure_count,
        0
    );
}

#[test]
fn validation_is_explicit_atomic_and_close_discards_pending_work() {
    let mut factory = StorageFactory::new();
    assert_eq!(
        factory.create_queue(queue(Priority::Low, 0, SourceType::Memory)),
        Err(StorageError::InvalidCapacity)
    );
    let file_queue = factory
        .create_queue(queue(Priority::Normal, 2, SourceType::File))
        .unwrap();
    let memory_queue = factory
        .create_queue(queue(Priority::Normal, 2, SourceType::Memory))
        .unwrap();
    let (_asset, file) = TempAsset::create(b"abcdef", 5);
    assert_eq!(file.len(), 11);

    assert!(matches!(
        factory.enqueue_request(
            memory_queue,
            StorageRequest::file(file.clone(), 5, 6, Compression::None, 6)
        ),
        Err(StorageError::SourceTypeMismatch)
    ));
    assert!(matches!(
        factory.enqueue_request(
            memory_queue,
            StorageRequest::memory(memory(b"abc"), 2, 2, Compression::None, 2)
        ),
        Err(StorageError::InvalidRequest(_))
    ));
    assert!(matches!(
        factory.enqueue_request(
            file_queue,
            StorageRequest::file(file.clone(), 5, 2, Compression::Lz4Frame, 2)
        ),
        Err(StorageError::InvalidRequest(_))
    ));

    factory
        .enqueue_request(
            file_queue,
            StorageRequest::file(file.clone(), 5, 6, Compression::None, 6).with_cancellation_tag(5),
        )
        .unwrap();
    factory
        .enqueue_request(
            file_queue,
            StorageRequest::file(file, 5, 1, Compression::None, 1).with_cancellation_tag(6),
        )
        .unwrap();
    assert!(matches!(
        factory.enqueue_request(
            file_queue,
            StorageRequest::file(
                StorageFile::from_file(File::open(&_asset.path).unwrap()).unwrap(),
                5,
                1,
                Compression::None,
                1
            )
        ),
        Err(StorageError::QueueFull)
    ));
    assert_eq!(factory.pending_source_bytes(), 7);
    factory.close_queue(file_queue).unwrap();
    assert_eq!(factory.pending_source_bytes(), 0);
    assert!(matches!(
        factory.query_queue(file_queue),
        Err(StorageError::UnknownQueue)
    ));

    factory
        .enqueue_request(memory_queue, plain_memory(b"ok", 1))
        .unwrap();
    assert_eq!(factory.pending_source_bytes(), 2);
    let (_, result) = take_request(factory.process_next());
    assert_eq!(result.unwrap(), b"ok");
    assert_eq!(factory.pending_source_bytes(), 0);
}

#[test]
fn malformed_lz4_block_preserves_storage_failure() {
    let zero_offset = b"\x14A\x00\x00\x50BCDEF";
    assert_eq!(
        process_single_memory_request(memory(zero_offset), Compression::Lz4Block, 14),
        Err(StorageFailure::Lz4Block)
    );
    let valid = b"\x14A\x01\x00\x50BCDEF";
    assert_eq!(
        process_single_memory_request(memory(valid), Compression::Lz4Block, 13),
        Err(StorageFailure::Lz4Block)
    );
}

#[test]
fn zlib_lz4_block_and_lz4_frame_requests_decode_exact_bytes() {
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::High, 8, SourceType::Memory))
        .unwrap();
    let zlib_payload = b"zlib payload";
    let deflate_payload = b"raw deflate payload";
    let lz4_payload = b"abcabcabcabABCDE";
    let lz4_block = b"\x34abc\x03\x00\x50ABCDE";
    let frame_payload: Vec<u8> = (0..200_000).map(|i| ((i * 17) ^ (i >> 7)) as u8).collect();
    let frame = uncompressed_lz4_frame(&frame_payload);

    let cases = [
        (
            memory(&zlib_stored(zlib_payload)),
            Compression::Zlib,
            zlib_payload.len(),
            zlib_payload.to_vec(),
            21,
        ),
        (
            memory(&deflate_stored(deflate_payload)),
            Compression::Deflate,
            deflate_payload.len(),
            deflate_payload.to_vec(),
            20,
        ),
        (
            memory(lz4_block),
            Compression::Lz4Block,
            lz4_payload.len(),
            lz4_payload.to_vec(),
            22,
        ),
        (
            memory(&frame),
            Compression::Lz4Frame,
            frame_payload.len(),
            frame_payload.clone(),
            23,
        ),
    ];
    for (bytes, compression, output_size, _, tag) in &cases {
        factory
            .enqueue_request(
                queue,
                StorageRequest::memory(
                    Arc::clone(bytes),
                    0,
                    bytes.len(),
                    *compression,
                    *output_size,
                )
                .with_cancellation_tag(*tag),
            )
            .unwrap();
    }
    factory.submit(queue).unwrap();
    for (_, _, _, expected, tag) in cases {
        let (completed, result) = take_request(factory.process_next());
        assert_eq!(completed, tag);
        assert_eq!(result.unwrap(), expected);
    }
}

#[test]
fn aligned_compressed_file_and_unaligned_plain_file_read_exact_ranges() {
    let payload: Vec<u8> = (0..70_000).map(|i| ((i * 7) ^ (i >> 5)) as u8).collect();
    let frame = uncompressed_lz4_frame(&payload);
    let mut file_bytes = vec![0xaa; 16];
    file_bytes.extend_from_slice(&frame);
    file_bytes.extend_from_slice(b"plain");
    let (_asset, file) = TempAsset::create(&file_bytes, 0);
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::Normal, 4, SourceType::File))
        .unwrap();
    factory
        .enqueue_request(
            queue,
            StorageRequest::file(
                file.clone(),
                16,
                frame.len(),
                Compression::Lz4Frame,
                payload.len(),
            )
            .with_cancellation_tag(31),
        )
        .unwrap();
    let plain_at = 16 + frame.len();
    factory
        .enqueue_request(
            queue,
            StorageRequest::file(file, plain_at as u64, 5, Compression::None, 5)
                .with_cancellation_tag(32),
        )
        .unwrap();
    factory.submit(queue).unwrap();
    let (tag, result) = take_request(factory.process_next());
    assert_eq!(tag, 31);
    assert_eq!(result.unwrap(), payload);
    let (tag, result) = take_request(factory.process_next());
    assert_eq!(tag, 32);
    assert_eq!(result.unwrap(), b"plain");
}

#[test]
fn multi_megabyte_frame_request_is_bounded_and_timely() {
    let payload: Vec<u8> = (0..4 * 1024 * 1024)
        .map(|index| ((index % 251) ^ ((index / 251) % 7)) as u8)
        .collect();
    let frame = uncompressed_lz4_frame(&payload);
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::Realtime, 2, SourceType::Memory))
        .unwrap();
    factory
        .enqueue_request(
            queue,
            StorageRequest::memory(
                memory(&frame),
                0,
                frame.len(),
                Compression::Lz4Frame,
                payload.len(),
            ),
        )
        .unwrap();
    let started = std::time::Instant::now();
    let (_, result) = take_request(factory.process_next());
    let elapsed = started.elapsed();
    assert_eq!(result.unwrap(), payload);
    eprintln!(
        "dstorage 4 MiB LZ4-frame request completed in {elapsed:?} ({:.1} MiB/s)",
        4.0 / elapsed.as_secs_f64()
    );
    assert!(
        elapsed.as_secs() < 5,
        "4 MiB memory-frame path unexpectedly slow: {elapsed:?}"
    );
}

#[test]
fn status_reuse_output_budget_and_staging_bounds_are_enforced() {
    let mut factory = StorageFactory::new();
    factory
        .set_staging_buffer_size(MAX_STORAGE_OUTPUT_BYTES)
        .unwrap();
    let first = factory
        .create_queue(queue(Priority::Normal, 4, SourceType::Memory))
        .unwrap();
    let second = factory
        .create_queue(queue(Priority::Normal, 2, SourceType::Memory))
        .unwrap();
    let large = MAX_STORAGE_OUTPUT_BYTES;
    for queue in [first, first] {
        factory
            .enqueue_request(
                queue,
                StorageRequest::memory(memory(b"x"), 0, 1, Compression::Zlib, large),
            )
            .unwrap();
    }
    assert_eq!(
        factory.pending_output_bytes(),
        MAX_STORAGE_PENDING_OUTPUT_BYTES
    );
    assert!(matches!(
        factory.enqueue_request(
            second,
            StorageRequest::memory(memory(b"x"), 0, 1, Compression::Zlib, 1)
        ),
        Err(StorageError::OutputByteBudget)
    ));
    factory.close_queue(first).unwrap();
    assert_eq!(factory.pending_output_bytes(), 0);

    factory.set_staging_buffer_size(16).unwrap();
    assert!(matches!(
        factory.enqueue_request(
            second,
            StorageRequest::memory(memory(b"x"), 0, 1, Compression::Zlib, 17)
        ),
        Err(StorageError::InvalidRequest(_))
    ));

    let status = factory.create_status_array(1).unwrap();
    factory
        .enqueue_status(second, Arc::clone(&status), 0)
        .unwrap();
    assert_eq!(
        factory.enqueue_status(second, Arc::clone(&status), 0),
        Err(StorageError::StatusBusy)
    );
}

#[test]
fn ten_thousand_queue_create_close_cycles_leave_factory_reusable() {
    let mut factory = StorageFactory::new();
    for index in 0..10_000usize {
        let priority = match index % 4 {
            0 => Priority::Realtime,
            1 => Priority::High,
            2 => Priority::Normal,
            _ => Priority::Low,
        };
        let id = factory
            .create_queue(queue(priority, 1, SourceType::Memory))
            .unwrap();
        let info = factory.query_queue(id).unwrap();
        assert_eq!(
            (info.priority, info.staged, info.submitted),
            (priority, 0, 0)
        );
        factory.close_queue(id).unwrap();
        assert_eq!(factory.query_queue(id), Err(StorageError::UnknownQueue));
    }
    let reusable = factory
        .create_queue(queue(Priority::Normal, 1, SourceType::Memory))
        .unwrap();
    factory.close_queue(reusable).unwrap();
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
}

#[test]
fn ten_thousand_memory_request_cycles_leave_no_pending_budget() {
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::High, 1, SourceType::Memory))
        .unwrap();
    for index in 0..10_000u64 {
        let byte = (index % 251) as u8;
        factory
            .enqueue_request(queue, plain_memory(&[byte], index))
            .unwrap();
        factory.submit(queue).unwrap();
        let (tag, result) = take_request(factory.process_next());
        assert_eq!(tag, index);
        assert_eq!(result.unwrap(), [byte]);
    }
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
    factory.close_queue(queue).unwrap();
}

#[test]
fn systematic_zlib_truncation_and_mutation_never_silently_corrupts_output() {
    let payload: Vec<u8> = (0..512u32)
        .map(|index| ((index * 29) ^ (index >> 3) ^ 0x5a) as u8)
        .collect();
    let valid = zlib_stored(&payload);

    for len in 0..valid.len() {
        assert!(
            process_single_memory_request(memory(&valid[..len]), Compression::Zlib, payload.len(),)
                .is_err(),
            "truncated zlib length {len} must fail"
        );
    }

    let mut accepted_equivalent = 0usize;
    for index in 0..valid.len() {
        let mut mutated = valid.clone();
        mutated[index] ^= 1;
        if let Ok(decoded) =
            process_single_memory_request(memory(&mutated), Compression::Zlib, payload.len())
        {
            assert_eq!(
                decoded, payload,
                "zlib byte mutation at {index} silently changed decoded plaintext"
            );
            accepted_equivalent += 1;
        }
    }
    eprintln!(
        "dstorage zlib mutation corpus: {accepted_equivalent}/{} mutations accepted as equivalent encodings",
        valid.len()
    );
}

#[test]
fn raw_deflate_structural_damage_and_trailing_data_are_rejected() {
    let payload = b"raw deflate structural validation";
    let valid = deflate_stored(payload);
    for len in 0..valid.len() {
        assert!(
            process_single_memory_request(
                memory(&valid[..len]),
                Compression::Deflate,
                payload.len(),
            )
            .is_err(),
            "truncated raw DEFLATE length {len} must fail"
        );
    }

    for index in [1usize, 3] {
        let mut mutated = valid.clone();
        mutated[index] ^= 1;
        assert!(
            process_single_memory_request(memory(&mutated), Compression::Deflate, payload.len(),)
                .is_err(),
            "raw DEFLATE LEN/NLEN mutation at byte {index} must fail"
        );
    }

    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(
        process_single_memory_request(memory(&trailing), Compression::Deflate, payload.len())
            .is_err(),
        "raw DEFLATE trailing bytes must fail exact-stream validation"
    );
}

#[test]
fn ten_thousand_compressed_request_cycles_leave_no_pending_budget() {
    let payload = b"abcabcabcabABCDE";
    let zlib = zlib_stored(payload);
    let deflate = deflate_stored(payload);
    let lz4_block = b"\x34abc\x03\x00\x50ABCDE";
    let frame = uncompressed_lz4_frame(payload);
    let inputs = [
        (memory(&zlib), Compression::Zlib),
        (memory(&deflate), Compression::Deflate),
        (memory(lz4_block), Compression::Lz4Block),
        (memory(&frame), Compression::Lz4Frame),
    ];
    let mut factory = StorageFactory::new();
    let queue = factory
        .create_queue(queue(Priority::High, 1, SourceType::Memory))
        .unwrap();

    for index in 0..10_000u64 {
        let (bytes, compression) = &inputs[index as usize % inputs.len()];
        factory
            .enqueue_request(
                queue,
                StorageRequest::memory(
                    Arc::clone(bytes),
                    0,
                    bytes.len(),
                    *compression,
                    payload.len(),
                )
                .with_cancellation_tag(index),
            )
            .unwrap();
        factory.submit(queue).unwrap();
        let (tag, result) = take_request(factory.process_next());
        assert_eq!(tag, index);
        assert_eq!(result.unwrap(), payload);
    }
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
    factory.close_queue(queue).unwrap();
}

fn poll_until(factory: &mut StorageFactory, mut observe: impl FnMut(&mut StorageFactory) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !observe(factory) {
        assert!(
            std::time::Instant::now() < deadline,
            "async work did not settle"
        );
        std::thread::yield_now();
    }
}

fn next_async(factory: &mut StorageFactory) -> StorageCompletion {
    let mut completion = None;
    poll_until(factory, |factory| {
        completion = factory.poll_next();
        completion.is_some()
    });
    completion.unwrap()
}

#[test]
fn async_file_batches_publish_exact_results_and_failure_intervals_in_queue_order() {
    let payload = b"\x00host storage\xff\x0d\x0a";
    let encoded = zlib_stored(payload);
    let valid_offset = 16;
    let (_good, valid) = TempAsset::create(&encoded, valid_offset);
    let (_bad, malformed) = TempAsset::create(b"not zlib", 0);

    let mut factory = StorageFactory::new_async(2).unwrap();
    let queue = factory
        .create_queue(queue(Priority::Normal, 16, SourceType::File))
        .unwrap();
    let status = factory.create_status_array(3).unwrap();
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));
    let fence = Arc::new(StreamFence::new(0));
    let error_event = factory.error_event(queue).unwrap();

    factory
        .enqueue_request(
            queue,
            StorageRequest::file(malformed, 0, 8, Compression::Zlib, 19)
                .with_cancellation_tag(1)
                .with_name("bad input"),
        )
        .unwrap();
    factory
        .enqueue_status(queue, Arc::clone(&status), 0)
        .unwrap();
    assert_eq!(factory.in_flight_requests(), 0);
    assert_eq!(factory.submit(queue), Ok(2));
    assert_eq!(factory.in_flight_requests(), 1);
    assert_eq!(factory.pending_source_bytes(), 8);
    assert_eq!(factory.pending_output_bytes(), 19);
    assert!(!error_event.is_set());

    // A second submit before the failure is published must not reset its interval.
    factory
        .enqueue_request(
            queue,
            StorageRequest::file(
                valid,
                valid_offset,
                encoded.len(),
                Compression::Zlib,
                payload.len(),
            )
            .with_cancellation_tag(2),
        )
        .unwrap();
    factory
        .enqueue_status(queue, Arc::clone(&status), 1)
        .unwrap();
    factory
        .enqueue_set_event(queue, Arc::clone(&event))
        .unwrap();
    factory
        .enqueue_signal(queue, Arc::clone(&fence), 7)
        .unwrap();
    factory.submit(queue).unwrap();
    assert_eq!(factory.in_flight_requests(), 1);
    assert_eq!(factory.query_queue(queue).unwrap().submitted, 6);
    assert_eq!(status.is_complete(0), Some(false));
    assert_eq!(status.is_complete(1), Some(false));
    assert!(!event.is_set());
    assert_eq!(fence.value(), 0);

    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (1, Err(StorageFailure::ZlibOrDeflate))
    );
    assert!(error_event.is_set());
    let record = factory.retrieve_error_record(queue).unwrap();
    assert_eq!(record.failure_count, 1);
    assert_eq!(
        record.first_failure.unwrap().name.as_deref(),
        Some("bad input")
    );
    assert!(!error_event.is_set());
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Status {
            index: 0,
            failed: true,
            ..
        }
    ));
    assert_eq!(
        status.snapshot(0).unwrap().failure,
        Some(StorageFailure::ZlibOrDeflate)
    );
    assert_eq!(factory.in_flight_requests(), 1);
    assert_eq!(factory.pending_source_bytes(), encoded.len());
    assert_eq!(factory.pending_output_bytes(), payload.len());
    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (2, Ok(payload.to_vec()))
    );
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Status {
            index: 1,
            failed: false,
            ..
        }
    ));
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Event { .. }
    ));
    assert!(event.is_set());
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Fence { value: 7, .. }
    ));
    assert_eq!(fence.value(), 7);
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
    assert_eq!(factory.in_flight_requests(), 0);
}

#[test]
fn async_file_cancel_and_close_reap_charges_without_publishing_old_jobs() {
    assert!(StorageFactory::new_async(0).is_err());
    assert!(StorageFactory::new_async(5).is_err());
    let payload = b"two independent file requests";
    let (_temp, file) = TempAsset::create(payload, 0);
    let request = |tag| {
        StorageRequest::file(
            file.clone(),
            0,
            payload.len(),
            Compression::None,
            payload.len(),
        )
        .with_cancellation_tag(tag)
    };
    let mut factory = StorageFactory::new_async(3).unwrap();
    let cancelling = factory
        .create_queue(queue(Priority::High, 1, SourceType::File))
        .unwrap();
    let closing = factory
        .create_queue(queue(Priority::Normal, 4, SourceType::File))
        .unwrap();
    let cancel_errors = factory.error_event(cancelling).unwrap();
    let close_errors = factory.error_event(closing).unwrap();

    // Auto-submission dispatches one cancelling and two closing requests.
    // The active count stays stable here even if workers have sent results.
    factory.enqueue_request(cancelling, request(1)).unwrap();
    factory.enqueue_request(closing, request(2)).unwrap();
    factory.enqueue_request(closing, request(4)).unwrap();
    assert_eq!(factory.in_flight_requests(), 3);
    assert_eq!(factory.query_queue(cancelling).unwrap().submitted, 1);
    assert_eq!(factory.cancel_requests_with_tag(cancelling, !0, 1), Ok(1));
    assert_eq!(factory.cancel_requests_with_tag(cancelling, !0, 1), Ok(0));
    assert_eq!(
        factory.enqueue_request(cancelling, request(3)),
        Err(StorageError::QueueFull)
    );
    factory.close_queue(closing).unwrap();
    assert_eq!(factory.pending_source_bytes(), 3 * payload.len());
    assert_eq!(factory.pending_output_bytes(), 3 * payload.len());

    let replacement = factory
        .create_queue(queue(Priority::Normal, 1, SourceType::File))
        .unwrap();
    assert_ne!(replacement, closing);
    poll_until(&mut factory, |factory| {
        assert!(
            factory.poll_next().is_none(),
            "discarded request became visible"
        );
        factory.in_flight_requests() == 0
    });
    assert_eq!(factory.query_queue(cancelling).unwrap().submitted, 0);
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
    assert!(!cancel_errors.is_set());
    assert!(!close_errors.is_set());
    assert_eq!(
        factory
            .retrieve_error_record(cancelling)
            .unwrap()
            .failure_count,
        0
    );
    factory.enqueue_request(replacement, request(3)).unwrap();
    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (3, Ok(payload.to_vec()))
    );
    assert!(factory.poll_next().is_none());
}

#[test]
fn async_file_dispatch_uses_priority_then_submission_sequence() {
    let payload = b"priority input";
    let (_temp, file) = TempAsset::create(payload, 0);
    let mut factory = StorageFactory::new_async(1).unwrap();
    let mut queues = Vec::new();
    for (tag, priority) in [Priority::Low, Priority::Low, Priority::High, Priority::High]
        .into_iter()
        .enumerate()
    {
        let id = factory
            .create_queue(queue(priority, 1, SourceType::File))
            .unwrap();
        factory
            .enqueue_request(
                id,
                StorageRequest::file(
                    file.clone(),
                    0,
                    payload.len(),
                    Compression::None,
                    payload.len(),
                )
                .with_cancellation_tag(tag as u64),
            )
            .unwrap();
        queues.push(id);
    }
    assert_eq!(factory.in_flight_requests(), 1);
    for expected in [0, 2, 3, 1] {
        let completion = next_async(&mut factory);
        assert!(matches!(
            completion,
            StorageCompletion::Request { queue, .. } if queue == queues[expected]
        ));
        assert_eq!(
            take_request(Some(completion)),
            (expected as u64, Ok(payload.to_vec()))
        );
    }
    assert_eq!(factory.in_flight_requests(), 0);
}

#[test]
fn async_codec_reserves_output_independently_of_the_declared_size() {
    let encoded = uncompressed_lz4_frame(b"longer than its request");
    let (asset, file) = TempAsset::create(&encoded, 0);
    let mut factory = StorageFactory::new_async(4).unwrap();
    // Two frame decoders can reserve their full output bound. A third
    // must wait, even though each request declares just one output byte.
    for tag in 1..=3 {
        let id = factory
            .create_queue(queue(Priority::Normal, 1, SourceType::File))
            .unwrap();
        factory
            .enqueue_request(
                id,
                StorageRequest::file(file.clone(), 0, encoded.len(), Compression::Lz4Frame, 1)
                    .with_cancellation_tag(tag),
            )
            .unwrap();
    }
    assert_eq!(factory.pending_output_bytes(), 3);
    assert_eq!(factory.in_flight_requests(), 2);

    let mut completed = Vec::new();
    for _ in 0..3 {
        let (tag, result) = take_request(Some(next_async(&mut factory)));
        assert_eq!(result, Err(StorageFailure::SizeMismatch));
        completed.push(tag);
    }
    completed.sort_unstable();
    assert_eq!(completed, [1, 2, 3]);
    assert_eq!(factory.pending_output_bytes(), 0);
    assert_eq!(factory.pending_source_bytes(), 0);
    drop(asset);
}

#[test]
fn closing_inline_and_async_queues_releases_staged_and_submitted_status_slots() {
    for mut factory in [StorageFactory::new(), StorageFactory::new_async(1).unwrap()] {
        let closing = factory
            .create_queue(queue(Priority::Normal, 8, SourceType::Memory))
            .unwrap();
        let other = factory
            .create_queue(queue(Priority::Normal, 8, SourceType::Memory))
            .unwrap();
        let statuses = factory.create_status_array(3).unwrap();
        let fence = Arc::new(StreamFence::new(0));
        let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));

        factory
            .enqueue_status(closing, Arc::clone(&statuses), 0)
            .unwrap();
        factory
            .enqueue_signal(closing, Arc::clone(&fence), 1)
            .unwrap();
        factory.submit(closing).unwrap();
        factory
            .enqueue_status(closing, Arc::clone(&statuses), 1)
            .unwrap();
        factory
            .enqueue_set_event(closing, Arc::clone(&event))
            .unwrap();
        factory
            .enqueue_status(other, Arc::clone(&statuses), 2)
            .unwrap();

        factory.close_queue(closing).unwrap();
        assert!(factory.process_next().is_none());
        assert_eq!(fence.value(), 0);
        assert!(!event.is_set());
        for index in 0..3 {
            let status = statuses.snapshot(index).unwrap();
            assert!(!status.complete && status.failure.is_none());
        }
        assert_eq!(
            factory.enqueue_status(other, Arc::clone(&statuses), 2),
            Err(StorageError::StatusBusy)
        );
        factory
            .enqueue_status(other, Arc::clone(&statuses), 0)
            .unwrap();
        factory
            .enqueue_status(other, Arc::clone(&statuses), 1)
            .unwrap();
        factory.submit(other).unwrap();
        for index in [2, 0, 1] {
            assert_eq!(statuses.is_complete(index), Some(false));
            assert!(matches!(
                factory.process_next(),
                Some(StorageCompletion::Status {
                    queue,
                    index: completed,
                    failed: false,
                }) if queue == other && completed == index
            ));
            assert_eq!(statuses.is_complete(index), Some(true));
        }
    }
}

#[test]
fn dropping_async_factory_releases_only_its_status_slots_without_completing_them() {
    let mut abandoned = StorageFactory::new_async(1).unwrap();
    let mut surviving = StorageFactory::new_async(1).unwrap();
    let discarded_queue = abandoned
        .create_queue(queue(Priority::Normal, 8, SourceType::Memory))
        .unwrap();
    let live_queue = surviving
        .create_queue(queue(Priority::Normal, 8, SourceType::Memory))
        .unwrap();
    let statuses = abandoned.create_status_array(3).unwrap();
    abandoned
        .enqueue_request(discarded_queue, plain_memory(b"outstanding", 1))
        .unwrap();
    abandoned
        .enqueue_status(discarded_queue, Arc::clone(&statuses), 0)
        .unwrap();
    abandoned.submit(discarded_queue).unwrap();
    assert_eq!(abandoned.in_flight_requests(), 1);
    abandoned
        .enqueue_status(discarded_queue, Arc::clone(&statuses), 1)
        .unwrap();
    surviving
        .enqueue_status(live_queue, Arc::clone(&statuses), 2)
        .unwrap();
    surviving.submit(live_queue).unwrap();

    drop(abandoned);
    for index in 0..3 {
        let status = statuses.snapshot(index).unwrap();
        assert!(!status.complete && status.failure.is_none());
    }
    assert_eq!(
        surviving.enqueue_status(live_queue, Arc::clone(&statuses), 2),
        Err(StorageError::StatusBusy)
    );
    for index in 0..2 {
        surviving
            .enqueue_status(live_queue, Arc::clone(&statuses), index)
            .unwrap();
    }
    surviving.submit(live_queue).unwrap();
    for index in [2, 0, 1] {
        assert_eq!(statuses.is_complete(index), Some(false));
        assert!(matches!(
            surviving.poll_next(),
            Some(StorageCompletion::Status {
                queue,
                index: completed,
                failed: false,
            }) if queue == live_queue && completed == index
        ));
        assert_eq!(statuses.is_complete(index), Some(true));
    }
    assert!(surviving.poll_next().is_none());
    assert_eq!(surviving.pending_source_bytes(), 0);
    assert_eq!(surviving.pending_output_bytes(), 0);
}

#[test]
fn one_async_file_batch_uses_several_workers_and_stops_dispatching_at_markers() {
    let source = b"firstsecondthirdfourthfifth";
    let (_asset, file) = TempAsset::create(source, 0);
    let mut factory = StorageFactory::new_async(4).unwrap();
    let id = factory
        .create_queue(queue(Priority::Normal, 24, SourceType::File))
        .unwrap();
    let status = factory.create_status_array(1).unwrap();
    let fence = Arc::new(StreamFence::new(0));
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));

    let pieces: [&[u8]; 5] = [b"first", b"second", b"third", b"fourth", b"fifth"];
    let mut offset = 0;
    for (index, piece) in pieces.iter().enumerate() {
        factory
            .enqueue_request(
                id,
                StorageRequest::file(
                    file.clone(),
                    offset,
                    piece.len(),
                    Compression::None,
                    piece.len(),
                )
                .with_cancellation_tag(index as u64),
            )
            .unwrap();
        offset += piece.len() as u64;
        if index == 2 {
            factory.enqueue_status(id, Arc::clone(&status), 0).unwrap();
            factory.enqueue_set_event(id, Arc::clone(&event)).unwrap();
            factory.enqueue_signal(id, Arc::clone(&fence), 7).unwrap();
        }
    }
    assert_eq!(factory.in_flight_requests(), 0);
    assert_eq!(factory.submit(id), Ok(8));
    // A worker slot remains free because the status marker separates
    // the first three requests from the final two.
    assert_eq!(factory.in_flight_requests(), 3);
    assert_eq!(factory.query_queue(id).unwrap().submitted, 8);
    assert_eq!(factory.pending_source_bytes(), source.len());
    for (index, expected) in pieces[..3].iter().enumerate() {
        assert_eq!(
            take_request(Some(next_async(&mut factory))),
            (index as u64, Ok(expected.to_vec()))
        );
        assert_eq!(factory.in_flight_requests(), 2 - index);
        assert_eq!(status.is_complete(0), Some(false));
        assert!(!event.is_set());
        assert_eq!(fence.value(), 0);
    }
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Status { queue, index: 0, failed: false } if queue == id
    ));
    assert_eq!(status.is_complete(0), Some(true));
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Event { queue } if queue == id
    ));
    assert!(event.is_set());
    assert_eq!(factory.in_flight_requests(), 0);
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Fence { queue, value: 7 } if queue == id
    ));
    assert_eq!(fence.value(), 7);
    assert_eq!(factory.in_flight_requests(), 2);
    for (index, expected) in pieces.iter().enumerate().skip(3) {
        assert_eq!(
            take_request(Some(next_async(&mut factory))),
            (index as u64, Ok(expected.to_vec()))
        );
    }
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
    assert_eq!(factory.query_queue(id).unwrap().submitted, 0);
}

#[test]
fn multi_flight_queue_keeps_worker_budget_and_reaps_all_matching_cancellations() {
    let encoded = uncompressed_lz4_frame(b"longer than its request");
    let (_asset, file) = TempAsset::create(&encoded, 0);
    let mut factory = StorageFactory::new_async(4).unwrap();
    let id = factory
        .create_queue(queue(Priority::Normal, 8, SourceType::File))
        .unwrap();
    for tag in [1, 3, 5, 2] {
        factory
            .enqueue_request(
                id,
                StorageRequest::file(file.clone(), 0, encoded.len(), Compression::Lz4Frame, 1)
                    .with_cancellation_tag(tag),
            )
            .unwrap();
    }
    let status = factory.create_status_array(1).unwrap();
    factory.enqueue_status(id, Arc::clone(&status), 0).unwrap();
    factory.submit(id).unwrap();
    assert_eq!(factory.in_flight_requests(), 2);
    assert_eq!(factory.pending_output_bytes(), 4);
    assert_eq!(factory.cancel_requests_with_tag(id, 1, 1), Ok(3));
    assert_eq!(factory.cancel_requests_with_tag(id, 1, 1), Ok(0));
    assert_eq!(factory.pending_output_bytes(), 3);
    assert_eq!(factory.pending_source_bytes(), 3 * encoded.len());
    assert_eq!(factory.query_queue(id).unwrap().submitted, 4);
    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (2, Err(StorageFailure::SizeMismatch))
    );
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Status { queue, index: 0, failed: true } if queue == id
    ));
    let record = factory.retrieve_error_record(id).unwrap();
    assert_eq!(record.failure_count, 1);
    assert_eq!(record.first_failure.unwrap().cancellation_tag, 2);
    assert_eq!(factory.pending_output_bytes(), 0);
    assert_eq!(factory.pending_source_bytes(), 0);
}

#[test]
fn gdeflate_requests_decode_exact_bytes_and_respect_worker_budget() {
    use xenora_streaming::gdeflate::GDeflateError;

    // Reuse the reference-compressed random vector. Reconstruct the original
    // plaintext independently of the runtime decoder.
    let encoded = include_bytes!("gdeflate-vectors/random.gd");
    let mut random = 0x1234_5678u32;
    let expected: Vec<_> = (0..300)
        .map(|_| {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7fff_ffff;
            ((random >> 7) & 0xff) as u8
        })
        .collect();
    let mut contents = encoded.to_vec();
    contents.resize(contents.len().next_multiple_of(16), 0);
    let inline =
        process_single_memory_request(memory(encoded), Compression::GDeflate, expected.len())
            .unwrap();
    assert_eq!(inline, expected);

    let valid_offset = 16;
    let invalid_offset = valid_offset + contents.len() as u64;
    let mut invalid = encoded.to_vec();
    invalid[0] = 0;
    contents.extend_from_slice(&invalid);
    let (_asset, file) = TempAsset::create(&contents, valid_offset);

    let mut factory = StorageFactory::new_async(4).unwrap();
    let id = factory
        .create_queue(queue(Priority::Normal, 8, SourceType::File))
        .unwrap();
    let status = factory.create_status_array(1).unwrap();
    let request = |offset, size, tag| {
        StorageRequest::file(
            file.clone(),
            offset,
            encoded.len(),
            Compression::GDeflate,
            size,
        )
        .with_cancellation_tag(tag)
    };
    assert_eq!(
        factory.enqueue_request(id, request(valid_offset + 1, expected.len(), 0)),
        Err(StorageError::InvalidRequest(
            "compressed file offset is not 16-byte aligned"
        ))
    );
    factory
        .enqueue_request(id, request(valid_offset, expected.len(), 1))
        .unwrap();
    factory
        .enqueue_request(id, request(valid_offset, expected.len() + 1, 2))
        .unwrap();
    factory
        .enqueue_request(id, request(invalid_offset, expected.len(), 3))
        .unwrap();
    factory.enqueue_status(id, Arc::clone(&status), 0).unwrap();
    assert_eq!(factory.submit(id), Ok(4));

    // The full 64 MiB decoder reservation limits four workers to two GDeflate
    // jobs even though all three queued destinations are much smaller.
    assert_eq!(factory.in_flight_requests(), 2);
    assert_eq!(factory.query_queue(id).unwrap().submitted, 4);
    assert_eq!(factory.pending_output_bytes(), 3 * expected.len() + 1);
    assert_eq!(factory.pending_source_bytes(), 3 * encoded.len());
    assert_eq!(status.is_complete(0), Some(false));

    let size = expected.len();
    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (1, Ok(expected))
    );
    assert_eq!(factory.in_flight_requests(), 2);
    assert_eq!(factory.pending_output_bytes(), 2 * size + 1);
    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (2, Err(StorageFailure::SizeMismatch))
    );
    assert_eq!(factory.in_flight_requests(), 1);
    assert_eq!(factory.pending_output_bytes(), size);
    assert_eq!(
        take_request(Some(next_async(&mut factory))),
        (
            3,
            Err(StorageFailure::GDeflate(GDeflateError::InvalidHeader))
        )
    );
    assert_eq!(status.is_complete(0), Some(false));
    assert!(matches!(
        next_async(&mut factory),
        StorageCompletion::Status { queue, index: 0, failed: true } if queue == id
    ));
    assert_eq!(
        status.snapshot(0).unwrap().failure,
        Some(StorageFailure::SizeMismatch)
    );
    let record = factory.retrieve_error_record(id).unwrap();
    assert_eq!(record.failure_count, 2);
    assert_eq!(record.first_failure.unwrap().cancellation_tag, 2);
    assert_eq!(factory.in_flight_requests(), 0);
    assert_eq!(factory.pending_source_bytes(), 0);
    assert_eq!(factory.pending_output_bytes(), 0);
}
