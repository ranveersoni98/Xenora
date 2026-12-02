// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent, spec-derived binary80 comparison vectors. Expectations are
//! based on AMD64 APM Vol. 1 (24592 rev. 3.24), §§6.3.3, 6.8.3–6.8.4,
//! and Vol. 5 (26569 rev. 3.13), FCOM, FUCOM, FCOMI, FUCOMI and FTST.
//! Numerical ordering and comparison flag bits also agree with Intel SDM
//! Vol. 1 §§4.9.2, 8.2.2 and Vol. 2A's comparison instruction tables.
//! The exception expectations follow the AMD model; these are CPU-only
//! known answers without Xbox or native x86 hardware measurements.

use xenora_loader::x86_float::x87_compare::{CompareKind, Relation, compare};

const MASKED: u16 = 0x037f;
const IE: u16 = 0x0001;
const DE: u16 = 0x0002;

const POS_ZERO: (u16, u64) = (0x0000, 0x0000_0000_0000_0000);
const NEG_ZERO: (u16, u64) = (0x8000, 0x0000_0000_0000_0000);
const ONE: (u16, u64) = (0x3fff, 0x8000_0000_0000_0000);
const NEXT_AFTER_ONE: (u16, u64) = (0x3fff, 0x8000_0000_0000_0001);
const NEG_ONE: (u16, u64) = (0xbfff, 0x8000_0000_0000_0000);
const NEG_NEXT_AFTER_ONE: (u16, u64) = (0xbfff, 0x8000_0000_0000_0001);
const TWO: (u16, u64) = (0x4000, 0x8000_0000_0000_0000);
const NEG_TWO: (u16, u64) = (0xc000, 0x8000_0000_0000_0000);
const MIN_NORMAL: (u16, u64) = (0x0001, 0x8000_0000_0000_0000);
const MIN_PSEUDO: (u16, u64) = (0x0000, 0x8000_0000_0000_0000);
const PSEUDO: (u16, u64) = (0x0000, 0x8000_0000_0000_0001);
const NORMAL_ALIAS: (u16, u64) = (0x0001, 0x8000_0000_0000_0001);
const NEG_PSEUDO: (u16, u64) = (0x8000, 0xffff_ffff_ffff_ffff);
const NEG_NORMAL_ALIAS: (u16, u64) = (0x8001, 0xffff_ffff_ffff_ffff);
const MIN_SUBNORMAL: (u16, u64) = (0x0000, 0x0000_0000_0000_0001);
const MAX_SUBNORMAL: (u16, u64) = (0x0000, 0x7fff_ffff_ffff_ffff);
const NEG_MIN_SUBNORMAL: (u16, u64) = (0x8000, 0x0000_0000_0000_0001);
const NEG_MAX_SUBNORMAL: (u16, u64) = (0x8000, 0x7fff_ffff_ffff_ffff);
const MAX_FINITE: (u16, u64) = (0x7ffe, 0xffff_ffff_ffff_ffff);
const NEG_MAX_FINITE: (u16, u64) = (0xfffe, 0xffff_ffff_ffff_ffff);
const POS_INF: (u16, u64) = (0x7fff, 0x8000_0000_0000_0000);
const NEG_INF: (u16, u64) = (0xffff, 0x8000_0000_0000_0000);
const QNAN: (u16, u64) = (0x7fff, 0xc000_0000_0000_0017);
const NEG_QNAN: (u16, u64) = (0xffff, 0xc000_0000_0000_0000);
const SNAN: (u16, u64) = (0x7fff, 0x8000_0000_0000_0001);
const NEG_SNAN: (u16, u64) = (0xffff, 0xbfff_ffff_ffff_ffff);
const UNNORMAL: (u16, u64) = (0x3fff, 0x4000_0000_0000_0000);
const PSEUDO_ZERO: (u16, u64) = (0x0001, 0x0000_0000_0000_0000);
const PSEUDO_INF: (u16, u64) = (0x7fff, 0x0000_0000_0000_0000);
const PSEUDO_NAN: (u16, u64) = (0xffff, 0x4000_0000_0000_0017);

// Only encode the literal words into the documented little-endian layout.
fn bytes((sign_exp, significand): (u16, u64)) -> [u8; 10] {
    let mut raw = [0; 10];
    raw[..8].copy_from_slice(&significand.to_le_bytes());
    raw[8..].copy_from_slice(&sign_exp.to_le_bytes());
    raw
}

fn check(
    kind: CompareKind,
    left: (u16, u64),
    right: (u16, u64),
    control: u16,
    relation: Option<Relation>,
    raised: u16,
) {
    let actual = compare(kind, bytes(left), bytes(right), control);
    assert_eq!(
        actual.relation, relation,
        "left={left:x?}, right={right:x?}, control={control:04x}"
    );
    assert_eq!(
        actual.raised, raised,
        "left={left:x?}, right={right:x?}, control={control:04x}"
    );
}

