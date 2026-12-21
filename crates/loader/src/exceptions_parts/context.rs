// ---------------------------------------------------------------------------
// CONTEXT records
// ---------------------------------------------------------------------------

/// The EFLAGS bits that exist on x86-64 (Intel SDM Vol. 1, 3.4.3): CF, PF,
/// AF, ZF, SF, TF, IF, DF, OF, IOPL, NT, RF, VM, AC, VIF, VIP and ID. Bit 1
/// is fixed one.
const EFLAGS_DEFINED: u32 = 0x003F_7FD5;

/// The bits `CpuState::flags` and `CpuState::df` model with behavior.
const EFLAGS_MODELLED: u32 = 1 << 0   // CF
    | 1 << 2                          // PF
    | 1 << 4                          // AF
    | 1 << 6                          // ZF
    | 1 << 7                          // SF
    | 1 << 10                         // DF
    | 1 << 11; // OF

/// The EFLAGS bits kept in `CpuState::rflags_system`: defined, and not
/// modelled with behavior.
const EFLAGS_SYSTEM: u32 = EFLAGS_DEFINED & !EFLAGS_MODELLED;

fn eflags(cpu: &CpuState) -> u32 {
    let f = cpu.flags;
    2 | u32::from(f.cf)
        | u32::from(f.pf) << 2
        | u32::from(f.af) << 4
        | u32::from(f.zf) << 6
        | u32::from(f.sf) << 7
        | u32::from(cpu.df) << 10
        | u32::from(f.of) << 11
        | cpu.rflags_system & EFLAGS_SYSTEM
}

/// Write `cpu` as a full x64 `CONTEXT` at `address`.
///
/// The integer, flag, instruction pointer and XMM fields are written, plus
/// MXCSR at both places a `CONTEXT` carries it (the header field at 0x34 and
/// the FXSAVE area's copy at 0x118). The segment selectors and the x87 state
/// are left zero: Xenora models neither selectors nor the x87 save area as
/// `CONTEXT` state (see [`load_registers`]).
fn write_context(memory: &mut GuestMemory, address: u64, cpu: &CpuState) -> Result<(), ExitReason> {
    span(address, CONTEXT_SIZE)?;
    memory
        .write_bytes(address, &[0; CONTEXT_SIZE as usize])
        .map_err(fault)?;
    memory
        .write_u32(address + 0x30, CONTEXT_FULL)
        .map_err(fault)?;
    memory
        .write_u32(address + 0x34, cpu.mxcsr.0)
        .map_err(fault)?;
    memory
        .write_u32(address + 0x118, cpu.mxcsr.0)
        .map_err(fault)?;
    store_registers(memory, address, cpu)
}

/// The integer, flag, instruction pointer and XMM fields of a `CONTEXT`.
fn store_registers(
    memory: &mut GuestMemory,
    address: u64,
    cpu: &CpuState,
) -> Result<(), ExitReason> {
    span(address, CONTEXT_SIZE)?;
    memory
        .write_u32(address + 0x44, eflags(cpu))
        .map_err(fault)?;
    for (index, value) in cpu.gpr.iter().enumerate() {
        memory
            .write_u64(address + 0x78 + 8 * index as u64, *value)
            .map_err(fault)?;
    }
    memory.write_u64(address + 0xF8, cpu.rip).map_err(fault)?;
    for (index, value) in cpu.xmm.iter().enumerate() {
        memory
            .write_bytes(address + 0x1A0 + 16 * index as u64, &value.to_le_bytes())
            .map_err(fault)?;
    }
    Ok(())
}

/// Load the integer, flag, instruction pointer, XMM and MXCSR fields of a
/// `CONTEXT`.
///
/// The full EFLAGS word is applied: the arithmetic flags and DF drive the CPU
/// model, and the remaining defined bits (IF, TF, IOPL, NT, RF, VM, AC, VIF,
/// VIP, ID) are kept in `CpuState::rflags_system` so a later capture returns
/// them unchanged. MXCSR comes from the header field at 0x34, which is the
/// one a handler edits; a word with reserved bits set is refused with #GP,
/// as `LDMXCSR` is.
///
/// The segment selectors are not applied. Xenora models no selectors: CS, SS,
/// DS and ES are flat in 64-bit mode, and the FS and GS bases are not part of
/// a `CONTEXT` at all (they live in MSRs), so the thread's TEB mapping in
/// `CpuState::gs_base`/`fs_base` is left as it is.
fn load_registers(
    memory: &GuestMemory,
    address: u64,
    cpu: &mut CpuState,
) -> Result<(), ExitReason> {
    span(address, CONTEXT_SIZE)?;
    let mxcsr = memory.read_u32(address + 0x34).map_err(fault)?;
    if mxcsr & !Mxcsr::WRITABLE != 0 {
        return Err(ExitReason::GeneralProtection);
    }
    cpu.mxcsr = Mxcsr(mxcsr);
    let flags = memory.read_u32(address + 0x44).map_err(fault)?;
    let bit = |n: u32| flags >> n & 1 != 0;
    cpu.flags.cf = bit(0);
    cpu.flags.pf = bit(2);
    cpu.flags.af = bit(4);
    cpu.flags.zf = bit(6);
    cpu.flags.sf = bit(7);
    cpu.df = bit(10);
    cpu.flags.of = bit(11);
    cpu.rflags_system = flags & EFLAGS_SYSTEM;
    for (index, value) in cpu.gpr.iter_mut().enumerate() {
        *value = read_u64(memory, address + 0x78 + 8 * index as u64)?;
    }
    cpu.rip = read_u64(memory, address + 0xF8)?;
    for (index, value) in cpu.xmm.iter_mut().enumerate() {
        let mut bytes = [0; 16];
        memory
            .read_bytes(address + 0x1A0 + 16 * index as u64, &mut bytes)
            .map_err(fault)?;
        *value = u128::from_le_bytes(bytes);
    }
    Ok(())
}
