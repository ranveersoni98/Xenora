// SPDX-License-Identifier: GPL-3.0-or-later

//! Unified end-to-end First Light acceptance fixture through ordinary guest
//! D3D12/DXGI COM services and native Apple Silicon Metal.
//!
//! Flow exercised:
//! ```text
//! authored shader container (VS + PS)
//!   -> CCI ingestion
//!   -> pipeline stream parsing
//!   -> explicit GraphicsAbi
//!   -> RDNA2 decoding -> MSL compilation
//!   -> Slot86 (CreatePipelineStateX) -> native Metal PSO preparation
//!   -> ordinary guest command-list state (SetPipelineState, IASetVertexBuffers,
//!      OMSetRenderTargets, ClearRenderTargetView, RSSetViewports)
//!   -> ordinary DrawInstanced + DrawIndexedInstanced (multi-draw pass)
//!   -> ExecuteCommandLists -> native Metal rendering -> GPU completion
//!   -> Fence Signal/GetCompletedValue
//!   -> literal pixel readback + MetalPresenter frame presentation
//! ```

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

mod support;

use std::sync::Arc;

use support::{Guest, SCRATCH, STACK_TOP, routine};
use xenora_loader::cci::{self, ShaderStage};
use xenora_loader::cpu::{ExitReason, Register};
use xenora_loader::graphics::{
    AbiGeometryDraw, CompiledRdna2Pipeline, FenceOperation, GraphicsError, NativeFence,
};
use xenora_loader::pipeline_stream::{
    PipelineStreamBuilder, SubobjectKind, blend_disabled_payload, input_layout_payload,
    rasterizer_payload, render_target_formats_payload, root_signature_payload, sample_desc_payload,
    shader_payload,
};
use xenora_metal::{
    MetalBufferStream, NativeCompute, PreparedPipelineDesc, PreparedRenderPipeline,
};
use xenora_shader::{
    Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics_with_abi,
};

/// Serialize the native GPU acceptance tests, which also lets the numeric
/// Wave64 regression set the production opt-in environment for its own run
/// without racing the authored-path tests in the same binary.
static GPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn gpu_test_lock() -> std::sync::MutexGuard<'static, ()> {
    GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

const VERTEX_CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
const PIXEL_CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");

const R32G32B32A32_FLOAT: u32 = 2;
const CLEAR: [u8; 4] = [9, 8, 7, 255];

const IID_ID3D12DEVICE11: [u8; 16] = [
    0x44, 0xc3, 0x05, 0x54, 0x57, 0xd4, 0x4e, 0x44, 0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39,
];
const IID_QUEUE: [u8; 16] = [
    0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed,
];
const IID_ALLOCATOR: [u8; 16] = [
    0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24,
];
const IID_LIST: [u8; 16] = [
    0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55,
];
const IID_RESOURCE: [u8; 16] = [
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
];
const IID_HEAP: [u8; 16] = [
    0x1d, 0x47, 0xfb, 0x8e, 0x6c, 0x61, 0x49, 0x4f, 0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51,
];
const IID_FENCE: [u8; 16] = [
    0xcf, 0x3d, 0x75, 0x0a, 0xd8, 0xc4, 0x91, 0x4b, 0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76,
];
const IID_DXGI_FACTORY4: [u8; 16] = [
    0x02, 0xea, 0xc6, 0x1b, 0x36, 0xef, 0x4f, 0x46, 0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a,
];

const IID_PIPELINE: [u8; 16] = [
    0xf3, 0x30, 0x5a, 0x76, 0x24, 0xf6, 0x6f, 0x4c, 0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45,
];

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

fn vertex([x, y, z, w]: [f32; 4], [r, g, b, a]: [f32; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (index, value) in [x, y, z, w, r, g, b, a].into_iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    out
}

fn input_element(format: u32, slot: u32, offset: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[12..16].copy_from_slice(&format.to_le_bytes());
    out[16..20].copy_from_slice(&slot.to_le_bytes());
    out[20..24].copy_from_slice(&offset.to_le_bytes());
    out
}

fn install_native_abi_backend(g: &mut Guest, gpu: Arc<NativeCompute>) {
    let compile_gpu = Arc::clone(&gpu);
    let draw_gpu = Arc::clone(&gpu);
    let fence_gpu = Arc::clone(&gpu);
    let mut gfx = g.state.graphics.lock().unwrap();
    // The presented-frame history is opt-in; these acceptance tests read
    // it back through `presented_frames_snapshot`.
    gfx.set_presented_frame_history(true);
    gfx.set_native_fence_factory(move |initial| {
        let fence = fence_gpu
            .new_render_fence(initial)
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        let adapter: NativeFence = Box::new(move |op| {
            match op {
                FenceOperation::CompletedValue => fence.completed_value(),
                FenceOperation::Signal(v) => fence.signal(v),
                FenceOperation::QueueWait { value, timeout } => fence.queue_wait(value, timeout),
                FenceOperation::HostWait { value, timeout } => fence.host_wait(value, timeout),
            }
            .map_err(|e| GraphicsError::BackendError(e.to_string()))
        });
        Ok(adapter)
    })
    .unwrap();
    gfx.set_metal_backend(|_, _, _| unreachable!("ordinary Slot86 path uses abi_pipeline_backend"));
    gfx.set_rdna2_abi_pipeline_backend(
        move |vs, ps, abi| {
            let compiled = compile_graphics_with_abi(Architecture::Gfx1030, vs, ps, abi)
                .map_err(|error| GraphicsError::BackendError(error.to_string()))?;
            let prepared = compile_gpu
                .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
                    compiled.msl.clone(),
                    VERTEX_ENTRY_POINT,
                    PIXEL_ENTRY_POINT,
                ))
                .map_err(|error| GraphicsError::BackendError(error.to_string()))?;
            Ok(CompiledRdna2Pipeline {
                uses_textures: false,
                msl: compiled.msl.into(),
                prepared: Some(Arc::clone(&prepared) as Arc<dyn std::any::Any + Send + Sync>),
                prepared_desc: None,
            })
        },
        move |draw: &AbiGeometryDraw<'_>| {
            let vertex: Vec<MetalBufferStream<'_>> = draw
                .vertex_buffers
                .iter()
                .map(|stream| MetalBufferStream {
                    slot: stream.slot,
                    bytes: &stream.bytes,
                })
                .collect();
            let constants: Vec<MetalBufferStream<'_>> = draw
                .constant_buffers
                .iter()
                .map(|stream| MetalBufferStream {
                    slot: stream.slot,
                    bytes: &stream.bytes,
                })
                .collect();
            let prepared = draw
                .prepared
                .and_then(|any| any.downcast_ref::<PreparedRenderPipeline>())
                .ok_or_else(|| {
                    GraphicsError::BackendError("missing prepared Metal pipeline".to_string())
                })?;
            draw_gpu
                .render_with_prepared_pipeline(
                    prepared,
                    &vertex,
                    &constants,
                    None,
                    draw.vertex_count,
                    draw.instance_count,
                    [draw.viewport.0, draw.viewport.1],
                    draw.clear_color,
                    draw.initial_pixels,
                    None,
                )
                .map_err(|error| GraphicsError::BackendError(error.to_string()))
        },
    );
}

