// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, CompileError, ENTRY_POINT, compile};

const STORE_AT: usize = 0x20;
const B8: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write-b8-packed.bin");
const B16: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write-b16-packed.bin");
const FIXTURES: [(&[u8], usize); 2] = [(B8, 1), (B16, 2)];
const SIZES: [usize; 13] = [1, 2, 3, 7, 31, 32, 33, 63, 64, 65, 257, 1024, 4096];

fn input(size: usize, bytes: usize, partial: bool) -> Vec<u32> {
    let slots = 4 / bytes;
    let writers = if partial { slots / 2 } else { slots };
    (0..size)
        .map(|lane| {
            let wave_lane = lane % 32;
            let word = 224 + wave_lane / writers;
            let writer = wave_lane % writers;
            let slot = if partial { writer * 2 + 1 } else { writer };
            let address = word * 4 + slot * bytes;
            let payload = (lane as u32)
                .wrapping_mul(0x9e37_79b9)
                .wrapping_add(size as u32 + 11);
            (address as u32) << 16 | (payload & 0x0000_ffff)
        })
        .collect()
}

fn expected(input: &[u32], bytes: usize) -> Vec<u32> {
    let mut output = Vec::with_capacity(input.len());
    for wave in input.chunks(32) {
        let mut memory = [0_u8; 1024];
        for &lane in wave {
            let address = (lane >> 16) as usize;
            memory[address..address + bytes].copy_from_slice(&lane.to_le_bytes()[..bytes]);
        }
        output.extend(wave.iter().map(|lane| {
            let word = (lane >> 16) as usize & !3;
            u32::from_le_bytes(memory[word..word + 4].try_into().unwrap())
        }));
    }
    output
}

#[test]
fn narrow_store_fixtures_match_both_cpu_interpreters() {
    for (code, bytes) in FIXTURES {
        compile(Architecture::Gfx1030, code).unwrap();
        for partial in [false, true] {
            for size in SIZES {
                let input = input(size, bytes, partial);
                let output = expected(&input, bytes);
                assert_eq!(xenora_ref::execute(code, &input).unwrap(), output);
                assert_eq!(independent_ref::execute(code, &input).unwrap(), output);
            }
        }
    }
}

#[test]
#[ignore = "native Metal validation"]
fn narrow_store_fixtures_match_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut compared = 0;
    for (code, bytes) in FIXTURES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for partial in [false, true] {
            for size in SIZES {
                let input = input(size, bytes, partial);
                assert_eq!(
                    metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap(),
                    expected(&input, bytes),
                    "{bytes} bytes, partial={partial}, {size} lanes"
                );
                launches += 1;
                compared += size;
            }
        }
    }
    println!("{launches} narrow-store launches, {compared} result words");
}

#[test]
fn rejects_partial_exec_reserved_fields_misalignment_and_overlapping_bytes() {
    let input = input(64, 2, false);
    let mut odd = B16.to_vec();
    odd[STORE_AT] = 1;
    let mut reserved_data = B16.to_vec();
    reserved_data[STORE_AT + 6] = 1;
    let mut reserved_dest = B16.to_vec();
    reserved_dest[STORE_AT + 7] = 1;
    let mut gds = B16.to_vec();
    gds[STORE_AT + 2] |= 2;
    let mut partial_exec = B16.to_vec();
    partial_exec.splice(STORE_AT..STORE_AT, 0xbefe_0381_u32.to_le_bytes());
    for code in [odd, reserved_data, reserved_dest, gds, partial_exec] {
        assert!(compile(Architecture::Gfx1030, &code).is_err());
        assert!(xenora_ref::execute(&code, &input).is_err());
        assert!(independent_ref::execute(&code, &input).is_err());
    }
    let mut overlap = input;
    overlap[1] = (overlap[0] & 0xffff_0000) | (overlap[1] & 0x0000_ffff);
    assert!(xenora_ref::execute(B16, &overlap).is_err());
    assert!(independent_ref::execute(B16, &overlap).is_err());
}

#[test]
fn aligned_out_of_range_store_is_dropped_by_oracles_and_refused_by_compiler() {
    let mut outside = B16.to_vec();
    outside[STORE_AT..STORE_AT + 2].copy_from_slice(&1024_u16.to_le_bytes());
    let input = input(64, 2, false);
    assert!(matches!(
        compile(Architecture::Gfx1030, &outside),
        Err(CompileError::Verify {
            offset: STORE_AT,
            ..
        })
    ));
    assert_eq!(xenora_ref::execute(&outside, &input).unwrap(), vec![0; 64]);
    assert_eq!(
        independent_ref::execute(&outside, &input).unwrap(),
        vec![0; 64]
    );
}

#[test]
fn out_of_range_address_addition_does_not_wrap_to_lds_zero() {
    let mut code = B8.to_vec();
    // LLVM encodings for v_mov_b32_e32 v2, -1 and v_mov_b32_e32 v2, 0,
    // replacing the address mask before the store and word base before the read.
    code[0x1c..0x20].copy_from_slice(&0x7e04_02c1_u32.to_le_bytes());
    code[0x34..0x38].copy_from_slice(&0x7e04_0280_u32.to_le_bytes());
    code[STORE_AT] = 1;
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify {
            offset: STORE_AT,
            ..
        })
    ));
    assert_eq!(xenora_ref::execute(&code, &[1]).unwrap(), vec![0]);
    assert_eq!(independent_ref::execute(&code, &[1]).unwrap(), vec![0]);
}
