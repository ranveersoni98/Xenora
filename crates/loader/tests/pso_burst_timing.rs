// SPDX-License-Identifier: GPL-3.0-or-later

//! Repeatable benchmark and regression guard for the console pipeline-state
//! (PSO) lazy-creation path.
//!
//! The test drives the same guest-facing dispatch a title uses: it creates a
//! D3D12 device through `d3d12.dll!D3D12CreateDevice`, installs a counting
//! RDNA2 ABI compiler on the device's graphics context, and then issues a
//! burst of `xenora_d3d12_com.dll!CreatePipelineStateX` requests.
//!
//! Two phases run over the same `N` requests:
//!
//! 1. **distinct**: `N` requests whose pipeline-stream bytes differ (each one
//!    names its own input-layout block, so the early-outcome memo, the exact
//!    pipeline cache and the compile-dedup key are all cold for it).
//! 2. **duplicate**: the same `N` requests again, byte for byte.
//!
//! The observable invariants are asserted, not just printed:
//!
//! * every distinct request hands out a new, non-null COM object, and no two
//!   distinct requests share one;
//! * every duplicate hands back exactly the pointer its first request
//!   returned -- one COM object per identical key (reuse is an AddRef of the
//!   existing object, never a second object over one native pipeline);
//! * the compiler invocation count does not move during the duplicate phase
//!   -- identical repeats never re-enter native compilation.
//!
//! Timings are printed but never asserted: they are the benchmark numbers,
//! and a busy machine must not turn this file into a flaky test.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use xenora_loader::cpu::CpuState;
use xenora_loader::graphics::{CompiledRdna2Pipeline, GraphicsError};
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_shader::{Architecture, GraphicsAbi};

const D3D12: &str = "d3d12.dll";
const PRIVATE: &str = "xenora_d3d12_com.dll";

/// `ID3D12Device` IID (the same bytes `d3d12_device.rs` calls `DEVICE`).
const DEVICE_IID: [u8; 16] = [
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
];
/// `ID3D12PipelineState` IID (the same bytes `d3d12_device.rs` calls
/// `DXIL_PIPELINE`).
const PIPELINE_IID: [u8; 16] = [
    0xf3, 0x30, 0x5a, 0x76, 0x24, 0xf6, 0x6f, 0x4c, 0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45,
];

const VERTEX_CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
const PIXEL_CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");

/// Guest-memory map: scratch, IIDs, shaders + stream descriptor, layouts.
const SCRATCH: u64 = 0x8000;
const IIDS: u64 = 0x10000;
const SHADERS: u64 = 0x20000;
const LAYOUTS: u64 = 0x30000;
const REGION: usize = 0x2000;

/// The descriptor `{SIZE_T Size; const void *pPipelineStateSubobjectStream;}`.
const DESCRIPTOR: u64 = 0x20800;
const STREAM: u64 = 0x21000;
const PIPELINE_IID_AT: u64 = 0x20900;
const DEVICE_OUT: u64 = 0x10100;
const PIPELINE_OUT: u64 = 0x20920;

/// Requests per phase. Deliberately small and fixed: bounded runtime, one
/// layout block of 64 bytes per request.
const N: usize = 32;

fn call(
    registry: &ImportRegistry,
    module: &str,
    name: &str,
    memory: &mut GuestMemory,
    args: [u64; 4],
) -> u64 {
    let binding = registry
        .binding(module, name)
        .unwrap_or_else(|| panic!("{module}!{name} is registered"));
    let mut cpu = CpuState::new(0x1000, 0x8000);
    (binding.handler)(
        &Win64Args {
            rcx: args[0],
            rdx: args[1],
            r8: args[2],
            r9: args[3],
            rsp: 0x8000,
        },
        &mut cpu,
        memory,
    )
    .expect("the service handler returns")
}

/// Two 32-byte input elements. `offset` is the per-request difference: it
/// flows into the derived graphics ABI, so each request is genuinely distinct
/// content, not just distinct stream bytes.
fn input_elements(offset: u32) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (index, element_offset) in [(0usize, 0u32), (1, offset)] {
        let at = index * 32;
        out[at + 12..at + 16].copy_from_slice(&2u32.to_le_bytes());
        out[at + 16..at + 20].copy_from_slice(&0u32.to_le_bytes());
        out[at + 20..at + 24].copy_from_slice(&element_offset.to_le_bytes());
    }
    out
}

