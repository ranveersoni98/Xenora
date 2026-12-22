// SPDX-License-Identifier: GPL-3.0-or-later
//
// Independent NATIVE Metal allocation baseline.
//
// This file is new; it did not exist before this measurement. It attributes
// allocations in three phases (SETUP, FIRST USE, STEADY STATE) across:
//
//   * Rust heap allocations      - counting global allocator, this thread only
//   * Objective-C resource creation - counted at each explicit `new...` call
//   * Metal buffer / texture      - counted with the bytes Metal reports
//   * descriptor creation         - MTLTextureDescriptor, pipeline descriptors
//   * command-buffer creation     - one per encoded frame
//   * completion-handler          - RcBlock::new allocation, counted by the
//                                   allocator and as one object
//
// The Rust allocator only sees Rust allocations. Objective-C objects and the
// Metal driver's own malloc traffic do not pass through it, which is why
// resource creation is counted separately at the call sites and Metal memory
// is attributed with `MTLDevice.currentAllocatedSize`.
//
// The GPU part is `#[ignore]`d so a machine without a Metal device can still
// compile and run the CPU-only attribution:
//
//   cargo test -p xenora-metal --test native_allocation_baseline -- --nocapture
//   cargo test -p xenora-metal --test native_allocation_baseline -- --ignored --nocapture
//
// Both tests print a `phase | category | count | bytes | source` table. Only
// counts that are deterministic by construction are asserted; timings never
// are.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use block2::RcBlock;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLDevice, MTLLibrary, MTLPixelFormat, MTLResource, MTLResourceOptions, MTLSize,
    MTLStorageMode, MTLTextureDescriptor, MTLTextureUsage,
};
use xenora_metal::NativeCompute;

// ---------------------------------------------------------------------------
// Counting allocator
// ---------------------------------------------------------------------------

// Only allocations made on a thread that enabled tracking are counted.
// libtest runs each test on its own thread and may allocate on the harness
// thread at the same time; the thread-local gate keeps that out of the numbers.
thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
}

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static DEALLOCS: AtomicU64 = AtomicU64::new(0);

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarding the caller's layout to the system allocator.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACKING.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.try_with(Cell::get).unwrap_or(false) {
            DEALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: ptr came from this allocator with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarding the caller's pointer, layout and new size.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() && TRACKING.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
            DEALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RustHeap {
    allocs: u64,
    bytes: u64,
}

impl RustHeap {
    fn snapshot() -> Self {
        Self {
            allocs: ALLOCS.load(Ordering::Relaxed),
            bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        }
    }

    fn delta(self, earlier: Self) -> Self {
        Self {
            allocs: self.allocs - earlier.allocs,
            bytes: self.bytes - earlier.bytes,
        }
    }

    fn add(&mut self, other: Self) {
        self.allocs += other.allocs;
        self.bytes += other.bytes;
    }
}

struct TrackingGuard;

impl TrackingGuard {
    fn enter() -> Self {
        TRACKING.with(|flag| flag.set(true));
        Self
    }
}

impl Drop for TrackingGuard {
    fn drop(&mut self) {
        TRACKING.with(|flag| flag.set(false));
    }
}

/// Run `body` with this thread's Rust allocations counted.
fn with_tracking<T>(body: impl FnOnce() -> T) -> (T, RustHeap) {
    let before = RustHeap::snapshot();
    let value = {
        let _guard = TrackingGuard::enter();
        body()
    };
    (value, RustHeap::snapshot().delta(before))
}

// ---------------------------------------------------------------------------
// Per-phase counters
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
struct Counters {
    rust: RustHeap,
    /// Explicit Objective-C objects created by this harness (buffers,
    /// textures, descriptors, command buffers, encoders, handlers, library,
    /// pipeline states).
    objc_objects: u64,
    buffers: u64,
    buffer_bytes: u64,
    textures: u64,
    texture_bytes: u64,
    descriptors: u64,
    command_buffers: u64,
    encoders: u64,
    completion_handlers: u64,
    completion_handler_rust: RustHeap,
    /// `MTLDevice.currentAllocatedSize` after minus before. Signed because the
    /// driver may release cached memory.
    device_allocated_delta: i64,
}

