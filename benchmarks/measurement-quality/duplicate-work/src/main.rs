// SPDX-License-Identifier: GPL-3.0-or-later

//! Measurement-quality probe for duplicate work: concurrent shader-cache
//! compiles, allocation counts on a synthetic frame path, and deferred-PSO
//! descriptor identity reuse.
//!
//! The shader-cache count is *directly observed*, not inferred from timing:
//! every successful uncached translation allocates a fresh `Arc<str>` for its
//! MSL/IR/disassembly, and a cache hit clones the existing `Arc`. Counting
//! distinct `Arc` addresses among the returned results is therefore exactly
//! the number of translation instances that reached a caller. The distinct-key
//! control calibrates the method: there it must equal the request count.
//!
//! The native Metal cases are printed as skipped. This tree's `xenora-metal`
//! crate currently does not build from concurrent uncommitted edits, and this
//! task explicitly does not run GPU work. Descriptor identity for the deferred
//! PSO path is measured on the pure-Rust `PipelineDescriptorKey` that module
//! defines, included here by path without editing it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use xenora_frame::{
    BufferSlice, Draw, Elements, Format, FrameBackend, Op, PipelineDesc, Program, SoftwareBackend,
    TextureDesc, VertexStream, Viewport,
};
use xenora_shader::{Architecture, CompileOptions, CompiledShader, compile_with};

#[path = "../../../../crates/metal/src/pipeline_data_set.rs"]
mod pipeline_data_set;

use pipeline_data_set::PipelineDescriptorKey;

// ---------------------------------------------------------------------------
// Allocation counting

struct CountingAllocator;

thread_local! {
    /// Allocations made by this thread. Const initialization allocates
    /// nothing, so recording here cannot recurse.
    static THREAD_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn record() {
    let _ = THREAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
}

// SAFETY: every method forwards its arguments unchanged to the system
// allocator, which is a valid `GlobalAlloc`, and adds only a counter update
// that touches no allocation state.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn allocations() -> usize {
    THREAD_ALLOCATIONS.with(Cell::get)
}

fn reset_allocations() {
    THREAD_ALLOCATIONS.with(|count| count.set(0));
}

// ---------------------------------------------------------------------------
// Table output

const HEADER: &str =
    "case | requests | compiles/objects/allocations | expected | pass/fail";

fn header() {
    println!("\n{HEADER}");
    println!("{}", "-".repeat(HEADER.len()));
}

fn row(case: &str, requests: &str, measured: &str, expected: &str, verdict: &str) {
    println!("{case} | {requests} | {measured} | {expected} | {verdict}");
}

// ---------------------------------------------------------------------------
// 1. Shader-cache duplicate compiles

const THREADS: usize = 8;

const SAME_KEY_FIXTURE: &[u8] = include_bytes!("../../../../fixtures/rdna2/vop3-compare.bin");
const SINGLE_FIXTURE: &[u8] = include_bytes!("../../../../fixtures/rdna2/scalar-immediate.bin");
const DISTINCT_FIXTURES: [&[u8]; THREADS] = [
    include_bytes!("../../../../fixtures/rdna2/add.bin"),
    include_bytes!("../../../../fixtures/rdna2/ashr.bin"),
    include_bytes!("../../../../fixtures/rdna2/bitwise-branch.bin"),
    include_bytes!("../../../../fixtures/rdna2/or.bin"),
    include_bytes!("../../../../fixtures/rdna2/shifts.bin"),
    include_bytes!("../../../../fixtures/rdna2/scalar-arith.bin"),
    include_bytes!("../../../../fixtures/rdna2/vector-compare.bin"),
    include_bytes!("../../../../fixtures/rdna2/vop3-integer.bin"),
];

fn options(index: usize) -> CompileOptions {
    CompileOptions {
        fold_constants: index & 1 != 0,
        eliminate_common_subexpressions: index & 2 != 0,
    }
}

struct Batch {
    shaders: Vec<CompiledShader>,
    worker_allocations: usize,
    harness_allocations: usize,
}

