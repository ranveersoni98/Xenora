// SPDX-License-Identifier: GPL-3.0-or-later

//! Reviewed semantic primitives for decoded x86-64 integer instructions.
//!
//! The interpreter executes every instruction here. The native DBT calls the
//! same code, counted explicitly, for forms it does not lower to ARM64.
//!
//! Every instruction is all-or-nothing: operands are read and results computed
//! first, then memory is written, then registers and flags, so a fault leaves
//! the state unchanged. Flags that the architecture leaves undefined keep their
//! previous value, which is permitted but not something guests may rely on.

use std::ops::{Deref, DerefMut};

use crate::cpu::xstate::{ExtendedState, PointerFormat};
use crate::cpu::{CpuState, ExitReason, MonitorState, RFlags, Register, cpuid};
use crate::memory::{GuestMemory, MemoryError};
use crate::x86_decode::{Encoding, Insn, MemOperand, RegOperand, RmOperand, Segment};
use crate::x86_simd;
use crate::x86_table::Op;

/// Guest-memory surface used by the shared instruction semantics.
///
/// The exclusive executor passes [`GuestMemory`] directly. A shared slice of
/// the direct/concurrent executor passes a view whose reads and writes go
/// through each region's own lock, so a fallback instruction runs without a
/// global exclusive window.
pub(crate) trait ExecMemory {
    fn guest_read_bytes(&mut self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError>;
    fn guest_write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError>;

    fn guest_read_u8(&mut self, address: u64) -> Result<u8, MemoryError> {
        let mut buf = [0u8; 1];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(buf[0])
    }

    fn guest_read_u16(&mut self, address: u64) -> Result<u16, MemoryError> {
        let mut buf = [0u8; 2];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    fn guest_read_u32(&mut self, address: u64) -> Result<u32, MemoryError> {
        let mut buf = [0u8; 4];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    fn guest_read_u64(&mut self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn guest_write_u8(&mut self, address: u64, value: u8) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &[value])
    }

    fn guest_write_u16(&mut self, address: u64, value: u16) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &value.to_le_bytes())
    }

    fn guest_write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &value.to_le_bytes())
    }

    fn guest_write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &value.to_le_bytes())
    }

    /// Exchange `new.len()` bytes at `address` with `new`, returning the
    /// previous bytes in `old`. The exchange is atomic on shared backings
    /// (memory-operand XCHG has an implicit LOCK); the default for the
    /// exclusive executor is the ordinary read-then-write sequence.
    fn guest_xchg(
        &mut self,
        address: u64,
        new: &[u8],
        old: &mut [u8],
    ) -> Result<(), MemoryError> {
        self.guest_read_bytes(address, old)?;
        self.guest_write_bytes(address, new)
    }

    fn can_write(&self, address: u64, len: usize) -> bool;

    /// Read and advance the deterministic guest TSC. Both shared and
    /// exclusive views use the same address-space counter.
    fn read_time_stamp_counter(&mut self) -> Option<u64>;

    /// Exclusive guest memory, or `None` for a shared view (FXSAVE/FXRSTOR
    /// fall back to an exclusive retry).
    fn as_guest_memory_mut(&mut self) -> Option<&mut GuestMemory>;
}

impl ExecMemory for GuestMemory {
    fn guest_read_bytes(&mut self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        GuestMemory::guest_read_bytes(self, address, dst)
    }

    fn guest_write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
        GuestMemory::guest_write_bytes(self, address, src)
    }

    fn guest_read_u8(&mut self, address: u64) -> Result<u8, MemoryError> {
        GuestMemory::guest_read_u8(self, address)
    }

    fn guest_read_u16(&mut self, address: u64) -> Result<u16, MemoryError> {
        GuestMemory::guest_read_u16(self, address)
    }

    fn guest_read_u32(&mut self, address: u64) -> Result<u32, MemoryError> {
        GuestMemory::guest_read_u32(self, address)
    }

    fn guest_read_u64(&mut self, address: u64) -> Result<u64, MemoryError> {
        GuestMemory::guest_read_u64(self, address)
    }

    fn guest_write_u8(&mut self, address: u64, value: u8) -> Result<(), MemoryError> {
        GuestMemory::guest_write_u8(self, address, value)
    }

    fn guest_write_u16(&mut self, address: u64, value: u16) -> Result<(), MemoryError> {
        GuestMemory::guest_write_u16(self, address, value)
    }

    fn guest_write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError> {
        GuestMemory::guest_write_u32(self, address, value)
    }

    fn guest_write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        GuestMemory::guest_write_u64(self, address, value)
    }

    fn can_write(&self, address: u64, len: usize) -> bool {
        GuestMemory::can_write(self, address, len)
    }

    fn read_time_stamp_counter(&mut self) -> Option<u64> {
        Some(GuestMemory::read_time_stamp_counter(self))
    }

    fn as_guest_memory_mut(&mut self) -> Option<&mut GuestMemory> {
        Some(self)
    }
}

const RAX: usize = Register::Rax as usize;
const RCX: usize = Register::Rcx as usize;
const RDX: usize = Register::Rdx as usize;
const RBX: usize = Register::Rbx as usize;
const RSP: usize = Register::Rsp as usize;
const RBP: usize = Register::Rbp as usize;
const RSI: usize = Register::Rsi as usize;
const RDI: usize = Register::Rdi as usize;

/// Value mask of an operand of `size` bytes.
fn mask(size: u8) -> u64 {
    u64::MAX >> (64 - 8 * u32::from(size))
}

fn sign_bit(size: u8) -> u64 {
    1 << (8 * u32::from(size) - 1)
}

fn sign_extend(value: u64, size: u8) -> u64 {
    let shift = 64 - 8 * u32::from(size);
    ((value << shift) as i64 >> shift) as u64
}

/// Effective address including any FS or GS base.
pub fn address(cpu: &CpuState, operand: &MemOperand) -> u64 {
    let base = match operand.segment {
        Some(Segment::Fs) => cpu.fs_base,
        Some(Segment::Gs) => cpu.gs_base,
        None => 0,
    };
    base.wrapping_add(offset(cpu, operand))
}

/// Whether a 64-bit guest address is canonical under the x86-64 48-bit
/// virtual-address rule (Intel SDM Vol. 1, section 3.3.7.1).
pub(crate) fn is_canonical(address: u64) -> bool {
    matches!(address >> 47, 0 | 0x1_ffff)
}

/// Whether every byte of a data access has a canonical address. An overflowing
/// range is left to [`GuestMemory`] so it keeps its existing overflow fault.
pub(crate) fn canonical_access(address: u64, size: u8) -> bool {
    if !is_canonical(address) {
        return false;
    }
    if size <= 1 {
        return true;
    }
    address
        .checked_add(u64::from(size) - 1)
        .is_none_or(is_canonical)
}

/// Effective address without a segment base, as LEA computes it. A 67H
/// address-size override truncates the computed address to 32 bits and
/// zero-extends it, before any segment base is added (Intel SDM Vol. 1,
/// section 3.3.7.1 and Vol. 2A, 2.2.1.6).
fn offset(cpu: &CpuState, operand: &MemOperand) -> u64 {
    let base = operand.base.map_or(0, |index| cpu.gpr[usize::from(index)]);
    let index = operand
        .index
        .map_or(0, |(index, scale)| cpu.gpr[usize::from(index)] << scale);
    let address = base.wrapping_add(index).wrapping_add_signed(operand.disp);
    if operand.addr32 {
        address & 0xFFFF_FFFF
    } else {
        address
    }
}

pub(crate) fn read_reg(cpu: &CpuState, reg: RegOperand, size: u8) -> u64 {
    let value = cpu.gpr[usize::from(reg.index)];
    if reg.high {
        (value >> 8) & 0xFF
    } else {
        value & mask(size)
    }
}

/// Write a register: 8- and 16-bit writes merge, 32-bit writes zero-extend.
pub(crate) fn write_reg(cpu: &mut CpuState, reg: RegOperand, size: u8, value: u64) {
    let slot = &mut cpu.gpr[usize::from(reg.index)];
    *slot = match (size, reg.high) {
        (1, true) => (*slot & !0xFF00) | ((value & 0xFF) << 8),
        (1 | 2, _) => (*slot & !mask(size)) | (value & mask(size)),
        _ => value & mask(size),
    };
}

pub(crate) fn read_mem<M: ExecMemory>(
    memory: &mut M,
    address: u64,
    size: u8,
) -> Result<u64, ExitReason> {
    if !canonical_access(address, size) {
        return Err(ExitReason::GeneralProtection);
    }
    match size {
        1 => memory.guest_read_u8(address).map(u64::from),
        2 => memory.guest_read_u16(address).map(u64::from),
        4 => memory.guest_read_u32(address).map(u64::from),
        _ => memory.guest_read_u64(address),
    }
    .map_err(ExitReason::MemoryFault)
}

pub(crate) fn write_mem<M: ExecMemory>(
    memory: &mut M,
    address: u64,
    size: u8,
    value: u64,
) -> Result<(), ExitReason> {
    if !canonical_access(address, size) {
        return Err(ExitReason::GeneralProtection);
    }
    match size {
        1 => memory.guest_write_u8(address, value as u8),
        2 => memory.guest_write_u16(address, value as u16),
        4 => memory.guest_write_u32(address, value as u32),
        _ => memory.guest_write_u64(address, value),
    }
    .map_err(ExitReason::MemoryFault)
}

pub(crate) fn rm_operand(insn: &Insn) -> Result<RmOperand, ExitReason> {
    // The decoder supplies a ModRM operand for every form that reaches here.
    insn.rm.ok_or(ExitReason::IllegalInstruction(0))
}

fn read_rm<M: ExecMemory>(cpu: &CpuState, memory: &mut M, insn: &Insn) -> Result<u64, ExitReason> {
    match rm_operand(insn)? {
        RmOperand::Reg(reg) => Ok(read_reg(cpu, reg, insn.rm_size)),
        RmOperand::Mem(operand) => read_mem(memory, address(cpu, &operand), insn.rm_size),
    }
}

fn write_rm<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
    value: u64,
) -> Result<(), ExitReason> {
    match rm_operand(insn)? {
        RmOperand::Reg(reg) => write_reg(cpu, reg, insn.rm_size, value),
        RmOperand::Mem(operand) => {
            write_mem(memory, address(cpu, &operand), insn.rm_size, value)?;
        }
    }
    Ok(())
}

