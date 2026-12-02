// SPDX-License-Identifier: GPL-3.0-or-later
//! Action-free subset of the public Microsoft FH4 compressed frame format.
//! Supports bounded cleanup chains; catch selection, noexcept termination,
//! and unsupported unwind phases remain explicit boundaries.
use super::{at, fault, read_u64};
use crate::cpu::{CpuState, ExitReason, Register};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;

const BAD: ExitReason = ExitReason::InvalidUnwind;
const LIMIT: u32 = 4096;
const EHS: u8 = 0x20;
const UNWIND_MAP: u8 = 0x08;
const TRY_MAP: u8 = 0x10;

/// A cursor confined to one image, including all multi-byte reads.
struct Cursor<'a> {
    memory: &'a GuestMemory,
    pos: u64,
    end: u64,
}
impl<'a> Cursor<'a> {
    fn new(memory: &'a GuestMemory, base: u64, size: u64, rva: u32) -> Result<Self, ExitReason> {
        if rva == 0 || u64::from(rva) >= size {
            return Err(BAD);
        }
        Ok(Self {
            memory,
            pos: at(base, u64::from(rva))?,
            end: at(base, size)?,
        })
    }
    fn byte(&mut self) -> Result<u8, ExitReason> {
        if self.pos >= self.end {
            return Err(BAD);
        }
        let b = self.memory.read_u8(self.pos).map_err(fault)?;
        self.pos = at(self.pos, 1)?;
        Ok(b)
    }
    fn word(&mut self) -> Result<u32, ExitReason> {
        let mut bytes = [0u8; 4];
        for b in &mut bytes {
            *b = self.byte()?;
        }
        Ok(u32::from_le_bytes(bytes))
    }
    fn compressed(&mut self) -> Result<u32, ExitReason> {
        let first = self.byte()?;
        let tag = first.trailing_ones();
        if tag >= 4 {
            // Five-byte form: the first byte is the escape tag, then a raw u32.
            if first != 0x0f {
                return Err(BAD);
            }
            return self.word();
        }
        let count = tag + 1;
        let mut value = u32::from(first);
        for i in 1..count {
            value |= u32::from(self.byte()?) << (8 * i);
        }
        Ok(value >> count)
    }
    fn count(&mut self) -> Result<u32, ExitReason> {
        let count = self.compressed()?;
        if count > LIMIT {
            return Err(BAD);
        }
        Ok(count)
    }
}

/// Verify an ordinary (non-catch, non-separated, non-noexcept) function.
/// Empty try maps and empty unwind maps are allowed. Nonempty unwind maps
/// are accepted only when every entry is a no-action state transition whose
/// backward offset points to an earlier state or the pre-entry sentinel.
fn action_free(memory: &GuestMemory, base: u64, size: u64, info: u32) -> Result<(), ExitReason> {
    let mut c = Cursor::new(memory, base, size, info)?;
    let flags = c.byte()?;
    if flags & !(EHS | UNWIND_MAP | TRY_MAP) != 0 {
        return Err(BAD);
    }
    let mut states = 0;
    if flags & UNWIND_MAP != 0 {
        let rva = c.word()?;
        let mut map = Cursor::new(memory, base, size, rva)?;
        states = map.count()?;
        let first = map.pos;
        let sentinel = first.checked_sub(1).ok_or(BAD)?;
        let mut starts = Vec::with_capacity(states as usize);
        for _ in 0..states {
            let here = map.pos;
            let packed = map.compressed()?;
            if packed & 3 != 0 {
                return Err(BAD);
            }
            let distance = u64::from(packed >> 2);
            let previous = here.checked_sub(distance).ok_or(BAD)?;
            if distance == 0 || (previous != sentinel && !starts.contains(&previous)) {
                return Err(BAD);
            }
            starts.push(here);
        }
    }
    if flags & TRY_MAP != 0 {
        let rva = c.word()?;
        if Cursor::new(memory, base, size, rva)?.count()? != 0 {
            return Err(BAD);
        }
    }
    let rva = c.word()?;
    let mut ip = Cursor::new(memory, base, size, rva)?;
    let entries = ip.count()?;
    let mut offset = 0u32;
    for i in 0..entries {
        let delta = ip.compressed()?;
        if i != 0 && delta == 0 {
            return Err(BAD);
        }
        offset = offset.checked_add(delta).ok_or(BAD)?;
        if u64::from(offset) >= size {
            return Err(BAD);
        }
        // FH4 stores state+1. Zero is the empty state (-1).
        if ip.compressed()? > states {
            return Err(BAD);
        }
    }
    Ok(())
}

