// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent tests for the queued resolve/copy submission paths.
//!
//! `NativeCompute::phoenix_v368_resolve_rgba8_into_queued` and
//! `NativeCompute::phoenix_v370_copy_color_to_texture_queued` encode and commit
//! a command buffer on the shared queue and return without waiting; the
//! deferred wait is `xenora_metal::wait_and_check_command`. These tests check
//! the properties that deferral depends on:
//!
//! * a same-queue consumer observes the bytes the queued producer wrote;
//! * a destination is not reused before its previous consumer completed;
//! * a failed command surfaces as an error instead of being read as success;
//! * ordering holds across command buffers, and across queues with a
//!   dependency;
//! * CPU readback happens only after completion;
//! * the synchronous wrappers still block and return readable bytes;
//! * shutdown with an outstanding submission neither crashes nor frees the
//!   resources the GPU is still reading.
//!
//! The CPU-side tests drive a small FIFO/dependency model with real tracked
//! allocations; they prove the ordering and lifetime rules, not GPU execution.
//! The GPU tests are `#[ignore]`d because they need a native Metal device; run
//! them with:
//!
//! ```text
//! cargo test -p xenora-metal --test queued_submission_ordering -- --ignored
//! ```

// ---------------------------------------------------------------------------
// CPU-side model
// ---------------------------------------------------------------------------

mod cpu_model {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A destination/source allocation shared by queued commands. The drop
    /// counter is the evidence that no queued command still references it.
    #[derive(Clone)]
    pub struct Texture {
        pub id: usize,
        inner: Arc<TextureInner>,
    }

    struct TextureInner {
        bytes: Mutex<Vec<u8>>,
        valid: Mutex<bool>,
        dropped: Arc<AtomicUsize>,
    }

    impl Drop for TextureInner {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Texture {
        pub fn read(&self) -> Option<Vec<u8>> {
            if *self.inner.valid.lock().unwrap() {
                Some(self.inner.bytes.lock().unwrap().clone())
            } else {
                None
            }
        }

        fn write(&self, bytes: Vec<u8>) {
            *self.inner.bytes.lock().unwrap() = bytes;
            *self.inner.valid.lock().unwrap() = true;
        }

        fn invalidate(&self) {
            *self.inner.valid.lock().unwrap() = false;
        }
    }

    /// Where a queued read deposits its bytes, readable from the test.
    pub type Sink = Arc<Mutex<Option<Vec<u8>>>>;

    pub fn sink() -> Sink {
        Arc::new(Mutex::new(None))
    }

    pub fn take(sink: &Sink) -> Option<Vec<u8>> {
        sink.lock().unwrap().take()
    }

    pub enum Op {
        Write { dst: Texture, bytes: Vec<u8> },
        Read { src: Texture, sink: Sink },
        Fail { dst: Texture },
    }

    struct Submission {
        value: u64,
        queue: u8,
        op: Op,
        dependencies: Vec<u64>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Status {
        Pending,
        Completed,
        Failed,
    }

    /// How destination reuse is decided.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ReuseRule {
        /// Reusable as soon as the writing command completed (queued readers
        /// are not consulted).
        WriteOnly,
        /// Reusable only after the writer and every queued reader completed.
        CompletionSafe,
    }

    pub struct Model {
        dropped: Arc<AtomicUsize>,
        next_id: usize,
        submissions: Vec<Submission>,
        /// Every enqueued `(value, queue)`, kept after a command runs so a
        /// later same-queue command still sees its predecessors' outcome.
        history: Vec<(u64, u8)>,
        status: BTreeMap<u64, Status>,
        next_value: u64,
        /// Newest writer per texture.
        last_writer: BTreeMap<usize, u64>,
        /// Readers queued against each texture's current contents.
        live_readers: BTreeMap<usize, u64>,
    }

    impl Model {
        pub fn new() -> Self {
            Self::with_drop_counter(Arc::new(AtomicUsize::new(0)))
        }

