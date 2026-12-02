// SPDX-License-Identifier: GPL-3.0-or-later

//! Known answers for the packed MMX forms from SSE, SSE2 and SSSE3. The
//! classifications and lane expectations come from Intel SDM Vol. 1,
//! sections 10.4.4, 11.4.2 and 12.6, and the individual Vol. 2 instruction
//! descriptions. These tests exercise the synthetic semantics and state model.

use xenora_loader::cpu::xstate::{ExtendedState, XstateError};
use xenora_loader::x86_mmx::{MmxExtension, MmxImmediateOp, MmxPackedOp};
use xenora_loader::x86_table::Op::{self, *};

const SSE: &[Op] = &[
    Pavgb, Pavgw, Pmaxub, Pmaxsw, Pminub, Pminsw, Pmulhuw, Psadbw,
];
const SSE2: &[Op] = &[Paddq, Psubq, Pmuludq];
const SSSE3: &[Op] = &[
    Pabsb, Pabsw, Pabsd, Phaddw, Phaddd, Phaddsw, Phsubw, Phsubd, Phsubsw, Pmaddubsw, Pmulhrsw,
    Pshufb, Psignb, Psignw, Psignd,
];

fn packed(op: Op) -> MmxPackedOp {
    MmxPackedOp::from_extension_op(op)
        .unwrap_or_else(|| panic!("missing {op:?}"))
        .0
}

fn check(op: Op, dst: u64, src: u64, expected: u64) {
    assert_eq!(
        packed(op).result(dst, src),
        expected,
        "{op:?}({dst:#018x}, {src:#018x})"
    );
}

// Specify lanes in increasing architectural order, lowest first.
fn bytes(lanes: [u8; 8]) -> u64 {
    u64::from_le_bytes(lanes)
}

fn words(lanes: [u16; 4]) -> u64 {
    let [a, b, c, d] = lanes;
    u64::from(a) | (u64::from(b) << 16) | (u64::from(c) << 32) | (u64::from(d) << 48)
}

fn dwords(lanes: [u32; 2]) -> u64 {
    u64::from(lanes[0]) | (u64::from(lanes[1]) << 32)
}

#[test]
fn feature_families_and_memory_widths_match_mmx_forms() {
    use MmxExtension::{Sse, Sse2, Ssse3};
    assert_eq!(SSE.len() + SSE2.len() + SSSE3.len() + 2, 28);
    for &op in Op::ALL {
        let expected = if SSE.contains(&op) {
            Some((Sse, 8))
        } else if SSE2.contains(&op) {
            Some((Sse2, 8))
        } else if SSSE3.contains(&op) {
            Some((Ssse3, 8))
        } else {
            None
        };
        assert_eq!(
            MmxPackedOp::from_extension_op(op)
                .map(|(op, extension)| (extension, op.memory_bytes())),
            expected,
            "{op:?}"
        );
        if expected.is_some() {
            assert!(MmxPackedOp::from_op(op).is_none(), "{op:?}");
        }
    }
    for (op, feature) in [
        (MmxImmediateOp::Pshufw, Sse),
        (MmxImmediateOp::Palignr, Ssse3),
    ] {
        assert_eq!(op.extension(), feature);
        assert_eq!(op.memory_bytes(), 8);
    }
    assert!(MmxPackedOp::from_op(Palignr).is_none());
}