fn personality(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    if args.rcx == 0 || args.r9 == 0 {
        return Err(BAD);
    }
    // Validate exception record and phase. A target unwind or exit unwind can
    // pass through a frame proven to have no actions; unknown flags cannot.
    let _code = memory.read_u32(args.rcx).map_err(fault)?;
    let flags = memory.read_u32(at(args.rcx, 4)?).map_err(fault)?;
    if flags & !0x7f != 0 || flags & 0x10 != 0 {
        return Err(BAD);
    }
    let base = read_u64(memory, at(args.r9, 8)?)?;
    let data = read_u64(memory, at(args.r9, 0x38)?)?;
    let table = memory
        .function_tables
        .iter()
        .find(|t| t.base == base)
        .ok_or(BAD)?;
    let size = table.size;
    let end = at(base, size)?;
    if data < base || at(data, 4)? > end {
        return Err(BAD);
    }
    let info = memory.read_u32(data).map_err(fault)?;
    match action_free(memory, base, size, info) {
        Ok(()) => {}
        Err(ExitReason::InvalidUnwind) => {
            return active_personality(args, cpu, memory, base, size, info, _code, flags);
        }
        Err(error) => return Err(error),
    }
    let rsp = cpu.get(Register::Rsp);
    let rip = read_u64(memory, rsp)?;
    let next = at(rsp, 8)?;
    cpu.rip = rip;
    cpu.set(Register::Rsp, next);
    // EXCEPTION_DISPOSITION::ExceptionContinueSearch, not a filter result.
    cpu.set(Register::Rax, 1);
    Ok(())
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_context_service(
        "vcruntime140_1.dll",
        "__CxxFrameHandler4",
        ServiceStatus::Partial,
        personality,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::PROCESS_HEAP;
    fn memory() -> (GuestMemory, u64) {
        let mut m = GuestMemory::new();
        let b = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        (m, b)
    }
    fn put(m: &mut GuestMemory, b: u64, rva: u64, bytes: &[u8]) {
        m.write_bytes(b + rva, bytes).unwrap();
    }
    fn setup(flags: u8) -> (GuestMemory, u64) {
        let (mut m, b) = memory();
        put(&mut m, b, 0x20, &[flags, 0x80, 0, 0, 0]);
        put(&mut m, b, 0x80, &[2, 0, 0]);
        (m, b)
    }
    #[test]
    fn wave21_compressed_widths() {
        let (mut m, b) = memory();
        put(
            &mut m,
            b,
            8,
            &[
                0xfe, 0xfd, 0xff, 0xfb, 0xff, 0xff, 0xf7, 0xff, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff,
                0xff,
            ],
        );
        let mut c = Cursor::new(&m, b, 4096, 8).unwrap();
        for n in [127, 16383, 2097151, 268435455, u32::MAX] {
            assert_eq!(c.compressed(), Ok(n));
        }
    }
    #[test]
    fn wave21_truncated_escape() {
        let (mut m, b) = memory();
        put(&mut m, b, 4094, &[0x0f, 0x01]);
        assert!(
            Cursor::new(&m, b, 4096, 4094)
                .unwrap()
                .compressed()
                .is_err()
        );
    }
    #[test]
    fn wave21_action_free() {
        for flag in [0, EHS] {
            let (m, b) = setup(flag);
            assert_eq!(action_free(&m, b, 4096, 0x20), Ok(()));
        }
    }
    #[test]
    fn wave21_flags() {
        for f in [1, 2, 4, 0x40, 0x80] {
            let (m, b) = setup(f);
            assert_eq!(action_free(&m, b, 4096, 0x20), Err(BAD));
        }
    }
    #[test]
    fn wave21_empty_maps() {
        let (mut m, b) = memory();
        put(
            &mut m,
            b,
            0x20,
            &[0x18, 0x60, 0, 0, 0, 0x70, 0, 0, 0, 0x80, 0, 0, 0],
        );
        put(&mut m, b, 0x60, &[0]);
        put(&mut m, b, 0x70, &[0]);
        put(&mut m, b, 0x80, &[0]);
        assert_eq!(action_free(&m, b, 4096, 0x20), Ok(()));
        put(&mut m, b, 0x70, &[2]);
        assert_eq!(action_free(&m, b, 4096, 0x20), Err(BAD));
    }
    #[test]
    fn wave21_no_action_states() {
        let (mut m, b) = memory();
        put(&mut m, b, 0x20, &[8, 0x60, 0, 0, 0, 0x80, 0, 0, 0]);
        put(&mut m, b, 0x60, &[4, 8, 8]);
        put(&mut m, b, 0x80, &[4, 0, 2, 8, 4]);
        assert_eq!(action_free(&m, b, 4096, 0x20), Ok(()));
        put(&mut m, b, 0x61, &[10]);
        assert_eq!(action_free(&m, b, 4096, 0x20), Err(BAD));
    }
    #[test]
    fn wave21_bad_state() {
        let (mut m, b) = setup(0);
        put(&mut m, b, 0x80, &[2, 0, 2]);
        assert_eq!(action_free(&m, b, 4096, 0x20), Err(BAD));
    }
    #[test]
    fn wave21_bad_rva() {
        let (mut m, b) = setup(0);
        put(&mut m, b, 0x21, &4096u32.to_le_bytes());
        assert_eq!(action_free(&m, b, 4096, 0x20), Err(BAD));
    }
    #[test]
    fn wave21_personality_return() {
        let (mut m, b) = setup(0);
        m.function_tables.push(super::super::FunctionTable {
            base: b,
            size: 4096,
            table: b + 0x300,
            count: 1,
        });
        put(&mut m, b, 0x100, &0x20u32.to_le_bytes());
        m.write_u64(b + 0x208, b).unwrap();
        m.write_u64(b + 0x238, b + 0x100).unwrap();
        m.write_u64(b + 0x500, b + 0x600).unwrap();
        let mut cpu = CpuState::new(b + 0x400, b + 0x500);
        let a = Win64Args {
            rcx: b + 0x180,
            rdx: b + 0x700,
            r8: b + 0x800,
            r9: b + 0x200,
            rsp: b + 0x500,
        };
        assert_eq!(personality(&a, &mut cpu, &mut m), Ok(()));
        assert_eq!(cpu.rip, b + 0x600);
        assert_eq!(cpu.get(Register::Rsp), b + 0x508);
        assert_eq!(cpu.get(Register::Rax), 1);
    }
}

// Wave 22: parse and execute ordinary FH4 unwind chains. Catch maps,
// separated functions, noexcept and target/collided unwinds remain outside
// this slice. The entire metadata chain is checked before a guest call.

#[derive(Clone, Debug, PartialEq, Eq)]
struct CleanupEntry {
    previous: Option<usize>,
    action: Option<(u64, u8, u64)>,
}

fn cleanup_map(
    memory: &GuestMemory,
    base: u64,
    size: u64,
    rva: u32,
) -> Result<Vec<CleanupEntry>, ExitReason> {
    let mut cursor = Cursor::new(memory, base, size, rva)?;
    let count = cursor.count()?;
    let sentinel = cursor.pos.checked_sub(1).ok_or(BAD)?;
    let mut starts = Vec::with_capacity(count as usize);
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let start = cursor.pos;
        let packed = cursor.compressed()?;
        let kind = (packed & 3) as u8;
        let distance = u64::from(packed >> 2);
        if distance == 0 {
            return Err(BAD);
        }
        let previous_addr = start.checked_sub(distance).ok_or(BAD)?;
        let previous = if previous_addr == sentinel {
            None
        } else {
            Some(starts.binary_search(&previous_addr).map_err(|_| BAD)?)
        };
        let action = if kind == 0 {
            None
        } else {
            let function_rva = cursor.word()?;
            if function_rva == 0 || u64::from(function_rva) >= size {
                return Err(BAD);
            }
            let function = at(base, u64::from(function_rva))?;
            let offset = if kind == 1 || kind == 2 {
                u64::from(cursor.compressed()?)
            } else {
                0
            };
            Some((function, kind, offset))
        };
        starts.push(start);
        entries.push(CleanupEntry { previous, action });
    }
    Ok(entries)
}