#[test]
fn ordinary_guest_slot86_draw_reaches_native_metal_and_presents() {
    let _lock = gpu_test_lock();
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping native Metal First Light guest test: no Metal device");
        return;
    };
    let gpu = Arc::new(gpu);

    let routines: Vec<Vec<u8>> = (0..90).map(vcall_code).collect();
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", "D3D12XboxCreateDevice"),
            ("dxgi.dll", "CreateDXGIFactory2"),
            ("user32.dll", "RegisterClassExA"),
            ("user32.dll", "CreateWindowExA"),
        ],
        &routines,
    );
    install_native_abi_backend(&mut g, Arc::clone(&gpu));

    // Reserve guest scratch memory in the 0x5_0000..0x6_0000 region (SCRATCH is 0x5_0000..0x5_1000,
    // and we can allocate guest memory via GuestMemory or use offsets within SCRATCH + 0x200..0x1000).
    let base = SCRATCH + 0x200;
    let params = base;
    let iid_dev = base + 0x20;
    let iid_q = base + 0x30;
    let iid_a = base + 0x40;
    let iid_l = base + 0x50;
    let iid_r = base + 0x60;
    let iid_h = base + 0x70;
    let iid_f = base + 0x80;
    let iid_p = base + 0x90;
    let out = base + 0xa0;

    g.memory.write_u32(params, 0x0002_0004).unwrap();
    g.memory.write_bytes(iid_dev, &IID_ID3D12DEVICE11).unwrap();
    g.memory.write_bytes(iid_q, &IID_QUEUE).unwrap();
    g.memory.write_bytes(iid_a, &IID_ALLOCATOR).unwrap();
    g.memory.write_bytes(iid_l, &IID_LIST).unwrap();
    g.memory.write_bytes(iid_r, &IID_RESOURCE).unwrap();
    g.memory.write_bytes(iid_h, &IID_HEAP).unwrap();
    g.memory.write_bytes(iid_f, &IID_FENCE).unwrap();
    g.memory.write_bytes(iid_p, &IID_PIPELINE).unwrap();

    // 1. Create device, queue, allocator, command list, RTV heap, fence.
    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid_dev, out]),
        0
    );
    let device = g.u64_at(out);
    assert_ne!(device, 0);

    let qdesc = base + 0xb0;
    g.memory.write_bytes(qdesc, &[0; 16]).unwrap();
    assert_eq!(vcall(&mut g, 8, &[device, qdesc, iid_q, out]), 0);
    let queue = g.u64_at(out);

    assert_eq!(vcall(&mut g, 9, &[device, 0, iid_a, out]), 0);
    let alloc = g.u64_at(out);

    assert_eq!(vcall(&mut g, 12, &[device, 0, 0, alloc, 0, iid_l, out]), 0);
    let list = g.u64_at(out);

    let hdesc = base + 0xc0;
    g.memory.write_u32(hdesc, 2).unwrap(); // RTV
    g.memory.write_u32(hdesc + 4, 1).unwrap();
    g.memory.write_u32(hdesc + 8, 0).unwrap();
    g.memory.write_u32(hdesc + 12, 0).unwrap();
    assert_eq!(vcall(&mut g, 14, &[device, hdesc, iid_h, out]), 0);
    let rtv_heap = g.u64_at(out);

    assert_eq!(vcall(&mut g, 36, &[device, 0, 0, iid_f, out]), 0);
    let fence = g.u64_at(out);

    // 2. Create DXGI Factory4 + SwapChainForHwnd (4x4 RGBA8) + GetBuffer(0) as render target,
    //    plus an UPLOAD buffer for vertices & indices.
    let iid_fac = base + 0xd0;
    g.memory.write_bytes(iid_fac, &IID_DXGI_FACTORY4).unwrap();
    assert_eq!(g.call("CreateDXGIFactory2", &[0, iid_fac, out]), 0);
    let factory = g.u64_at(out);
    assert_ne!(factory, 0);

    let blob_base = 0x4000_0000u64;
    g.memory
        .map_region(
            blob_base,
            0x4000,
            xenora_loader::memory::MemoryPermissions::READ_WRITE_EXECUTE,
        )
        .unwrap();
    let wnd_proc = blob_base + 0x3000;
    // `mov eax, 1; ret` (WM_NCCREATE requires TRUE/1 so CreateWindowExA succeeds)
    g.memory
        .write_bytes(wnd_proc, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3])
        .unwrap();
    let wnd_name = base + 0x200;
    g.memory.write_bytes(wnd_name, b"Xenora\0").unwrap();
    let wnd_cls = base + 0x220;
    g.memory.write_bytes(wnd_cls, &[0; 80]).unwrap();
    g.memory.write_u32(wnd_cls, 80).unwrap();
    g.memory.write_u64(wnd_cls + 8, wnd_proc).unwrap();
    g.memory.write_u64(wnd_cls + 64, wnd_name).unwrap();
    let atom = g.call("RegisterClassExA", &[wnd_cls]);
    assert_ne!(atom, 0);
    let hwnd = g.call("CreateWindowExA", &[0, atom, 0, 0, 0, 0, 4, 4, 0, 0, 0, 0]);
    assert_ne!(hwnd, 0);
    let sc_desc = base + 0xe0;
    let mut sc_raw = [0u8; 48];
    sc_raw[0..4].copy_from_slice(&4u32.to_le_bytes()); // Width
    sc_raw[4..8].copy_from_slice(&4u32.to_le_bytes()); // Height
    sc_raw[8..12].copy_from_slice(&28u32.to_le_bytes()); // R8G8B8A8_UNORM
    sc_raw[16..20].copy_from_slice(&1u32.to_le_bytes()); // SampleDesc.Count
    sc_raw[24..28].copy_from_slice(&0x20u32.to_le_bytes()); // RENDER_TARGET_OUTPUT
    sc_raw[28..32].copy_from_slice(&2u32.to_le_bytes()); // BufferCount
    sc_raw[36..40].copy_from_slice(&4u32.to_le_bytes()); // FLIP_DISCARD
    g.memory.write_bytes(sc_desc, &sc_raw).unwrap();
    assert_eq!(
        vcall(&mut g, 15, &[factory, queue, hwnd, sc_desc, 0, 0, out]),
        0
    );
    let swapchain = g.u64_at(out);
    assert_ne!(swapchain, 0);
    assert_eq!(vcall(&mut g, 9, &[swapchain, 0, iid_r, out]), 0);
    let target = g.u64_at(out);
    assert_ne!(target, 0);

    let heap_upload = base + 0x130;
    g.memory.write_bytes(heap_upload, &[0; 20]).unwrap();
    g.memory.write_u32(heap_upload, 2).unwrap(); // UPLOAD
    let vb_desc = base + 0x150;
    g.memory.write_bytes(vb_desc, &[0; 56]).unwrap();
    g.memory.write_u32(vb_desc, 1).unwrap(); // BUFFER
    g.memory.write_u64(vb_desc + 16, 256).unwrap();
    g.memory.write_u32(vb_desc + 24, 1).unwrap();
    g.memory.write_u16(vb_desc + 28, 1).unwrap();
    g.memory.write_u16(vb_desc + 30, 1).unwrap();
    g.memory.write_u32(vb_desc + 36, 1).unwrap();
    g.memory.write_u32(vb_desc + 44, 1).unwrap();
    assert_eq!(
        vcall(
            &mut g,
            27,
            &[device, heap_upload, 0, vb_desc, 0xac3, 0, iid_r, out]
        ),
        0
    );
    let vb = g.u64_at(out);

    // Map upload buffer and write 6 vertices (192 bytes) + 3 u32 indices (12 bytes).
    // Triangle 1 (red): covers bottom-left / center; Triangle 2 (green, indexed): covers top-right.
    let map_out = base + 0x190;
    assert_eq!(vcall(&mut g, 8, &[vb, 0, 0, map_out]), 0);
    let vb_ptr = g.u64_at(map_out);
    assert_ne!(vb_ptr, 0);
    let red = [1.0, 0.0, 0.0, 1.0];
    let green = [0.0, 1.0, 0.0, 1.0];
    let verts: Vec<u8> = [
        vertex([-1.0, -1.0, 0.0, 1.0], red),
        vertex([0.0, -1.0, 0.0, 1.0], red),
        vertex([-1.0, 0.0, 0.0, 1.0], red),
        // Second triangle in top-right quadrant:
        vertex([0.0, 0.0, 0.0, 1.0], green),
        vertex([1.0, 0.0, 0.0, 1.0], green),
        vertex([1.0, 1.0, 0.0, 1.0], green),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(vb_ptr, &verts).unwrap();
    let indices: [u32; 3] = [3, 4, 5];
    let idx_bytes: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    g.memory.write_bytes(vb_ptr + 192, &idx_bytes).unwrap();
    assert_eq!(vcall(&mut g, 9, &[vb, 0, 0]), 0);

    // Create RTV at heap start.
    assert_eq!(vcall(&mut g, 9, &[rtv_heap, out]), out); // GetCPUDescriptorHandleForHeapStart
    let rtv_cpu = g.u64_at(out);
    assert_eq!(vcall(&mut g, 20, &[device, target, 0, rtv_cpu]), 0);

    // 3. Author CCI containers, write into guest memory, and call Slot 86 (CreatePipelineStateX).
    let vs_container = cci::build_console_shader(ShaderStage::Vertex, 0x66, VERTEX_CODE, 0, 0);
    let ps_container = cci::build_console_shader(ShaderStage::Pixel, 0x66, PIXEL_CODE, 0, 0);
    let vs_addr = blob_base;
    let ps_addr = blob_base + 0x1000;
    let elem_addr = blob_base + 0x2000;
    let stream_addr = blob_base + 0x2200;
    let pso_desc_addr = blob_base + 0x2800;

    g.memory.write_bytes(vs_addr, &vs_container).unwrap();
    g.memory.write_bytes(ps_addr, &ps_container).unwrap();
    let raw_elems: Vec<u8> = [
        input_element(R32G32B32A32_FLOAT, 0, 0),
        input_element(R32G32B32A32_FLOAT, 0, 16),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(elem_addr, &raw_elems).unwrap();

    let stream = PipelineStreamBuilder::new()
        .subobject(SubobjectKind::RootSignature, &root_signature_payload(0))
        .subobject(
            SubobjectKind::VertexShader,
            &shader_payload(vs_addr, vs_container.len() as u64),
        )
        .subobject(
            SubobjectKind::PixelShader,
            &shader_payload(ps_addr, ps_container.len() as u64),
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
            &input_layout_payload(elem_addr, 2),
        )
        .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
        .subobject(
            SubobjectKind::RenderTargetFormats,
            &render_target_formats_payload(&[28]),
        )
        .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
        .build();
    g.memory.write_bytes(stream_addr, &stream).unwrap();
    g.memory
        .write_u64(pso_desc_addr, stream.len() as u64)
        .unwrap();
    g.memory.write_u64(pso_desc_addr + 8, stream_addr).unwrap();

    assert_eq!(vcall(&mut g, 86, &[device, pso_desc_addr, iid_p, out]), 0);
    let pipeline = g.u64_at(out);
    assert_ne!(pipeline, 0);

    // Transition swapchain backbuffer PRESENT (0) -> RENDER_TARGET (4).
    let barrier_addr = blob_base + 0x2880;
    g.memory.write_bytes(barrier_addr, &[0; 32]).unwrap();
    g.memory.write_u64(barrier_addr + 8, target).unwrap();
    g.memory.write_u32(barrier_addr + 16, u32::MAX).unwrap();
    g.memory.write_u32(barrier_addr + 20, 0).unwrap(); // PRESENT
    g.memory.write_u32(barrier_addr + 24, 4).unwrap(); // RENDER_TARGET
    assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);

    // 4. Record ordinary guest draw commands: SetPipelineState, topology, viewport, RT, clear, VB, DrawInstanced, IB, DrawIndexedInstanced, Close.
    assert_eq!(vcall(&mut g, 25, &[list, pipeline]), 0);
    assert_eq!(vcall(&mut g, 20, &[list, 4]), 0); // TRIANGLELIST

    let vp_addr = blob_base + 0x2900;
    for (i, val) in [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].into_iter().enumerate() {
        g.memory
            .write_u32(vp_addr + i as u64 * 4, val.to_bits())
            .unwrap();
    }
    assert_eq!(vcall(&mut g, 21, &[list, 1, vp_addr]), 0);

    let rtv_ptr = blob_base + 0x2940;
    g.memory.write_u64(rtv_ptr, rtv_cpu).unwrap();
    assert_eq!(vcall(&mut g, 46, &[list, 1, rtv_ptr, 1, 0]), 0);

    let clear_addr = blob_base + 0x2960;
    for (i, c) in CLEAR.into_iter().enumerate() {
        let f = f32::from(c) / 255.0;
        g.memory
            .write_u32(clear_addr + i as u64 * 4, f.to_bits())
            .unwrap();
    }
    assert_eq!(vcall(&mut g, 48, &[list, rtv_cpu, clear_addr, 0, 0]), 0);

    let vb_gpu = vcall(&mut g, 11, &[vb]); // ID3D12Resource::GetGPUVirtualAddress
    assert_ne!(vb_gpu, 0);
    let vbv_addr = blob_base + 0x2980;
    g.memory.write_u64(vbv_addr, vb_gpu).unwrap();
    g.memory.write_u32(vbv_addr + 8, 192).unwrap();
    g.memory.write_u32(vbv_addr + 12, 32).unwrap();
    assert_eq!(vcall(&mut g, 44, &[list, 0, 1, vbv_addr]), 0);

    // Draw #1: red triangle via ordinary DrawInstanced.
    assert_eq!(vcall(&mut g, 12, &[list, 3, 1, 0, 0]), 0);

    // Draw #2: green triangle via ordinary DrawIndexedInstanced in the same render pass.
    let ibv_addr = blob_base + 0x29a0;
    g.memory.write_u64(ibv_addr, vb_gpu + 192).unwrap();
    g.memory.write_u32(ibv_addr + 8, 12).unwrap();
    g.memory.write_u32(ibv_addr + 12, 42).unwrap(); // DXGI_FORMAT_R32_UINT
    assert_eq!(vcall(&mut g, 43, &[list, ibv_addr]), 0);
    assert_eq!(vcall(&mut g, 13, &[list, 3, 1, 0, 0, 0]), 0);

    // Transition swapchain backbuffer RENDER_TARGET (4) -> PRESENT (0).
    g.memory.write_u32(barrier_addr + 20, 4).unwrap(); // RENDER_TARGET
    g.memory.write_u32(barrier_addr + 24, 0).unwrap(); // PRESENT
    assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);

    assert_eq!(vcall(&mut g, 9, &[list]), 0); // Close

    // 5. ExecuteCommandLists + Fence Signal + Fence GetCompletedValue.
    let lists_arr = blob_base + 0x29c0;
    g.memory.write_u64(lists_arr, list).unwrap();
    assert_eq!(vcall(&mut g, 10, &[queue, 1, lists_arr]), 0);
    assert_eq!(vcall(&mut g, 14, &[queue, fence, 1]), 0);
    {
        let expected = 1;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut completed = vcall(&mut g, 8, &[fence]);
        while completed < expected && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
            completed = vcall(&mut g, 8, &[fence]);
        }
        assert_eq!(completed, expected, "Metal fence completion");
    }

    // 6. Present through IDXGISwapChain3::Present and verify literal pixel readback + MetalPresenter.
    assert_eq!(vcall(&mut g, 8, &[swapchain, 0, 0]), 0);
    let pixels = {
        let gfx = g.state.graphics.lock().unwrap();
        let frames = gfx.presented_frames_snapshot();
        assert_eq!(frames.len(), 1, "expected 1 presented guest frame");
        assert_eq!(frames[0].draw_count, 2);
        assert_eq!((frames[0].width, frames[0].height), (4, 4));
        frames[0].pixels.clone()
    };
    assert_eq!(pixels.len(), 4 * 4 * 4);
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let at = (y * 4 + x) * 4;
        pixels[at..at + 4].try_into().unwrap()
    };
    // Bottom-left pixel (0, 3) is inside the red triangle; top-right (3, 0) is inside the green triangle.
    assert_eq!(pixel(0, 3), [255, 0, 0, 255], "Draw #1 red triangle");
    assert_eq!(
        pixel(3, 0),
        [0, 255, 0, 255],
        "Draw #2 green indexed triangle"
    );
    // Top-left pixel (0, 0) is uncovered and preserves the clear colour.
    assert_eq!(pixel(0, 0), CLEAR, "uncovered pixel keeps clear color");

    // Upload the completed guest frame through MetalPresenter and verify readback.
    let mut presenter = gpu
        .new_headless_presenter(4, 4)
        .expect("create MetalPresenter");
    let frame = presenter.acquire_frame().expect("acquire present frame");
    frame.encode_upload_rgba8(&pixels).expect("upload rgba8");
    let presented = frame.finish_and_wait().expect("present guest frame");
    assert_eq!(presented.sequence, 1);
    assert_eq!(presenter.extent(), (4, 4));
    assert_eq!(presenter.completed_sequence(), 1);
    assert_eq!(presenter.stats().frames_submitted, 1);
}

