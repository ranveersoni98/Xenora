// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 standalone `basic_ostream<char>` lifecycle.
//!
//! The pinned public Microsoft STL `stl/inc/__msvc_ostream.hpp` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` declares
//! `basic_ostream : virtual public basic_ios`, with no data members of its own,
//! defines `basic_ostream(streambuf*, bool)` as one `basic_ios::init` call and
//! the destructor as empty, and explicitly instantiates the `char`
//! specialization as an import of the runtime DLL.
//!
//! The ABI facts below come from the Microsoft x64 C++ ABI as clang's
//! `x86_64-pc-windows-msvc` target emits it for original callers; they are not
//! measurements of Windows. The public declaration is under
//! `#pragma vtordisp(push, 2)`. The complete object is therefore a vbtable
//! pointer at 0, four alignment bytes at 8, the hidden vtordisp construction
//! displacement at 12, and the virtual `basic_ios` base at 16, 112 bytes in
//! all. Because the class has a virtual base, every constructor call carries a
//! hidden `int` after the declared parameters (R9 here): nonzero when this
//! constructor builds the most derived object and so owns the vbtable pointer,
//! the virtual base and the final virtual-table word. A derived class passes
//! zero after building the virtual base itself. The constructor writes the
//! vtordisp word immediately before that base as the caller vbtable's base
//! displacement minus the 16-byte displacement of this complete class; a
//! further-derived constructor later replaces it with its own displacement.
//! `~basic_ostream` is virtual and receives `this` at the virtual `basic_ios`
//! subobject that holds the virtual-table pointer. Compiled callers destroy a
//! complete object through the `??_D` virtual-base destructor, and `delete`
//! through virtual-table slot 0 with the deleting flag in EDX.
//!
//! The vbtable and the one-slot virtual table are synthesized once per registry
//! in guest heap memory. Their run-time type information word is zero, so
//! `typeid` and `dynamic_cast` on these objects are unsupported. Standard
//! stream registration, array (vector) deletion, callbacks and foreign or
//! corrupted sparse chains remain explicit refusals; runtime-owned sparse
//! nodes are released with the base.

use std::sync::{Arc, Mutex};

use super::msvc_ios_lifecycle::{BASIC_IOS_LAST_FIELD, destroy_basic_ios, field, initialize};
use super::msvc_ios_storage::Storage;
use super::msvc_locale::Shared as LocaleShared;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";
/// Xenora-private module for the guest-callable virtual-table slot. The
/// deleting destructor is reached only through the virtual table, so it is not
/// published as a `msvcp140.dll` export.
const VTABLE_MODULE: &str = "xenora_msvcp140_vtables.dll";
const CTOR: &str = "??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z";
const DTOR: &str = "??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const VBASE_DTOR: &str = "??_D?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ";
const VBTABLE: &str = "??_8?$basic_ostream@DU?$char_traits@D@std@@@std@@7B@";
const DELETING_DTOR: &str = "??_G?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAAPEAXI@Z";
const WIDE_CTOR: &str = "??0?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@_N@Z";
const WIDE_DTOR: &str = "??1?$basic_ostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ";
const WIDE_VBASE_DTOR: &str = "??_D?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ";
const WIDE_VBTABLE: &str = "??_8?$basic_ostream@_WU?$char_traits@_W@std@@@std@@7B@";
const WIDE_DELETING_DTOR: &str = "??_G?$basic_ostream@_WU?$char_traits@_W@std@@@std@@UEAAPEAXI@Z";

/// Offset of the virtual `basic_ios` base in a complete `basic_ostream<char>`.
const IOS: u64 = 16;
/// Offset of the hidden vtordisp word immediately before the virtual base.
const VTORDISP_BEFORE_IOS: u64 = 4;
/// Deleting-destructor flag: release the storage after destruction.
const DELETE_STORAGE: u32 = 1;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

/// Synthesized guest addresses of the per-registry tables.
#[derive(Clone, Copy)]
struct Tables {
    /// Virtual-table address: slot 0 is the deleting destructor. The word
    /// before it, where the ABI keeps the type-information locator, is zero.
    vftable: u64,
    /// vbtable: `{0, 16}` as two `i32` entries.
    vbtable: u64,
}