#[allow(clippy::too_many_arguments)] // mirrors the unwind-info fields
fn cleanup_state(
    memory: &GuestMemory,
    base: u64,
    size: u64,
    rva: u32,
    states: usize,
    function_begin: u32,
    function_end: u32,
    control_pc: u64,
) -> Result<Option<usize>, ExitReason> {
    if function_begin >= function_end || u64::from(function_end) > size {
        return Err(BAD);
    }
    let start = at(base, u64::from(function_begin))?;
    let end = at(base, u64::from(function_end))?;
    if control_pc < start || control_pc >= end {
        return Err(BAD);
    }
    let mut cursor = Cursor::new(memory, base, size, rva)?;
    let count = cursor.count()?;
    let mut ip = start;
    let mut state = None;
    for index in 0..count {
        let delta = cursor.compressed()?;
        if index != 0 && delta == 0 {
            return Err(BAD);
        }
        ip = at(ip, u64::from(delta))?;
        if ip >= end {
            return Err(BAD);
        }
        let encoded = cursor.compressed()? as usize;
        if encoded > states {
            return Err(BAD);
        }
        if ip <= control_pc {
            state = encoded.checked_sub(1);
        }
    }
    Ok(state)
}

fn cleanup_plan(
    memory: &GuestMemory,
    base: u64,
    size: u64,
    info: u32,
    function_begin: u32,
    function_end: u32,
    control_pc: u64,
) -> Result<Vec<(u64, u8, u64)>, ExitReason> {
    let mut cursor = Cursor::new(memory, base, size, info)?;
    let flags = cursor.byte()?;
    if flags & !(EHS | UNWIND_MAP | TRY_MAP) != 0 {
        return Err(BAD);
    }
    let entries = if flags & UNWIND_MAP != 0 {
        cleanup_map(memory, base, size, cursor.word()?)?
    } else {
        Vec::new()
    };
    if flags & TRY_MAP != 0 && Cursor::new(memory, base, size, cursor.word()?)?.count()? != 0 {
        return Err(BAD);
    }
    let mut state = cleanup_state(
        memory,
        base,
        size,
        cursor.word()?,
        entries.len(),
        function_begin,
        function_end,
        control_pc,
    )?;
    let mut plan = Vec::new();
    while let Some(index) = state {
        let entry = entries.get(index).ok_or(BAD)?;
        if let Some(action) = entry.action {
            plan.push(action);
        }
        state = entry.previous;
    }
    Ok(plan)
}