#[test]
fn ordinary_guest_root_sig_instanced_multiframe_present() {
    let _lock = gpu_test_lock();
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping native Metal multi-frame guest test: no Metal device");
        return;
    };
    let gpu = Arc::new(gpu);

    let routines: Vec<Vec<u8>> = (0..90).map(vcall_code).collect();
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", "D3D12XboxCreateDevice"),
            ("d3d12.dll", "D3D12SerializeVersionedRootSignature"),
            ("dxgi.dll", "CreateDXGIFactory2"),
            ("user32.dll", "RegisterClassExA"),
            ("user32.dll", "CreateWindowExA"),
        ],
        &routines,
    );
    install_native_abi_backend(&mut g, Arc::clone(&gpu));

    let base = SCRATCH + 0x200;
    let params = base;
    let iid_dev = base + 0x20;
    let iid_q = base + 0x30;
    let iid_a = base + 0x40;
    let iid_l = base + 0x50;
    let iid_r = base + 0x60;
    let iid_h = base + 0x70;
    let iid_f = base + 0x80;
    let iid_p = base + 0x90;
    let out = base + 0xa0;

    g.memory.write_u32(params, 0x0002_0004).unwrap();
    g.memory.write_bytes(iid_dev, &IID_ID3D12DEVICE11).unwrap();
    g.memory.write_bytes(iid_q, &IID_QUEUE).unwrap();
    g.memory.write_bytes(iid_a, &IID_ALLOCATOR).unwrap();
    g.memory.write_bytes(iid_l, &IID_LIST).unwrap();
    g.memory.write_bytes(iid_r, &IID_RESOURCE).unwrap();
    g.memory.write_bytes(iid_h, &IID_HEAP).unwrap();
    g.memory.write_bytes(iid_f, &IID_FENCE).unwrap();
    g.memory.write_bytes(iid_p, &IID_PIPELINE).unwrap();

    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid_dev, out]),
        0
    );
    let device = g.u64_at(out);
    let qdesc = base + 0xb0;
    g.memory.write_bytes(qdesc, &[0; 16]).unwrap();
    assert_eq!(vcall(&mut g, 8, &[device, qdesc, iid_q, out]), 0);
    let queue = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[device, 0, iid_a, out]), 0);
    let alloc = g.u64_at(out);
    assert_eq!(vcall(&mut g, 12, &[device, 0, 0, alloc, 0, iid_l, out]), 0);
    let list = g.u64_at(out);

    let hdesc = base + 0xc0;
    g.memory.write_u32(hdesc, 2).unwrap(); // RTV
    g.memory.write_u32(hdesc + 4, 2).unwrap(); // 2 RTV slots for 2 swapchain backbuffers
    assert_eq!(vcall(&mut g, 14, &[device, hdesc, iid_h, out]), 0);
    let rtv_heap = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[rtv_heap, out]), out);
    let rtv_base = g.u64_at(out);
    let rtv_inc = vcall(&mut g, 15, &[device, 2]);
    assert_eq!(vcall(&mut g, 36, &[device, 0, 0, iid_f, out]), 0);
    let fence = g.u64_at(out);

    let blob_base = 0x4000_0000u64;
    g.memory
        .map_region(
            blob_base,
            0x8000,
            xenora_loader::memory::MemoryPermissions::READ_WRITE_EXECUTE,
        )
        .unwrap();
    let wnd_proc = blob_base + 0x7000;
    g.memory
        .write_bytes(wnd_proc, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3])
        .unwrap();
    let wnd_name = base + 0x200;
    g.memory.write_bytes(wnd_name, b"Xenora16\0").unwrap();
    let wnd_cls = base + 0x220;
    g.memory.write_bytes(wnd_cls, &[0; 80]).unwrap();
    g.memory.write_u32(wnd_cls, 80).unwrap();
    g.memory.write_u64(wnd_cls + 8, wnd_proc).unwrap();
    g.memory.write_u64(wnd_cls + 64, wnd_name).unwrap();
    let atom = g.call("RegisterClassExA", &[wnd_cls]);
    let hwnd = g.call(
        "CreateWindowExA",
        &[0, atom, 0, 0, 0, 0, 16, 16, 0, 0, 0, 0],
    );
    assert_ne!(hwnd, 0);

    let iid_fac = base + 0xd0;
    g.memory.write_bytes(iid_fac, &IID_DXGI_FACTORY4).unwrap();
    assert_eq!(g.call("CreateDXGIFactory2", &[0, iid_fac, out]), 0);
    let factory = g.u64_at(out);
    let sc_desc = base + 0xe0;
    let mut sc_raw = [0u8; 48];
    sc_raw[0..4].copy_from_slice(&16u32.to_le_bytes());
    sc_raw[4..8].copy_from_slice(&16u32.to_le_bytes());
    sc_raw[8..12].copy_from_slice(&28u32.to_le_bytes());
    sc_raw[16..20].copy_from_slice(&1u32.to_le_bytes());
    sc_raw[24..28].copy_from_slice(&0x20u32.to_le_bytes());
    sc_raw[28..32].copy_from_slice(&2u32.to_le_bytes());
    sc_raw[36..40].copy_from_slice(&4u32.to_le_bytes());
    g.memory.write_bytes(sc_desc, &sc_raw).unwrap();
    assert_eq!(
        vcall(&mut g, 15, &[factory, queue, hwnd, sc_desc, 0, 0, out]),
        0
    );
    let swapchain = g.u64_at(out);
    let mut targets = [0u64; 2];
    for (idx, t) in targets.iter_mut().enumerate() {
        assert_eq!(vcall(&mut g, 9, &[swapchain, idx as u64, iid_r, out]), 0);
        *t = g.u64_at(out);
        assert_eq!(
            vcall(
                &mut g,
                20,
                &[device, *t, 0, rtv_base + idx as u64 * rtv_inc]
            ),
            0
        );
    }

    // Create UPLOAD vertex buffer holding 3 distinct coloured triangles (one per frame).
    let heap_upload = base + 0x130;
    g.memory.write_bytes(heap_upload, &[0; 20]).unwrap();
    g.memory.write_u32(heap_upload, 2).unwrap();
    let vb_desc = base + 0x150;
    g.memory.write_bytes(vb_desc, &[0; 56]).unwrap();
    g.memory.write_u32(vb_desc, 1).unwrap();
    g.memory.write_u64(vb_desc + 16, 512).unwrap();
    g.memory.write_u32(vb_desc + 24, 1).unwrap();
    g.memory.write_u16(vb_desc + 28, 1).unwrap();
    g.memory.write_u16(vb_desc + 30, 1).unwrap();
    g.memory.write_u32(vb_desc + 36, 1).unwrap();
    g.memory.write_u32(vb_desc + 44, 1).unwrap();
    assert_eq!(
        vcall(
            &mut g,
            27,
            &[device, heap_upload, 0, vb_desc, 0xac3, 0, iid_r, out]
        ),
        0
    );
    let vb = g.u64_at(out);
    let map_out = base + 0x190;
    assert_eq!(vcall(&mut g, 8, &[vb, 0, 0, map_out]), 0);
    let vb_ptr = g.u64_at(map_out);
    let frame_colors = [
        [1.0f32, 0.0, 0.0, 1.0],
        [0.0f32, 1.0, 0.0, 1.0],
        [0.0f32, 0.0, 1.0, 1.0],
    ];
    for (frame_idx, color) in frame_colors.iter().enumerate() {
        let verts: Vec<u8> = [
            vertex([-1.0, -1.0, 0.0, 1.0], *color),
            vertex([3.0, -1.0, 0.0, 1.0], *color),
            vertex([-1.0, 3.0, 0.0, 1.0], *color),
        ]
        .into_iter()
        .flatten()
        .collect();
        g.memory
            .write_bytes(vb_ptr + (frame_idx as u64) * 96, &verts)
            .unwrap();
    }
    assert_eq!(vcall(&mut g, 9, &[vb, 0, 0]), 0);
    let vb_gpu = vcall(&mut g, 11, &[vb]);

    // Slot 86 PSO.
    let vs_container = cci::build_console_shader(ShaderStage::Vertex, 0x66, VERTEX_CODE, 0, 0);
    let ps_container = cci::build_console_shader(ShaderStage::Pixel, 0x66, PIXEL_CODE, 0, 0);
    let vs_addr = blob_base;
    let ps_addr = blob_base + 0x1000;
    let elem_addr = blob_base + 0x2000;
    let stream_addr = blob_base + 0x2200;
    let pso_desc_addr = blob_base + 0x2800;
    g.memory.write_bytes(vs_addr, &vs_container).unwrap();
    g.memory.write_bytes(ps_addr, &ps_container).unwrap();
    let raw_elems: Vec<u8> = [
        input_element(R32G32B32A32_FLOAT, 0, 0),
        input_element(R32G32B32A32_FLOAT, 0, 16),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(elem_addr, &raw_elems).unwrap();
    let stream = PipelineStreamBuilder::new()
        .subobject(SubobjectKind::RootSignature, &root_signature_payload(0))
        .subobject(
            SubobjectKind::VertexShader,
            &shader_payload(vs_addr, vs_container.len() as u64),
        )
        .subobject(
            SubobjectKind::PixelShader,
            &shader_payload(ps_addr, ps_container.len() as u64),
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
            &input_layout_payload(elem_addr, 2),
        )
        .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
        .subobject(
            SubobjectKind::RenderTargetFormats,
            &render_target_formats_payload(&[28]),
        )
        .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
        .build();
    g.memory.write_bytes(stream_addr, &stream).unwrap();
    g.memory
        .write_u64(pso_desc_addr, stream.len() as u64)
        .unwrap();
    g.memory.write_u64(pso_desc_addr + 8, stream_addr).unwrap();
    assert_eq!(vcall(&mut g, 86, &[device, pso_desc_addr, iid_p, out]), 0);
    let pipeline = g.u64_at(out);

    let barrier_addr = blob_base + 0x2880;
    let vp_addr = blob_base + 0x2900;
    for (i, val) in [0.0f32, 0.0, 16.0, 16.0, 0.0, 1.0].into_iter().enumerate() {
        g.memory
            .write_u32(vp_addr + i as u64 * 4, val.to_bits())
            .unwrap();
    }
    let clear_addr = blob_base + 0x2960;
    for (i, c) in CLEAR.into_iter().enumerate() {
        g.memory
            .write_u32(clear_addr + i as u64 * 4, (f32::from(c) / 255.0).to_bits())
            .unwrap();
    }
    let rtv_ptr = blob_base + 0x2940;
    let vbv_addr = blob_base + 0x2980;
    let lists_arr = blob_base + 0x29c0;
    g.memory.write_u64(lists_arr, list).unwrap();

    let mut presenter = gpu
        .new_headless_presenter(16, 16)
        .expect("create 16x16 MetalPresenter");

    for frame_idx in 0..3u64 {
        if frame_idx > 0 {
            assert_eq!(vcall(&mut g, 10, &[list, alloc, 0]), 0); // Reset
        }
        let back_idx = (frame_idx % 2) as usize;
        let target = targets[back_idx];
        let rtv_cpu = rtv_base + back_idx as u64 * rtv_inc;

        g.memory.write_bytes(barrier_addr, &[0; 32]).unwrap();
        g.memory.write_u64(barrier_addr + 8, target).unwrap();
        g.memory.write_u32(barrier_addr + 16, u32::MAX).unwrap();
        g.memory.write_u32(barrier_addr + 20, 0).unwrap();
        g.memory.write_u32(barrier_addr + 24, 4).unwrap();
        assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);

        assert_eq!(vcall(&mut g, 25, &[list, pipeline]), 0);
        assert_eq!(vcall(&mut g, 20, &[list, 4]), 0);
        assert_eq!(vcall(&mut g, 21, &[list, 1, vp_addr]), 0);
        g.memory.write_u64(rtv_ptr, rtv_cpu).unwrap();
        assert_eq!(vcall(&mut g, 46, &[list, 1, rtv_ptr, 1, 0]), 0);
        assert_eq!(vcall(&mut g, 48, &[list, rtv_cpu, clear_addr, 0, 0]), 0);

        g.memory
            .write_u64(vbv_addr, vb_gpu + frame_idx * 96)
            .unwrap();
        g.memory.write_u32(vbv_addr + 8, 96).unwrap();
        g.memory.write_u32(vbv_addr + 12, 32).unwrap();
        assert_eq!(vcall(&mut g, 44, &[list, 0, 1, vbv_addr]), 0);

        // Instanced draw (2 instances) across consecutive frames.
        assert_eq!(vcall(&mut g, 12, &[list, 3, 2, 0, 0]), 0);

        g.memory.write_u32(barrier_addr + 20, 4).unwrap();
        g.memory.write_u32(barrier_addr + 24, 0).unwrap();
        assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);
        assert_eq!(vcall(&mut g, 9, &[list]), 0);

        assert_eq!(vcall(&mut g, 10, &[queue, 1, lists_arr]), 0);
        assert_eq!(vcall(&mut g, 14, &[queue, fence, frame_idx + 1]), 0);
        {
            let expected = frame_idx + 1;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let mut completed = vcall(&mut g, 8, &[fence]);
            while completed < expected && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
                completed = vcall(&mut g, 8, &[fence]);
            }
            assert_eq!(completed, expected, "Metal fence completion");
        }
        assert_eq!(vcall(&mut g, 8, &[swapchain, 0, 0]), 0);

        let frame_pixels = {
            let gfx = g.state.graphics.lock().unwrap();
            let frames = gfx.presented_frames_snapshot();
            assert_eq!(frames.len(), (frame_idx + 1) as usize);
            frames[frame_idx as usize].pixels.clone()
        };
        let pframe = presenter.acquire_frame().expect("acquire present frame");
        pframe.encode_upload_rgba8(&frame_pixels).expect("upload");
        let presented = pframe.finish_and_wait().expect("present");
        assert_eq!(presented.sequence, frame_idx + 1);
    }

    let expected_colors: [[u8; 4]; 3] = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
    let gfx = g.state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(frames.len(), 3);
    for (idx, frame) in frames.iter().enumerate() {
        assert_eq!((frame.width, frame.height), (16, 16));
        assert_eq!(frame.draw_count, 1);
        assert_eq!(frame.pixels, expected_colors[idx].repeat(16 * 16));
    }
    assert_eq!(presenter.completed_sequence(), 3);
    assert_eq!(presenter.stats().frames_submitted, 3);
}