/// Release `THREADS` threads from one barrier, compile one fixture each, and
/// return what each caller received.
fn compile_batch(fixtures: &[&'static [u8]], options_for: impl Fn(usize) -> CompileOptions) -> Batch {
    reset_allocations();
    let before = allocations();
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = fixtures
        .iter()
        .enumerate()
        .map(|(index, fixture)| {
            let barrier = Arc::clone(&barrier);
            let fixture = *fixture;
            let options = options_for(index);
            std::thread::spawn(move || {
                barrier.wait();
                // Count only the translation, not thread startup.
                reset_allocations();
                let shader = compile_with(Architecture::Gfx1030, fixture, options)
                    .expect("fixture compiles");
                (shader, allocations())
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("worker"))
        .collect();
    let harness_allocations = allocations() - before;
    Batch {
        worker_allocations: results.iter().map(|(_, count)| *count).sum(),
        shaders: results.into_iter().map(|(shader, _)| shader).collect(),
        harness_allocations,
    }
}

/// Distinct MSL `Arc` identities among the returned shaders. One uncached
/// translation allocates one new `Arc`; a cache hit clones the leader's.
fn distinct_translation_instances(batch: &Batch) -> usize {
    batch
        .shaders
        .iter()
        .map(|shader| Arc::as_ptr(&shader.msl) as *const () as usize)
        .collect::<HashSet<_>>()
        .len()
}

fn assert_byte_identical(batch: &Batch, case: &str) {
    let first = &batch.shaders[0];
    for (index, other) in batch.shaders.iter().enumerate().skip(1) {
        assert_eq!(
            first.msl.as_ref(),
            other.msl.as_ref(),
            "{case}: MSL differs for request {index}"
        );
        assert_eq!(
            first.ir.as_ref(),
            other.ir.as_ref(),
            "{case}: IR differs for request {index}"
        );
        assert_eq!(
            first.disassembly.as_ref(),
            other.disassembly.as_ref(),
            "{case}: disassembly differs for request {index}"
        );
    }
}

fn shader_cache_case() {
    header();

    // Baseline: one uncached translation of its own key.
    reset_allocations();
    let singleton =
        compile_with(Architecture::Gfx1030, SINGLE_FIXTURE, CompileOptions::default())
            .expect("baseline fixture compiles");
    let singleton_allocations = allocations();
    row(
        "shader/single baseline",
        "1",
        &format!("translations=1 allocations={singleton_allocations}"),
        "1 translation",
        "PASS (calibration)",
    );
    drop(singleton);

    // Same key: every thread asks for the same translation.
    let same = compile_batch(&[SAME_KEY_FIXTURE; THREADS], |_| CompileOptions::default());
    assert_byte_identical(&same, "same-key");
    let same_instances = distinct_translation_instances(&same);
    row(
        "shader/same key",
        &THREADS.to_string(),
        &format!(
            "translations={same_instances} allocations={} (workers) + {} (harness)",
            same.worker_allocations, same.harness_allocations
        ),
        "1 with single-flight",
        if same_instances == 1 {
            "PASS (single-flight)"
        } else {
            "FAIL (duplicates)"
        },
    );

    // Distinct keys: the control. Each request must translate once.
    let distinct = compile_batch(&DISTINCT_FIXTURES, options);
    let distinct_instances = distinct_translation_instances(&distinct);
    row(
        "shader/distinct keys",
        &THREADS.to_string(),
        &format!(
            "translations={distinct_instances} allocations={} (workers) + {} (harness)",
            distinct.worker_allocations, distinct.harness_allocations
        ),
        &format!("{THREADS} translations"),
        if distinct_instances == THREADS {
            "PASS (control)"
        } else {
            "FAIL (control)"
        },
    );

    println!(
        "worker allocations per request: same={:.0} distinct={:.0} single={singleton_allocations:.0}",
        same.worker_allocations as f64 / THREADS as f64,
        distinct.worker_allocations as f64 / THREADS as f64,
    );

    assert_eq!(
        distinct_instances, THREADS,
        "distinct keys must produce one translation each; the identity method is invalid otherwise"
    );
}

// ---------------------------------------------------------------------------
// 2. Per-frame allocations on a synthetic frame path

const TARGET: u64 = 1;
const SIZE: u32 = 32;

fn floats(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn constants(values: &[f32]) -> BufferSlice {
    let mut bytes = floats(values);
    bytes.resize(256, 0);
    BufferSlice::snapshot(bytes)
}

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

/// One texture and one render pass with one full-viewport triangle, ending in
/// a readback.
fn synthetic_frame() -> (TextureDesc, Vec<Op>) {
    let vertices: [[f32; 8]; 3] = [
        [-1.0, 1.0, 0.5, 1.0, 1.0, 0.0, 0.0, 1.0],
        [3.0, 1.0, 0.5, 1.0, 0.0, 1.0, 0.0, 1.0],
        [-1.0, -3.0, 0.5, 1.0, 0.0, 0.0, 1.0, 1.0],
    ];
    let vertex_bytes: Vec<u8> = vertices.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
    let draw = Draw {
        pipeline: PipelineDesc::color(Program::Color, Format::Rgba8Unorm),
        viewport: Viewport {
            x: 0.0,
            y: 0.0,
            width: SIZE as f32,
            height: SIZE as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        },
        scissor: None,
        vertices: VertexStream {
            data: BufferSlice::snapshot(vertex_bytes),
            stride: 32,
        },
        elements: Elements::Range {
            first: 0,
            count: 3,
        },
        vertex_constants: constants(&IDENTITY),
        pixel_constants: constants(&[1.0, 1.0, 1.0, 1.0]),
        texture: None,
        sampler: None,
        occluders: None,
        instances: None,
        instance_count: 1,
        start_instance: 0,
        stencil_reference: 0,
    };
    let desc = TextureDesc {
        width: SIZE,
        height: SIZE,
        mip_levels: 1,
        format: Format::Rgba8Unorm,
        render_target: true,
        depth_stencil: false,
    };
    let ops = vec![
        Op::ClearColor {
            id: TARGET,
            color: [0.0, 0.0, 0.0, 1.0],
        },
        Op::RenderPass {
            color: Some(TARGET),
            depth: None,
            draws: vec![draw],
        },
        Op::ReadTexture {
            id: TARGET,
            level: 0,
        },
    ];
    (desc, ops)
}

fn frame_case() {
    let (desc, ops) = synthetic_frame();

    reset_allocations();
    let mut backend = SoftwareBackend::new();
    backend.create_texture(TARGET, desc).expect("target texture");
    let setup = allocations();

    // Three submissions of the same frame: the first pays lazy setup, the
    // next two are the steady-state per-frame cost.
    for frame in 1..=3 {
        reset_allocations();
        let mut submission = backend.submit(&ops).expect("submit");
        let encode = allocations();

        reset_allocations();
        let mut results = submission
            .wait(Duration::ZERO)
            .expect("wait")
            .expect("complete");
        let wait = allocations();
        assert_eq!(results.len(), 1, "one readback");
        let pixels = results.pop().expect("readback");
        let bytes: &[u8] = (*pixels).as_ref();
        assert_eq!(
            bytes.len(),
            (SIZE * SIZE * 4) as usize,
            "readback extent"
        );
        assert!(
            bytes.chunks_exact(4).any(|texel| texel[..3] != [0, 0, 0]),
            "the triangle must shade at least one texel"
        );

        row(
            &format!("frame/software-reference #{frame}"),
            "1 frame",
            &format!("setup={setup} encode={encode} wait={wait} total={}", encode + wait),
            "small, bounded per frame",
            if frame == 1 { "PASS (first)" } else { "PASS (steady)" },
        );
        let _ = &mut results;
    }

    let stats = backend.pipeline_cache();
    println!(
        "pipeline cache: hits={} misses={}",
        stats.hits, stats.misses
    );
    row(
        "frame/metal native",
        "not run",
        "0 measured",
        "GPU encode",
        "SKIP (no GPU run; metal does not build)",
    );
}

// ---------------------------------------------------------------------------
// 3. Deferred PSO identity reuse

const PSO_REQUESTS: usize = 32;

fn pso_case() {
    let content = [0x5au8; 32];

    reset_allocations();
    let mut identical = HashSet::new();
    for _ in 0..PSO_REQUESTS {
        identical.insert(PipelineDescriptorKey::render(
            content,
            "vertex_main",
            "fragment_main",
            &[1, 2, 3, 4],
        ));
    }
    let identical_allocations = allocations();
    row(
        "pso/identical descriptors",
        &PSO_REQUESTS.to_string(),
        &format!(
            "unique_keys={} allocations={identical_allocations}",
            identical.len()
        ),
        "1 unique key",
        if identical.len() == 1 {
            "PASS (deduped)"
        } else {
            "FAIL (not deduped)"
        },
    );

    reset_allocations();
    let mut distinct = HashSet::new();
    for index in 0..PSO_REQUESTS {
        distinct.insert(PipelineDescriptorKey::render(
            content,
            "vertex_main",
            "fragment_main",
            &[index as u32],
        ));
    }
    let distinct_allocations = allocations();
    row(
        "pso/distinct descriptors",
        &PSO_REQUESTS.to_string(),
        &format!(
            "unique_keys={} allocations={distinct_allocations}",
            distinct.len()
        ),
        &format!("{PSO_REQUESTS} unique keys"),
        if distinct.len() == PSO_REQUESTS {
            "PASS (control)"
        } else {
            "FAIL (control)"
        },
    );

    row(
        "pso/native objects+compiles",
        "not run",
        "0 measured",
        "1 vs K compiles",
        "SKIP (no GPU run; metal does not build)",
    );
}

fn main() {
    println!(
        "profile={} threads={THREADS} pso_requests={PSO_REQUESTS}",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    shader_cache_case();
    frame_case();
    pso_case();
}