type TableSlot = Mutex<Option<Tables>>;

/// Allocate both tables in one guest heap block on first use.
fn tables(slot: &TableSlot, memory: &mut GuestMemory, entry: u64) -> Result<Tables, MemoryError> {
    let mut slot = slot.lock().expect("Microsoft basic_ostream tables");
    if let Some(tables) = *slot {
        return Ok(tables);
    }
    let block = memory.map_heap_allocation(PROCESS_HEAP, 24)?;
    memory.write_u64(block, 0)?;
    memory.write_u64(block + 8, entry)?;
    memory.write_u32(block + 16, 0)?;
    memory.write_u32(block + 20, IOS as u32)?;
    let tables = Tables {
        vftable: block + 8,
        vbtable: block + 16,
    };
    *slot = Some(tables);
    Ok(tables)
}

/// `basic_ostream(buffer, isstd)` with the hidden most-derived flag.
/// The constructor's boolean shape: whether the caller asked for a standard
/// stream, whether the object is most-derived, and whether the fill member is
/// the two-byte wide element.
#[derive(Clone, Copy)]
struct Shape {
    standard: bool,
    most_derived: bool,
    wide_fill: bool,
}

fn construct(
    memory: &mut GuestMemory,
    tables: Tables,
    object: u64,
    buffer: u64,
    shape: Shape,
    locale_state: &LocaleShared,
) -> Result<u64, ExitReason> {
    // `_Addstd` would claim a global standard-stream slot that Xenora's
    // synthesized standard streams do not own; refuse before any mutation.
    if shape.standard {
        return Err(LIMIT);
    }
    let (ios, displacement) = if shape.most_derived {
        // The whole complete object must be mapped before the first write.
        memory.read_u64(object).map_err(ExitReason::MemoryFault)?;
        (field(object, IOS)?, IOS as i32)
    } else {
        // The derived class already stored its own vbtable and built the
        // virtual base; find that base through the vbtable it chose.
        let vbtable = memory.read_u64(object).map_err(ExitReason::MemoryFault)?;
        let displacement = memory
            .read_u32(field(vbtable, 4)?)
            .map_err(ExitReason::MemoryFault)? as i32;
        (
            object
                .checked_add_signed(i64::from(displacement))
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
            displacement,
        )
    };
    let vtordisp = ios
        .checked_sub(VTORDISP_BEFORE_IOS)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    // Validate the vtordisp word before `init` mutates the base. `init` then
    // validates the rest of the base span and allocates the locale before it
    // writes anything, so a fault or heap failure leaves the object as it was.
    memory.read_u32(vtordisp).map_err(ExitReason::MemoryFault)?;
    initialize(memory, ios, buffer, false, shape.wide_fill, locale_state)?;
    if shape.most_derived {
        memory
            .write_u64(object, tables.vbtable)
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u64(ios, tables.vftable)
        .map_err(ExitReason::MemoryFault)?;
    // While this class is being constructed the construction displacement is
    // the caller-selected virtual-base displacement minus this complete
    // class's own 16-byte displacement. For a complete basic_ostream that is
    // zero; a further-derived constructor overwrites it afterwards.
    memory
        .write_u32(vtordisp, displacement.wrapping_sub(IOS as i32) as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(object)
}

/// `~basic_ostream` at the virtual base: the body is empty, so only the
/// virtual-table word is restored to this class's table for the remaining
/// base destruction, which the caller performs.
fn destroy(memory: &mut GuestMemory, tables: Tables, ios: u64) -> Result<u64, ExitReason> {
    memory
        .read_u64(field(ios, BASIC_IOS_LAST_FIELD)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(ios, tables.vftable)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

/// `??_D`: the empty `~basic_ostream` followed by destruction of the virtual
/// `basic_ios` base, which releases the sparse nodes and the locale `init`
/// allocated. Within this one call the intermediate virtual-table word is
/// unobservable, so it is not written; refusals therefore happen before any
/// mutation.
fn destroy_complete(
    memory: &mut GuestMemory,
    storage: &Storage,
    object: u64,
) -> Result<u64, ExitReason> {
    destroy_basic_ios(memory, storage, field(object, IOS)?)
}

/// Virtual-table slot 0, entered with `this` at the virtual base. Only the
/// scalar forms are supported: flag 0 destroys, flag 1 also releases the CRT
/// heap block, as the runtime's own `operator delete` would. The array form
/// and unknown flags stop the guest.
fn delete(
    memory: &mut GuestMemory,
    storage: &Storage,
    ios: u64,
    flags: u32,
) -> Result<u64, ExitReason> {
    if flags & !DELETE_STORAGE != 0 {
        return Err(LIMIT);
    }
    let object = ios
        .checked_sub(IOS)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    destroy_complete(memory, storage, object)?;
    if flags & DELETE_STORAGE != 0 && !memory.release_heap_allocation(PROCESS_HEAP, object) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            object,
        )));
    }
    Ok(object)
}

