// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 `basic_ios<char>`, standalone narrow `basic_istream`
//! and narrow/wide `basic_iostream` lifecycles. The standalone narrow
//! `basic_ostream` lifecycle reuses `init` and base destruction from here.
//!
//! The pinned public Microsoft STL sources at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` define the protected default
//! constructor, `init(streambuf*, bool)`, the virtual destructor and the
//! `ios_base` fields. They also define `basic_istream(streambuf*, bool)` as a
//! zeroed `basic_istream` character count followed by one `basic_ios::init`
//! call, and `basic_iostream(streambuf*)` as `basic_istream(buffer, false)`
//! followed by an uninitialized `basic_ostream` base. The element type changes
//! the decorated symbol and the character width, not the documented x64
//! data-member offsets used here. `init` allocates the one-pointer
//! `std::locale` wrapper through the shared classic-locale lifetime, retaining
//! one implementation reference until base destruction deletes the wrapper.
//! The supported contract uses a nonstandard stream whose sparse
//! `iword`/`pword` nodes are runtime-owned. Destruction releases those nodes
//! exactly as the pinned `_Tidy` does, before the locale wrapper; standard-
//! stream registration, callback invocation, foreign or corrupted array
//! chains, wide stream operations and full locale semantics stay explicit
//! refusals.
//!
//! Every handler reads only its Microsoft x64 argument registers and guest
//! memory; none mutates CPU state, so volatile registers keep the values the
//! guest placed there.

use std::sync::{Arc, Mutex};

use super::ServicesState;
use super::msvc_ios_storage::Storage;
use super::msvc_locale::{Shared as LocaleShared, delete_locale, new_default_locale};
use crate::Win64Args;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, MemoryPermissions, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";

// Virtual-table data imports of the `basic_ios` family. These are the symbols
// the public Microsoft runtime exports as data and that any compiled guest
// needs bound before its first instruction runs. They were the first symbols
// named as unresolved by the session compatibility startup diagnostics.
const NARROW_VFTABLE: &str = "??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@";
const WIDE_VFTABLE: &str = "??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@";
const IOS_BASE_VFTABLE: &str = "??_7ios_base@std@@6B@";
/// Xenora-private module for virtual dispatch slots. A deleting destructor is
/// reached only through its virtual table, not as a runtime DLL export, so it
/// is deliberately not published under `msvcp140.dll`.
const VTABLE_MODULE: &str = "xenora_msvcp140_vtables.dll";
/// Public deleting-destructor slot names, mirroring the already-supported
/// `basic_ostream` deleting destructor in `msvc_ostream_lifecycle`.
const NARROW_DELETING_DTOR: &str = "??_G?$basic_ios@DU?$char_traits@D@std@@@std@@UEAAPEAXI@Z";
const WIDE_DELETING_DTOR: &str = "??_G?$basic_ios@_WU?$char_traits@_W@std@@@std@@UEAAPEAXI@Z";
const BASE_DELETING_DTOR: &str = "??_Gios_base@std@@UEAAPEAXI@Z";
/// One committed page holds one synthetic virtual table. The page is mapped
/// writable only while its cells are initialized, then made read-only so the
/// guest cannot mutate dispatch or reintroduce a type-information word.
const VTABLE_PAGE: usize = 0x1000;

/// Public x64 field offsets. The virtual-table word at offset 0 is guest
/// owned; Xenora never writes it. A u64 write at 16 covers state and exception
/// mask, at 24 covers flags and their reserved word, and at 88 covers the
/// narrow fill member and its padding. The wide lifecycle clears only the
/// fields before 88 and writes just the two-byte fill member.
const IOS_BASE_FIELDS: [u64; 8] = [8, 16, 24, 32, 40, 48, 56, 64];
const BASIC_IOS_FIELDS: [u64; 11] = [8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88];
const FMTFLAGS_DEFAULT: u64 = 0x0201; // skipws | dec
const PRECISION_DEFAULT: u64 = 6;
const FILL_DEFAULT: u64 = 0x20; // widen(' ') in the synthetic C locale
const BADBIT: u32 = 4;
/// Narrow and wide `basic_iostream` x64 layout: vbtable at 0, `_Chcount` at 8,
/// second vbtable at 16, a vtordisp word at 28, and the shared virtual
/// `basic_ios` subobject at 32. The virtual-table, vbtable and vtordisp words
/// remain guest owned; only the member data initialized by the Microsoft
/// constructor is written here.
const IOSTREAM_GCOUNT: u64 = 8;
const IOSTREAM_IOS: u64 = 32;
/// Standalone narrow `basic_istream` x64 layout: vbtable at 0, `_Chcount` at
/// 8, caller-owned padding and the vtordisp word at 16/20 and the single
/// virtual `basic_ios` subobject at 24. The pinned public Microsoft STL
/// istream header specifies `#pragma vtordisp(push, 2)`; a Microsoft x64
/// compiler emits a 120-byte object under that pragma. The virtual-table,
/// vbtable and vtordisp words remain guest owned.
const ISTREAM_GCOUNT: u64 = 8;
const ISTREAM_IOS: u64 = 24;