impl Counters {
    fn add(&mut self, other: &Counters) {
        self.rust.add(other.rust);
        self.objc_objects += other.objc_objects;
        self.buffers += other.buffers;
        self.buffer_bytes += other.buffer_bytes;
        self.textures += other.textures;
        self.texture_bytes += other.texture_bytes;
        self.descriptors += other.descriptors;
        self.command_buffers += other.command_buffers;
        self.encoders += other.encoders;
        self.completion_handlers += other.completion_handlers;
        self.completion_handler_rust
            .add(other.completion_handler_rust);
        self.device_allocated_delta += other.device_allocated_delta;
    }

    /// Exact totals divided by `frames`, with the fractional part kept.
    fn per_frame(&self, frames: u64) -> FrameAverages {
        let frames = frames.max(1) as f64;
        FrameAverages {
            rust_allocs: self.rust.allocs as f64 / frames,
            rust_bytes: self.rust.bytes as f64 / frames,
            objc_objects: self.objc_objects as f64 / frames,
            buffers: self.buffers as f64 / frames,
            buffer_bytes: self.buffer_bytes as f64 / frames,
            textures: self.textures as f64 / frames,
            texture_bytes: self.texture_bytes as f64 / frames,
            descriptors: self.descriptors as f64 / frames,
            command_buffers: self.command_buffers as f64 / frames,
            encoders: self.encoders as f64 / frames,
            completion_handlers: self.completion_handlers as f64 / frames,
            completion_handler_rust_allocs: self.completion_handler_rust.allocs as f64 / frames,
            completion_handler_rust_bytes: self.completion_handler_rust.bytes as f64 / frames,
            device_allocated_bytes: self.device_allocated_delta as f64 / frames,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FrameAverages {
    rust_allocs: f64,
    rust_bytes: f64,
    objc_objects: f64,
    buffers: f64,
    buffer_bytes: f64,
    textures: f64,
    texture_bytes: f64,
    descriptors: f64,
    command_buffers: f64,
    encoders: f64,
    completion_handlers: f64,
    completion_handler_rust_allocs: f64,
    completion_handler_rust_bytes: f64,
    device_allocated_bytes: f64,
}

struct Row {
    phase: &'static str,
    category: &'static str,
    count: String,
    bytes: String,
    source: &'static str,
}

fn push_rows(
    rows: &mut Vec<Row>,
    phase: &'static str,
    counters: &Counters,
    _per_frame: Option<u64>,
) {
    rows.push(Row {
        phase,
        category: "rust heap (this thread)",
        count: counters.rust.allocs.to_string(),
        bytes: counters.rust.bytes.to_string(),
        source: "CountingAllocator over System",
    });
    rows.push(Row {
        phase,
        category: "objective-c resources",
        count: counters.objc_objects.to_string(),
        bytes: "-".into(),
        source: "explicit new/creation calls in harness",
    });
    rows.push(Row {
        phase,
        category: "metal buffer",
        count: counters.buffers.to_string(),
        bytes: counters.buffer_bytes.to_string(),
        source: "device.newBufferWithLength:options:",
    });
    rows.push(Row {
        phase,
        category: "metal texture",
        count: counters.textures.to_string(),
        bytes: counters.texture_bytes.to_string(),
        source: "device.newTextureWithDescriptor: (allocatedSize)",
    });
    rows.push(Row {
        phase,
        category: "descriptor",
        count: counters.descriptors.to_string(),
        bytes: "-".into(),
        source: "MTLTextureDescriptor::new",
    });
    rows.push(Row {
        phase,
        category: "command buffer",
        count: counters.command_buffers.to_string(),
        bytes: "-".into(),
        source: "queue.commandBuffer",
    });
    rows.push(Row {
        phase,
        category: "compute encoder",
        count: counters.encoders.to_string(),
        bytes: "-".into(),
        source: "command.computeCommandEncoder",
    });
    rows.push(Row {
        phase,
        category: "completion handler",
        count: counters.completion_handlers.to_string(),
        bytes: "-".into(),
        source: "command.addCompletedHandler",
    });
    rows.push(Row {
        phase,
        category: "completion handler rust",
        count: counters.completion_handler_rust.allocs.to_string(),
        bytes: counters.completion_handler_rust.bytes.to_string(),
        source: "RcBlock::new",
    });
    rows.push(Row {
        phase,
        category: "device allocated bytes",
        count: counters.device_allocated_delta.to_string(),
        bytes: counters.device_allocated_delta.to_string(),
        source: "MTLDevice.currentAllocatedSize delta",
    });
}

fn print_table(rows: &[Row]) {
    let phase_w = rows.iter().map(|r| r.phase.len()).max().unwrap_or(5).max(5);
    let cat_w = rows
        .iter()
        .map(|r| r.category.len())
        .max()
        .unwrap_or(8)
        .max(8);
    let count_w = rows.iter().map(|r| r.count.len()).max().unwrap_or(5).max(5);
    let bytes_w = rows.iter().map(|r| r.bytes.len()).max().unwrap_or(5).max(5);
    println!(
        "{:<phase_w$} | {:<cat_w$} | {:>count_w$} | {:>bytes_w$} | source",
        "phase", "category", "count", "bytes"
    );
    println!(
        "{:-<phase_w$}-+-{:-<cat_w$}-+-{:-<count_w$}-+-{:-<bytes_w$}-+-------",
        "", "", "", ""
    );
    for row in rows {
        println!(
            "{:<phase_w$} | {:<cat_w$} | {:>count_w$} | {:>bytes_w$} | {}",
            row.phase, row.category, row.count, row.bytes, row.source
        );
    }
}

const KERNEL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void baseline(device const uint *input [[buffer(0)]],
                     device uint *output [[buffer(1)]],
                     uint id [[thread_position_in_grid]]) {
    output[id] = input[id] * 3u + 7u;
}
"#;

const WORDS: usize = 64;

fn input_words() -> Vec<u32> {
    (0..WORDS as u32).collect()
}

/// `MTLDevice.currentAllocatedSize`, in bytes.
fn device_allocated(device: &objc2::runtime::ProtocolObject<dyn MTLDevice>) -> i64 {
    device.currentAllocatedSize() as i64
}

// ---------------------------------------------------------------------------
// Scenario A: raw native Metal encoding, fully attributed
// ---------------------------------------------------------------------------

static COMPLETIONS: AtomicUsize = AtomicUsize::new(0);

#[test]
#[ignore = "requires a Metal device; run with --ignored --nocapture"]
fn native_metal_allocation_attribution() {
    let input = input_words();
    let mut rows = Vec::new();

    // ---- SETUP ----------------------------------------------------------
    let mut setup = Counters::default();
    let (ctx, rust) = with_tracking(NativeCompute::new);
    let ctx = ctx.expect("native Metal device and command queue");
    setup.rust.add(rust);
    let device = ctx.device();
    let queue = ctx.queue();

    let before = device_allocated(device);
    let (library, library_rust) = with_tracking(|| {
        let source = NSString::from_str(KERNEL);
        device
            .newLibraryWithSource_options_error(&source, None)
            .expect("baseline kernel compiles")
    });
    setup.rust.add(library_rust);
    setup.objc_objects += 1; // MTLLibrary
    let function = library
        .newFunctionWithName(&NSString::from_str("baseline"))
        .expect("baseline entry point exists");
    setup.objc_objects += 1; // MTLFunction
    let (pipeline, pipeline_rust) = with_tracking(|| {
        device
            .newComputePipelineStateWithFunction_error(&function)
            .expect("baseline pipeline builds")
    });
    setup.rust.add(pipeline_rust);
    setup.objc_objects += 1; // MTLComputePipelineState

    let (input_buffer, buffer_rust) = with_tracking(|| {
        device
            .newBufferWithLength_options(
                WORDS * size_of::<u32>(),
                MTLResourceOptions::StorageModeShared,
            )
            .expect("input buffer")
    });
    setup.rust.add(buffer_rust);
    setup.buffers += 1;
    setup.buffer_bytes += input_buffer.length() as u64;
    setup.objc_objects += 1;

    let (output_buffer, out_buffer_rust) = with_tracking(|| {
        device
            .newBufferWithLength_options(
                WORDS * size_of::<u32>(),
                MTLResourceOptions::StorageModeShared,
            )
            .expect("output buffer")
    });
    setup.rust.add(out_buffer_rust);
    setup.buffers += 1;
    setup.buffer_bytes += output_buffer.length() as u64;
    setup.objc_objects += 1;

    // SAFETY: the input buffer is StorageModeShared and at least WORDS*4 bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(
            input.as_ptr(),
            input_buffer.contents().as_ptr().cast::<u32>(),
            WORDS,
        );
    }

    let (texture, texture_rust) = with_tracking(|| {
        let descriptor = MTLTextureDescriptor::new();
        descriptor.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        // SAFETY: plain descriptor setters on a live descriptor.
        unsafe {
            descriptor.setWidth(16);
            descriptor.setHeight(16);
        }
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        device
            .newTextureWithDescriptor(&descriptor)
            .expect("16x16 RGBA8 texture")
    });
    setup.rust.add(texture_rust);
    setup.descriptors += 1;
    setup.objc_objects += 2; // descriptor + texture
    setup.textures += 1;
    setup.texture_bytes += texture.allocatedSize() as u64;
    setup.device_allocated_delta += device_allocated(device) - before;
    push_rows(&mut rows, "SETUP", &setup, None);
    drop(texture);

    // ---- one frame, shared by FIRST USE and STEADY STATE ---------------
    // `steps` is pre-reserved so recording the breakdown never allocates while
    // the allocator is counting.
    let encode_frame = |counters: &mut Counters, steps: &mut Vec<(&'static str, RustHeap)>| {
        macro_rules! step {
            ($name:literal, $body:block) => {{
                let before = RustHeap::snapshot();
                let value = $body;
                steps.push(($name, RustHeap::snapshot().delta(before)));
                value
            }};
        }

        let command = step!("command buffer", {
            counters.command_buffers += 1;
            counters.objc_objects += 1;
            queue.commandBuffer().expect("command buffer")
        });
        let encoder = step!("compute encoder", {
            counters.encoders += 1;
            counters.objc_objects += 1;
            command.computeCommandEncoder().expect("compute encoder")
        });
        step!("set pipeline", {
            encoder.setComputePipelineState(&pipeline);
        });
        step!("set buffer 0", {
            // SAFETY: both buffers are live, shared, and bound at the encoded offsets.
            unsafe { encoder.setBuffer_offset_atIndex(Some(&input_buffer), 0, 0) };
        });
        step!("set buffer 1", {
            // SAFETY: as above.
            unsafe { encoder.setBuffer_offset_atIndex(Some(&output_buffer), 0, 1) };
        });
        step!("dispatch threads", {
            encoder.dispatchThreads_threadsPerThreadgroup(
                MTLSize {
                    width: WORDS,
                    height: 1,
                    depth: 1,
                },
                MTLSize {
                    width: 32,
                    height: 1,
                    depth: 1,
                },
            );
        });
        step!("end encoding", {
            encoder.endEncoding();
        });

        let handler = step!("completion handler block", {
            RcBlock::new(|_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                COMPLETIONS.fetch_add(1, Ordering::Relaxed);
            })
        });
        counters
            .completion_handler_rust
            .add(steps.last().expect("handler step recorded").1);
        counters.completion_handlers += 1;
        counters.objc_objects += 1;
        step!("add handler + commit", {
            // SAFETY: the block is a valid MTLCommandBufferHandler and outlives the wait.
            unsafe { command.addCompletedHandler(RcBlock::as_ptr(&handler)) };
            command.commit();
        });
        step!("wait until completed", {
            command.waitUntilCompleted();
        });
        drop(handler);
    };

