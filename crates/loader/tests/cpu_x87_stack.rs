// SPDX-License-Identifier: GPL-3.0-or-later

//! Spec-derived known-answer tests, independent of the stack implementation.
//! Intel SDM Vol. 1 (December 2024), Tables 4-3 and 4-7, §§8.1, 8.5, 8.6:
//! https://cdrdv2-public.intel.com/843827/253665-sdm-vol-1-dec-24.pdf
//! Intel SDM Vol. 2, FLD, FILD, FST/FSTP and FCLEX/FNCLEX:
//! https://cdrdv2-public.intel.com/782156/325383-sdm-vol-2abcd.pdf
//! All expectations are model semantics, without a hardware comparison.

use xenora_loader::cpu::x87_stack::X87StackError;
use xenora_loader::cpu::xstate::ExtendedState;

const IE: u16 = 1;
const DE: u16 = 2;
const SF: u16 = 0x0040;
const ES: u16 = 0x0080;
const C1: u16 = 0x0200;
const B: u16 = 0x8000;
const TOP_MASK: u16 = 0x3800;
const EXCEPTIONS: u16 = 0x80ff;

// The expected significand and sign/exponent words are literal known answers.
// This helper only places those words into the documented little-endian format.
fn extended(sign_exp: u16, significand: u64) -> [u8; 10] {
    let mut bytes = [0; 10];
    bytes[..8].copy_from_slice(&significand.to_le_bytes());
    bytes[8..].copy_from_slice(&sign_exp.to_le_bytes());
    bytes
}

fn top(state: &ExtendedState) -> u16 {
    (state.x87.status & TOP_MASK) >> 11
}

fn physical_tag(state: &ExtendedState, physical: usize) -> u16 {
    (state.x87.tag >> (physical * 2)) & 3
}

fn check_fresh_push(state: &mut ExtendedState, expected: [u8; 10], tag: u16, flags: u16) {
    assert_eq!(top(state), 7);
    assert_eq!(state.x87.status & EXCEPTIONS, flags);
    assert_eq!(state.x87.status & C1, 0);
    assert_eq!(state.x87.tag & 0x3fff, 0x3fff);
    assert_eq!(physical_tag(state, 7), tag);
    assert_eq!(state.st[7], expected);
    assert_eq!(state.st_payload(0), Some(expected));
    assert_eq!(state.st_payload(1), None);
    assert_eq!(state.fstp80().unwrap(), expected);
    assert_eq!(state.x87.status & EXCEPTIONS, flags);
    assert_eq!(top(state), 0);
    assert_eq!(state.x87.tag, 0xffff);
    assert_eq!(state.st_payload(0), None);
}

#[test]
fn fld32_known_encodings() {
    for (source, exponent, significand, tag, flags) in [
        (0x0000_0000, 0x0000, 0x0000_0000_0000_0000, 1, 0),
        (0x8000_0000, 0x8000, 0x0000_0000_0000_0000, 1, 0),
        (0x3f80_0001, 0x3fff, 0x8000_0100_0000_0000, 0, 0),
        (0xc020_0000, 0xc000, 0xa000_0000_0000_0000, 0, 0),
        (0x7f7f_ffff, 0x407e, 0xffff_ff00_0000_0000, 0, 0),
        (0x0080_0000, 0x3f81, 0x8000_0000_0000_0000, 0, 0),
        (0x0000_0001, 0x3f6a, 0x8000_0000_0000_0000, 0, DE),
        (0x807f_ffff, 0xbf80, 0xffff_fe00_0000_0000, 0, DE),
        (0x7f80_0000, 0x7fff, 0x8000_0000_0000_0000, 2, 0),
        (0xff80_0000, 0xffff, 0x8000_0000_0000_0000, 2, 0),
        (0x7fc0_0001, 0x7fff, 0xc000_0100_0000_0000, 2, 0),
        (0xff80_0001, 0xffff, 0xc000_0100_0000_0000, 2, IE),
    ] {
        let mut state = ExtendedState::default();
        state.fld32(source).unwrap();
        check_fresh_push(&mut state, extended(exponent, significand), tag, flags);
    }
}

