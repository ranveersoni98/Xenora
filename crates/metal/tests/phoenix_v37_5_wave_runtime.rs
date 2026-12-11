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
fn phoenix_v37_5_native_wave64_runtime_resources() {
    let gpu = NativeCompute::new().expect("native Metal device required");
    let mut base = Abi::register(64, 0, 20);
    base.scalar_words = vec![(8, 0), (9, 0), (12, 0), (13, 0), (14, 0), (15, 0)];
    base.regions = vec![
        Region {
            address: 0x1000,
            words: vec![0; 4],
        },
        Region {
            address: 0x2000,
            words: vec![0; 4],
        },
    ];
    // Explicit raw descriptor contract for this authored fixture only.
    let descriptor = [0x2000, 0, 16, 0];
    let abi = RuntimeWaveAbi {
        base,
        vgprs: vec![0, 1],
        raw_buffers: vec![RuntimeRawBuffer {
            descriptor,
            region: 1,
        }],
    };
    let nodes = [
        d(
            0,
            Instruction::ScalarPointerLoad {
                dst: 16,
                base: 8,
                offset: 0,
                dwords: 1,
            },
        ),
        d(4, Instruction::WaitScalarLoad),
        d(
            8,
            Instruction::NativeBufferLoad4Offset {
                dst: 20,
                address: 0,
                resource: 12,
            },
        ),
        d(12, Instruction::WaitLoad),
        d(
            16,
            Instruction::ScalarBufferLoad {
                dst: 17,
                resource: 12,
                offset: 4,
                soffset: None,
                dwords: 1,
            },
        ),
        d(20, Instruction::WaitScalarLoad),
        d(
            24,
            Instruction::VectorAlu {
                op: VectorAluOp::AddNcU32,
                dst: 20,
                src0: VectorSource::Scalar(16),
                src1: 20,
            },
        ),
        d(
            28,
            Instruction::VectorAlu {
                op: VectorAluOp::AddNcU32,
                dst: 20,
                src0: VectorSource::Register(1),
                src1: 20,
            },
        ),
        d(
            32,
            Instruction::VectorAlu {
                op: VectorAluOp::AddNcU32,
                dst: 20,
                src0: VectorSource::Scalar(17),
                src1: 20,
            },
        ),
        d(36, Instruction::EndProgram),
    ];
    let msl = compile_runtime_decoded(&nodes, &abi).unwrap();
    let n = abi.packet_words().unwrap();
    let out_words = abi.base.padded_invocations().unwrap() * 4;
    let layouts = [
        MetalComputeBufferLayout {
            slot: 0,
            words: n,
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 1,
            words: out_words,
            writable: true,
        },
    ];
    let p = gpu
        .prepare_compute_bindings(&msl, ENTRY, [64, 1, 1], &layouts)
        .unwrap();
    let input: Vec<u32> = (0..64u32).flat_map(|i| [0, i]).collect();
    let out = vec![0; out_words];
    let run = |x: u32, y: u32, desc: [u32; 4], address: u32| {
        let sgprs = [address, 0, desc[0], desc[1], desc[2], desc[3]];
        let packet = abi
            .packet(&input, &sgprs, &[&[x, 0, 0, 0], &[y, 22, 33, 44]])
            .unwrap();
        let result = gpu
            .dispatch_compute_bindings(&p, [1, 1, 1], &[(0, &packet), (1, &out)])
            .unwrap();
        read_register_output(&result[0].1, &abi.base)
    };
    // Same native PSO, two different resource snapshots and all 64 lanes.
    assert_eq!(
        run(11, 17, descriptor, 0x1000).unwrap(),
        (50..114).collect::<Vec<u32>>()
    );
    assert_eq!(
        run(91, 3, descriptor, 0x1000).unwrap(),
        (116..180).collect::<Vec<u32>>()
    );
    assert!(run(11, 17, [0x2000, 0, 16, 1], 0x1000).is_err());
    assert!(run(11, 17, descriptor, 0x3000).is_err());
    let mut bad = input.clone();
    bad[0] = 4; // 16-byte load would exceed the region.
    let packet = abi
        .packet(
            &bad,
            &[0x1000, 0, 0x2000, 0, 16, 0],
            &[&[11, 0, 0, 0], &[17, 22, 33, 44]],
        )
        .unwrap();
    let result = gpu
        .dispatch_compute_bindings(&p, [1, 1, 1], &[(0, &packet), (1, &out)])
        .unwrap();
    assert!(read_register_output(&result[0].1, &abi.base).is_err());
}