pub(super) fn input_ios(memory: &GuestMemory, stream: u64) -> Result<u64, ExitReason> {
    let table = memory.read_u64(stream).map_err(ExitReason::MemoryFault)?;
    let offset = memory
        .read_u32(field(table, 4)?)
        .map_err(ExitReason::MemoryFault)? as i32;
    if offset < ISTREAM_IOS as i32 || offset % 8 != 0 {
        return Err(ExitReason::ServiceAbiViolation);
    }
    field(stream, offset as u64)
}
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
/// Offset of the last `basic_ios` member, the fill character.
pub(super) const BASIC_IOS_LAST_FIELD: u64 = 88;

pub(super) fn field(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

/// Touch the last documented field so the complete object span is committed
/// before any service interprets the record.
fn validate(memory: &GuestMemory, object: u64, last: u64) -> Result<(), ExitReason> {
    memory
        .read_u64(field(object, last)?)
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

fn clear(memory: &mut GuestMemory, object: u64, fields: &[u64]) -> Result<(), ExitReason> {
    for offset in fields {
        memory
            .write_u64(field(object, *offset)?, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(())
}

fn construct_ios_base(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object, 64)?;
    clear(memory, object, &IOS_BASE_FIELDS)?;
    Ok(object)
}

fn construct_basic_ios(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object, 88)?;
    clear(memory, object, &BASIC_IOS_FIELDS)?;
    Ok(object)
}

pub(super) fn initialize(
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    standard: bool,
    wide_fill: bool,
    locale_state: &LocaleShared,
) -> Result<u64, ExitReason> {
    // `_Addstd` would own a global standard-stream slot; Xenora's std::cout
    // and std::clog are separate synthesized data imports, so refuse instead
    // of aliasing two different ownership models.
    if standard {
        return Err(LIMIT);
    }
    validate(memory, object, 88)?;
    // Allocate the wrapper and retain the classic implementation before
    // mutating the object so a heap failure leaves the record unchanged.
    let locale = new_default_locale(memory, locale_state)?;
    if wide_fill {
        // The wide fill member is only 16 bits; do not clear its padding.
        clear(
            memory,
            object,
            &BASIC_IOS_FIELDS[..BASIC_IOS_FIELDS.len() - 1],
        )?;
    } else {
        clear(memory, object, &BASIC_IOS_FIELDS)?;
    }
    for (offset, value) in [
        (24, FMTFLAGS_DEFAULT),
        (32, PRECISION_DEFAULT),
        (64, locale),
        (72, buffer),
    ] {
        memory
            .write_u64(field(object, offset)?, value)
            .map_err(ExitReason::MemoryFault)?;
    }
    if wide_fill {
        // Windows `wchar_t` is 16 bits. Only the `wchar_t` member is written;
        // the six trailing padding bytes stay guest owned.
        memory
            .write_u16(field(object, 88)?, FILL_DEFAULT as u16)
            .map_err(ExitReason::MemoryFault)?;
    } else {
        memory
            .write_u64(field(object, 88)?, FILL_DEFAULT)
            .map_err(ExitReason::MemoryFault)?;
    }
    if buffer == 0 {
        // `basic_ios::init` calls `setstate(badbit)` for a null streambuf.
        memory
            .write_u32(field(object, 16)?, BADBIT)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(object)
}

/// `_Ios_base_dtor` calls `_Tidy()` and releases the locale. The supported
/// contract never installs a standard-stream slot or callback list; refusing
/// their cleanup avoids inventing a guest callback or skipping an owned
/// allocation. The sparse array chain is validated and its runtime-owned
/// nodes are released exactly as `_Tidy` does, before the locale.
fn destroy_base(
    memory: &mut GuestMemory,
    storage: &Storage,
    object: u64,
) -> Result<u64, ExitReason> {
    validate(memory, object, 64)?;
    let standard = memory
        .read_u64(field(object, 8)?)
        .map_err(ExitReason::MemoryFault)?;
    let callbacks = memory
        .read_u64(field(object, 56)?)
        .map_err(ExitReason::MemoryFault)?;
    let locale = memory
        .read_u64(field(object, 64)?)
        .map_err(ExitReason::MemoryFault)?;
    if standard != 0 || callbacks != 0 {
        return Err(LIMIT);
    }
    // Validates the whole chain before releasing anything, so a foreign or
    // corrupted chain is still a refusal without mutation.
    storage.release_nodes(memory, object)?;
    if locale != 0 {
        delete_locale(memory, locale)?;
    }
    Ok(0)
}

pub(super) fn destroy_basic_ios(
    memory: &mut GuestMemory,
    storage: &Storage,
    object: u64,
) -> Result<u64, ExitReason> {
    validate(memory, object, 88)?;
    destroy_base(memory, storage, object)
}

/// The public `basic_istream(buffer, isstd)` constructor zeroes `_Chcount` and
/// calls `basic_ios::init(buffer, isstd)` once through its one virtual base.
/// A true `_Isstd` would claim a global standard-stream slot, which Xenora's
/// synthesized standard streams do not own; refuse before mutating the object.
/// The Microsoft x64 compiler passes a hidden trailing most-derived argument:
/// a zero value means inherited construction; resolve the caller-owned
/// vbtable in the bounded aligned forward-layout contract.
fn construct_basic_istream(
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    standard: bool,
    most_derived: bool,
    locale_state: &LocaleShared,
) -> Result<u64, ExitReason> {
    if standard {
        return Err(LIMIT);
    }
    // PHOENIX C: inherited narrow istream uses the caller's vbtable.
    // A complete object retains the existing standalone layout contract.
    let ios = if most_derived {
        validate(memory, object, ISTREAM_IOS + 88)?;
        field(object, ISTREAM_IOS)?
    } else {
        let table = memory.read_u64(object).map_err(ExitReason::MemoryFault)?;
        // Uninitialized/foreign vbtables remain a bounded refusal. Do not
        // substitute the standalone offset or write to guessed storage.
        let displacement = memory.read_u32(field(table, 4)?).map_err(|_| LIMIT)? as i32;
        if displacement < ISTREAM_IOS as i32 || displacement % 8 != 0 {
            return Err(LIMIT);
        }
        field(object, displacement as u64)?
    };
    let gcount = field(object, ISTREAM_GCOUNT)?;
    memory
        .validate_access(gcount, 8, "write")
        .map_err(ExitReason::MemoryFault)?;
    memory
        .validate_access(ios, 96, "write")
        .map_err(ExitReason::MemoryFault)?;
    initialize(memory, ios, buffer, false, false, locale_state)?;
    memory
        .write_u64(gcount, 0)
        .map_err(ExitReason::MemoryFault)?;
    if !most_derived && std::env::var_os("XENORA_FAULT_TRACE").is_some() {
        eprintln!("[phoenix-c-istream] object={object:#x} ios={ios:#x} buffer={buffer:#x}");
    }
    Ok(object)
}

/// The public `basic_istream` destructor body is empty: the pinned source
/// declares `~basic_istream() noexcept override {}` and the compiler-generated
/// virtual-base destructor sequences this empty body with destruction of the
/// one virtual `basic_ios` base. Performing base destruction here as well
/// would release the locale twice on the compiler-driven path.
fn destroy_basic_istream(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object, ISTREAM_IOS + 88)?;
    Ok(0)
}

/// `??_D`: the empty `~basic_istream` body followed by exactly one destruction
/// of the virtual `basic_ios` base, mirroring the sequencing the compiler
/// emits or imports for virtual-base destruction.
fn destroy_basic_istream_vbase(
    memory: &mut GuestMemory,
    storage: &Storage,
    object: u64,
) -> Result<u64, ExitReason> {
    validate(memory, object, ISTREAM_IOS + 88)?;
    destroy_basic_ios(memory, storage, field(object, ISTREAM_IOS)?)
}

/// `basic_iostream(buffer)` initializes the `basic_istream` `_Chcount` member
/// and the one shared `basic_ios` base through `basic_ios::init(buffer, false)`.
/// The second `basic_ostream` base is explicitly uninitialized by the source
/// constructor and adds no fields. The narrow and wide forms share these x64
/// offsets; the wide form writes only the 16-bit fill member. Virtual tables
/// stay guest owned.
fn construct_basic_iostream(
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    wide_fill: bool,
    locale_state: &LocaleShared,
) -> Result<u64, ExitReason> {
    validate(memory, object, IOSTREAM_IOS + 88)?;
    memory
        .write_u64(field(object, IOSTREAM_GCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    initialize(
        memory,
        field(object, IOSTREAM_IOS)?,
        buffer,
        false,
        wide_fill,
        locale_state,
    )?;
    Ok(object)
}

/// The public `basic_iostream` destructor is empty; the compiler-generated
/// base destruction releases the sparse nodes and the locale allocated
/// through `basic_ios::init`. Standard slots, callbacks and foreign or
/// corrupted array chains remain explicit refusals.
fn destroy_basic_iostream(
    memory: &mut GuestMemory,
    storage: &Storage,
    object: u64,
) -> Result<u64, ExitReason> {
    validate(memory, object, IOSTREAM_IOS + 88)?;
    destroy_base(memory, storage, field(object, IOSTREAM_IOS)?)
}

/// `rdbuf(new_buffer)`: answer the borrowed pointer, install the
/// replacement and run the `clear()` update - the state becomes badbit for a
/// null buffer and goodbit otherwise, replacing rather than merging exactly
/// as `basic_ios::clear()` specifies. An exception mask intersecting the new
/// state takes the explicit runtime boundary after the documented update,
/// where the full runtime would throw `ios_base::failure`.
fn rdbuf_replace(memory: &mut GuestMemory, ios: u64, buffer: u64) -> Result<u64, ExitReason> {
    let slot = field(ios, 72)?;
    let old = memory.read_u64(slot).map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(slot, buffer)
        .map_err(ExitReason::MemoryFault)?;
    let state: u32 = if buffer == 0 { BADBIT } else { 0 };
    memory
        .write_u32(field(ios, 16)?, state)
        .map_err(ExitReason::MemoryFault)?;
    let exceptions = memory
        .read_u32(field(ios, 20)?)
        .map_err(ExitReason::MemoryFault)?;
    if state & exceptions != 0 {
        return Err(LIMIT);
    }
    Ok(old)
}

/// Per-registry synthetic virtual-table cell. One cell per exported vftable
/// name; the lazy slot answers the same address for the lifetime of the
/// registry, which is the guest session's identity for that table.
type VtableSlot = Mutex<Option<u64>>;

/// Synthesize one read-only virtual table in guest memory and answer the
/// address of its first dispatch slot.
///
/// # Data-import contract
/// The guest receives `base + 8`, the address of virtual-function slot 0. The
/// preceding word is the type-information locator and is always zero: the
/// public runtime's `typeid` and `dynamic_cast` require a complete RTTI graph
/// that Xenora does not reproduce, so those operations are explicitly
/// unsupported rather than answered with a fabricated type.
///
/// # Storage contract
/// The page is mapped read-write while the cells are written, then protected
/// read-only with the same committed-range protection the CRT callback pages
/// use. Guest writes to the table therefore fault with a write-permission
/// violation; dispatch remains callable.
fn synthesize_vtable(
    slot: &VtableSlot,
    memory: &mut GuestMemory,
    entry: u64,
) -> Result<u64, MemoryError> {
    let mut guard = slot.lock().expect("Microsoft virtual table");
    if let Some(address) = *guard {
        return Ok(address);
    }
    let base = memory.map_virtual_allocation(0, VTABLE_PAGE, MemoryPermissions::READ_WRITE)?;
    memory.write_u64(base, 0)?;
    memory.write_u64(base + 8, entry)?;
    memory
        .protect_committed_range(
            base,
            base + VTABLE_PAGE as u64,
            MemoryPermissions::READ_ONLY,
        )
        .map_err(|_| MemoryError::AllocationFailed)?;
    let address = base + 8;
    *guard = Some(address);
    Ok(address)
}

/// Scalar deleting destructor reached through slot 0 of a `basic_ios` table.
/// Flag bit 0 releases the guest heap block after the documented base
/// destruction; any other bit is refused before any mutation.
fn dispatch_ios_delete(
    args: &Win64Args,
    memory: &mut GuestMemory,
    storage: &Storage,
) -> Result<u64, ExitReason> {
    if args.rdx & !1 != 0 {
        return Err(ExitReason::IllegalInstruction(0xFE));
    }
    destroy_basic_ios(memory, storage, args.rcx)?;
    if args.rdx & 1 != 0 && !memory.release_heap_allocation(PROCESS_HEAP, args.rcx) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            args.rcx,
        )));
    }
    Ok(args.rcx)
}