#[test]
fn sse_averages_minimums_maximums_and_unsigned_products() {
    let a = bytes([0, 1, 254, 255, 128, 127, 255, 10]);
    let b = bytes([1, 2, 255, 255, 127, 128, 0, 10]);
    check(Pavgb, a, b, bytes([1, 2, 255, 255, 128, 128, 128, 10]));
    check(Pminub, a, b, bytes([0, 1, 254, 255, 127, 127, 0, 10]));
    check(Pmaxub, a, b, bytes([1, 2, 255, 255, 128, 128, 255, 10]));
    check(
        Pavgw,
        words([0, 0xffff, 0x8000, 0x7fff]),
        words([1, 0xffff, 0x7fff, 0]),
        words([1, 0xffff, 0x8000, 0x4000]),
    );
    let a = words([0, 0xffff, 0x8000, 0x7fff]);
    let b = words([1, 0xfffe, 0x7fff, 0]);
    check(Pminsw, a, b, words([0, 0xfffe, 0x8000, 0]));
    check(Pmaxsw, a, b, words([1, 0xffff, 0x7fff, 0x7fff]));
    check(
        Pmulhuw,
        words([0xffff, 0x8000, 0xfffe, 1]),
        words([0xffff, 2, 0x8000, 0xffff]),
        words([0xfffe, 1, 0x7fff, 0]),
    );
}

#[test]
fn sse_sum_of_absolute_byte_differences_clears_high_bits() {
    let a = bytes([0, 1, 254, 255, 128, 127, 255, 10]);
    let b = bytes([1, 2, 255, 255, 127, 128, 0, 10]);
    check(Psadbw, a, b, 260);
    check(Psadbw, u64::MAX, 0, 2040);
    check(Psadbw, 0, u64::MAX, 2040);
    check(Psadbw, a, a, 0);
}

#[test]
fn sse2_quadword_arithmetic_and_low_unsigned_dword_product() {
    check(Paddq, u64::MAX, 1, 0);
    check(Paddq, 0x0000_0000_ffff_ffff, 1, 0x0000_0001_0000_0000);
    check(Psubq, 0, 1, u64::MAX);
    check(Psubq, 0x0000_0001_0000_0000, 1, 0x0000_0000_ffff_ffff);
    check(Pmuludq, u64::MAX, u64::MAX, 0xffff_fffe_0000_0001);
    check(
        Pmuludq,
        0xdead_beef_0000_0003,
        0x1234_5678_8000_0000,
        0x0000_0001_8000_0000,
    );
    check(Pmuludq, 0xffff_ffff_0000_0000, u64::MAX, 0);
}

#[test]
fn ssse3_horizontal_word_and_dword_arithmetic_places_old_destination_first() {
    let a = words([0x7fff, 1, 0x8000, 0xffff]);
    let b = words([3, 9, 10, 0xffec]);
    check(Phaddw, a, b, words([0x8000, 0x7fff, 12, 0xfff6]));
    check(Phaddsw, a, b, words([0x7fff, 0x8000, 12, 0xfff6]));
    check(Phsubw, a, b, words([0x7ffe, 0x8001, 0xfffa, 30]));

    let a = words([0x7fff, 0xffff, 0x8000, 1]);
    let b = words([2, 10, 0xfff4, 0xfff6]);
    check(Phsubw, a, b, words([0x8000, 0x7fff, 0xfff8, 0xfffe]));
    check(Phsubsw, a, b, words([0x7fff, 0x8000, 0xfff8, 0xfffe]));

    check(
        Phaddd,
        dwords([0x7fff_ffff, 1]),
        dwords([0x8000_0000, 0xffff_ffff]),
        dwords([0x8000_0000, 0x7fff_ffff]),
    );
    check(
        Phsubd,
        dwords([0x7fff_ffff, 0x8000_0000]),
        dwords([10, 25]),
        dwords([0xffff_ffff, 0xffff_fff1]),
    );
}

#[test]
fn ssse3_signed_absolute_values_ignore_the_old_destination() {
    for old in [0, u64::MAX, 0x1020_3040_5060_7080] {
        check(
            Pabsb,
            old,
            bytes([0x80, 0xff, 0, 1, 0x7f, 0xfe, 0x81, 0x40]),
            bytes([0x80, 1, 0, 1, 0x7f, 2, 0x7f, 0x40]),
        );
        check(
            Pabsw,
            old,
            words([0x8000, 0xffff, 0, 0x7fff]),
            words([0x8000, 1, 0, 0x7fff]),
        );
        check(
            Pabsd,
            old,
            dwords([0x8000_0000, 0xffff_ffff]),
            dwords([0x8000_0000, 1]),
        );
    }
}