#[test]
fn ordinary_guest_root_cbv128_changes_rendered_pixels() {
    let _lock = gpu_test_lock();
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping native Metal CBV128 guest test: no Metal device");
        return;
    };
    let gpu = Arc::new(gpu);

    let routines: Vec<Vec<u8>> = (0..90).map(vcall_code).collect();
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", "D3D12XboxCreateDevice"),
            ("d3d12.dll", "D3D12SerializeVersionedRootSignature"),
            ("dxgi.dll", "CreateDXGIFactory2"),
            ("user32.dll", "RegisterClassExA"),
            ("user32.dll", "CreateWindowExA"),
        ],
        &routines,
    );
    install_native_abi_backend(&mut g, Arc::clone(&gpu));

    let base = SCRATCH + 0x200;
    let params = base;
    let iid_dev = base + 0x20;
    let iid_q = base + 0x30;
    let iid_a = base + 0x40;
    let iid_l = base + 0x50;
    let iid_r = base + 0x60;
    let iid_h = base + 0x70;
    let iid_f = base + 0x80;
    let iid_p = base + 0x90;
    let out = base + 0xa0;

    g.memory.write_u32(params, 0x0002_0004).unwrap();
    g.memory.write_bytes(iid_dev, &IID_ID3D12DEVICE11).unwrap();
    g.memory.write_bytes(iid_q, &IID_QUEUE).unwrap();
    g.memory.write_bytes(iid_a, &IID_ALLOCATOR).unwrap();
    g.memory.write_bytes(iid_l, &IID_LIST).unwrap();
    g.memory.write_bytes(iid_r, &IID_RESOURCE).unwrap();
    g.memory.write_bytes(iid_h, &IID_HEAP).unwrap();
    g.memory.write_bytes(iid_f, &IID_FENCE).unwrap();
    g.memory.write_bytes(iid_p, &IID_PIPELINE).unwrap();

    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid_dev, out]),
        0
    );
    let device = g.u64_at(out);
    let qdesc = base + 0xb0;
    g.memory.write_bytes(qdesc, &[0; 16]).unwrap();
    assert_eq!(vcall(&mut g, 8, &[device, qdesc, iid_q, out]), 0);
    let queue = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[device, 0, iid_a, out]), 0);
    let alloc = g.u64_at(out);
    assert_eq!(vcall(&mut g, 12, &[device, 0, 0, alloc, 0, iid_l, out]), 0);
    let list = g.u64_at(out);

    let hdesc = base + 0xc0;
    g.memory.write_u32(hdesc, 2).unwrap();
    g.memory.write_u32(hdesc + 4, 2).unwrap();
    assert_eq!(vcall(&mut g, 14, &[device, hdesc, iid_h, out]), 0);
    let rtv_heap = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[rtv_heap, out]), out);
    let rtv_base = g.u64_at(out);
    let rtv_inc = vcall(&mut g, 15, &[device, 2]);
    assert_eq!(vcall(&mut g, 36, &[device, 0, 0, iid_f, out]), 0);
    let fence = g.u64_at(out);

    let blob_base = 0x4000_0000u64;
    g.memory
        .map_region(
            blob_base,
            0x8000,
            xenora_loader::memory::MemoryPermissions::READ_WRITE_EXECUTE,
        )
        .unwrap();
    let wnd_proc = blob_base + 0x7000;
    g.memory
        .write_bytes(wnd_proc, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3])
        .unwrap();
    let wnd_name = base + 0x200;
    g.memory.write_bytes(wnd_name, b"XenoraCbv\0").unwrap();
    let wnd_cls = base + 0x220;
    g.memory.write_bytes(wnd_cls, &[0; 80]).unwrap();
    g.memory.write_u32(wnd_cls, 80).unwrap();
    g.memory.write_u64(wnd_cls + 8, wnd_proc).unwrap();
    g.memory.write_u64(wnd_cls + 64, wnd_name).unwrap();
    let atom = g.call("RegisterClassExA", &[wnd_cls]);
    let hwnd = g.call("CreateWindowExA", &[0, atom, 0, 0, 0, 0, 8, 8, 0, 0, 0, 0]);
    assert_ne!(hwnd, 0);

    let iid_fac = base + 0xd0;
    g.memory.write_bytes(iid_fac, &IID_DXGI_FACTORY4).unwrap();
    assert_eq!(g.call("CreateDXGIFactory2", &[0, iid_fac, out]), 0);
    let factory = g.u64_at(out);
    let sc_desc = base + 0xe0;
    let mut sc_raw = [0u8; 48];
    sc_raw[0..4].copy_from_slice(&8u32.to_le_bytes());
    sc_raw[4..8].copy_from_slice(&8u32.to_le_bytes());
    sc_raw[8..12].copy_from_slice(&28u32.to_le_bytes());
    sc_raw[16..20].copy_from_slice(&1u32.to_le_bytes());
    sc_raw[24..28].copy_from_slice(&0x20u32.to_le_bytes());
    sc_raw[28..32].copy_from_slice(&2u32.to_le_bytes());
    sc_raw[36..40].copy_from_slice(&4u32.to_le_bytes());
    g.memory.write_bytes(sc_desc, &sc_raw).unwrap();
    assert_eq!(
        vcall(&mut g, 15, &[factory, queue, hwnd, sc_desc, 0, 0, out]),
        0
    );
    let swapchain = g.u64_at(out);
    let mut targets = [0u64; 2];
    for (idx, t) in targets.iter_mut().enumerate() {
        assert_eq!(vcall(&mut g, 9, &[swapchain, idx as u64, iid_r, out]), 0);
        *t = g.u64_at(out);
        assert_eq!(
            vcall(
                &mut g,
                20,
                &[device, *t, 0, rtv_base + idx as u64 * rtv_inc]
            ),
            0
        );
    }

    // Serialize + create a Root Signature with 1 Root CBV parameter (b0, space 0).
    let rs_param = blob_base + 0x4000;
    g.memory.write_bytes(rs_param, &[0; 24]).unwrap();
    g.memory.write_u32(rs_param, 2).unwrap(); // D3D12_ROOT_PARAMETER_TYPE_CBV
    let rs_desc = blob_base + 0x4040;
    g.memory.write_bytes(rs_desc, &[0; 48]).unwrap();
    g.memory.write_u32(rs_desc, 2).unwrap(); // D3D_ROOT_SIGNATURE_VERSION_1_1
    g.memory.write_u32(rs_desc + 8, 1).unwrap(); // NumParameters = 1
    g.memory.write_u64(rs_desc + 16, rs_param).unwrap(); // pParameters
    let blob_out = blob_base + 0x4080;
    let err_out = blob_base + 0x4088;
    assert_eq!(
        g.call(
            "D3D12SerializeVersionedRootSignature",
            &[rs_desc, blob_out, err_out]
        ),
        0
    );
    let rs_blob = g.u64_at(blob_out);
    let rs_ptr = vcall(&mut g, 3, &[rs_blob]);
    let rs_len = vcall(&mut g, 4, &[rs_blob]);
    let iid_rs = blob_base + 0x40a0;
    // IID_ID3D12RootSignature = {c54a6b66-72df-4ee8-8be5-a946a1429214}
    g.memory
        .write_bytes(
            iid_rs,
            &[
                0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42,
                0x92, 0x14,
            ],
        )
        .unwrap();
    assert_eq!(
        vcall(&mut g, 16, &[device, 0, rs_ptr, rs_len, iid_rs, out]),
        0
    );
    let root_sig = g.u64_at(out);

    // Create UPLOAD buffer holding vertices + a 128-byte CBV at offset 128.
    let heap_upload = base + 0x130;
    g.memory.write_bytes(heap_upload, &[0; 20]).unwrap();
    g.memory.write_u32(heap_upload, 2).unwrap();
    let vb_desc = base + 0x150;
    g.memory.write_bytes(vb_desc, &[0; 56]).unwrap();
    g.memory.write_u32(vb_desc, 1).unwrap();
    g.memory.write_u64(vb_desc + 16, 512).unwrap();
    g.memory.write_u32(vb_desc + 24, 1).unwrap();
    g.memory.write_u16(vb_desc + 28, 1).unwrap();
    g.memory.write_u16(vb_desc + 30, 1).unwrap();
    g.memory.write_u32(vb_desc + 36, 1).unwrap();
    g.memory.write_u32(vb_desc + 44, 1).unwrap();
    assert_eq!(
        vcall(
            &mut g,
            27,
            &[device, heap_upload, 0, vb_desc, 0xac3, 0, iid_r, out]
        ),
        0
    );
    let buf = g.u64_at(out);
    let map_out = base + 0x190;
    assert_eq!(vcall(&mut g, 8, &[buf, 0, 0, map_out]), 0);
    let buf_ptr = g.u64_at(map_out);
    let verts: Vec<u8> = [
        vertex([-1.0, -1.0, 0.0, 1.0], [0.0; 4]),
        vertex([3.0, -1.0, 0.0, 1.0], [0.0; 4]),
        vertex([-1.0, 3.0, 0.0, 1.0], [0.0; 4]),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(buf_ptr, &verts).unwrap();
    let buf_gpu = vcall(&mut g, 11, &[buf]);
    let cbv128_gpu = buf_gpu + 128;

    // Vertex shader: copy s0..s3 (from 128-byte CBV) into v4..v7 before `x9-varying-vs.bin`.
    let mut cbv_vs = Vec::new();
    for word in [0x7e08_0200u32, 0x7e0a_0201, 0x7e0c_0202, 0x7e0e_0203] {
        cbv_vs.extend_from_slice(&word.to_le_bytes());
    }
    cbv_vs.extend_from_slice(VERTEX_CODE);
    // FSSM user_sgprs = 32 -> 128-byte ConstantBuffer at slot 1!
    let vs_container = cci::build_console_shader(ShaderStage::Vertex, 0x66, &cbv_vs, 32, 0);
    let ps_container = cci::build_console_shader(ShaderStage::Pixel, 0x66, PIXEL_CODE, 32, 0);

    let vs_addr = blob_base;
    let ps_addr = blob_base + 0x1000;
    let elem_addr = blob_base + 0x2000;
    let stream_addr = blob_base + 0x2200;
    let pso_desc_addr = blob_base + 0x2800;
    g.memory.write_bytes(vs_addr, &vs_container).unwrap();
    g.memory.write_bytes(ps_addr, &ps_container).unwrap();
    let raw_elems: Vec<u8> = [
        input_element(R32G32B32A32_FLOAT, 0, 0),
        input_element(R32G32B32A32_FLOAT, 0, 16),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(elem_addr, &raw_elems).unwrap();
    let stream = PipelineStreamBuilder::new()
        .subobject(
            SubobjectKind::RootSignature,
            &root_signature_payload(root_sig),
        )
        .subobject(
            SubobjectKind::VertexShader,
            &shader_payload(vs_addr, vs_container.len() as u64),
        )
        .subobject(
            SubobjectKind::PixelShader,
            &shader_payload(ps_addr, ps_container.len() as u64),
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
            &input_layout_payload(elem_addr, 2),
        )
        .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
        .subobject(
            SubobjectKind::RenderTargetFormats,
            &render_target_formats_payload(&[28]),
        )
        .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
        .build();
    g.memory.write_bytes(stream_addr, &stream).unwrap();
    g.memory
        .write_u64(pso_desc_addr, stream.len() as u64)
        .unwrap();
    g.memory.write_u64(pso_desc_addr + 8, stream_addr).unwrap();
    assert_eq!(vcall(&mut g, 86, &[device, pso_desc_addr, iid_p, out]), 0);
    let pipeline = g.u64_at(out);

    let barrier_addr = blob_base + 0x2880;
    let vp_addr = blob_base + 0x2900;
    for (i, val) in [0.0f32, 0.0, 8.0, 8.0, 0.0, 1.0].into_iter().enumerate() {
        g.memory
            .write_u32(vp_addr + i as u64 * 4, val.to_bits())
            .unwrap();
    }
    let clear_addr = blob_base + 0x2960;
    for (i, c) in CLEAR.into_iter().enumerate() {
        g.memory
            .write_u32(clear_addr + i as u64 * 4, (f32::from(c) / 255.0).to_bits())
            .unwrap();
    }
    let rtv_ptr = blob_base + 0x2940;
    let vbv_addr = blob_base + 0x2980;
    let lists_arr = blob_base + 0x29c0;
    g.memory.write_u64(lists_arr, list).unwrap();

    let cbv_colors = [[1.0f32, 0.0, 0.0, 1.0], [0.0f32, 0.0, 1.0, 1.0]];
    for (frame_idx, color) in cbv_colors.iter().enumerate() {
        let mut cbv_bytes = [0u8; 128];
        for (i, f) in color.iter().enumerate() {
            cbv_bytes[i * 4..i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
        g.memory.write_bytes(buf_ptr + 128, &cbv_bytes).unwrap();
        if frame_idx > 0 {
            assert_eq!(vcall(&mut g, 10, &[list, alloc, 0]), 0);
        }
        let target = targets[frame_idx % 2];
        let rtv_cpu = rtv_base + (frame_idx as u64 % 2) * rtv_inc;

        g.memory.write_bytes(barrier_addr, &[0; 32]).unwrap();
        g.memory.write_u64(barrier_addr + 8, target).unwrap();
        g.memory.write_u32(barrier_addr + 16, u32::MAX).unwrap();
        g.memory.write_u32(barrier_addr + 20, 0).unwrap();
        g.memory.write_u32(barrier_addr + 24, 4).unwrap();
        assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);

        assert_eq!(vcall(&mut g, 25, &[list, pipeline]), 0);
        assert_eq!(vcall(&mut g, 30, &[list, root_sig]), 0);
        assert_eq!(vcall(&mut g, 38, &[list, 0, cbv128_gpu]), 0); // SetGraphicsRootConstantBufferView
        assert_eq!(vcall(&mut g, 20, &[list, 4]), 0);
        assert_eq!(vcall(&mut g, 21, &[list, 1, vp_addr]), 0);
        g.memory.write_u64(rtv_ptr, rtv_cpu).unwrap();
        assert_eq!(vcall(&mut g, 46, &[list, 1, rtv_ptr, 1, 0]), 0);
        assert_eq!(vcall(&mut g, 48, &[list, rtv_cpu, clear_addr, 0, 0]), 0);

        g.memory.write_u64(vbv_addr, buf_gpu).unwrap();
        g.memory.write_u32(vbv_addr + 8, 96).unwrap();
        g.memory.write_u32(vbv_addr + 12, 32).unwrap();
        assert_eq!(vcall(&mut g, 44, &[list, 0, 1, vbv_addr]), 0);
        assert_eq!(vcall(&mut g, 12, &[list, 3, 1, 0, 0]), 0);

        g.memory.write_u32(barrier_addr + 20, 4).unwrap();
        g.memory.write_u32(barrier_addr + 24, 0).unwrap();
        assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);
        assert_eq!(vcall(&mut g, 9, &[list]), 0);
        assert_eq!(vcall(&mut g, 10, &[queue, 1, lists_arr]), 0);
        assert_eq!(vcall(&mut g, 14, &[queue, fence, frame_idx as u64 + 1]), 0);
        {
            let expected = frame_idx as u64 + 1;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let mut completed = vcall(&mut g, 8, &[fence]);
            while completed < expected && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
                completed = vcall(&mut g, 8, &[fence]);
            }
            assert_eq!(completed, expected, "Metal fence completion");
        }
        assert_eq!(vcall(&mut g, 8, &[swapchain, 0, 0]), 0);
    }

    let gfx = g.state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].pixels, [255, 0, 0, 255].repeat(8 * 8));
    assert_eq!(frames[1].pixels, [0, 0, 255, 255].repeat(8 * 8));
}

