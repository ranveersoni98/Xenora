// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::{MetalBufferStream, NativeCompute, PreparedPipelineDesc};
use xenora_shader::phoenix_v36_graphics as v36;
use xenora_shader::phoenix_v36_wave::{
    DecodedInstruction, ExportTarget, Instruction, ScalarAluOp, ScalarSource, ScalarUnaryOp,
    VectorAluOp, VectorBinaryVop3Op, VectorSource,
};
fn nodes(code: Vec<Instruction>) -> Vec<DecodedInstruction> {
    code.into_iter()
        .enumerate()
        .map(|(i, instruction)| DecodedInstruction {
            offset: i * 4,
            byte_len: 4,
            instruction,
        })
        .collect()
}
fn vertex() -> Vec<DecodedInstruction> {
    use Instruction::*;
    use ScalarSource::{Immediate as I, Register as S};
    use VectorSource::{Register as V, Scalar as G};
    nodes(vec![
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 0,
            src: S(8),
        },
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 1,
            src: S(9),
        },
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 2,
            src: I(u32::MAX),
        },
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 3,
            src: I(0),
        },
        ScalarBufferLoad {
            dst: 4,
            resource: 0,
            offset: 0,
            soffset: None,
            dwords: 1,
        },
        ScalarBufferLoad {
            dst: 5,
            resource: 0,
            offset: 4,
            soffset: None,
            dwords: 1,
        },
        WaitScalarLoad,
        // SCC must be calculated from old operands, not overwritten dst.
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 6,
            src: I(u32::MAX),
        },
        ScalarAlu {
            op: ScalarAluOp::AddU32,
            dst: 6,
            src0: S(6),
            src1: I(1),
        },
        BranchSccNonzero { target: 44 },
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 4,
            src: I(0x10000),
        },
        VectorBinaryMixedVop3 {
            op: VectorBinaryVop3Op::MulLoU32,
            dst: 10,
            src0: G(5),
            src1: V(0),
        },
        VectorAlu {
            op: VectorAluOp::AddNcU32,
            dst: 10,
            src0: G(4),
            src1: 10,
        },
        NativeBufferLoad4Offset {
            dst: 11,
            address: 10,
            resource: 0,
        },
        WaitLoad,
        Export {
            target: ExportTarget::Position0,
            sources: [11, 12, 13, 14],
        },
        // Vertex parameters share a second stream in the same record.
        ScalarAlu {
            op: ScalarAluOp::AddU32,
            dst: 4,
            src0: S(4),
            src1: I(16),
        },
        VectorBinaryMixedVop3 {
            op: VectorBinaryVop3Op::MulLoU32,
            dst: 10,
            src0: G(5),
            src1: V(0),
        },
        VectorAlu {
            op: VectorAluOp::AddNcU32,
            dst: 10,
            src0: G(4),
            src1: 10,
        },
        NativeBufferLoad4Offset {
            dst: 15,
            address: 10,
            resource: 0,
        },
        WaitLoad,
        Export {
            target: ExportTarget::Parameter(0),
            sources: [15, 16, 17, 18],
        },
        EndProgram,
    ])
}
fn pixel() -> Vec<DecodedInstruction> {
    use Instruction::*;
    let mut p: Vec<_> = (0..4)
        .map(|c| InterpolateMove {
            dst: c,
            parameter: 2,
            attribute: 0,
            component: c,
        })
        .collect();
    p.extend([
        VectorAlu {
            op: VectorAluOp::CvtPkrtzF16F32,
            dst: 4,
            src0: VectorSource::Register(0),
            src1: 1,
        },
        VectorAlu {
            op: VectorAluOp::CvtPkrtzF16F32,
            dst: 5,
            src0: VectorSource::Register(2),
            src1: 3,
        },
        NativeCompressedExport {
            target: 0,
            sources: [4, 5],
            done: true,
            valid_mask: true,
        },
        EndProgram,
    ]);
    nodes(p)
}
fn data() -> Vec<u8> {
    let mut bytes = vec![0u8; 16];
    bytes[0..4].copy_from_slice(&16u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&32u32.to_le_bytes());
    for p in [
        [-0.8f32, -0.8, 0.5, 1.0],
        [0.8, -0.8, 0.5, 1.0],
        [0.0, 0.8, 0.5, 1.0],
    ] {
        for x in p.into_iter().chain([0.25f32, 0.5, 0.75, 1.0]) {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
    }
    bytes
}
#[test]
fn phoenix_v36_authored_native_graphics_pixels_index_cache_fault() {
    let gpu = NativeCompute::new().expect("native Metal device required (no skip)");
    let compiled =
        v36::compile_decoded(&vertex(), &pixel(), &v36::Abi::new(0)).expect("typed compile");
    let desc =
        PreparedPipelineDesc::single_rgba8(compiled.msl, v36::VERTEX_ENTRY, v36::PIXEL_ENTRY);
    let pipeline = gpu
        .prepare_render_pipeline(&desc)
        .expect("generated MSL and native PSO compile");
    let again = gpu.prepare_render_pipeline(&desc).expect("cache lookup");
    assert!(std::sync::Arc::ptr_eq(&pipeline, &again));
    let bytes = data();
    let packet = v36::root_packet(&bytes, 0, 0x1234_0000).unwrap();
    let clear = [7, 11, 19, 255];
    let extent = [32, 32];
    let draw = |packet: &[u8], indices: Option<&[u32]>| {
        gpu.render_with_prepared_pipeline_checked(
            &pipeline,
            MetalBufferStream {
                slot: 0,
                bytes: packet,
            },
            indices.map(|i| (i, 3)),
            3,
            1,
            extent,
            clear,
            None,
            v36::FAULT_SLOT,
            [0.0; 4],
        )
    };
    let out = draw(&packet, None).expect("native nonindexed draw");
    let center = &out[(16 * 32 + 16) * 4..(16 * 32 + 16) * 4 + 4];
    for (actual, wanted) in center.iter().zip([64u8, 128, 191, 255]) {
        assert!(
            actual.abs_diff(wanted) <= 1,
            "actual={actual} expected={wanted}"
        );
    }
    assert_eq!(&out[..4], &clear);
    let indexed = draw(&packet, Some(&[2, 0, 1])).expect("native indexed draw");
    assert_eq!(
        out, indexed,
        "cyclic permutation preserves triangle and constant interpolated color"
    );
    let truncated = v36::root_packet(&bytes[..32], 0, 0x1234_0000).unwrap();
    assert!(
        draw(&truncated, None).is_err(),
        "GPU out of bounds must not publish pixels"
    );
    let invalid_index = [0, 1, 1000];
    assert!(draw(&packet, Some(&invalid_index)).is_err());
}
#[test]
fn phoenix_v36_root_packet_does_not_expand_declared_extent() {
    let p = v36::root_packet(&[1, 2, 3, 4, 5], 9, 0x1234).unwrap();
    assert_eq!(p.len(), 24);
    assert_eq!(&p[0..4], &5u32.to_le_bytes());
    assert_eq!(&p[4..8], &9u32.to_le_bytes());
    assert_eq!(&p[16..21], &[1, 2, 3, 4, 5]);
    assert_eq!(&p[21..24], &[0, 0, 0]);
    assert!(v36::root_packet(&[], 0, 0x1000).is_err());
    assert!(v36::root_packet(&[0; 4], 0, 1u64 << 48).is_err());
}

#[test]
fn retained_bgra_preserves_border_and_channel_order() {
    let gpu = NativeCompute::new().expect("native Metal device required");
    let compiled = v36::compile_decoded(&vertex(), &pixel(), &v36::Abi::new(0)).unwrap();
    let mut desc =
        PreparedPipelineDesc::single_rgba8(compiled.msl, v36::VERTEX_ENTRY, v36::PIXEL_ENTRY);
    desc.color_formats[0] = xenora_metal::PreparedRenderTargetFormat::Bgra8Unorm;
    let pipeline = gpu.prepare_render_pipeline(&desc).unwrap();
    let target = gpu
        .phoenix_v370_place_typed(32, 32, 1, false, 65536, None, 87, 1)
        .unwrap();
    let border = [19, 11, 7, 255];
    gpu.phoenix_v370_write_bgra(&target, &border.repeat(32 * 32))
        .unwrap();
    let packet = v36::root_packet(&data(), 0, 0x1234_0000).unwrap();
    gpu.render_prepared_pipeline_into_texture_checked(
        &pipeline,
        MetalBufferStream {
            slot: 0,
            bytes: &packet,
        },
        None,
        3,
        [32, 32],
        v36::FAULT_SLOT,
        [0.0; 4],
        None,
        target.checked_color_target().unwrap(),
    )
    .unwrap();
    let pixels = gpu.phoenix_v370_read_color(&target).unwrap();
    assert_eq!(&pixels[..4], &border);
    let center = (16 * 32 + 16) * 4;
    for (actual, expected) in pixels[center..center + 4].iter().zip([191, 128, 64, 255]) {
        assert!(
            actual.abs_diff(expected) <= 1,
            "actual={actual}, expected={expected}"
        );
    }
}

#[test]
fn independent_retained_draws_retire_faults_in_order() {
    let gpu = NativeCompute::new().expect("native Metal device required");
    let compiled = v36::compile_decoded(&vertex(), &pixel(), &v36::Abi::new(0)).unwrap();
    let desc =
        PreparedPipelineDesc::single_rgba8(compiled.msl, v36::VERTEX_ENTRY, v36::PIXEL_ENTRY);
    let pipeline = gpu.prepare_render_pipeline(&desc).unwrap();
    let target = || {
        gpu.phoenix_v370_place_typed(32, 32, 1, false, 65536, None, 28, 1)
            .unwrap()
    };
    let first = target();
    let second = target();
    let third = target();
    let valid = v36::root_packet(&data(), 0, 0x1234_0000).unwrap();
    let truncated = v36::root_packet(&data()[..32], 0, 0x1234_0000).unwrap();
    assert!(gpu.retained_draw_queue(0).is_err());
    assert!(gpu.retained_draw_queue(4).is_err());
    let mut queue = gpu.retained_draw_queue(2).unwrap();
    assert!(!queue.poll_oldest().unwrap());
    let submit = |queue: &mut xenora_metal::RetainedDrawQueue<'_>, target, bytes: &[u8]| {
        queue.submit(
            &pipeline,
            MetalBufferStream { slot: 0, bytes },
            None,
            3,
            [32, 32],
            v36::FAULT_SLOT,
            [0.0; 4],
            target,
        )
    };
    submit(&mut queue, &first, &truncated).unwrap();
    assert!(submit(&mut queue, &first, &valid).is_err());
    submit(&mut queue, &second, &valid).unwrap();
    assert!(submit(&mut queue, &third, &valid).is_err());
    assert_eq!(queue.pending_count(), 2);
    assert_eq!(
        queue.wait_oldest().unwrap_err().operation,
        "V36 shader execution"
    );
    assert_eq!(queue.pending_count(), 1);
    assert!(queue.wait_oldest().unwrap());
    assert!(!queue.wait_oldest().unwrap());
    let pixels = gpu.phoenix_v370_read_color(&second).unwrap();
    let center = (16 * 32 + 16) * 4;
    for (actual, expected) in pixels[center..center + 4].iter().zip([64, 128, 191, 255]) {
        assert!(actual.abs_diff(expected) <= 1);
    }
}
