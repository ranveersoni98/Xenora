// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 narrow `basic_streambuf<char>` lifetime and buffer
//! ranges.
//!
//! The pinned public Microsoft STL `stl/inc/streambuf` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` defines the layout and the
//! algorithms implemented here. The object is 104 bytes in the Microsoft x64
//! ABI as clang emits it for original callers. After the virtual-table pointer
//! the first and next element pointers interleave with the six indirect range
//! pointers, followed by the two 32-bit remaining counts, the two indirect
//! count pointers and the owned `locale*`. The default `_Init()` points the six
//! range pointers at the object's own fields and installs empty get and put ranges.
//! The constructor owns `_Plocale(new locale)` and the destructor performs
//! `delete _Plocale`. The locale operations reuse the classic-locale runtime
//! from `msvc_locale`; named locales, facet queries, copying stream buffers
//! and C++ exceptions remain outside this slice.
//!
//! The virtual-table order is the public declaration order measured in an
//! original clang object: slot 0 deleting destructor, then `_Lock`, `_Unlock`,
//! `overflow`, `pbackfail`, `showmanyc`, `underflow`, `uflow`, `xsgetn`,
//! `xsputn`, `seekoff`, `seekpos`, `setbuf`, `sync` and `imbue`. `uflow`,
//! `xsgetn` and `xsputn` use the guest object's virtual table again, so they
//! are callback services rather than direct host calls.

use std::sync::{Arc, Mutex};

use super::msvc_ios_lifecycle::field;
use super::msvc_locale::{Shared as LocaleShared, delete_locale, new_default_locale};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";
const VTABLE_MODULE: &str = "xenora_msvcp140_vtables.dll";
const CTOR: &str = "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ";
const DTOR: &str = "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const DELETING_DTOR: &str = "??_G?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAPEAXI@Z";
const INIT: &str = "?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXXZ";
const INIT_FIELDS: &str =
    "?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXPEAPEAD0PEAH001@Z";
const EBACK: &str = "?eback@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ";
const GPTR: &str = "?gptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ";
const PBASE: &str = "?pbase@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ";
const PPTR: &str = "?pptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ";
const EGPTR: &str = "?egptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ";
const EPPTR: &str = "?epptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ";
const GBUMP: &str = "?gbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z";
const PBUMP: &str = "?pbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z";
const SETG: &str = "?setg@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXPEAD00@Z";
const SETP2: &str = "?setp@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXPEAD0@Z";
const SETP3: &str = "?setp@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXPEAD00@Z";
const GNDEC: &str = "?_Gndec@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ";
const GNINC: &str = "?_Gninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ";
const GNPREINC: &str = "?_Gnpreinc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ";
const GNAVAIL: &str = "?_Gnavail@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBA_JXZ";
const PNINC: &str = "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ";
const PNAVAIL: &str = "?_Pnavail@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBA_JXZ";
const LOCK: &str = "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ";
const UNLOCK: &str = "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ";
const OVERFLOW: &str = "?overflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHH@Z";
const PBACKFAIL: &str = "?pbackfail@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHH@Z";
const SHOWMANYC: &str = "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ";
const UNDERFLOW: &str = "?underflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ";
const UFLOW: &str = "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ";
const XSGETN: &str = "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z";
const XSPUTN: &str = "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z";
const SEEKOFF: &str =
    "?seekoff@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA?AV?$fpos@U_Mbstatet@@@2@_JHH@Z";
const SEEKPOS: &str =
    "?seekpos@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA?AV?$fpos@U_Mbstatet@@@2@V32@H@Z";
const SETBUF: &str = "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z";
const SYNC: &str = "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ";
const IMBUE: &str = "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z";

const NARROW_GETLOC: &str =
    "?getloc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEBA?AVlocale@2@XZ";
const NARROW_SPUTC: &str = "?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z";
const NARROW_SBUMPC: &str = "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ";
const NARROW_SGETC: &str = "?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ";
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
const DELETE_STORAGE: u32 = 1;
const EOF: u32 = u32::MAX;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

type TableSlot = Mutex<Option<u64>>;

fn read_indirect_u64(
    memory: &GuestMemory,
    object: u64,
    pointer_offset: u64,
) -> Result<u64, ExitReason> {
    let pointer = memory
        .read_u64(field(object, pointer_offset)?)
        .map_err(ExitReason::MemoryFault)?;
    memory.read_u64(pointer).map_err(ExitReason::MemoryFault)
}

