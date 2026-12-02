// SPDX-License-Identifier: GPL-3.0-or-later
//! Action-free subset of the public Microsoft FH4 compressed frame format.
//! No catch selection, noexcept termination, or destructor dispatch is inferred.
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
        Err(ExitReason::InvalidUnwind) => return Err(ExitReason::InvalidUnwind),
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
