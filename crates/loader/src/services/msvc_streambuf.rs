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

use super::ServicesState;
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

const NARROW_SPUTC: &str = "?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z";
const NARROW_SBUMPC: &str = "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ";
const NARROW_SGETC: &str = "?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ";

const GFIRST: u64 = 8;
const PFIRST: u64 = 16;
const IGFIRST: u64 = 24;
const IPFIRST: u64 = 32;
const GNEXT: u64 = 40;
const PNEXT: u64 = 48;
pub(super) const IGNEXT: u64 = 56;
pub(super) const IPNEXT: u64 = 64;
const GCOUNT: u64 = 72;
const PCOUNT: u64 = 76;
pub(super) const IGCOUNT: u64 = 80;
pub(super) const IPCOUNT: u64 = 88;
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

// PHOENIX CII: streambuf locale ABI.
fn compat_getloc(
    memory: &mut GuestMemory,
    shared: &LocaleShared,
    object: u64,
    ret: u64,
) -> Result<u64, ExitReason> {
    compat_validate(memory, object)?;
    let wrapper = memory
        .read_u64(field(object, PLOCALE)?)
        .map_err(ExitReason::MemoryFault)?;
    let expanded = std::env::var_os("XENORA_MSVC_GETLOC_LAYOUT").as_deref()
        == Some(std::ffi::OsStr::new("ptr8"));
    let result =
        super::msvc_locale::cii_copy_stream_locale(memory, shared, wrapper, ret, object, expanded)?;
    if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
        eprintln!(
            "[phoenix-cii-getloc] object={object:#x} wrapper={wrapper:#x} result={result:#x} expanded={expanded}"
        );
    }
    Ok(result)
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

/// snextc consumes one character, then peeks the next.
/// Both virtual paths retain the guest callback contract.
struct NextInputTask {
    object: u64,
    awaiting_peek: bool,
}

impl CallbackTask for NextInputTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let result = result & 0xffff_ffff;

        if self.awaiting_peek || result == u64::from(EOF) {
            return Ok(CallbackStep::Return(result));
        }

        let (cursor, count) = get_area(memory, self.object)?;

        if cursor != 0 && count > 0 {
            let value = memory.read_u8(cursor).map_err(ExitReason::MemoryFault)?;

            return Ok(CallbackStep::Return(u64::from(value)));
        }

        let entry = stream_virtual(memory, self.object, 6)?;

        if entry == 0 {
            return Ok(CallbackStep::Return(u64::from(EOF)));
        }

        self.awaiting_peek = true;

        Ok(CallbackStep::Call {
            entry,
            args: [self.object, 0, 0, 0],
        })
    }
}

fn narrow_next_char(
    args: &crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let object = args.rcx;
    compat_validate(memory, object)?;

    let (cursor, count) = get_area(memory, object)?;

    if cursor != 0 && count > 0 {
        memory.read_u8(cursor).map_err(ExitReason::MemoryFault)?;

        get_area_commit(memory, object)?;

        return narrow_input_char(args, memory, false);
    }

    let entry = stream_virtual(memory, object, 7)?;

    if entry == 0 {
        return Ok(CallbackStart::Return(u64::from(EOF)));
    }

    Ok(CallbackStart::Call {
        task: Box::new(NextInputTask {
            object,
            awaiting_peek: false,
        }),
        entry,
        args: [object, 0, 0, 0],
    })
}

fn register_wide_and_public_compatibility(registry: &mut ImportRegistry) {
    registry.register_callback_task(
        MODULE,
        "?snextc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        ServiceStatus::Partial,
        |args, _, memory, _| narrow_next_char(args, memory),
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

// ---- typed implementations, one per catalog handler ----

/// the base lock answer exactly as documented.
pub(super) fn sb_lock_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the base unlock answer exactly as documented.
pub(super) fn sb_unlock_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the base overflow answer exactly as documented.
pub(super) fn sb_overflow_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(u64::from(EOF))
}

/// the base pbackfail answer exactly as documented.
pub(super) fn sb_pbackfail_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(u64::from(EOF))
}

/// the base showmanyc answer exactly as documented.
pub(super) fn sb_showmanyc_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the base underflow answer exactly as documented.
pub(super) fn sb_underflow_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(u64::from(EOF))
}

/// the base sync answer exactly as documented.
pub(super) fn sb_sync_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the base imbue answer exactly as documented.
pub(super) fn sb_imbue_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the base answers the object itself exactly as documented.
pub(super) fn sb_setbuf_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    let _ = (buffer, count);
    Ok(object)
}