        pub fn with_drop_counter(dropped: Arc<AtomicUsize>) -> Self {
            Self {
                dropped,
                next_id: 0,
                submissions: Vec::new(),
                history: Vec::new(),
                status: BTreeMap::new(),
                next_value: 1,
                last_writer: BTreeMap::new(),
                live_readers: BTreeMap::new(),
            }
        }

        pub fn dropped(&self) -> usize {
            self.dropped.load(Ordering::SeqCst)
        }

        pub fn texture(&mut self) -> Texture {
            let id = self.next_id;
            self.next_id += 1;
            Texture {
                id,
                inner: Arc::new(TextureInner {
                    bytes: Mutex::new(vec![0; 4]),
                    valid: Mutex::new(true),
                    dropped: Arc::clone(&self.dropped),
                }),
            }
        }

        pub fn enqueue(&mut self, queue: u8, op: Op, dependencies: &[u64]) -> u64 {
            let value = self.next_value;
            self.next_value += 1;
            match &op {
                Op::Write { dst, .. } | Op::Fail { dst } => {
                    self.last_writer.insert(dst.id, value);
                }
                Op::Read { src, .. } => {
                    *self.live_readers.entry(src.id).or_insert(0) += 1;
                }
            }
            self.submissions.push(Submission {
                value,
                queue,
                op,
                dependencies: dependencies.to_vec(),
            });
            self.history.push((value, queue));
            self.status.insert(value, Status::Pending);
            value
        }

        pub fn status(&self, value: u64) -> Status {
            self.status[&value]
        }

        /// Run one command. Same-queue predecessors must have finished first,
        /// and every explicit cross-queue dependency must have completed.
        pub fn complete(&mut self, value: u64) -> Result<(), String> {
            match self.status[&value] {
                Status::Completed => return Ok(()),
                Status::Failed => return Err("command failed".to_string()),
                Status::Pending => {}
            }
            let index = self
                .submissions
                .iter()
                .position(|submission| submission.value == value)
                .expect("enqueued command exists");
            let (queue, dependencies) = {
                let submission = &self.submissions[index];
                (submission.queue, submission.dependencies.clone())
            };
            for &(earlier, earlier_queue) in &self.history {
                if earlier_queue == queue && earlier < value {
                    match self.status[&earlier] {
                        Status::Completed => {}
                        Status::Failed => {
                            self.status.insert(value, Status::Failed);
                            return Err(format!("same-queue predecessor {earlier} failed"));
                        }
                        Status::Pending => {
                            return Err(format!(
                                "same-queue predecessor {earlier} has not completed"
                            ));
                        }
                    }
                }
            }
            for dependency in dependencies {
                match self.status[&dependency] {
                    Status::Completed => {}
                    Status::Failed => {
                        self.status.insert(value, Status::Failed);
                        return Err(format!("dependency {dependency} failed"));
                    }
                    Status::Pending => {
                        return Err(format!("dependency {dependency} has not completed"));
                    }
                }
            }
            let submission = self.submissions.remove(index);
            let result = match submission.op {
                Op::Write { dst, bytes } => {
                    dst.write(bytes);
                    Ok(())
                }
                Op::Read { src, sink } => {
                    *self.live_readers.get_mut(&src.id).unwrap() -= 1;
                    match src.read() {
                        Some(bytes) => {
                            *sink.lock().unwrap() = Some(bytes);
                            Ok(())
                        }
                        None => Err("source has no valid contents".to_string()),
                    }
                }
                Op::Fail { dst } => {
                    dst.invalidate();
                    Err("command failed".to_string())
                }
            };
            self.status.insert(
                value,
                if result.is_ok() {
                    Status::Completed
                } else {
                    Status::Failed
                },
            );
            result
        }

