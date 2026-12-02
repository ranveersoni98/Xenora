// SPDX-License-Identifier: GPL-3.0-or-later

//! Spec-derived register stack expectations without execution on x86 or Xbox.
//! Intel SDM Vol. 1 §§8.1.3, 8.1.7, 8.5.1.1 and Vol. 2 instruction entries
//! for FLD, FST(P), FXCH, FFREE, FDECSTP, FINCSTP, FCHS, and FABS:
//! https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! AMD64 APM Vol. 1, §6.2.4 and Table 6-21 (masked FXCH):
//! https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content

use xenora_loader::cpu::x87_stack::{X87Register, X87StackError};
use xenora_loader::cpu::xstate::ExtendedState;

const IE: u16 = 0x0001;
const SF: u16 = 0x0040;
const ES: u16 = 0x0080;
const C1: u16 = 0x0200;
const C0_C2_C3: u16 = 0x4500;
const TOP_MASK: u16 = 0x3800;
const B: u16 = 0x8000;
const EXCEPTION_MASK: u16 = 0x80ff;
const INDEFINITE: [u8; 10] = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];

fn reg(i: usize) -> X87Register {
    X87Register::new(i).unwrap()
}

fn raw(sign_exp: u16, significand: u64) -> [u8; 10] {
    let mut bytes = [0; 10];
    bytes[..8].copy_from_slice(&significand.to_le_bytes());
    bytes[8..].copy_from_slice(&sign_exp.to_le_bytes());
    bytes
}

fn seeded(top: u16, tag_word: u16) -> ExtendedState {
    let mut state = ExtendedState::default();
    // Every physical slot has distinguishable bytes, including when empty.
    for (i, payload) in state.st.iter_mut().enumerate() {
        *payload = raw(0x3fff + i as u16, 0x8000_0000_0000_0010 + i as u64);
    }
    state.x87.status = (top << 11) | C1 | C0_C2_C3;
    state.x87.tag = tag_word;
    state
}

fn check_stack(
    state: &ExtendedState,
    expected_payloads: [[u8; 10]; 8],
    expected_tags: u16,
    expected_top: u16,
) {
    assert_eq!(state.st, expected_payloads);
    assert_eq!(state.x87.tag, expected_tags);
    assert_eq!((state.x87.status & TOP_MASK) >> 11, expected_top);
}

#[test]
fn register_index_representable_range() {
    for i in 0..8 {
        assert!(X87Register::new(i).is_some());
    }
    for i in [8, 9, 255, usize::MAX] {
        assert!(X87Register::new(i).is_none());
    }
}

#[test]
fn fld_resolves_source_before_wrapping_top_and_copies_raw_tag() {
    for (payload, source_tag) in [
        (raw(0x3fff, 0x8000_0000_0000_0001), 0),
        (raw(0x8000, 0), 1),
        (raw(0x7fff, 0x8000_0000_0000_0001), 2), // SNaN
        (raw(0, 1), 2),                          // true denormal
        (raw(0, 0x8000_0000_0000_0000), 2),      // pseudo-denormal
        (raw(0x3fff, 1), 2),                     // unsupported unnormal
    ] {
        for source in [0, 3] {
            // TOP=0, so the push writes physical R7 while the source is R0/R3.
            let base = !(3u16 << (source * 2));
            let mut state = seeded(0, base | (source_tag << (source * 2)));
            state.x87.control &= !3; // unmask IE/DE; these raw transfers do not raise them
            state.st[source] = payload;
            let mut expected = state.st;
            expected[7] = payload;
            state.fld_st(reg(source)).unwrap();
            check_stack(
                &state,
                expected,
                (base | (source_tag << (source * 2))) & 0x3fff | (source_tag << 14),
                7,
            );
            assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);
        }
    }
}

#[test]
fn fst_and_fstp_write_prepop_destination_and_handle_aliases() {
    for (payload, source_tag) in [
        (raw(0x8000, 0), 1),
        (raw(0x7fff, 0x8000_0000_0000_0001), 2),
        (raw(0, 1), 2),
        (raw(0x3fff, 1), 2),
        (raw(0xbfff, 0x8000_0000_0000_0001), 0),
    ] {
        for pop in [false, true] {
            // TOP=7. ST(2) is physical R1, initially occupied or empty.
            for initial_destination_tag in [0, 3] {
                let mut state = seeded(
                    7,
                    0x3ff3 | (source_tag << 14) | (initial_destination_tag << 2),
                );
                state.x87.control &= !3;
                state.st[7] = payload;
                let mut expected = state.st;
                expected[1] = payload;
                if pop {
                    state.fstp_st(reg(2)).unwrap();
                } else {
                    state.fst_st(reg(2)).unwrap();
                }
                let destination_tag = 0x3ff3 | (source_tag << 2);
                let expected_tags = if pop {
                    destination_tag | 0xc000
                } else {
                    destination_tag | (source_tag << 14)
                };
                check_stack(&state, expected, expected_tags, if pop { 0 } else { 7 });
                assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);
            }
        }
    }

    // ST(0) stores to itself. The pop variant only empties old R7.
    let mut state = seeded(7, 0x7fff);
    state.st[7] = raw(0x8000, 0);
    let before = state.st;
    state.fst_st(reg(0)).unwrap();
    check_stack(&state, before, 0x7fff, 7);
    state.fstp_st(reg(0)).unwrap();
    check_stack(&state, before, 0xffff, 0);
}

