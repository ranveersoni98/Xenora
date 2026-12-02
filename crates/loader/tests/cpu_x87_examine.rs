// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic known answers for the isolated FXAM classifier.
//! Intel SDM, Vol. 2, FXAM, Table 3-42:
//! https://cdrdv2-public.intel.com/774492/325383-sdm-vol-2abcd.pdf#page=564
//! Intel SDM, Vol. 1, §8.2.2 and Table 8-3 (noncanonical encodings):
//! https://cdrdv2-public.intel.com/789574/253665-sdm-vol-1.pdf#page=216
//! AMD64 APM, Vol. 5, publication 26569, FXAM:
//! https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/26569.pdf
//! No execution on an x86 host or Xbox hardware is used.

use xenora_loader::x86_float::x87_compare::{ExaminationClass, examine};

const J: u64 = 0x8000_0000_0000_0000;
const C1: u16 = 0x0200;

fn raw(exponent_and_sign: u16, significand: u64) -> [u8; 10] {
    let mut result = [0; 10];
    result[..8].copy_from_slice(&significand.to_le_bytes());
    result[8..].copy_from_slice(&exponent_and_sign.to_le_bytes());
    result
}

#[test]
fn classification_table_all_signed_values() {
    // C3, C2 and C0 encode the class. These status words are the
    // table values at the architectural bit positions 14, 10 and 8.
    // C1 in bit 9 separately copies the raw sign.
    let known_answers = [
        (0x0000, 0, ExaminationClass::Zero, 0x4000),
        (0x0001, J, ExaminationClass::Normal, 0x0400),
        (0x3fff, J + 1, ExaminationClass::Normal, 0x0400),
        (0x7ffe, u64::MAX, ExaminationClass::Normal, 0x0400),
        (0x0000, 1, ExaminationClass::Denormal, 0x4400),
        (0x0000, J - 1, ExaminationClass::Denormal, 0x4400),
        (0x0000, J, ExaminationClass::Denormal, 0x4400),
        (0x0000, J + 1, ExaminationClass::Denormal, 0x4400),
        (0x0000, u64::MAX, ExaminationClass::Denormal, 0x4400),
        (0x7fff, J, ExaminationClass::Infinity, 0x0500),
        (0x7fff, J + 1, ExaminationClass::Nan, 0x0100),
        (0x7fff, 0xbfff_ffff_ffff_ffff, ExaminationClass::Nan, 0x0100),
        (0x7fff, 0xc000_0000_0000_0000, ExaminationClass::Nan, 0x0100),
        (0x7fff, u64::MAX, ExaminationClass::Nan, 0x0100),
        (0x0001, 0, ExaminationClass::Unsupported, 0),
        (0x0001, 1, ExaminationClass::Unsupported, 0),
        (0x3fff, J - 1, ExaminationClass::Unsupported, 0),
        (0x7ffe, J - 1, ExaminationClass::Unsupported, 0),
        (0x7fff, 0, ExaminationClass::Unsupported, 0),
        (0x7fff, 1, ExaminationClass::Unsupported, 0),
        (
            0x7fff,
            0x4000_0000_0000_0000,
            ExaminationClass::Unsupported,
            0,
        ),
        (0x7fff, J - 1, ExaminationClass::Unsupported, 0),
    ];

    for (exp, sig, expected_class, expected_bits) in known_answers {
        for negative in [false, true] {
            let input = raw(exp | if negative { 0x8000 } else { 0 }, sig);
            let actual = examine(input, false);
            assert_eq!(actual.class, expected_class, "input={input:02x?}");
            assert_eq!(actual.negative, negative, "input={input:02x?}");
            assert_eq!(
                actual.status_bits(),
                expected_bits | if negative { C1 } else { 0 },
                "input={input:02x?}"
            );

            // An empty stack tag wins over every possible payload class.
            // Even a stale negative NaN or unsupported payload supplies C1.
            let empty = examine(input, true);
            assert_eq!(empty.class, ExaminationClass::Empty);
            assert_eq!(empty.negative, negative);
            assert_eq!(
                empty.status_bits(),
                if negative { 0x4300 } else { 0x4100 },
                "input={input:02x?}"
            );
        }
    }
}

#[test]
fn all_biased_exponents_distinguish_explicit_integer_bit() {
    // Test every exponent encoding for an explicit integer bit of zero,
    // with and without a fraction, and an explicit integer bit of one.
    // Only exponent zero permits a finite value with the integer bit zero.
    // The maximum exponent with the integer bit one encodes infinity or NaN.
    for exp in 0..=0x7fff {
        let (no_integer_zero_class, no_integer_fraction_class) = if exp == 0 {
            (ExaminationClass::Zero, ExaminationClass::Denormal)
        } else {
            (ExaminationClass::Unsupported, ExaminationClass::Unsupported)
        };
        let (integer_no_fraction_class, integer_fraction_class) = match exp {
            0 => (ExaminationClass::Denormal, ExaminationClass::Denormal),
            0x7fff => (ExaminationClass::Infinity, ExaminationClass::Nan),
            _ => (ExaminationClass::Normal, ExaminationClass::Normal),
        };
        for (sig, expected_class) in [
            (0, no_integer_zero_class),
            (1, no_integer_fraction_class),
            (J - 1, no_integer_fraction_class),
            (J, integer_no_fraction_class),
            (J + 1, integer_fraction_class),
            (u64::MAX, integer_fraction_class),
        ] {
            assert_eq!(
                examine(raw(exp, sig), false).class,
                expected_class,
                "exponent={exp:04x}, significand={sig:016x}"
            );
        }
    }
}