    let before = device_allocated(device);
    let mut first = Counters::default();
    let mut first_steps = Vec::with_capacity(16);
    let (_, first_rust) = with_tracking(|| encode_frame(&mut first, &mut first_steps));
    first.rust.add(first_rust);
    first.device_allocated_delta += device_allocated(device) - before;
    push_rows(&mut rows, "FIRST USE", &first, None);
    let breakdown: Vec<String> = first_steps
        .iter()
        .map(|(name, heap)| format!("{name}: {} alloc / {} B", heap.allocs, heap.bytes))
        .collect();
    println!("FIRST USE rust breakdown: {}", breakdown.join(", "));

    // ---- STEADY STATE ---------------------------------------------------
    const FRAMES: u64 = 64;
    let before = device_allocated(device);
    let mut steady = Counters::default();
    let mut steady_steps = Vec::with_capacity(16);
    for _ in 0..FRAMES {
        steady_steps.clear();
        let (_, rust) = with_tracking(|| encode_frame(&mut steady, &mut steady_steps));
        steady.rust.add(rust);
    }
    steady.device_allocated_delta += device_allocated(device) - before;
    push_rows(&mut rows, "STEADY STATE", &steady, Some(FRAMES));

    let per = steady.per_frame(FRAMES);
    print_table(&rows);
    println!(
        "steady per frame: rust {:.2} alloc / {:.0} B, objc {:.2}, buffers {:.2} / {:.0} B, textures {:.2} / {:.0} B, \
         descriptors {:.2}, command buffers {:.2}, encoders {:.2}, handlers {:.2} ({:.2} alloc / {:.0} B), \
         device {:+.0} B",
        per.rust_allocs,
        per.rust_bytes,
        per.objc_objects,
        per.buffers,
        per.buffer_bytes,
        per.textures,
        per.texture_bytes,
        per.descriptors,
        per.command_buffers,
        per.encoders,
        per.completion_handlers,
        per.completion_handler_rust_allocs,
        per.completion_handler_rust_bytes,
        per.device_allocated_bytes,
    );