#[test]
fn ssse3_sign_uses_each_source_lane_and_wraps_minimum_on_negation() {
    check(
        Psignb,
        bytes([0x80, 0xff, 0x7f, 5, 0x81, 0x80, 3, 0]),
        bytes([0xff, 1, 0x80, 0, 0x81, 1, 0x7f, 0xff]),
        bytes([0x80, 0xff, 0x81, 0, 0x7f, 0x80, 3, 0]),
    );
    check(
        Psignw,
        words([0x8000, 0xffff, 5, 7]),
        words([0xffff, 1, 0, 0x8000]),
        words([0x8000, 0xffff, 0, 0xfff9]),
    );
    check(
        Psignd,
        dwords([0x8000_0000, 0x7fff_ffff]),
        dwords([0x8000_0000, 0xffff_ffff]),
        dwords([0x8000_0000, 0x8000_0001]),
    );
    check(Psignd, dwords([3, 7]), dwords([0, 2]), dwords([0, 7]));
}

#[test]
fn ssse3_mixed_signed_multiply_add_and_rounded_scaled_products() {
    // Adjacent product sums are 64770, -65280, 3, and 2 before saturation.
    check(
        Pmaddubsw,
        bytes([255, 255, 255, 255, 5, 7, 4, 3]),
        bytes([127, 127, 128, 128, 2, 255, 255, 2]),
        words([0x7fff, 0x8000, 3, 2]),
    );
    // Scale by 2^-15 and round toward +infinity on ties. The largest
    // positive scaled product becomes 0x8000 after truncating to 16 bits.
    check(
        Pmulhrsw,
        words([0x8000, 0xffff, 1, 0x4000]),
        words([0x8000, 0x4000, 0x4000, 0x4000]),
        words([0x8000, 0, 1, 0x2000]),
    );
    check(
        Pmulhrsw,
        words([0xfffd, 0xfffe, 3, 2]),
        words([0x4000; 4]),
        words([0xffff, 0xffff, 2, 1]),
    );
}

#[test]
fn ssse3_byte_shuffle_uses_three_index_bits_and_high_bit_zeroing() {
    let input = [10, 20, 30, 40, 50, 60, 70, 80];
    check(
        Pshufb,
        bytes(input),
        bytes([0x07, 0x0e, 0x71, 0x83, 0x78, 0x7d, 0x80, 0xff]),
        bytes([80, 70, 20, 0, 10, 60, 0, 0]),
    );
    for control in u8::MIN..=u8::MAX {
        let lane = if control >= 128 {
            0
        } else {
            input[usize::from(control % 8)]
        };
        check(Pshufb, bytes(input), bytes([control; 8]), bytes([lane; 8]));
    }
}

#[test]
fn every_pshufw_control_selects_only_source_words() {
    let source = [0x1234, 0x5678, 0x9abc, 0xdef0];
    for control in u8::MIN..=u8::MAX {
        // Independently decompose the immediate into base-four digits.
        let mut order = control;
        let expected = words(std::array::from_fn(|_| {
            let word = source[usize::from(order % 4)];
            order /= 4;
            word
        }));
        assert_eq!(
            MmxImmediateOp::Pshufw.result(u64::MAX, words(source), control),
            expected
        );
        assert_eq!(
            MmxImmediateOp::Pshufw.result(0, words(source), control),
            expected
        );
    }
}

#[test]
fn every_palignr_control_selects_an_unsigned_byte_offset() {
    let dst = [9, 10, 11, 12, 13, 14, 15, 16];
    let src = [1, 2, 3, 4, 5, 6, 7, 8];
    let stream = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    for control in u8::MIN..=u8::MAX {
        let expected = bytes(std::array::from_fn(|i| {
            stream.get(usize::from(control) + i).copied().unwrap_or(0)
        }));
        assert_eq!(
            MmxImmediateOp::Palignr.result(bytes(dst), bytes(src), control),
            expected
        );
    }
}