/// First (destination) and second operand values of a two-operand form.
fn operands<M: ExecMemory>(
    cpu: &CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<(u64, u64), ExitReason> {
    let imm = insn.imm & mask(insn.size);
    Ok(match insn.encoding {
        Encoding::RmReg => (
            read_rm(cpu, memory, insn)?,
            read_reg(cpu, insn.reg, insn.size),
        ),
        Encoding::RegRm => (
            read_reg(cpu, insn.reg, insn.size),
            read_rm(cpu, memory, insn)?,
        ),
        Encoding::RmImm => (read_rm(cpu, memory, insn)?, imm),
        Encoding::RmOne => (read_rm(cpu, memory, insn)?, 1),
        Encoding::RmCl => (read_rm(cpu, memory, insn)?, cpu.gpr[RCX] & 0xFF),
        Encoding::RegRmImm => (read_rm(cpu, memory, insn)?, imm),
        Encoding::AccImm => (cpu.gpr[RAX] & mask(insn.size), imm),
        _ => (read_rm(cpu, memory, insn)?, 0),
    })
}

/// Store a result in the destination that [`operands`] read first.
fn write_dst<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
    value: u64,
) -> Result<(), ExitReason> {
    match insn.encoding {
        Encoding::RegRm | Encoding::RegRmImm | Encoding::AccImm => {
            write_reg(cpu, insn.reg, insn.size, value);
            Ok(())
        }
        _ => write_rm(cpu, memory, insn, value),
    }
}

/// ZF, SF and PF of a result.
fn result_flags(flags: &mut RFlags, value: u64, size: u8) {
    flags.zf = value & mask(size) == 0;
    flags.sf = value & sign_bit(size) != 0;
    flags.pf = (value as u8).count_ones().is_multiple_of(2);
}

/// Bits of RFLAGS the guest CPU models, plus the architecturally fixed bit 1.
/// Interrupt, privilege, resume and other system flags are not modelled and
/// are always read as zero (Intel SDM Vol. 2B PUSHF/PUSHFD/PUSHFQ).
fn rflags_word(cpu: &CpuState) -> u64 {
    let f = cpu.flags;
    (1 << 1)
        | u64::from(f.cf)
        | u64::from(f.pf) << 2
        | u64::from(f.af) << 4
        | u64::from(f.zf) << 6
        | u64::from(f.sf) << 7
        | u64::from(cpu.df) << 10
        | u64::from(f.of) << 11
}

/// Restore only the modelled flags from a popped RFLAGS word. Bit 1 is fixed
/// and unmodelled system bits do not change guest state.
fn load_rflags(cpu: &mut CpuState, value: u64) {
    cpu.flags = RFlags {
        cf: value & (1 << 0) != 0,
        pf: value & (1 << 2) != 0,
        af: value & (1 << 4) != 0,
        zf: value & (1 << 6) != 0,
        sf: value & (1 << 7) != 0,
        of: value & (1 << 11) != 0,
    };
    cpu.df = value & (1 << 10) != 0;
}

/// `a + b + carry` with every arithmetic flag.
fn add(a: u64, b: u64, carry: bool, size: u8) -> (u64, RFlags) {
    let wide = u128::from(a) + u128::from(b) + u128::from(carry);
    let value = wide as u64 & mask(size);
    let mut flags = RFlags {
        cf: wide > u128::from(mask(size)),
        of: (a ^ value) & (b ^ value) & sign_bit(size) != 0,
        af: (a ^ b ^ value) & 0x10 != 0,
        ..RFlags::default()
    };
    result_flags(&mut flags, value, size);
    (value, flags)
}

/// `a - b - borrow` with every arithmetic flag.
fn sub(a: u64, b: u64, borrow: bool, size: u8) -> (u64, RFlags) {
    let value = a.wrapping_sub(b).wrapping_sub(u64::from(borrow)) & mask(size);
    let mut flags = RFlags {
        cf: u128::from(a) < u128::from(b) + u128::from(borrow),
        of: (a ^ b) & (a ^ value) & sign_bit(size) != 0,
        af: (a ^ b ^ value) & 0x10 != 0,
        ..RFlags::default()
    };
    result_flags(&mut flags, value, size);
    (value, flags)
}

/// Evaluate an x86 condition code (Intel SDM Vol. 1, appendix B).
pub fn condition(flags: &RFlags, code: u8) -> bool {
    let holds = match code >> 1 {
        0 => flags.of,
        1 => flags.cf,
        2 => flags.zf,
        3 => flags.cf || flags.zf,
        4 => flags.sf,
        5 => flags.pf,
        6 => flags.sf != flags.of,
        _ => flags.zf || flags.sf != flags.of,
    };
    holds != (code & 1 != 0)
}

/// Shifts and rotates. `None` means a masked count of zero, which changes
/// neither the destination nor the flags.
fn shift(op: Op, value: u64, count: u64, size: u8, old: RFlags) -> Option<(u64, RFlags)> {
    let count = (count & if size == 8 { 0x3F } else { 0x1F }) as u32;
    if count == 0 {
        return None;
    }
    let bits = 8 * u32::from(size);
    let top = sign_bit(size);
    let mut flags = old;
    let wide = u128::from(value);
    let result = match op {
        Op::Shl => {
            let shifted = wide << count;
            flags.cf = shifted >> bits & 1 != 0;
            shifted as u64
        }
        Op::Shr => {
            flags.cf = wide >> (count - 1) & 1 != 0;
            (wide >> count) as u64
        }
        Op::Sar => {
            let signed = i128::from(sign_extend(value, size) as i64);
            flags.cf = signed >> (count - 1) & 1 != 0;
            (signed >> count) as u64
        }
        Op::Rcl | Op::Rcr => {
            // The carry flag is one more bit above the operand, so the rotation
            // is over `bits + 1` positions and the count is reduced modulo that.
            let width = bits + 1;
            let ring = wide | u128::from(old.cf) << bits;
            let by = count % width;
            let left = if op == Op::Rcl {
                by
            } else {
                (width - by) % width
            };
            let rotated = if left == 0 {
                ring
            } else {
                ring << left | ring >> (width - left)
            };
            flags.cf = rotated >> bits & 1 != 0;
            rotated as u64
        }
        _ => {
            let by = count % bits;
            let left = if op == Op::Rol {
                by
            } else {
                (bits - by) % bits
            };
            let rotated = if left == 0 {
                value
            } else {
                value << left | value >> (bits - left)
            };
            flags.cf = rotated & if op == Op::Rol { 1 } else { top } != 0;
            rotated
        }
    } & mask(size);
    if matches!(op, Op::Shl | Op::Shr | Op::Sar) {
        result_flags(&mut flags, result, size);
        // CF after a left or logical right shift by the width or more is
        // undefined for 8- and 16-bit operands; keep the previous value.
        if count >= bits && op != Op::Sar {
            flags.cf = old.cf;
        }
    }
    // OF is defined only for a count of one.
    if count == 1 {
        flags.of = match op {
            Op::Shl | Op::Rol | Op::Rcl => (result & top != 0) != flags.cf,
            Op::Shr => value & top != 0,
            Op::Sar => false,
            _ => (result & top != 0) != (result & (top >> 1) != 0),
        };
    }
    Some((result, flags))
}

/// SHLD and SHRD (Intel SDM Vol. 2B, "SHLD" and "SHRD"): `dst` is shifted by
/// `count` and the vacated bits are filled from `src`, which is unchanged.
/// `None` means a masked count of zero, which changes neither the destination
/// nor the flags.
///
/// A count above the operand size is possible only for 16-bit operands and
/// leaves the result and flags undefined. Xenora then returns the bits the
/// 32-bit concatenation gives and keeps every flag; no test relies on that.
fn double_shift(
    op: Op,
    dst: u64,
    src: u64,
    count: u64,
    size: u8,
    old: RFlags,
) -> Option<(u64, RFlags)> {
    let count = (count & if size == 8 { 0x3F } else { 0x1F }) as u32;
    if count == 0 {
        return None;
    }
    let bits = 8 * u32::from(size);
    let (dst, src) = (u128::from(dst), u128::from(src));
    // SHLD shifts `dst:src` left and keeps the high half; SHRD shifts
    // `src:dst` right and keeps the low half. CF is the last bit shifted out
    // of the destination.
    let (result, cf) = if op == Op::Shld {
        let pair = dst << bits | src;
        let shifted = pair << count;
        (shifted >> bits, pair >> (2 * bits - count) & 1 != 0)
    } else {
        let pair = src << bits | dst;
        (pair >> count, pair >> (count - 1) & 1 != 0)
    };
    let result = result as u64 & mask(size);
    let mut flags = old;
    if count > bits {
        return Some((result, flags));
    }
    flags.cf = cf;
    result_flags(&mut flags, result, size);
    // OF is defined only for a count of one: set when the sign changed.
    if count == 1 {
        let top = u128::from(sign_bit(size));
        flags.of = (u128::from(result) & top != 0) != (dst & top != 0);
    }
    Some((result, flags))
}

/// One byte of a CRC-32C, the polynomial 11EDC6F41H with its bits reflected.
fn crc32c(crc: u32, byte: u8) -> u32 {
    (0..8).fold(crc ^ u32::from(byte), |crc, _| {
        crc >> 1 ^ if crc & 1 != 0 { 0x82F6_3B78 } else { 0 }
    })
}

fn push<M: ExecMemory>(cpu: &mut CpuState, memory: &mut M, value: u64) -> Result<(), ExitReason> {
    let sp = cpu.gpr[RSP]
        .checked_sub(8)
        .ok_or(ExitReason::StackUnderflow)?;
    write_mem(memory, sp, 8, value)?;
    cpu.gpr[RSP] = sp;
    Ok(())
}

/// Execute one decoded instruction, advancing RIP. On a fault the guest
/// register state is the state before the instruction: no partial
/// architectural effect of the faulting instruction survives. Returns an
/// exit reason when the guest stops voluntarily.
///
/// Two reasons keep state on purpose. #XM (`SimdException`): MXCSR's status
/// flags record the exception the operation raised, as the hardware leaves
/// them for a handler. A repeated string instruction: the elements already
/// done are architectural, and a fault in `CMPS`/`SCAS` under a repeat
/// restores the flags the repeat began with (Intel SDM Vol. 2B,
/// REP/REPE/REPZ/REPNE/REPNZ), which the fault path itself does exactly.
pub fn execute<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<Option<ExitReason>, ExitReason> {
    let restartable = !(insn.rep && matches!(insn.op, Op::Cmps | Op::Scas));
    let mut transaction = CpuTransaction::begin(cpu);
    match execute_inner(&mut transaction, memory, insn) {
        Err(reason) => {
            if restartable && reason != ExitReason::SimdException {
                transaction.rollback();
            }
            Err(reason)
        }
        result => result,
    }
}

