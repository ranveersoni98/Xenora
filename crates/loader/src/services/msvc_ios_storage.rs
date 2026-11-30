// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 `ios_base` sparse `iword`/`pword` storage and the
//! `xalloc` index source.
//!
//! The pinned public Microsoft STL sources at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` define the contract. `xalloc`
//! post-increments the static `_Index` cell, which ios.cpp initializes to
//! zero. `_Findarr` walks the object's open-ended `_Iosarray` list, answers
//! the node whose signed 32-bit `_Index` member matches, recycles the first
//! walked node whose long and pointer fields are both zero by retitling its
//! index, and otherwise pushes a fresh zeroed node at the head. `iword`
//! answers the node's 32-bit long field and `pword` its pointer field.
//!
//! The Microsoft x64 record layout comes from the same public sources as the
//! compiler's `x86_64-pc-windows-msvc` target emits them for original
//! callers; they are not measurements of Windows. The `_Arr` head word lives
//! at offset 48 of the `ios_base` subobject. A node is 24 bytes: `_Next` at
//! 0, `_Index` at 8, the 32-bit `_Lo` at 12 and `_Vp` at 16. Compiled callers
//! either import the member functions or inline them: at low optimization
//! `xalloc`, `iword` and `pword` are imported, while optimized callers inline
//! those bodies and import the `_Index` data cell and the private `_Findarr`
//! entry instead. Every entry therefore shares the one per-process data cell
//! and the one sparse node ownership set.
//!
//! Nodes are runtime-owned heap records. Access or destruction that meets a
//! node the runtime never allocated, a cycle, or a corrupted chain stops
//! explicitly rather than interpreting foreign memory, and destruction
//! releases only the runtime-owned nodes; pointer field pointees are borrowed
//! and never released. Callback lists stay explicit refusals here and in the
//! lifecycle destruction path.
//!
//! Every handler reads only its Microsoft x64 argument registers and guest
//! memory; none mutates CPU state, so volatile registers keep the values the
//! guest placed there.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";
const XALLOC: &str = "?xalloc@ios_base@std@@SAHXZ";
const IWORD: &str = "?iword@ios_base@std@@QEAAAEAJH@Z";
const PWORD: &str = "?pword@ios_base@std@@QEAAAEAPEAXH@Z";
const FINDARR: &str = "?_Findarr@ios_base@std@@AEAAAEAU_Iosarray@12@H@Z";
const INDEX_DATA: &str = "?_Index@ios_base@std@@0HA";

/// Offset of the `_Arr` head word inside the `ios_base` subobject.
pub(super) const ARRAY_HEAD: u64 = 48;
/// Microsoft x64 `_Iosarray` node layout: next link, signed index, 32-bit
/// long, pointer.
const NODE_NEXT: u64 = 0;
const NODE_INDEX: u64 = 8;
const NODE_LO: u64 = 12;
const NODE_VP: u64 = 16;
const NODE_BYTES: usize = 24;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

