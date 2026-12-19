// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end First Light acceptance tests:
//! 1. Independently authored 120-frame PE32+ guest executing D3D12_12_2 +
//!    ID3D12Device11 + XR2S RDNA2->MSL shader pipeline + DXGI swapchain
//!    presentation (both software reference and native Apple Silicon Metal).
//! 2. Guest-callable D3D12_XS (`D3D12XboxCreateDevice` with
//!    `D3D12XBOX_CREATE_DEVICE_PARAMETERS`) + console queue/list/frame-pacing
//!    extensions + feature/footprint/device-child queries through real x86-64
//!    COM vtable calls.

mod support;

use std::collections::HashSet;
use std::sync::Arc;

use support::{Guest, SCRATCH, STACK_TOP, routine};
use xenora_loader::ImportRegistry;
use xenora_loader::cpu::{ExitReason, Register};
use xenora_loader::graphics::{
    CompiledRdna2Pipeline, FenceOperation, GraphicsBackendId, GraphicsError, NativeFence, Rdna2Draw,
};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const FIRST_LIGHT_GUEST: &[u8] = include_bytes!("../../../fixtures/pe/phoenix-first-light-120.exe");
const IMAGE_BASE: u64 = 0x1_4000_0000;

fn vcall_code(slot: usize) -> Vec<u8> {
    let mut code = vec![0x49, 0xbb];
    code.extend_from_slice(&SCRATCH.to_le_bytes());
    code.extend_from_slice(&[
        0x49, 0x8b, 0x0b, 0x49, 0x8b, 0x53, 0x08, 0x4d, 0x8b, 0x43, 0x10, 0x4d, 0x8b, 0x4b, 0x18,
        0x48, 0x8b, 0x01, 0xff, 0x90,
    ]);
    code.extend_from_slice(&((slot * 8) as u32).to_le_bytes());
    code.push(0xf4);
    code
}

fn vcall(g: &mut Guest, slot: usize, args: &[u64]) -> u64 {
    for i in 0..4 {
        g.memory
            .write_u64(SCRATCH + 8 * i as u64, args.get(i).copied().unwrap_or(0))
            .unwrap();
    }
    for i in 4..9 {
        g.memory
            .write_u64(
                STACK_TOP + 32 + 8 * (i - 4) as u64,
                args.get(i).copied().unwrap_or(0),
            )
            .unwrap();
    }
    let (cpu, exit) = g.execute(routine(slot), 100_000);
    assert_eq!(exit, ExitReason::Halt, "vtable slot {slot}");
    assert_eq!(cpu.get(Register::Rsp), STACK_TOP);
    cpu.get(Register::Rax)
}