/// The scalar half of [`CpuState`]: every field outside
/// [`CpuState::extended_state`] (integer registers, RIP, flags, segment bases
/// and the non-architectural monitor/repeat bookkeeping).
#[derive(Clone, Copy)]
struct ScalarState {
    gpr: [u64; 16],
    rip: u64,
    flags: RFlags,
    gs_base: u64,
    fs_base: u64,
    df: bool,
    repeat_flags: Option<(u64, RFlags)>,
    monitor: MonitorState,
    rflags_system: u32,
}

impl ScalarState {
    fn capture(cpu: &CpuState) -> Self {
        Self {
            gpr: cpu.gpr,
            rip: cpu.rip,
            flags: cpu.flags,
            gs_base: cpu.gs_base,
            fs_base: cpu.fs_base,
            df: cpu.df,
            repeat_flags: cpu.repeat_flags,
            monitor: cpu.monitor,
            rflags_system: cpu.rflags_system,
        }
    }

    fn restore(self, cpu: &mut CpuState) {
        cpu.gpr = self.gpr;
        cpu.rip = self.rip;
        cpu.flags = self.flags;
        cpu.gs_base = self.gs_base;
        cpu.fs_base = self.fs_base;
        cpu.df = self.df;
        cpu.repeat_flags = self.repeat_flags;
        cpu.monitor = self.monitor;
        cpu.rflags_system = self.rflags_system;
    }
}

/// Per-instruction fault rollback without cloning the whole [`CpuState`] on
/// the common path. Beginning a transaction saves only the scalar fields,
/// which are sufficient when extended writes happen only after the last
/// possible fault. Other arms call [`Self::widen`] before changing extended
/// state. Keeping the original scalar snapshot in place
/// avoids copying it again and preserves writes made before widening for rollback.
struct CpuTransaction<'a> {
    cpu: &'a mut CpuState,
    scalar: ScalarState,
    extended: Option<ExtendedState>,
}

impl<'a> CpuTransaction<'a> {
    fn begin(cpu: &'a mut CpuState) -> Self {
        Self {
            scalar: ScalarState::capture(cpu),
            extended: None,
            cpu,
        }
    }

    /// Snapshot the extended registers once, before their first mutation.
    #[inline]
    fn widen(&mut self) {
        if self.extended.is_none() {
            self.extended = Some(self.cpu.extended_state());
        }
    }

    fn rollback(self) {
        self.scalar.restore(self.cpu);
        if let Some(extended) = self.extended {
            self.cpu.restore_extended_state(extended);
        }
    }
}

impl Deref for CpuTransaction<'_> {
    type Target = CpuState;

    fn deref(&self) -> &CpuState {
        self.cpu
    }
}

impl DerefMut for CpuTransaction<'_> {
    fn deref_mut(&mut self) -> &mut CpuState {
        self.cpu
    }
}

