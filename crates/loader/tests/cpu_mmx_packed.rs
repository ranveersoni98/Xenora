// SPDX-License-Identifier: GPL-3.0-or-later

//! Known answers derived from Intel SDM Vol. 2 instruction descriptions for the
//! baseline MMX packed integer instructions and Vol. 1, Chapter 9 (MMX
//! Technology Programming). The expected values are literal lane calculations
//! and describe the synthetic model; this is not x86 hardware comparison.

use Op::*;
use xenora_loader::cpu::xstate::{ExtendedState, XstateError};
use xenora_loader::x86_mmx::MmxPackedOp;
use xenora_loader::x86_table::Op;

fn check(op: Op, dst: u64, src: u64, expected: u64) {
    let packed = MmxPackedOp::from_op(op).unwrap_or_else(|| panic!("missing {op:?}"));
    assert_eq!(
        packed.result(dst, src),
        expected,
        "{op:?}({dst:#018x}, {src:#018x})"
    );
}

#[test]
fn wrapping_and_saturating_arithmetic() {
    // Lanes are listed in each literal with the most significant lane first.
    // Include wrap between lanes, both saturation bounds, and normal results.
    let dst = 0xff80_7f00_0180_ff7f;
    let src = 0x01ff_0101_ff80_0280;
    for (op, expected) in [
        (Paddb, 0x007f_8001_0000_01ff),
        (Psubb, 0xfe81_7eff_0200_fdff),
        (Paddsb, 0x0080_7f01_0080_01ff),
        (Psubsb, 0xfe81_7eff_0200_fd7f),
        (Paddusb, 0xffff_8001_ffff_ffff),
        (Psubusb, 0xfe00_7e00_0000_fd00),
    ] {
        check(op, dst, src, expected);
    }
    check(
        Psubsb,
        0x807f_807f_807f_807f,
        0x01ff_01ff_01ff_01ff,
        0x807f_807f_807f_807f,
    );
    let dst = 0xffff_8000_7fff_0001;
    let src = 0x0001_ffff_0002_8000;
    for (op, expected) in [
        (Paddw, 0x0000_7fff_8001_8001),
        (Psubw, 0xfffe_8001_7ffd_8001),
        (Paddsw, 0x0000_8000_7fff_8001),
        (Psubsw, 0xfffe_8001_7ffd_7fff),
        (Paddusw, 0xffff_ffff_8001_8001),
        (Psubusw, 0xfffe_0000_7ffd_0000),
    ] {
        check(op, dst, src, expected);
    }
    check(
        Psubsw,
        0x8000_7fff_8000_7fff,
        0x0001_ffff_0001_ffff,
        0x8000_7fff_8000_7fff,
    );
    check(
        Paddd,
        0xffff_ffff_7fff_ffff,
        0x0000_0001_0000_0002,
        0x0000_0000_8000_0001,
    );
    check(
        Psubd,
        0xffff_ffff_7fff_ffff,
        0x0000_0001_0000_0002,
        0xffff_fffe_7fff_fffd,
    );
    check(Psubd, 0x0000_0002_0000_0000, 1, 0x0000_0002_ffff_ffff);
}

#[test]
fn signed_products_and_pairwise_multiply_add() {
    // Products: +1073741824, -6, +65534, -4660.
    let dst = 0x8000_fffe_7fff_1234;
    let src = 0x8000_0003_0002_ffff;
    check(Pmullw, dst, src, 0x0000_fffa_fffe_edcc);
    check(Pmulhw, dst, src, 0x4000_ffff_0000_ffff);
    check(Pmaddwd, dst, src, 0x3fff_fffa_0000_edca);

    // The only PMADDWD overflow occurs for two products of -32768 squared.
    check(
        Pmaddwd,
        0x8000_8000_8000_8000,
        0x8000_8000_8000_8000,
        0x8000_0000_8000_0000,
    );
    check(Pmaddwd, 0x0001_ffff_0001_ffff, 0x0001_0001_0001_0001, 0);
}