/// Scalar deleting destructor reached through slot 0 of the `ios_base` table.
fn dispatch_base_delete(
    args: &Win64Args,
    memory: &mut GuestMemory,
    storage: &Storage,
) -> Result<u64, ExitReason> {
    if args.rdx & !1 != 0 {
        return Err(ExitReason::IllegalInstruction(0xFE));
    }
    destroy_base(memory, storage, args.rcx)?;
    if args.rdx & 1 != 0 && !memory.release_heap_allocation(PROCESS_HEAP, args.rcx) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            args.rcx,
        )));
    }
    Ok(args.rcx)
}

/// Register the three `basic_ios` family virtual-table data imports together
/// with the private dispatch slots their first entry points at. Kept beside
/// the lifecycle services so the destructors are the same functions the
/// named exports call; no separate table mechanism is introduced.
pub(super) fn register_vftables(registry: &mut ImportRegistry, storage: &Arc<Storage>) {
    // Private dispatch slots. The guest only reaches them through the tables.
    let shared = Arc::clone(storage);
    registry.register_with_status(
        VTABLE_MODULE,
        NARROW_DELETING_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| dispatch_ios_delete(args, memory, &shared),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        VTABLE_MODULE,
        WIDE_DELETING_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| dispatch_ios_delete(args, memory, &shared),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        VTABLE_MODULE,
        BASE_DELETING_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| dispatch_base_delete(args, memory, &shared),
    );

    for (vftable, dispatch) in [
        (NARROW_VFTABLE, NARROW_DELETING_DTOR),
        (WIDE_VFTABLE, WIDE_DELETING_DTOR),
        (IOS_BASE_VFTABLE, BASE_DELETING_DTOR),
    ] {
        let index = registry
            .service_index(VTABLE_MODULE, dispatch)
            .expect("the virtual deleting destructor");
        let entry = registry.dynamic_trampolines().expose(index);
        let slot = VtableSlot::default();
        registry.register_data(MODULE, vftable, ServiceStatus::Partial, move |memory| {
            synthesize_vtable(&slot, memory, entry)
        });
    }
}