        /// Whether `texture` may be handed to another writer now.
        pub fn reuse_allowed(&self, texture: &Texture, rule: ReuseRule) -> bool {
            let writer_done = match self.last_writer.get(&texture.id) {
                None => true,
                Some(value) => self.status[value] == Status::Completed,
            };
            let readers_done = self.live_readers.get(&texture.id).copied().unwrap_or(0) == 0;
            match rule {
                ReuseRule::WriteOnly => writer_done,
                ReuseRule::CompletionSafe => writer_done && readers_done,
            }
        }

        /// CPU readback of a texture, only once its newest writer completed.
        pub fn readback(&self, texture: &Texture) -> Option<Vec<u8>> {
            match self.last_writer.get(&texture.id) {
                Some(value) if self.status[value] != Status::Completed => None,
                _ => texture.read(),
            }
        }

        /// What a synchronous wrapper does: drain everything, then read.
        pub fn blocking_read(&mut self, texture: &Texture) -> Result<Vec<u8>, String> {
            let last = self.next_value - 1;
            for value in 1..=last {
                if self.status[&value] == Status::Pending {
                    self.complete(value)?;
                }
            }
            self.readback(texture)
                .ok_or_else(|| "readback after completion had no bytes".to_string())
        }

        fn drain(&mut self) {
            let last = self.next_value - 1;
            for value in 1..=last {
                if self.status[&value] == Status::Pending {
                    let _ = self.complete(value);
                }
            }
        }
    }