fn pipeline_stream(
    vertex: (u64, u64),
    pixel: (u64, u64),
    input_pointer: u64,
    input_count: u32,
) -> Vec<u8> {
    use xenora_loader::pipeline_stream::{
        PipelineStreamBuilder, SubobjectKind, blend_disabled_payload, input_layout_payload,
        rasterizer_payload, render_target_formats_payload, root_signature_payload,
        sample_desc_payload, shader_payload,
    };
    PipelineStreamBuilder::new()
        .subobject(SubobjectKind::RootSignature, &root_signature_payload(0))
        .subobject(
            SubobjectKind::VertexShader,
            &shader_payload(vertex.0, vertex.1),
        )
        .subobject(
            SubobjectKind::PixelShader,
            &shader_payload(pixel.0, pixel.1),
        )
        .subobject(
            SubobjectKind::Blend,
            &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
        )
        .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
        .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
        .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(1, 0))
        .subobject(
            SubobjectKind::InputLayout,
            &input_layout_payload(input_pointer, input_count),
        )
        .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
        .subobject(
            SubobjectKind::RenderTargetFormats,
            &render_target_formats_payload(&[28]),
        )
        .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
        .build()
}

fn write_stream(memory: &mut GuestMemory, stream: &[u8]) {
    memory.write_bytes(STREAM, stream).unwrap();
    memory.write_u64(DESCRIPTOR, stream.len() as u64).unwrap();
    memory.write_u64(DESCRIPTOR + 8, STREAM).unwrap();
}

fn create(memory: &mut GuestMemory, registry: &ImportRegistry, device: u64) -> u64 {
    memory.write_u64(PIPELINE_OUT, 0xdead_beef).unwrap();
    let hr = call(
        registry,
        PRIVATE,
        "CreatePipelineStateX",
        memory,
        [device, DESCRIPTOR, PIPELINE_IID_AT, PIPELINE_OUT],
    );
    assert_eq!(hr, 0, "CreatePipelineStateX succeeds");
    let pointer = memory.read_u64(PIPELINE_OUT).unwrap();
    assert_ne!(pointer, 0, "a pipeline handle was written");
    pointer
}

fn stats(samples: &[Duration]) -> (f64, f64, f64) {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let total: Duration = samples.iter().sum();
    let mean = total.as_secs_f64() * 1e6 / samples.len() as f64;
    let median = sorted[sorted.len() / 2].as_secs_f64() * 1e6;
    (mean, median, total.as_secs_f64() * 1e3)
}