// ---- typed implementations, one per catalog handler ----

/// ios_base constructor: initialize the base subobject exactly as the
/// handwritten body did.
pub(super) fn ios_base_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    construct_ios_base(memory, object)
}

/// basic_ios constructors, both narrow and wide spellings.
pub(super) fn basic_ios_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    construct_basic_ios(memory, object)
}

/// basic_ios::init, binding the stream buffer through the shared locale state.
pub(super) fn basic_ios_init_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    noinit: u64,
) -> Result<u64, ExitReason> {
    initialize(
        memory,
        object,
        buffer,
        noinit != 0,
        false,
        &state.msvc_locale_shared,
    )
}

/// ios_base destructor: release the sparse storage nodes exactly as the
/// handwritten body did.
pub(super) fn ios_base_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    destroy_base(memory, &state.msvc_ios_storage, object)
}

/// basic_ios destructors, both narrow and wide spellings.
pub(super) fn basic_ios_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    destroy_basic_ios(memory, &state.msvc_ios_storage, object)
}

/// basic_istream constructor, with the initialization and virtual-base flags
/// the public constructor form carries.
pub(super) fn basic_istream_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    noinit: u64,
    vbase: u64,
) -> Result<u64, ExitReason> {
    construct_basic_istream(
        memory,
        object,
        buffer,
        noinit as u8 != 0,
        vbase as u32 != 0,
        &state.msvc_locale_shared,
    )
}