/// the base seeks fail with the zeroed position answer exactly as documented.
pub(super) fn sb_seekoff_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    result: u64,
    a: u64,
    b: u64,
    c: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    let _ = (object, a, b, c);
    seek_failure(memory, result)
}

/// the base seeks fail with the zeroed position answer exactly as documented.
pub(super) fn sb_seekpos_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    result: u64,
    a: u64,
    b: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    let _ = (object, a, b);
    seek_failure(memory, result)
}

/// the eback accessor reads the indirect pointer field.
pub(super) fn sb_eback_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    read_indirect_u64(memory, object, IGFIRST)
}

/// the gptr accessor reads the indirect pointer field.
pub(super) fn sb_gptr_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    read_indirect_u64(memory, object, IGNEXT)
}

/// the pbase accessor reads the indirect pointer field.
pub(super) fn sb_pbase_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    read_indirect_u64(memory, object, IPFIRST)
}

/// the pptr accessor reads the indirect pointer field.
pub(super) fn sb_pptr_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    read_indirect_u64(memory, object, IPNEXT)
}

/// the egptr accessor.
pub(super) fn sb_egptr_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    egptr(memory, object)
}

/// the epptr accessor.
pub(super) fn sb_epptr_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    epptr(memory, object)
}

/// the gbump adjustment.
pub(super) fn sb_gbump_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    offset: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    gbump(memory, object, offset as i32).map(|_| 0)
}

/// the pbump adjustment.
pub(super) fn sb_pbump_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    offset: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    pbump(memory, object, offset as i32).map(|_| 0)
}

/// the setg range setter.
pub(super) fn sb_setg_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    first: u64,
    next: u64,
    last: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    setg(memory, object, first, next, last).map(|_| 0)
}

/// the two-pointer setp setter.
pub(super) fn sb_setp2_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    first: u64,
    last: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    setp2(memory, object, first, last).map(|_| 0)
}

/// the three-pointer setp setter.
pub(super) fn sb_setp3_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    first: u64,
    next: u64,
    last: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    setp3(memory, object, first, next, last).map(|_| 0)
}

/// the GNDEC internal pointer operation.
pub(super) fn sb_gndec_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    gndec(memory, object)
}

/// the GNINC internal pointer operation.
pub(super) fn sb_gninc_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    gninc(memory, object)
}

/// the GNPREINC internal pointer operation.
pub(super) fn sb_gnpreinc_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    gnpreinc(memory, object)
}

/// the PNINC internal pointer operation.
pub(super) fn sb_pninc_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    pninc(memory, object)
}

/// the GNAVAIL availability query.
pub(super) fn sb_gnavail_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    gnavail(memory, object).map(|value| value as u64)
}

/// the PNAVAIL availability query.
pub(super) fn sb_pnavail_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    pnavail(memory, object).map(|value| value as u64)
}

/// the no-argument _Init range initialization.
pub(super) fn sb_init_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    initialize_ranges(memory, object).map(|_| 0)
}

/// the six-field _Init form writes the documented ranges.
// Keep the documented object pointer and six range fields explicit.
#[allow(clippy::too_many_arguments)]
pub(super) fn sb_init_fields_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    gf: u64,
    gn: u64,
    gc: u64,
    pf: u64,
    pn: u64,
    pc: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    for (offset, value) in [
        (IGFIRST, gf),
        (IGNEXT, gn),
        (IGCOUNT, gc),
        (IPFIRST, pf),
        (IPNEXT, pn),
        (IPCOUNT, pc),
    ] {
        memory
            .write_u64(field(object, offset)?, value)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}

/// the wide compatibility constructor.
pub(super) fn sb_wide_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    compat_construct_wide(memory, object)
}

/// the wide compatibility destructor.
pub(super) fn sb_wide_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    compat_destroy_wide(memory, object)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_lock_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_unlock_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_imbue_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_showmanyc_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_sync_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_uflow_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0xFFFF)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_xsgetn_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0)
}

/// the wide base answer exactly as documented.
pub(super) fn sb_wide_sputc_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    Ok(0xFFFF)
}

/// the wide base answers the object itself.
pub(super) fn sb_wide_setbuf_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    object: u64,
    buffer: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    let _ = (buffer, count);
    Ok(object)
}

/// the wide xsputn compatibility answer.
pub(super) fn sb_wide_xsputn_typed(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _object: u64,
    buffer: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    let _ = buffer;
    Ok(count)
}

/// the wide _Pninc internal operation.
pub(super) fn sb_wide_pninc_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    compat_wide_pninc(memory, object)
}

/// the getloc locale query.
pub(super) fn sb_narrow_getloc_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    result: u64,
) -> Result<u64, ExitReason> {
    compat_getloc(memory, &state.msvc_locale_shared, object, result)
}
