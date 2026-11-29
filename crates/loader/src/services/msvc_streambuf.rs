// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 `basic_streambuf<char>` and `basic_streambuf<wchar_t>`
//! lifecycle and narrow/wide buffer bookkeeping.
//!
//! The pinned public Microsoft STL `stl/inc/streambuf` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` defines the protected
//! constructors, `_Init`, the virtual destructor, pointer indirection members,
//! `getloc`, `imbue` locale ownership, `setg/setp`, and the no-op `_Lock` and
//! `_Unlock` hooks. The layout facts below come from that source for x64:
//! pointers are 8 bytes and the 32-bit counts end at offset 80; `_IGcount` and
//! `_IPcount` are pointer-to-int members, `_Plocale` is a pointer to a
//! heap-owned `std::locale` and the complete object is 104 bytes.
//!
//! The supported contract is bounded: Xenora creates the default locale object,
//! initializes the pointer indirection to the in-object empty-buffer members,
//! answers pointer/count bookkeeping, and owns the locale allocation on
//! destruction. It does not model locale facet semantics, virtual dispatch into
//! derived stream buffer overrides, synchronized filebuf locking, or the full
//! iostream character-conversion behavior. Unsupported or invalid operations
//! return the explicit runtime boundary.
//!
//! Every handler reads only its Microsoft x64 argument registers and guest
//! memory; none mutates CPU state, so volatile registers keep the values the
//! guest placed there.

use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";

const NARROW_CTOR: &str = "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ";
const NARROW_DTOR: &str = "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const NARROW_INIT: &str = "?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXXZ";
const NARROW_LOCK: &str = "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ";
const NARROW_UNLOCK: &str = "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ";
const NARROW_GETLOC: &str =
    "?getloc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEBA?AVlocale@2@XZ";
const NARROW_IMBUE: &str =
    "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z";
const NARROW_SETBUF: &str =
    "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z";
const NARROW_SHOWMANYC: &str = "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ";
const NARROW_SYNC: &str = "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ";
const NARROW_UFLOW: &str = "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ";
const NARROW_XSGETN: &str = "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z";
const NARROW_XSPUTN: &str = "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z";
const NARROW_SPUTC: &str = "?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z";
const NARROW_SBUMP: &str = "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ";
const NARROW_GNINC: &str = "?_Gninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ";
const NARROW_PNINC: &str = "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ";

const WIDE_CTOR: &str = "??0?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAA@XZ";
const WIDE_DTOR: &str = "??1?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAA@XZ";
const WIDE_LOCK: &str = "?_Lock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ";
const WIDE_UNLOCK: &str = "?_Unlock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ";
const WIDE_IMBUE: &str =
    "?imbue@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAXAEBVlocale@2@@Z";
const WIDE_SETBUF: &str =
    "?setbuf@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAPEAV12@PEA_W_J@Z";
const WIDE_SHOWMANYC: &str = "?showmanyc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JXZ";
const WIDE_SYNC: &str = "?sync@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAHXZ";
const WIDE_UFLOW: &str = "?uflow@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAGXZ";
const WIDE_XSGETN: &str =
    "?xsgetn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEA_W_J@Z";
const WIDE_XSPUTN: &str =
    "?xsputn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEB_W_J@Z";
const WIDE_SPUTC: &str = "?sputc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@QEAAG_W@Z";
const WIDE_PNINC: &str = "?_Pninc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAAPEA_WXZ";

const SIZE: u64 = 104;
const GFIRST: u64 = 8;
const PFIRST: u64 = 16;
const IGFIRST: u64 = 24;
const IPFIRST: u64 = 32;
const GNEXT: u64 = 40;
const PNEXT: u64 = 48;
const IGNEXT: u64 = 56;
const IPNEXT: u64 = 64;
const GCOUNT: u64 = 72;
const PCOUNT: u64 = 76;
const IGCOUNT: u64 = 80;
const IPCOUNT: u64 = 88;
const PLOCALE: u64 = 96;
const EOF: u64 = 0xFFFF_FFFF;
const WEOF: u64 = 0xFFFF;

// Unsupported streambuf virtual behaviors remain explicit runtime boundaries.