/// basic_istream destructor.
pub(super) fn basic_istream_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    destroy_basic_istream(memory, object)
}

/// basic_istream virtual-base destructor, releasing the sparse storage.
pub(super) fn basic_istream_vbase_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    destroy_basic_istream_vbase(memory, &state.msvc_ios_storage, object)
}

/// basic_iostream constructor, narrow spelling. The hidden MS x64
/// most-derived argument mirrors the wide spelling: nonzero retains
/// the complete-object contract (ios subobject at +32); zero is a
/// base-subobject construction whose shared ios offset the caller-
/// owned vbtables resolve (a live title's derived stream object
/// carries its ios subobject at +0x98, not +32 — writing +32 leaves
/// the guest's rdbuf/locale fields zero and it faults on first use).
pub(super) fn basic_iostream_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    most_derived: u64,
) -> Result<u64, ExitReason> {
    if most_derived as u32 != 0 {
        return construct_basic_iostream(memory, object, buffer, false, &state.msvc_locale_shared);
    }
    // Hidden-arg zero is ambiguous: genuine base constructions carry
    // sane agreeing vbtable displacements, while complete-object
    // callers that declare only (this, buffer) leave the register
    // unset. Resolution success (both displacements sane and
    // agreeing) is strong evidence of the base shape; on any
    // resolution failure fall back to the complete-object layout
    // instead of faulting on a pattern-filled vbtable word.
    let Ok(ios) = iostream_base(memory, object) else {
        return construct_basic_iostream(memory, object, buffer, false, &state.msvc_locale_shared);
    };
    memory
        .read_u64(field(object, IOSTREAM_GCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    initialize(memory, ios, buffer, false, false, &state.msvc_locale_shared)?;
    memory
        .write_u64(field(object, IOSTREAM_GCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(object)
}

/// basic_iostream constructor, wide spelling.
// PHOENIX XCIV: resolve the caller-owned iostream virtual base (wide
// spelling first; the narrow spelling shares the same resolution).
// The hidden MS x64 constructor argument is a 32-bit integer. A zero
// identifies a base-subobject construction, whose vbtables the caller owns.
fn iostream_base(memory: &GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let first = memory.read_u64(object).map_err(ExitReason::MemoryFault)?;
    let second_base = field(object, 16)?;
    let second = memory
        .read_u64(second_base)
        .map_err(ExitReason::MemoryFault)?;
    let first_disp = memory
        .read_u32(field(first, 4)?)
        .map_err(ExitReason::MemoryFault)? as i32;
    let second_disp = memory
        .read_u32(field(second, 4)?)
        .map_err(ExitReason::MemoryFault)? as i32;
    // This bounded model supports the normal forward, aligned virtual-base
    // layout, with both the istream and ostream vbtable agreeing. Never
    // turn an invalid table into a standalone layout or guess a displacement.
    if first_disp < IOSTREAM_IOS as i32
        || first_disp % 8 != 0
        || i64::from(first_disp) != 16 + i64::from(second_disp)
    {
        return Err(LIMIT);
    }
    let ios = field(object, first_disp as u64)?;
    validate(memory, ios, BASIC_IOS_LAST_FIELD)?;
    Ok(ios)
}

pub(super) fn wide_basic_iostream_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    most_derived: u64,
) -> Result<u64, ExitReason> {
    if most_derived as u32 != 0 {
        // Retain the existing bounded complete-object contract.
        return construct_basic_iostream(memory, object, buffer, true, &state.msvc_locale_shared);
    }
    let ios = iostream_base(memory, object)?;
    // Validate the gcount location before allocating/initializing the base.
    memory
        .read_u64(field(object, IOSTREAM_GCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    initialize(memory, ios, buffer, false, true, &state.msvc_locale_shared)?;
    memory
        .write_u64(field(object, IOSTREAM_GCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(object)
}

/// basic_iostream destructors, both narrow and wide spellings.
pub(super) fn basic_iostream_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    // Adjusted base entry (Microsoft x64 vtordisp(32) ABI, mirroring
    // the wide spelling): `this` arrives at complete-object+32 and
    // the shared virtual basic_ios destroys separately through its
    // own entry, so a resolving candidate is a validated no-op here.
    // Unresolvable candidates keep the complete-object contract.
    if let Some(candidate) = object.checked_sub(IOSTREAM_IOS)
        && let Ok(ios) = iostream_base(memory, candidate)
    {
        memory
            .read_u64(field(ios, 64)?)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(0);
    }
    destroy_basic_iostream(memory, &state.msvc_ios_storage, object)
}

// PHOENIX XCIX: adjusted wide iostream base destructor.
// Under the Microsoft x64 vtordisp(2) ABI, the ordinary ??1 entry for this
// virtual-base class receives this adjusted by its standalone virtual-base
// offset (32). The caller owns destruction of the shared virtual basic_ios.
// The public iostream/istream/ostream destructor bodies own no other data.
// Keep the historical complete-object synthetic fixture contract by default.
fn wide_iostream_base_dtor(memory: &GuestMemory, adjusted: u64) -> Result<u64, ExitReason> {
    let object = adjusted.checked_sub(IOSTREAM_IOS).ok_or(LIMIT)?;
    let ios = iostream_base(memory, object)?;
    // Refuse unrelated/unreadable objects instead of falling back to cleanup
    // at an invented offset. The separate basic_ios dtor owns the locale.
    memory
        .read_u64(field(ios, 64)?)
        .map_err(ExitReason::MemoryFault)?;
    if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
        eprintln!(
            "[xcix-iostream-dtor] adjusted={adjusted:#x} object={object:#x} ios={ios:#x} mode=base-only"
        );
    }
    Ok(0)
}

pub(super) fn wide_basic_iostream_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    if std::env::var_os("XENORA_MSVC_IOSTREAM_DTOR_ABI").as_deref()
        == Some(std::ffi::OsStr::new("base"))
    {
        return wide_iostream_base_dtor(memory, object);
    }
    destroy_basic_iostream(memory, &state.msvc_ios_storage, object)
}

/// rdbuf query: the stream buffer pointer field.
pub(super) fn rdbuf_get_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    memory
        .read_u64(field(object, 72)?)
        .map_err(ExitReason::MemoryFault)
}

/// rdbuf replacement, answering the previous buffer.
pub(super) fn rdbuf_set_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    rdbuf_replace(memory, object, buffer)
}

/// set_rdbuf: overwrite the stream buffer pointer field.
pub(super) fn set_rdbuf_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    memory
        .write_u64(field(object, 72)?, buffer)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;

    fn args(rcx: u64, rdx: u64) -> Win64Args {
        let mut cpu = CpuState::new(0, 0);
        cpu.set(Register::Rcx, rcx);
        cpu.set(Register::Rdx, rdx);
        Win64Args::new(&cpu)
    }

    #[test]
    fn vftable_is_stable_read_only_and_reports_no_rtti() {
        let slot = VtableSlot::default();
        let mut memory = GuestMemory::new();
        let address = synthesize_vtable(&slot, &mut memory, 0x1234).unwrap();
        // Type-information locator is zero: typeid/dynamic_cast are refused.
        assert_eq!(memory.read_u64(address - 8).unwrap(), 0);
        assert_eq!(memory.read_u64(address).unwrap(), 0x1234);
        // A second synthesis answers the same cell without reallocating.
        assert_eq!(
            synthesize_vtable(&slot, &mut memory, 0x9999).unwrap(),
            address
        );
        // The page is read-only to the guest after initialization.
        assert!(matches!(
            memory.write_u64(address, 0),
            Err(MemoryError::PermissionViolation {
                required: "write",
                ..
            })
        ));
    }

    #[test]
    fn vftable_state_is_isolated_per_registry() {
        // Distinct exported tables within one session never alias one another.
        let mut registry = ImportRegistry::new();
        register_vftables(&mut registry, &Storage::new());
        let mut memory = GuestMemory::new();
        let mut bound = Vec::new();
        for symbol in [NARROW_VFTABLE, WIDE_VFTABLE, IOS_BASE_VFTABLE] {
            let slot = memory.map_heap_allocation(PROCESS_HEAP, 8).unwrap();
            registry
                .bind_slot(
                    MODULE,
                    &ImportName::Name(symbol.to_owned()),
                    slot,
                    &mut memory,
                )
                .unwrap();
            bound.push(memory.read_u64(slot).unwrap());
        }
        assert_eq!(bound.len(), 3);
        for (i, first) in bound.iter().enumerate() {
            for second in bound.iter().skip(i + 1) {
                assert_ne!(first, second);
            }
        }

        // A fresh registry and guest memory keep their own slot: synthesizing
        // with a different dispatch entry in the second session does not
        // overwrite the first session's table, even when the deterministic
        // allocator chooses the same guest address for both.
        let first_slot = VtableSlot::default();
        let second_slot = VtableSlot::default();
        let mut first_mem = GuestMemory::new();
        let mut second_mem = GuestMemory::new();
        let first = synthesize_vtable(&first_slot, &mut first_mem, 0x1111).unwrap();
        let second = synthesize_vtable(&second_slot, &mut second_mem, 0x2222).unwrap();
        assert_eq!(first_mem.read_u64(first).unwrap(), 0x1111);
        assert_eq!(second_mem.read_u64(second).unwrap(), 0x2222);
        assert_eq!(
            synthesize_vtable(&first_slot, &mut first_mem, 0x3333).unwrap(),
            first
        );
        assert_eq!(
            synthesize_vtable(&second_slot, &mut second_mem, 0x4444).unwrap(),
            second
        );
        assert_eq!(first_mem.read_u64(first).unwrap(), 0x1111);
        assert_eq!(second_mem.read_u64(second).unwrap(), 0x2222);
    }

    #[test]
    fn all_three_vftable_data_imports_resolve() {
        let mut registry = ImportRegistry::new();
        register_vftables(&mut registry, &Storage::new());
        for symbol in [NARROW_VFTABLE, WIDE_VFTABLE, IOS_BASE_VFTABLE] {
            assert!(
                registry.has_binding(MODULE, symbol),
                "{symbol} must resolve"
            );
            assert!(
                registry.binding(MODULE, symbol).unwrap().data_import,
                "{symbol} must bind as data"
            );
        }
    }

    #[test]
    fn slot_zero_dispatches_to_the_ios_destructor() {
        let storage = Storage::new();
        let locale = super::super::msvc_locale::shared_state();
        let mut memory = GuestMemory::new();
        let object = memory.map_heap_allocation(PROCESS_HEAP, 96).unwrap();
        initialize(&mut memory, object, 0, false, false, &locale).unwrap();
        let wrapper = memory.read_u64(field(object, 64).unwrap()).unwrap();
        assert!(memory.heap_allocation_size(PROCESS_HEAP, wrapper).is_some());

        // flags = 0: destroy the base but keep the caller's heap block.
        dispatch_ios_delete(&args(object, 0), &mut memory, &storage).unwrap();
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, wrapper), None);
        assert!(memory.heap_allocation_size(PROCESS_HEAP, object).is_some());

        // flags = 1: destroy and release the object's own heap block.
        initialize(&mut memory, object, 0, false, false, &locale).unwrap();
        dispatch_ios_delete(&args(object, 1), &mut memory, &storage).unwrap();
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, object), None);
    }

    #[test]
    fn unsupported_delete_flags_are_refused_before_mutation() {
        let storage = Storage::new();
        let locale = super::super::msvc_locale::shared_state();
        let mut memory = GuestMemory::new();
        let object = memory.map_heap_allocation(PROCESS_HEAP, 96).unwrap();
        initialize(&mut memory, object, 0, false, false, &locale).unwrap();
        assert_eq!(
            dispatch_ios_delete(&args(object, 2), &mut memory, &storage),
            Err(ExitReason::IllegalInstruction(0xFE))
        );
        assert!(memory.heap_allocation_size(PROCESS_HEAP, object).is_some());
    }
}
