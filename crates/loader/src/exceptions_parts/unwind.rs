/// What unwinding one frame found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// The language handler and its data, when the frame has one of the
    /// requested type and the address is in the body.
    pub handler: Option<(u64, u64)>,
    pub establisher: u64,
}

/// Guest stack locations from which one virtual unwind restored nonvolatile
/// registers. A zero bit means the unwind did not restore that register; the
/// caller-owned output slot is then left alone.
#[derive(Default)]
struct NonvolatileRestores {
    integer_mask: u16,
    integer: [u64; 16],
    floating_mask: u16,
    floating: [u64; 16],
}

impl NonvolatileRestores {
    fn integer_at(&mut self, register: usize, address: u64) {
        self.integer_mask |= 1 << register;
        self.integer[register] = address;
    }

    fn floating_at(&mut self, register: usize, address: u64) {
        self.floating_mask |= 1 << register;
        self.floating[register] = address;
    }
}

pub(crate) fn read_u64(memory: &GuestMemory, address: u64) -> Result<u64, ExitReason> {
    memory.read_u64(address).map_err(fault)
}

fn pop(memory: &GuestMemory, ctx: &mut CpuState) -> Result<u64, ExitReason> {
    let rsp = ctx.get(Register::Rsp);
    let value = read_u64(memory, rsp)?;
    ctx.set(Register::Rsp, at(rsp, 8)?);
    Ok(value)
}

/// `RtlVirtualUnwind` for one frame: undo its prolog in `ctx` and pop the
/// return address. Unknown unwind versions and operations are refused.
pub(crate) fn virtual_unwind(
    memory: &GuestMemory,
    base: u64,
    entry: u64,
    ctx: &mut CpuState,
    handler_type: u8,
) -> Result<Frame, ExitReason> {
    let mut ignored = NonvolatileRestores::default();
    virtual_unwind_recording(memory, base, entry, ctx, handler_type, &mut ignored)
}

/// [`virtual_unwind`] plus the stack locations of restored nonvolatile state.
fn virtual_unwind_recording(
    memory: &GuestMemory,
    base: u64,
    entry: u64,
    ctx: &mut CpuState,
    handler_type: u8,
    restores: &mut NonvolatileRestores,
) -> Result<Frame, ExitReason> {
    let pc = ctx.rip;
    span(entry, 12)?;
    let begin = at(base, u64::from(memory.read_u32(entry).map_err(fault)?))?;
    let end = at(base, u64::from(memory.read_u32(entry + 4).map_err(fault)?))?;
    let info = at(base, u64::from(memory.read_u32(entry + 8).map_err(fault)?))?;
    span(info, UNWIND_INFO_SPAN)?;
    let offset = pc.checked_sub(begin).ok_or(ExitReason::InvalidUnwind)?;
    let header = memory.read_u32(info).map_err(fault)?.to_le_bytes();
    let (flags, prolog) = (header[0] >> 3, u64::from(header[1]));
    let (frame_register, frame_offset) = (header[3] & 0xF, u64::from(header[3] >> 4) * 16);
    let in_prolog = offset < prolog;

    let establisher = if frame_register != 0 && fp_in_effect(memory, info, offset, in_prolog)? {
        ctx.gpr[frame_register as usize]
            .checked_sub(frame_offset)
            .ok_or(ExitReason::InvalidUnwind)?
    } else {
        ctx.get(Register::Rsp)
    };

    if !in_prolog && unwind_epilog(memory, begin, end, frame_register, ctx, restores)? {
        return Ok(Frame {
            handler: None,
            establisher,
        });
    }

    let primary = info;
    let mut info = info;
    let mut skip_after = in_prolog.then_some(offset);
    let mut machine_frame = false;
    for depth in 0.. {
        if depth > MAX_CHAIN {
            return Err(ExitReason::InvalidUnwind);
        }
        let header = memory.read_u32(info).map_err(fault)?.to_le_bytes();
        if header[0] & 0x7 != 1 {
            return Err(ExitReason::InvalidUnwind);
        }
        let count = u64::from(header[2]);
        machine_frame |= apply_codes(memory, info, count, skip_after, establisher, ctx, restores)?;
        if (header[0] >> 3) & UNW_FLAG_CHAININFO == 0 {
            break;
        }
        // The chained entry is the function's primary entry; its prolog ran in full.
        let chained = info + 4 + 2 * ((count + 1) & !1);
        info = at(
            base,
            u64::from(memory.read_u32(chained + 8).map_err(fault)?),
        )?;
        span(info, UNWIND_INFO_SPAN)?;
        skip_after = None;
    }

    let handler =
        if !in_prolog && flags & handler_type & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
            let slot = primary + 4 + 2 * ((u64::from(header[2]) + 1) & !1);
            let rva = u64::from(memory.read_u32(slot).map_err(fault)?);
            Some((at(base, rva)?, slot + 4))
        } else {
            None
        };
    if !machine_frame {
        ctx.rip = pop(memory, ctx)?;
    }
    Ok(Frame {
        handler,
        establisher,
    })
}

