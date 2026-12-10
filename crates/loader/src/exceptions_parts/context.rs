// ---------------------------------------------------------------------------
// CONTEXT records
// ---------------------------------------------------------------------------

fn eflags(cpu: &CpuState) -> u32 {
    let f = cpu.flags;
    2 | u32::from(f.cf)
        | u32::from(f.pf) << 2
        | u32::from(f.af) << 4
        | u32::from(f.zf) << 6
        | u32::from(f.sf) << 7
        | u32::from(cpu.df) << 10
        | u32::from(f.of) << 11
}

/// Write `cpu` as a full x64 `CONTEXT` at `address`.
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

/// Load the integer, flag, instruction pointer and XMM fields of a `CONTEXT`.
fn load_registers(
    memory: &GuestMemory,
    address: u64,
    cpu: &mut CpuState,
) -> Result<(), ExitReason> {
    span(address, CONTEXT_SIZE)?;
    let flags = memory.read_u32(address + 0x44).map_err(fault)?;
    let bit = |n: u32| flags >> n & 1 != 0;
    cpu.flags.cf = bit(0);
    cpu.flags.pf = bit(2);
    cpu.flags.af = bit(4);
    cpu.flags.zf = bit(6);
    cpu.flags.sf = bit(7);
    cpu.df = bit(10);
    cpu.flags.of = bit(11);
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

