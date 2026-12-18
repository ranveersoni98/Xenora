// SPDX-License-Identifier: GPL-3.0-or-later

//! Timing benchmarks for the decoded-request cache, ignored by default.
//!
//! Run both cases in release mode:
//! `cargo test -p xenora-streaming --release --test decode_cache_bench -- --ignored --nocapture`
//!
//! They use only the public storage API, so the same file measures the code
//! before and after a cache change. Wall times are one machine's numbers, not
//! a portability claim; the decode counts are the stable part.

use std::sync::Arc;
use std::time::{Duration, Instant};

use xenora_streaming::dstorage::{
    Compression, SourceType, StorageCompletion, StorageFactory, StorageQueueDesc, StorageRequest,
};
use xenora_streaming::queue::Priority;

/// A stored-block zlib stream is the only encoder this test can build without
/// a compression dependency; it still exercises the zlib init/inflate/end path.
fn zlib_stored(payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    for chunk in payload.chunks(u16::MAX as usize) {
        let len = u16::try_from(chunk.len()).expect("chunk fits");
        out.push(0);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.push(1);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(!0u16).to_le_bytes());
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in payload {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

const PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

fn payload_source(seed: usize) -> Arc<[u8]> {
    let payload: Vec<u8> = (0..PAYLOAD_BYTES)
        .map(|index| ((index + seed) % 251) as u8)
        .collect();
    Arc::from(zlib_stored(&payload).as_slice())
}

fn zlib_request(source: &Arc<[u8]>) -> StorageRequest {
    StorageRequest::memory(
        Arc::clone(source),
        0,
        source.len(),
        Compression::Zlib,
        PAYLOAD_BYTES,
    )
}

fn memory_queue(factory: &mut StorageFactory) -> xenora_streaming::dstorage::StorageQueueId {
    factory
        .create_queue(StorageQueueDesc {
            source_type: SourceType::Memory,
            capacity: 64,
            priority: Priority::Normal,
        })
        .unwrap()
}

fn poll_until(factory: &mut StorageFactory, mut observe: impl FnMut(&mut StorageFactory) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !observe(factory) {
        assert!(Instant::now() < deadline, "async work did not settle");
        std::thread::yield_now();
    }
}

#[test]
#[ignore = "timing benchmark"]
fn repeated_request_batch_timing() {
    const BATCHES: usize = 8;
    const PER_BATCH: usize = 32;
    let source = payload_source(0);
    let mut factory = StorageFactory::new();
    factory.set_decode_cache_budget(64 * 1024 * 1024);
    let queue = memory_queue(&mut factory);

    let start = Instant::now();
    for _ in 0..BATCHES {
        for _ in 0..PER_BATCH {
            factory
                .enqueue_request(queue, zlib_request(&source))
                .unwrap();
        }
        factory.submit(queue).unwrap();
        for _ in 0..PER_BATCH {
            match factory.process_next() {
                Some(StorageCompletion::Request { result, .. }) => {
                    result.unwrap();
                }
                other => panic!("unexpected completion: {other:?}"),
            }
        }
    }
    let elapsed = start.elapsed();
    let stats = factory.decode_cache_stats();
    let requests = BATCHES * PER_BATCH;
    println!(
        "repeated_request_batch_timing: {requests} requests of {PAYLOAD_BYTES} bytes ({BATCHES} batches of {PER_BATCH} identical requests): {elapsed:?} total, {:.1} us/request; hits {} misses {} evictions {}",
        elapsed.as_secs_f64() * 1e6 / requests as f64,
        stats.hits,
        stats.misses,
        stats.evictions,
    );
}

#[test]
#[ignore = "timing benchmark"]
fn single_flight_worker_timing() {
    const WORKERS: usize = 4;
    const ROUNDS: usize = 16;
    let mut factory = StorageFactory::new_async(WORKERS).unwrap();
    factory.set_decode_cache_budget(64 * 1024 * 1024);
    let queue = memory_queue(&mut factory);

    let start = Instant::now();
    let mut completed = 0usize;
    for round in 0..ROUNDS {
        // A distinct source per round defeats cross-round hits, so every
        // round measures whether the four workers share one decode.
        let source = payload_source(round);
        for _ in 0..WORKERS {
            factory
                .enqueue_request(queue, zlib_request(&source))
                .unwrap();
        }
        factory.submit(queue).unwrap();
        let before = completed;
        poll_until(&mut factory, |factory| {
            while let Some(completion) = factory.poll_next() {
                match completion {
                    StorageCompletion::Request { result, .. } => {
                        result.unwrap();
                        completed += 1;
                    }
                    other => panic!("unexpected completion: {other:?}"),
                }
            }
            completed >= before + WORKERS
        });
    }
    let elapsed = start.elapsed();
    let stats = factory.decode_cache_stats();
    let requests = ROUNDS * WORKERS;
    println!(
        "single_flight_worker_timing: {requests} identical requests over {WORKERS} workers ({ROUNDS} rounds): {elapsed:?} total, {:.1} us/request; hits {} misses {} evictions {}",
        elapsed.as_secs_f64() * 1e6 / requests as f64,
        stats.hits,
        stats.misses,
        stats.evictions,
    );
}