#[test]
fn comparisons_return_full_lane_masks() {
    let dst = 0x807f_ff00_0180_7fff;
    let src = 0x7f80_ff00_00ff_7f01;
    check(Pcmpeqb, dst, src, 0x0000_ffff_0000_ff00);
    check(Pcmpgtb, dst, src, 0x00ff_0000_ff00_0000);

    let dst = 0x8000_7fff_ffff_0001;
    let src = 0x7fff_8000_ffff_0000;
    check(Pcmpeqw, dst, src, 0x0000_0000_ffff_0000);
    check(Pcmpgtw, dst, src, 0x0000_ffff_0000_ffff);

    let dst = 0x8000_0000_7fff_ffff;
    let src = 0x7fff_ffff_8000_0000;
    check(Pcmpgtd, dst, src, 0x0000_0000_ffff_ffff);
    check(Pcmpeqd, dst, src, 0);
    check(Pcmpeqd, dst, 0x8000_0000_0000_0000, 0xffff_ffff_0000_0000);
    check(Pcmpgtd, dst, dst, 0);
}

#[test]
fn logical_operations_include_and_not_operand_order() {
    let dst = 0xf0f0_55aa_8001_ffff;
    let src = 0x0ff0_aa55_0001_0f0f;
    for (op, expected) in [
        (Pand, 0x00f0_0000_0001_0f0f),
        (Pandn, 0x0f00_aa55_0000_0000),
        (Por, 0xfff0_ffff_8001_ffff),
        (Pxor, 0xff00_ffff_8000_f0f0),
    ] {
        check(op, dst, src, expected);
    }
}

#[test]
fn packs_clamp_signed_input_and_place_destination_in_low_half() {
    let dst = 0xff7f_ff80_007f_0080;
    let src = 0xffff_0100_0000_00ff;
    check(Packsswb, dst, src, 0xff7f_007f_8080_7f7f);
    check(Packuswb, dst, src, 0x00ff_00ff_0000_7f80);
    check(
        Packssdw,
        0xffff_7fff_0000_8000,
        0xffff_8000_0000_7fff,
        0x8000_7fff_8000_7fff,
    );
    check(
        Packssdw,
        0x8000_0000_ffff_ffff,
        0x7fff_ffff_0000_0000,
        0x7fff_0000_8000_ffff,
    );
}

#[test]
fn unpacks_interleave_the_selected_halves() {
    let dst = 0x0807_0605_0403_0201;
    let src = 0x1817_1615_1413_1211;
    for (op, expected) in [
        (Punpcklbw, 0x1404_1303_1202_1101),
        (Punpcklwd, 0x1413_0403_1211_0201),
        (Punpckldq, 0x1413_1211_0403_0201),
        (Punpckhbw, 0x1808_1707_1606_1505),
        (Punpckhwd, 0x1817_0807_1615_0605),
        (Punpckhdq, 0x1817_1615_0807_0605),
    ] {
        check(op, dst, src, expected);
    }
}

#[test]
fn shifts_use_full_count_and_handle_lane_width_boundary() {
    let dst = 0x8001_7fff_ffff_0001;
    // For each operation: width, count-one result, width-minus-one result,
    // and result for any count at least the width.
    for (op, width, one, last, saturated) in [
        (Psllw, 16, 0x0002_fffe_fffe_0002, 0x8000_8000_8000_8000, 0),
        (Psrlw, 16, 0x4000_3fff_7fff_0000, 0x0001_0000_0001_0000, 0),
        (
            Psraw,
            16,
            0xc000_3fff_ffff_0000,
            0xffff_0000_ffff_0000,
            0xffff_0000_ffff_0000,
        ),
        (Pslld, 32, 0x0002_fffe_fffe_0002, 0x8000_0000_8000_0000, 0),
        (Psrld, 32, 0x4000_bfff_7fff_8000, 0x0000_0001_0000_0001, 0),
        (Psrad, 32, 0xc000_bfff_ffff_8000, u64::MAX, u64::MAX),
        (Psllq, 64, 0x0002_ffff_fffe_0002, 0x8000_0000_0000_0000, 0),
        (Psrlq, 64, 0x4000_bfff_ffff_8000, 1, 0),
    ] {
        check(op, dst, 0, dst);
        check(op, dst, 1, one);
        check(op, dst, width - 1, last);
        check(op, dst, width, saturated);
        check(op, dst, width + 1, saturated);
        check(op, dst, 0x100, saturated);
        check(op, dst, 0x0000_0001_0000_0001, saturated);
        check(op, dst, 0x8000_0000_0000_0000, saturated);
        check(op, dst, u64::MAX, saturated);
    }
}