#[test]
fn fxch_exchanges_raw_payloads_and_distinct_tags_without_changing_top() {
    let mut state = seeded(6, 0x9fff);
    // At TOP=6, ST(1) is R7. R6 has zero tag and R7 has special tag.
    state.st[6] = raw(0x8000, 0);
    state.st[7] = raw(0x7fff, 0x8000_0000_0000_0123);
    state.x87.control &= !3;
    let mut expected = state.st;
    expected.swap(6, 7);
    state.fxch(reg(1)).unwrap();
    check_stack(&state, expected, 0x6fff, 6);
    assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);

    state.fxch(reg(0)).unwrap();
    check_stack(&state, expected, 0x6fff, 6);
}

#[test]
fn ffree_and_top_rotations_preserve_physical_bytes_and_unaffected_tags() {
    let mut state = seeded(0, 0x1204);
    let before = state.st;
    state.fdecstp().unwrap();
    check_stack(&state, before, 0x1204, 7);
    assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);

    // TOP=7, ST(3) is physical R2. Only its tag becomes empty.
    state.x87.status |= C1;
    state.ffree(reg(3)).unwrap();
    check_stack(&state, before, 0x1204 | 0x0030, 7);
    assert_eq!(state.x87.status & EXCEPTION_MASK, 0);

    // The model preserves unspecified condition flags for FFREE. Architectural
    // software cannot rely on this value.
    assert_eq!(state.x87.status & (C1 | C0_C2_C3), C1 | C0_C2_C3);

    // Freeing an already-empty register is also valid.
    state.ffree(reg(3)).unwrap();
    check_stack(&state, before, 0x1204 | 0x0030, 7);

    state.x87.status |= C1;
    state.fincstp().unwrap();
    check_stack(&state, before, 0x1204 | 0x0030, 0);
    assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);

    for expected_top in 1..=7 {
        state.fincstp().unwrap();
        check_stack(&state, before, 0x1204 | 0x0030, expected_top);
    }
    state.fincstp().unwrap();
    check_stack(&state, before, 0x1204 | 0x0030, 0);
}

#[test]
fn sign_instructions_touch_only_the_sign_bit_of_occupied_top() {
    for (payload, tag) in [
        (raw(0x8000, 0), 1),
        (raw(0x8000, 1), 2),
        (raw(0xffff, 0x8000_0000_0000_0000), 2),
        (raw(0xffff, 0x8000_0000_0000_0001), 2),
        (raw(0x7fff, 0xc000_0000_0000_0012), 2),
        (raw(0xbfff, 1), 2),
        (raw(0x4000, 0x8000_0000_0000_0001), 0),
    ] {
        let tags = 0xff3f | (tag << 6);
        let mut state = seeded(3, tags);
        state.st[3] = payload;
        state.x87.control &= !3;
        let mut expected = state.st;
        expected[3][9] ^= 0x80;
        state.fchs().unwrap();
        check_stack(&state, expected, tags, 3);
        assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);

        expected[3][9] &= 0x7f;
        state.fabs().unwrap();
        check_stack(&state, expected, tags, 3);
        assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), 0);
        state.fabs().unwrap();
        check_stack(&state, expected, tags, 3);
    }
}

#[test]
fn copies_preserve_restored_full_tags_as_modelled() {
    // Full legacy tags may intentionally disagree with the raw value after
    // restoration. This is the model's deterministic policy.
    // A processor may reconstruct the non-empty tag class at save time.
    let mut state = seeded(0, 0xfffd);
    let payload = raw(0x3fff, 0x8000_0000_0000_0000);
    state.st[0] = payload; // tag=1, payload is 1.0
    let mut expected = state.st;
    expected[7] = payload;
    state.fld_st(reg(0)).unwrap();
    check_stack(&state, expected, 0x7ffd, 7);

    expected[1] = payload;
    state.fst_st(reg(2)).unwrap();
    check_stack(&state, expected, 0x7ff5, 7);

    state.fchs().unwrap();
    expected[7][9] ^= 0x80;
    check_stack(&state, expected, 0x7ff5, 7);
}