/// Slots each unwind operation uses, or `None` for an operation the public
/// pages do not describe.
fn slots(op: u8, op_info: u8) -> Option<u64> {
    Some(match op {
        0 | 2 | 3 | 10 => 1,
        1 if op_info == 0 => 2,
        1 if op_info == 1 => 3,
        4 | 8 => 2,
        5 | 9 => 3,
        _ => return None,
    })
}

fn code(memory: &GuestMemory, info: u64, index: u64) -> Result<(u8, u8, u8), ExitReason> {
    let raw = memory.read_u16(info + 4 + 2 * index).map_err(fault)?;
    Ok((raw as u8, (raw >> 8) as u8 & 0xF, (raw >> 12) as u8))
}

fn slot(memory: &GuestMemory, info: u64, index: u64) -> Result<u64, ExitReason> {
    Ok(u64::from(
        memory.read_u16(info + 4 + 2 * index).map_err(fault)?,
    ))
}

/// Whether the frame register has been set at `offset`.
fn fp_in_effect(
    memory: &GuestMemory,
    info: u64,
    offset: u64,
    in_prolog: bool,
) -> Result<bool, ExitReason> {
    if !in_prolog {
        return Ok(true);
    }
    let count = u64::from(memory.read_u8(info + 2).map_err(fault)?);
    let mut index = 0;
    while index < count {
        let (code_offset, op, op_info) = code(memory, info, index)?;
        if op == 3 {
            return Ok(u64::from(code_offset) <= offset);
        }
        index += slots(op, op_info).ok_or(ExitReason::InvalidUnwind)?;
    }
    Ok(false)
}

/// Undo the unwind codes of one `UNWIND_INFO`. Codes whose instruction has not
/// run yet (offset beyond `skip_after`) are skipped. Returns whether a machine
/// frame was popped.
fn apply_codes(
    memory: &GuestMemory,
    info: u64,
    count: u64,
    skip_after: Option<u64>,
    establisher: u64,
    ctx: &mut CpuState,
    restores: &mut NonvolatileRestores,
) -> Result<bool, ExitReason> {
    let mut index = 0;
    let mut machine_frame = false;
    while index < count {
        let (code_offset, op, op_info) = code(memory, info, index)?;
        let used = slots(op, op_info).ok_or(ExitReason::InvalidUnwind)?;
        if index + used > count {
            return Err(ExitReason::InvalidUnwind);
        }
        if skip_after.is_some_and(|offset| u64::from(code_offset) > offset) {
            index += used;
            continue;
        }
        let rsp = ctx.get(Register::Rsp);
        let register = op_info as usize;
        let far = || -> Result<u64, ExitReason> {
            Ok(slot(memory, info, index + 1)? | slot(memory, info, index + 2)? << 16)
        };
        match op {
            0 => {
                let address = rsp;
                ctx.gpr[register] = pop(memory, ctx)?;
                restores.integer_at(register, address);
            }
            1 => {
                let size = if op_info == 0 {
                    slot(memory, info, index + 1)? * 8
                } else {
                    far()?
                };
                ctx.set(Register::Rsp, at(rsp, size)?);
            }
            2 => ctx.set(Register::Rsp, at(rsp, u64::from(op_info) * 8 + 8)?),
            3 => ctx.set(Register::Rsp, establisher),
            4 => {
                let address = at(establisher, slot(memory, info, index + 1)? * 8)?;
                ctx.gpr[register] = read_u64(memory, address)?;
                restores.integer_at(register, address);
            }
            5 => {
                let address = at(establisher, far()?)?;
                ctx.gpr[register] = read_u64(memory, address)?;
                restores.integer_at(register, address);
            }
            8 | 9 => {
                let offset = if op == 8 {
                    slot(memory, info, index + 1)? * 16
                } else {
                    far()?
                };
                let address = at(establisher, offset)?;
                let low = read_u64(memory, address)?;
                let high = read_u64(memory, at(address, 8)?)?;
                ctx.xmm[register] = u128::from(low) | u128::from(high) << 64;
                restores.floating_at(register, address);
            }
            10 => {
                let frame = at(rsp, if op_info == 1 { 8 } else { 0 })?;
                ctx.rip = read_u64(memory, frame)?;
                ctx.set(Register::Rsp, read_u64(memory, at(frame, 24)?)?);
                machine_frame = true;
            }
            _ => return Err(ExitReason::InvalidUnwind),
        }
        index += used;
    }
    Ok(machine_frame)
}