#[test]
fn phoenix_first_light_120_frames_reference_and_teardown() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    // Presented-frame history is opt-in; this acceptance test reads it.
    state
        .graphics
        .lock()
        .unwrap()
        .set_presented_frame_history(true);

    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));

    let outcome = run_synthetic_startup(
        FIRST_LIGHT_GUEST,
        StartupLayout {
            image_base: IMAGE_BASE,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        10_000_000,
    )
    .expect("execute phoenix-first-light-120 PE fixture");

    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));

    let gfx = state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(
        frames.len(),
        120,
        "expected 120 consecutive presented frames"
    );

    let mut unique_hashes = HashSet::new();
    for (idx, frame) in frames.iter().enumerate() {
        assert_eq!(frame.present_sequence, (idx + 1) as u64);
        assert_eq!(frame.buffer_index, (idx % 2) as u32);
        assert_eq!((frame.width, frame.height), (64, 64));
        assert_eq!(frame.draw_count, 1);
        assert_eq!(frame.backend, GraphicsBackendId::SoftwareReference);
        assert_eq!(frame.pixels.len(), 64 * 64 * 4);
        assert!(frame.pixels.iter().any(|&b| b != 0));
        assert!(frame.submitted_ns > 0);
        assert!(frame.submitted_ns <= frame.gpu_completed_ns);
        assert!(frame.gpu_completed_ns <= frame.presented_ns);
        unique_hashes.insert(frame.pixel_sha256);
    }
    assert_eq!(
        unique_hashes.len(),
        120,
        "all 120 consecutive frames should produce distinct pixel outputs"
    );
    assert_eq!(gfx.total_allocated_resource_bytes(), 0);
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn run_first_light_metal_with_presenter<F>(present_fn: F)
where
    F: Fn(&Arc<xenora_metal::NativeCompute>, &[u8], usize, usize, u64) -> Result<(), GraphicsError>
        + Send
        + Sync
        + 'static,
{
    use xenora_loader::graphics::{
        D3D12_TEXTURE_ADDRESS_MODE_BORDER, D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        D3D12_TEXTURE_ADDRESS_MODE_MIRROR, D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
        D3D12_TEXTURE_ADDRESS_MODE_WRAP, TextureFormat,
    };
    use xenora_metal::NativeCompute;
    use xenora_metal::sampler::MetalSampler;
    use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
    use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};
    use xenora_texture::{AddressMode, BorderColor, SamplerDesc};

    let gpu = NativeCompute::new().expect("native Metal device required");
    let gpu = Arc::new(gpu);
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    {
        let mut gfx = state.graphics.lock().unwrap();
        // Presented-frame history is opt-in; this acceptance test reads it.
        gfx.set_presented_frame_history(true);
        let fence_gpu = Arc::clone(&gpu);
        gfx.set_native_fence_factory(move |initial| {
            let fence = fence_gpu
                .new_render_fence(initial)
                .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
            let adapter: NativeFence = Box::new(move |op| {
                match op {
                    FenceOperation::CompletedValue => fence.completed_value(),
                    FenceOperation::Signal(v) => fence.signal(v),
                    FenceOperation::QueueWait { value, timeout } => {
                        fence.queue_wait(value, timeout)
                    }
                    FenceOperation::HostWait { value, timeout } => fence.host_wait(value, timeout),
                }
                .map_err(|e| GraphicsError::BackendError(e.to_string()))
            });
            Ok(adapter)
        })
        .unwrap();

        let rdna2_gpu = Arc::clone(&gpu);
        gfx.set_rdna2_pipeline_backend(
            |vs, ps| {
                let compiled = compile_graphics(Architecture::Gfx1030, vs, ps)
                    .map_err(|e| GraphicsError::BackendError(format!("RDNA2 compile: {e}")))?;
                Ok(CompiledRdna2Pipeline {
                    uses_textures: compiled.msl.contains("texture2d<float>"),
                    msl: compiled.msl.into(),
                    prepared: None,
                    prepared_desc: None,
                })
            },
            move |draw: &Rdna2Draw<'_>| {
                let entries = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
                let tex = draw.texture.ok_or(GraphicsError::InvalidDescriptor)?;
                let texcoords = draw.texcoords.ok_or(GraphicsError::InvalidDescriptor)?;
                let guest_sampler = draw.sampler.ok_or(GraphicsError::InvalidDescriptor)?;
                let address = |mode| match mode {
                    D3D12_TEXTURE_ADDRESS_MODE_CLAMP => Ok(AddressMode::ClampToEdge),
                    D3D12_TEXTURE_ADDRESS_MODE_WRAP => Ok(AddressMode::Wrap),
                    D3D12_TEXTURE_ADDRESS_MODE_MIRROR => Ok(AddressMode::Mirror),
                    D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => Ok(AddressMode::MirrorOnce),
                    D3D12_TEXTURE_ADDRESS_MODE_BORDER => Ok(AddressMode::ClampToBorder),
                    _ => Err(GraphicsError::Unsupported("sampler address mode")),
                };
                let mut sdesc = SamplerDesc::nearest_clamp();
                sdesc.address_u = address(guest_sampler.address_u)?;
                sdesc.address_v = address(guest_sampler.address_v)?;
                sdesc.border_color = BorderColor::TransparentBlack;
                let sampler = MetalSampler::new(rdna2_gpu.device(), sdesc)
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
                assert_eq!(tex.format, TextureFormat::Rgba8Unorm);
                let tdesc = Rgba8TextureDesc::new(tex.width as usize, tex.height as usize, 1)
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
                let level = Rgba8MipLevel::new_packed(
                    0,
                    tex.width as usize,
                    tex.height as usize,
                    tex.bytes,
                );
                let uploaded = MetalRgba8Texture::upload(rdna2_gpu.device(), tdesc, &[level])
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
                rdna2_gpu
                    .render_rgba8_sampled(
                        draw.msl,
                        entries,
                        &draw.positions,
                        &texcoords,
                        [draw.viewport.0, draw.viewport.1],
                        draw.clear_color,
                        Some((&uploaded, &sampler)),
                    )
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))
            },
        );

        let present_gpu = Arc::clone(&gpu);
        gfx.set_native_presenter(move |pixels, width, height, seq| {
            present_fn(&present_gpu, pixels, width, height, seq)
        });
    }

    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let outcome = run_synthetic_startup(
        FIRST_LIGHT_GUEST,
        StartupLayout {
            image_base: IMAGE_BASE,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        10_000_000,
    )
    .expect("execute phoenix-first-light-120 on native Metal");

    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));

    let gfx = state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(frames.len(), 120);
    let mut unique_hashes = HashSet::new();
    for (idx, frame) in frames.iter().enumerate() {
        assert_eq!(frame.present_sequence, (idx + 1) as u64);
        assert_eq!(frame.backend, GraphicsBackendId::MetalNative);
        assert_eq!((frame.width, frame.height), (64, 64));
        assert_eq!(frame.draw_count, 1);
        unique_hashes.insert(frame.pixel_sha256);
    }
    assert_eq!(unique_hashes.len(), 120);
    assert_eq!(gfx.total_allocated_resource_bytes(), 0);
}

