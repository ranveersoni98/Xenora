// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_shader::{Architecture, compile};

const WAVE32_CONTROL: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");

#[test]
fn upper_exec_write_does_not_change_wave32_lowering() {
    // s_mov_b32 exec_hi, 1. Wave width is part of the compute ABI.
    let mut stream = vec![0x81, 0x03, 0xff, 0xbe];
    stream.extend_from_slice(WAVE32_CONTROL);
    let with_upper_write = compile(Architecture::Gfx1030, &stream).unwrap();
    let control = compile(Architecture::Gfx1030, WAVE32_CONTROL).unwrap();
    assert_eq!(with_upper_write.msl, control.msl);
}

#[test]
fn raw_permutation_keeps_its_wave32_scope_with_upper_exec_set() {
    // gfx1030 encodes this operation identically for both wave sizes. The
    // raw fixture ABI selects Wave32, so upper EXEC cannot open another bank.
    let fixture = include_bytes!("../../../fixtures/rdna2/ds-bpermute-masked.bin");
    let mut stream = 0xbeff_0381u32.to_le_bytes().to_vec();
    stream.extend_from_slice(fixture);
    let compiled = compile(Architecture::Gfx1030, &stream).unwrap();
    let control = compile(Architecture::Gfx1030, fixture).unwrap();
    assert_eq!(compiled.msl, control.msl);
    assert!(compiled.msl.contains("thread_index & 31u"));
}