fn field(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

#[derive(Default)]
struct Inner {
    /// Guest address of the four-byte `_Index` cell, allocated lazily.
    cell: Option<u64>,
    /// Base addresses of every live runtime-owned sparse node. Anything else
    /// in a chain is foreign to the runtime — a caller-built record, a
    /// corrupted link or a released node — and access and destruction refuse
    /// it explicitly rather than interpreting memory they do not own.
    nodes: BTreeSet<u64>,
}

/// Per-process sparse storage state shared by the access entries, the data
/// cell export and the stream lifecycle destruction paths.
pub(super) struct Storage {
    inner: Mutex<Inner>,
}

impl Storage {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner::default()),
        })
    }

    /// The `_Index` cell starts at zero for every fresh guest process, as
    /// ios.cpp initializes it, and is shared by the data import and `xalloc`.
    fn index_cell(&self, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
        let mut inner = self.inner.lock().expect("Microsoft ios_base index");
        if let Some(address) = inner.cell {
            return Ok(address);
        }
        let address = memory
            .map_heap_allocation(PROCESS_HEAP, 4)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(address, 0)
            .map_err(ExitReason::MemoryFault)?;
        inner.cell = Some(address);
        Ok(address)
    }

    /// `xalloc` post-increments the cell. The same wrapping machine
    /// arithmetic the inlined guest body would perform is used; no guest
    /// allocation reaches the signed-overflow boundary in practice.
    fn xalloc(&self, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
        let address = self.index_cell(memory)?;
        let _guard = self.inner.lock().expect("Microsoft ios_base index");
        let previous = memory.read_u32(address).map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(address, previous.wrapping_add(1))
            .map_err(ExitReason::MemoryFault)?;
        Ok(u64::from(previous))
    }

    /// The pinned `_Findarr` walk. Nodes are trusted only while the runtime
    /// owns them: a foreign or corrupted chain stops explicitly, and the
    /// bounded step count makes a corrupted cycle a refusal instead of an
    /// endless walk.
    fn find_arr(&self, memory: &mut GuestMemory, ios: u64, index: i32) -> Result<u64, ExitReason> {
        let mut inner = self.inner.lock().expect("Microsoft ios_base sparse array");
        let head = memory
            .read_u64(field(ios, ARRAY_HEAD)?)
            .map_err(ExitReason::MemoryFault)?;
        let bound = inner.nodes.len();
        let mut current = head;
        let mut candidate = 0;
        let mut steps = 0;
        while current != 0 {
            if !inner.nodes.contains(&current) {
                return Err(LIMIT);
            }
            steps += 1;
            if steps > bound {
                return Err(LIMIT);
            }
            let existing = memory
                .read_u32(field(current, NODE_INDEX)?)
                .map_err(ExitReason::MemoryFault)?;
            if existing as i32 == index {
                return Ok(current);
            }
            if candidate == 0 {
                let lo = memory
                    .read_u32(field(current, NODE_LO)?)
                    .map_err(ExitReason::MemoryFault)?;
                let vp = memory
                    .read_u64(field(current, NODE_VP)?)
                    .map_err(ExitReason::MemoryFault)?;
                if lo == 0 && vp == 0 {
                    candidate = current;
                }
            }
            current = memory
                .read_u64(field(current, NODE_NEXT)?)
                .map_err(ExitReason::MemoryFault)?;
        }
        if candidate != 0 {
            memory
                .write_u32(field(candidate, NODE_INDEX)?, index as u32)
                .map_err(ExitReason::MemoryFault)?;
            return Ok(candidate);
        }
        // Allocate before mutating the object so a heap failure leaves the
        // chain unchanged. The fresh node memory is committed, so its member
        // writes cannot fault.
        let node = memory
            .map_heap_allocation(PROCESS_HEAP, NODE_BYTES)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(field(node, NODE_NEXT)?, head)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(field(node, NODE_INDEX)?, index as u32)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(field(node, NODE_LO)?, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(field(node, NODE_VP)?, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(field(ios, ARRAY_HEAD)?, node)
            .map_err(ExitReason::MemoryFault)?;
        inner.nodes.insert(node);
        Ok(node)
    }

    /// `_Tidy` array cleanup for the lifecycle destruction paths: validate
    /// the complete chain before any mutation, release every runtime-owned
    /// node and clear the head word. A foreign, corrupted or cyclic chain
    /// refuses before anything is released; callback lists are rejected by
    /// the caller before this runs. Pointees stored through `pword` are
    /// borrowed and stay untouched.
    pub(super) fn release_nodes(
        &self,
        memory: &mut GuestMemory,
        ios: u64,
    ) -> Result<(), ExitReason> {
        let mut inner = self.inner.lock().expect("Microsoft ios_base sparse array");
        let head = memory
            .read_u64(field(ios, ARRAY_HEAD)?)
            .map_err(ExitReason::MemoryFault)?;
        if head == 0 {
            return Ok(());
        }
        let bound = inner.nodes.len();
        let mut chain = Vec::new();
        let mut current = head;
        while current != 0 {
            if !inner.nodes.contains(&current) {
                return Err(LIMIT);
            }
            chain.push(current);
            if chain.len() > bound {
                return Err(LIMIT);
            }
            current = memory
                .read_u64(field(current, NODE_NEXT)?)
                .map_err(ExitReason::MemoryFault)?;
        }
        for node in &chain {
            inner.nodes.remove(node);
            if !memory.release_heap_allocation(PROCESS_HEAP, *node) {
                return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(*node)));
            }
        }
        memory
            .write_u64(field(ios, ARRAY_HEAD)?, 0)
            .map_err(ExitReason::MemoryFault)?;
        Ok(())
    }
}

pub(super) fn register(registry: &mut ImportRegistry, storage: &Arc<Storage>) {
    let shared = Arc::clone(storage);
    registry.register_data(MODULE, INDEX_DATA, ServiceStatus::Partial, move |memory| {
        super::cell_memory(shared.index_cell(memory))
    });
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        XALLOC,
        ServiceStatus::Partial,
        move |_, _, memory| shared.xalloc(memory),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        FINDARR,
        ServiceStatus::Partial,
        move |args, _, memory| shared.find_arr(memory, args.rcx, args.rdx as u32 as i32),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        IWORD,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let node = shared.find_arr(memory, args.rcx, args.rdx as u32 as i32)?;
            field(node, NODE_LO)
        },
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        PWORD,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let node = shared.find_arr(memory, args.rcx, args.rdx as u32 as i32)?;
            field(node, NODE_VP)
        },
    );
}