/// A paired Wave64 numeric fixture: one stage record with a descriptor-table
/// CBV whose `s_buffer_load_dwordx4` is actually consumed, and one stage with
/// no resources. The records are independently authored here; nothing is read
/// back from the production resolver.
fn numeric_wave64_fssm(vs_code: &[u8], ps_code: &[u8]) -> Vec<u8> {
    const VS_RECORD: usize = 112;
    const PS_RECORD: usize = 208;
    const VS_CODE: usize = 320;
    const PS_CODE: usize = 368;
    const VS_ROOTS: usize = 416;
    const VS_USED: usize = 440;
    const PAYLOAD: usize = 512;
    let mut p = vec![0u8; PAYLOAD];
    let put32 = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let put64 = |b: &mut [u8], at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    put64(&mut p, 0, 6);
    put64(&mut p, 40, VS_RECORD as u64);
    put64(&mut p, 48, PS_RECORD as u64);
    let record = |p: &mut [u8],
                  at: usize,
                  code: usize,
                  size: usize,
                  roots: usize,
                  used: usize,
                  rc: u32,
                  uc: u32| {
        put64(p, at, code as u64);
        put64(p, at + 8, size as u64);
        put64(p, at + 0x28, roots as u64);
        put64(p, at + 0x30, used as u64);
        put32(p, at + 0x38, rc);
        put32(p, at + 0x3c, uc);
        put32(p, at + 0x50, 8);
    };
    record(
        &mut p,
        VS_RECORD,
        VS_CODE,
        vs_code.len(),
        VS_ROOTS,
        VS_USED,
        1,
        1,
    );
    record(&mut p, PS_RECORD, PS_CODE, ps_code.len(), 0, 0, 0, 0);
    p[VS_CODE..VS_CODE + vs_code.len()].copy_from_slice(vs_code);
    p[PS_CODE..PS_CODE + ps_code.len()].copy_from_slice(ps_code);
    // Root: a descriptor table (kind 3) exposing CBV b2 through slot 0.
    put32(&mut p, VS_ROOTS, 3);
    put32(&mut p, VS_ROOTS + 4, 0);
    put32(&mut p, VS_ROOTS + 8, 1);
    put32(&mut p, VS_ROOTS + 12, 2);
    p[VS_ROOTS + 16] = 0;
    p[VS_ROOTS + 17] = 0;
    // Used: four-dword CBV descriptor at slot 0, read through s0.
    p[VS_USED] = 2;
    p[VS_USED + 1] = 3;
    put32(&mut p, VS_USED + 4, 0);
    put32(&mut p, VS_USED + 8, 2);
    put32(&mut p, VS_USED + 12, 0);
    p[VS_USED + 16] = 4;
    p[VS_USED + 17] = 0;
    p[VS_USED + 18] = 0;
    let mut fssm = vec![0u8; 16];
    fssm[..4].copy_from_slice(b"FSSM");
    fssm[4..8].copy_from_slice(&0x101u32.to_le_bytes());
    fssm[8..16].copy_from_slice(&(PAYLOAD as u64).to_le_bytes());
    fssm.extend_from_slice(&p);
    fssm
}