    impl Drop for Model {
        fn drop(&mut self) {
            // Shutdown drains outstanding submissions before releasing the
            // resources they reference.
            self.drain();
            self.submissions.clear();
        }
    }
}

#[test]
fn same_queue_producer_then_consumer_observes_written_bytes() {
    use cpu_model::{Model, Op, sink, take};

    let mut model = Model::new();
    let dst = model.texture();
    let out = sink();
    let write = model.enqueue(
        0,
        Op::Write {
            dst: dst.clone(),
            bytes: vec![1, 2, 3, 4],
        },
        &[],
    );
    let read = model.enqueue(
        0,
        Op::Read {
            src: dst.clone(),
            sink: out.clone(),
        },
        &[],
    );

    // FIFO: the consumer cannot run before the producer on the same queue.
    assert_eq!(
        model.complete(read),
        Err("same-queue predecessor 1 has not completed".to_string())
    );
    assert_eq!(take(&out), None);

    model.complete(write).expect("producer completes");
    model.complete(read).expect("consumer completes");
    assert_eq!(take(&out), Some(vec![1, 2, 3, 4]));
}

#[test]
fn destination_reuse_waits_for_every_queued_consumer() {
    use cpu_model::{Model, Op, ReuseRule, sink, take};

    // Hazard first: reusing after the writer alone lets a queued read see the
    // newer contents.
    let mut hazard = Model::new();
    let dst = hazard.texture();
    let first_read = sink();
    let write_a = hazard.enqueue(
        0,
        Op::Write {
            dst: dst.clone(),
            bytes: vec![0xa; 4],
        },
        &[],
    );
    let read = hazard.enqueue(
        1,
        Op::Read {
            src: dst.clone(),
            sink: first_read.clone(),
        },
        &[],
    );
    hazard.complete(write_a).expect("first write");
    assert!(hazard.reuse_allowed(&dst, ReuseRule::WriteOnly));
    assert!(!hazard.reuse_allowed(&dst, ReuseRule::CompletionSafe));
    let write_b = hazard.enqueue(
        0,
        Op::Write {
            dst: dst.clone(),
            bytes: vec![0xb; 4],
        },
        &[],
    );
    hazard.complete(write_b).expect("second write");
    hazard.complete(read).expect("queued read");
    assert_eq!(
        take(&first_read),
        Some(vec![0xb; 4]),
        "reuse after the writer alone let the consumer observe newer texels"
    );

    // Completion-safe rule: the same sequence keeps the read on its own bytes.
    let mut safe = Model::new();
    let dst = safe.texture();
    let first_read = sink();
    let write_a = safe.enqueue(
        0,
        Op::Write {
            dst: dst.clone(),
            bytes: vec![0xa; 4],
        },
        &[],
    );
    let read = safe.enqueue(
        1,
        Op::Read {
            src: dst.clone(),
            sink: first_read.clone(),
        },
        &[],
    );
    safe.complete(write_a).expect("first write");
    assert!(!safe.reuse_allowed(&dst, ReuseRule::CompletionSafe));
    safe.complete(read).expect("queued read");
    assert!(safe.reuse_allowed(&dst, ReuseRule::CompletionSafe));
    assert_eq!(take(&first_read), Some(vec![0xa; 4]));
}

#[test]
fn failed_command_surfaces_and_is_not_read_as_success() {
    // A GPU command-buffer failure cannot be induced safely through the public
    // Metal API in a test (an out-of-bounds blit may fault the device rather
    // than report a clean error), so completion-error propagation is modeled
    // here; the GPU test covers the API-boundary refusal instead.
    use cpu_model::{Model, Op, Status, sink, take};

    let mut model = Model::new();
    let dst = model.texture();
    let out = sink();
    let fail = model.enqueue(0, Op::Fail { dst: dst.clone() }, &[]);
    let read = model.enqueue(
        0,
        Op::Read {
            src: dst.clone(),
            sink: out.clone(),
        },
        &[],
    );

    assert_eq!(model.complete(fail), Err("command failed".to_string()));
    assert_eq!(model.status(fail), Status::Failed);
    // The consumer must report the failure, not silently read stale bytes.
    assert_eq!(
        model.complete(read),
        Err("same-queue predecessor 1 failed".to_string())
    );
    assert_eq!(model.status(read), Status::Failed);
    assert_eq!(take(&out), None);
    assert_eq!(model.readback(&dst), None);
}

#[test]
fn cross_queue_consumer_waits_for_its_dependency() {
    use cpu_model::{Model, Op, sink, take};

    let mut model = Model::new();
    let shared = model.texture();
    let out = sink();
    let producer = model.enqueue(
        0,
        Op::Write {
            dst: shared.clone(),
            bytes: vec![9, 8, 7, 6],
        },
        &[],
    );
    let consumer = model.enqueue(
        1,
        Op::Read {
            src: shared.clone(),
            sink: out.clone(),
        },
        &[producer],
    );

    // Different queues: the consumer is only held back by the dependency.
    assert_eq!(
        model.complete(consumer),
        Err("dependency 1 has not completed".to_string())
    );
    assert_eq!(take(&out), None);

    model.complete(producer).expect("producer");
    model.complete(consumer).expect("consumer");
    assert_eq!(take(&out), Some(vec![9, 8, 7, 6]));
}

#[test]
fn cpu_readback_is_only_available_after_completion() {
    use cpu_model::{Model, Op};

    let mut model = Model::new();
    let dst = model.texture();
    let write = model.enqueue(
        0,
        Op::Write {
            dst: dst.clone(),
            bytes: vec![4, 3, 2, 1],
        },
        &[],
    );

    assert_eq!(model.readback(&dst), None, "read before completion");
    model.complete(write).expect("write completes");
    assert_eq!(model.readback(&dst), Some(vec![4, 3, 2, 1]));
}

#[test]
fn synchronous_wrapper_blocks_until_bytes_are_ready() {
    use cpu_model::{Model, Op};

    let mut model = Model::new();
    let dst = model.texture();
    model.enqueue(
        0,
        Op::Write {
            dst: dst.clone(),
            bytes: vec![5, 6, 7, 8],
        },
        &[],
    );
    // The wrapper drains the queue itself; the caller never waits manually.
    assert_eq!(model.blocking_read(&dst), Ok(vec![5, 6, 7, 8]));

    // A failed command is returned, not turned into bytes.
    let bad = model.texture();
    model.enqueue(0, Op::Fail { dst: bad.clone() }, &[]);
    assert_eq!(model.blocking_read(&bad), Err("command failed".to_string()));
}

#[test]
fn shutdown_drains_outstanding_submissions_before_releasing_resources() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use cpu_model::{Model, Op, sink, take};

