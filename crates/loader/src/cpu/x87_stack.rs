// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded x87 stack transfers based on Intel SDM Vol. 1, sections 4.8.3
//! and 8.1–8.5, and Vol. 2A, FLD, FILD, FST/FSTP, and FCLEX/FNCLEX.
//! Only the data and status effects are modeled. The caller owns guest
//! memory access, instruction/data pointers and deferred exception delivery.
//! No host floating-point arithmetic or precision-control rounding is used.
//! Undefined condition codes are retained for deterministic model behavior.

use super::xstate::ExtendedState;

mod guest_memory;
pub use guest_memory::{X87GuestError, X87GuestOutcome, X87MemoryLoad};

const INVALID: u16 = 1 << 0;
const DENORMAL: u16 = 1 << 1;
const EXCEPTION_FLAGS: u16 = 0x003f;
const STACK_FAULT: u16 = 1 << 6;
const SUMMARY: u16 = 1 << 7;
const C1: u16 = 1 << 9;
const TOP_MASK: u16 = 7 << 11;
const BUSY: u16 = 1 << 15;

const TAG_VALID: u16 = 0;
const TAG_ZERO: u16 = 1;
const TAG_SPECIAL: u16 = 2;
const TAG_EMPTY: u16 = 3;

const INTEGER_BIT: u64 = 1 << 63;
const QUIET_BIT: u64 = 1 << 62;
const EXTENDED_BIAS: i32 = 16383;
const INDEFINITE: [u8; 10] = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X87StackError {
    /// A previous unmasked exception prevents a waiting instruction.
    PendingException,
    /// An exception flag was raised with its control-word mask clear.
    /// The FLD denormal case still completes its push as specified by Intel.
    UnmaskedException(u16),
}

impl ExtendedState {
    pub fn fld32(&mut self, bits: u32) -> Result<(), X87StackError> {
        self.load_binary(u64::from(bits), 8, 23, 127)
    }

    pub fn fld64(&mut self, bits: u64) -> Result<(), X87StackError> {
        self.load_binary(bits, 11, 52, 1023)
    }

    pub fn fild(&mut self, value: i64) -> Result<(), X87StackError> {
        let destination = self.push_destination()?;
        let Some(destination) = destination else {
            return Ok(());
        };
        let magnitude = value.unsigned_abs();
        let sign = value < 0;
        let (payload, tag) = if magnitude == 0 {
            (pack(sign, 0, 0), TAG_ZERO)
        } else {
            (normalize(sign, magnitude, 0), TAG_VALID)
        };
        self.commit_push(destination, payload, tag);
        Ok(())
    }

    /// This model follows Intel FSTP m80fp for raw payload transfers. The
    /// instruction-specific invalid-operand exception excludes an extended
    /// destination. AMD hardware behavior for noncanonical restored operands
    /// has not been established.
    pub fn fstp80(&mut self) -> Result<[u8; 10], X87StackError> {
        self.check_pending()?;
        self.x87.status &= !C1;
        let top = self.stack_top();
        let payload = if self.stack_tag(top) == TAG_EMPTY {
            self.x87.status |= STACK_FAULT;
            self.raise_exception(INVALID)?;
            INDEFINITE
        } else {
            self.st[top]
        };
        self.set_stack_tag(top, TAG_EMPTY);
        self.set_stack_top((top + 1) % 8);
        Ok(payload)
    }

    pub fn fnclex(&mut self) {
        self.x87.status &= !(EXCEPTION_FLAGS | STACK_FAULT | SUMMARY | BUSY);
    }

    /// Reads ST(i) by logical position, respecting TOP and the full tag word.
    pub fn st_payload(&self, logical: usize) -> Option<[u8; 10]> {
        if logical >= 8 {
            return None;
        }
        let physical = (self.stack_top() + logical) % 8;
        (self.stack_tag(physical) != TAG_EMPTY).then_some(self.st[physical])
    }

