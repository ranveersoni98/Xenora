// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic overlapping-submission tests for resource lifetime.
//!
//! Two submissions may touch the same buffer or texture while both are
//! queued. The submission bookkeeping must keep that resource alive until
//! every queued read has been paid by its fence value, even when the values
//! complete out of order or a fence epoch rewinds before an earlier value
//! lands.
//!
//! The CPU-side tests drive the real [`FenceEpochChain`] planning logic with
//! a fake shared event; they prove the wait/epoch bookkeeping, not GPU
//! execution. The GPU test is `#[ignore]`d because it needs a native Metal
//! device.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use xenora_metal::timeline::{FenceEpochChain, TimelineSharedEvent};

/// Stand-in for a shared event: a plain counter, exactly as the timeline
/// module's own unit tests use. It proves planning only.
#[derive(Clone, Debug)]
struct FakeEvent(Arc<AtomicU64>);

impl FakeEvent {
    fn new(value: u64) -> Self {
        Self(Arc::new(AtomicU64::new(value)))
    }
}

impl TimelineSharedEvent for FakeEvent {
    fn signaled_value(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    fn set_signaled_value(&self, value: u64) {
        self.0.store(value, Ordering::SeqCst);
    }
}

/// A resource shared by queued submissions. Its `Drop` count is the evidence
/// that no queued read still references it.
struct SharedResource {
    dropped: Arc<AtomicUsize>,
}

impl SharedResource {
    fn new(dropped: &Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            dropped: Arc::clone(dropped),
        })
    }
}

impl Drop for SharedResource {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

/// One queued read: the fence value it will observe and the resource it
/// keeps alive until that value is paid.
struct QueuedRead {
    value: u64,
    _resource: Arc<SharedResource>,
}

#[test]
fn a_rewound_epoch_keeps_a_queued_read_alive_until_its_value_is_paid() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut chain = FenceEpochChain::new(FakeEvent::new(0), 0);

    // A read at value 2 is queued and holds the only reference to the
    // resource; the host handle is already gone.
    let mut queued = vec![QueuedRead {
        value: 2,
        _resource: SharedResource::new(&dropped),
    }];
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    // The producer plans value 2...
    let first = chain
        .encode_signal(2, || Some(FakeEvent::new(0)))
        .expect("signal 2");
    assert_eq!(first.len(), 1);

    // ...and a consumer that is encoded before it lands registers a wait for
    // 2 on the active epoch.
    assert!(chain.encode_wait(2).is_some());

    // Before either lands, a new cycle rewinds to value 1. The waiter for
    // 2 belongs to the superseded epoch and must be carried, not lost.
    let second = chain
        .encode_signal(1, || Some(FakeEvent::new(0)))
        .expect("signal 1");
    assert_eq!(second.len(), 1);
    for (event, raw) in &second {
        event.set_signaled_value(*raw);
    }

    // Value 1 landing does not satisfy the queued read at 2.
    assert!(!chain.wait_satisfied(2));
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "resource released while a queued read still needs it"
    );

    // A later signal at 2 must pay both the live epoch and the carried
    // waiter on the superseded event.
    let third = chain
        .encode_signal(2, || Some(FakeEvent::new(0)))
        .expect("signal 2 again");
    assert_eq!(
        third.len(),
        2,
        "the carried waiter was not signaled: {third:?}"
    );
    for (event, raw) in &third {
        event.set_signaled_value(*raw);
    }
    assert!(chain.wait_satisfied(2));

    // Only now may the submission table retire the read.
    queued.retain(|read| !chain.wait_satisfied(read.value));
    assert!(queued.is_empty());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[test]