#[allow(clippy::too_many_arguments)] // mirrors the RtlUnwindEx callback shape
fn active_personality(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    base: u64,
    size: u64,
    info: u32,
    code: u32,
    flags: u32,
) -> Result<(), ExitReason> {
    // Target unwind, nested call and collided unwind need the full EH runtime.
    if flags & (0x10 | 0x20 | 0x40) != 0 {
        return Err(BAD);
    }
    let function = read_u64(memory, at(args.r9, 0x10)?)?;
    let pc = read_u64(memory, args.r9)?;
    let frame = read_u64(memory, at(args.r9, 0x18)?)?;
    if frame != args.rdx || frame == 0 {
        return Err(BAD);
    }
    let table = memory
        .function_tables
        .iter()
        .find(|t| t.base == base)
        .ok_or(BAD)?;
    let extent = table.count.checked_mul(12).ok_or(BAD)?;
    let offset = function.checked_sub(table.table).ok_or(BAD)?;
    if offset % 12 != 0 || offset.checked_add(12).ok_or(BAD)? > extent {
        return Err(BAD);
    }
    let begin = memory.read_u32(function).map_err(fault)?;
    let end = memory.read_u32(at(function, 4)?).map_err(fault)?;
    let plan = cleanup_plan(memory, base, size, info, begin, end, pc)?;
    // No catch map was accepted. Search must not execute any destructors.
    let header = memory.read_u8(at(base, u64::from(info))?).map_err(fault)?;
    if flags & 6 == 0 || (header & EHS != 0 && code != 0xe06d_7363) {
        return super::msvc_eh3::begin_eh4_cleanup(cpu, memory, frame, Vec::new());
    }
    // Validate every action target before the first side effect. Object
    // pointers are read at invocation time, not before earlier destructors.
    for &(entry, _, _) in &plan {
        memory.fetch_instruction_byte(entry).map_err(fault)?;
    }
    super::msvc_eh3::begin_eh4_cleanup(cpu, memory, frame, plan)
}