    let dropped = Arc::new(AtomicUsize::new(0));
    let out = sink();
    {
        let mut model = Model::with_drop_counter(Arc::clone(&dropped));
        let dst = model.texture();
        model.enqueue(
            0,
            Op::Write {
                dst: dst.clone(),
                bytes: vec![1, 1, 1, 1],
            },
            &[],
        );
        model.enqueue(
            0,
            Op::Read {
                src: dst.clone(),
                sink: out.clone(),
            },
            &[],
        );
        model.enqueue(
            0,
            Op::Write {
                dst: dst.clone(),
                bytes: vec![2, 2, 2, 2],
            },
            &[],
        );
        // The host handle goes away while three submissions are outstanding.
        drop(dst);
        assert_eq!(model.dropped(), 0);
        // `model` drops here and drains the queue first.
    }
    assert_eq!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the texture was released exactly once, after every queued command"
    );
    // The queued read ran against the first write, in FIFO order.
    assert_eq!(take(&out), Some(vec![1, 1, 1, 1]));
}

// ---------------------------------------------------------------------------
// Native Metal tests (ignored: they need a GPU)
// ---------------------------------------------------------------------------

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod gpu {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_metal::{
        MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus,
        MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion,
        MTLResourceOptions, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
        MTLTextureType, MTLTextureUsage,
    };
    use xenora_metal::resources::PhoenixV16Msaa;
    use xenora_metal::{MetalError, NativeCompute, wait_and_check_command};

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

    fn shared_texture(
        gpu: &NativeCompute,
        width: usize,
        height: usize,
    ) -> Retained<ProtocolObject<dyn MTLTexture>> {
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::RGBA8Unorm,
                width,
                height,
                false,
            )
        };
        descriptor.setTextureType(MTLTextureType::Type2D);
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        gpu.device()
            .newTextureWithDescriptor(&descriptor)
            .expect("shared RGBA8 destination texture")
    }

    fn shared_buffer(gpu: &NativeCompute, bytes: usize) -> Retained<ProtocolObject<dyn MTLBuffer>> {
        gpu.device()
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
            .expect("shared readback buffer")
    }

    fn read_texture(
        texture: &ProtocolObject<dyn MTLTexture>,
        width: usize,
        height: usize,
    ) -> Vec<u8> {
        let row = width * 4;
        let mut out = vec![0u8; row * height];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: `out` is exactly one tightly packed RGBA8 image and the
        // region is the whole single-mip texture; the caller has already
        // established GPU completion.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(out.as_mut_ptr().cast::<c_void>()).expect("non-null readback"),
                row,
                region,
                0,
            );
        }
        out
    }

    fn read_buffer(buffer: &ProtocolObject<dyn MTLBuffer>, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        // SAFETY: the buffer holds at least `len` bytes and the relevant
        // commands completed before this read.
        unsafe {
            std::ptr::copy_nonoverlapping(
                buffer.contents().cast::<u8>().as_ptr(),
                out.as_mut_ptr(),
                len,
            );
        }
        out
    }

    fn msaa(gpu: &NativeCompute, color: [u8; 4]) -> PhoenixV16Msaa {
        let source = native(gpu.phoenix_v16_place_msaa(8, 8, 4, false, 4_194_304, None));
        native(gpu.phoenix_v18_clear_msaa(&source, Some(color), None, None));
        source
    }

    /// Encode a consumer that copies `texture` into `buffer` on the same shared
    /// queue, after every previously committed command buffer.
    fn blit_to_buffer(
        gpu: &NativeCompute,
        texture: &ProtocolObject<dyn MTLTexture>,
        buffer: &ProtocolObject<dyn MTLBuffer>,
        width: usize,
        height: usize,
    ) -> Retained<ProtocolObject<dyn MTLCommandBuffer>> {
        let command = gpu
            .queue()
            .commandBuffer()
            .expect("consumer command buffer");
        let encoder = command.blitCommandEncoder().expect("consumer blit encoder");
        // SAFETY: tightly packed RGBA8 texture and a buffer of the matching
        // size; both are live device objects.
        unsafe {
            encoder.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                texture,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize {
                    width,
                    height,
                    depth: 1,
                },
                buffer,
                0,
                width * 4,
                width * 4 * height,
            );
        }
        encoder.endEncoding();
        command.commit();
        command
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn queued_resolve_is_ordered_before_a_same_queue_consumer() {
        let gpu = context();
        let source = msaa(&gpu, [64, 128, 192, 255]);
        let expected = native(gpu.phoenix_v368_resolve_rgba8(&source));
        assert_eq!(expected, [64, 128, 192, 255].repeat(64));

        let dst = shared_texture(&gpu, 8, 8);
        let queued = native(gpu.phoenix_v368_resolve_rgba8_into_queued(&source, &dst));

        // No wait on the resolve: the consumer is ordered after it on the
        // shared queue, and its completion is what we wait for.
        let readback = shared_buffer(&gpu, 8 * 8 * 4);
        let consumer = blit_to_buffer(&gpu, &dst, &readback, 8, 8);
        native(wait_and_check_command(&consumer));

        assert_eq!(read_buffer(&readback, 8 * 8 * 4), expected);
        // The deferred wait on the producer now reports completion too.
        native(wait_and_check_command(&queued));
        assert_eq!(queued.status(), MTLCommandBufferStatus::Completed);
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn queued_copy_is_ordered_before_a_same_queue_consumer() {
        let gpu = context();
        let source = native(gpu.phoenix_v370_place_typed(17, 2, 1, false, 65_536, None, 28, 1));
        let pattern: Vec<u8> = (0..17 * 2 * 4).map(|i| (i * 7 % 251) as u8).collect();
        native(gpu.phoenix_v370_write_bgra(&source, &pattern));
        let expected = native(gpu.phoenix_v370_read_color(&source));
        assert_eq!(expected.len(), 17 * 2 * 4);
        assert_eq!(&expected[..4], &pattern[..4]);
        assert_ne!(&expected[..4], &expected[4..8], "pattern is not constant");

        let dst = shared_texture(&gpu, 17, 2);
        let queued = native(gpu.phoenix_v370_copy_color_to_texture_queued(&source, &dst));

        let readback = shared_buffer(&gpu, 17 * 2 * 4);
        let consumer = blit_to_buffer(&gpu, &dst, &readback, 17, 2);
        native(wait_and_check_command(&consumer));

        assert_eq!(read_buffer(&readback, 17 * 2 * 4), expected);
        native(wait_and_check_command(&queued));
        assert_eq!(queued.status(), MTLCommandBufferStatus::Completed);
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn queued_destination_reuse_across_command_buffers_keeps_order() {
        let gpu = context();
        let first = msaa(&gpu, [64, 128, 192, 255]);
        let second = msaa(&gpu, [10, 20, 30, 255]);
        let expected_first = native(gpu.phoenix_v368_resolve_rgba8(&first));
        let expected_second = native(gpu.phoenix_v368_resolve_rgba8(&second));
        assert_ne!(expected_first, expected_second);

        let dst = shared_texture(&gpu, 8, 8);
        let first_readback = shared_buffer(&gpu, 8 * 8 * 4);
        let second_readback = shared_buffer(&gpu, 8 * 8 * 4);

        // Same destination, two queued writers, a consumer after each. No wait
        // between them: FIFO ordering must keep each consumer on its own bytes.
        let first_write = native(gpu.phoenix_v368_resolve_rgba8_into_queued(&first, &dst));
        let first_consumer = blit_to_buffer(&gpu, &dst, &first_readback, 8, 8);
        let second_write = native(gpu.phoenix_v368_resolve_rgba8_into_queued(&second, &dst));
        let second_consumer = blit_to_buffer(&gpu, &dst, &second_readback, 8, 8);

        native(wait_and_check_command(&first_consumer));
        assert_eq!(read_buffer(&first_readback, 8 * 8 * 4), expected_first);
        native(wait_and_check_command(&second_consumer));
        assert_eq!(read_buffer(&second_readback, 8 * 8 * 4), expected_second);

        native(wait_and_check_command(&first_write));
        native(wait_and_check_command(&second_write));
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn queued_copy_destination_outlives_the_host_handle() {
        let gpu = context();
        let source = native(gpu.phoenix_v370_place_typed(16, 4, 1, false, 65_536, None, 28, 1));
        native(gpu.phoenix_v18_clear_msaa(&source, Some([3, 5, 7, 9]), None, None));
        let expected = native(gpu.phoenix_v370_read_color(&source));

        let dst = shared_texture(&gpu, 16, 4);
        let readback = shared_buffer(&gpu, 16 * 4 * 4);
        native(gpu.phoenix_v370_copy_color_to_texture_queued(&source, &dst));
        let consumer = blit_to_buffer(&gpu, &dst, &readback, 16, 4);
        // Give up the host handle while both command buffers may still read
        // the destination; they must retain it until completion.
        drop(dst);
        native(wait_and_check_command(&consumer));
        assert_eq!(read_buffer(&readback, 16 * 4 * 4), expected);
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn queued_resolve_rejects_a_mismatched_destination_without_writing() {
        let gpu = context();
        let source = msaa(&gpu, [1, 2, 3, 255]);
        let short = shared_texture(&gpu, 8, 4);

        let before = read_texture(&short, 8, 4);
        let error = gpu
            .phoenix_v368_resolve_rgba8_into_queued(&source, &short)
            .expect_err("mismatched destination must be refused");
        assert_eq!(error.operation, "V36.8 resolve");
        assert!(
            error.detail.contains("destination"),
            "unexpected detail: {}",
            error.detail
        );

        // No resolve was submitted, so the destination keeps its contents.
        assert_eq!(read_texture(&short, 8, 4), before);
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn synchronous_resolve_and_copy_block_until_bytes_are_readable() {
        let gpu = context();
        let source = msaa(&gpu, [64, 128, 192, 255]);
        let expected = [64u8, 128, 192, 255].repeat(64);

        let dst = shared_texture(&gpu, 8, 8);
        native(gpu.phoenix_v368_resolve_rgba8_into(&source, &dst));
        assert_eq!(read_texture(&dst, 8, 8), expected);

        let single = native(gpu.phoenix_v370_place_typed(8, 8, 1, false, 65_536, None, 28, 1));
        native(gpu.phoenix_v18_clear_msaa(&single, Some([4, 8, 12, 16]), None, None));
        let copied_expected = native(gpu.phoenix_v370_read_color(&single));
        let copy_dst = shared_texture(&gpu, 8, 8);
        native(gpu.phoenix_v370_copy_color_to_texture(&single, &copy_dst));
        assert_eq!(read_texture(&copy_dst, 8, 8), copied_expected);
    }

    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test queued_submission_ordering -- --ignored"]
    fn shutdown_with_an_outstanding_queued_submission_completes() {
        let gpu = context();
        let source = native(gpu.phoenix_v370_place_typed(8, 8, 1, false, 65_536, None, 28, 1));
        native(gpu.phoenix_v18_clear_msaa(&source, Some([11, 22, 33, 44]), None, None));
        let expected = native(gpu.phoenix_v370_read_color(&source));
        let dst = shared_texture(&gpu, 8, 8);
        let queued = native(gpu.phoenix_v370_copy_color_to_texture_queued(&source, &dst));

        // Tear the context down while the copy is still in flight. The
        // command buffer retains what it needs; the deferred wait must still
        // complete and the destination must still hold exact bytes.
        drop(gpu);
        native(wait_and_check_command(&queued));
        assert_eq!(read_texture(&dst, 8, 8), expected);
        // Keep the source alive until after the wait above.
        drop(source);
    }
}