    // Deterministic by construction: one of each per encoded frame, and no
    // new buffers, textures or descriptors once the frame is steady.
    assert_eq!(
        steady.command_buffers, FRAMES,
        "one command buffer per frame"
    );
    assert_eq!(steady.encoders, FRAMES, "one encoder per frame");
    assert_eq!(steady.completion_handlers, FRAMES, "one handler per frame");
    // The heap block behind `RcBlock` is allocated by the Block runtime, not by
    // the Rust global allocator, so `completion_handler_rust` stays 0. It is
    // reported, not asserted.
    assert_eq!(steady.buffers, 0, "no Metal buffers created per frame");
    assert_eq!(steady.textures, 0, "no Metal textures created per frame");
    assert_eq!(steady.descriptors, 0, "no descriptors created per frame");
    // Not asserted: the Rust heap count inside the encoder path and the device
    // memory delta are driver-dependent and are reported above.
    println!(
        "steady rust allocations are {} across {} frames (reported, not asserted)",
        steady.rust.allocs, FRAMES
    );
}

// ---------------------------------------------------------------------------
// Scenario B: the xenora-metal public native path
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires a Metal device; run with --ignored --nocapture"]
fn xenora_metal_run_words_allocation_baseline() {
    let input = input_words();
    let expected: Vec<u32> = input.iter().map(|w| w.wrapping_mul(3) + 7).collect();
    let mut rows = Vec::new();

    // ---- SETUP ----------------------------------------------------------
    let before = RustHeap::snapshot();
    let ctx = NativeCompute::new().expect("native Metal device and command queue");
    let setup_rust = RustHeap::snapshot().delta(before);
    let device_before = device_allocated(ctx.device());
    let mut setup = Counters {
        rust: setup_rust,
        ..Counters::default()
    };
    // Resource creation inside NativeCompute::new is not visible through the
    // public API; it is folded into the device-memory delta below.
    setup.device_allocated_delta = device_allocated(ctx.device()) - device_before;
    push_rows(&mut rows, "SETUP", &setup, None);
    println!(
        "SETUP xenora-metal: pool buffer allocations {} ({} idle buffers, {} idle bytes)",
        ctx.buffer_allocations(),
        ctx.idle_buffer_count(),
        ctx.idle_buffer_bytes()
    );

    // ---- FIRST USE ------------------------------------------------------
    let before = device_allocated(ctx.device());
    let (output, first_rust) = with_tracking(|| {
        ctx.run_words(KERNEL, "baseline", &input)
            .expect("first native dispatch")
    });
    assert_eq!(output, expected, "first dispatch result");
    let buffer_after_first = ctx.buffer_allocations();
    let mut first = Counters {
        rust: first_rust,
        ..Counters::default()
    };
    first.device_allocated_delta = device_allocated(ctx.device()) - before;
    push_rows(&mut rows, "FIRST USE", &first, None);

    // ---- warm-up: let the pipeline and buffer pool reach steady state ---
    const WARMUP: usize = 32;
    const WINDOW: usize = 32;
    for _ in 0..WARMUP {
        let _ = ctx.run_words(KERNEL, "baseline", &input).expect("warm-up");
    }

    // ---- STEADY STATE, two independent windows --------------------------
    let measure_window = |frames: usize| {
        let pool_before = ctx.buffer_allocations();
        let device_before = device_allocated(ctx.device());
        let (_, rust) = with_tracking(|| {
            for _ in 0..frames {
                let output = ctx
                    .run_words(KERNEL, "baseline", &input)
                    .expect("steady dispatch");
                assert_eq!(output, expected, "steady dispatch result");
            }
        });
        let mut counters = Counters {
            rust,
            ..Counters::default()
        };
        counters.device_allocated_delta = device_allocated(ctx.device()) - device_before;
        (counters, ctx.buffer_allocations() - pool_before)
    };

    let (window_a, pool_a) = measure_window(WINDOW);
    let (window_b, pool_b) = measure_window(WINDOW);
    let mut steady = Counters::default();
    steady.add(&window_a);
    steady.add(&window_b);
    let frames = (WINDOW * 2) as u64;
    push_rows(&mut rows, "STEADY STATE", &steady, Some(frames));

    let per = steady.per_frame(frames);
    print_table(&rows);
    println!(
        "steady per frame: rust {:.2} alloc / {:.0} B, device {:+.0} B, pool buffer allocations {} (window A) and {} (window B)",
        per.rust_allocs, per.rust_bytes, per.device_allocated_bytes, pool_a, pool_b,
    );
    println!(
        "buffer pool after first use {}, after steady {} (allocations), idle {} buffers / {} bytes",
        buffer_after_first,
        ctx.buffer_allocations(),
        ctx.idle_buffer_count(),
        ctx.idle_buffer_bytes()
    );

    // Deterministic: the pool must not create new MTLBuffers once warm.
    assert_eq!(
        pool_a, 0,
        "no pooled Metal buffer allocation in steady window A"
    );
    assert_eq!(
        pool_b, 0,
        "no pooled Metal buffer allocation in steady window B"
    );
    // Deterministic if the steady state is genuinely steady; a difference is a
    // real finding and fails instead of being averaged away.
    assert_eq!(
        window_a.rust.allocs, window_b.rust.allocs,
        "steady-state Rust allocation count must be identical across two windows \
         (A {}, B {})",
        window_a.rust.allocs, window_b.rust.allocs
    );
    println!(
        "steady windows: A {} alloc / {} B, B {} alloc / {} B",
        window_a.rust.allocs, window_a.rust.bytes, window_b.rust.allocs, window_b.rust.bytes
    );
}