/// [`execute`]'s instruction dispatch, without the fault rollback.
fn execute_inner<M: ExecMemory>(
    cpu: &mut CpuTransaction<'_>,
    memory: &mut M,
    insn: &Insn,
) -> Result<Option<ExitReason>, ExitReason> {
    let _watch = crate::dbt::watch_instruction(insn.rip);
    let size = insn.size;
    let mut next = insn.next_rip();
    match insn.op {
        Op::Add | Op::Adc | Op::Sub | Op::Sbb | Op::Cmp => {
            let (a, b) = operands(cpu, memory, insn)?;
            let carry = cpu.flags.cf;
            let (value, flags) = match insn.op {
                Op::Add => add(a, b, false, size),
                Op::Adc => add(a, b, carry, size),
                Op::Sbb => sub(a, b, carry, size),
                _ => sub(a, b, false, size),
            };
            if insn.op != Op::Cmp {
                write_dst(cpu, memory, insn, value)?;
            }
            cpu.flags = flags;
        }
        Op::And | Op::Or | Op::Xor | Op::Test => {
            let (a, b) = operands(cpu, memory, insn)?;
            let value = match insn.op {
                Op::Or => a | b,
                Op::Xor => a ^ b,
                _ => a & b,
            };
            if insn.op != Op::Test {
                write_dst(cpu, memory, insn, value)?;
            }
            cpu.flags.cf = false;
            cpu.flags.of = false;
            result_flags(&mut cpu.flags, value, size);
        }
        Op::Inc | Op::Dec => {
            let a = read_rm(cpu, memory, insn)?;
            let (value, mut flags) = if insn.op == Op::Inc {
                add(a, 1, false, size)
            } else {
                sub(a, 1, false, size)
            };
            write_rm(cpu, memory, insn, value)?;
            flags.cf = cpu.flags.cf;
            cpu.flags = flags;
        }
        Op::Neg => {
            let a = read_rm(cpu, memory, insn)?;
            let (value, flags) = sub(0, a, false, size);
            write_rm(cpu, memory, insn, value)?;
            cpu.flags = flags;
        }
        Op::Not => {
            let a = read_rm(cpu, memory, insn)?;
            write_rm(cpu, memory, insn, !a & mask(size))?;
        }
        Op::Mov => match insn.encoding {
            Encoding::RmReg => {
                let value = read_reg(cpu, insn.reg, size);
                write_rm(cpu, memory, insn, value)?;
            }
            Encoding::RegRm => {
                let value = read_rm(cpu, memory, insn)?;
                write_reg(cpu, insn.reg, size, value);
            }
            Encoding::OpRegImm => write_reg(cpu, insn.reg, size, insn.imm),
            _ => write_rm(cpu, memory, insn, insn.imm & mask(size))?,
        },
        Op::Movbe => {
            let shift = 64 - 8 * u32::from(size);
            match insn.encoding {
                Encoding::RmReg => {
                    let value = read_reg(cpu, insn.reg, size).swap_bytes() >> shift;
                    write_rm(cpu, memory, insn, value)?;
                }
                Encoding::RegRm => {
                    let value = read_rm(cpu, memory, insn)?.swap_bytes() >> shift;
                    write_reg(cpu, insn.reg, size, value);
                }
                _ => unreachable!("MOVBE has only memory register forms"),
            }
        }
        // A non-temporal store is an ordinary store: there is no cache to bypass.
        Op::Movnti => {
            let value = read_reg(cpu, insn.reg, size);
            write_rm(cpu, memory, insn, value)?;
        }
        Op::Movzx => {
            let value = read_rm(cpu, memory, insn)?;
            write_reg(cpu, insn.reg, size, value);
        }
        Op::Movsx | Op::Movsxd => {
            let value = sign_extend(read_rm(cpu, memory, insn)?, insn.rm_size);
            write_reg(cpu, insn.reg, size, value);
        }
        Op::Lea => {
            if let Some(operand) = insn.memory() {
                let value = offset(cpu, &operand);
                write_reg(cpu, insn.reg, size, value);
            }
        }
        Op::Xchg if insn.encoding == Encoding::OpReg => {
            // The accumulator with the register in the opcode, never itself:
            // 90 without REX.B is NOP.
            let rax = accumulator(RAX);
            let (a, b) = (read_reg(cpu, rax, size), read_reg(cpu, insn.reg, size));
            write_reg(cpu, rax, size, b);
            write_reg(cpu, insn.reg, size, a);
        }
        Op::Xchg => {
            match rm_operand(insn)? {
                RmOperand::Mem(operand) => {
                    // Memory XCHG is implicitly atomic on x86.
                    let at = address(cpu, &operand);
                    if !canonical_access(at, size) {
                        return Err(ExitReason::GeneralProtection);
                    }
                    let b = read_reg(cpu, insn.reg, size);
                    let mut old = [0u8; 8];
                    memory
                        .guest_xchg(at, &b.to_le_bytes()[..usize::from(size)], &mut old[..usize::from(size)])
                        .map_err(ExitReason::MemoryFault)?;
                    let mut value = [0u8; 8];
                    value[..usize::from(size)].copy_from_slice(&old[..usize::from(size)]);
                    write_reg(cpu, insn.reg, size, u64::from_le_bytes(value));
                }
                RmOperand::Reg(_) => {
                    let (a, b) = operands(cpu, memory, insn)?;
                    write_rm(cpu, memory, insn, b)?;
                    write_reg(cpu, insn.reg, size, a);
                }
            }
        }
        Op::Xadd => {
            let (a, b) = operands(cpu, memory, insn)?;
            let (value, flags) = add(a, b, false, size);
            write_rm(cpu, memory, insn, value)?;
            // The source is loaded before the destination is stored, so a
            // register added to itself keeps the sum.
            if insn.rm != Some(RmOperand::Reg(insn.reg)) {
                write_reg(cpu, insn.reg, size, a);
            }
            cpu.flags = flags;
        }
        Op::Cmpxchg => {
            let (destination, source) = operands(cpu, memory, insn)?;
            let expected = cpu.gpr[RAX] & mask(size);
            let (_, flags) = sub(expected, destination, false, size);
            // The destination is written whether or not the values match, so a
            // mismatch on memory that cannot be written still faults.
            let matched = expected == destination;
            write_rm(
                cpu,
                memory,
                insn,
                if matched { source } else { destination },
            )?;
            if !matched {
                write_reg(cpu, accumulator(RAX), size, destination);
            }
            cpu.flags = flags;
        }
        Op::Cmpxchg8b => compare_exchange_pair(cpu, memory, insn)?,
        Op::Bswap => {
            let value = read_reg(cpu, insn.reg, size).swap_bytes() >> (64 - 8 * u32::from(size));
            write_reg(cpu, insn.reg, size, value);
        }
        Op::Cwde => {
            // CBW, CWDE and CDQE widen the lower half of the accumulator.
            let value = sign_extend(cpu.gpr[RAX] & mask(size / 2), size / 2);
            write_reg(cpu, accumulator(RAX), size, value);
        }
        Op::Cdq => {
            let negative = cpu.gpr[RAX] & sign_bit(size) != 0;
            write_reg(
                cpu,
                accumulator(RDX),
                size,
                if negative { mask(size) } else { 0 },
            );
        }
        Op::Shld | Op::Shrd => {
            let dst = read_rm(cpu, memory, insn)?;
            let src = read_reg(cpu, insn.reg, size);
            let count = match insn.encoding {
                Encoding::RmRegCl => cpu.gpr[RCX] & 0xFF,
                _ => insn.imm & 0xFF,
            };
            match double_shift(insn.op, dst, src, count, size, cpu.flags) {
                Some((value, flags)) => {
                    write_rm(cpu, memory, insn, value)?;
                    cpu.flags = flags;
                }
                // As for the other shifts, a zero count still performs the
                // write's permission check and the 32-bit zero-extension.
                None => write_rm(cpu, memory, insn, dst)?,
            }
        }
        Op::Rol | Op::Ror | Op::Rcl | Op::Rcr | Op::Shl | Op::Shr | Op::Sar => {
            let (a, count) = operands(cpu, memory, insn)?;
            match shift(insn.op, a, count, size, cpu.flags) {
                Some((value, flags)) => {
                    write_rm(cpu, memory, insn, value)?;
                    cpu.flags = flags;
                }
                // A zero count still performs the write's permission check and
                // the 32-bit register zero-extension.
                None => write_rm(cpu, memory, insn, a)?,
            }
        }
        Op::Mul | Op::Imul => {
            let factor = read_rm(cpu, memory, insn)?;
            let acc = cpu.gpr[RAX] & mask(size);
            let bits = 8 * u32::from(size);
            let product = if insn.op == Op::Mul {
                u128::from(acc) * u128::from(factor)
            } else {
                (i128::from(sign_extend(acc, size) as i64)
                    * i128::from(sign_extend(factor, size) as i64)) as u128
            };
            let low = product as u64 & mask(size);
            let high = (product >> bits) as u64 & mask(size);
            if size == 1 {
                write_reg(cpu, accumulator(RAX), 2, high << 8 | low);
            } else {
                write_reg(cpu, accumulator(RAX), size, low);
                write_reg(cpu, accumulator(RDX), size, high);
            }
            let overflow = if insn.op == Op::Mul {
                high != 0
            } else {
                high != if low & sign_bit(size) != 0 {
                    mask(size)
                } else {
                    0
                }
            };
            cpu.flags.cf = overflow;
            cpu.flags.of = overflow;
        }
        Op::Imul2 => {
            let (a, b) = operands(cpu, memory, insn)?;
            let product =
                i128::from(sign_extend(a, size) as i64) * i128::from(sign_extend(b, size) as i64);
            let value = product as u64 & mask(size);
            write_reg(cpu, insn.reg, size, value);
            let overflow = i128::from(sign_extend(value, size) as i64) != product;
            cpu.flags.cf = overflow;
            cpu.flags.of = overflow;
        }
        Op::Div | Op::Idiv => divide(cpu, memory, insn)?,
        Op::Cmov => {
            // The source is read, and may fault, whatever the condition.
            let source = read_rm(cpu, memory, insn)?;
            let value = if condition(&cpu.flags, insn.condition) {
                source
            } else {
                read_reg(cpu, insn.reg, size)
            };
            write_reg(cpu, insn.reg, size, value);
        }
        Op::Setcc => {
            let value = u64::from(condition(&cpu.flags, insn.condition));
            write_rm(cpu, memory, insn, value)?;
        }
        Op::Bt | Op::Bts | Op::Btr | Op::Btc => {
            let (a, index) = operands(cpu, memory, insn)?;
            let bit = 1u64 << (index & (8 * u64::from(size) - 1));
            let value = match insn.op {
                Op::Bts => a | bit,
                Op::Btr => a & !bit,
                Op::Btc => a ^ bit,
                _ => a,
            };
            if insn.op != Op::Bt {
                write_rm(cpu, memory, insn, value)?;
            }
            cpu.flags.cf = a & bit != 0;
        }
        Op::Bsf | Op::Bsr => {
            let value = read_rm(cpu, memory, insn)?;
            cpu.flags.zf = value == 0;
            // A zero source leaves the destination undefined (SDM) or unchanged
            // (APM); leave it unchanged.
            if value != 0 {
                let index = if insn.op == Op::Bsf {
                    value.trailing_zeros()
                } else {
                    63 - value.leading_zeros()
                };
                write_reg(cpu, insn.reg, size, u64::from(index));
            }
        }
        Op::Popcnt => {
            let value = read_rm(cpu, memory, insn)?;
            write_reg(cpu, insn.reg, size, u64::from(value.count_ones()));
            cpu.flags = RFlags {
                zf: value == 0,
                ..RFlags::default()
            };
        }
        // CRC32 of the source bytes, low first, continuing from the low half of
        // the destination; the rest of the destination is cleared.
        Op::Crc32 => {
            let value = read_rm(cpu, memory, insn)?;
            let mut crc = cpu.gpr[usize::from(insn.reg.index)] as u32;
            for byte in &value.to_le_bytes()[..usize::from(insn.rm_size)] {
                crc = crc32c(crc, *byte);
            }
            write_reg(cpu, insn.reg, size.max(4), u64::from(crc));
        }
        Op::Tzcnt | Op::Lzcnt => {
            let value = read_rm(cpu, memory, insn)?;
            let bits = 8 * u32::from(size);
            let count = if insn.op == Op::Tzcnt {
                value.trailing_zeros().min(bits)
            } else {
                value.leading_zeros() - (64 - bits)
            };
            write_reg(cpu, insn.reg, size, u64::from(count));
            cpu.flags.cf = value == 0;
            cpu.flags.zf = count == 0;
        }
        Op::Andn => {
            // VEX.vvvv names the first source of every BMI form here.
            let Some(vvvv) = insn.vex.and_then(|vex| vex.source) else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let a = read_reg(
                cpu,
                RegOperand {
                    index: vvvv,
                    high: false,
                },
                size,
            );
            let b = read_rm(cpu, memory, insn)?;
            let value = !a & b & mask(size);
            write_reg(cpu, insn.reg, size, value);
            cpu.flags.cf = false;
            cpu.flags.of = false;
            cpu.flags.zf = value == 0;
            cpu.flags.sf = value & sign_bit(size) != 0;
        }
        Op::Blsi | Op::Blsmsk | Op::Blsr => {
            let Some(vvvv) = insn.vex.and_then(|vex| vex.source) else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let source = read_rm(cpu, memory, insn)? & mask(size);
            let zero = source == 0;
            let value = match insn.op {
                Op::Blsi => source.isolate_lowest_one(),
                Op::Blsmsk => source.wrapping_sub(1) ^ source,
                _ => source.wrapping_sub(1) & source,
            } & mask(size);
            write_reg(
                cpu,
                RegOperand {
                    index: vvvv,
                    high: false,
                },
                size,
                value,
            );
            cpu.flags.cf = if insn.op == Op::Blsi { !zero } else { zero };
            cpu.flags.of = false;
            // BLSMSK clears ZF; the other two write it from the result.
            cpu.flags.zf = insn.op != Op::Blsmsk && value == 0;
            cpu.flags.sf = value & sign_bit(size) != 0;
        }
        Op::Bextr | Op::Bzhi => {
            let Some(vvvv) = insn.vex.and_then(|vex| vex.source) else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let source = read_rm(cpu, memory, insn)? & mask(size);
            let control = read_reg(
                cpu,
                RegOperand {
                    index: vvvv,
                    high: false,
                },
                size,
            );
            let bits = u64::from(8 * size);
            let field = |width: u64| {
                if width >= 64 {
                    u64::MAX
                } else {
                    (1u64 << width) - 1
                }
            };
            if insn.op == Op::Bextr {
                // START in control[7:0], LEN in control[15:8]; the extraction
                // window saturates against the zero-extended source.
                let start = control & 0xFF;
                let len = (control >> 8) & 0xFF;
                let value = if len == 0 || start >= bits {
                    0
                } else {
                    (source >> start) & field(len.min(bits - start))
                };
                write_reg(cpu, insn.reg, size, value);
                cpu.flags.cf = false;
                cpu.flags.of = false;
                cpu.flags.zf = value == 0;
            } else {
                // The low control byte is the index above which bits clear;
                // CF reports an index outside the operand.
                let index = control & 0xFF;
                let value = if index < bits {
                    source & field(index)
                } else {
                    source
                };
                write_reg(cpu, insn.reg, size, value);
                cpu.flags.cf = index >= bits;
                cpu.flags.of = false;
                cpu.flags.zf = value == 0;
                cpu.flags.sf = value & sign_bit(size) != 0;
            }
        }
        Op::Shlx | Op::Shrx | Op::Sarx => {
            let Some(vvvv) = insn.vex.and_then(|vex| vex.source) else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let value = read_rm(cpu, memory, insn)? & mask(size);
            let count = read_reg(
                cpu,
                RegOperand {
                    index: vvvv,
                    high: false,
                },
                size,
            ) & u64::from(8 * size - 1);
            let bits = 8 * u32::from(size);
            let result = match insn.op {
                Op::Shlx => value.wrapping_shl(count as u32),
                Op::Shrx => value.wrapping_shr(count as u32),
                _ => {
                    let signed = (value as i64) << (64 - bits) >> (64 - bits);
                    (signed.wrapping_shr(count as u32) as u64) & mask(size)
                }
            } & mask(size);
            write_reg(cpu, insn.reg, size, result);
        }
        Op::Rorx => {
            let value = read_rm(cpu, memory, insn)? & mask(size);
            let bits = 8 * u32::from(size);
            let count = (insn.imm as u32) & (bits - 1);
            let result = if count == 0 {
                value
            } else {
                (value >> count) | (value << (bits - count))
            } & mask(size);
            write_reg(cpu, insn.reg, size, result);
        }
        Op::Pdep | Op::Pext => {
            // Intel SDM Vol. 2A/2B: VEX.vvvv names the bit source (the first
            // register operand in Intel syntax) and the ModRM operand is the
            // mask. LLVM's own builtin lowering agrees: PDEP/PEXT of (a, mask)
            // encodes a in VEX.vvvv and mask in ModRM. PDEP consumes
            // consecutive low source bits for the set mask positions; PEXT
            // compresses the set source bits into low destination positions.
            // Neither writes flags.
            let Some(vvvv) = insn.vex.and_then(|vex| vex.source) else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let source = read_reg(
                cpu,
                RegOperand {
                    index: vvvv,
                    high: false,
                },
                size,
            );
            let control = read_rm(cpu, memory, insn)? & mask(size);
            let bits = 8 * u32::from(size);
            let mut result = 0u64;
            if insn.op == Op::Pdep {
                let mut source_index = 0u32;
                for destination in 0..bits {
                    if control >> destination & 1 != 0 {
                        if source >> source_index & 1 != 0 {
                            result |= 1u64 << destination;
                        }
                        source_index += 1;
                    }
                }
            } else {
                let mut destination = 0u32;
                for source_index in 0..bits {
                    if control >> source_index & 1 != 0 {
                        if source >> source_index & 1 != 0 {
                            result |= 1u64 << destination;
                        }
                        destination += 1;
                    }
                }
            }
            write_reg(cpu, insn.reg, size, result);
        }
        Op::Mulx => {
            // Intel SDM Vol. 2B MULX: the ModRM r/m operand is the unsigned
            // multiplicand, RDX is the implicit unsigned multiplier, the
            // ModRM register receives the high product and VEX.vvvv receives
            // the low product. Read both sources before either destination
            // so aliasing cannot change the product. The low write comes
            // first: when the first two operands are the same register the
            // SDM says that register holds the high half. No flag is written.
            let Some(vvvv) = insn.vex.and_then(|vex| vex.source) else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let source = read_rm(cpu, memory, insn)? & mask(size);
            let multiplier = read_reg(
                cpu,
                RegOperand {
                    index: RDX as u8,
                    high: false,
                },
                size,
            );
            let product = u128::from(source) * u128::from(multiplier);
            let bits = 8 * u32::from(size);
            write_reg(
                cpu,
                RegOperand {
                    index: vvvv,
                    high: false,
                },
                size,
                product as u64,
            );
            write_reg(cpu, insn.reg, size, (product >> bits) as u64);
        }
        Op::Push => {
            let value = match insn.encoding {
                Encoding::OpReg => read_reg(cpu, insn.reg, 8),
                Encoding::Imm => insn.imm,
                _ => read_rm(cpu, memory, insn)?,
            };
            push(cpu, memory, value)?;
        }
        Op::Pop => {
            let old = cpu.gpr[RSP];
            let value = read_mem(memory, old, 8)?;
            // A memory destination based on RSP uses the incremented value.
            cpu.gpr[RSP] = old.wrapping_add(8);
            if insn.encoding == Encoding::OpReg {
                write_reg(cpu, insn.reg, 8, value);
            } else if let Err(fault) = write_rm(cpu, memory, insn, value) {
                cpu.gpr[RSP] = old;
                return Err(fault);
            }
        }
        Op::Pushfq => {
            let value = rflags_word(cpu);
            push(cpu, memory, value)?;
        }
        Op::Popfq => {
            let value = read_mem(memory, cpu.gpr[RSP], 8)?;
            // Commit neither RFLAGS nor RSP until the whole read succeeds.
            load_rflags(cpu, value);
            cpu.gpr[RSP] = cpu.gpr[RSP].wrapping_add(8);
        }
        Op::Leave => {
            let frame = cpu.gpr[RBP];
            cpu.gpr[RBP] = read_mem(memory, frame, 8)?;
            cpu.gpr[RSP] = frame.wrapping_add(8);
        }
        Op::Call => {
            let target = branch_target(cpu, memory, insn)?;
            push(cpu, memory, next)?;
            next = target;
        }
        Op::Jmp => next = branch_target(cpu, memory, insn)?,
        Op::Jcc => {
            if condition(&cpu.flags, insn.condition) {
                next = insn.imm;
            }
        }
        // The count is RCX, or ECX when the address-size override selects
        // the 32-bit attribute, decremented without changing any flag; the
        // bits above the count register are not part of it and keep their
        // values. LOOPE and LOOPNE also test ZF (Intel SDM Vol. 2A,
        // LOOP/LOOPcc).
        Op::Loop | Op::Loope | Op::Loopne => {
            let count = if insn.addr32 {
                let count = (cpu.gpr[RCX] as u32).wrapping_sub(1);
                cpu.gpr[RCX] = (cpu.gpr[RCX] & 0xFFFF_FFFF_0000_0000) | u64::from(count);
                u64::from(count)
            } else {
                let count = cpu.gpr[RCX].wrapping_sub(1);
                cpu.gpr[RCX] = count;
                count
            };
            let zf_holds = match insn.op {
                Op::Loope => cpu.flags.zf,
                Op::Loopne => !cpu.flags.zf,
                _ => true,
            };
            if count != 0 && zf_holds {
                next = insn.imm;
            }
        }
        // JRCXZ reads RCX, or ECX when the address-size override selects the
        // 32-bit attribute - the same instruction is JECXZ then - and changes
        // nothing (Intel SDM Vol. 2A, Jcc).
        Op::Jrcxz => {
            let count = if insn.addr32 {
                u64::from(cpu.gpr[RCX] as u32)
            } else {
                cpu.gpr[RCX]
            };
            if count == 0 {
                next = insn.imm;
            }
        }
        Op::Ret => {
            let sp = cpu.gpr[RSP];
            next = read_mem(memory, sp, 8)?;
            cpu.gpr[RSP] = sp.wrapping_add(8).wrapping_add(insn.imm);
        }
        // MONITORX arms this guest thread's monitor with the word at rAX
        // (AMD APM Vol. 3, MONITORX: the address is RAX, or EAX with a
        // 32-bit address size). ECX/EDX carry extensions and hints that no
        // current part defines, so they are ignored like any other hint.
        // MWAITX consumes the monitor (one-shot) and may return
        // immediately; the parking decision belongs to the native helper,
        // because only it knows whether this slice may block. The
        // interpreter path is always an exclusive slice, so it never parks:
        // the scheduler's wait-hint break (see `Interpreter::step`) is its
        // bound.
        Op::Monitorx => {
            let address = if insn.addr32 {
                u64::from(cpu.gpr[RAX] as u32)
            } else {
                cpu.gpr[RAX]
            };
            // A monitor is a hint: an unreadable address leaves it unarmed
            // instead of faulting the guest.
            if let Ok(value) = read_mem(memory, address, 4) {
                cpu.arm_monitor(address, value as u32);
            }
        }
        Op::Mwaitx => {
            let _ = cpu.take_monitor();
        }
        Op::Nop | Op::Pause => {}
        Op::Rdpru => {
            let count = rdpru_count(cpu.gpr[RCX] as u32);
            cpu.gpr[RAX] = u64::from(count as u32);
            cpu.gpr[RDX] = count >> 32;
        }
        Op::Rdpid => {
            let RmOperand::Reg(dst) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0xc7));
            };
            // One synthetic processor, consistent with RDTSCP's TSC_AUX.
            cpu.gpr[dst.index as usize] = 0;
        }
        Op::Extrq | Op::Insertq => {
            cpu.widen();
            let RmOperand::Reg(rm) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0x0f));
            };
            let dst = if insn.encoding == Encoding::RmImmXmm {
                rm
            } else {
                insn.reg
            };
            let original = cpu.xmm[dst.index as usize] as u64;
            let source = cpu.xmm[rm.index as usize];
            let control = match (insn.encoding, insn.op) {
                (Encoding::XmmRm, Op::Insertq) => (source >> 64) as u64,
                (Encoding::XmmRm, _) => source as u64,
                _ => insn.imm,
            };
            let shift = (control >> 8) & 63;
            let width = control & 63;
            let mask = if width == 0 {
                u64::MAX
            } else {
                (1u64 << width) - 1
            };
            // Truncate fields crossing bit 63 and zero the undefined high XMM lane.
            let result = if insn.op == Op::Extrq {
                (original >> shift) & mask
            } else {
                (original & !(mask << shift)) | (((source as u64) & mask) << shift)
            };
            cpu.xmm[dst.index as usize] = u128::from(result);
        }
        // Every load and store of an instruction completes before the next
        // instruction starts, on one host thread, so guest accesses are already
        // totally ordered and a fence has nothing further to enforce.
        Op::Lfence | Op::Mfence | Op::Sfence => {}

        // CLWB and CLFLUSHOPT validate their address like a load.
        // Xenora's synchronous guest RAM has no deferred writeback or
        // per-thread data cache, so ordinary stores are already logically
        // visible and a cache-line operation has no additional architectural
        // effect here. This does not model persistent memory, non-temporal
        // durability or GPU cache domains.
        // PHOENIX_V25_CLZERO: synchronous guest RAM, 64-byte AMD cache line.
        // Use the shared guest write path (permissions, sparse/physical backing,
        // guard pages, code invalidation), never host pointers or a NOP.
        Op::Clzero => {
            let raw = if insn.addr32 {
                cpu.gpr[RAX] as u32 as u64
            } else {
                cpu.gpr[RAX]
            };
            let at = raw & !63u64;
            if !canonical_access(at, 64) {
                return Err(ExitReason::GeneralProtection);
            }
            memory
                .guest_write_bytes(at, &[0u8; 64])
                .map_err(ExitReason::MemoryFault)?;
        }
        Op::Clwb | Op::Clflushopt => {
            let RmOperand::Mem(operand) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0x66));
            };
            let _ = read_mem(memory, address(cpu, &operand), 1)?;
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
        // PREFETCHh only moves data closer to the processor when the
        // implementation chooses to do so. It fetches no architectural state
        // and an unmapped address is silently ignored (Intel SDM Vol. 2,
        // PREFETCHh), so executing one here changes no guest state and raises
        // no guest fault. The address bytes are consumed by the decoder.
        Op::Prefetchnta | Op::Prefetcht0 | Op::Prefetcht1 | Op::Prefetcht2 => {}
        // FNINIT is a no-wait reset of the x87 environment; the physical
        // data registers retain their payloads and are only tagged empty.
        Op::Fninit => {
            cpu.widen();
            let mut state = cpu.extended_state();
            state.fninit();
            cpu.restore_extended_state(state);
        }
        Op::Fxsave | Op::Fxrstor => {
            cpu.widen();
            let RmOperand::Mem(operand) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let location = address(cpu, &operand);
            let format = if insn.rex_w {
                PointerFormat::Pointer64
            } else {
                PointerFormat::Legacy32
            };
            let mut state = cpu.extended_state();
            let exclusive = memory
                .as_guest_memory_mut()
                .ok_or(ExitReason::GuestYield)?;
            if insn.op == Op::Fxsave {
                state.fxsave_guest(exclusive, location, format)?;
            } else {
                state.fxrstor_guest(exclusive, location, format)?;
                cpu.restore_extended_state(state);
            }
        }
        Op::Cpuid => {
            // The leaf is EAX and the subleaf ECX. Each result is a 32-bit
            // register write, so the upper halves are cleared.
            let values = cpuid(cpu.gpr[RAX] as u32, cpu.gpr[RCX] as u32);
            for (register, value) in [RAX, RBX, RCX, RDX].into_iter().zip(values) {
                cpu.gpr[register] = u64::from(value);
            }
        }
        Op::Rdtsc | Op::Rdtscp => {
            // EDX takes the high 32 bits of the counter and EAX the low 32,
            // and bits 63:32 of RAX and RDX are cleared. No flag changes
            // (Intel SDM Vol. 2B, "RDTSC" and "RDTSCP"). The counter is the
            // guest's own (`GuestMemory::time_stamp_counter`), never a host
            // timer, so both engines read the same sequence. CR4.TSD is not
            // modelled; both instructions behave as with that flag clear.
            let value = memory
                .read_time_stamp_counter()
                .ok_or(ExitReason::GuestYield)?;
            cpu.gpr[RAX] = value & 0xFFFF_FFFF;
            cpu.gpr[RDX] = value >> 32;
            if insn.op == Op::Rdtscp {
                // RDTSCP also returns IA32_TSC_AUX in ECX. Xenora is the
                // privileged environment and fixes that synthetic value to zero;
                // with no MSR write interface, every read is zero and bits
                // 63:32 of RCX are cleared.
                cpu.gpr[RCX] = 0;
            }
        }
        Op::Movs | Op::Stos | Op::Lods | Op::Scas | Op::Cmps => {
            // One element per execution. A repeated form with elements left
            // keeps RIP on itself, so every element is a step of its own: it
            // counts against the step budget, and a fault keeps the elements
            // already done, with RSI, RDI and RCX at the element that faulted.
            // A repeated CMPS or SCAS that faults gets back the flags it began
            // with. A zero count touches nothing.
            if !(insn.rep && cpu.gpr[RCX] == 0) {
                // The source [RSI] may carry FS or GS; [RDI] takes no
                // override. Every access precedes every register write.
                let destination = cpu.gpr[RDI];
                let began = match cpu.repeat_flags {
                    Some((rip, flags)) if rip == insn.rip => flags,
                    _ => cpu.flags,
                };
                match insn.op {
                    Op::Movs => {
                        let value = read_rm(cpu, memory, insn)?;
                        write_mem(memory, destination, size, value)?;
                    }
                    Op::Stos => write_mem(memory, destination, size, cpu.gpr[RAX] & mask(size))?,
                    Op::Lods => {
                        let value = read_rm(cpu, memory, insn)?;
                        write_reg(cpu, accumulator(RAX), size, value);
                    }
                    // SCAS compares the accumulator with [RDI] and CMPS
                    // compares [RSI] with [RDI], each as CMP would.
                    _ => {
                        let source = if insn.op == Op::Scas {
                            Ok(cpu.gpr[RAX] & mask(size))
                        } else {
                            read_rm(cpu, memory, insn)
                        };
                        match source.and_then(|a| Ok((a, read_mem(memory, destination, size)?))) {
                            Ok((a, b)) => cpu.flags = sub(a, b, false, size).1,
                            // A fault restores the flags the repeat began with;
                            // the elements already done stay done.
                            Err(fault) => {
                                if insn.rep {
                                    cpu.flags = began;
                                    cpu.repeat_flags = None;
                                }
                                return Err(fault);
                            }
                        }
                    }
                }
                let step = if cpu.df {
                    u64::from(size).wrapping_neg()
                } else {
                    u64::from(size)
                };
                if matches!(insn.op, Op::Movs | Op::Lods | Op::Cmps) {
                    cpu.gpr[RSI] = cpu.gpr[RSI].wrapping_add(step);
                }
                if insn.op != Op::Lods {
                    cpu.gpr[RDI] = cpu.gpr[RDI].wrapping_add(step);
                }
                if insn.rep {
                    cpu.gpr[RCX] -= 1;
                    // REPE stops once an element clears ZF and REPNE once one
                    // sets it (Intel SDM Vol. 2B, "REP/REPE/REPZ/REPNE/REPNZ").
                    let stopped =
                        matches!(insn.op, Op::Scas | Op::Cmps) && cpu.flags.zf == insn.repne;
                    if cpu.gpr[RCX] != 0 && !stopped {
                        next = insn.rip;
                    }
                    if matches!(insn.op, Op::Scas | Op::Cmps) {
                        cpu.repeat_flags = (next == insn.rip).then_some((insn.rip, began));
                    }
                }
            }
        }
        Op::Cld => cpu.df = false,
        Op::Std => cpu.df = true,
        Op::Clc => cpu.flags.cf = false,
        Op::Stc => cpu.flags.cf = true,
        Op::Cmc => cpu.flags.cf = !cpu.flags.cf,
        // AH = SF:ZF:0:AF:0:PF:1:CF (Intel SDM Vol. 2A, LAHF).
        Op::Lahf => {
            let f = cpu.flags;
            let ah = u64::from(f.sf) << 7
                | u64::from(f.zf) << 6
                | u64::from(f.af) << 4
                | u64::from(f.pf) << 2
                | 1 << 1
                | u64::from(f.cf);
            cpu.gpr[RAX] = cpu.gpr[RAX] & !0xFF00 | ah << 8;
        }
        // SF, ZF, AF, PF and CF from AH bits 7, 6, 4, 2 and 0; OF is
        // unchanged (Intel SDM Vol. 2B, SAHF).
        Op::Sahf => {
            let ah = (cpu.gpr[RAX] >> 8) as u8;
            let flags = &mut cpu.flags;
            flags.sf = ah & 0x80 != 0;
            flags.zf = ah & 0x40 != 0;
            flags.af = ah & 0x10 != 0;
            flags.pf = ah & 0x04 != 0;
            flags.cf = ah & 0x01 != 0;
        }
        Op::Hlt => {
            cpu.rip = next;
            return Ok(Some(ExitReason::Halt));
        }
        Op::Syscall => {
            cpu.rip = next;
            return Ok(Some(ExitReason::Syscall(cpu.gpr[RAX])));
        }
        _ => {
            // Except for gathers, vector destinations consume the entire
            // operand before updating MXCSR or either register half. Keep
            // memory destinations such as VCVTPS2PH outside this shortcut.
            let late_commit = match insn.encoding {
                Encoding::XmmRm => !crate::x86_avx::is_gather(insn.op),
                Encoding::XmmRmImm | Encoding::RmImmXmm => true,
                _ => insn.vex.is_some() && crate::x86_float::vex_commits_after_read(insn.op),
            };
            if !late_commit && !x86_simd::move_commits_after_read(insn) {
                cpu.widen();
            }
            x86_simd::execute(cpu, memory, insn)?;
        }
    }
    cpu.rip = next;
    Ok(None)
}

