// SPDX-License-Identifier: GPL-3.0-or-later
//! Authored PE32+ test: all COM calls are x86-64 guest instructions through
//! real guest vtables and the ordinary runtime service registry.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH, STACK_TOP, routine};
use xenora_loader::cpu::{ExitReason, Register};
use xenora_loader::memory::MemoryPermissions;
use xenora_loader::services::{MockClock, ServicesState};
const IMPORTS: &[(&str, &str)] = &[
    ("d3d12.dll", "D3D12CreateDevice"),
    ("d3d12.dll", "D3D12SerializeVersionedRootSignature"),
];
const DEVICE: [u8; 16] = [
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
];
const QUEUE: [u8; 16] = [
    0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed,
];
const ALLOCATOR: [u8; 16] = [
    0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24,
];
const LIST: [u8; 16] = [
    0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55,
];
const RESOURCE: [u8; 16] = [
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
];
const RTV_HEAP: [u8; 16] = [
    0x1d, 0x47, 0xfb, 0x8e, 0x6c, 0x61, 0x49, 0x4f, 0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51,
];
const EMPTY_ROOT: [u8; 16] = [
    0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14,
];
const DXIL_PIPELINE: [u8; 16] = [
    0xf3, 0x30, 0x5a, 0x76, 0x24, 0xf6, 0x6f, 0x4c, 0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45,
];
const UNSUPPORTED: u64 = 0x887a0004;
// mov r11, SCRATCH; load four Win64 args; mov rax,[rcx];
// call qword ptr [rax + slot*8]; hlt. No host-side handler lookup.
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
    for i in 4..8 {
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
fn dispatch(g: &mut Guest, name: &str, regs: [u64; 4]) -> u64 {
    if name == "D3D12CreateDevice" {
        return g.call(name, &regs);
    }
    let (slot, n) = match name {
        "CreateCommandQueue" => (8, 4),
        "CreateCommandAllocator" => (9, 4),
        "CreateCommandList" => (12, 7),
        "CreateEmptyRootSignature" => (16, 6),
        "CreateDxilGraphicsPipeline" => (10, 4),
        "CreateCommittedResource" => (27, 8),
        "CreateRtvHeap" => (14, 4),
        "RtvCpuStart" => (9, 2),
        "CreateRtv" => (20, 4),
        "AllocatorReset" => (8, 1),
        "ListReset" => (10, 3),
        "ListDxilRoot" => (30, 2),
        "ListDxilPipeline" => (25, 2),
        "ListDxilTopology" => (20, 2),
        "ListViewport" => (21, 3),
        "ListDxilTarget" => (46, 5),
        "ListClearRtv" => (48, 5),
        "ListDxilDraw" => (12, 5),
        "ListClose" => (9, 1),
        "QueueExecute" => (10, 3),
        "Release" => (2, 1),
        _ => panic!("unknown method {name}"),
    };
    let mut args = regs[..n.min(4)].to_vec();
    for i in 4..n {
        args.push(g.memory.read_u64(0x8028 + 8 * (i - 4) as u64).unwrap());
    }
    vcall(g, slot, &args)
}
#[test]
#[ignore = "requires provisioned authored DXIL and native Metal helper"]
fn phoenix_guest_dxil_vtables() {
    use xenora_loader::graphics::{GraphicsBackendId, GraphicsError};
    let dir = std::path::PathBuf::from(
        std::env::var_os("XENORA_PHOENIX_DXIL_DIR").expect("shader artifact directory"),
    );
    let helper = std::path::PathBuf::from(
        std::env::var_os("XENORA_PHOENIX_DXIL_HELPER").expect("native test helper"),
    );
    let io = std::path::PathBuf::from(
        std::env::var_os("XENORA_PHOENIX_DXIL_IO").expect("native test IO directory"),
    );
    let vs = std::fs::read(dir.join("vertex.dxil")).unwrap();
    let red = std::fs::read(dir.join("red.dxil")).unwrap();
    let green = std::fs::read(dir.join("green.dxil")).unwrap();
    let render_dir = dir.clone();
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    state
        .graphics
        .lock()
        .unwrap()
        .set_provisioned_dxil_renderer(
            vec![(vs.clone(), red.clone()), (vs.clone(), green.clone())],
            move |id, (w, h), background| {
                let err = |e: std::io::Error| GraphicsError::BackendError(e.to_string());
                let input = io.join("input.rgba");
                let output = io.join("output.rgba");
                std::fs::write(&input, background).map_err(err)?;
                if output.exists() {
                    std::fs::remove_file(&output).map_err(err)?;
                }
                let library = match id {
                    0 => "red.metallib",
                    1 => "green.metallib",
                    _ => return Err(GraphicsError::Unsupported("shader id")),
                };
                let result = std::process::Command::new(&helper)
                    .arg(render_dir.join("vertex.metallib"))
                    .arg(render_dir.join(library))
                    .arg(w.to_string())
                    .arg(h.to_string())
                    .arg(&input)
                    .arg(&output)
                    .output()
                    .map_err(err)?;
                if !result.status.success() {
                    return Err(GraphicsError::BackendError(
                        String::from_utf8_lossy(&result.stderr).into_owned(),
                    ));
                }
                eprintln!("{}", String::from_utf8_lossy(&result.stdout));
                std::fs::read(&output).map_err(err)
            },
        )
        .unwrap();
    let routines: Vec<Vec<u8>> = (0..60).map(vcall_code).collect();
    let mut guest = Guest::with_state(IMPORTS, &routines, state);
    for (at, len) in [
        (0x8000, 4096),
        (0x10000, 8192),
        (0x20000, 65536),
        (0x30000, 65536),
        (0x40000, 65536),
    ] {
        guest
            .memory
            .map_region(at, len, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    for (at, iid) in [
        (0x10000, DEVICE),
        (0x10020, QUEUE),
        (0x10040, ALLOCATOR),
        (0x100a0, LIST),
        (0x100e0, RESOURCE),
        (0x100f0, RTV_HEAP),
        (0x10180, EMPTY_ROOT),
        (0x10190, DXIL_PIPELINE),
    ] {
        guest.memory.write_bytes(at, &iid).unwrap();
    }
    assert_eq!(
        dispatch(
            &mut guest,
            "D3D12CreateDevice",
            [0, 0xb000, 0x10000, 0x10100]
        ),
        0
    );
    let d = guest.memory.read_u64(0x10100).unwrap();
    guest.memory.write_bytes(0x10200, &[0; 16]).unwrap();
    assert_eq!(
        dispatch(
            &mut guest,
            "CreateCommandQueue",
            [d, 0x10200, 0x10020, 0x10108]
        ),
        0
    );
    assert_eq!(
        dispatch(
            &mut guest,
            "CreateCommandAllocator",
            [d, 0, 0x10040, 0x10110]
        ),
        0
    );
    let q = guest.memory.read_u64(0x10108).unwrap();
    let alloc = guest.memory.read_u64(0x10110).unwrap();
    guest.memory.write_u64(0x8028, 0).unwrap();
    guest.memory.write_u64(0x8030, 0x100a0).unwrap();
    guest.memory.write_u64(0x8038, 0x10118).unwrap();
    assert_eq!(
        dispatch(&mut guest, "CreateCommandList", [d, 0, 0, alloc]),
        0
    );
    let list = guest.memory.read_u64(0x10118).unwrap();
    // Serialize an empty root through the public import and consume its blob vtable.
    guest.memory.write_bytes(0x10700, &[0; 48]).unwrap();
    guest.memory.write_u32(0x10700, 1).unwrap();
    assert_eq!(
        guest.call(
            "D3D12SerializeVersionedRootSignature",
            &[0x10700, 0x10148, 0x10150]
        ),
        0
    );
    let blob = guest.memory.read_u64(0x10148).unwrap();
    let root_ptr = vcall(&mut guest, 3, &[blob]);
    let root_len = vcall(&mut guest, 4, &[blob]);
    assert_ne!(root_ptr, 0);
    assert_eq!(root_len, 68);
    guest.memory.write_u64(0x8028, 0x10180).unwrap();
    guest.memory.write_u64(0x8030, 0x10138).unwrap();
    assert_eq!(
        dispatch(
            &mut guest,
            "CreateEmptyRootSignature",
            [d, 0, root_ptr, root_len]
        ),
        0
    );
    let rs = guest.memory.read_u64(0x10138).unwrap();
    assert_eq!(vcall(&mut guest, 2, &[blob]), 0);
    guest.memory.write_bytes(0x20000, &vs).unwrap();
    guest.memory.write_bytes(0x30000, &red).unwrap();
    guest.memory.write_bytes(0x40000, &green).unwrap();
    let mut psos = Vec::new();
    for (shader, bytes) in [(0x30000, red.as_slice()), (0x40000, green.as_slice())] {
        let mut desc = [0u8; 656];
        for (off, val) in [
            (0, rs),
            (8, 0x20000),
            (16, vs.len() as u64),
            (24, shader),
            (32, bytes.len() as u64),
        ] {
            desc[off..off + 8].copy_from_slice(&val.to_le_bytes());
        }
        for (off, val) in [
            (136, 2u32),
            (140, 1),
            (144, 1),
            (148, 2),
            (152, 1),
            (156, 1),
            (160, 5),
            (448, u32::MAX),
            (452, 3),
            (456, 1),
            (476, 1),
            (500, 1),
            (504, 8),
            (572, 3),
            (576, 1),
            (580, 28),
            (616, 1),
        ] {
            desc[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
        desc[164] = 15;
        guest.memory.write_bytes(0x10800, &desc).unwrap();
        // A mutation in the DXIL cannot select the trusted provisioned shader.
        guest.memory.write_bytes(shader, &[0]).unwrap();
        assert_eq!(
            dispatch(
                &mut guest,
                "CreateDxilGraphicsPipeline",
                [d, 0x10800, 0x10190, 0x10140]
            ),
            UNSUPPORTED
        );
        assert_eq!(guest.memory.read_u64(0x10140).unwrap(), 0);
        guest.memory.write_bytes(shader, bytes).unwrap();
        assert_eq!(
            dispatch(
                &mut guest,
                "CreateDxilGraphicsPipeline",
                [d, 0x10800, 0x10190, 0x10140]
            ),
            0
        );
        psos.push(guest.memory.read_u64(0x10140).unwrap());
    }
    let mut desc = [0u8; 56];
    desc[0..4].copy_from_slice(&3u32.to_le_bytes());
    desc[16..24].copy_from_slice(&64u64.to_le_bytes());
    desc[24..28].copy_from_slice(&64u32.to_le_bytes());
    desc[28..30].copy_from_slice(&1u16.to_le_bytes());
    desc[30..32].copy_from_slice(&1u16.to_le_bytes());
    desc[32..36].copy_from_slice(&28u32.to_le_bytes());
    desc[36..40].copy_from_slice(&1u32.to_le_bytes());
    desc[48..52].copy_from_slice(&1u32.to_le_bytes());
    guest.memory.write_bytes(0x10300, &desc).unwrap();
    guest.memory.write_bytes(0x10400, &[0; 20]).unwrap();
    guest.memory.write_u32(0x10400, 1).unwrap();
    guest.memory.write_u32(0x1040c, 1).unwrap();
    guest.memory.write_u32(0x10410, 1).unwrap();
    guest.memory.write_u64(0x8028, 4).unwrap();
    guest.memory.write_u64(0x8030, 0).unwrap();
    guest.memory.write_u64(0x8038, 0x100e0).unwrap();
    guest.memory.write_u64(0x8040, 0x10120).unwrap();
    assert_eq!(
        dispatch(
            &mut guest,
            "CreateCommittedResource",
            [d, 0x10400, 0, 0x10300]
        ),
        0
    );
    let target = guest.memory.read_u64(0x10120).unwrap();
    guest.memory.write_bytes(0x10500, &[0; 16]).unwrap();
    guest.memory.write_u32(0x10500, 2).unwrap();
    guest.memory.write_u32(0x10504, 1).unwrap();
    assert_eq!(
        dispatch(&mut guest, "CreateRtvHeap", [d, 0x10500, 0x100f0, 0x10128]),
        0
    );
    let heap = guest.memory.read_u64(0x10128).unwrap();
    assert_eq!(
        dispatch(&mut guest, "RtvCpuStart", [heap, 0x10130, 0, 0]),
        0x10130
    );
    let base = guest.memory.read_u64(0x10130).unwrap();
    assert_eq!(dispatch(&mut guest, "CreateRtv", [d, target, 0, base]), 0);
    for (i, f) in [0.0f32, 0.0, 1.0, 1.0].into_iter().enumerate() {
        guest
            .memory
            .write_u32(0x10600 + i as u64 * 4, f.to_bits())
            .unwrap();
    }
    for (i, f) in [0.0f32, 0.0, 64.0, 64.0, 0.0, 1.0].into_iter().enumerate() {
        guest
            .memory
            .write_u32(0x10640 + i as u64 * 4, f.to_bits())
            .unwrap();
    }
    for (i, pso) in psos.iter().copied().enumerate() {
        if i > 0 {
            assert_eq!(dispatch(&mut guest, "AllocatorReset", [alloc, 0, 0, 0]), 0);
            assert_eq!(dispatch(&mut guest, "ListReset", [list, alloc, 0, 0]), 0);
        }
        assert_eq!(dispatch(&mut guest, "ListDxilRoot", [list, rs, 0, 0]), 0);
        assert_eq!(
            dispatch(&mut guest, "ListDxilPipeline", [list, pso, 0, 0]),
            0
        );
        assert_eq!(dispatch(&mut guest, "ListDxilTopology", [list, 4, 0, 0]), 0);
        assert_eq!(
            dispatch(&mut guest, "ListViewport", [list, 1, 0x10640, 0]),
            0
        );
        guest.memory.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            dispatch(&mut guest, "ListDxilTarget", [list, 1, 0x10130, 0]),
            0
        );
        assert_eq!(
            dispatch(&mut guest, "ListClearRtv", [list, base, 0x10600, 0]),
            0
        );
        assert_eq!(dispatch(&mut guest, "ListDxilDraw", [list, 3, 1, 0]), 0);
        assert_eq!(dispatch(&mut guest, "ListClose", [list, 0, 0, 0]), 0);
        guest.memory.write_u64(0x10580, list).unwrap();
        assert_eq!(dispatch(&mut guest, "QueueExecute", [q, 1, 0x10580, 0]), 0);

        let expected =
            std::fs::read(dir.join(if i == 0 { "red.rgba" } else { "green.rgba" })).unwrap();
        let g = guest.state.graphics.lock().unwrap();

        assert_eq!(g.current_backend_id(), GraphicsBackendId::MetalNative);
        let frame = g.last_presentation.lock().unwrap();
        assert_eq!(frame.draw_count, 1);
        assert_eq!(frame.backend, Some(GraphicsBackendId::MetalNative));
        assert_eq!(frame.pixels, expected);
    }
    for ptr in [list, psos[0], psos[1], rs, heap, target, alloc, q, d] {
        assert_eq!(dispatch(&mut guest, "Release", [ptr, 0, 0, 0]), 0);
    }
    assert_eq!(guest.state.graphics.lock().unwrap().live_device_count(), 0);
    eprintln!(
        "PASS: two PE32+ guest-vtable submissions through DBT; exact 64x64 native Metal frames, no DXGI presentation claim"
    );
}