#[test]
fn baseline_classification_and_memory_operand_widths_are_exact() {
    // Intel Vol. 2 specifies mm/m32 for the three low-half unpack operations;
    // the other baseline packed operations that admit memory use mm/m64.
    let low = [Punpcklbw, Punpcklwd, Punpckldq];
    let full = [
        Paddb, Paddw, Paddd, Psubb, Psubw, Psubd, Paddsb, Paddsw, Paddusb, Paddusw, Psubsb, Psubsw,
        Psubusb, Psubusw, Pmullw, Pmulhw, Pmaddwd, Pcmpeqb, Pcmpeqw, Pcmpeqd, Pcmpgtb, Pcmpgtw,
        Pcmpgtd, Pand, Pandn, Por, Pxor, Packsswb, Packuswb, Packssdw, Punpckhbw, Punpckhwd,
        Punpckhdq, Psllw, Pslld, Psllq, Psrlw, Psrld, Psrlq, Psraw, Psrad,
    ];
    assert_eq!(low.len() + full.len(), 44);
    for &op in Op::ALL {
        let expected = if low.contains(&op) {
            Some(4)
        } else if full.contains(&op) {
            Some(8)
        } else {
            None
        };
        assert_eq!(
            MmxPackedOp::from_op(op).map(|packed| packed.memory_bytes()),
            expected,
            "{op:?}"
        );
    }
}

fn populated_state() -> ExtendedState {
    let mut state = ExtendedState::default();
    state.x87.status = 0x5a00; // TOP=3, C3 and C1 set.
    state.x87.tag = 0x8e9c;
    state.st[2] = [1, 2, 3, 4, 5, 6, 7, 8, 0x12, 0x34];
    state.st[7] = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x56, 0x78];
    state.st[5] = [0x99; 10];
    state.xmm[2] = 0x1234;
    state.ymm_high[7] = 0x5678;
    state.fip = 0x8080;
    state
}

#[test]
fn register_operation_updates_physical_alias_and_no_unrelated_state() {
    let mut state = populated_state();
    let mut expected = state.clone();
    expected.st[2] = [1, 0x11, 2, 0x12, 3, 0x13, 4, 0x14, 0xff, 0xff];
    expected.x87.status = 0x4200;
    expected.x87.tag = 0;
    MmxPackedOp::from_op(Punpcklbw)
        .unwrap()
        .apply_register(&mut state, 2, 7)
        .unwrap();
    assert_eq!(state, expected);

    // Reading and writing the same register must use the original payload.
    expected.st[7] = [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];
    MmxPackedOp::from_op(Pxor)
        .unwrap()
        .apply_register(&mut state, 7, 7)
        .unwrap();
    assert_eq!(state, expected);
}

#[test]
fn value_operation_updates_only_physical_destination_and_mmx_environment() {
    let mut state = populated_state();
    let mut expected = state.clone();
    expected.st[7] = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0xff, 0xff];
    expected.x87.status = 0x4200;
    expected.x87.tag = 0;
    MmxPackedOp::from_op(Psllq)
        .unwrap()
        .apply_value(&mut state, 7, 0)
        .unwrap();
    assert_eq!(state, expected);
}

#[test]
fn invalid_indexes_leave_full_extended_state_unchanged() {
    let op = MmxPackedOp::from_op(Paddb).unwrap();
    let mut state = populated_state();
    let original = state.clone();
    for (dst, src) in [(8, 2), (2, 8), (8, 8), (usize::MAX, 7), (7, usize::MAX)] {
        assert_eq!(
            op.apply_register(&mut state, dst, src),
            Err(XstateError::InvalidRegister)
        );
        assert_eq!(state, original);
    }
    for dst in [8, usize::MAX] {
        assert_eq!(
            op.apply_value(&mut state, dst, u64::MAX),
            Err(XstateError::InvalidRegister)
        );
        assert_eq!(state, original);
    }
}