#[test]
fn fld64_known_encodings() {
    for (source, exponent, significand, tag, flags) in [
        (0x0000_0000_0000_0000, 0x0000, 0x0000_0000_0000_0000, 1, 0),
        (0x8000_0000_0000_0000, 0x8000, 0x0000_0000_0000_0000, 1, 0),
        (0x3ff0_0000_0000_0001, 0x3fff, 0x8000_0000_0000_0800, 0, 0),
        (0xc004_0000_0000_0000, 0xc000, 0xa000_0000_0000_0000, 0, 0),
        (0x7fef_ffff_ffff_ffff, 0x43fe, 0xffff_ffff_ffff_f800, 0, 0),
        (0x0010_0000_0000_0000, 0x3c01, 0x8000_0000_0000_0000, 0, 0),
        (0x0000_0000_0000_0001, 0x3bcd, 0x8000_0000_0000_0000, 0, DE),
        (0x800f_ffff_ffff_ffff, 0xbc00, 0xffff_ffff_ffff_f000, 0, DE),
        (0x7ff0_0000_0000_0000, 0x7fff, 0x8000_0000_0000_0000, 2, 0),
        (0xfff0_0000_0000_0000, 0xffff, 0x8000_0000_0000_0000, 2, 0),
        (0x7ff8_0000_0000_0001, 0x7fff, 0xc000_0000_0000_0800, 2, 0),
        (0xfff0_0000_0000_0001, 0xffff, 0xc000_0000_0000_0800, 2, IE),
    ] {
        let mut state = ExtendedState::default();
        state.fld64(source).unwrap();
        check_fresh_push(&mut state, extended(exponent, significand), tag, flags);
    }
}

#[test]
fn fild_is_exact_even_with_single_precision_control() {
    for (source, exponent, significand, tag) in [
        (0, 0x0000, 0x0000_0000_0000_0000, 1),
        (1, 0x3fff, 0x8000_0000_0000_0000, 0),
        (-1, 0xbfff, 0x8000_0000_0000_0000, 0),
        (9_007_199_254_740_993, 0x4034, 0x8000_0000_0000_0400, 0),
        (-9_007_199_254_740_993, 0xc034, 0x8000_0000_0000_0400, 0),
        (i64::MAX, 0x403d, 0xffff_ffff_ffff_fffe, 0),
        (i64::MIN, 0xc03e, 0x8000_0000_0000_0000, 0),
    ] {
        let mut state = ExtendedState::default();
        state.x87.control &= !0x0300; // PC=00, precision control does not govern FILD.
        state.fild(source).unwrap();
        check_fresh_push(&mut state, extended(exponent, significand), tag, 0);
    }
}

#[test]
fn physical_tags_while_top_wraps_and_pops() {
    let mut state = ExtendedState::default();
    for (source, tag_word) in [
        (0x0000_0000, 0x7fff),
        (0x7f80_0000, 0x6fff),
        (0x3f80_0000, 0x63ff),
        (0x8000_0000, 0x61ff),
        (0x7fc0_0000, 0x61bf),
        (0xbf80_0000, 0x618f),
        (0x3f80_0000, 0x6183),
        (0x7f80_0000, 0x6182),
    ] {
        state.fld32(source).unwrap();
        assert_eq!(state.x87.tag, tag_word);
    }
    assert_eq!(top(&state), 0);
    assert_eq!(
        state.st_payload(3),
        Some(extended(0x7fff, 0xc000_0000_0000_0000))
    );
    assert_eq!(state.st_payload(7), Some(extended(0, 0)));
    for (logical, expected) in [
        extended(0x7fff, 0x8000_0000_0000_0000),
        extended(0x3fff, 0x8000_0000_0000_0000),
        extended(0xbfff, 0x8000_0000_0000_0000),
        extended(0x7fff, 0xc000_0000_0000_0000),
        extended(0x8000, 0),
        extended(0x3fff, 0x8000_0000_0000_0000),
        extended(0x7fff, 0x8000_0000_0000_0000),
        extended(0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(state.st[logical], expected);
        assert_eq!(state.st_payload(0), Some(expected));
        assert_eq!(state.fstp80().unwrap(), expected);
        assert_eq!(physical_tag(&state, logical), 3);
        assert_eq!(top(&state) as usize, (logical + 1) % 8);
    }
    assert_eq!(state.x87.tag, 0xffff);
}

fn full_stack() -> ExtendedState {
    let mut state = ExtendedState::default();
    for value in 1..=8 {
        state.fild(value).unwrap();
    }
    assert_eq!(top(&state), 0);
    assert_eq!(state.x87.tag, 0);
    state
}

fn indefinite() -> [u8; 10] {
    extended(0xffff, 0xc000_0000_0000_0000)
}

#[test]
fn masked_stack_overflow_replaces_only_next_physical_register() {
    let mut state = full_stack();
    let before = state.st;
    // Stack overflow takes priority over the denormal-operand exception.
    state.fld32(1).unwrap();
    assert_eq!(top(&state), 7);
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF);
    assert_eq!(state.x87.status & C1, C1);
    assert_eq!(state.x87.tag, 0x8000);
    assert_eq!(state.st[..7], before[..7]);
    assert_eq!(state.st[7], indefinite());
    assert_eq!(state.fstp80().unwrap(), indefinite());
    assert_eq!(top(&state), 0);
    assert_eq!(state.x87.tag, 0xc000);
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF);
}