fn write_indirect_u64(
    memory: &mut GuestMemory,
    object: u64,
    pointer_offset: u64,
    value: u64,
) -> Result<u64, ExitReason> {
    let pointer = memory
        .read_u64(field(object, pointer_offset)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(pointer, value)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn read_indirect_i32(
    memory: &GuestMemory,
    object: u64,
    pointer_offset: u64,
) -> Result<i32, ExitReason> {
    let pointer = memory
        .read_u64(field(object, pointer_offset)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .read_u32(pointer)
        .map_err(ExitReason::MemoryFault)
        .map(|v| v as i32)
}

fn write_indirect_i32(
    memory: &mut GuestMemory,
    object: u64,
    pointer_offset: u64,
    value: i32,
) -> Result<(), ExitReason> {
    let pointer = memory
        .read_u64(field(object, pointer_offset)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(pointer, value as u32)
        .map_err(ExitReason::MemoryFault)
}

fn add_i32(pointer: u64, offset: i32) -> u64 {
    pointer.wrapping_add(i64::from(offset) as u64)
}

fn count_between(last: u64, next: u64) -> i32 {
    (last.wrapping_sub(next) as i64) as i32
}

fn initialize_ranges(memory: &mut GuestMemory, object: u64) -> Result<(), ExitReason> {
    for (pointer_offset, target_offset) in [
        (IGFIRST, GFIRST),
        (IPFIRST, PFIRST),
        (IGNEXT, GNEXT),
        (IPNEXT, PNEXT),
        (IGCOUNT, GCOUNT),
        (IPCOUNT, PCOUNT),
    ] {
        memory
            .write_u64(
                field(object, pointer_offset)?,
                field(object, target_offset)?,
            )
            .map_err(ExitReason::MemoryFault)?;
    }
    setp2(memory, object, 0, 0)?;
    setg(memory, object, 0, 0, 0)
}

fn setg(
    memory: &mut GuestMemory,
    object: u64,
    first: u64,
    next: u64,
    last: u64,
) -> Result<(), ExitReason> {
    write_indirect_u64(memory, object, IGFIRST, first)?;
    write_indirect_u64(memory, object, IGNEXT, next)?;
    write_indirect_i32(memory, object, IGCOUNT, count_between(last, next))
}

fn setp2(memory: &mut GuestMemory, object: u64, first: u64, last: u64) -> Result<(), ExitReason> {
    setp3(memory, object, first, first, last)
}

fn setp3(
    memory: &mut GuestMemory,
    object: u64,
    first: u64,
    next: u64,
    last: u64,
) -> Result<(), ExitReason> {
    write_indirect_u64(memory, object, IPFIRST, first)?;
    write_indirect_u64(memory, object, IPNEXT, next)?;
    write_indirect_i32(memory, object, IPCOUNT, count_between(last, next))
}

fn gbump(memory: &mut GuestMemory, object: u64, offset: i32) -> Result<(), ExitReason> {
    let count = read_indirect_i32(memory, object, IGCOUNT)?.wrapping_sub(offset);
    write_indirect_i32(memory, object, IGCOUNT, count)?;
    let next = read_indirect_u64(memory, object, IGNEXT)?;
    write_indirect_u64(memory, object, IGNEXT, add_i32(next, offset))?;
    Ok(())
}

fn pbump(memory: &mut GuestMemory, object: u64, offset: i32) -> Result<(), ExitReason> {
    let count = read_indirect_i32(memory, object, IPCOUNT)?.wrapping_sub(offset);
    write_indirect_i32(memory, object, IPCOUNT, count)?;
    let next = read_indirect_u64(memory, object, IPNEXT)?;
    write_indirect_u64(memory, object, IPNEXT, add_i32(next, offset))?;
    Ok(())
}

fn egptr(memory: &GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let next = read_indirect_u64(memory, object, IGNEXT)?;
    let count = read_indirect_i32(memory, object, IGCOUNT)?;
    Ok(add_i32(next, count))
}

fn epptr(memory: &GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let next = read_indirect_u64(memory, object, IPNEXT)?;
    let count = read_indirect_i32(memory, object, IPCOUNT)?;
    Ok(add_i32(next, count))
}

fn gnavail(memory: &GuestMemory, object: u64) -> Result<i64, ExitReason> {
    let next = read_indirect_u64(memory, object, IGNEXT)?;
    if next == 0 {
        return Ok(0);
    }
    Ok(i64::from(read_indirect_i32(memory, object, IGCOUNT)?))
}

fn pnavail(memory: &GuestMemory, object: u64) -> Result<i64, ExitReason> {
    let next = read_indirect_u64(memory, object, IPNEXT)?;
    if next == 0 {
        return Ok(0);
    }
    Ok(i64::from(read_indirect_i32(memory, object, IPCOUNT)?))
}

fn gndec(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let count = read_indirect_i32(memory, object, IGCOUNT)?.wrapping_add(1);
    write_indirect_i32(memory, object, IGCOUNT, count)?;
    let next = read_indirect_u64(memory, object, IGNEXT)?.wrapping_sub(1);
    write_indirect_u64(memory, object, IGNEXT, next)?;
    Ok(next)
}

fn gninc(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let count = read_indirect_i32(memory, object, IGCOUNT)?.wrapping_sub(1);
    write_indirect_i32(memory, object, IGCOUNT, count)?;
    let next = read_indirect_u64(memory, object, IGNEXT)?;
    write_indirect_u64(memory, object, IGNEXT, next.wrapping_add(1))?;
    Ok(next)
}

fn gnpreinc(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let count = read_indirect_i32(memory, object, IGCOUNT)?.wrapping_sub(1);
    write_indirect_i32(memory, object, IGCOUNT, count)?;
    let next = read_indirect_u64(memory, object, IGNEXT)?.wrapping_add(1);
    write_indirect_u64(memory, object, IGNEXT, next)?;
    Ok(next)
}

fn pninc(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let count = read_indirect_i32(memory, object, IPCOUNT)?.wrapping_sub(1);
    write_indirect_i32(memory, object, IPCOUNT, count)?;
    let next = read_indirect_u64(memory, object, IPNEXT)?;
    write_indirect_u64(memory, object, IPNEXT, next.wrapping_add(1))?;
    Ok(next)
}

fn tables(
    slot: &TableSlot,
    memory: &mut GuestMemory,
    entries: [u64; 15],
) -> Result<u64, MemoryError> {
    let mut slot = slot.lock().expect("Microsoft basic_streambuf vtable");
    if let Some(table) = *slot {
        return Ok(table);
    }
    let block = memory.map_heap_allocation(PROCESS_HEAP, 8 + 15 * 8)?;
    memory.write_u64(block, 0)?;
    for (index, entry) in entries.into_iter().enumerate() {
        memory.write_u64(block + 8 * (index as u64 + 1), entry)?;
    }
    let table = block + 8;
    *slot = Some(table);
    Ok(table)
}

fn construct(
    memory: &mut GuestMemory,
    locale: &LocaleShared,
    table_slot: &TableSlot,
    entries: [u64; 15],
    object: u64,
) -> Result<u64, ExitReason> {
    let table = tables(table_slot, memory, entries).map_err(ExitReason::MemoryFault)?;
    // The constructor's first guest-visible store is the base virtual-table
    // pointer, so an unwritable receiver faults before a locale is allocated.
    memory
        .write_u64(object, table)
        .map_err(ExitReason::MemoryFault)?;
    let locale_object = new_default_locale(memory, locale)?;
    for offset in [GFIRST, PFIRST, GNEXT, PNEXT] {
        memory
            .write_u64(field(object, offset)?, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u64(field(object, GCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    initialize_ranges(memory, object)?;
    memory
        .write_u64(field(object, PLOCALE)?, locale_object)
        .map_err(ExitReason::MemoryFault)?;
    Ok(object)
}

fn destroy(memory: &mut GuestMemory, object: u64, table: Option<u64>) -> Result<u64, ExitReason> {
    if let Some(table) = table {
        memory
            .write_u64(object, table)
            .map_err(ExitReason::MemoryFault)?;
    }
    let locale_object = memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    if locale_object != 0 {
        delete_locale(memory, locale_object)?;
    }
    Ok(0)
}

fn delete_object(
    memory: &mut GuestMemory,
    table_slot: &TableSlot,
    entries: [u64; 15],
    object: u64,
    flags: u32,
) -> Result<u64, ExitReason> {
    if flags & !DELETE_STORAGE != 0 {
        return Err(LIMIT);
    }
    let table = tables(table_slot, memory, entries).map_err(ExitReason::MemoryFault)?;
    destroy(memory, object, Some(table))?;
    if flags & DELETE_STORAGE != 0 && !memory.release_heap_allocation(PROCESS_HEAP, object) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            object,
        )));
    }
    Ok(object)
}

fn stream_virtual(memory: &GuestMemory, object: u64, index: u64) -> Result<u64, ExitReason> {
    let table = memory.read_u64(object).map_err(ExitReason::MemoryFault)?;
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
    compat_validate(memory, object)?;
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
        return Ok(CallbackStart::Return(u64::from(EOF)));
    }
    Ok(CallbackStart::Call {
        task: Box::new(InputVirtualTask),
        entry,
        args: [object, 0, 0, 0],
    })
}

/// Read the put cursor and remaining count through the documented pointer
/// indirection: `_IPnext` and `_IPcount` hold the addresses of the actual
/// cursor and count fields.
pub(super) fn put_area(memory: &GuestMemory, object: u64) -> Result<(u64, i32), ExitReason> {
    let next_indirect = memory
        .read_u64(field(object, IPNEXT)?)
        .map_err(ExitReason::MemoryFault)?;
    let count_indirect = memory
        .read_u64(field(object, IPCOUNT)?)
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

/// Write one character through the documented `_Pninc` update: store at the
/// cursor, advance it and decrement the count through the indirection.
pub(super) fn put_area_commit(
    memory: &mut GuestMemory,
    object: u64,
    ch: u8,
) -> Result<(), ExitReason> {
    let next_indirect = memory
        .read_u64(field(object, IPNEXT)?)
        .map_err(ExitReason::MemoryFault)?;
    let count_indirect = memory
        .read_u64(field(object, IPCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    let cursor = memory
        .read_u64(next_indirect)
        .map_err(ExitReason::MemoryFault)?;
    let count = memory
        .read_u32(count_indirect)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_bytes(cursor, &[ch])
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(next_indirect, cursor.wrapping_add(1))
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(count_indirect, count.wrapping_sub(1))
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

/// A full put area calls the guest's virtual `overflow` and answers exactly
/// what it answers: the written character or EOF.
struct OverflowTask;

impl CallbackTask for OverflowTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        _: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(result & 0xFFFF_FFFF))
    }
}

/// The documented narrow `sputc`: write through the put area when positions
/// remain, otherwise fall to the virtual `overflow`. Wide output is separate.
fn narrow_sputc(
    args: &crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let object = args.rcx;
    compat_validate(memory, object)?;
    let ch = args.rdx as u8;
    let (cursor, count) = put_area(memory, object)?;
    if cursor != 0 && count > 0 {
        put_area_commit(memory, object, ch)?;
        return Ok(CallbackStart::Return(u64::from(ch)));
    }
    let entry = stream_virtual(memory, object, 3)?;
    if entry == 0 {
        return Ok(CallbackStart::Return(u64::from(EOF)));
    }
    Ok(CallbackStart::Call {
        task: Box::new(OverflowTask),
        entry,
        args: [object, u64::from(ch), 0, 0],
    })
}

fn copy_guest_bytes(
    memory: &mut GuestMemory,
    source: u64,
    destination: u64,
    count: u64,
) -> Result<(), ExitReason> {
    let mut source = source;
    let mut destination = destination;
    let mut remaining = count;
    while remaining != 0 {
        let take = remaining.min(64 * 1024) as usize;
        let mut bytes = vec![0; take];
        memory
            .read_bytes(source, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(destination, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        source = source.wrapping_add(take as u64);
        destination = destination.wrapping_add(take as u64);
        remaining -= take as u64;
    }
    Ok(())
}

fn is_eof(value: u64) -> bool {
    value as u32 == EOF
}

struct UflowTask {
    object: u64,
}

impl CallbackTask for UflowTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if is_eof(result) {
            return Ok(CallbackStep::Return(u64::from(EOF)));
        }
        let element = gninc(memory, self.object)?;
        let byte = memory.read_u8(element).map_err(ExitReason::MemoryFault)?;
        Ok(CallbackStep::Return(u64::from(byte)))
    }
}

struct XsGetnTask {
    object: u64,
    output: u64,
    count: i64,
    start_count: i64,
}

impl XsGetnTask {
    fn advance(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        while self.count > 0 {
            let available = gnavail(memory, self.object)?;
            if available > 0 {
                let size = self.count.min(available);
                let source = read_indirect_u64(memory, self.object, IGNEXT)?;
                copy_guest_bytes(memory, source, self.output, size as u64)?;
                self.output = self.output.wrapping_add(size as u64);
                self.count -= size;
                gbump(memory, self.object, size as i32)?;
            } else {
                return Ok(CallbackStep::Call {
                    entry: stream_virtual(memory, self.object, 7)?,
                    args: [self.object, 0, 0, 0],
                });
            }
        }
        Ok(CallbackStep::Return((self.start_count - self.count) as u64))
    }
}

impl CallbackTask for XsGetnTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if is_eof(result) {
            return Ok(CallbackStep::Return((self.start_count - self.count) as u64));
        }
        memory
            .write_u8(self.output, result as u8)
            .map_err(ExitReason::MemoryFault)?;
        self.output = self.output.wrapping_add(1);
        self.count -= 1;
        self.advance(memory)
    }
}

struct XsPutnTask {
    object: u64,
    input: u64,
    count: i64,
    start_count: i64,
}

impl XsPutnTask {
    fn advance(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        while self.count > 0 {
            let available = pnavail(memory, self.object)?;
            if available > 0 {
                let size = self.count.min(available);
                let destination = read_indirect_u64(memory, self.object, IPNEXT)?;
                copy_guest_bytes(memory, self.input, destination, size as u64)?;
                self.input = self.input.wrapping_add(size as u64);
                self.count -= size;
                pbump(memory, self.object, size as i32)?;
            } else {
                let byte = memory
                    .read_u8(self.input)
                    .map_err(ExitReason::MemoryFault)?;
                return Ok(CallbackStep::Call {
                    entry: stream_virtual(memory, self.object, 3)?,
                    args: [self.object, u64::from(byte), 0, 0],
                });
            }
        }
        Ok(CallbackStep::Return((self.start_count - self.count) as u64))
    }
}

impl CallbackTask for XsPutnTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if is_eof(result) {
            return Ok(CallbackStep::Return((self.start_count - self.count) as u64));
        }
        self.input = self.input.wrapping_add(1);
        self.count -= 1;
        self.advance(memory)
    }
}