fn native_v44_blend(b: [u8; 8]) -> Result<xenora_metal::PreparedBlendAttachment, GraphicsError> {
    use xenora_metal::{
        BlendFactor as F, BlendOperation as O, BlendState, ColorWriteMask, PreparedBlendAttachment,
    };
    let factor = |n| {
        Ok(match n {
            1 => F::Zero,
            2 => F::One,
            3 => F::SourceColor,
            4 => F::OneMinusSourceColor,
            5 => F::SourceAlpha,
            6 => F::OneMinusSourceAlpha,
            7 => F::DestinationAlpha,
            8 => F::OneMinusDestinationAlpha,
            9 => F::DestinationColor,
            10 => F::OneMinusDestinationColor,
            _ => return Err(GraphicsError::InvalidDescriptor),
        })
    };
    let operation = |n| {
        Ok(match n {
            1 => O::Add,
            2 => O::Subtract,
            3 => O::ReverseSubtract,
            4 => O::Min,
            5 => O::Max,
            _ => return Err(GraphicsError::InvalidDescriptor),
        })
    };
    if b[0] > 1 || b[1] & !15 != 0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(PreparedBlendAttachment {
        blend: if b[0] == 0 {
            None
        } else {
            Some(BlendState {
                source_rgb: factor(b[2])?,
                destination_rgb: factor(b[3])?,
                rgb_operation: operation(b[4])?,
                source_alpha: factor(b[5])?,
                destination_alpha: factor(b[6])?,
                alpha_operation: operation(b[7])?,
            })
        },
        write_mask: ColorWriteMask {
            red: b[1] & 1 != 0,
            green: b[1] & 2 != 0,
            blue: b[1] & 4 != 0,
            alpha: b[1] & 8 != 0,
        },
    })
}

fn install_v44_backend(g: &mut Guest, gpu: Arc<NativeCompute>) {
    let fence_gpu = Arc::clone(&gpu);
    let compile_gpu = Arc::clone(&gpu);
    let draw_gpu = Arc::clone(&gpu);
    let mut gfx = g.state.graphics.lock().unwrap();
    // The presented-frame history is opt-in; these acceptance tests read
    // it back through `presented_frames_snapshot`.
    gfx.set_presented_frame_history(true);
    gfx.set_native_fence_factory(move |initial| {
        let fence = fence_gpu
            .new_render_fence(initial)
            .map_err(|e| GraphicsError::BackendError(e.to_string()))?;
        let adapter: NativeFence = Box::new(move |op| {
            match op {
                FenceOperation::CompletedValue => fence.completed_value(),
                FenceOperation::Signal(v) => fence.signal(v),
                FenceOperation::QueueWait { value, timeout } => fence.queue_wait(value, timeout),
                FenceOperation::HostWait { value, timeout } => fence.host_wait(value, timeout),
            }
            .map_err(|e| GraphicsError::BackendError(e.to_string()))
        });
        Ok(adapter)
    })
    .unwrap();
    gfx.set_phoenix_v44_backend(
        move |vs, ps, va, pa, color, depth, blend| {
            use xenora_shader::compile_graphics_with_stage_abi;
            let compiled = compile_graphics_with_stage_abi(Architecture::Gfx1030, vs, ps, va, pa)
                .map_err(|e| GraphicsError::BackendError(format!("V44 compile: {e}")))?;
            let mut desc = PreparedPipelineDesc::single_rgba8(
                compiled.msl.clone(),
                VERTEX_ENTRY_POINT,
                PIXEL_ENTRY_POINT,
            );
            desc.color_formats[0] = xenora_metal::PreparedRenderTargetFormat::from_dxgi(color)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            desc.depth_format = xenora_metal::PreparedDepthFormat::from_dxgi(depth)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            desc.attachments[0] = native_v44_blend(blend)?;
            let prepared = compile_gpu
                .prepare_render_pipeline(&desc)
                .map_err(|e| GraphicsError::BackendError(format!("V44 prepare: {e}")))?;
            Ok(CompiledRdna2Pipeline {
                uses_textures: compiled.msl.contains("texture2d<float>"),
                msl: compiled.msl.into(),
                prepared: Some(prepared as Arc<dyn std::any::Any + Send + Sync>),
                prepared_desc: None,
            })
        },
        move |draw| {
            let prepared = draw
                .prepared
                .and_then(|any| any.downcast_ref::<PreparedRenderPipeline>())
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let vertex: Vec<MetalBufferStream<'_>> = draw
                .vertex_buffers
                .iter()
                .map(|b| MetalBufferStream {
                    slot: b.slot,
                    bytes: &b.bytes,
                })
                .collect();
            let constants: Vec<MetalBufferStream<'_>> = draw
                .constant_buffers
                .iter()
                .map(|b| MetalBufferStream {
                    slot: b.slot,
                    bytes: &b.bytes,
                })
                .collect();
            draw_gpu
                .render_with_resource_bindings(
                    prepared,
                    &vertex,
                    &constants,
                    None,
                    draw.vertex_count,
                    1,
                    [draw.viewport.0, draw.viewport.1],
                    draw.clear,
                    draw.initial,
                    &[],
                    &[],
                    None,
                    None,
                    None,
                )
                .map_err(|e| GraphicsError::BackendError(e.to_string()))
        },
    );
}