/// Approximate both MPERF and APERF with the host monotonic performance
/// counter. This is independent of the deterministic guest TSC.
pub(crate) fn rdpru_count(selector: u32) -> u64 {
    use crate::services::{Clock, SystemClock};
    match selector {
        0 | 1 => SystemClock.performance_count(),
        _ => 0,
    }
}

/// CMPXCHG8B, and CMPXCHG16B under REX.W (Intel SDM Vol. 2A,
/// CMPXCHG8B/CMPXCHG16B). The memory operand holds two halves of the operand
/// size. It is compared with rDX:rAX and replaced by rCX:rBX when they match;
/// otherwise its halves are loaded into rDX:rAX, which a 32-bit write
/// zero-extends. ZF says whether they matched and no other flag changes.
fn compare_exchange_pair<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<(), ExitReason> {
    // The form is memory-only, so the decoder never supplies a register.
    let operand = insn.memory().ok_or(ExitReason::IllegalInstruction(0))?;
    let at = address(cpu, &operand);
    let half = usize::from(insn.size);
    let width = 2 * half;
    if width == 16 && !at.is_multiple_of(16) {
        return Err(ExitReason::GeneralProtection);
    }
    if !canonical_access(at, 2 * insn.size) {
        return Err(ExitReason::GeneralProtection);
    }
    let mut old = [0; 16];
    memory
        .guest_read_bytes(at, &mut old[..width])
        .map_err(ExitReason::MemoryFault)?;
    let part = |bytes: &[u8]| {
        let mut value = [0; 8];
        value[..half].copy_from_slice(bytes);
        u64::from_le_bytes(value)
    };
    let (low, high) = (part(&old[..half]), part(&old[half..width]));
    let reg = |index: usize| cpu.gpr[index] & mask(insn.size);
    let matched = (low, high) == (reg(RAX), reg(RDX));
    // As for CMPXCHG, the destination is written whether or not the values
    // match, so a mismatch on memory that cannot be written still faults.
    let mut new = old;
    if matched {
        new[..half].copy_from_slice(&reg(RBX).to_le_bytes()[..half]);
        new[half..width].copy_from_slice(&reg(RCX).to_le_bytes()[..half]);
    }
    memory
        .guest_write_bytes(at, &new[..width])
        .map_err(ExitReason::MemoryFault)?;
    if !matched {
        write_reg(cpu, accumulator(RAX), insn.size, low);
        write_reg(cpu, accumulator(RDX), insn.size, high);
    }
    cpu.flags.zf = matched;
    Ok(())
}

