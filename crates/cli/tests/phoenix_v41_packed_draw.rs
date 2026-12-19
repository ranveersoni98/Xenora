// SPDX-License-Identifier: GPL-3.0-or-later

//! Production-runner adaptation of the original First Light fixture through ordinary guest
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

#[path = "../../loader/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use support::{Guest, SCRATCH, STACK_TOP, routine};
use xenora::hosted_graphics::{install_metal, native_draw_completed, native_frame_presented};
use xenora_loader::cci::{self, ShaderStage};
use xenora_loader::cpu::{ExitReason, Register};
use xenora_loader::graphics::GraphicsBackendId;
use xenora_loader::pipeline_stream::{
    PipelineStreamBuilder, SubobjectKind, blend_disabled_payload, input_layout_payload,
    rasterizer_payload, render_target_formats_payload, root_signature_payload, sample_desc_payload,
    shader_payload,
};
use xenora_metal::NativeCompute;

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

// PHOENIX_V39_PRODUCTION_DRAW: the CLI production adapter, not a test substitute.
fn install_production_backend(g: &mut Guest) {
    install_metal(&g.state).expect("install production Metal runner");
    // Presented-frame history is opt-in; this test reads it back.
    g.state
        .graphics
        .lock()
        .unwrap()
        .set_presented_frame_history(true);
}

fn packed_pixel_code() -> Vec<u8> {
    // Original fixture: eight 4-byte interpolation instructions, then EXP
    // and ENDPGM. Check the suffix before adapting the fixture.
    assert_eq!(PIXEL_CODE.len(), 44);
    assert_eq!(
        &PIXEL_CODE[32..],
        &[0x0f, 0x18, 0x00, 0xf8, 8, 9, 10, 11, 0, 0, 0x81, 0xbf]
    );
    let mut code = PIXEL_CODE[..32].to_vec();
    // v8 = packed (1,0), v9 = packed (0,1); exp MRT0 compr vm done.
    for word in [
        0x7e1002ffu32,
        0x00003c00,
        0x7e1202ff,
        0x3c000000,
        0xf8001c0f,
        0x00000908,
        0xbf810000,
    ] {
        code.extend_from_slice(&word.to_le_bytes());
    }
    let nodes = xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, &code).unwrap();
    assert!(matches!(
        nodes[nodes.len() - 2].instruction,
        xenora_decoder::Instruction::NativeCompressedExport {
            target: 0,
            sources: [8, 9],
            done: true,
            valid_mask: true
        }
    ));
    code
}

#[test]
fn phoenix_v41_packed_export_guest_draw() {
    let gpu = NativeCompute::new().expect("native Metal required for production witness");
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
    install_production_backend(&mut g);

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
    let code = packed_pixel_code();
    let ps_container = cci::build_console_shader(ShaderStage::Pixel, 0x66, &code, 0, 0);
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
    assert_eq!(vcall(&mut g, 8, &[fence]), 1);

    // 6. Present through IDXGISwapChain3::Present and verify literal pixel readback + MetalPresenter.
    assert_eq!(vcall(&mut g, 8, &[swapchain, 0, 0]), 0);
    assert!(
        native_draw_completed(&g.state),
        "production runner must report completed draw"
    );
    assert!(
        native_frame_presented(&g.state),
        "production runner must report presented draw"
    );
    let pixels = {
        let gfx = g.state.graphics.lock().unwrap();
        let frames = gfx.presented_frames_snapshot();
        assert_eq!(frames.len(), 1, "expected 1 presented guest frame");
        assert_eq!(frames[0].backend, GraphicsBackendId::MetalNative);
        assert_eq!(frames[0].draw_count, 2);
        assert_eq!((frames[0].width, frames[0].height), (4, 4));
        frames[0].pixels.clone()
    };
    assert_eq!(pixels.len(), 4 * 4 * 4);
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let at = (y * 4 + x) * 4;
        pixels[at..at + 4].try_into().unwrap()
    };
    // Both triangles export the same packed red; uncovered pixels must retain the clear color.
    assert_eq!(pixel(0, 3), [255, 0, 0, 255], "Draw #1 packed red triangle");
    assert_eq!(
        pixel(3, 0),
        [255, 0, 0, 255],
        "Draw #2 packed red indexed triangle"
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
