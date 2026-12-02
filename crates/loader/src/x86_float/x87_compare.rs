// SPDX-License-Identifier: GPL-3.0-or-later

//! Exact comparison and examination of raw binary80 x87 operands.
//! Based on AMD64 APM Vol. 1 §§6.3.3.3, 6.8.3 and Vol. 5 comparison
//! instruction entries, and Intel SDM Vol. 1 §§4.9, 8.2.2 and Vol. 2A.
//! The AMD denormal policy also applies to integer-flag comparisons.
//! The caller owns stack faults, pending exceptions, sticky status updates,
//! condition/flag writes, pops, guest memory and deferred exception delivery.

use std::cmp::Ordering;

const INVALID: u16 = 1;
const DENORMAL: u16 = 2;
const INTEGER_BIT: u64 = 1 << 63;
const QUIET_BIT: u64 = 1 << 62;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareKind {
    /// FCOM, FCOMI and FTST: either kind of NaN raises invalid operation.
    Ordered,
    /// FUCOM and FUCOMI: a quiet NaN returns unordered without invalid.
    Quiet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    Less,
    Equal,
    Greater,
    Unordered,
}

impl Relation {
    /// The replacement bits for x87 status C3, C2 and C0.
    pub fn status_bits(self) -> u16 {
        match self {
            Self::Less => 1 << 8,
            Self::Equal => 1 << 14,
            Self::Greater => 0,
            Self::Unordered => (1 << 14) | (1 << 10) | (1 << 8),
        }
    }

    /// The replacement bits for integer ZF, PF and CF.
    pub fn rflags_bits(self) -> u16 {
        match self {
            Self::Less => 1,
            Self::Equal => 1 << 6,
            Self::Greater => 0,
            Self::Unordered => (1 << 6) | (1 << 2) | 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompareOutcome {
    /// Absent when an unmasked operand exception suppresses the comparison.
    pub relation: Option<Relation>,
    /// Newly raised exception bits for the caller to accumulate in x87 status.
    pub raised: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Number,
    Denormal,
    QuietNaN,
    SignalingNaN,
    Unsupported,
}

struct Operand {
    negative: bool,
    exponent: u16,
    significand: u64,
}

impl Operand {
    fn decode(bytes: [u8; 10]) -> Self {
        let mut significand = [0; 8];
        significand.copy_from_slice(&bytes[..8]);
        let sign_exponent = u16::from_le_bytes([bytes[8], bytes[9]]);
        Self {
            negative: sign_exponent & 0x8000 != 0,
            exponent: sign_exponent & 0x7fff,
            significand: u64::from_le_bytes(significand),
        }
    }

    fn class(&self) -> Class {
        if self.exponent == 0 {
            // Comparisons raise #D for both ordinary denormals and
            // pseudo-denormals when no higher-priority condition applies.
            if self.significand == 0 {
                Class::Number
            } else {
                Class::Denormal
            }
        } else if self.significand & INTEGER_BIT == 0 {
            Class::Unsupported
        } else if self.exponent != 0x7fff || self.significand == INTEGER_BIT {
            // Ordinary normals and both infinities.
            Class::Number
        } else if self.significand & QUIET_BIT != 0 {
            Class::QuietNaN
        } else {
            Class::SignalingNaN
        }
    }

    fn is_zero(&self) -> bool {
        self.exponent == 0 && self.significand == 0
    }

    fn magnitude(&self) -> (u16, u64) {
        // The effective biased exponent of denormals and pseudo-denormals
        // is 1. Comparing the full significands also orders them against
        // the smallest normals, without any intermediate rounding.
        (self.exponent.max(1), self.significand)
    }

    fn numeric_order(&self, other: &Self) -> Ordering {
        if self.is_zero() && other.is_zero() {
            Ordering::Equal
        } else if self.negative != other.negative {
            if self.negative {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        } else if self.negative {
            other.magnitude().cmp(&self.magnitude())
        } else {
            self.magnitude().cmp(&other.magnitude())
        }
    }
}

/// Compare two raw, little-endian binary80 payloads with x87 control-word
/// exception masks. Neither precision control nor rounding control affects
/// the relation. FTST is an ordered comparison against positive zero.
pub fn compare(kind: CompareKind, left: [u8; 10], right: [u8; 10], control: u16) -> CompareOutcome {
    let left = Operand::decode(left);
    let right = Operand::decode(right);
    let classes = [left.class(), right.class()];

    // Unsupported formats and signaling NaNs outrank quiet NaN handling;
    // either NaN handling path outranks denormal operand exceptions.
    let invalid = classes.contains(&Class::Unsupported)
        || classes.contains(&Class::SignalingNaN)
        || (kind == CompareKind::Ordered && classes.contains(&Class::QuietNaN));
    let (relation, raised) = if invalid {
        (Relation::Unordered, INVALID)
    } else if classes.contains(&Class::QuietNaN) {
        (Relation::Unordered, 0)
    } else {
        let relation = match left.numeric_order(&right) {
            Ordering::Less => Relation::Less,
            Ordering::Equal => Relation::Equal,
            Ordering::Greater => Relation::Greater,
        };
        let raised = if classes.contains(&Class::Denormal) {
            DENORMAL
        } else {
            0
        };
        (relation, raised)
    };
    CompareOutcome {
        relation: (raised & !control == 0).then_some(relation),
        raised,
    }
}

/// FXAM's seven documented classes, independent of the sign bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExaminationClass {
    Unsupported,
    Nan,
    Normal,
    Infinity,
    Zero,
    Empty,
    Denormal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Examination {
    pub class: ExaminationClass,
    pub negative: bool,
}

impl Examination {
    /// Replacement bits for C3, C2, C1 and C0 (Intel table 3-42).
    pub fn status_bits(self) -> u16 {
        let class_bits = match self.class {
            ExaminationClass::Unsupported => 0,
            ExaminationClass::Nan => 1 << 8,
            ExaminationClass::Normal => 1 << 10,
            ExaminationClass::Infinity => (1 << 10) | (1 << 8),
            ExaminationClass::Zero => 1 << 14,
            ExaminationClass::Empty => (1 << 14) | (1 << 8),
            ExaminationClass::Denormal => (1 << 14) | (1 << 10),
        };
        class_bits | (u16::from(self.negative) << 9)
    }
}

/// FXAM inspects the raw ST(0) payload and its empty tag. C1 is the raw
/// sign even for an empty register. No operand or stack exception is
/// raised, including for signaling NaNs and unsupported encodings.
/// The caller owns the previous pending-exception check and status write.
pub fn examine(raw: [u8; 10], empty: bool) -> Examination {
    let operand = Operand::decode(raw);
    let class = if empty {
        ExaminationClass::Empty
    } else {
        match operand.class() {
            Class::Unsupported => ExaminationClass::Unsupported,
            Class::QuietNaN | Class::SignalingNaN => ExaminationClass::Nan,
            // The general encoding rules treat pseudo-denormals as denormals.
            Class::Denormal => ExaminationClass::Denormal,
            Class::Number if operand.is_zero() => ExaminationClass::Zero,
            Class::Number if operand.exponent == 0x7fff => ExaminationClass::Infinity,
            Class::Number => ExaminationClass::Normal,
        }
    };
    Examination {
        class,
        negative: operand.negative,
    }
}