fn accumulator(index: usize) -> RegOperand {
    RegOperand {
        index: index as u8,
        high: false,
    }
}

fn branch_target<M: ExecMemory>(cpu: &CpuState, memory: &mut M, insn: &Insn) -> Result<u64, ExitReason> {
    if insn.encoding == Encoding::Rel {
        Ok(insn.imm)
    } else {
        read_rm(cpu, memory, insn)
    }
}

/// DIV and IDIV. A zero divisor or a quotient that does not fit raises #DE.
fn divide<M: ExecMemory>(cpu: &mut CpuState, memory: &mut M, insn: &Insn) -> Result<(), ExitReason> {
    let size = insn.size;
    let divisor = read_rm(cpu, memory, insn)?;
    if divisor == 0 {
        return Err(ExitReason::DivideError);
    }
    let bits = 8 * u32::from(size);
    let dividend = if size == 1 {
        u128::from(cpu.gpr[RAX] & 0xFFFF)
    } else {
        u128::from(cpu.gpr[RDX] & mask(size)) << bits | u128::from(cpu.gpr[RAX] & mask(size))
    };
    let (quotient, remainder) = if insn.op == Op::Div {
        let divisor = u128::from(divisor);
        let quotient = dividend / divisor;
        if quotient > u128::from(mask(size)) {
            return Err(ExitReason::DivideError);
        }
        (quotient as u64, (dividend % divisor) as u64)
    } else {
        let unused = 128 - 2 * bits;
        let dividend = (dividend << unused) as i128 >> unused;
        let divisor = i128::from(sign_extend(divisor, size) as i64);
        // Only i128::MIN / -1 overflows i128, and it overflows #DE too.
        let quotient = dividend
            .checked_div(divisor)
            .ok_or(ExitReason::DivideError)?;
        let limit = i128::from(sign_bit(size));
        if quotient < -limit || quotient >= limit {
            return Err(ExitReason::DivideError);
        }
        (quotient as u64, (dividend % divisor) as u64)
    };
    if size == 1 {
        let value = (remainder & 0xFF) << 8 | quotient & 0xFF;
        write_reg(cpu, accumulator(RAX), 2, value);
    } else {
        write_reg(cpu, accumulator(RAX), size, quotient);
        write_reg(cpu, accumulator(RDX), size, remainder);
    }
    Ok(())
}