fn alias_state() -> ExtendedState {
    let mut state = ExtendedState::default();
    state.x87.status = 0x5a00;
    state.x87.tag = 0x8e9c;
    state.st[2] = [1, 2, 3, 4, 5, 6, 7, 8, 0x12, 0x34];
    state.st[7] = [9, 10, 11, 12, 13, 14, 15, 16, 0x56, 0x78];
    state.st[5] = [0x99; 10];
    state.xmm[2] = 0x1234;
    state.ymm_high[7] = 0x5678;
    state.fip = 0x8080;
    state
}

#[test]
fn extension_register_and_value_operations_update_the_physical_alias_only() {
    let mut state = alias_state();
    let mut expected = state.clone();
    expected.x87.status = 0x4200;
    expected.x87.tag = 0;
    expected.st[2] = [9, 10, 11, 12, 13, 14, 15, 16, 0xff, 0xff];
    packed(Pmaxub).apply_register(&mut state, 2, 7).unwrap();
    assert_eq!(state, expected);

    // The original destination bytes are also the indices when operands alias.
    expected.st[7] = [10, 11, 12, 13, 14, 15, 16, 9, 0xff, 0xff];
    packed(Pshufb).apply_register(&mut state, 7, 7).unwrap();
    assert_eq!(state, expected);

    expected.st[2] = [128, 0, 1, 0, 127, 0, 127, 0, 0xff, 0xff];
    packed(Pabsw)
        .apply_value(&mut state, 2, words([0xff80, 0xffff, 0xff81, 127]))
        .unwrap();
    assert_eq!(state, expected);
}

#[test]
fn immediate_register_and_value_operations_snapshot_source_before_write() {
    let mut state = alias_state();
    let mut expected = state.clone();
    expected.x87.status = 0x4200;
    expected.x87.tag = 0;
    expected.st[7] = [15, 16, 13, 14, 11, 12, 9, 10, 0xff, 0xff];
    MmxImmediateOp::Pshufw
        .apply_register(&mut state, 7, 7, 0x1b)
        .unwrap();
    assert_eq!(state, expected);

    expected.st[2] = [15, 16, 1, 2, 3, 4, 5, 6, 0xff, 0xff];
    MmxImmediateOp::Palignr
        .apply_value(&mut state, 2, bytes([9, 10, 11, 12, 13, 14, 15, 16]), 6)
        .unwrap();
    assert_eq!(state, expected);

    expected.st[2] = [1, 2, 3, 4, 5, 6, 15, 16, 0xff, 0xff];
    MmxImmediateOp::Palignr
        .apply_register(&mut state, 2, 2, 2)
        .unwrap();
    assert_eq!(state, expected);
}

#[test]
fn invalid_indexes_do_not_change_the_extended_state() {
    let mut state = alias_state();
    let original = state.clone();
    for &op in SSE.iter().chain(SSE2).chain(SSSE3) {
        let op = packed(op);
        for (dst, src) in [(8, 2), (2, 8), (8, 8), (usize::MAX, 7), (7, usize::MAX)] {
            assert_eq!(
                op.apply_register(&mut state, dst, src),
                Err(XstateError::InvalidRegister)
            );
            assert_eq!(state, original);
        }
        for dst in [8, usize::MAX] {
            assert_eq!(
                op.apply_value(&mut state, dst, 0),
                Err(XstateError::InvalidRegister)
            );
            assert_eq!(state, original);
        }
    }
    for op in [MmxImmediateOp::Pshufw, MmxImmediateOp::Palignr] {
        for (dst, src) in [(8, 2), (2, 8), (8, 8), (usize::MAX, 7), (7, usize::MAX)] {
            assert_eq!(
                op.apply_register(&mut state, dst, src, 0),
                Err(XstateError::InvalidRegister)
            );
            assert_eq!(state, original);
        }
        for dst in [8, usize::MAX] {
            assert_eq!(
                op.apply_value(&mut state, dst, 0, 0),
                Err(XstateError::InvalidRegister)
            );
            assert_eq!(state, original);
        }
    }
}