// Tier-C evidence: this test injects fence/pipeline/presenter backends
// into the loader rather than exercising production dispatch, so it does
// not by itself prove the production Metal path.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn phoenix_first_light_120_frames_native_metal_gpu() {
    use std::sync::Mutex;
    use xenora_metal::MetalPresenter;

    struct SendPresenter(MetalPresenter);
    unsafe impl Send for SendPresenter {}
    let slot: Arc<Mutex<Option<SendPresenter>>> = Arc::new(Mutex::new(None));
    let callback_slot = Arc::clone(&slot);

    run_first_light_metal_with_presenter(move |present_gpu, pixels, width, height, _seq| {
        let mut guard = callback_slot.lock().unwrap();
        let presenter = &mut match guard.as_mut() {
            Some(p) => {
                if p.0.extent() != (width, height) {
                    p.0.resize(width, height)
                        .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
                }
                p
            }
            None => guard.insert(SendPresenter(
                present_gpu
                    .new_headless_presenter(width, height)
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))?,
            )),
        }
        .0;
        let frame = presenter
            .acquire_frame()
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        frame
            .encode_upload_rgba8(pixels)
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        let presented = frame
            .finish_and_wait()
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        let readback =
            unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, width, height) }
                .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        if readback != pixels {
            return Err(GraphicsError::BackendError(
                "Metal readback mismatch".into(),
            ));
        }
        Ok(())
    });
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn verify_scaled_preset_120_frames(preset: xenora_metal::PresentationPreset) {
    use std::sync::Mutex;
    use std::time::Instant;
    use xenora_metal::{
        MAX_PRESENT_FRAMES_IN_FLIGHT, MetalPresenter, PresentationResolution, UpscaleFilter,
    };

    let resolution = PresentationResolution::Preset(preset);
    let (target_w, target_h) = resolution.extent();
    assert_eq!(resolution.aspect_ratio(), Some((16, 9)));

    struct SendPresenter(MetalPresenter);
    unsafe impl Send for SendPresenter {}
    let slot: Arc<Mutex<Option<SendPresenter>>> = Arc::new(Mutex::new(None));
    let callback_slot = Arc::clone(&slot);
    let frame_one_center: Arc<Mutex<[u8; 4]>> = Arc::new(Mutex::new([0; 4]));
    let frame_last_center: Arc<Mutex<[u8; 4]>> = Arc::new(Mutex::new([0; 4]));
    let f1_center = Arc::clone(&frame_one_center);
    let fl_center = Arc::clone(&frame_last_center);
    let started = Instant::now();

    run_first_light_metal_with_presenter(move |present_gpu, pixels, width, height, seq| {
        assert_eq!((width, height), (64, 64));
        let mut guard = callback_slot.lock().unwrap();
        let presenter = &mut match guard.as_mut() {
            Some(p) => p,
            None => guard.insert(SendPresenter(
                present_gpu
                    .new_headless_presenter(target_w, target_h)
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))?,
            )),
        }
        .0;
        let mut frame = presenter
            .acquire_frame()
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        assert_eq!(frame.sequence(), seq);
        let stage = frame
            .encode_present_rgba8_scaled(
                pixels,
                width,
                height,
                UpscaleFilter::Bilinear,
                resolution.aspect_ratio(),
            )
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        assert_eq!(stage.source_extent, (64, 64));
        assert_eq!(stage.target_extent, (target_w, target_h));
        assert_eq!(stage.viewport, (0, 0, target_w, target_h));
        let presented = frame
            .finish_and_wait()
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        assert_eq!(presented.sequence, seq);
        if seq == 1 || seq == 120 {
            let readback = unsafe {
                MetalPresenter::read_texture_rgba8(&presented.texture, target_w, target_h)
            }
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
            assert_eq!(readback.len(), target_w * target_h * 4);
            // Corner texel is background [16, 48, 32, 255]; center is inside rendered quad.
            let corner = &readback[0..4];
            let center_off = ((target_h / 2) * target_w + (target_w / 2)) * 4;
            let center = [
                readback[center_off],
                readback[center_off + 1],
                readback[center_off + 2],
                readback[center_off + 3],
            ];
            assert_ne!(corner, &[0, 0, 0, 0]);
            assert_ne!(
                corner, &center,
                "center quad texel must differ from clear corner"
            );
            if seq == 1 {
                *f1_center.lock().unwrap() = center;
            } else {
                *fl_center.lock().unwrap() = center;
            }
        }
        Ok(())
    });

    let slot_guard = slot.lock().unwrap();
    let wrapper = slot_guard
        .as_ref()
        .expect("Metal presenter must have been created by the injected presenter callback");
    let stats = wrapper.0.stats();
    assert_eq!(stats.frames_submitted, 120);
    assert_eq!(
        stats.source_texture_allocations,
        MAX_PRESENT_FRAMES_IN_FLIGHT as u64
    );
    assert_eq!(stats.source_texture_reuses, 117);
    assert_eq!(stats.staging_buffer_allocations, 0);
    assert_ne!(
        *frame_one_center.lock().unwrap(),
        *frame_last_center.lock().unwrap(),
        "frame 1 and frame 120 animated quad centers must differ"
    );
    eprintln!(
        "[first-light-{}] {}x{} 120 frames verified in {:?} (avg_encode_us={:.1}, tex_allocs={}, tex_reuses={}, staging_allocs={})",
        preset.name(),
        target_w,
        target_h,
        started.elapsed(),
        stats.average_encode_ns() as f64 / 1000.0,
        stats.source_texture_allocations,
        stats.source_texture_reuses,
        stats.staging_buffer_allocations
    );
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn phoenix_first_light_1080p_120_frames_native_metal_gpu() {
    verify_scaled_preset_120_frames(xenora_metal::PresentationPreset::P1080);
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn phoenix_first_light_1440p_120_frames_native_metal_gpu() {
    verify_scaled_preset_120_frames(xenora_metal::PresentationPreset::P1440);
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn phoenix_first_light_dynamic_resolution_switch_without_restarting_guest() {
    use std::sync::Mutex;
    use xenora_metal::{MAX_PRESENT_FRAMES_IN_FLIGHT, MetalPresenter, UpscaleFilter};

    struct SendPresenter(MetalPresenter);
    unsafe impl Send for SendPresenter {}
    let slot: Arc<Mutex<Option<SendPresenter>>> = Arc::new(Mutex::new(None));
    let callback_slot = Arc::clone(&slot);

    run_first_light_metal_with_presenter(move |present_gpu, pixels, width, height, seq| {
        let desired = if seq <= 40 {
            (1920, 1080)
        } else if seq <= 80 {
            (2560, 1440)
        } else {
            (1280, 720)
        };
        let mut guard = callback_slot.lock().unwrap();
        let presenter = &mut match guard.as_mut() {
            Some(p) => {
                if p.0.extent() != desired {
                    p.0.resize(desired.0, desired.1)
                        .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
                }
                p
            }
            None => guard.insert(SendPresenter(
                present_gpu
                    .new_headless_presenter(desired.0, desired.1)
                    .map_err(|e| GraphicsError::BackendError(e.to_string()))?,
            )),
        }
        .0;
        let mut frame = presenter
            .acquire_frame()
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        frame
            .encode_present_rgba8_scaled(
                pixels,
                width,
                height,
                UpscaleFilter::Bilinear,
                Some((16, 9)),
            )
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        let presented = frame
            .finish_and_wait()
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        assert_eq!(presented.sequence, seq);
        Ok(())
    });

    let slot_guard = slot.lock().unwrap();
    let wrapper = slot_guard
        .as_ref()
        .expect("Metal presenter must have been created by the injected presenter callback");
    let stats = wrapper.0.stats();
    assert_eq!(wrapper.0.extent(), (1280, 720));
    assert_eq!(stats.frames_submitted, 120);
    assert_eq!(stats.resizes, 2);
    // Guest render resolution stayed 64x64 across all output resolution swaps,
    // so cached Metal source textures never needed re-allocation.
    assert_eq!(
        stats.source_texture_allocations,
        MAX_PRESENT_FRAMES_IN_FLIGHT as u64
    );
    assert_eq!(stats.source_texture_reuses, 117);
    assert_eq!(wrapper.0.completed_sequence(), 120);
}

#[test]
fn phoenix_d3d12_xs_device_queue_frame_pacing_and_feature_queries() {
    let routines: Vec<Vec<u8>> = (0..81).map(vcall_code).collect();
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", "D3D12XboxCreateDevice"),
            ("d3d12_xs.dll", "D3D12ConfigureVirtualMemoryX"),
        ],
        &routines,
    );

    const IID_ID3D12DEVICE11: [u8; 16] = [
        0x44, 0xc3, 0x05, 0x54, 0x57, 0xd4, 0x4e, 0x44, 0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee,
        0x39,
    ];
    const IID_QUEUE: [u8; 16] = [
        0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16,
        0xed,
    ];
    const IID_ALLOCATOR: [u8; 16] = [
        0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b,
        0x24,
    ];
    const IID_LIST: [u8; 16] = [
        0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4,
        0x55,
    ];
    const IID_RESOURCE: [u8; 16] = [
        0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f,
        0xad,
    ];

    let base = SCRATCH + 0x200;
    let params = base;
    let iid_dev = base + 0x40;
    let iid_q = base + 0x50;
    let iid_a = base + 0x60;
    let iid_l = base + 0x70;
    let iid_r = base + 0x80;
    let out = base + 0x100;

    // D3D12XBOX_CREATE_DEVICE_PARAMETERS { Version = 0x0002_0004 }
    g.memory.write_u32(params, 0x0002_0004).unwrap();
    g.memory.write_bytes(iid_dev, &IID_ID3D12DEVICE11).unwrap();
    g.memory.write_bytes(iid_q, &IID_QUEUE).unwrap();
    g.memory.write_bytes(iid_a, &IID_ALLOCATOR).unwrap();
    g.memory.write_bytes(iid_l, &IID_LIST).unwrap();
    g.memory.write_bytes(iid_r, &IID_RESOURCE).unwrap();

    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid_dev, out]),
        0
    );
    let device = g.u64_at(out);
    assert_ne!(device, 0);
    // Console header puts out-of-line flag at offset 0x18.
    assert_eq!(g.memory.read_u32(device + 0x18).unwrap(), 1);

    // CheckFeatureSupport: ShaderModel (7) capped at 0x66, Options1 (8)
    let sm = base + 0x140;
    g.memory.write_u32(sm, 0x67).unwrap();
    assert_eq!(vcall(&mut g, 13, &[device, 7, sm, 4]), 0);
    assert_eq!(g.memory.read_u32(sm).unwrap(), 0x66);
    let opts1 = base + 0x150;
    assert_eq!(vcall(&mut g, 13, &[device, 8, opts1, 24]), 0);
    assert_eq!(g.memory.read_u32(opts1).unwrap(), 1);

    // GetDeviceRemovedReason (37) + SetName (6)
    assert_eq!(vcall(&mut g, 37, &[device]), 0);
    assert_eq!(vcall(&mut g, 6, &[device, 0]), 0);

    // CreateCommandQueueX (slot 48) with console EngineOrPipe/Queue indices
    let qdesc = base + 0x180;
    g.memory.write_u32(qdesc, 0).unwrap(); // DIRECT
    g.memory.write_u32(qdesc + 4, 0).unwrap();
    g.memory.write_u32(qdesc + 8, 2).unwrap(); // EngineOrPipe
    g.memory.write_u32(qdesc + 12, 1).unwrap(); // Queue
    assert_eq!(vcall(&mut g, 48, &[device, qdesc, iid_q, out]), 0);
    let queue = g.u64_at(out);
    assert_ne!(queue, 0);

    // Queue::GetTimestampFrequency (18) & ChildGetDevice (7)
    let freq = base + 0x1a0;
    assert_eq!(vcall(&mut g, 18, &[queue, freq]), 0);
    assert_eq!(g.u64_at(freq), 100_000_000);
    assert_eq!(vcall(&mut g, 7, &[queue, iid_dev, out]), 0);
    assert_eq!(g.u64_at(out), device);
    assert_eq!(vcall(&mut g, 2, &[device]), 2); // Release ChildGetDevice ref

    // CreateCommandAllocator (9), CreateCommandListX (73), CreateCommittedResourceX (76)
    assert_eq!(vcall(&mut g, 9, &[device, 0, iid_a, out]), 0);
    let alloc = g.u64_at(out);
    assert_eq!(vcall(&mut g, 73, &[device, 0, 0, alloc, 0, iid_l, out]), 0);
    let list = g.u64_at(out);

    let heap_props = base + 0x1c0;
    g.memory.write_bytes(heap_props, &[0; 20]).unwrap();
    g.memory.write_u32(heap_props, 1).unwrap(); // DEFAULT
    let res_desc = base + 0x1e0;
    g.memory.write_bytes(res_desc, &[0; 56]).unwrap();
    g.memory.write_u32(res_desc, 1).unwrap(); // BUFFER
    g.memory.write_u64(res_desc + 16, 1024).unwrap();
    g.memory.write_u32(res_desc + 24, 1).unwrap();
    g.memory.write_u16(res_desc + 28, 1).unwrap();
    g.memory.write_u16(res_desc + 30, 1).unwrap();
    g.memory.write_u32(res_desc + 36, 1).unwrap();
    g.memory.write_u32(res_desc + 44, 1).unwrap();
    assert_eq!(
        vcall(
            &mut g,
            76,
            &[device, heap_props, 0, res_desc, 0, 0, iid_r, out]
        ),
        0
    );
    let res = g.u64_at(out);
    let out_desc = base + 0x240;
    assert_eq!(vcall(&mut g, 10, &[res, out_desc]), out_desc);
    assert_eq!(g.memory.read_u64(out_desc + 16).unwrap(), 1024);

    // Frame pacing slots: SetFrameIntervalX (78), ScheduleFrameEventX (79), WaitFrameEventX (80)
    assert_eq!(vcall(&mut g, 78, &[device, 0, 16_667, 1, 0]), 0);
    assert_eq!(vcall(&mut g, 79, &[device, 0, 0, 0, 0]), 0);
    let token = base + 0x280;
    // Zero-timeout poll with TOKEN_ON_TIMEOUT (flags=2): larp semantics
    // answer S_FALSE, consume no tick, but mint the origin token.
    assert_eq!(vcall(&mut g, 80, &[device, 0, 0, 2, token]), 1);
    assert!(g.u64_at(token) >= 1);

    // Close command list before releasing, then clean COM teardown
    assert_eq!(vcall(&mut g, 9, &[list]), 0);
    assert_eq!(vcall(&mut g, 2, &[list]), 0);
    assert_eq!(vcall(&mut g, 2, &[alloc]), 0);
    assert_eq!(vcall(&mut g, 2, &[res]), 0);
    assert_eq!(vcall(&mut g, 2, &[queue]), 0);
    assert_eq!(vcall(&mut g, 2, &[device]), 0);
    assert_eq!(
        g.state.graphics.lock().unwrap().live_device_count(),
        0,
        "all D3D12_XS objects must be released"
    );
}