// PHOENIX_V25_CLZERO: independently authored CPU fixtures.
#[cfg(test)]
mod phoenix_v25_clzero_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::x86_decode::{DecodeError, decode};

    fn decode_bytes(code: &[u8]) -> Result<Insn, DecodeError<()>> {
        decode(0x1000, |at| {
            code.get((at - 0x1000) as usize).copied().ok_or(())
        })
    }

    #[test]
    fn phoenix_v25_clzero_exact_decode_and_rdtscp() {
        let cl = decode_bytes(&[0x0f, 1, 0xfc]).unwrap();
        assert_eq!(cl.op, Op::Clzero);
        assert_eq!(cl.len, 3);
        assert_eq!(decode_bytes(&[0x0f, 1, 0xf9]).unwrap().op, Op::Rdtscp);
        let a32 = decode_bytes(&[0x67, 0x0f, 1, 0xfc]).unwrap();
        assert!(a32.addr32);
        assert_eq!(a32.op, Op::Clzero);
        assert_eq!(a32.len, 4);
        for code in [
            &[0xf0, 0x0f, 1, 0xfc][..],
            &[0xf2, 0x0f, 1, 0xfc],
            &[0xf3, 0x0f, 1, 0xfc],
            &[0x66, 0x0f, 1, 0xfc],
            &[0x64, 0x0f, 1, 0xfc],
            &[0x48, 0x0f, 1, 0xfc],
            &[0x0f, 1, 0xfe],
            &[0x0f, 1, 0x3c],
        ] {
            assert!(decode_bytes(code).is_err(), "unexpected form {code:02x?}");
        }
        assert!(decode_bytes(&[0x0f, 1]).is_err());
    }

    #[test]
    fn zen_waits_and_processor_id_preserve_unrelated_state() {
        for (bytes, op) in [
            (&[0x0f, 1, 0xfa][..], Op::Monitorx),
            (&[0x0f, 1, 0xfb], Op::Mwaitx),
            (&[0xf3, 0x90], Op::Pause),
            (&[0xf3, 0x41, 0x0f, 0xc7, 0xf9], Op::Rdpid),
        ] {
            let insn = decode_bytes(bytes).unwrap();
            assert_eq!(insn.op, op);
            let mut cpu = CpuState::new(0x1000, 0);
            cpu.gpr.fill(u64::MAX);
            cpu.flags.cf = true;
            let mut expected = cpu.clone();
            expected.rip += bytes.len() as u64;
            if op == Op::Rdpid {
                expected.gpr[9] = 0;
            }
            assert_eq!(execute(&mut cpu, &mut GuestMemory::new(), &insn), Ok(None));
            assert_eq!(cpu, expected);
        }
        assert_eq!(cpuid(0x8000_0001, 0)[2] & ((1 << 6) | (1 << 29)), 0);
        for code in [
            &[0x0f, 0xc7, 0xf8][..],
            &[0xf3, 0x0f, 0xc7, 0x38],
            &[0xf0, 0x0f, 1, 0xfb],
            &[0x66, 0x0f, 0x78, 0xc8, 1, 2],
            &[0xf2, 0x0f, 0x79, 0],
            &[0x66, 0x0f, 0x78, 0xc0, 1],
        ] {
            assert!(decode_bytes(code).is_err(), "{code:x?}");
        }
    }

    #[test]
    fn zen_rdpru_counter_and_unknown_selector() {
        use crate::services::{Clock, SystemClock};
        let insn = decode_bytes(&[0x0f, 1, 0xfd]).unwrap();
        assert_eq!(insn.op, Op::Rdpru);
        for selector in [0, 1, 2] {
            let mut cpu = CpuState::new(0x1000, 0);
            cpu.gpr.fill(u64::MAX);
            cpu.gpr[RCX] = selector;
            let before = SystemClock.performance_count();
            execute(&mut cpu, &mut GuestMemory::new(), &insn).unwrap();
            let after = SystemClock.performance_count();
            assert_eq!(cpu.gpr[RCX], selector);
            assert!(cpu.gpr[RAX] <= u32::MAX as u64 && cpu.gpr[RDX] <= u32::MAX as u64);
            let count = cpu.gpr[RAX] | (cpu.gpr[RDX] << 32);
            if selector < 2 {
                assert!((before..=after).contains(&count));
            } else {
                assert_eq!(count, 0);
            }
        }
    }

    #[test]
    fn zen_sse4a_field_controls() {
        for (code, src, expected) in [
            (&[0x66, 0x0f, 0x78, 0xc3, 4, 8][..], 0, 0xb),
            (&[0x66, 0x0f, 0x79, 0xd9], 0x0804, 0xb),
            (&[0xf2, 0x0f, 0x78, 0xd9, 4, 8], 5, 0xa5cd),
            (&[0xf2, 0x0f, 0x79, 0xd9], (0x0804u128 << 64) | 5, 0xa5cd),
            (
                &[0xf2, 0x0f, 0x78, 0xd9, 0, 0],
                u64::MAX as u128,
                u64::MAX as u128,
            ),
        ] {
            let mut cpu = CpuState::new(0x1000, 0);
            cpu.xmm[3] = (1 << 127) | 0xabcd;
            cpu.xmm[1] = src;
            cpu.ymm_high[3] = 123;
            let mut wanted = cpu.clone();
            wanted.rip += code.len() as u64;
            wanted.xmm[3] = expected;
            execute(
                &mut cpu,
                &mut GuestMemory::new(),
                &decode_bytes(code).unwrap(),
            )
            .unwrap();
            assert_eq!(cpu, wanted);
        }
    }

    #[test]
    fn phoenix_v25_clzero_alignment_state_and_address32() {
        let mut mem = GuestMemory::new();
        mem.map_region_with_data(
            0x4000,
            0x1000,
            MemoryPermissions::READ_WRITE,
            &[0xa5; 0x1000],
        )
        .unwrap();
        for (code, rax) in [
            (&[0x0f, 1, 0xfc][..], 0x4053u64),
            (&[0x67, 0x0f, 1, 0xfc][..], 0x1234_0000_0000_40c7),
        ] {
            let insn = decode_bytes(code).unwrap();
            let mut cpu = CpuState::new(0x1000, 0x8000);
            cpu.gpr[RAX] = rax;
            cpu.gpr[RCX] = 0x1234;
            cpu.flags.cf = true;
            cpu.flags.of = true;
            let mut expected = cpu.clone();
            expected.rip += code.len() as u64;
            assert_eq!(execute(&mut cpu, &mut mem, &insn).unwrap(), None);
            assert_eq!(cpu, expected);
        }
        let mut bytes = [0u8; 256];
        mem.read_bytes(0x4000, &mut bytes).unwrap();
        assert_eq!(&bytes[..64], &[0xa5; 64]);
        assert_eq!(&bytes[64..128], &[0; 64]);
        assert_eq!(&bytes[128..192], &[0xa5; 64]);
        assert_eq!(&bytes[192..], &[0; 64]);
    }

    #[test]
    fn phoenix_v25_clzero_fault_preserves_cpu_and_readonly_memory() {
        let mut mem = GuestMemory::new();
        mem.map_region_with_data(
            0x5000,
            0x1000,
            MemoryPermissions::READ_ONLY,
            &[0x7b; 0x1000],
        )
        .unwrap();
        let insn = decode_bytes(&[0x0f, 1, 0xfc]).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        for rax in [0x5001, 0x9001, 0x0000_8000_0000_0000] {
            cpu.gpr[RAX] = rax;
            let before = cpu.clone();
            let err = execute(&mut cpu, &mut mem, &insn).unwrap_err();
            if rax == 0x0000_8000_0000_0000 {
                assert_eq!(err, ExitReason::GeneralProtection);
            } else {
                assert!(matches!(err, ExitReason::MemoryFault(_)));
            }
            assert_eq!(cpu, before);
        }
        let mut bytes = [0; 64];
        mem.read_bytes(0x5000, &mut bytes).unwrap();
        assert_eq!(bytes, [0x7b; 64]);
    }
}