fn a_shared_resource_outlives_every_queue_that_reads_it() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut compute = FenceEpochChain::new(FakeEvent::new(0), 0);
    let mut copy = FenceEpochChain::new(FakeEvent::new(0), 0);

    // Both queues queued a read of the same resource at their value 1.
    let resource = SharedResource::new(&dropped);
    let mut compute_read = Some(QueuedRead {
        value: 1,
        _resource: Arc::clone(&resource),
    });
    let mut copy_read = Some(QueuedRead {
        value: 1,
        _resource: resource,
    });

    // The copy queue completes first.
    let copy_signal = copy
        .encode_signal(1, || Some(FakeEvent::new(0)))
        .expect("copy signal");
    for (event, raw) in &copy_signal {
        event.set_signaled_value(*raw);
    }
    assert!(copy.wait_satisfied(1));
    drop(copy_read.take());
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "resource released while the compute read is still queued"
    );

    // The compute queue completes later; only then is the resource free.
    let compute_signal = compute
        .encode_signal(1, || Some(FakeEvent::new(0)))
        .expect("compute signal");
    for (event, raw) in &compute_signal {
        event.set_signaled_value(*raw);
    }
    assert!(compute.wait_satisfied(1));
    drop(compute_read.take());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod gpu {
    use std::ffi::c_void;
    use std::mem::size_of_val;
    use std::ptr::NonNull;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_metal::{
        MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLDevice,
        MTLResourceOptions,
    };
    use xenora_metal::{MetalError, MetalTimelineQueue, NativeCompute};

    fn context() -> NativeCompute {
        NativeCompute::new().expect("native Metal device and queue")
    }

    fn native<T>(result: Result<T, MetalError>) -> T {
        result.unwrap_or_else(|error| {
            if error.is_capability_unavailable() {
                panic!(
                    "CAPABILITY UNAVAILABLE on this device, not an implementation failure: {error}"
                );
            }
            panic!("IMPLEMENTATION FAILURE: {error}");
        })
    }

    fn error(operation: &'static str, detail: impl Into<String>) -> MetalError {
        MetalError {
            operation,
            detail: detail.into(),
        }
    }

    fn buffer_with_words(
        device: &ProtocolObject<dyn MTLDevice>,
        words: &[u32],
    ) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, MetalError> {
        let bytes = NonNull::from(words).cast::<c_void>();
        // SAFETY: Metal copies exactly size_of_val(words) initialized bytes
        // before returning. Shared storage permits exact CPU readback after
        // completion.
        unsafe {
            device.newBufferWithBytes_length_options(
                bytes,
                size_of_val(words),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| error("newBufferWithBytes", "shared buffer allocation failed"))
    }

    fn empty_buffer(
        device: &ProtocolObject<dyn MTLDevice>,
        bytes: usize,
    ) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, MetalError> {
        device
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| error("newBufferWithLength", "shared buffer allocation failed"))
    }

    fn read_words(buffer: &ProtocolObject<dyn MTLBuffer>, words: &mut [u32]) {
        // SAFETY: called only after the relevant timeline completion; the
        // buffer is shared and at least words.len() * 4 bytes.
        unsafe {
            buffer
                .contents()
                .cast::<u32>()
                .as_ptr()
                .copy_to_nonoverlapping(words.as_mut_ptr(), words.len());
        }
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --features gpu-tests --test concurrent_submission_lifetime -- --ignored"]
    fn overlapping_command_buffers_share_a_buffer_and_complete_out_of_order() {
        const BYTES: usize = 16;

        let metal = context();
        let device = metal.device();
        let timeline = native(metal.new_timeline_scheduler());
        let source = native(buffer_with_words(device, &[11, 22, 33, 44]));
        let shared = native(empty_buffer(device, BYTES));
        let first_readback = native(empty_buffer(device, BYTES));
        let second_readback = native(empty_buffer(device, BYTES));

        // Producer: fill `shared` from `source` on the compute queue.
        let producer = native(
            timeline.submit(MetalTimelineQueue::Compute, &[], |command| {
                let encoder = command.blitCommandEncoder().ok_or_else(|| {
                    error("blitCommandEncoder", "producer encoder creation failed")
                })?;
                // SAFETY: both shared buffers are live device objects of BYTES.
                unsafe {
                    encoder.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                        &source, 0, &shared, 0, BYTES,
                    );
                }
                encoder.endEncoding();
                Ok(())
            }),
        );

        // Two consumers on different queues read the same `shared` buffer.
        // They depend only on the producer, so they may run concurrently.
        let dependency = producer.dependency();
        let first_consumer =
            native(
                timeline.submit(MetalTimelineQueue::Copy, &[dependency], |command| {
                    let encoder = command.blitCommandEncoder().ok_or_else(|| {
                        error(
                            "blitCommandEncoder",
                            "first consumer encoder creation failed",
                        )
                    })?;
                    // SAFETY: both shared buffers are live device objects of BYTES.
                    unsafe {
                        encoder.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                            &shared,
                            0,
                            &first_readback,
                            0,
                            BYTES,
                        );
                    }
                    encoder.endEncoding();
                    Ok(())
                }),
            );
        let second_consumer =
            native(
                timeline.submit(MetalTimelineQueue::Render, &[dependency], |command| {
                    let encoder = command.blitCommandEncoder().ok_or_else(|| {
                        error(
                            "blitCommandEncoder",
                            "second consumer encoder creation failed",
                        )
                    })?;
                    // SAFETY: both shared buffers are live device objects of BYTES.
                    unsafe {
                        encoder.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                            &shared,
                            0,
                            &second_readback,
                            0,
                            BYTES,
                        );
                    }
                    encoder.endEncoding();
                    Ok(())
                }),
            );

        // The host gives up its handle while all three command buffers may
        // still read `shared`. Their retained references must keep it alive.
        drop(shared);

        // Collect in reverse submission order: the last consumer first, then
        // the first consumer, then the producer.
        let second_completion = native(timeline.wait(second_consumer));
        let first_completion = native(timeline.wait(first_consumer));
        let producer_completion = native(timeline.wait(producer));
        assert_eq!(second_completion.queue, MetalTimelineQueue::Render);
        assert_eq!(first_completion.queue, MetalTimelineQueue::Copy);
        assert_eq!(producer_completion.queue, MetalTimelineQueue::Compute);

        let mut first_words = [0u32; 4];
        let mut second_words = [0u32; 4];
        read_words(&first_readback, &mut first_words);
        read_words(&second_readback, &mut second_words);
        assert_eq!(first_words, [11, 22, 33, 44]);
        assert_eq!(second_words, [11, 22, 33, 44]);
        assert_eq!(timeline.tracked(), 0);
    }
}