#[cfg(test)]
mod wave22_tests {
    use super::*;
    use crate::memory::PROCESS_HEAP;
    fn fixture() -> (GuestMemory, u64) {
        let mut m = GuestMemory::new();
        let b = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        // Two states: state 0 invokes a frame funclet (kind 3), state 1
        // invokes a direct-object destructor (kind 1) then state 0.
        m.write_bytes(b + 0x20, &[8, 0x60, 0, 0, 0, 0x80, 0, 0, 0])
            .unwrap();
        m.write_bytes(b + 0x60, &[4, 14, 0, 3, 0, 0, 42, 0x10, 3, 0, 0, 0x20])
            .unwrap();
        m.write_bytes(b + 0x80, &[4, 0, 2, 16, 4]).unwrap();
        (m, b)
    }
    #[test]
    fn wave22_cleanup_plan_order() {
        let (m, b) = fixture();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x110),
            Ok(vec![(b + 0x310, 1, 16), (b + 0x300, 3, 0)])
        );
    }
    #[test]
    fn wave22_earlier_state() {
        let (m, b) = fixture();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x104),
            Ok(vec![(b + 0x300, 3, 0)])
        );
    }
    #[test]
    fn wave22_pointer_destructor() {
        let (mut m, b) = fixture();
        m.write_u8(b + 0x66, 44).unwrap();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x110).unwrap()[0],
            (b + 0x310, 2, 16)
        );
    }
    #[test]
    fn wave22_invalid_predecessor() {
        let (mut m, b) = fixture();
        m.write_u8(b + 0x66, 34).unwrap();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x110),
            Err(BAD)
        );
    }
    #[test]
    fn wave22_invalid_target_rva() {
        let (mut m, b) = fixture();
        m.write_u32(b + 0x62, 4096).unwrap();
        assert_eq!(cleanup_map(&m, b, 4096, 0x60), Err(BAD));
    }
    #[test]
    fn wave22_invalid_ip_and_state() {
        let (mut m, b) = fixture();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x200),
            Err(BAD)
        );
        m.write_u8(b + 0x84, 6).unwrap();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x110),
            Err(BAD)
        );
    }
    #[test]
    fn wave22_no_cleanup_before_first_transition() {
        let (mut m, b) = fixture();
        m.write_u8(b + 0x81, 4).unwrap();
        assert_eq!(
            cleanup_plan(&m, b, 4096, 0x20, 0x100, 0x200, b + 0x100),
            Ok(vec![])
        );
    }
}