#[test]
fn unmasked_stack_overflow_leaves_stack_unchanged_and_blocks_waiting_operations() {
    let mut state = full_stack();
    state.x87.control &= !IE;
    let before = state.st;
    assert!(matches!(
        state.fild(-1),
        Err(X87StackError::UnmaskedException(IE))
    ));
    assert_eq!(top(&state), 0);
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF | ES | B);
    assert_eq!(state.x87.status & C1, C1);
    assert_eq!(state.x87.tag, 0);
    assert_eq!(state.st, before);
    let status = state.x87.status;
    assert!(matches!(
        state.fld32(0),
        Err(X87StackError::PendingException)
    ));
    assert!(matches!(
        state.fld64(0),
        Err(X87StackError::PendingException)
    ));
    assert!(matches!(
        state.fild(0),
        Err(X87StackError::PendingException)
    ));
    assert!(matches!(
        state.fstp80(),
        Err(X87StackError::PendingException)
    ));
    assert_eq!(state.x87.tag, 0);
    assert_eq!(state.st, before);
    assert_eq!(state.x87.status, status);
    let control = state.x87.control;
    state.fnclex();
    assert_eq!(state.x87.status & EXCEPTIONS, 0);
    assert_eq!(state.x87.control, control);
    assert_eq!(state.x87.tag, 0);
    assert_eq!(state.st, before);
    assert_eq!(top(&state), 0);
    assert_eq!(
        state.fstp80().unwrap(),
        extended(0x4002, 0x8000_0000_0000_0000)
    );
}

#[test]
fn masked_stack_underflow_stores_indefinite_and_advances_top() {
    let mut state = ExtendedState::default();
    // The register has a stale normal payload, but its physical tag is empty.
    state.st[7] = extended(0x3fff, 0x8000_0000_0000_0000);
    state.x87.status |= C1 | TOP_MASK;
    assert_eq!(state.fstp80().unwrap(), indefinite());
    assert_eq!(top(&state), 0);
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF);
    assert_eq!(state.x87.status & C1, 0);
    assert_eq!(state.x87.tag, 0xffff);
}

#[test]
fn unmasked_stack_underflow_does_not_pop_or_return_a_payload() {
    let mut state = ExtendedState::default();
    state.x87.control &= !IE;
    state.x87.status |= C1 | TOP_MASK;
    let before = state.st;
    assert!(matches!(
        state.fstp80(),
        Err(X87StackError::UnmaskedException(IE))
    ));
    assert_eq!(top(&state), 7);
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF | ES | B);
    assert_eq!(state.x87.status & C1, 0);
    assert_eq!(state.x87.tag, 0xffff);
    assert_eq!(state.st, before);
}

#[test]
fn unmasked_signaling_nan_does_not_push() {
    for is_double in [false, true] {
        let mut state = ExtendedState::default();
        state.fild(5).unwrap();
        state.x87.control &= !IE;
        let before = state.st;
        let tag = state.x87.tag;
        let result = if is_double {
            state.fld64(0xfff0_0000_0000_0001)
        } else {
            state.fld32(0xff80_0001)
        };
        assert!(matches!(result, Err(X87StackError::UnmaskedException(IE))));
        assert_eq!(top(&state), 7);
        assert_eq!(state.x87.status & EXCEPTIONS, IE | ES | B);
        assert_eq!(state.x87.tag, tag);
        assert_eq!(state.st, before);
        assert!(matches!(
            state.fstp80(),
            Err(X87StackError::PendingException)
        ));
    }
}

