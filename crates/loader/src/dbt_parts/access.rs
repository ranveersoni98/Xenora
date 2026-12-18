// SPDX-License-Identifier: GPL-3.0-or-later

/// Memory handle for one guest thread's slice: exclusive (the default
/// single-executor path) or shared (the concurrent executor, per-region
/// locks). It exposes the byte accessors the DBT needs, so a slice can take
/// one type in both modes.
///
/// The exclusive arm is the unchanged single-threaded path: plain `&mut`
/// access, no lock. The shared arm holds a read-only view of the same
/// [`GuestMemory`] and serves reads and dense writes through the regions'
/// own locks ([`SharedMemory`]); nothing in this handle mutates the region
/// table.
pub(crate) enum GuestAccess<'a> {
    Exclusive(&'a mut GuestMemory),
    Shared {
        memory: &'a GuestMemory,
        shared: SharedMemory<'a>,
    },
}

impl<'a> GuestAccess<'a> {
    /// A shared handle over `memory` for one guest thread.
    pub(crate) fn shared(memory: &'a GuestMemory) -> Self {
        Self::Shared {
            memory,
            shared: SharedMemory::new(memory),
        }
    }

    /// The read-only view in both modes (the exclusive arm reborrows).
    pub(crate) fn read(&self) -> &GuestMemory {
        match self {
            Self::Exclusive(memory) => memory,
            Self::Shared { memory, .. } => memory,
        }
    }

    /// Read bytes; works in both modes (`GuestMemory` reads take `&self`).
    pub(crate) fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        match self {
            Self::Exclusive(memory) => memory.read_bytes(address, dst),
            Self::Shared { shared, .. } => shared.read_bytes(address, dst),
        }
    }

    /// Write bytes; the exclusive path is unchanged, the shared path takes
    /// each touched region's write lock.
    pub(crate) fn write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
        match self {
            Self::Exclusive(memory) => memory.write_bytes(address, src),
            Self::Shared { shared, .. } => shared.write_bytes(address, src),
        }
    }

    pub(crate) fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    pub(crate) fn read_u32(&self, address: u64) -> Result<u32, MemoryError> {
        let mut buf = [0u8; 4];
        self.read_bytes(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub(crate) fn write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// The checked error a shared slice reports when it needs an exclusive
    /// window: the operation is refused, nothing runs, and the slice stops
    /// with a fault naming the address and the missing capability.
    pub(crate) fn exclusive_refused(address: u64) -> ExitReason {
        ExitReason::MemoryFault(MemoryError::PermissionViolation {
            address,
            required: "exclusive-concurrent",
        })
    }

    /// Run `run` for an exclusive window, when this handle owns the memory.
    ///
    /// The default single-executor path always succeeds and runs with no
    /// lock. A shared slice has only a read-only view, so it returns `None`:
    /// an operation that needs `&mut GuestMemory` (a service callout ABI,
    /// exception dispatch, structural mapping changes) is refused with a
    /// checked error instead of manufacturing a second live `&mut` beside
    /// the other slices' shared views. The concurrent executor's mapping
    /// quiescence - how such an operation can be admitted while other
    /// slices run - is the remaining design work in
    /// `docs/executor-design.md`.
    pub(crate) fn with_exclusive<R>(
        &mut self,
        run: impl FnOnce(&mut GuestMemory) -> R,
    ) -> Option<R> {
        match self {
            Self::Exclusive(memory) => Some(run(memory)),
            Self::Shared { .. } => None,
        }
    }
}