#[test]
fn pso_burst_distinct_then_duplicate() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));

    let mut memory = GuestMemory::new();
    for base in [SCRATCH, IIDS, SHADERS, LAYOUTS] {
        memory
            .map_region(base, REGION, MemoryPermissions::READ_WRITE)
            .unwrap();
    }

    // Create the device the PSO requests are parented to.
    memory.write_bytes(IIDS, &DEVICE_IID).unwrap();
    assert_eq!(
        call(
            &registry,
            D3D12,
            "D3D12CreateDevice",
            &mut memory,
            [0, 0xb000, IIDS, DEVICE_OUT],
        ),
        0
    );
    let device = memory.read_u64(DEVICE_OUT).unwrap();
    assert_ne!(device, 0, "device created");
    memory.write_bytes(PIPELINE_IID_AT, &PIPELINE_IID).unwrap();

    // Shader containers, and the layout blocks the streams point at. Every
    // request gets its own block with a distinct element offset.
    let vs = xenora_loader::cci::build_console_shader(
        xenora_loader::cci::ShaderStage::Vertex,
        6,
        VERTEX_CODE,
        0,
        0,
    );
    let ps = xenora_loader::cci::build_console_shader(
        xenora_loader::cci::ShaderStage::Pixel,
        6,
        PIXEL_CODE,
        0,
        0,
    );
    let ps_at = (SHADERS + vs.len() as u64 + 3) & !3;
    memory.write_bytes(SHADERS, &vs).unwrap();
    memory.write_bytes(ps_at, &ps).unwrap();
    let mut streams = Vec::with_capacity(N);
    for i in 0..N {
        let layout_at = LAYOUTS + i as u64 * 64;
        memory
            .write_bytes(layout_at, &input_elements(i as u32))
            .unwrap();
        streams.push(pipeline_stream(
            (SHADERS, vs.len() as u64),
            (ps_at, ps.len() as u64),
            layout_at,
            2,
        ));
    }

    // Counting compiler: the test's proxy for "native compilation happened".
    // It runs the real RDNA2-to-MSL compiler so the creation path is the
    // production one, and records every invocation.
    let compiles = Arc::new(AtomicUsize::new(0));
    let compiles_probe = Arc::clone(&compiles);
    state
        .graphics
        .lock()
        .unwrap()
        .set_rdna2_abi_pipeline_backend(
            move |vs: &[u8], ps: &[u8], abi: &GraphicsAbi| {
                compiles_probe.fetch_add(1, Ordering::SeqCst);
                let compiled =
                    xenora_shader::compile_graphics_with_abi(Architecture::Gfx1030, vs, ps, abi)
                        .map_err(|error| GraphicsError::BackendError(error.to_string()))?;
                Ok(CompiledRdna2Pipeline {
                    uses_textures: false,
                    msl: compiled.msl.into(),
                    prepared: None,
                    prepared_desc: None,
                })
            },
            |_| Err(GraphicsError::Unsupported("pso-burst has no renderer")),
        );

    // Warm the process-wide lazy statics (env snapshots, cache locks) on a
    // request outside the measured set so the first sample is not an outlier
    // of the whole burst.
    let warm_at = LAYOUTS + REGION as u64 - 64;
    memory
        .write_bytes(warm_at, &input_elements(u32::MAX))
        .unwrap();
    write_stream(
        &mut memory,
        &pipeline_stream(
            (SHADERS, vs.len() as u64),
            (ps_at, ps.len() as u64),
            warm_at,
            2,
        ),
    );
    let _ = create(&mut memory, &registry, device);
    let compiles_before_distinct = compiles.load(Ordering::SeqCst);

    // Phase 1: distinct requests.
    let mut first_pointers = Vec::with_capacity(N);
    let mut distinct = Vec::with_capacity(N);
    for stream in &streams {
        write_stream(&mut memory, stream);
        let started = Instant::now();
        let pointer = create(&mut memory, &registry, device);
        distinct.push(started.elapsed());
        first_pointers.push(pointer);
    }
    let compiles_after_distinct = compiles.load(Ordering::SeqCst);
    {
        let unique: BTreeSet<u64> = first_pointers.iter().copied().collect();
        assert_eq!(
            unique.len(),
            N,
            "each distinct request hands out its own COM object"
        );
    }

    // Phase 2: the identical requests again.
    let mut duplicates = Vec::with_capacity(N);
    for (i, stream) in streams.iter().enumerate() {
        write_stream(&mut memory, stream);
        let started = Instant::now();
        let pointer = create(&mut memory, &registry, device);
        duplicates.push(started.elapsed());
        assert_eq!(
            pointer, first_pointers[i],
            "request {i} is reused: one COM object per identical key"
        );
    }
    let compiles_after_duplicates = compiles.load(Ordering::SeqCst);
    assert_eq!(
        compiles_after_duplicates, compiles_after_distinct,
        "identical repeats never re-enter native compilation"
    );

    let (distinct_mean, distinct_median, distinct_total) = stats(&distinct);
    let (duplicate_mean, duplicate_median, duplicate_total) = stats(&duplicates);
    println!(
        "pso-burst: N={N} distinct_objects={} duplicate_reuses={N} compiles_distinct={} compiles_duplicate={}",
        first_pointers
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .len(),
        compiles_after_distinct - compiles_before_distinct,
        compiles_after_duplicates - compiles_after_distinct,
    );
    println!(
        "pso-burst: distinct  mean={distinct_mean:.1}us median={distinct_median:.1}us total={distinct_total:.3}ms"
    );
    println!(
        "pso-burst: duplicate mean={duplicate_mean:.1}us median={duplicate_median:.1}us total={duplicate_total:.3}ms"
    );
    println!(
        "pso-burst: reuse speedup mean={:.2}x median={:.2}x",
        distinct_mean / duplicate_mean.max(f64::EPSILON),
        distinct_median / duplicate_median.max(f64::EPSILON),
    );
}
