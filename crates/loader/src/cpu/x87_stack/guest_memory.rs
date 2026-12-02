// SPDX-License-Identifier: GPL-3.0-or-later

//! Checked guest-memory transfers for the bounded x87 stack model.
//!
//! The synthetic ordering checks a previous pending exception before any
//! waiting data access, reads a complete operand before its stack operation,
//! and commits a successful store and pop together. A suppressed unmasked
//! store commits only the model's exception effects, without accessing memory.
//! Intel SDM Vol. 3A, section 6.9 leaves priority among execution faults
//! implementation-dependent; historical split stores can also partly write
//! before a fault (Vol. 3B, section 25.18.11). These policies are local.

use super::{BUSY, EXCEPTION_FLAGS, SUMMARY, X87StackError};
use crate::cpu::ExitReason;
use crate::cpu::xstate::ExtendedState;
use crate::memory::GuestMemory;
use crate::x86_exec::canonical_access;

/// The five existing exact x87 memory-load conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X87MemoryLoad {
    Float32,
    Float64,
    Int16,
    Int32,
    Int64,
}

impl X87MemoryLoad {
    fn width(self) -> usize {
        match self {
            Self::Int16 => 2,
            Self::Float32 | Self::Int32 => 4,
            Self::Float64 | Self::Int64 => 8,
        }
    }
}

/// A completed x87 instruction can leave a newly unmasked exception for
/// a subsequent waiting instruction. FLD of a denormal may still push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X87GuestOutcome {
    Completed,
    DeferredException(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X87GuestError {
    /// Waiting instruction blocked by an earlier unmasked x87 exception.
    PendingException,
    /// Checked guest-memory or address error, without x87 state mutation.
    Access(ExitReason),
}

impl ExtendedState {
    /// Read the entire original operand, then use the existing stack and
    /// conversion rules. No instruction/data pointer is changed by the adapter.
    pub fn x87_load_guest(
        &mut self,
        memory: &GuestMemory,
        address: u64,
        format: X87MemoryLoad,
    ) -> Result<X87GuestOutcome, X87GuestError> {
        self.fwait_guest()?;
        let mut bytes = [0; 8];
        read(memory, address, &mut bytes[..format.width()])?;
        let result = match format {
            X87MemoryLoad::Float32 => {
                self.fld32(u32::from_le_bytes(bytes[..4].try_into().unwrap()))
            }
            X87MemoryLoad::Float64 => self.fld64(u64::from_le_bytes(bytes)),
            X87MemoryLoad::Int16 => self.fild(i64::from(i16::from_le_bytes([bytes[0], bytes[1]]))),
            X87MemoryLoad::Int32 => self.fild(i64::from(i32::from_le_bytes(
                bytes[..4].try_into().unwrap(),
            ))),
            X87MemoryLoad::Int64 => self.fild(i64::from_le_bytes(bytes)),
        };
        completion(result)
    }

    /// Transfer the raw extended payload and pop only after a successful
    /// checked write. An unmasked stack fault suppresses both transfer and pop.
    pub fn fstp80_guest(
        &mut self,
        memory: &mut GuestMemory,
        address: u64,
    ) -> Result<X87GuestOutcome, X87GuestError> {
        let mut staged = self.clone();
        match staged.fstp80() {
            Ok(payload) => {
                write(memory, address, &payload)?;
                *self = staged;
                Ok(X87GuestOutcome::Completed)
            }
            Err(X87StackError::UnmaskedException(flag)) => {
                *self = staged;
                Ok(X87GuestOutcome::DeferredException(flag))
            }
            Err(X87StackError::PendingException) => Err(X87GuestError::PendingException),
        }
    }

    /// Wait first, then load the raw control word under the same synthetic
    /// policy used by the state-image codec. Newly unmasked sticky flags are
    /// observed at the next waiting boundary.
    pub fn fldcw_guest(&mut self, memory: &GuestMemory, address: u64) -> Result<(), X87GuestError> {
        self.fwait_guest()?;
        let mut bytes = [0; 2];
        read(memory, address, &mut bytes)?;
        self.x87.control = u16::from_le_bytes(bytes);
        // ES reports any unmasked exception condition and B mirrors ES.
        // FLDCW itself completes; the waiting boundary delivers the fault.
        if self.x87.status & EXCEPTION_FLAGS & !self.x87.control != 0 {
            self.x87.status |= SUMMARY | BUSY;
        }
        Ok(())
    }

    /// No-wait control/status stores do not check a pending exception.
    pub fn fnstcw_guest(
        &self,
        memory: &mut GuestMemory,
        address: u64,
    ) -> Result<(), X87GuestError> {
        write(memory, address, &self.x87.control.to_le_bytes())
    }

    pub fn fnstsw_guest(
        &self,
        memory: &mut GuestMemory,
        address: u64,
    ) -> Result<(), X87GuestError> {
        write(memory, address, &self.x87.status.to_le_bytes())
    }

    /// Waiting boundary only. The eventual instruction dispatcher delivers
    /// the pending exception; this adapter never reports it as #XM.
    pub fn fwait_guest(&self) -> Result<(), X87GuestError> {
        self.check_pending()
            .map_err(|_| X87GuestError::PendingException)
    }
}

fn completion(result: Result<(), X87StackError>) -> Result<X87GuestOutcome, X87GuestError> {
    match result {
        Ok(()) => Ok(X87GuestOutcome::Completed),
        Err(X87StackError::UnmaskedException(flag)) => Ok(X87GuestOutcome::DeferredException(flag)),
        Err(X87StackError::PendingException) => Err(X87GuestError::PendingException),
    }
}

fn read(memory: &GuestMemory, address: u64, bytes: &mut [u8]) -> Result<(), X87GuestError> {
    if !canonical_access(address, bytes.len() as u8) {
        return Err(X87GuestError::Access(ExitReason::GeneralProtection));
    }
    memory
        .read_bytes(address, bytes)
        .map_err(|error| X87GuestError::Access(ExitReason::MemoryFault(error)))
}

fn write(memory: &mut GuestMemory, address: u64, bytes: &[u8]) -> Result<(), X87GuestError> {
    if !canonical_access(address, bytes.len() as u8) {
        return Err(X87GuestError::Access(ExitReason::GeneralProtection));
    }
    memory
        .write_bytes(address, bytes)
        .map_err(|error| X87GuestError::Access(ExitReason::MemoryFault(error)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryError, MemoryPermissions};

    #[test]
    fn failed_store_keeps_unmapped_write_direction_for_exception_delivery() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 5, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut state = ExtendedState::default();
        state.fild(1).unwrap();
        let before = state.clone();
        assert_eq!(
            state.fstp80_guest(&mut memory, 0x1000),
            Err(X87GuestError::Access(ExitReason::MemoryFault(
                MemoryError::UnmappedAddress(0x1005)
            )))
        );
        assert_eq!(memory.write_fault, Some(0x1005));
        assert_eq!(state, before);
    }
}