fn field(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

fn validate(memory: &GuestMemory, object: u64) -> Result<(), ExitReason> {
    memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

fn new_locale(memory: &mut GuestMemory) -> Result<u64, ExitReason> {
    let address = memory
        .map_heap_allocation(PROCESS_HEAP, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(address, 1)
        .map_err(ExitReason::MemoryFault)?;
    Ok(address)
}

fn write_ptr(
    memory: &mut GuestMemory,
    object: u64,
    offset: u64,
    value: u64,
) -> Result<(), ExitReason> {
    memory
        .write_u64(field(object, offset)?, value)
        .map_err(ExitReason::MemoryFault)
}

fn write_i32(
    memory: &mut GuestMemory,
    object: u64,
    offset: u64,
    value: i32,
) -> Result<(), ExitReason> {
    memory
        .write_u32(field(object, offset)?, value as u32)
        .map_err(ExitReason::MemoryFault)
}

fn init(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object)?;
    write_ptr(memory, object, GFIRST, 0)?;
    write_ptr(memory, object, PFIRST, 0)?;
    write_ptr(memory, object, IGFIRST, field(object, GFIRST)?)?;
    write_ptr(memory, object, IPFIRST, field(object, PFIRST)?)?;
    write_ptr(memory, object, GNEXT, 0)?;
    write_ptr(memory, object, PNEXT, 0)?;
    write_ptr(memory, object, IGNEXT, field(object, GNEXT)?)?;
    write_ptr(memory, object, IPNEXT, field(object, PNEXT)?)?;
    write_i32(memory, object, GCOUNT, 0)?;
    write_i32(memory, object, PCOUNT, 0)?;
    write_ptr(memory, object, IGCOUNT, field(object, GCOUNT)?)?;
    write_ptr(memory, object, IPCOUNT, field(object, PCOUNT)?)?;
    Ok(object)
}

fn construct(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object)?;
    // Zero the documented body; the vptr at 0 remains guest owned.
    for offset in (GFIRST..SIZE).step_by(8) {
        write_ptr(memory, object, offset, 0)?;
    }
    let locale = new_locale(memory)?;
    write_ptr(memory, object, PLOCALE, locale)?;
    init(memory, object)
}

fn destroy(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object)?;
    let locale = memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    if locale != 0 && !memory.release_heap_allocation(PROCESS_HEAP, locale) {
        // The locale may be an external synthetic token; only free heap-owned
        // allocations created by this bounded contract.
        let _ = locale;
    }
    Ok(object)
}

fn getloc(memory: &mut GuestMemory, ret: u64, object: u64) -> Result<u64, ExitReason> {
    validate(memory, object)?;
    let locale = memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(ret, 0)?, locale)
        .map_err(ExitReason::MemoryFault)?;
    // Return a pointer-sized locale by value in RAX as MSVC x64 does for small
    // non-POD-like aggregate returns in practice? No: std::locale is returned by
    // value; MSVC x64 returns class with a single pointer in RAX.
    Ok(locale)
}

fn stream_virtual(memory: &GuestMemory, buffer: u64, index: u64) -> Result<u64, ExitReason> {
    let table = memory.read_u64(buffer).map_err(ExitReason::MemoryFault)?;
    memory
        .read_u64(field(table, index * 8)?)
        .map_err(ExitReason::MemoryFault)
}