#[test]
fn masked_fld_underflow_and_overflow_write_indefinite_to_push_slot() {
    for (tags, source, fault_c1) in [
        (0xffff, 3, 0),  // empty source, free destination
        (0x3ffc, 0, C1), // full source and full destination
        (0x3fff, 0, 0),  // empty source and full destination
    ] {
        let mut state = seeded(0, tags);
        let mut expected = state.st;
        expected[7] = INDEFINITE;
        state.fld_st(reg(source)).unwrap();
        check_stack(&state, expected, (tags & 0x3fff) | 0x8000, 7);
        assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF | fault_c1);
    }
}

#[test]
fn masked_fst_fault_writes_indefinite_and_fstp_pops_only_when_requested() {
    for pop in [false, true] {
        // R7 (top) is empty; R1 (ST2) is empty or already occupied.
        for tags in [0xffff, 0xfff3] {
            let mut state = seeded(7, tags);
            let mut expected = state.st;
            expected[1] = INDEFINITE;
            if pop {
                state.fstp_st(reg(2)).unwrap();
            } else {
                state.fst_st(reg(2)).unwrap();
            }
            check_stack(&state, expected, 0xfffb, if pop { 0 } else { 7 });
            assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF);
        }
    }

    let mut state = seeded(7, 0xffff);
    let mut expected = state.st;
    expected[7] = INDEFINITE;
    state.fstp_st(reg(0)).unwrap();
    check_stack(&state, expected, 0xffff, 0);
    assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF);
}

#[test]
fn masked_fxch_replaces_each_empty_input_before_exchanging() {
    // At TOP=7, ST(2) aliases R1. The empty tags can occur on either or both sides.
    for (tags, top_empty, other_empty, expected_tags) in [
        (0x7fff, false, true, 0xbff7),
        (0xfffb, true, false, 0xbffb),
        (0xffff, true, true, 0xbffb),
    ] {
        let mut state = seeded(7, tags);
        if !top_empty {
            state.st[7] = raw(0x8000, 0);
        }
        if !other_empty {
            state.st[1] = raw(0x7fff, 0x8000_0000_0000_0000);
        }
        let mut expected = state.st;
        expected[1] = if top_empty { INDEFINITE } else { state.st[7] };
        expected[7] = if other_empty { INDEFINITE } else { state.st[1] };
        state.fxch(reg(2)).unwrap();
        check_stack(&state, expected, expected_tags, 7);
        assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF);
    }

    let mut state = seeded(7, 0xffff);
    let mut expected = state.st;
    expected[7] = INDEFINITE;
    state.fxch(reg(0)).unwrap();
    check_stack(&state, expected, 0xbfff, 7);
    assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF);
}

#[test]
fn masked_sign_fault_delivers_negative_indefinite_without_sign_transform() {
    for absolute in [false, true] {
        let mut state = seeded(5, 0xffff);
        let mut expected = state.st;
        expected[5] = INDEFINITE;
        if absolute {
            state.fabs().unwrap();
        } else {
            state.fchs().unwrap();
        }
        check_stack(&state, expected, 0xfbff, 5);
        assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF);
    }
}

#[test]
fn unmasked_fault_preserves_payload_tags_and_top_and_blocks_every_waiting_operation() {
    type Operation = fn(&mut ExtendedState) -> Result<(), X87StackError>;
    let operations: [Operation; 7] = [
        |s| s.fld_st(reg(2)),
        |s| s.fst_st(reg(2)),
        |s| s.fstp_st(reg(2)),
        |s| s.fxch(reg(2)),
        |s| s.fxch(reg(0)),
        ExtendedState::fchs,
        ExtendedState::fabs,
    ];
    let waiting: [Operation; 9] = [
        |s| s.fld_st(reg(2)),
        |s| s.fst_st(reg(2)),
        |s| s.fstp_st(reg(2)),
        |s| s.fxch(reg(2)),
        |s| s.ffree(reg(2)),
        ExtendedState::fincstp,
        ExtendedState::fdecstp,
        ExtendedState::fchs,
        ExtendedState::fabs,
    ];
    for operation in operations {
        let mut state = seeded(7, 0xffff);
        state.x87.control &= !IE;
        let before = state.st;
        assert_eq!(
            operation(&mut state),
            Err(X87StackError::UnmaskedException(IE))
        );
        check_stack(&state, before, 0xffff, 7);
        assert_eq!(state.x87.status & (EXCEPTION_MASK | C1), IE | SF | ES | B);

        let frozen = state.clone();
        for waiting_operation in waiting {
            assert_eq!(
                waiting_operation(&mut state),
                Err(X87StackError::PendingException)
            );
            assert_eq!(state, frozen);
        }
    }

    let mut state = seeded(0, 0);
    state.x87.control &= !IE;
    let before = state.st;
    assert_eq!(
        state.fld_st(reg(0)),
        Err(X87StackError::UnmaskedException(IE))
    );
    check_stack(&state, before, 0, 0);
    assert_eq!(
        state.x87.status & (EXCEPTION_MASK | C1),
        IE | SF | ES | B | C1
    );
}