#[test]
fn finite_zero_and_infinity_ordering_is_exact() {
    use Relation::{Equal, Greater, Less};

    for (left, right, expected) in [
        (POS_ZERO, NEG_ZERO, Equal),
        (NEG_ZERO, POS_ZERO, Equal),
        (ONE, ONE, Equal),
        (NEG_ONE, NEG_ONE, Equal),
        (ONE, NEG_ONE, Greater),
        (NEG_ONE, POS_ZERO, Less),
        (NEG_ZERO, ONE, Less),
        (ONE, NEXT_AFTER_ONE, Less),
        (NEXT_AFTER_ONE, ONE, Greater),
        (NEG_ONE, NEG_NEXT_AFTER_ONE, Greater),
        (NEG_NEXT_AFTER_ONE, NEG_ONE, Less),
        (NEXT_AFTER_ONE, TWO, Less),
        (NEG_TWO, NEG_NEXT_AFTER_ONE, Less),
        (MIN_NORMAL, POS_ZERO, Greater),
        (MAX_FINITE, ONE, Greater),
        (NEG_MAX_FINITE, NEG_ONE, Less),
        (POS_INF, POS_INF, Equal),
        (NEG_INF, NEG_INF, Equal),
        (POS_INF, NEG_INF, Greater),
        (NEG_INF, POS_INF, Less),
        (POS_INF, MAX_FINITE, Greater),
        (NEG_INF, NEG_MAX_FINITE, Less),
    ] {
        // Precision and rounding controls must not narrow or round operands.
        for control in [0x007f, 0x067f, 0x0a7f, 0x0f7f, MASKED] {
            check(
                CompareKind::Ordered,
                left,
                right,
                control,
                Some(expected),
                0,
            );
            check(CompareKind::Quiet, left, right, control, Some(expected), 0);
        }
    }
}

#[test]
fn denormals_and_pseudo_denormals_keep_their_numerical_value() {
    use Relation::{Equal, Greater, Less};

    // Pseudo-denormals have the same effective exponent as the minimum normal
    // exponent and still signal DE when presented as raw binary80 operands.
    for (left, right, expected) in [
        (MIN_SUBNORMAL, POS_ZERO, Greater),
        (NEG_MIN_SUBNORMAL, NEG_ZERO, Less),
        (MIN_SUBNORMAL, NEG_MIN_SUBNORMAL, Greater),
        (MIN_SUBNORMAL, MIN_SUBNORMAL, Equal),
        (MIN_SUBNORMAL, MAX_SUBNORMAL, Less),
        (NEG_MAX_SUBNORMAL, NEG_MIN_SUBNORMAL, Less),
        (MAX_SUBNORMAL, MIN_NORMAL, Less),
        (MIN_NORMAL, MAX_SUBNORMAL, Greater),
        (MAX_SUBNORMAL, MIN_PSEUDO, Less),
        (MIN_PSEUDO, MIN_NORMAL, Equal),
        (PSEUDO, NORMAL_ALIAS, Equal),
        (NORMAL_ALIAS, PSEUDO, Equal),
        (NEG_PSEUDO, NEG_NORMAL_ALIAS, Equal),
        (PSEUDO, MIN_NORMAL, Greater),
        (NEG_PSEUDO, NEG_MAX_SUBNORMAL, Less),
        (MIN_SUBNORMAL, POS_INF, Less),
    ] {
        check(
            CompareKind::Ordered,
            left,
            right,
            MASKED,
            Some(expected),
            DE,
        );
        check(CompareKind::Quiet, left, right, MASKED, Some(expected), DE);

        // Unmasking DE suppresses the comparison result while reporting DE.
        check(CompareKind::Ordered, left, right, MASKED & !DE, None, DE);
        check(CompareKind::Quiet, left, right, MASKED & !DE, None, DE);
    }
}

#[test]
fn nan_signaling_unsupported_encodings_and_exception_priority() {
    use Relation::Unordered;

    for (left, right) in [
        (QNAN, ONE),
        (ONE, NEG_QNAN),
        (QNAN, NEG_QNAN),
        (MIN_SUBNORMAL, QNAN),
        (NEG_QNAN, PSEUDO),
    ] {
        check(
            CompareKind::Ordered,
            left,
            right,
            MASKED,
            Some(Unordered),
            IE,
        );
        check(CompareKind::Ordered, left, right, MASKED & !IE, None, IE);
        // A masked or unmasked denormal exception is lower priority than NaN
        // handling. Quiet comparisons therefore return unordered without DE.
        check(
            CompareKind::Quiet,
            left,
            right,
            MASKED & !(IE | DE),
            Some(Unordered),
            0,
        );
        check(
            CompareKind::Ordered,
            left,
            right,
            MASKED & !DE,
            Some(Unordered),
            IE,
        );
    }

    for (left, right) in [
        (SNAN, ONE),
        (ONE, NEG_SNAN),
        (QNAN, SNAN),
        (NEG_SNAN, NEG_QNAN),
        (SNAN, MIN_SUBNORMAL),
        (PSEUDO, NEG_SNAN),
        (UNNORMAL, ONE),
        (PSEUDO_ZERO, POS_ZERO),
        (PSEUDO_INF, POS_INF),
        (NEG_INF, PSEUDO_NAN),
        (QNAN, UNNORMAL),
        (PSEUDO_NAN, NEG_SNAN),
        (MIN_SUBNORMAL, UNNORMAL),
        (PSEUDO_INF, PSEUDO),
    ] {
        check(
            CompareKind::Ordered,
            left,
            right,
            MASKED,
            Some(Unordered),
            IE,
        );
        check(CompareKind::Quiet, left, right, MASKED, Some(Unordered), IE);
        check(CompareKind::Ordered, left, right, MASKED & !IE, None, IE);
        check(CompareKind::Quiet, left, right, MASKED & !IE, None, IE);
        check(
            CompareKind::Ordered,
            left,
            right,
            MASKED & !DE,
            Some(Unordered),
            IE,
        );
        check(
            CompareKind::Quiet,
            left,
            right,
            MASKED & !DE,
            Some(Unordered),
            IE,
        );
    }
}

#[test]
fn condition_and_integer_flag_encodings() {
    for (relation, status, rflags) in [
        (Relation::Greater, 0x0000, 0x0000),
        (Relation::Less, 0x0100, 0x0001),
        (Relation::Equal, 0x4000, 0x0040),
        (Relation::Unordered, 0x4500, 0x0045),
    ] {
        assert_eq!(relation.status_bits(), status);
        assert_eq!(relation.rflags_bits(), rflags);
    }
}
