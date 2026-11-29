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

use std::sync::Arc;

use super::msvc_ios_storage::Storage;
use super::msvc_locale::{Shared as LocaleShared, delete_locale, new_default_locale};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};

const MODULE: &str = "msvcp140.dll";
const BASIC_IOS_CTOR: &str = "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ";
const BASIC_IOS_DTOR: &str = "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const WIDE_BASIC_IOS_CTOR: &str = "??0?$basic_ios@_WU?$char_traits@_W@std@@@std@@IEAA@XZ";
const WIDE_BASIC_IOS_DTOR: &str = "??1?$basic_ios@_WU?$char_traits@_W@std@@@std@@UEAA@XZ";
const BASIC_IOS_INIT: &str = "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z";
const BASIC_ISTREAM_CTOR: &str = "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z";
const BASIC_ISTREAM_DTOR: &str = "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const BASIC_IOSTREAM_CTOR: &str = "??0?$basic_iostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@@Z";
const BASIC_IOSTREAM_DTOR: &str = "??1?$basic_iostream@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const WIDE_BASIC_IOSTREAM_CTOR: &str = "??0?$basic_iostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@@Z";
const WIDE_BASIC_IOSTREAM_DTOR: &str = "??1?$basic_iostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ";
const IOS_BASE_CTOR: &str = "??0ios_base@std@@IEAA@XZ";
const IOS_BASE_DTOR: &str = "??1ios_base@std@@UEAA@XZ";
const RDBUF_GET: &str = "?rdbuf@?$basic_ios@DU?$char_traits@D@std@@@std@@QEBAPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@XZ";
const RDBUF_SET: &str = "?rdbuf@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@PEAV32@@Z";
const SET_RDBUF: &str = "?set_rdbuf@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@@Z";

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
/// a zero value means the object is being inherited into a further-derived
/// stream, whose construction vtables and shared-base ownership stay explicit
/// refusals here.
fn construct_basic_istream(
    memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    standard: bool,
    most_derived: bool,
    locale_state: &LocaleShared,
) -> Result<u64, ExitReason> {
    if standard || !most_derived {
        return Err(LIMIT);
    }
    validate(memory, object, ISTREAM_IOS + 88)?;
    memory
        .write_u64(field(object, ISTREAM_GCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    initialize(
        memory,
        field(object, ISTREAM_IOS)?,
        buffer,
        false,
        false,
        locale_state,
    )?;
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

pub(super) fn register(
    registry: &mut ImportRegistry,
    locale_state: LocaleShared,
    storage: &Arc<Storage>,
) {
    registry.register_with_status(
        MODULE,
        IOS_BASE_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| construct_ios_base(memory, args.rcx),
    );
    registry.register_with_status(
        MODULE,
        BASIC_IOS_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| construct_basic_ios(memory, args.rcx),
    );
    let shared = Arc::clone(&locale_state);
    registry.register_with_status(
        MODULE,
        BASIC_IOS_INIT,
        ServiceStatus::Partial,
        move |args, _, memory| initialize(memory, args.rcx, args.rdx, args.r8 != 0, false, &shared),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        IOS_BASE_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_base(memory, &shared, args.rcx),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        BASIC_IOS_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_basic_ios(memory, &shared, args.rcx),
    );
    registry.register_with_status(
        MODULE,
        WIDE_BASIC_IOS_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| construct_basic_ios(memory, args.rcx),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        WIDE_BASIC_IOS_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_basic_ios(memory, &shared, args.rcx),
    );
    let shared = Arc::clone(&locale_state);
    registry.register_with_status(
        MODULE,
        BASIC_ISTREAM_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| {
            construct_basic_istream(
                memory,
                args.rcx,
                args.rdx,
                args.r8 != 0,
                args.r9 != 0,
                &shared,
            )
        },
    );
    registry.register_with_status(
        MODULE,
        BASIC_ISTREAM_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_basic_istream(memory, args.rcx),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        "??_D?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAXXZ",
        ServiceStatus::Partial,
        move |args, _, memory| destroy_basic_istream_vbase(memory, &shared, args.rcx),
    );
    let shared = Arc::clone(&locale_state);
    registry.register_with_status(
        MODULE,
        BASIC_IOSTREAM_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| construct_basic_iostream(memory, args.rcx, args.rdx, false, &shared),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        BASIC_IOSTREAM_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_basic_iostream(memory, &shared, args.rcx),
    );
    let shared = Arc::clone(&locale_state);
    registry.register_with_status(
        MODULE,
        WIDE_BASIC_IOSTREAM_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| construct_basic_iostream(memory, args.rcx, args.rdx, true, &shared),
    );
    let shared = Arc::clone(storage);
    registry.register_with_status(
        MODULE,
        WIDE_BASIC_IOSTREAM_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| destroy_basic_iostream(memory, &shared, args.rcx),
    );
    // The narrow buffer accessors. `rdbuf()` answers the borrowed pointer,
    // `rdbuf(new)` runs the replacement with the documented `clear()` update
    // and `set_rdbuf` changes the pointer silently.
    registry.register_with_status(
        MODULE,
        RDBUF_GET,
        ServiceStatus::Partial,
        move |args, _, memory| {
            memory
                .read_u64(field(args.rcx, 72)?)
                .map_err(ExitReason::MemoryFault)
        },
    );
    registry.register_with_status(
        MODULE,
        RDBUF_SET,
        ServiceStatus::Partial,
        move |args, _, memory| rdbuf_replace(memory, args.rcx, args.rdx),
    );
    registry.register_with_status(
        MODULE,
        SET_RDBUF,
        ServiceStatus::Partial,
        move |args, _, memory| {
            memory
                .write_u64(field(args.rcx, 72)?, args.rdx)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );
}
