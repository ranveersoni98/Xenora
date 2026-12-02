// SPDX-License-Identifier: GPL-3.0-or-later

//! Conservative shared-memory boundary for independent native guest workers.
//!
//! A single mutex orders all accesses to one address space, including decode
//! and execution of one guest interpreter step. Repeated string instructions
//! can yield between elements, as in the existing interpreter. All participants
//! must use this boundary. It deliberately offers stronger memory ordering than
//! x86 requires and serializes even disjoint accesses. It is a prerequisite for
//! parallel guest execution, with no changes to the current scheduler or DBT
//! dispatch.

use std::fmt;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Mutex, MutexGuard};

use crate::{CpuState, ExitReason, GuestMemory, Interpreter, MemoryError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedMemoryError {
    Poisoned,
    Memory(MemoryError),
    Execution(ExitReason),
}

impl fmt::Display for SharedMemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Poisoned => write!(f, "guest address-space lock poisoned"),
            Self::Memory(error) => write!(f, "{error}"),
            Self::Execution(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for SharedMemoryError {}

/// Owns the sole mutable guest address space. Share it between workers via
/// `Arc<SharedGuestMemory>`; no unchecked memory reference or guard escapes.
pub struct SharedGuestMemory {
    memory: Mutex<GuestMemory>,
}

impl SharedGuestMemory {
    pub fn new(memory: GuestMemory) -> Self {
        Self {
            memory: Mutex::new(memory),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, GuestMemory>, SharedMemoryError> {
        // After a panic we cannot assume the interrupted operation completed.
        self.memory.lock().map_err(|_| SharedMemoryError::Poisoned)
    }

    /// Check and copy the complete span within one ordered operation.
    pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), SharedMemoryError> {
        self.lock()?
            .read_bytes(address, dst)
            .map_err(SharedMemoryError::Memory)
    }

    /// Check and write the complete span within one ordered operation.
    pub fn write_bytes(&self, address: u64, src: &[u8]) -> Result<(), SharedMemoryError> {
        self.lock()?
            .write_bytes(address, src)
            .map_err(SharedMemoryError::Memory)
    }

    /// Instruction fetch uses the execute permission, even on execute-only memory.
    pub fn fetch_instruction_byte(&self, address: u64) -> Result<u8, SharedMemoryError> {
        self.lock()?
            .fetch_instruction_byte(address)
            .map_err(SharedMemoryError::Memory)
    }

    /// Full ordering point for a native caller, participating in the same
    /// address-space order as ordinary accesses and guest steps.
    pub fn fence(&self) -> Result<(), SharedMemoryError> {
        let _guard = self.lock()?;
        fence(Ordering::SeqCst);
        Ok(())
    }

    /// Interpret one guest step under one lock, from instruction fetch through
    /// any memory read-modify-write. LOCK, implicit memory XCHG and guest
    /// barriers therefore cannot interleave with another participant's access.
    /// The CPU engine retains responsibility for architectural fault behavior.
    pub fn step(&self, cpu: &mut CpuState) -> Result<Option<ExitReason>, SharedMemoryError> {
        let mut memory = self.lock()?;
        let mut interpreter = Interpreter::new(std::mem::take(cpu), &mut memory, 1);
        let result = interpreter.step();
        *cpu = interpreter.cpu;
        result.map_err(SharedMemoryError::Execution)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_address_space_refuses_every_operation() {
        let memory = SharedGuestMemory::new(GuestMemory::new());
        let failed = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = memory.lock().unwrap();
                    panic!("simulate an interrupted operation");
                })
                .join()
        });
        assert!(failed.is_err());

        let mut destination = [0xAA; 4];
        assert_eq!(
            memory.read_bytes(0, &mut destination),
            Err(SharedMemoryError::Poisoned)
        );
        assert_eq!(destination, [0xAA; 4]);
        assert_eq!(
            memory.write_bytes(0, &[1]),
            Err(SharedMemoryError::Poisoned)
        );
        assert_eq!(
            memory.fetch_instruction_byte(0),
            Err(SharedMemoryError::Poisoned)
        );
        assert_eq!(memory.fence(), Err(SharedMemoryError::Poisoned));
        let mut cpu = CpuState::new(0, 0x1000);
        let before = cpu.clone();
        assert_eq!(memory.step(&mut cpu), Err(SharedMemoryError::Poisoned));
        assert_eq!(cpu, before);
    }
}