/// A faulting instruction is restarted from its pre-instruction architectural
/// state: the CONTEXT a handler sees holds no partial effect of it.
#[cfg(test)]
mod fault_restart_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::x86_decode::decode;

    fn decode_bytes(code: &[u8]) -> Insn {
        decode(0x1000, |at| {
            code.get((at - 0x1000) as usize).copied().ok_or(())
        })
        .unwrap()
    }

    fn memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x1000,
                0x1000,
                MemoryPermissions::READ_WRITE_EXECUTE,
                &[0x90; 0x1000],
            )
            .unwrap();
        memory
    }

    #[test]
    fn a_faulting_store_leaves_the_pre_instruction_state() {
        // movq [rbx], rax with RBX unmapped.
        let insn = decode_bytes(&[0x48, 0x89, 0x03]);
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RAX] = 0x1122_3344_5566_7788;
        cpu.gpr[RBX] = 0x9000;
        cpu.flags.cf = true;
        cpu.flags.zf = true;
        cpu.df = true;
        let before = cpu.clone();
        assert!(matches!(
            execute(&mut cpu, &mut memory, &insn),
            Err(ExitReason::MemoryFault(_))
        ));
        assert_eq!(cpu, before);
    }

    #[test]
    fn a_faulting_rep_element_leaves_the_pointers_and_count_at_it() {
        // rep movsb: the source is mapped, the destination is not, so the
        // first element's store faults after its load.
        let insn = decode_bytes(&[0xF3, 0xA4]);
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RSI] = 0x1000;
        cpu.gpr[RDI] = 0x9000;
        cpu.gpr[RCX] = 4;
        cpu.flags.zf = true;
        let before = cpu.clone();
        assert!(matches!(
            execute(&mut cpu, &mut memory, &insn),
            Err(ExitReason::MemoryFault(_))
        ));
        assert_eq!(cpu, before);
    }

    #[test]
    fn a_faulting_vector_load_leaves_the_pre_instruction_state() {
        // movdqa xmm0, [rbx] with RBX unmapped.
        let insn = decode_bytes(&[0x66, 0x0F, 0x6F, 0x03]);
        assert_eq!(insn.op, Op::Movdqa);
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.xmm[0] = 0x0011_2233_4455_6677_8899_AABB_CCDD_EEFF;
        cpu.xmm[1] = 0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10;
        cpu.gpr[RBX] = 0x9000;
        cpu.flags.cf = true;
        cpu.mxcsr = crate::cpu::Mxcsr(0x1F80);
        let before = cpu.clone();
        assert!(matches!(
            execute(&mut cpu, &mut memory, &insn),
            Err(ExitReason::MemoryFault(_))
        ));
        assert_eq!(cpu, before);
    }

    #[test]
    fn packed_moves_commit_without_an_extended_snapshot() {
        let mut memory = memory();
        for (code, upper) in [
            (&[0x66, 0x0f, 0x6f, 0xc1][..], 42), // movdqa xmm0, xmm1
            (&[0xc5, 0xfa, 0x7f, 0xc8], 0),      // vmovdqu xmm0, xmm1
            (&[0xc5, 0xfc, 0x10, 0xc1], 99),     // vmovups ymm0, ymm1
        ] {
            let insn = decode_bytes(code);
            let mut cpu = CpuState::new(0x1000, 0x8000);
            cpu.xmm[1] = u128::MAX;
            cpu.ymm_high[0] = 42;
            cpu.ymm_high[1] = 99;
            let mut expected = cpu.clone();
            expected.xmm[0] = u128::MAX;
            expected.ymm_high[0] = upper;
            expected.rip += code.len() as u64;
            let mut transaction = CpuTransaction::begin(&mut cpu);
            assert_eq!(
                execute_inner(&mut transaction, &mut memory, &insn),
                Ok(None)
            );
            assert!(transaction.extended.is_none());
            assert_eq!(cpu, expected);
        }
    }

    #[test]
    fn scalar_moves_merge_or_clear_without_an_extended_snapshot() {
        let mut memory = memory();
        for (code, low, upper) in [
            (&[0xf3, 0x0f, 0x10, 0xc1][..], 3 << 64 | 7, 42), // movss
            (&[0xc5, 0xeb, 0x10, 0xc1], 5 << 64 | 7, 0),      // vmovsd xmm0,xmm2,xmm1
            (&[0x66, 0x0f, 0x6e, 0xc0], 9, 42),              // movd xmm0,eax
            (&[0xc5, 0xfa, 0x7e, 0xc1], 7, 0),               // vmovq xmm0,xmm1
        ] {
            let mut cpu = CpuState::new(0x1000, 0x8000);
            cpu.flags.cf = true;
            cpu.gpr[RAX] = 1 << 32 | 9;
            cpu.xmm[0] = 3 << 64 | 1;
            cpu.xmm[1] = 4 << 64 | 7;
            cpu.xmm[2] = 5 << 64 | 2;
            cpu.ymm_high[0] = 42;
            let mut expected = cpu.clone();
            expected.xmm[0] = low;
            expected.ymm_high[0] = upper;
            expected.rip += code.len() as u64;
            let mut tx = CpuTransaction::begin(&mut cpu);
            let insn = decode_bytes(code);
            assert_eq!(execute_inner(&mut tx, &mut memory, &insn), Ok(None));
            assert!(tx.extended.is_none());
            assert_eq!(cpu, expected);
        }
    }

    #[test]
    fn scalar_move_faults_leave_state_intact_before_rollback() {
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RBX] = 0x1ffe;
        cpu.xmm[0] = u128::MAX;
        cpu.ymm_high[0] = 42;
        cpu.flags.zf = true;
        cpu.mxcsr = crate::cpu::Mxcsr(0x1fa1);
        let before = cpu.clone();
        // Load and store xmm0 at [rbx]; only two bytes are mapped.
        for (legacy, vex, opcode) in [
            (0xf3, 0xfa, 0x10), // MOVSS
            (0xf3, 0xfa, 0x11),
            (0xf2, 0xfb, 0x10), // MOVSD
            (0xf2, 0xfb, 0x11),
            (0x66, 0xf9, 0x6e), // MOVD
            (0x66, 0xf9, 0x7e),
            (0xf3, 0xfa, 0x7e), // MOVQ
            (0x66, 0xf9, 0xd6),
        ] {
            for [a, b] in [[legacy, 0x0f], [0xc5, vex]] {
                let insn = decode_bytes(&[a, b, opcode, 0x03]);
                let mut tx = CpuTransaction::begin(&mut cpu);
                assert!(matches!(
                    execute_inner(&mut tx, &mut memory, &insn),
                    Err(ExitReason::MemoryFault(_))
                ));
                assert!(tx.extended.is_none());
                assert_eq!(cpu, before);
            }
        }
    }

    #[test]
    fn gather_fault_rolls_back_completed_lanes() {
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RBX] = 0x1ffc;
        cpu.xmm[1] = 4 << 32;
        cpu.xmm[2] = u128::MAX;
        cpu.ymm_high[0] = 7;
        cpu.ymm_high[2] = 9;
        let before = cpu.clone();
        // vpgatherdd xmm0, [rbx+xmm1], xmm2: only lane zero is mapped.
        let gather = decode_bytes(&[0xc4, 0xe2, 0x69, 0x90, 0x04, 0x0b]);
        assert!(matches!(
            execute(&mut cpu, &mut memory, &gather),
            Err(ExitReason::MemoryFault(_))
        ));
        assert_eq!(cpu, before);
    }

    #[test]
    fn packed_integer_commits_after_the_full_read() {
        let mut memory = memory();
        for ([a, b], upper) in [
            ([0x66, 0x0f], 7), // paddd xmm0, xmm1
            ([0xc5, 0xf9], 0), // vpaddd xmm0, xmm0, xmm1
            ([0xc5, 0xfd], 9), // vpaddd ymm0, ymm0, ymm1
        ] {
            let mut cpu = CpuState::new(0x1000, 0x8000);
            cpu.xmm[0] = 3;
            cpu.xmm[1] = 4;
            cpu.ymm_high[0] = 7;
            cpu.ymm_high[1] = 2;
            cpu.gpr[RBX] = 0x2000;
            let before = cpu.clone();
            let load = decode_bytes(&[a, b, 0xfe, 0x03]);
            let mut tx = CpuTransaction::begin(&mut cpu);
            assert!(matches!(
                execute_inner(&mut tx, &mut memory, &load),
                Err(ExitReason::MemoryFault(_))
            ));
            assert!(tx.extended.is_none());
            assert_eq!(cpu, before);

            let add = decode_bytes(&[a, b, 0xfe, 0xc1]);
            let mut tx = CpuTransaction::begin(&mut cpu);
            assert_eq!(execute_inner(&mut tx, &mut memory, &add), Ok(None));
            assert!(tx.extended.is_none());
            let mut expected = before;
            expected.xmm[0] = 7;
            expected.ymm_high[0] = upper;
            expected.rip += 4;
            assert_eq!(cpu, expected);
        }
    }

    #[test]
    fn vex_arithmetic_commits_after_the_full_read() {
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RBX] = 0x1ff0;
        cpu.xmm[0] = 1;
        cpu.ymm_high[0] = 2;
        let before = cpu.clone();
        let load = decode_bytes(&[0xc5, 0xf4, 0x58, 0x03]); // vaddps ymm0, ymm1, [rbx]
        let mut tx = CpuTransaction::begin(&mut cpu);
        assert!(matches!(
            execute_inner(&mut tx, &mut memory, &load),
            Err(ExitReason::MemoryFault(_))
        ));
        assert!(tx.extended.is_none());
        assert_eq!(cpu, before);

        cpu.xmm[1] = u128::from(1f32.to_bits());
        cpu.ymm_high[1] = u128::from(2f32.to_bits());
        let add = decode_bytes(&[0xc5, 0xf4, 0x58, 0xc1]); // vaddps ymm0, ymm1, ymm1
        let mut tx = CpuTransaction::begin(&mut cpu);
        assert_eq!(execute_inner(&mut tx, &mut memory, &add), Ok(None));
        assert!(tx.extended.is_none());
        assert_eq!(cpu.xmm[0], u128::from(2f32.to_bits()));
        assert_eq!(cpu.ymm_high[0], u128::from(4f32.to_bits()));
    }

    #[test]
    fn packed_move_faults_preserve_both_vector_halves() {
        let mut memory = memory();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.xmm[0] = 1;
        cpu.ymm_high[0] = 2;
        cpu.gpr[RBX] = 0x1ff0;
        let before = cpu.clone();
        // Only the first 16 bytes of the 32-byte operand are mapped.
        for opcode in [0x10, 0x11] {
            let insn = decode_bytes(&[0xc5, 0xfc, opcode, 0x03]);
            assert!(matches!(
                execute(&mut cpu, &mut memory, &insn),
                Err(ExitReason::MemoryFault(_))
            ));
            assert_eq!(cpu, before);
        }
        let aligned = decode_bytes(&[0xc5, 0xfc, 0x28, 0x03]);
        assert_eq!(
            execute(&mut cpu, &mut memory, &aligned),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(cpu, before);
    }

    #[test]
    fn widening_after_a_scalar_write_rolls_back_to_the_start() {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RAX] = 0xAAAA;
        cpu.xmm[3] = 0x1234;
        cpu.flags.zf = true;
        let before = cpu.clone();
        {
            let mut transaction = CpuTransaction::begin(&mut cpu);
            transaction.gpr[RAX] = 0xBBBB;
            transaction.flags.zf = false;
            transaction.df = true;
            // The scalar writes above happen before the vector state is
            // touched, exactly as in an instruction that first updates a
            // register and then reaches the vector arm.
            transaction.widen();
            transaction.xmm[3] = 0;
            transaction.ymm_high[7] = 42;
            transaction.x87_st[5] = [0xab; 10];
            transaction.widen();
            transaction.x87_fip = 0x4567;
            transaction.rollback();
        }
        assert_eq!(cpu, before);
    }

    #[test]
    fn a_normal_instruction_matches_the_interpreter_reference() {
        // add rax, rbx: the interpreter's register fast path and the
        // transactional shared dispatch must agree on the whole CPU state.
        let code = [0x48, 0x01, 0xD8];
        let insn = decode_bytes(&code);
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.gpr[RAX] = 0x7FFF_FFFF_FFFF_FFFF;
        cpu.gpr[RBX] = 1;
        cpu.flags.cf = true;
        cpu.flags.zf = true;

        let mut reference_memory = GuestMemory::new();
        reference_memory
            .map_region_with_data(
                0x1000,
                0x1000,
                MemoryPermissions::READ_WRITE_EXECUTE,
                &code,
            )
            .unwrap();
        let mut interpreter = crate::cpu::Interpreter::new(cpu.clone(), &mut reference_memory, 1);
        assert_eq!(interpreter.step(), Ok(None));
        let expected = interpreter.cpu;

        let mut memory = memory();
        let mut actual = cpu;
        assert_eq!(execute(&mut actual, &mut memory, &insn), Ok(None));
        assert_eq!(actual, expected);
    }
}