/// When `ctx.rip` starts or is inside an epilog of one of the forms the
/// `RtlVirtualUnwind` page lists, finish it in `ctx` and return true. The
/// epilog is: at most one `add rsp, imm` or `lea rsp, [frame + disp]`, then
/// pops, then `ret`, `rep ret`, `ret imm16`, a `jmp` leaving the function,
/// `jmp qword [rip + disp32]` or `rex.w jmp reg`. Anything else is body code.
fn unwind_epilog(
    memory: &GuestMemory,
    begin: u64,
    end: u64,
    frame_register: u8,
    ctx: &mut CpuState,
    restores: &mut NonvolatileRestores,
) -> Result<bool, ExitReason> {
    let byte = |address: u64| memory.fetch_instruction_byte(address).map_err(fault);
    // An epilog is at most 64 bytes: one adjustment, 16 pops and a jump.
    if ctx.rip.checked_add(64).is_none() {
        return Ok(false);
    }
    let mut pc = ctx.rip;
    let mut trial = ctx.clone();
    let rsp = trial.get(Register::Rsp);
    // add rsp, imm8 / imm32
    if byte(pc)? == 0x48 && matches!(byte(pc + 1)?, 0x83 | 0x81) && byte(pc + 2)? == 0xC4 {
        let (size, len) = if byte(pc + 1)? == 0x83 {
            (byte(pc + 3)? as i8 as i64 as u64, 4)
        } else {
            (u64::from(memory_u32(memory, pc + 3)?), 7)
        };
        trial.set(Register::Rsp, rsp.wrapping_add(size));
        pc += len;
    } else if matches!(byte(pc)?, 0x48 | 0x49) && byte(pc + 1)? == 0x8D {
        // lea rsp, [frame register + disp8/disp32]. An r/m field of 100 is
        // followed by a SIB byte. Under REX.B, SIB 0x24 (no index, base 100)
        // is R12, which can be a frame register. Any other SIB byte adds an
        // index or names another base. Without REX.B the base is RSP, and
        // Microsoft's "x64 prolog and epilog" page rules out `lea rsp,
        // constant[rsp]` in an epilog.
        let modrm = byte(pc + 2)?;
        let rex_b = byte(pc)? == 0x49;
        let rm = (modrm & 7) | if rex_b { 8 } else { 0 };
        let sib = u64::from(modrm & 7 == 4);
        if sib == 1 && !(rex_b && byte(pc + 3)? == 0x24) {
            return Ok(false);
        }
        let disp = match modrm >> 6 {
            1 => Some((byte(pc + 3 + sib)? as i8 as i64 as u64, 4 + sib)),
            2 => Some((
                memory_u32(memory, pc + 3 + sib)? as i32 as i64 as u64,
                7 + sib,
            )),
            _ => None,
        };
        let Some((disp, len)) = disp.filter(|_| (modrm >> 3) & 7 == 4 && rm == frame_register)
        else {
            return Ok(false);
        };
        trial.set(Register::Rsp, trial.gpr[rm as usize].wrapping_add(disp));
        pc += len;
    }
    let mut pops = Vec::new();
    loop {
        let (rex, op) = match byte(pc)? {
            0x41 => (8, byte(pc + 1)?),
            op => (0, op),
        };
        if !(0x58..=0x5F).contains(&op) || pops.len() == 16 {
            break;
        }
        pops.push(rex + (op - 0x58) as usize);
        pc += if rex == 8 { 2 } else { 1 };
    }
    let terminator = match byte(pc)? {
        0xC3 => true,
        0xF3 => byte(pc + 1)? == 0xC3,
        0xC2 => true,
        0xEB | 0xE9 => {
            let (rel, len) = if byte(pc)? == 0xEB {
                (byte(pc + 1)? as i8 as i64, 2)
            } else {
                (memory_u32(memory, pc + 1)? as i32 as i64, 5)
            };
            let target = (pc + len).wrapping_add(rel as u64);
            target < begin || target >= end
        }
        0xFF => byte(pc + 1)? == 0x25,
        0x48 | 0x49 => byte(pc + 1)? == 0xFF && (byte(pc + 2)? & 0xF8) == 0xE0,
        _ => false,
    };
    if !terminator {
        return Ok(false);
    }
    for register in pops {
        let address = trial.get(Register::Rsp);
        trial.gpr[register] = pop(memory, &mut trial)?;
        restores.integer_at(register, address);
    }
    trial.rip = pop(memory, &mut trial)?;
    if byte(pc)? == 0xC2 {
        let extra = u64::from(memory.fetch_instruction_byte(pc + 1).map_err(fault)?)
            | u64::from(memory.fetch_instruction_byte(pc + 2).map_err(fault)?) << 8;
        let rsp = trial.get(Register::Rsp);
        trial.set(Register::Rsp, at(rsp, extra)?);
    }
    *ctx = trial;
    Ok(true)
}

fn memory_u32(memory: &GuestMemory, address: u64) -> Result<u32, ExitReason> {
    let mut value = 0;
    for index in 0..4 {
        value |= u32::from(
            memory
                .fetch_instruction_byte(address + index)
                .map_err(fault)?,
        ) << (8 * index);
    }
    Ok(value)
}