#[test]
fn unmasked_denormal_still_pushes_then_blocks_waiting_operations() {
    // Intel SDM Vol. 2A FLD documents a completed push even with DM=0.
    // The model reports Err(UnmaskedException(DE)) immediately, while the
    // guest exception delivery belongs to the later waiting instruction.
    for is_double in [false, true] {
        let mut state = ExtendedState::default();
        state.x87.control &= !DE;
        let expected = if is_double {
            extended(0x3bcd, 0x8000_0000_0000_0000)
        } else {
            extended(0x3f6a, 0x8000_0000_0000_0000)
        };
        let result = if is_double {
            state.fld64(1)
        } else {
            state.fld32(1)
        };
        assert!(matches!(result, Err(X87StackError::UnmaskedException(DE))));
        assert_eq!(top(&state), 7);
        assert_eq!(state.x87.status & EXCEPTIONS, DE | ES | B);
        assert_eq!(state.x87.status & C1, 0);
        assert_eq!(state.x87.tag, 0x3fff);
        assert_eq!(state.st[7], expected);
        assert_eq!(state.st_payload(0), Some(expected));
        assert!(matches!(
            state.fstp80(),
            Err(X87StackError::PendingException)
        ));
        assert_eq!(state.st_payload(0), Some(expected));
        state.fnclex();
        assert_eq!(state.x87.status & EXCEPTIONS, 0);
        assert_eq!(top(&state), 7);
        assert_eq!(state.fstp80().unwrap(), expected);
    }
}

#[test]
fn fnclex_clears_all_exception_flags_without_resetting_top_or_control() {
    let mut state = ExtendedState::default();
    state.fild(3).unwrap();
    state.x87.status |= EXCEPTIONS | C1;
    state.x87.control &= !IE;
    let control = state.x87.control;
    let registers = state.st;
    let tag = state.x87.tag;
    state.fnclex();
    assert_eq!(state.x87.status & EXCEPTIONS, 0);
    assert_eq!(top(&state), 7);
    assert_eq!(state.st, registers);
    assert_eq!(state.x87.tag, tag);
    assert_eq!(state.x87.control, control);
    // All four condition codes are architecturally undefined after FNCLEX.
    assert_eq!(
        state.fstp80().unwrap(),
        extended(0x4000, 0xc000_0000_0000_0000)
    );
}

#[test]
fn fstp80_preserves_raw_restored_signaling_nan_under_intel_model_policy() {
    // An x87 state restore can contain an SNaN not produced by a narrower
    // load. Intel SDM Vol. 2 FST/FSTP excludes m80fp from the SNaN invalid
    // exception. AMD hardware agreement on this case has not been established.
    let mut state = ExtendedState::default();
    let raw = extended(0xffff, 0x8000_0000_0000_0011);
    state.st[7] = raw;
    state.x87.tag = 0xbfff;
    state.x87.status = 0x3800;
    state.x87.control &= !IE;
    assert_eq!(state.st_payload(0), Some(raw));
    assert_eq!(state.fstp80().unwrap(), raw);
    assert_eq!(state.x87.status & EXCEPTIONS, 0);
    assert_eq!(state.x87.tag, 0xffff);
    assert_eq!(top(&state), 0);
}

#[test]
fn pending_exception_detects_sticky_flags_unmasked_by_the_control_word() {
    let mut state = ExtendedState::default();
    state.fld32(1).unwrap();
    assert_eq!(state.x87.status & EXCEPTIONS, DE);
    // Intel FLDCW specifies that unmasking a sticky exception causes the
    // next waiting instruction to observe it. The isolated model exposes
    // the control word directly and detects this condition on entry.
    state.x87.control &= !DE;
    let pending = state.clone();
    assert_eq!(state.fild(1), Err(X87StackError::PendingException));
    assert_eq!(state, pending);
    state.fnclex();
    assert_eq!(state.x87.status & EXCEPTIONS, 0);
    state.fild(1).unwrap();
    assert_eq!(state.st_payload(8), None);
}

#[test]
fn stack_fault_flag_remains_sticky_across_a_non_stack_invalid_operation() {
    let mut state = ExtendedState::default();
    assert_eq!(state.fstp80().unwrap(), indefinite());
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF);
    state.fld32(0x7f80_0001).unwrap();
    assert_eq!(state.x87.status & EXCEPTIONS, IE | SF);
    assert_eq!(state.x87.status & C1, 0);
    assert_eq!(
        state.st_payload(0),
        Some(extended(0x7fff, 0xc000_0100_0000_0000))
    );
}