fn seek_failure(memory: &mut GuestMemory, result_object: u64) -> Result<u64, ExitReason> {
    memory
        .write_u64(result_object, u64::MAX)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(result_object, 8)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(result_object, 16)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(result_object)
}

// The wide and public-edge registrations below preserve the bounded baseline
// merged for the broader MSVCP140 import campaign. They are deliberately not
// evidence for the narrow lifetime contract above: wide virtual dispatch and
// locale-copying facades remain separate work.
fn compat_validate(memory: &GuestMemory, object: u64) -> Result<(), ExitReason> {
    memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

fn compat_new_locale(memory: &mut GuestMemory) -> Result<u64, ExitReason> {
    let address = memory
        .map_heap_allocation(PROCESS_HEAP, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(address, 1)
        .map_err(ExitReason::MemoryFault)?;
    Ok(address)
}

fn compat_write_ptr(
    memory: &mut GuestMemory,
    object: u64,
    offset: u64,
    value: u64,
) -> Result<(), ExitReason> {
    memory
        .write_u64(field(object, offset)?, value)
        .map_err(ExitReason::MemoryFault)
}

fn compat_init(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    compat_validate(memory, object)?;
    for (offset, value) in [
        (GFIRST, 0),
        (PFIRST, 0),
        (IGFIRST, field(object, GFIRST)?),
        (IPFIRST, field(object, PFIRST)?),
        (GNEXT, 0),
        (PNEXT, 0),
        (IGNEXT, field(object, GNEXT)?),
        (IPNEXT, field(object, PNEXT)?),
    ] {
        compat_write_ptr(memory, object, offset, value)?;
    }
    memory
        .write_u32(field(object, GCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(field(object, PCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    compat_write_ptr(memory, object, IGCOUNT, field(object, GCOUNT)?)?;
    compat_write_ptr(memory, object, IPCOUNT, field(object, PCOUNT)?)?;
    Ok(object)
}

fn compat_construct_wide(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    compat_validate(memory, object)?;
    for offset in (GFIRST..104).step_by(8) {
        compat_write_ptr(memory, object, offset, 0)?;
    }
    let locale = compat_new_locale(memory)?;
    compat_write_ptr(memory, object, PLOCALE, locale)?;
    compat_init(memory, object)
}

fn compat_destroy_wide(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    compat_validate(memory, object)?;
    let locale = memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    if locale != 0 {
        memory.release_heap_allocation(PROCESS_HEAP, locale);
    }
    Ok(object)
}

fn compat_getloc(memory: &mut GuestMemory, ret: u64, object: u64) -> Result<u64, ExitReason> {
    compat_validate(memory, object)?;
    let locale = memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(ret, 0)?, locale)
        .map_err(ExitReason::MemoryFault)?;
    Ok(locale)
}

fn compat_wide_pninc(memory: &mut GuestMemory, object: u64) -> Result<u64, ExitReason> {
    compat_validate(memory, object)?;
    let next = memory
        .read_u64(field(object, PNEXT)?)
        .map_err(ExitReason::MemoryFault)?;
    let count = memory
        .read_u32(field(object, PCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(field(object, PCOUNT)?, count.wrapping_sub(1))
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(object, PNEXT)?, next.wrapping_add(2))
        .map_err(ExitReason::MemoryFault)?;
    Ok(next)
}

fn register_wide_and_public_compatibility(registry: &mut ImportRegistry) {
    registry.register_with_status(
        MODULE,
        WIDE_CTOR,
        ServiceStatus::Partial,
        |args, _, memory| compat_construct_wide(memory, args.rcx),
    );
    registry.register_with_status(
        MODULE,
        WIDE_DTOR,
        ServiceStatus::Partial,
        |args, _, memory| compat_destroy_wide(memory, args.rcx),
    );
    for (symbol, value) in [
        (WIDE_LOCK, 0),
        (WIDE_UNLOCK, 0),
        (WIDE_IMBUE, 0),
        (WIDE_SHOWMANYC, 0),
        (WIDE_SYNC, 0),
        (WIDE_UFLOW, 0xFFFF),
        (WIDE_XSGETN, 0),
        (WIDE_SPUTC, 0xFFFF),
    ] {
        registry.register_with_status(MODULE, symbol, ServiceStatus::Partial, move |_, _, _| {
            Ok(value)
        });
    }
    registry.register_with_status(MODULE, WIDE_SETBUF, ServiceStatus::Partial, |args, _, _| {
        Ok(args.rcx)
    });
    registry.register_with_status(MODULE, WIDE_XSPUTN, ServiceStatus::Partial, |args, _, _| {
        Ok(args.r8)
    });
    registry.register_with_status(
        MODULE,
        WIDE_PNINC,
        ServiceStatus::Partial,
        |args, _, memory| compat_wide_pninc(memory, args.rcx),
    );
    registry.register_with_status(
        MODULE,
        NARROW_GETLOC,
        ServiceStatus::Partial,
        |args, _, memory| compat_getloc(memory, args.rcx, args.rdx),
    );
    registry.register_callback_task(
        MODULE,
        NARROW_SPUTC,
        ServiceStatus::Partial,
        move |args, _, memory, _| narrow_sputc(args, memory),
    );
    registry.register_callback_task(
        MODULE,
        NARROW_SBUMPC,
        ServiceStatus::Partial,
        move |args, _, memory, _| narrow_input_char(args, memory, true),
    );
    registry.register_callback_task(
        MODULE,
        NARROW_SGETC,
        ServiceStatus::Partial,
        move |args, _, memory, _| narrow_input_char(args, memory, false),
    );
}

pub(super) fn register(registry: &mut ImportRegistry, locale: LocaleShared) {
    let table_slot = Arc::new(TableSlot::default());
    let entries_cell = Arc::new(Mutex::new(None::<[u64; 15]>));

    let delete_entries = Arc::clone(&entries_cell);
    let delete_tables = Arc::clone(&table_slot);
    registry.register_with_status(
        VTABLE_MODULE,
        DELETING_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let entries = delete_entries
                .lock()
                .expect("Microsoft basic_streambuf vtable entries")
                .expect("Microsoft basic_streambuf vtable entries installed");
            delete_object(memory, &delete_tables, entries, args.rcx, args.rdx as u32)
        },
    );

    for (symbol, value) in [
        (LOCK, 0),
        (UNLOCK, 0),
        (OVERFLOW, u64::from(EOF)),
        (PBACKFAIL, u64::from(EOF)),
        (SHOWMANYC, 0),
        (UNDERFLOW, u64::from(EOF)),
        (SYNC, 0),
        (IMBUE, 0),
    ] {
        registry.register_with_status(MODULE, symbol, ServiceStatus::Partial, move |_, _, _| {
            Ok(value)
        });
    }
    registry.register_with_status(MODULE, SETBUF, ServiceStatus::Partial, |args, _, _| {
        Ok(args.rcx)
    });
    registry.register_with_status(
        MODULE,
        SEEKOFF,
        ServiceStatus::Partial,
        |args, _, memory| seek_failure(memory, args.rdx),
    );
    registry.register_with_status(
        MODULE,
        SEEKPOS,
        ServiceStatus::Partial,
        |args, _, memory| seek_failure(memory, args.rdx),
    );

    registry.register_callback_task(
        MODULE,
        UFLOW,
        ServiceStatus::Partial,
        |args, _, memory, _| {
            let entry = stream_virtual(memory, args.rcx, 6)?;
            Ok(CallbackStart::Call {
                task: Box::new(UflowTask { object: args.rcx }),
                entry,
                args: [args.rcx, 0, 0, 0],
            })
        },
    );
    registry.register_callback_task(
        MODULE,
        XSGETN,
        ServiceStatus::Partial,
        |args, _, memory, _| {
            let mut task = XsGetnTask {
                object: args.rcx,
                output: args.rdx,
                count: args.r8 as i64,
                start_count: args.r8 as i64,
            };
            match task.advance(memory)? {
                CallbackStep::Return(value) => Ok(CallbackStart::Return(value)),
                CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
                    task: Box::new(task),
                    entry,
                    args,
                }),
            }
        },
    );
    registry.register_callback_task(
        MODULE,
        XSPUTN,
        ServiceStatus::Partial,
        |args, _, memory, _| {
            let mut task = XsPutnTask {
                object: args.rcx,
                input: args.rdx,
                count: args.r8 as i64,
                start_count: args.r8 as i64,
            };
            match task.advance(memory)? {
                CallbackStep::Return(value) => Ok(CallbackStart::Return(value)),
                CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
                    task: Box::new(task),
                    entry,
                    args,
                }),
            }
        },
    );

    let expose = |module, symbol| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(module, symbol)
                .expect("registered basic_streambuf virtual slot"),
        )
    };
    let entries = [
        expose(VTABLE_MODULE, DELETING_DTOR),
        expose(MODULE, LOCK),
        expose(MODULE, UNLOCK),
        expose(MODULE, OVERFLOW),
        expose(MODULE, PBACKFAIL),
        expose(MODULE, SHOWMANYC),
        expose(MODULE, UNDERFLOW),
        expose(MODULE, UFLOW),
        expose(MODULE, XSGETN),
        expose(MODULE, XSPUTN),
        expose(MODULE, SEEKOFF),
        expose(MODULE, SEEKPOS),
        expose(MODULE, SETBUF),
        expose(MODULE, SYNC),
        expose(MODULE, IMBUE),
    ];
    *entries_cell
        .lock()
        .expect("Microsoft basic_streambuf vtable entries") = Some(entries);

    registry.register_with_status(MODULE, INIT, ServiceStatus::Partial, |args, _, memory| {
        initialize_ranges(memory, args.rcx).map(|_| 0)
    });
    registry.register_with_status(
        MODULE,
        INIT_FIELDS,
        ServiceStatus::Partial,
        |args, _, memory| {
            let get_first = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
            let get_next = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
            let get_count = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
            let put_first = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let put_next = args.get(5, memory).map_err(ExitReason::MemoryFault)?;
            let put_count = args.get(6, memory).map_err(ExitReason::MemoryFault)?;
            for (offset, value) in [
                (IGFIRST, get_first),
                (IPFIRST, put_first),
                (IGNEXT, get_next),
                (IPNEXT, put_next),
                (IGCOUNT, get_count),
                (IPCOUNT, put_count),
            ] {
                memory
                    .write_u64(field(args.rcx, offset)?, value)
                    .map_err(ExitReason::MemoryFault)?;
            }
            Ok(0)
        },
    );
    registry.register_with_status(MODULE, EBACK, ServiceStatus::Partial, |args, _, memory| {
        read_indirect_u64(memory, args.rcx, IGFIRST)
    });
    registry.register_with_status(MODULE, GPTR, ServiceStatus::Partial, |args, _, memory| {
        read_indirect_u64(memory, args.rcx, IGNEXT)
    });
    registry.register_with_status(MODULE, PBASE, ServiceStatus::Partial, |args, _, memory| {
        read_indirect_u64(memory, args.rcx, IPFIRST)
    });
    registry.register_with_status(MODULE, PPTR, ServiceStatus::Partial, |args, _, memory| {
        read_indirect_u64(memory, args.rcx, IPNEXT)
    });
    registry.register_with_status(MODULE, EGPTR, ServiceStatus::Partial, |args, _, memory| {
        egptr(memory, args.rcx)
    });
    registry.register_with_status(MODULE, EPPTR, ServiceStatus::Partial, |args, _, memory| {
        epptr(memory, args.rcx)
    });
    registry.register_with_status(MODULE, GBUMP, ServiceStatus::Partial, |args, _, memory| {
        gbump(memory, args.rcx, args.rdx as i32).map(|_| 0)
    });
    registry.register_with_status(MODULE, PBUMP, ServiceStatus::Partial, |args, _, memory| {
        pbump(memory, args.rcx, args.rdx as i32).map(|_| 0)
    });
    registry.register_with_status(MODULE, SETG, ServiceStatus::Partial, |args, _, memory| {
        setg(memory, args.rcx, args.rdx, args.r8, args.r9).map(|_| 0)
    });
    registry.register_with_status(MODULE, SETP2, ServiceStatus::Partial, |args, _, memory| {
        setp2(memory, args.rcx, args.rdx, args.r8).map(|_| 0)
    });
    registry.register_with_status(MODULE, SETP3, ServiceStatus::Partial, |args, _, memory| {
        setp3(memory, args.rcx, args.rdx, args.r8, args.r9).map(|_| 0)
    });
    registry.register_with_status(MODULE, GNDEC, ServiceStatus::Partial, |args, _, memory| {
        gndec(memory, args.rcx)
    });
    registry.register_with_status(MODULE, GNINC, ServiceStatus::Partial, |args, _, memory| {
        gninc(memory, args.rcx)
    });
    registry.register_with_status(
        MODULE,
        GNPREINC,
        ServiceStatus::Partial,
        |args, _, memory| gnpreinc(memory, args.rcx),
    );
    registry.register_with_status(
        MODULE,
        GNAVAIL,
        ServiceStatus::Partial,
        |args, _, memory| gnavail(memory, args.rcx).map(|value| value as u64),
    );
    registry.register_with_status(MODULE, PNINC, ServiceStatus::Partial, |args, _, memory| {
        pninc(memory, args.rcx)
    });
    registry.register_with_status(
        MODULE,
        PNAVAIL,
        ServiceStatus::Partial,
        |args, _, memory| pnavail(memory, args.rcx).map(|value| value as u64),
    );

    let constructor_locale = locale.clone();
    let constructor_tables = Arc::clone(&table_slot);
    registry.register_with_status(
        MODULE,
        CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| {
            construct(
                memory,
                &constructor_locale,
                &constructor_tables,
                entries,
                args.rcx,
            )
        },
    );
    let destructor_tables = Arc::clone(&table_slot);
    registry.register_with_status(
        MODULE,
        DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let table =
                tables(&destructor_tables, memory, entries).map_err(ExitReason::MemoryFault)?;
            destroy(memory, args.rcx, Some(table))
        },
    );
    register_wide_and_public_compatibility(registry);
}
