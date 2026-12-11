// PHOENIX_V40_1_AUTHORED_FIXTURE
// SPDX-License-Identifier: GPL-3.0-or-later
// PHOENIX_V40_WAVE_RUNNER: authored instructions and live resource snapshot.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]
use std::sync::Arc;
use xenora::hosted_graphics::{install_metal, native_draw_completed, native_frame_presented};
use xenora_loader::cci::{
    NativeRecordCensus, NativeRootBinding, NativeUsedBinding, V14RootValue, V17DirectRoot,
};
use xenora_loader::memory::GuestMemory;
use xenora_loader::services::{MockClock, ServicesState};
use xenora_shader::phoenix_v36_wave::{Abi, Architecture, Instruction};

fn shader() -> Vec<u8> {
    // Original gfx1030 program: load float from explicitly bound pointer,
    // wait, move scalar value into v4, interpolate v2/v3, export v2,v3,v4,v3.
    let words = [
        0xf4000284u32,
        0xfa000000,
        0xbf8cc07f,
        0x7e08020a,
        0xc80a0002,
        0xc80e0102,
        0xf800180f,
        0x03040302,
        0xbf810000,
    ];
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn original_fragment_shader_has_expected_decode() {
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, &shader()).unwrap();
    assert_eq!(nodes.len(), 7);
    assert!(matches!(nodes[1].instruction, Instruction::WaitScalarLoad));
    assert!(matches!(
        nodes[0].instruction,
        Instruction::ScalarPointerLoad {
            dst: 10,
            base: 8,
            offset: 0,
            dwords: 1
        }
    ));
    assert!(matches!(
        nodes[3].instruction,
        Instruction::InterpolateMove {
            dst: 2,
            parameter: 2,
            attribute: 0,
            component: 0
        }
    ));
    assert!(matches!(
        nodes[4].instruction,
        Instruction::InterpolateMove {
            dst: 3,
            parameter: 2,
            attribute: 0,
            component: 1
        }
    ));
}

#[test]
fn original_fragment_wave_through_production_runner() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let (mut memory, addr) =
        GuestMemory::phoenix_v40_fixture_memory().expect("authored fixture GPU allocation");
    let record = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: shader().len() as _,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 8,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 0,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        }],
    };
    let roots = [V14RootValue {
        root_slot: 0,
        table_offset_dwords: 0,
        register: 0,
        words: vec![addr as u32, (addr >> 32) as u32],
    }];
    let direct = [V17DirectRoot {
        root_slot: 0,
        register: 0,
        address: addr,
        bytes: 16,
        writable: false,
    }];
    let capture = |m: &GuestMemory| {
        record
            .phoenix_v38_fragment_snapshot(
                &roots,
                &[],
                &[],
                &direct,
                &[],
                m,
                Abi::position(128, 0),
                vec![0],
                vec![(0, 0), (0, 1)],
            )
            .unwrap()
    };
    let code = shader();
    let vgprs = vec![0u32; 128];
    let vary: Vec<f32> = (0..128).flat_map(|i| [i as f32 / 128., 0.25]).collect();
    memory.write_bytes(addr, &0.5f32.to_le_bytes()).unwrap();
    let old = capture(&memory);
    assert!(
        state
            .graphics
            .lock()
            .unwrap()
            .phoenix_v40_evaluate_fragment(&code, &old, &vgprs, &vary)
            .is_err()
    );
    install_metal(&state).expect("production Metal runner required");
    let evaluate = |s: &xenora_loader::cci::V38FragmentSnapshot| {
        state
            .graphics
            .lock()
            .unwrap()
            .phoenix_v40_evaluate_fragment(&code, s, &vgprs, &vary)
            .unwrap()
    };
    let first = evaluate(&old);
    memory.write_bytes(addr, &0.75f32.to_le_bytes()).unwrap();
    let fresh = capture(&memory);
    let second = evaluate(&fresh);
    assert_eq!(evaluate(&old), first, "immutable old snapshot");
    for i in 0..128 {
        assert_eq!(first[i], [vary[i * 2], 0.25, 0.5, 0.25]);
        assert_eq!(second[i], [vary[i * 2], 0.25, 0.75, 0.25]);
    }
    let g = state.graphics.lock().unwrap();
    assert!(
        g.phoenix_v40_evaluate_fragment(&code, &fresh, &vgprs[..127], &vary)
            .is_err()
    );
    assert!(
        g.phoenix_v40_evaluate_fragment(&code, &fresh, &vgprs, &vary[..255])
            .is_err()
    );
    assert!(
        g.phoenix_v40_evaluate_fragment(&[], &fresh, &vgprs, &vary)
            .is_err()
    );
    assert!(g.presented_frames_snapshot().is_empty());
    drop(g);
    assert!(!native_draw_completed(&state));
    assert!(!native_frame_presented(&state));
    eprintln!(
        "V40: two complete Wave64 groups; refreshed resource readback verified; no raster draw claimed"
    );
}