    fn load_binary(
        &mut self,
        bits: u64,
        exponent_width: u32,
        fraction_width: u32,
        bias: i32,
    ) -> Result<(), X87StackError> {
        let Some(destination) = self.push_destination()? else {
            return Ok(());
        };
        let sign = bits >> (exponent_width + fraction_width) != 0;
        let max_exponent = (1 << exponent_width) - 1;
        let exponent = (bits >> fraction_width) & max_exponent;
        let fraction = bits & ((1 << fraction_width) - 1);
        if exponent == 0 && fraction == 0 {
            self.commit_push(destination, pack(sign, 0, 0), TAG_ZERO);
        } else if exponent == 0 {
            // Intel FLD explicitly completes the push even when DM is clear.
            let result = self.raise_exception(DENORMAL);
            let payload = normalize(sign, fraction, 1 - bias - fraction_width as i32);
            self.commit_push(destination, payload, TAG_VALID);
            return result;
        } else if exponent == max_exponent {
            let mut significand = INTEGER_BIT | (fraction << (63 - fraction_width));
            if fraction != 0 && significand & QUIET_BIT == 0 {
                self.raise_exception(INVALID)?;
                significand |= QUIET_BIT;
            }
            self.commit_push(destination, pack(sign, 0x7fff, significand), TAG_SPECIAL);
        } else {
            let significand = INTEGER_BIT | (fraction << (63 - fraction_width));
            let exponent80 = (exponent as i32 - bias + EXTENDED_BIAS) as u16;
            self.commit_push(destination, pack(sign, exponent80, significand), TAG_VALID);
        }
        Ok(())
    }

    /// Returns the empty physical destination, or None when a masked stack
    /// overflow has already pushed the indefinite value instead.
    fn push_destination(&mut self) -> Result<Option<usize>, X87StackError> {
        self.check_pending()?;
        self.x87.status &= !C1;
        let destination = (self.stack_top() + 7) % 8;
        if self.stack_tag(destination) == TAG_EMPTY {
            return Ok(Some(destination));
        }
        self.x87.status |= STACK_FAULT | C1;
        self.raise_exception(INVALID)?;
        self.commit_push(destination, INDEFINITE, TAG_SPECIAL);
        Ok(None)
    }

    fn check_pending(&self) -> Result<(), X87StackError> {
        // FLDCW can unmask a previously sticky exception. This isolated
        // model exposes both words directly, so account for those unmasked
        // flags as well as ES, including externally supplied state.
        if self.x87.status & SUMMARY != 0
            || self.x87.status & EXCEPTION_FLAGS & !self.x87.control != 0
        {
            return Err(X87StackError::PendingException);
        }
        Ok(())
    }

    fn raise_exception(&mut self, flag: u16) -> Result<(), X87StackError> {
        self.x87.status |= flag;
        if self.x87.control & flag == 0 {
            self.x87.status |= SUMMARY | BUSY;
            return Err(X87StackError::UnmaskedException(flag));
        }
        Ok(())
    }

    fn stack_top(&self) -> usize {
        usize::from((self.x87.status & TOP_MASK) >> 11)
    }

    fn set_stack_top(&mut self, top: usize) {
        self.x87.status = (self.x87.status & !TOP_MASK) | ((top as u16) << 11);
    }

    fn stack_tag(&self, physical: usize) -> u16 {
        (self.x87.tag >> (2 * physical)) & 3
    }

    fn set_stack_tag(&mut self, physical: usize, tag: u16) {
        let shift = 2 * physical;
        self.x87.tag = (self.x87.tag & !(3 << shift)) | (tag << shift);
    }

    fn commit_push(&mut self, physical: usize, payload: [u8; 10], tag: u16) {
        self.st[physical] = payload;
        self.set_stack_tag(physical, tag);
        self.set_stack_top(physical);
    }
}

/// Converts a nonzero integer * 2^scale to an exact normal extended value.
fn normalize(sign: bool, magnitude: u64, scale: i32) -> [u8; 10] {
    let shift = magnitude.leading_zeros();
    let exponent = (EXTENDED_BIAS + 63 - shift as i32 + scale) as u16;
    pack(sign, exponent, magnitude << shift)
}

fn pack(sign: bool, exponent: u16, significand: u64) -> [u8; 10] {
    let mut payload = [0; 10];
    payload[..8].copy_from_slice(&significand.to_le_bytes());
    payload[8..].copy_from_slice(&(exponent | (u16::from(sign) << 15)).to_le_bytes());
    payload
}
