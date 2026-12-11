// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::{MetalComputeBufferLayout, NativeCompute};
use xenora_shader::phoenix_v36_wave::*;
fn d(offset: usize, instruction: Instruction) -> DecodedInstruction {
    DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    }
}
#[test]
fn phoenix_v37_6_fragment_wave_native_readback() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let a = FragmentWaveAbi {
        runtime: RuntimeWaveAbi {
            base: Abi::position(64, 0),
            vgprs: vec![0],
            raw_buffers: vec![],
        },
        interpolants: vec![(0, 0), (0, 1)],
    };
    let nodes = [
        d(
            0,
            Instruction::InterpolateMove {
                dst: 8,
                parameter: 2,
                attribute: 0,
                component: 0,
            },
        ),
        d(
            4,
            Instruction::InterpolateMove {
                dst: 9,
                parameter: 2,
                attribute: 0,
                component: 1,
            },
        ),
        d(
            8,
            Instruction::MoveB32 {
                dst: 10,
                src: VectorSource::Immediate(1.0f32.to_bits()),
            },
        ),
        d(
            12,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [8, 9, 8, 10],
            },
        ),
        d(16, Instruction::EndProgram),
    ];
    let source = compile_fragment_runtime_decoded(&nodes, &a).unwrap();
    let layouts = [
        MetalComputeBufferLayout {
            slot: 0,
            words: a.packet_words().unwrap(),
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 1,
            words: 256,
            writable: true,
        },
    ];
    let p = gpu
        .prepare_compute_bindings(&source, ENTRY, [64, 1, 1], &layouts)
        .unwrap();
    for scale in [1.0f32, 0.5] {
        let data: Vec<f32> = (0..64)
            .flat_map(|i| [i as f32 / 64.0 * scale, 0.25])
            .collect();
        let input = a.packet(&[0; 64], &[], &[], &data).unwrap();
        let output = vec![0u32; 256];
        let results = gpu
            .dispatch_compute_bindings(&p, [1, 1, 1], &[(0, &input), (1, &output)])
            .unwrap();
        let rgba = a.read_colors(&results[0].1).unwrap();
        for (i, pixel) in rgba.iter().enumerate() {
            assert_eq!(*pixel, [data[i * 2], 0.25, data[i * 2], 1.0]);
        }
    }
    let nodes = [
        d(
            0,
            Instruction::MoveB32 {
                dst: 8,
                src: VectorSource::Immediate(0x38003c00),
            },
        ),
        d(
            4,
            Instruction::MoveB32 {
                dst: 9,
                src: VectorSource::Immediate(0x3c000000),
            },
        ),
        d(
            8,
            Instruction::NativeCompressedExport {
                target: 0,
                sources: [8, 9],
                done: true,
                valid_mask: true,
            },
        ),
        d(12, Instruction::EndProgram),
    ];
    let source = compile_fragment_runtime_decoded(&nodes, &a).unwrap();
    let p = gpu
        .prepare_compute_bindings(&source, ENTRY, [64, 1, 1], &layouts)
        .unwrap();
    let input = a.packet(&[0; 64], &[], &[], &[0.0; 128]).unwrap();
    let output = vec![0u32; 256];
    let r = gpu
        .dispatch_compute_bindings(&p, [1, 1, 1], &[(0, &input), (1, &output)])
        .unwrap();
    assert!(
        a.read_colors(&r[0].1)
            .unwrap()
            .iter()
            .all(|p| *p == [1., 0.5, 0., 1.])
    );
}

// PHOENIX_V38_AUTHORED_INTEGRATION
#[test]
fn phoenix_v38_runtime_packet_native_readback() {
    let gpu = NativeCompute::new().expect("native Metal device required");
    let a = FragmentWaveAbi {
        runtime: RuntimeWaveAbi {
            base: Abi::position(64, 0),
            vgprs: vec![0],
            raw_buffers: vec![],
        },
        interpolants: vec![(0, 0), (0, 1)],
    };
    let nodes = [
        d(
            0,
            Instruction::InterpolateMove {
                dst: 8,
                parameter: 2,
                attribute: 0,
                component: 0,
            },
        ),
        d(
            4,
            Instruction::InterpolateMove {
                dst: 9,
                parameter: 2,
                attribute: 0,
                component: 1,
            },
        ),
        d(
            8,
            Instruction::MoveB32 {
                dst: 10,
                src: VectorSource::Immediate(1.0f32.to_bits()),
            },
        ),
        d(
            12,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [8, 9, 8, 10],
            },
        ),
        d(16, Instruction::EndProgram),
    ];
    let src = compile_fragment_runtime_decoded(&nodes, &a).unwrap();
    let layouts = [
        MetalComputeBufferLayout {
            slot: 0,
            words: a.packet_words().unwrap(),
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 1,
            words: 256,
            writable: true,
        },
    ];
    let p = gpu
        .prepare_compute_bindings(&src, ENTRY, [64, 1, 1], &layouts)
        .unwrap();
    for phase in [0.0f32, 0.25, 0.5, 0.75] {
        let prefix = a.runtime.packet(&[0; 64], &[], &[]).unwrap();
        let varying: Vec<f32> = (0..64).flat_map(|i| [i as f32 / 64.0, phase]).collect();
        let input = a.packet_from_runtime(prefix, &varying).unwrap();
        let output = vec![0u32; 256];
        let result = gpu
            .dispatch_compute_bindings(&p, [1, 1, 1], &[(0, &input), (1, &output)])
            .unwrap();
        let rgba = a.read_colors(&result[0].1).unwrap();
        for (i, pixel) in rgba.iter().enumerate() {
            assert_eq!(*pixel, [varying[2 * i], phase, varying[2 * i], 1.0]);
        }
    }
}