/// One character specialization of the standalone `basic_ostream` lifecycle:
/// the public semantics are identical apart from the element type, so both
/// share the object-layout and locale lifecycle primitives.
struct Specialization {
    ctor: &'static str,
    dtor: &'static str,
    vbase_dtor: &'static str,
    vbtable: &'static str,
    deleting_dtor: &'static str,
    wide_fill: bool,
}

fn register_specialization(
    registry: &mut ImportRegistry,
    locale_state: &LocaleShared,
    storage: &Arc<Storage>,
    specialization: &Specialization,
) {
    let shared_storage = Arc::clone(storage);
    registry.register_with_status(
        VTABLE_MODULE,
        specialization.deleting_dtor,
        ServiceStatus::Partial,
        move |args, _, memory| delete(memory, &shared_storage, args.rcx, args.rdx as u32),
    );
    let index = registry
        .service_index(VTABLE_MODULE, specialization.deleting_dtor)
        .expect("the basic_ostream deleting destructor");
    let entry = registry.dynamic_trampolines().expose(index);
    let slot = Arc::new(TableSlot::default());

    let shared = Arc::clone(&slot);
    registry.register_data(
        MODULE,
        specialization.vbtable,
        ServiceStatus::Partial,
        move |memory| tables(&shared, memory, entry).map(|tables| tables.vbtable),
    );
    let shared = Arc::clone(&slot);
    let locales = Arc::clone(locale_state);
    let wide_fill = specialization.wide_fill;
    registry.register_with_status(
        MODULE,
        specialization.ctor,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let tables = tables(&shared, memory, entry).map_err(ExitReason::MemoryFault)?;
            // Only the low byte of a `bool` and the low 32 bits of the hidden
            // `int` are defined by the caller.
            construct(
                memory,
                tables,
                args.rcx,
                args.rdx,
                Shape {
                    standard: args.r8 as u8 != 0,
                    most_derived: args.r9 as u32 != 0,
                    wide_fill,
                },
                &locales,
            )
        },
    );
    let shared = Arc::clone(&slot);
    registry.register_with_status(
        MODULE,
        specialization.dtor,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let tables = tables(&shared, memory, entry).map_err(ExitReason::MemoryFault)?;
            destroy(memory, tables, args.rcx)
        },
    );
    let shared_storage = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        specialization.vbase_dtor,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_complete(memory, &shared_storage, args.rcx).map(|_| 0),
    );
}

pub(super) fn register(
    registry: &mut ImportRegistry,
    locale_state: LocaleShared,
    storage: &Arc<Storage>,
) {
    for specialization in [
        Specialization {
            ctor: CTOR,
            dtor: DTOR,
            vbase_dtor: VBASE_DTOR,
            vbtable: VBTABLE,
            deleting_dtor: DELETING_DTOR,
            wide_fill: false,
        },
        Specialization {
            ctor: WIDE_CTOR,
            dtor: WIDE_DTOR,
            vbase_dtor: WIDE_VBASE_DTOR,
            vbtable: WIDE_VBTABLE,
            deleting_dtor: WIDE_DELETING_DTOR,
            wide_fill: true,
        },
    ] {
        register_specialization(registry, &locale_state, storage, &specialization);
    }
}