#[test]
fn numeric_wave64_descriptor_table_cbv_changes_rendered_pixels() {
    let _lock = gpu_test_lock();
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping numeric Wave64 V44 guest test: no Metal device");
        return;
    };
    let gpu = Arc::new(gpu);

    // The other acceptance cases share GPU_TEST_LOCK. The installer also
    // removes inherited experimental ABI switches before running this binary.
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, old) in &self.0 {
                // SAFETY: this test binary serializes its guest tests.
                unsafe {
                    match old {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }
    let _env = EnvGuard(
        [
            "XENORA_PHOENIX_V36_GRAPHICS",
            "XENORA_PHOENIX_V44_EXPLICIT",
            "XENORA_GRAPHICS_TRACE",
            "XENORA_SLOT86_TRACE",
        ]
        .into_iter()
        .map(|name| (name, std::env::var_os(name)))
        .collect(),
    );
    for (name, _) in &_env.0 {
        unsafe {
            std::env::set_var(name, "1");
        }
    }

    let routines: Vec<Vec<u8>> = (0..90).map(vcall_code).collect();
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", "D3D12XboxCreateDevice"),
            ("d3d12.dll", "D3D12SerializeVersionedRootSignature"),
            ("dxgi.dll", "CreateDXGIFactory2"),
            ("user32.dll", "RegisterClassExA"),
            ("user32.dll", "CreateWindowExA"),
        ],
        &routines,
    );
    install_v44_backend(&mut g, Arc::clone(&gpu));

    let base = SCRATCH + 0x200;
    let params = base;
    let iid_dev = base + 0x20;
    let iid_q = base + 0x30;
    let iid_a = base + 0x40;
    let iid_l = base + 0x50;
    let iid_r = base + 0x60;
    let iid_h = base + 0x70;
    let iid_f = base + 0x80;
    let iid_p = base + 0x90;
    let out = base + 0xa0;

    g.memory.write_u32(params, 0x0002_0004).unwrap();
    g.memory.write_bytes(iid_dev, &IID_ID3D12DEVICE11).unwrap();
    g.memory.write_bytes(iid_q, &IID_QUEUE).unwrap();
    g.memory.write_bytes(iid_a, &IID_ALLOCATOR).unwrap();
    g.memory.write_bytes(iid_l, &IID_LIST).unwrap();
    g.memory.write_bytes(iid_r, &IID_RESOURCE).unwrap();
    g.memory.write_bytes(iid_h, &IID_HEAP).unwrap();
    g.memory.write_bytes(iid_f, &IID_FENCE).unwrap();
    g.memory.write_bytes(iid_p, &IID_PIPELINE).unwrap();

    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid_dev, out]),
        0
    );
    let device = g.u64_at(out);
    let qdesc = base + 0xb0;
    g.memory.write_bytes(qdesc, &[0; 16]).unwrap();
    assert_eq!(vcall(&mut g, 8, &[device, qdesc, iid_q, out]), 0);
    let queue = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[device, 0, iid_a, out]), 0);
    let alloc = g.u64_at(out);
    assert_eq!(vcall(&mut g, 12, &[device, 0, 0, alloc, 0, iid_l, out]), 0);
    let list = g.u64_at(out);

    let hdesc = base + 0xc0;
    g.memory.write_u32(hdesc, 2).unwrap();
    g.memory.write_u32(hdesc + 4, 2).unwrap();
    assert_eq!(vcall(&mut g, 14, &[device, hdesc, iid_h, out]), 0);
    let rtv_heap = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[rtv_heap, out]), out);
    let rtv_base = g.u64_at(out);
    let rtv_inc = vcall(&mut g, 15, &[device, 2]);
    assert_eq!(vcall(&mut g, 36, &[device, 0, 0, iid_f, out]), 0);
    let fence = g.u64_at(out);

    let blob_base = 0x4000_0000u64;
    g.memory
        .map_region(
            blob_base,
            0x8000,
            xenora_loader::memory::MemoryPermissions::READ_WRITE_EXECUTE,
        )
        .unwrap();
    let wnd_proc = blob_base + 0x7000;
    g.memory
        .write_bytes(wnd_proc, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3])
        .unwrap();
    let wnd_name = base + 0x200;
    g.memory.write_bytes(wnd_name, b"XenoraNumeric\0").unwrap();
    let wnd_cls = base + 0x220;
    g.memory.write_bytes(wnd_cls, &[0; 80]).unwrap();
    g.memory.write_u32(wnd_cls, 80).unwrap();
    g.memory.write_u64(wnd_cls + 8, wnd_proc).unwrap();
    g.memory.write_u64(wnd_cls + 64, wnd_name).unwrap();
    let atom = g.call("RegisterClassExA", &[wnd_cls]);
    let hwnd = g.call("CreateWindowExA", &[0, atom, 0, 0, 0, 0, 8, 8, 0, 0, 0, 0]);
    assert_ne!(hwnd, 0);

    let iid_fac = base + 0xd0;
    g.memory.write_bytes(iid_fac, &IID_DXGI_FACTORY4).unwrap();
    assert_eq!(g.call("CreateDXGIFactory2", &[0, iid_fac, out]), 0);
    let factory = g.u64_at(out);
    let sc_desc = base + 0xe0;
    let mut sc_raw = [0u8; 48];
    sc_raw[0..4].copy_from_slice(&8u32.to_le_bytes());
    sc_raw[4..8].copy_from_slice(&8u32.to_le_bytes());
    sc_raw[8..12].copy_from_slice(&28u32.to_le_bytes());
    sc_raw[16..20].copy_from_slice(&1u32.to_le_bytes());
    sc_raw[24..28].copy_from_slice(&0x20u32.to_le_bytes());
    sc_raw[28..32].copy_from_slice(&2u32.to_le_bytes());
    sc_raw[36..40].copy_from_slice(&4u32.to_le_bytes());
    g.memory.write_bytes(sc_desc, &sc_raw).unwrap();
    assert_eq!(
        vcall(&mut g, 15, &[factory, queue, hwnd, sc_desc, 0, 0, out]),
        0
    );
    let swapchain = g.u64_at(out);
    let mut targets = [0u64; 2];
    for (idx, t) in targets.iter_mut().enumerate() {
        assert_eq!(vcall(&mut g, 9, &[swapchain, idx as u64, iid_r, out]), 0);
        *t = g.u64_at(out);
        assert_eq!(
            vcall(
                &mut g,
                20,
                &[device, *t, 0, rtv_base + idx as u64 * rtv_inc]
            ),
            0
        );
    }

    // Root signature: one descriptor table with a single CBV range b2, space 0.
    let rs_param = blob_base + 0x4000;
    g.memory.write_bytes(rs_param, &[0; 32]).unwrap();
    g.memory.write_u32(rs_param, 0).unwrap(); // DescriptorTable
    g.memory.write_u32(rs_param + 8, 1).unwrap(); // one range
    let rs_range = blob_base + 0x4040;
    g.memory.write_u64(rs_param + 16, rs_range).unwrap();
    g.memory.write_u32(rs_param + 24, 0).unwrap(); // visibility ALL
    g.memory.write_bytes(rs_range, &[0; 24]).unwrap();
    g.memory.write_u32(rs_range, 2).unwrap(); // CBV
    g.memory.write_u32(rs_range + 4, 1).unwrap();
    g.memory.write_u32(rs_range + 8, 2).unwrap(); // register
    g.memory.write_u32(rs_range + 12, 0).unwrap(); // space
    let rs_desc = blob_base + 0x4080;
    g.memory.write_bytes(rs_desc, &[0; 48]).unwrap();
    g.memory.write_u32(rs_desc, 2).unwrap(); // version 1.1
    g.memory.write_u32(rs_desc + 8, 1).unwrap();
    g.memory.write_u64(rs_desc + 16, rs_param).unwrap();
    let blob_out = blob_base + 0x40c0;
    let err_out = blob_base + 0x40c8;
    assert_eq!(
        g.call(
            "D3D12SerializeVersionedRootSignature",
            &[rs_desc, blob_out, err_out]
        ),
        0
    );
    let rs_blob = g.u64_at(blob_out);
    let rs_ptr = vcall(&mut g, 3, &[rs_blob]);
    let rs_len = vcall(&mut g, 4, &[rs_blob]);
    let iid_rs = blob_base + 0x40e0;
    // IID_ID3D12RootSignature = {c54a6b66-72df-4ee8-8be5-a946a1429214}
    g.memory
        .write_bytes(
            iid_rs,
            &[
                0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42,
                0x92, 0x14,
            ],
        )
        .unwrap();
    assert_eq!(
        vcall(&mut g, 16, &[device, 0, rs_ptr, rs_len, iid_rs, out]),
        0
    );
    let root_sig = g.u64_at(out);

    // A shader-visible CBV/SRV/UAV heap with one descriptor.
    let vh_desc = base + 0x120;
    g.memory.write_u32(vh_desc, 0).unwrap();
    g.memory.write_u32(vh_desc + 4, 1).unwrap();
    g.memory.write_u32(vh_desc + 8, 1).unwrap(); // shader visible
    g.memory.write_u32(vh_desc + 12, 0).unwrap(); // NodeMask
    assert_eq!(vcall(&mut g, 14, &[device, vh_desc, iid_h, out]), 0);
    let view_heap = g.u64_at(out);
    assert_eq!(vcall(&mut g, 9, &[view_heap, out]), out);
    let view_cpu = g.u64_at(out);
    assert_eq!(vcall(&mut g, 10, &[view_heap, out]), out);
    let view_gpu = g.u64_at(out);

    // Upload buffer holding the triangle vertices and a 256-byte CBV region.
    let heap_upload = base + 0x130;
    g.memory.write_bytes(heap_upload, &[0; 20]).unwrap();
    g.memory.write_u32(heap_upload, 2).unwrap();
    let vb_desc = base + 0x150;
    g.memory.write_bytes(vb_desc, &[0; 56]).unwrap();
    g.memory.write_u32(vb_desc, 1).unwrap();
    g.memory.write_u64(vb_desc + 16, 2048).unwrap();
    g.memory.write_u32(vb_desc + 24, 1).unwrap();
    g.memory.write_u16(vb_desc + 28, 1).unwrap();
    g.memory.write_u16(vb_desc + 30, 1).unwrap();
    g.memory.write_u32(vb_desc + 36, 1).unwrap();
    g.memory.write_u32(vb_desc + 44, 1).unwrap();
    assert_eq!(
        vcall(
            &mut g,
            27,
            &[device, heap_upload, 0, vb_desc, 0xac3, 0, iid_r, out]
        ),
        0
    );
    let buf = g.u64_at(out);
    let map_out = base + 0x190;
    assert_eq!(vcall(&mut g, 8, &[buf, 0, 0, map_out]), 0);
    let buf_ptr = g.u64_at(map_out);
    let verts: Vec<u8> = [
        vertex([-1.0, -1.0, 0.0, 1.0], [0.0; 4]),
        vertex([3.0, -1.0, 0.0, 1.0], [0.0; 4]),
        vertex([-1.0, 3.0, 0.0, 1.0], [0.0; 4]),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(buf_ptr, &verts).unwrap();
    let buf_gpu = vcall(&mut g, 11, &[buf]);
    // Keep the CBV disjoint from all 96 vertex bytes, including an aligned VB.
    let cbv_gpu = (buf_gpu + 512 + 255) & !255u64;
    assert!(
        cbv_gpu + 256 <= buf_gpu + 2048,
        "CBV window inside upload buffer"
    );
    let cbv_offset = cbv_gpu - buf_gpu;
    assert!(cbv_offset >= 96);

    let cbv_desc = base + 0x1b0;
    g.memory.write_u64(cbv_desc, cbv_gpu).unwrap();
    g.memory.write_u32(cbv_desc + 8, 256).unwrap();
    assert_eq!(vcall(&mut g, 17, &[device, cbv_desc, view_cpu]), 0);

    // Wave64 VS: s_buffer_load_dwordx4 s[0:3], s[0:3], 0; wait; move to
    // v4..v7; then export pos0 from v0..v3 and param0 from v4..v7.
    let mut vs_code = Vec::new();
    for word in [
        0xf428_0000u32,
        0xfa00_0000,
        0xbf8c_c07f,
        0x7e08_0200,
        0x7e0a_0201,
        0x7e0c_0202,
        0x7e0e_0203,
    ] {
        vs_code.extend_from_slice(&word.to_le_bytes());
    }
    vs_code.extend_from_slice(VERTEX_CODE);
    let vs_container = cci::build_numeric_console_shader(
        ShaderStage::Vertex,
        0x66,
        &numeric_wave64_fssm(&vs_code, PIXEL_CODE),
    );
    let ps_container = cci::build_numeric_console_shader(
        ShaderStage::Pixel,
        0x66,
        &numeric_wave64_fssm(&vs_code, PIXEL_CODE),
    );

    let vs_addr = blob_base;
    let ps_addr = blob_base + 0x1000;
    let elem_addr = blob_base + 0x2000;
    let stream_addr = blob_base + 0x2200;
    let pso_desc_addr = blob_base + 0x2800;
    g.memory.write_bytes(vs_addr, &vs_container).unwrap();
    g.memory.write_bytes(ps_addr, &ps_container).unwrap();
    let raw_elems: Vec<u8> = [
        input_element(R32G32B32A32_FLOAT, 0, 0),
        input_element(R32G32B32A32_FLOAT, 0, 16),
    ]
    .into_iter()
    .flatten()
    .collect();
    g.memory.write_bytes(elem_addr, &raw_elems).unwrap();
    let stream = PipelineStreamBuilder::new()
        .subobject(
            SubobjectKind::RootSignature,
            &root_signature_payload(root_sig),
        )
        .subobject(
            SubobjectKind::VertexShader,
            &shader_payload(vs_addr, vs_container.len() as u64),
        )
        .subobject(
            SubobjectKind::PixelShader,
            &shader_payload(ps_addr, ps_container.len() as u64),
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
            &input_layout_payload(elem_addr, 2),
        )
        .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
        .subobject(
            SubobjectKind::RenderTargetFormats,
            &render_target_formats_payload(&[28]),
        )
        .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
        .build();
    g.memory.write_bytes(stream_addr, &stream).unwrap();
    g.memory
        .write_u64(pso_desc_addr, stream.len() as u64)
        .unwrap();
    g.memory.write_u64(pso_desc_addr + 8, stream_addr).unwrap();
    assert_eq!(vcall(&mut g, 86, &[device, pso_desc_addr, iid_p, out]), 0);
    let pipeline = g.u64_at(out);

    let barrier_addr = blob_base + 0x2880;
    let vp_addr = blob_base + 0x2900;
    for (i, val) in [0.0f32, 0.0, 8.0, 8.0, 0.0, 1.0].into_iter().enumerate() {
        g.memory
            .write_u32(vp_addr + i as u64 * 4, val.to_bits())
            .unwrap();
    }
    let clear_addr = blob_base + 0x2960;
    for (i, c) in CLEAR.into_iter().enumerate() {
        g.memory
            .write_u32(clear_addr + i as u64 * 4, (f32::from(c) / 255.0).to_bits())
            .unwrap();
    }
    let rtv_ptr = blob_base + 0x2940;
    let vbv_addr = blob_base + 0x2980;
    let lists_arr = blob_base + 0x29c0;
    let heaps_arr = blob_base + 0x2a00;
    g.memory.write_u64(lists_arr, list).unwrap();
    g.memory.write_u64(heaps_arr, view_heap).unwrap();

    let expected = [[1.0f32, 0.0, 0.0, 1.0], [0.0f32, 0.0, 1.0, 1.0]];
    for (frame_idx, color) in expected.iter().enumerate() {
        let mut cbv = [0u8; 256];
        for (i, f) in color.iter().enumerate() {
            cbv[i * 4..i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
        // Both contents and the descriptor's live GPU address change. The
        // second CBV is disjoint from the first and from the vertex buffer.
        let frame_offset = cbv_offset + (frame_idx as u64) * 256;
        assert!(frame_offset + 256 <= 2048);
        g.memory.write_bytes(buf_ptr + frame_offset, &cbv).unwrap();
        g.memory
            .write_u64(cbv_desc, buf_gpu + frame_offset)
            .unwrap();
        assert_eq!(vcall(&mut g, 17, &[device, cbv_desc, view_cpu]), 0);
        if frame_idx > 0 {
            assert_eq!(vcall(&mut g, 10, &[list, alloc, 0]), 0);
        }
        let target = targets[frame_idx % 2];
        let rtv_cpu = rtv_base + (frame_idx as u64 % 2) * rtv_inc;

        g.memory.write_bytes(barrier_addr, &[0; 32]).unwrap();
        g.memory.write_u64(barrier_addr + 8, target).unwrap();
        g.memory.write_u32(barrier_addr + 16, u32::MAX).unwrap();
        g.memory.write_u32(barrier_addr + 20, 0).unwrap();
        g.memory.write_u32(barrier_addr + 24, 4).unwrap();
        assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);

        assert_eq!(vcall(&mut g, 25, &[list, pipeline]), 0);
        assert_eq!(vcall(&mut g, 30, &[list, root_sig]), 0);
        assert_eq!(vcall(&mut g, 28, &[list, 1, heaps_arr]), 0);
        assert_eq!(vcall(&mut g, 32, &[list, 0, view_gpu]), 0);
        assert_eq!(vcall(&mut g, 20, &[list, 4]), 0);
        assert_eq!(vcall(&mut g, 21, &[list, 1, vp_addr]), 0);
        g.memory.write_u64(rtv_ptr, rtv_cpu).unwrap();
        assert_eq!(vcall(&mut g, 46, &[list, 1, rtv_ptr, 1, 0]), 0);
        assert_eq!(vcall(&mut g, 48, &[list, rtv_cpu, clear_addr, 0, 0]), 0);

        g.memory.write_u64(vbv_addr, buf_gpu).unwrap();
        g.memory.write_u32(vbv_addr + 8, 96).unwrap();
        g.memory.write_u32(vbv_addr + 12, 32).unwrap();
        assert_eq!(vcall(&mut g, 44, &[list, 0, 1, vbv_addr]), 0);
        assert_eq!(vcall(&mut g, 12, &[list, 3, 1, 0, 0]), 0);

        g.memory.write_u32(barrier_addr + 20, 4).unwrap();
        g.memory.write_u32(barrier_addr + 24, 0).unwrap();
        assert_eq!(vcall(&mut g, 26, &[list, 1, barrier_addr]), 0);
        assert_eq!(vcall(&mut g, 9, &[list]), 0);
        eprintln!("[V46-WITNESS] submit frame={frame_idx} queue={queue:#x} list={list:#x}");
        assert_eq!(vcall(&mut g, 10, &[queue, 1, lists_arr]), 0);
        assert_eq!(vcall(&mut g, 14, &[queue, fence, frame_idx as u64 + 1]), 0);
        {
            let want = frame_idx as u64 + 1;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let mut completed = vcall(&mut g, 8, &[fence]);
            while completed < want && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
                completed = vcall(&mut g, 8, &[fence]);
            }
            assert_eq!(completed, want, "Metal fence completion");
        }
        assert_eq!(vcall(&mut g, 8, &[swapchain, 0, 0]), 0);
    }

    let gfx = g.state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].pixels, [255, 0, 0, 255].repeat(8 * 8));
    assert_eq!(frames[1].pixels, [0, 0, 255, 255].repeat(8 * 8));
}