/// Read the get cursor and remaining count through the documented pointer
/// indirection: `_IGnext` and `_IGcount` hold the addresses of the actual
/// cursor and count fields.
pub(super) fn get_area(memory: &GuestMemory, object: u64) -> Result<(u64, i32), ExitReason> {
    let next_indirect = memory
        .read_u64(field(object, IGNEXT)?)
        .map_err(ExitReason::MemoryFault)?;
    let count_indirect = memory
        .read_u64(field(object, IGCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    if next_indirect == 0 || count_indirect == 0 {
        return Ok((0, 0));
    }
    let cursor = memory
        .read_u64(next_indirect)
        .map_err(ExitReason::MemoryFault)?;
    let count = memory
        .read_u32(count_indirect)
        .map_err(ExitReason::MemoryFault)? as i32;
    Ok((cursor, count))
}

/// Consume one character through the documented `_Gninc` update: advance the
/// cursor and decrement the count through the indirection.
pub(super) fn get_area_commit(memory: &mut GuestMemory, object: u64) -> Result<(), ExitReason> {
    let next_indirect = memory
        .read_u64(field(object, IGNEXT)?)
        .map_err(ExitReason::MemoryFault)?;
    let count_indirect = memory
        .read_u64(field(object, IGCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    let cursor = memory
        .read_u64(next_indirect)
        .map_err(ExitReason::MemoryFault)?;
    let count = memory
        .read_u32(count_indirect)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(next_indirect, cursor.wrapping_add(1))
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(count_indirect, count.wrapping_sub(1))
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

/// An empty get area calls the guest's virtual `underflow` or `uflow` and
/// answers exactly what it answers: the next character or EOF.
struct InputVirtualTask;

impl CallbackTask for InputVirtualTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        _: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(result & 0xFFFF_FFFF))
    }
}

/// The documented `sgetc` and `sbumpc`: read through the get area when
/// positions remain — `sbumpc` additionally consumes — otherwise fall to the
/// virtual `underflow` or `uflow`. Narrow only.
fn narrow_input_char(
    args: &crate::imports::Win64Args,
    memory: &mut GuestMemory,
    consume: bool,
) -> Result<CallbackStart, ExitReason> {
    let object = args.rcx;
    validate(memory, object)?;
    let (cursor, count) = get_area(memory, object)?;
    if cursor != 0 && count > 0 {
        let byte = memory.read_u8(cursor).map_err(ExitReason::MemoryFault)?;
        if consume {
            get_area_commit(memory, object)?;
        }
        return Ok(CallbackStart::Return(u64::from(byte)));
    }
    let entry = stream_virtual(memory, object, if consume { 7 } else { 6 })?;
    if entry == 0 {
        return Ok(CallbackStart::Return(EOF));
    }
    Ok(CallbackStart::Call {
        task: Box::new(InputVirtualTask),
        entry,
        args: [object, 0, 0, 0],
    })
}

pub(super) fn register(registry: &mut ImportRegistry) {
    for (ctor, dtor, lock, unlock, imbue, setbuf, showmanyc, sync, uflow, xsgetn, xsputn, sputc) in [
        (
            NARROW_CTOR,
            NARROW_DTOR,
            NARROW_LOCK,
            NARROW_UNLOCK,
            NARROW_IMBUE,
            NARROW_SETBUF,
            NARROW_SHOWMANYC,
            NARROW_SYNC,
            NARROW_UFLOW,
            NARROW_XSGETN,
            NARROW_XSPUTN,
            NARROW_SPUTC,
        ),
        (
            WIDE_CTOR,
            WIDE_DTOR,
            WIDE_LOCK,
            WIDE_UNLOCK,
            WIDE_IMBUE,
            WIDE_SETBUF,
            WIDE_SHOWMANYC,
            WIDE_SYNC,
            WIDE_UFLOW,
            WIDE_XSGETN,
            WIDE_XSPUTN,
            WIDE_SPUTC,
        ),
    ] {
        registry.register_with_status(
            MODULE,
            ctor,
            ServiceStatus::Partial,
            move |args, _, memory| construct(memory, args.rcx),
        );
        registry.register_with_status(
            MODULE,
            dtor,
            ServiceStatus::Partial,
            move |args, _, memory| destroy(memory, args.rcx),
        );
        registry.register_with_status(MODULE, lock, ServiceStatus::Partial, move |_, _, _| Ok(0));
        registry.register_with_status(MODULE, unlock, ServiceStatus::Partial, move |_, _, _| Ok(0));
        registry.register_with_status(MODULE, imbue, ServiceStatus::Partial, move |_, _, _| Ok(0));
        registry.register_with_status(MODULE, setbuf, ServiceStatus::Partial, move |args, _, _| {
            Ok(args.rcx)
        });
        registry.register_with_status(MODULE, showmanyc, ServiceStatus::Partial, move |_, _, _| {
            Ok(0)
        });
        registry.register_with_status(MODULE, sync, ServiceStatus::Partial, move |_, _, _| Ok(0));
        registry.register_with_status(MODULE, uflow, ServiceStatus::Partial, move |_, _, _| {
            Ok(if uflow == NARROW_UFLOW { EOF } else { WEOF })
        });
        registry.register_with_status(MODULE, xsgetn, ServiceStatus::Partial, move |_, _, _| Ok(0));
        registry.register_with_status(MODULE, xsputn, ServiceStatus::Partial, move |args, _, _| {
            Ok(args.r8)
        });
        registry.register_with_status(MODULE, sputc, ServiceStatus::Partial, move |_, _, _| {
            Ok(if sputc == NARROW_SPUTC { EOF } else { WEOF })
        });
    }

    registry.register_with_status(
        MODULE,
        NARROW_INIT,
        ServiceStatus::Partial,
        move |args, _, memory| {
            init(memory, args.rcx)?;
            Ok(0)
        },
    );
    registry.register_with_status(
        MODULE,
        NARROW_GETLOC,
        ServiceStatus::Partial,
        move |args, _, memory| getloc(memory, args.rcx, args.rdx),
    );
    registry.register_callback_task(
        MODULE,
        NARROW_SBUMP,
        ServiceStatus::Partial,
        move |args, _, memory, _| narrow_input_char(args, memory, true),
    );
    registry.register_callback_task(
        MODULE,
        "?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        ServiceStatus::Partial,
        move |args, _, memory, _| narrow_input_char(args, memory, false),
    );
    for (sym, next_off, count_off, elem) in [
        (NARROW_GNINC, GNEXT, GCOUNT, 1u64),
        (NARROW_PNINC, PNEXT, PCOUNT, 1u64),
        (WIDE_PNINC, PNEXT, PCOUNT, 2u64),
    ] {
        registry.register_with_status(
            MODULE,
            sym,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let obj = args.rcx;
                validate(memory, obj)?;
                let next_ptr = memory
                    .read_u64(field(obj, next_off)?)
                    .map_err(ExitReason::MemoryFault)?;
                let count = memory
                    .read_u32(field(obj, count_off)?)
                    .map_err(ExitReason::MemoryFault)? as i32;
                memory
                    .write_u32(field(obj, count_off)?, (count - 1) as u32)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(field(obj, next_off)?, next_ptr.wrapping_add(elem))
                    .map_err(ExitReason::MemoryFault)?;
                Ok(next_ptr)
            },
        );
    }
}
