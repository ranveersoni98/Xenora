fn execute_wave(
    program: &[DecodedInstruction],
    wave_input: &[u32],
    buffer: &[u32],
    wave_start: usize,
    memory: &mut [u32],
    normal_writes: &mut [bool],
    atomic_writes: &mut [bool],
) -> Result<(), ReferenceError> {
    let lanes = wave_input.len();
    let mut registers = vec![[None::<u32>; 256]; lanes];
    let expose_index = uses_indexed_buffer_memory(program)
        || program.iter().any(|instruction| {
            matches!(instruction.op, Op::FlatLoad { .. } | Op::FlatStore { .. })
        });
    let mut output_proof = expose_index.then(OutputProof::new);
    let mut scalar_dynamic = [false; 128];
    let mut runtime_masks = [false; 128];
    let mut mask_scc = false;
    let mut proof_scc_dynamic = false;
    let mut proof_region_end = 0;
    let mut runtime_branches = Vec::new();
    for (lane, lane_registers) in registers.iter_mut().enumerate() {
        if expose_index {
            lane_registers[0] = Some((wave_start + lane) as u32);
        }
    }
    let mut scalars = [None; 128];
    let mut exec = u32::MAX;
    scalars[EXEC_LO] = Some(exec);
    let mut scc = None;
    // SGPRs holding a loaded value, or one computed from such, and whether SCC
    // came from one. Only the rules for skipped code depend on this.
    let mut loaded = [false; 128];
    let mut runtime_scc = false;
    // Whether VCC_LO was last written by a compare with nonzero EXEC.
    let mut lane_derived_vcc = false;
    let mut pending_read: Option<PendingVmem> = None;
    // Destinations of scalar loads without a completed wait, and their values.
    let mut pending_scalars: Vec<(usize, u32)> = Vec::new();
    let mut pending_write = vec![false; lanes];
    let mut store_executed = vec![false; lanes];
    // Per-lane values of one outstanding returning DS instruction, completed
    // by `s_waitcnt lgkmcnt(0)`. The first tuple is the first destination.
    let mut pending_ds_return: Option<PendingDsReturn> = None;
    // The bounded synthetic workgroup has one 1024-byte LDS allocation,
    // zero-initialized before the wave starts.
    let mut lds = [0_u32; 256];
    // Xenora's bounded scratch allocation is 64 zero-initialized private bytes
    // per work-item. It is thread memory, so lanes never share or alias it.
    let mut scratch = vec![[0_u8; 64]; lanes];
    // Typed-image stores mutate an overlay of the descriptor backing bytes so a
    // completed store can be observed by a later typed load in the same wave.
    let mut image_texture = None::<Vec<u8>>;
    // Index-based control flow so backward branches can rewind the cursor;
    // the fuel bound turns non-terminating loops into execution errors.
    let mut fuel = 1_000_000usize;
    let mut pc = 0;
    while pc < program.len() {
        fuel = fuel.checked_sub(1).ok_or_else(|| {
            error(
                program[pc].offset,
                "loop does not terminate within the execution budget",
            )
        })?;
        let position = pc;
        let DecodedInstruction { offset, op, .. } = program[pc];
        pc += 1;
        let read_scalar = |source| match source {
            Source::Register(register) => {
                let index = usize::from(register);
                if pending_scalars.iter().any(|(slot, _)| *slot == index) {
                    return Err(error(offset, "SGPR read before scalar load wait"));
                }
                scalars[index].ok_or_else(|| error(offset, "read from uninitialized SGPR"))
            }
            Source::Immediate(value) => Ok(value),
        };
        let runtime_exec = scalar_dynamic[EXEC_LO];
        let mask_source = scalar_sources(op).any(|slot| runtime_masks[slot]);
        let reads_mask_scc = matches!(
            op,
            Op::Scalar(
                ScalarAlu::Select | ScalarAlu::AddWithCarry | ScalarAlu::SubtractWithBorrow,
                ..
            ) | Op::ScalarImmediate(ScalarImmediate::ConditionalMove, ..)
        );
        let saveexec = matches!(
            op,
            Op::ScalarUnary(
                ScalarUnary::AndSaveExec | ScalarUnary::OrSaveExec | ScalarUnary::XorSaveExec,
                ..
            )
        );
        let restore = matches!(op, Op::ScalarMove(dst, Source::Register(src))
            if usize::from(dst) == EXEC_LO && usize::from(src) != VCC_LO && runtime_masks[usize::from(src)]);
        if (mask_source && !saveexec && !restore) || (reads_mask_scc && mask_scc) {
            return Err(error(
                offset,
                "scalar arithmetic on a run-time mask is unsupported",
            ));
        }
        if let Op::ScalarMove(dst, Source::Register(src)) = op
            && usize::from(dst) == EXEC_LO
            && scalar_dynamic[usize::from(src)]
            && !restore
        {
            return Err(error(offset, "EXEC restore requires a saved run-time mask"));
        }
        if saveexec && scalar_sources(op).any(|slot| scalar_dynamic[slot] && !runtime_masks[slot]) {
            return Err(error(
                offset,
                "EXEC-writing form requires a known or run-time mask source",
            ));
        }
        if runtime_exec
            && matches!(
                op,
                Op::Load { .. }
                    | Op::Store { .. }
                    | Op::FlatLoad { .. }
                    | Op::FlatStore { .. }
                    | Op::ScratchLoad { .. }
                    | Op::ScratchStore { .. }
                    | Op::AtomicAdd { .. }
                    | Op::AtomicCmpSwap { .. }
                    | Op::ScalarLoad { .. }
                    | Op::WaitRead
                    | Op::WaitWrite
                    | Op::WaitScalar
                    | Op::ImageSample { .. }
                    | Op::ImageLoad { .. }
                    | Op::ImageStore { .. }
                    | Op::DataShareWrite { .. }
                    | Op::DataShareWriteAddTid { .. }
                    | Op::DataSharePermute { .. }
                    | Op::DataShareSwizzle { .. }
                    | Op::DataShareReadAddTid { .. }
                    | Op::DataShareWriteNarrow { .. }
                    | Op::DataShareWriteD16High { .. }
                    | Op::DataShareWrite2 { .. }
                    | Op::DataShareWriteWide { .. }
                    | Op::DataShareWrite2Wide { .. }
                    | Op::DataShareReadNarrow { .. }
                    | Op::DataShareReadD16 { .. }
                    | Op::DataShareRead { .. }
                    | Op::DataShareRead2 { .. }
                    | Op::DataShareReadWide { .. }
                    | Op::DataShareRead2Wide { .. }
                    | Op::DataShareAtomicExchange2 { .. }
                    | Op::DataShareAtomicAdd { .. }
                    | Op::DataShareAtomicAddReturn { .. }
                    | Op::DataShareAtomicAddF32 { .. }
                    | Op::DataShareAtomicBitwise { .. }
                    | Op::DataShareAtomicMinMax { .. }
                    | Op::DataShareAtomicArithmetic { .. }
                    | Op::DataShareAtomicExchange { .. }
                    | Op::Barrier
            )
        {
            return Err(error(
                offset,
                "memory and waits require a compile-time EXEC mask",
            ));
        }
        if runtime_exec
            && matches!(
                op,
                Op::VectorFloat(..)
                    | Op::VectorF16(..)
                    | Op::VectorF16Vop3(..)
                    | Op::VectorF16TernaryVop3(..)
                    | Op::VectorPackF16Vop3(..)
                    | Op::VectorLdexpF16Vop3(..)
                    | Op::VectorFloatVop3(..)
                    | Op::VectorTernaryVop3(..)
                    | Op::Packed(..)
                    | Op::PackedMad(..)
                    | Op::PackedDot(..)
                    | Op::PackedF16(..)
                    | Op::PackedF16Fma(..)
                    | Op::VectorUnary(..)
                    | Op::Swap(..)
                    | Op::VectorIntegerTernary(..)
            )
        {
            return Err(error(
                offset,
                "instruction is outside the bounded run-time EXEC subset",
            ));
        }
        if runtime_exec
            && let Op::VectorInteger(kind, ..) = op
            && !matches!(
                kind,
                VectorInteger::Add
                    | VectorInteger::Select
                    | VectorInteger::AddCarry
                    | VectorInteger::SubtractBorrow { .. }
            )
        {
            return Err(error(
                offset,
                "instruction is outside the bounded run-time EXEC subset",
            ));
        }
        if let Op::ScalarUnary(kind, _, source) = op {
            use ScalarUnary::*;
            let saveexec = matches!(
                kind,
                AndSaveExec
                    | OrSaveExec
                    | XorSaveExec
                    | Andn2SaveExec
                    | Orn2SaveExec
                    | NandSaveExec
                    | NorSaveExec
                    | XnorSaveExec
                    | Andn1SaveExec
                    | Orn1SaveExec
                    | Andn1Wrexec
                    | Andn2Wrexec
            );
            let dynamic_source =
                matches!(source, Source::Register(src) if scalar_dynamic[usize::from(src)]);
            if saveexec
                && (runtime_exec || dynamic_source)
                && !matches!(kind, AndSaveExec | OrSaveExec | XorSaveExec)
            {
                return Err(error(offset, "unsupported run-time EXEC-writing form"));
            }
        }
        if let Some(proof) = &mut output_proof {
            // An input-dependent branch cannot establish a known address for
            // a destination written on only one runtime path.
            let conditional_target = match op {
                Op::Branch {
                    target,
                    condition: BranchCondition::SccZero,
                } if proof_scc_dynamic => Some(target),
                Op::Branch {
                    target,
                    condition: BranchCondition::VccZero | BranchCondition::VccNonzero,
                } if scalar_dynamic[VCC_LO] => Some(target),
                Op::Branch {
                    target,
                    condition: BranchCondition::ExecZero | BranchCondition::ExecNonzero,
                } if scalar_dynamic[EXEC_LO] => Some(target),
                _ => None,
            };
            if let Some(end) = conditional_target {
                let following = &program[position + 1..];
                proof_region_end = following
                    .iter()
                    .take_while(|insn| insn.offset < end)
                    .filter_map(|insn| match insn.op {
                        Op::Branch {
                            target,
                            condition: BranchCondition::Always,
                        } => Some(target),
                        _ => None,
                    })
                    .fold(end, usize::max);
                for instruction in following
                    .iter()
                    .take_while(|insn| insn.offset < proof_region_end)
                {
                    proof.step(instruction.op, 1, |_| None, instruction.offset)?;
                }
            }
            let proof_exec = if scalar_dynamic[EXEC_LO] || offset < proof_region_end {
                1
            } else {
                exec
            };
            proof.step(
                op,
                proof_exec,
                |src| {
                    if scalar_dynamic[usize::from(src)] {
                        None
                    } else {
                        scalars[usize::from(src)]
                    }
                },
                offset,
            )?;
        }
        let proof_exec = if runtime_exec { 1 } else { exec };
        {
            let source_dynamic = scalar_sources(op).any(|slot| scalar_dynamic[slot]);
            let old_exec_dynamic = scalar_dynamic[EXEC_LO];
            if let Some(destination) = scalar_destination(op) {
                runtime_masks[destination] = match op {
                    Op::CompareVop3 { dst, .. } => usize::from(dst) != VCC_LO || proof_exec != 0,
                    _ => restore,
                };
                scalar_dynamic[destination] = source_dynamic || runtime_masks[destination];
            }
            match op {
                Op::ScalarLoad { data, dwords, .. } => {
                    let start = usize::from(data);
                    scalar_dynamic[start..start + usize::from(dwords)].fill(true);
                    runtime_masks[start..start + usize::from(dwords)].fill(false);
                }
                Op::ReadFirstLane(dst, CompareSource::Vector(_)) => {
                    // The SGPR holds lane 0's vector value, which varies by
                    // wave even when this wave's concrete value is known.
                    scalar_dynamic[usize::from(dst)] = true;
                    runtime_masks[usize::from(dst)] = false;
                }
                Op::ScalarUnary(kind, dst, _) => {
                    use ScalarUnary::*;
                    match kind {
                        AndSaveExec | OrSaveExec | XorSaveExec | Andn2SaveExec | Orn2SaveExec
                        | NandSaveExec | NorSaveExec | XnorSaveExec | Andn1SaveExec
                        | Orn1SaveExec | Andn1Wrexec | Andn2Wrexec => {
                            let dynamic = source_dynamic || old_exec_dynamic;
                            scalar_dynamic[usize::from(dst)] =
                                if matches!(kind, Andn1Wrexec | Andn2Wrexec) {
                                    dynamic
                                } else {
                                    old_exec_dynamic
                                };
                            scalar_dynamic[EXEC_LO] = dynamic;
                            runtime_masks[usize::from(dst)] = old_exec_dynamic;
                            runtime_masks[EXEC_LO] = dynamic;
                            mask_scc = dynamic;
                            proof_scc_dynamic = dynamic;
                        }
                        Not | CountZeros | CountOnes | Absolute => {
                            proof_scc_dynamic = source_dynamic;
                            mask_scc = false;
                        }
                        _ => {}
                    }
                }
                Op::Scalar(kind, dst, ..) => {
                    use ScalarAlu::*;
                    let reads_scc = matches!(kind, AddWithCarry | SubtractWithBorrow | Select);
                    let dynamic = source_dynamic || (reads_scc && proof_scc_dynamic);
                    scalar_dynamic[usize::from(dst)] = dynamic;
                    if !matches!(kind, Select | Multiply | MultiplyHigh { .. } | BitfieldMask) {
                        proof_scc_dynamic = dynamic;
                        mask_scc = false;
                    }
                }
                Op::ScalarImmediate(kind, dst, ..) => match kind {
                    ScalarImmediate::ConditionalMove => {
                        scalar_dynamic[usize::from(dst)] |= proof_scc_dynamic
                    }
                    ScalarImmediate::Compare(_) | ScalarImmediate::Add => {
                        proof_scc_dynamic = source_dynamic;
                        mask_scc = false;
                    }
                    _ => {}
                },
                Op::CompareEqual(..)
                | Op::ScalarCompare(..)
                | Op::ScalarCompare64 { .. }
                | Op::ScalarBitTest { .. } => {
                    proof_scc_dynamic = source_dynamic;
                    mask_scc = false;
                }
                Op::Compare(..)
                | Op::WideCompare(..)
                | Op::VectorInteger(
                    VectorInteger::AddCarry | VectorInteger::SubtractBorrow { .. },
                    ..,
                ) => {
                    scalar_dynamic[VCC_LO] = proof_exec != 0;
                    runtime_masks[VCC_LO] = proof_exec != 0;
                }
                _ => {}
            }
        }
        let runtime = scalar_sources(op).any(|slot| loaded[slot]);
        if let Some(destination) = scalar_destination(op) {
            if pending_scalars.iter().any(|(slot, _)| *slot == destination) {
                return Err(error(offset, "SGPR write before scalar load wait"));
            }
            loaded[destination] = runtime;
        }
        let read = |lane: usize, register: u8| {
            if pending_vmem_contains(&pending_read, register) {
                return Err(error(offset, "VGPR read before load wait"));
            }
            registers[lane][usize::from(register)]
                .ok_or_else(|| error(offset, "read from uninitialized VGPR"))
        };
        // Lanes that execute a vector ALU instruction under the current EXEC.
        let executes = |lane: usize| exec & (1 << lane) != 0;
        if exec == 0
            && matches!(
                op,
                Op::DataSharePermute { .. } | Op::DataShareSwizzle { .. }
            )
        {
            continue;
        }
        let ds_returning = matches!(
            op,
            Op::DataShareReadNarrow { .. }
                | Op::DataShareReadD16 { .. }
                | Op::DataShareRead { .. }
                | Op::DataShareReadAddTid { .. }
                | Op::DataSharePermute { .. }
                | Op::DataShareSwizzle { .. }
                | Op::DataShareRead2 { .. }
                | Op::DataShareReadWide { .. }
                | Op::DataShareRead2Wide { .. }
                | Op::DataShareAtomicExchange2 { .. }
                | Op::DataShareAtomicAddReturn { .. }
                | Op::DataShareAtomicAddF32 { dst: Some(_), .. }
                | Op::DataShareAtomicBitwise { dst: Some(_), .. }
                | Op::DataShareAtomicMinMax { dst: Some(_), .. }
                | Op::DataShareAtomicArithmetic { dst: Some(_), .. }
                | Op::DataShareAtomicExchange { dst: Some(_), .. }
        );
        if ds_returning {
            let (dst, width) = match op {
                Op::DataShareReadWide { dst, dwords, .. } => (dst, usize::from(dwords)),
                Op::DataShareRead2Wide { dst, .. } => (dst, 4),
                Op::DataShareReadNarrow { dst, .. }
                | Op::DataShareReadD16 { dst, .. }
                | Op::DataShareReadAddTid { dst, .. } => (dst, 1),
                Op::DataShareRead { dst, .. }
                | Op::DataSharePermute { dst, .. }
                | Op::DataShareSwizzle { dst, .. }
                | Op::DataShareAtomicAddReturn { dst, .. }
                | Op::DataShareAtomicAddF32 { dst: Some(dst), .. }
                | Op::DataShareAtomicBitwise { dst: Some(dst), .. }
                | Op::DataShareAtomicMinMax { dst: Some(dst), .. }
                | Op::DataShareAtomicArithmetic { dst: Some(dst), .. }
                | Op::DataShareAtomicExchange { dst: Some(dst), .. } => (dst, 1),
                Op::DataShareRead2 { dst, .. } | Op::DataShareAtomicExchange2 { dst, .. } => {
                    (dst, 2)
                }
                _ => unreachable!(),
            };
            if pending_ds_return.is_some() {
                return Err(error(offset, "overlapping data-share return"));
            }
            for slot in usize::from(dst)..usize::from(dst) + width {
                let register = u8::try_from(slot)
                    .map_err(|_| error(offset, "data-share destination exceeds v255"))?;
                if register == 0 || pending_vmem_contains(&pending_read, register) {
                    return Err(error(
                        offset,
                        "data-share return writes immutable or pending VGPR",
                    ));
                }
            }
        }
        if exec != u32::MAX || runtime_exec {
            match op {
                Op::Move(dst, _)
                | Op::MoveScalar(dst, _)
                | Op::Add(dst, ..)
                | Op::Vector(_, dst, ..)
                | Op::VectorInteger(_, dst, ..)
                | Op::VectorFloat(_, dst, ..)
                | Op::VectorUnary(_, dst, _)
                | Op::Packed(_, dst, ..)
                | Op::PackedMad(_, dst, ..)
                | Op::PackedDot(_, dst, ..)
                | Op::PackedF16(_, dst, ..)
                | Op::PackedF16Fma(dst, ..)
                | Op::Swap(dst, _) => {
                    if (exec != 0 || runtime_exec)
                        && registers
                            .iter()
                            .any(|lane| lane[usize::from(dst)].is_none())
                    {
                        return Err(error(offset, "partial EXEC requires an initialized VGPR"));
                    }
                    // As in translation, an SGPR source must be known even for an inactive lane.
                    if let Op::MoveScalar(_, src) = op
                        && (exec != 0 || runtime_exec)
                    {
                        read_scalar(Source::Register(src))?;
                    }
                }
                Op::Load { .. }
                | Op::Store { .. }
                | Op::FlatLoad { .. }
                | Op::FlatStore { .. }
                | Op::AtomicAdd { .. }
                | Op::AtomicCmpSwap { .. } => {
                    return Err(error(offset, "vector memory requires full Wave32 EXEC"));
                }
                Op::DataShareWrite { .. }
                | Op::DataShareWriteAddTid { .. }
                | Op::DataShareReadAddTid { .. }
                | Op::DataShareWriteNarrow { .. }
                | Op::DataShareWriteD16High { .. }
                | Op::DataShareWrite2 { .. }
                | Op::DataShareWriteWide { .. }
                | Op::DataShareWrite2Wide { .. }
                | Op::DataShareReadNarrow { .. }
                | Op::DataShareReadD16 { .. }
                | Op::DataShareRead { .. }
                | Op::DataShareRead2 { .. }
                | Op::DataShareReadWide { .. }
                | Op::DataShareRead2Wide { .. }
                | Op::DataShareAtomicExchange2 { .. }
                | Op::DataShareAtomicAdd { .. }
                | Op::DataShareAtomicAddReturn { .. }
                | Op::DataShareAtomicAddF32 { .. }
                | Op::DataShareAtomicBitwise { .. }
                | Op::DataShareAtomicMinMax { .. }
                | Op::DataShareAtomicArithmetic { .. }
                | Op::DataShareAtomicExchange { .. }
                | Op::Barrier => {
                    return Err(error(
                        offset,
                        "data-share memory or barrier requires full Wave32 EXEC",
                    ));
                }
                _ => {}
            }
        }
        if runtime_exec {
            let vgprs = match op {
                Op::Move(_, Source::Register(src)) => vec![src],
                Op::Add(_, left, right) | Op::Vector(_, _, left, right) => vec![left, right],
                Op::VectorInteger(_, _, source, right) => {
                    let mut registers = vec![right];
                    match source {
                        CompareSource::Vector(src) => registers.push(src),
                        CompareSource::Scalar(src) => {
                            read_scalar(Source::Register(src))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    registers
                }
                Op::Compare(_, source, right) => {
                    let mut registers = vec![right];
                    match source {
                        CompareSource::Vector(src) => registers.push(src),
                        CompareSource::Scalar(src) => {
                            read_scalar(Source::Register(src))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    registers
                }
                _ => Vec::new(),
            };
            for register in vgprs {
                for lane in 0..lanes {
                    read(lane, register)?;
                }
            }
        }
        // Per-lane results of a vector ALU instruction, applied after all lanes read.
        let mut results: Vec<Option<(u8, u32)>> = vec![None; lanes];
        // Multi-dword LDS instructions publish all components after the same wait.
        let mut extra_ds_results = vec![[None; 3]; if ds_returning { lanes } else { 0 }];
        match op {
            Op::Load {
                data: dst,
                index,
                width,
                ..
            } => {
                let ds_pending = pending_ds_return.as_ref().is_some_and(|returned| {
                    let span =
                        usize::from(dst)..usize::from(dst) + usize::from(load_dword_span(width));
                    returned
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|(register, _)| span.contains(&usize::from(*register)))
                });
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid load destination or overlapping load",
                    ));
                }
                if ds_pending {
                    return Err(error(
                        offset,
                        "load overlaps an outstanding data-share return",
                    ));
                }
                let dwords = load_dword_span(width);
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let word = usize::try_from(index_value).ok();
                    for component in 0..dwords {
                        let slot = word.and_then(|word| word.checked_add(usize::from(component)));
                        let raw = slot.and_then(|slot| buffer.get(slot)).copied().unwrap_or(0);
                        writes.push((lane, dst + component, load_subword(width, raw)));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::TypedLoad {
                data: dst,
                index,
                components,
                ..
            } => {
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid load destination or overlapping load",
                    ));
                }
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let base = u64::from(index_value.wrapping_mul(u32::from(components)));
                    let in_range = base + u64::from(components) <= buffer.len() as u64;
                    for component in 0..components {
                        let raw = if in_range {
                            buffer[(base + u64::from(component)) as usize]
                        } else {
                            0
                        };
                        writes.push((lane, dst + component, raw));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::ScratchLoad {
                data: dst,
                addr,
                kind,
                imm,
            } => {
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid scratch load destination or overlapping load",
                    ));
                }
                if pending_write.iter().any(|pending| *pending) {
                    return Err(error(offset, "scratch load before the store wait"));
                }
                for component in 0..kind.span() {
                    if pending_ds_return.as_ref().is_some_and(|returned| {
                        returned
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|(register, _)| *register == dst + component)
                    }) {
                        return Err(error(offset, "VGPR writes pending a data-share wait"));
                    }
                }
                let width_bytes = kind.bytes();
                let mut writes = Vec::new();
                for (lane, lane_memory) in scratch.iter().enumerate().take(lanes) {
                    let signed_byte = i64::from(read(lane, addr)?) + i64::from(imm);
                    let in_range = signed_byte >= 0 && signed_byte + width_bytes as i64 <= 64;
                    let byte = signed_byte.max(0) as u64;
                    for component in 0..kind.span() {
                        let component_bytes = if kind.dword_components() {
                            4
                        } else {
                            kind.bytes()
                        };
                        let base = byte
                            + if kind.dword_components() {
                                u64::from(component) * 4
                            } else {
                                0
                            };
                        let mut raw = 0_u32;
                        if in_range {
                            for byte_index in 0..component_bytes {
                                raw |= u32::from(lane_memory[(base + byte_index) as usize])
                                    << (byte_index * 8);
                            }
                        }
                        let value = match kind {
                            ScratchLoadKind::S8 if raw & 0x80 != 0 => raw | 0xffff_ff00,
                            ScratchLoadKind::S16 if raw & 0x8000 != 0 => raw | 0xffff_0000,
                            _ => raw,
                        };
                        writes.push((lane, dst + component, value));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::ScratchStore {
                data: src,
                addr,
                kind,
                imm,
            } => {
                if pending_read.is_some() {
                    return Err(error(offset, "scratch store before the load wait"));
                }
                let width_bytes = kind.bytes();
                for lane in 0..lanes {
                    let signed_byte = i64::from(read(lane, addr)?) + i64::from(imm);
                    let in_range = signed_byte >= 0 && signed_byte + width_bytes as i64 <= 64;
                    let byte = signed_byte.max(0) as u64;
                    let mut values = Vec::new();
                    for component in 0..kind.span() {
                        values.push(read(lane, src + component)?);
                    }
                    if in_range {
                        for (component, value) in values.into_iter().enumerate() {
                            let component_bytes = if kind.dword_components() {
                                4
                            } else {
                                kind.bytes()
                            };
                            let base = byte
                                + if kind.dword_components() {
                                    component as u64 * 4
                                } else {
                                    0
                                };
                            for byte_index in 0..component_bytes {
                                scratch[lane][(base + byte_index) as usize] =
                                    (value >> (byte_index * 8)) as u8;
                            }
                        }
                    }
                    pending_write[lane] = true;
                }
            }
            Op::FlatLoad {
                data: dst,
                addr,
                dwords,
            } => {
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid load destination or overlapping load",
                    ));
                }
                for component in 0..dwords {
                    if pending_ds_return.as_ref().is_some_and(|returned| {
                        returned
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|(register, _)| *register == dst + component)
                    }) {
                        return Err(error(offset, "VGPR writes pending a data-share wait"));
                    }
                }
                let width_bytes = u32::from(dwords) * 4;
                let aperture_words = buffer.len() * 4;
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let low = read(lane, addr)?;
                    let high = read(lane, addr + 1)?;
                    if high != 0 {
                        return Err(error(offset, "flat load outside the input aperture"));
                    }
                    if !low.is_multiple_of(width_bytes) {
                        return Err(error(offset, "misaligned flat address"));
                    }
                    let word = u64::from(low / 4);
                    for component in 0..u64::from(dwords) {
                        let slot = word + component;
                        if slot >= aperture_words as u64 {
                            return Err(error(offset, "flat address outside the aperture"));
                        }
                        let value = buffer.get(slot as usize).copied().unwrap_or(0);
                        writes.push((lane, dst + component as u8, value));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::FlatStore {
                data: src,
                addr,
                dwords,
            } => {
                let width_bytes = u32::from(dwords) * 4;
                for (lane, lane_pending) in pending_write.iter_mut().enumerate() {
                    let low = read(lane, addr)?;
                    let high = read(lane, addr + 1)?;
                    if high != 1 {
                        return Err(error(offset, "flat store outside the output aperture"));
                    }
                    if !low.is_multiple_of(width_bytes) {
                        return Err(error(offset, "misaligned flat address"));
                    }
                    let word = u64::from(low / 4);
                    let mut values = Vec::new();
                    for component in 0..dwords {
                        values.push(read(lane, src + component)?);
                    }
                    for (component, value) in values.into_iter().enumerate() {
                        let slot = word + component as u64;
                        if slot >= memory.len() as u64 {
                            return Err(error(offset, "flat address outside the aperture"));
                        }
                        let slot = slot as usize;
                        if normal_writes[slot] {
                            return Err(error(offset, "overlapping flat output writes"));
                        }
                        normal_writes[slot] = true;
                        memory[slot] = value;
                    }
                    if *lane_pending {
                        return Err(error(offset, "multiple writes to the output"));
                    }
                    *lane_pending = true;
                    store_executed[lane] = true;
                }
            }
            Op::Store {
                data: src,
                index,
                width,
                ..
            } => {
                for lane in 0..lanes {
                    if store_executed[lane] {
                        return Err(error(offset, "multiple writes to the output"));
                    }
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let base = usize::try_from(index_value).ok();
                    let dwords = store_dword_span(width);
                    for component in 0..dwords {
                        let value = read(lane, src + component)?;
                        if let Some(word) =
                            base.and_then(|base| base.checked_add(usize::from(component)))
                            && word < memory.len()
                        {
                            if normal_writes[word] || atomic_writes[word] {
                                return Err(error(offset, "overlapping output memory writes"));
                            }
                            normal_writes[word] = true;
                            memory[word] = store_subword(width, memory[word], value);
                        }
                    }
                    pending_write[lane] = true;
                    store_executed[lane] = true;
                }
            }
            Op::TypedStore {
                data: src,
                index,
                components,
                ..
            } => {
                for lane in 0..lanes {
                    if store_executed[lane] {
                        return Err(error(offset, "multiple writes to the output"));
                    }
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let base = u64::from(index_value.wrapping_mul(u32::from(components)));
                    let in_range = base + u64::from(components) <= memory.len() as u64;
                    for component in 0..components {
                        let value = read(lane, src + component)?;
                        if in_range {
                            let word = (base + u64::from(component)) as usize;
                            if normal_writes[word] || atomic_writes[word] {
                                return Err(error(offset, "overlapping output memory writes"));
                            }
                            normal_writes[word] = true;
                            memory[word] = value;
                        }
                    }
                    pending_write[lane] = true;
                    store_executed[lane] = true;
                }
            }
            Op::WaitRead => {
                if let Some(pending) = pending_read.take() {
                    for (lane, dst, value) in pending.writes {
                        if dst == 0 {
                            return Err(error(offset, "write to immutable or pending VGPR"));
                        }
                        registers[lane][usize::from(dst)] = Some(value);
                    }
                }
            }
            Op::ScalarLoad {
                data,
                offset: immediate,
                register,
                dwords,
                ..
            } => {
                if data < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let extra = match register {
                    Some(register) => read_scalar(Source::Register(register))?,
                    None => 0,
                };
                // Guide 7.2.1: the two low bits of the address are ignored.
                let byte = u64::from(immediate) + u64::from(extra);
                let mut values = Vec::new();
                for index in 0..u64::from(dwords) {
                    let slot = usize::from(data) + index as usize;
                    let old = read_scalar(Source::Register(slot as u8))?;
                    // Guide 7.5: an out-of-range word is not loaded.
                    let word = usize::try_from(byte / 4 + index).ok();
                    let value = word.and_then(|word| buffer.get(word)).copied();
                    values.push((slot, value.unwrap_or(old)));
                }
                pending_scalars.extend(values);
            }
            Op::WaitScalar => {
                for (slot, value) in pending_scalars.drain(..) {
                    scalars[slot] = Some(value);
                    loaded[slot] = true;
                }
                // LGKM_CNT also returns LDS read/atomic values (guide 4.4).
                if let Some(returned) = pending_ds_return.take() {
                    for (lane, entry) in returned.into_iter().enumerate() {
                        for (dst, value) in entry.into_iter().flatten() {
                            registers[lane][usize::from(dst)] = Some(value);
                        }
                    }
                }
            }
            Op::WaitWrite => {
                pending_write.fill(false);
            }
            Op::AtomicAdd {
                data,
                index,
                returning,
                ..
            }
            | Op::AtomicCmpSwap {
                data,
                index,
                returning,
                ..
            } => {
                let cmpswap = matches!(op, Op::AtomicCmpSwap { .. });
                if returning && data == 0 {
                    return Err(error(
                        offset,
                        "returning atomic writes immutable index VGPR",
                    ));
                }
                if returning && pending_read.is_some() {
                    return Err(error(offset, "overlapping vector-memory read"));
                }
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let word = usize::try_from(index_value).ok();
                    let source = read(lane, data)?;
                    let comparand = if cmpswap { read(lane, data + 1)? } else { 0 };
                    let old = word.and_then(|word| memory.get(word)).copied().unwrap_or(0);
                    let new = if cmpswap {
                        if old == comparand { source } else { old }
                    } else {
                        old.wrapping_add(source)
                    };
                    if let Some(word) = word
                        && word < memory.len()
                    {
                        if normal_writes[word] || atomic_writes[word] {
                            return Err(error(offset, "overlapping output memory writes"));
                        }
                        atomic_writes[word] = true;
                        memory[word] = new;
                    }
                    if returning {
                        writes.push((lane, data, old));
                    } else {
                        *pending_write.get_mut(lane).expect("lane within the wave") = true;
                    }
                }
                if returning {
                    pending_read = Some(PendingVmem { writes });
                }
            }
            Op::DataShareWrite {
                addr,
                data0,
                offset: immediate,
            } => {
                let mut writes = [false; 256];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    let value = read(lane, data0)?;
                    ds_write(&mut lds, &mut writes, u64::from(address), value, offset)?;
                }
            }
            Op::DataShareWriteAddTid {
                data0,
                offset: immediate,
            } => {
                let base = ds_addtid_base(scalars[M0], scalar_dynamic[M0], immediate, offset)?;
                let mut writes = [false; 256];
                for lane in 0..lanes {
                    let value = read(lane, data0)?;
                    ds_write(&mut lds, &mut writes, base + 4 * lane as u64, value, offset)?;
                }
            }
            Op::DataShareWriteNarrow {
                addr,
                data0,
                offset: immediate,
                width,
            }
            | Op::DataShareWriteD16High {
                addr,
                data0,
                offset: immediate,
                width,
            } => {
                let high = matches!(op, Op::DataShareWriteD16High { .. });
                let mut occupied = [false; 1024];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = u64::from(read(lane, addr)?) + u64::from(immediate);
                    let value = read(lane, data0)? >> if high { 16 } else { 0 };
                    let width_bytes: u64 = match width {
                        DataShareWriteWidth::Byte => 1,
                        DataShareWriteWidth::Halfword => 2,
                    };
                    if matches!(width, DataShareWriteWidth::Halfword) && (base & 1) != 0 {
                        return Err(error(
                            offset,
                            "DS narrow store address must be halfword-aligned",
                        ));
                    }
                    if base + width_bytes > 1024 {
                        continue;
                    }
                    let start = base as usize;
                    let end = start + width_bytes as usize;
                    if occupied[start..end].iter().any(|&used| used) {
                        return Err(error(offset, "DS narrow store bytes overlap"));
                    }
                    occupied[start..end].fill(true);
                    let word_index = start / 4;
                    let byte_in_word = start % 4;
                    let shift = (byte_in_word * 8) as u32;
                    let mask = match width {
                        DataShareWriteWidth::Byte => 0xFFu32 << shift,
                        DataShareWriteWidth::Halfword => 0xFFFFu32 << shift,
                    };
                    let store_value = match width {
                        DataShareWriteWidth::Byte => (value & 0xFF) << shift,
                        DataShareWriteWidth::Halfword => (value & 0xFFFF) << shift,
                    };
                    lds[word_index] = (lds[word_index] & !mask) | store_value;
                }
            }
            Op::DataShareWriteWide { addr, data0, .. }
            | Op::DataShareWrite2Wide { addr, data0, .. } => {
                let (first, count, second) = match op {
                    Op::DataShareWriteWide {
                        offset: immediate,
                        dwords,
                        ..
                    } => (u64::from(immediate), dwords, None),
                    Op::DataShareWrite2Wide {
                        data1,
                        offset0,
                        offset1,
                        stride_bytes,
                        ..
                    } => (
                        u64::from(offset0) * u64::from(stride_bytes),
                        2,
                        (offset0 != offset1)
                            .then_some((data1, u64::from(offset1) * u64::from(stride_bytes))),
                    ),
                    _ => unreachable!(),
                };
                let mut writes = [false; 256];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = u64::from(read(lane, addr)?);
                    for (data, immediate) in std::iter::once((data0, first)).chain(second) {
                        let base = ds_wide_index(address + immediate, count, offset)?;
                        for component in 0..count {
                            let value = read(lane, data + component)?;
                            if let Some(index) = base {
                                ds_write(
                                    &mut lds,
                                    &mut writes,
                                    (index as u64 + u64::from(component)) * 4,
                                    value,
                                    offset,
                                )?;
                            }
                        }
                    }
                }
            }
            Op::DataShareWrite2 {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                stride_bytes,
            } => {
                let mut writes = [false; 256];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = read(lane, addr)?;
                    let first = u64::from(base) + u64::from(offset0) * u64::from(stride_bytes);
                    let second = u64::from(base) + u64::from(offset1) * u64::from(stride_bytes);
                    ds_write(&mut lds, &mut writes, first, read(lane, data0)?, offset)?;
                    // Guide 12.13: equal OFFSET0/OFFSET1 perform only the first access.
                    if first != second {
                        ds_write(&mut lds, &mut writes, second, read(lane, data1)?, offset)?;
                    }
                }
            }
            Op::DataSharePermute { dst, .. } | Op::DataShareSwizzle { dst, .. } => {
                let (address, data, immediate, scatter) = match op {
                    Op::DataSharePermute {
                        addr,
                        data0,
                        offset,
                        scatter,
                        ..
                    } => (Some(addr), data0, offset, scatter),
                    Op::DataShareSwizzle { data, pattern, .. } => (None, data, pattern, false),
                    _ => unreachable!(),
                };
                let mut payloads = [0; 32];
                let mut selectors = [0; 32];
                let mut scattered = [0; 32];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    payloads[lane] = read(lane, data)?;
                    selectors[lane] = if let Some(addr) = address {
                        let effective = read(lane, addr)?.wrapping_add(u32::from(immediate));
                        ((effective >> 2) & 31) as usize
                    } else {
                        swizzle_source_lane(lane, immediate)
                    };
                    // Resolve ties deterministically to a sender. The synthetic
                    // policy uses the highest lane number in the wave.
                    scattered[selectors[lane]] = payloads[lane];
                }
                for (lane, result) in results.iter_mut().enumerate() {
                    let value = if !executes(lane) {
                        read(lane, dst)?
                    } else if scatter {
                        scattered[lane]
                    } else {
                        payloads[selectors[lane]]
                    };
                    *result = Some((dst, value));
                }
            }
            Op::DataShareReadAddTid {
                dst,
                offset: immediate,
            } => {
                let base = ds_addtid_base(scalars[M0], scalar_dynamic[M0], immediate, offset)?;
                for (lane, result) in results.iter_mut().enumerate() {
                    let address = base + 4 * lane as u64;
                    *result = Some((dst, ds_read(&lds, address, offset)?));
                }
            }
            Op::DataShareReadNarrow {
                dst,
                addr,
                offset: immediate,
                width,
            }
            | Op::DataShareReadD16 {
                dst,
                addr,
                offset: immediate,
                width,
                ..
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = u64::from(read(lane, addr)?) + u64::from(immediate);
                    let is_halfword =
                        matches!(width, DataShareReadWidth::U16 | DataShareReadWidth::I16);
                    if is_halfword && (address & 1) != 0 {
                        return Err(error(
                            offset,
                            "DS narrow halfword read address is not 2-byte aligned",
                        ));
                    }
                    let size = if is_halfword { 2u64 } else { 1u64 };
                    let value = if address + size > 1024 {
                        0u32
                    } else {
                        let address = address as usize;
                        let word_index = address / 4;
                        let byte_shift = (address % 4) * 8;
                        let word = lds[word_index];
                        match width {
                            DataShareReadWidth::U8 => (word >> byte_shift) & 0xff,
                            DataShareReadWidth::I8 => {
                                (((word >> byte_shift) & 0xff) as u8) as i8 as i32 as u32
                            }
                            DataShareReadWidth::U16 => (word >> byte_shift) & 0xffff,
                            DataShareReadWidth::I16 => {
                                (((word >> byte_shift) & 0xffff) as u16) as i16 as i32 as u32
                            }
                        }
                    };
                    let value = if let Op::DataShareReadD16 { high, .. } = op {
                        let shift = if high { 16 } else { 0 };
                        let previous = read(lane, dst)?;
                        (previous & !(0xffffu32 << shift)) | ((value & 0xffff) << shift)
                    } else {
                        value
                    };
                    results[lane] = Some((dst, value));
                }
            }
            Op::DataShareRead {
                dst,
                addr,
                offset: immediate,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    results[lane] = Some((dst, ds_read(&lds, u64::from(address), offset)?));
                }
            }
            Op::DataShareReadWide { dst, addr, .. } | Op::DataShareRead2Wide { dst, addr, .. } => {
                let (first, count, second) = match op {
                    Op::DataShareReadWide {
                        offset: immediate,
                        dwords,
                        ..
                    } => (u64::from(immediate), dwords, None),
                    Op::DataShareRead2Wide {
                        offset0,
                        offset1,
                        stride_bytes,
                        ..
                    } => (
                        u64::from(offset0) * u64::from(stride_bytes),
                        2,
                        Some(u64::from(offset1) * u64::from(stride_bytes)),
                    ),
                    _ => unreachable!(),
                };
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = u64::from(read(lane, addr)?);
                    let first_start = ds_wide_index(address + first, count, offset)?;
                    let mut words = [0; 4];
                    if let Some(base) = first_start {
                        let count = usize::from(count);
                        words[..count].copy_from_slice(&lds[base..base + count]);
                    }
                    let mut total = count;
                    if let Some(second) = second {
                        if first == second {
                            words.copy_within(..2, 2);
                        } else if let Some(base) = ds_wide_index(address + second, 2, offset)? {
                            words[2..].copy_from_slice(&lds[base..base + 2]);
                        }
                        total = 4;
                    }
                    results[lane] = Some((dst, words[0]));
                    for (component, &word) in words[1..usize::from(total)].iter().enumerate() {
                        extra_ds_results[lane][component] = Some((dst + 1 + component as u8, word));
                    }
                }
            }
            Op::DataShareRead2 {
                dst,
                addr,
                offset0,
                offset1,
                stride_bytes,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = read(lane, addr)?;
                    let first = u64::from(base) + u64::from(offset0) * u64::from(stride_bytes);
                    let second = u64::from(base) + u64::from(offset1) * u64::from(stride_bytes);
                    let first_value = ds_read(&lds, first, offset)?;
                    results[lane] = Some((dst, first_value));
                    let second_value = if first == second {
                        first_value
                    } else {
                        ds_read(&lds, second, offset)?
                    };
                    extra_ds_results[lane][0] = Some((dst + 1, second_value));
                }
            }
            Op::DataShareAtomicExchange2 {
                dst,
                addr,
                data0,
                data1,
                offset0,
                offset1,
                stride_bytes,
            } => {
                if offset0 == offset1 {
                    return Err(error(
                        offset,
                        "DS exchange pair requires distinct addresses",
                    ));
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = read(lane, addr)?;
                    let low = u64::from(base) + u64::from(offset0) * u64::from(stride_bytes);
                    let high = u64::from(base) + u64::from(offset1) * u64::from(stride_bytes);
                    let slots = [ds_index(low, offset)?, ds_index(high, offset)?];
                    let replacements = [read(lane, data0)?, read(lane, data1)?];
                    let [old_low, old_high] = slots.map(|slot| slot.map_or(0, |index| lds[index]));
                    for (slot, word) in slots.into_iter().zip(replacements) {
                        if let Some(index) = slot {
                            lds[index] = word;
                        }
                    }
                    results[lane] = Some((dst, old_low));
                    extra_ds_results[lane][0] = Some((dst + 1, old_high));
                }
            }
            Op::DataShareAtomicAdd {
                addr,
                data0,
                offset: immediate,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    if let Some(index) = ds_index(u64::from(address), offset)? {
                        lds[index] = lds[index].wrapping_add(read(lane, data0)?);
                    }
                }
            }
            Op::DataShareAtomicAddReturn {
                dst,
                addr,
                data0,
                offset: immediate,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    let addend = read(lane, data0)?;
                    let old = if let Some(index) = ds_index(u64::from(address), offset)? {
                        let old = lds[index];
                        lds[index] = old.wrapping_add(addend);
                        old
                    } else {
                        0
                    };
                    results[lane] = Some((dst, old));
                }
            }
            Op::DataShareAtomicAddF32 {
                dst,
                addr,
                data0,
                offset: immediate,
            }
            | Op::DataShareAtomicBitwise {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Op::DataShareAtomicMinMax {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Op::DataShareAtomicArithmetic {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Op::DataShareAtomicExchange {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?;
                    let operand = read(lane, data0)?;
                    let second = match op {
                        Op::DataShareAtomicExchange {
                            data1: Some(reg), ..
                        } => Some(read(lane, reg)?),
                        _ => None,
                    };
                    let old = apply_lds_atomic(&mut lds, address, immediate, |word| match op {
                        Op::DataShareAtomicAddF32 { .. } => lds_f32_add(word, operand),
                        Op::DataShareAtomicBitwise { op, .. } => match op {
                            DataShareBitwiseOp::And => word & operand,
                            DataShareBitwiseOp::Or => word | operand,
                            DataShareBitwiseOp::Xor => word ^ operand,
                        },
                        Op::DataShareAtomicMinMax { op, .. } => select_minmax(op, word, operand),
                        Op::DataShareAtomicArithmetic { op, .. } => {
                            arithmetic_word(op, word, operand)
                        }
                        Op::DataShareAtomicExchange { op, .. } => match op {
                            DataShareExchangeOp::MaskedOr => {
                                (word & !operand) | second.expect("MSKOR has DATA1")
                            }
                            DataShareExchangeOp::CompareStore if word == operand => {
                                second.expect("CMPST has DATA1")
                            }
                            DataShareExchangeOp::CompareStoreF32
                                if !f32_nan(word)
                                    && !f32_nan(operand)
                                    && (word == operand || (word | operand) & 0x7fff_ffff == 0) =>
                            {
                                second.expect("CMPST F32 has DATA1")
                            }
                            DataShareExchangeOp::CompareStore
                            | DataShareExchangeOp::CompareStoreF32 => word,
                            DataShareExchangeOp::Exchange => operand,
                        },
                        _ => unreachable!("only DS dword atomics reach this branch"),
                    })
                    .map_err(|_| error(offset, "misaligned data-share address"))?;
                    if let Some(dst) = dst {
                        results[lane] = Some((dst, old));
                    }
                }
            }
            Op::Barrier => {}
            Op::Move(dst, source) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = match source {
                        Source::Register(src) => read(lane, src)?,
                        Source::Immediate(value) => value,
                    };
                    results[lane] = Some((dst, value));
                }
            }
            Op::Add(dst, lhs, rhs) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = read(lane, lhs)?.wrapping_add(read(lane, rhs)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::MoveScalar(dst, src) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    results[lane] = Some((dst, read_scalar(Source::Register(src))?));
                }
            }
            Op::Vector(operator, dst, lhs, rhs) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = vector_alu(operator, read(lane, lhs)?, read(lane, rhs)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorIntegerTernary(kind, dst, src0, src1, src2) => {
                if exec != 0 {
                    for register in [src0, src1, src2] {
                        (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?;
                    }
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind.apply(read(lane, src0)?, read(lane, src1)?, read(lane, src2)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorInteger(kind, dst, src0, src1) => {
                if exec != 0 {
                    // As for a compare, sources are checked once for the wave,
                    // whichever present lanes are active.
                    let check = |register: u8| {
                        (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                    };
                    match src0 {
                        CompareSource::Vector(register) => check(register)?,
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    check(src1)?;
                }
                let incoming = if exec != 0 && kind.reads_vcc() {
                    read_scalar(Source::Register(VCC_LO as u8))?
                } else {
                    0
                };
                let mut outgoing = 0;
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let s1 = read(lane, src1)?;
                    let value = if kind.reads_vcc() {
                        let (value, carry) = kind.apply_vcc(s0, s1, (incoming >> lane) & 1);
                        outgoing |= u32::from(carry) << lane;
                        value
                    } else {
                        kind.apply(s0, s1)
                    };
                    results[lane] = Some((dst, value));
                }
                // Guide 3.9: only executing lanes can contribute a carry.
                if kind.writes_vcc() {
                    scalars[VCC_LO] = Some(outgoing);
                    scalars[VCC_HI] = None;
                    lane_derived_vcc = exec != 0 || runtime_exec;
                }
            }
            Op::VectorFloat(kind, dst, src0, src1) => {
                if exec != 0 {
                    // Sources are checked once for the wave, as for VOP2 integers.
                    match src0 {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    (0..lanes).try_for_each(|lane| read(lane, src1).map(|_| ()))?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let value = kind.apply(s0, read(lane, src1)?).ok_or_else(|| {
                        error(offset, "binary32 operand or result outside domain")
                    })?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorF16(kind, dst, src0, src1) => {
                if exec != 0 {
                    match src0 {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    (0..lanes).try_for_each(|lane| read(lane, src1).map(|_| ()))?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let second = (read(lane, src1)? & 0xffff) as u16;
                    let value = if kind == VectorF16::MultiplyAdd {
                        let accumulator = (read(lane, dst)? & 0xffff) as u16;
                        f16_fma_parts(
                            Half::parse((s0 & 0xffff) as u16),
                            Half::parse(second),
                            Half::parse(accumulator),
                        )
                    } else {
                        kind.apply((s0 & 0xffff) as u16, second)
                    }
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorF16Vop3(kind, dst, src0, src1) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let first = (read_source(src0)? & 0xffff) as u16;
                    let second = (read_source(src1)? & 0xffff) as u16;
                    let value = if kind == VectorF16::MultiplyAdd {
                        let accumulator = (read(lane, dst)? & 0xffff) as u16;
                        f16_fma_parts(
                            Half::parse(first),
                            Half::parse(second),
                            Half::parse(accumulator),
                        )
                    } else {
                        kind.apply(first, second)
                    }
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorF16TernaryVop3(kind, dst, src0, src1, src2) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let first = Half::parse((read_source(src0)? & 0xffff) as u16);
                    let second = Half::parse((read_source(src1)? & 0xffff) as u16);
                    let third = Half::parse((read_source(src2)? & 0xffff) as u16);
                    let value = match kind {
                        VectorF16Triple::Fma => f16_fma_parts(first, second, third),
                        VectorF16Triple::Min3 => f16_min_parts(
                            Half::parse(
                                f16_min_parts(first, second)
                                    .ok_or_else(|| error(offset, "binary16 NaN outside domain"))?,
                            ),
                            third,
                        ),
                        VectorF16Triple::Max3 => f16_max_parts(
                            Half::parse(
                                f16_max_parts(first, second)
                                    .ok_or_else(|| error(offset, "binary16 NaN outside domain"))?,
                            ),
                            third,
                        ),
                        VectorF16Triple::Med3 => {
                            let high =
                                f16_max_parts(
                                    Half::parse(f16_max_parts(first, second).ok_or_else(|| {
                                        error(offset, "binary16 NaN outside domain")
                                    })?),
                                    third,
                                )
                                .ok_or_else(|| error(offset, "binary16 NaN outside domain"))?;
                            if high == first.bits {
                                f16_max_parts(second, third)
                            } else if high == second.bits {
                                f16_max_parts(first, third)
                            } else {
                                f16_max_parts(first, second)
                            }
                        }
                    }
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorPackF16Vop3(dst, src0, src1) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let first = read_source(src0)? & 0xffff;
                    let second = read_source(src1)? & 0xffff;
                    results[lane] = Some((dst, first | (second << 16)));
                }
            }
            Op::VectorLdexpF16Vop3(dst, src0, src1) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let value = f16_ldexp(
                        (read_source(src0)? & 0xffff) as u16,
                        (read_source(src1)? & 0xffff) as u16,
                    )
                    .ok_or_else(|| error(offset, "binary16 NaN operand outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorFloatVop3(kind, dst, src0, src1, abs, neg) => {
                let check_source = |source: CompareSource| -> Result<(), ReferenceError> {
                    match source {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register)).map(|_| ())
                        }
                        CompareSource::Immediate(_) => Ok(()),
                    }
                };
                if exec != 0 {
                    check_source(src0)?;
                    check_source(src1)?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let modify = |value: u32, bit: u8| {
                        let mut value = value;
                        if abs & (1 << bit) != 0 {
                            value &= 0x7fff_ffff;
                        }
                        if neg & (1 << bit) != 0 {
                            value ^= 0x8000_0000;
                        }
                        value
                    };
                    let left = modify(read_source(src0)?, 0);
                    let right = modify(read_source(src1)?, 1);
                    let value = kind.apply(left, right).ok_or_else(|| {
                        error(offset, "binary32 operand or result outside domain")
                    })?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorTernaryVop3(dst, src0, src1, src2, abs, neg) => {
                let check_source = |source: CompareSource| -> Result<(), ReferenceError> {
                    match source {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register)).map(|_| ())
                        }
                        CompareSource::Immediate(_) => Ok(()),
                    }
                };
                if exec != 0 {
                    check_source(src0)?;
                    check_source(src1)?;
                    check_source(src2)?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let modify = |value: u32, bit: u8| {
                        let mut value = value;
                        if abs & (1 << bit) != 0 {
                            value &= 0x7fff_ffff;
                        }
                        if neg & (1 << bit) != 0 {
                            value ^= 0x8000_0000;
                        }
                        value
                    };
                    let first = modify(read_source(src0)?, 0);
                    let second = modify(read_source(src1)?, 1);
                    let third = modify(read_source(src2)?, 2);
                    let value = f32_median(first, second, third)
                        .ok_or_else(|| error(offset, "binary32 operand outside median domain"))?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorMbcnt { dst, hi, src0, src1 } => {
                // Guide 12.12, printed page 184: the count for a lane is
                // over SRC0 bits below that lane's ThreadPosition, plus
                // SRC1; EXEC gates the destination write (guide 6.2.2)
                // but is not read by the count itself. In this Wave32
                // interpreter EXEC_HI (scalar 127) reads as zero; the HI
                // form's thread-mask half is zero here either way.
                let read_source = |source: CompareSource, lane: usize| -> Result<u32, ReferenceError> {
                    match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(127) => Ok(0),
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))
                        }
                        CompareSource::Immediate(bits) => Ok(bits),
                    }
                };
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read_source(src0, lane)?;
                        read_source(src1, lane)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = mbcnt_value(hi, lane, read_source(src0, lane)?, read_source(src1, lane)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::Packed(kind, dst, src0, src1, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind.apply(read(lane, src0)?, read(lane, src1)?, select);
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedMad(kind, dst, src0, src1, src2, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        read(lane, src2)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = PackedAlu::multiply_add(
                        read(lane, src0)?,
                        read(lane, src1)?,
                        read(lane, src2)?,
                        kind == PackedAlu::MultiplyAddI16,
                        select,
                    );
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedDot(kind, dst, src0, src1, src2) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        read(lane, src2)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind.apply(read(lane, src0)?, read(lane, src1)?, read(lane, src2)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedF16(kind, dst, src0, src1, low_neg, high_neg, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind
                        .apply(
                            read(lane, src0)?,
                            read(lane, src1)?,
                            low_neg,
                            high_neg,
                            select,
                        )
                        .ok_or_else(|| {
                            error(offset, "binary16 operand or result outside domain")
                        })?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedF16Fma(dst, src0, src1, src2, low_neg, high_neg, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        read(lane, src2)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = PackedF16::apply_fma(
                        read(lane, src0)?,
                        read(lane, src1)?,
                        read(lane, src2)?,
                        low_neg,
                        high_neg,
                        select,
                    )
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, value));
                }
            }
            // PHOENIX_V70_READFIRSTLANE: the destination field is an SGPR
            // (s0-s105); it receives the lane-0 value of the source, read
            // unconditionally as for a scalar write (uniform sources copy
            // identically; varying sources take lane 0's register). The
            // pending-scalar write check runs before this match through
            // `scalar_destination`, as for the other SGPR writers.
            Op::ReadFirstLane(dst, src0) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let value = match src0 {
                    CompareSource::Vector(register) => read(0, register)?,
                    CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                    CompareSource::Immediate(bits) => bits,
                };
                scalars[usize::from(dst)] = Some(value);
            }
            Op::VectorUnary(kind, dst, src0) => {
                if exec != 0 {
                    // Sources are checked once for the wave, as for VOP2.
                    match src0 {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let value = kind
                        .apply(s0)
                        .ok_or_else(|| error(offset, "binary32 input outside rounding domain"))?;
                    results[lane] = Some((dst, value));
                }
            }
            // Guide 12.8: tmp = D; D = S0; S0 = tmp, in each active lane.
            Op::Swap(dst, src0) => {
                if exec != 0 {
                    for register in [dst, src0] {
                        (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?;
                    }
                }
                let mut swapped = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    swapped.push((lane, read(lane, dst)?, read(lane, src0)?));
                }
                if !swapped.is_empty()
                    && (dst == 0
                        || src0 == 0
                        || pending_vmem_contains(&pending_read, dst)
                        || pending_vmem_contains(&pending_read, src0))
                {
                    return Err(error(offset, "write to immutable or pending VGPR"));
                }
                for (lane, old_dst, old_src0) in swapped {
                    registers[lane][usize::from(dst)] = Some(old_src0);
                    registers[lane][usize::from(src0)] = Some(old_dst);
                }
            }
            Op::ScalarMove(dst, src) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let value = read_scalar(src)?;
                if usize::from(dst) == EXEC_LO {
                    exec = value;
                }
                if usize::from(dst) == VCC_LO {
                    lane_derived_vcc = false;
                }
                scalars[usize::from(dst)] = Some(value);
            }
            Op::ScalarUnary(kind, dst, src) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let value = read_scalar(src)?;
                // -1 (all ones) when no bit is found.
                let found = |index: u32| if index == 32 { u32::MAX } else { index };
                // The destination value and, for the EXEC-writing forms of
                // guide 12.3 (printed pages 120-122), the new EXEC_LO. The ten
                // SAVEEXEC forms leave the previous EXEC_LO in the
                // destination, the two WREXEC forms the new one.
                let (result, new_exec) = match kind {
                    ScalarUnary::Not => (!value, None),
                    ScalarUnary::ReverseBits => (value.reverse_bits(), None),
                    ScalarUnary::CountZeros => (value.count_zeros(), None),
                    ScalarUnary::CountOnes => (value.count_ones(), None),
                    ScalarUnary::FindFirstZero => (found(value.trailing_ones()), None),
                    ScalarUnary::FindFirstOne => (found(value.trailing_zeros()), None),
                    ScalarUnary::FindLastBit => (found(value.leading_zeros()), None),
                    ScalarUnary::FindLastSignBit => {
                        let same = if value >> 31 == 1 {
                            value.leading_ones()
                        } else {
                            value.leading_zeros()
                        };
                        (found(same), None)
                    }
                    ScalarUnary::SignExtendByte => (value as u8 as i8 as i32 as u32, None),
                    ScalarUnary::SignExtendShort => (value as u16 as i16 as i32 as u32, None),
                    ScalarUnary::Absolute => ((value as i32).wrapping_abs() as u32, None),
                    ScalarUnary::AndSaveExec => (exec, Some(value & exec)),
                    ScalarUnary::OrSaveExec => (exec, Some(value | exec)),
                    ScalarUnary::XorSaveExec => (exec, Some(value ^ exec)),
                    ScalarUnary::Andn2SaveExec => (exec, Some(value & !exec)),
                    ScalarUnary::Orn2SaveExec => (exec, Some(value | !exec)),
                    ScalarUnary::NandSaveExec => (exec, Some(!(value & exec))),
                    ScalarUnary::NorSaveExec => (exec, Some(!(value | exec))),
                    ScalarUnary::XnorSaveExec => (exec, Some(!(value ^ exec))),
                    ScalarUnary::Andn1SaveExec => (exec, Some(!value & exec)),
                    ScalarUnary::Orn1SaveExec => (exec, Some(!value | exec)),
                    ScalarUnary::Andn1Wrexec => {
                        let exec = !value & exec;
                        (exec, Some(exec))
                    }
                    ScalarUnary::Andn2Wrexec => {
                        let exec = value & !exec;
                        (exec, Some(exec))
                    }
                };
                scalars[usize::from(dst)] = Some(result);
                if let Some(new_exec) = new_exec {
                    // The mask does not gate this instruction, but it does
                    // gate the vector work that follows it.
                    exec = new_exec;
                    scalars[EXEC_LO] = Some(new_exec);
                    runtime_scc = runtime;
                    scc = Some(new_exec != 0);
                } else if matches!(
                    kind,
                    ScalarUnary::Not
                        | ScalarUnary::CountZeros
                        | ScalarUnary::CountOnes
                        | ScalarUnary::Absolute
                ) {
                    runtime_scc = runtime;
                    scc = Some(result != 0);
                }
            }
            Op::CompareEqual(lhs, rhs) => {
                runtime_scc = runtime;
                scc = Some(read_scalar(lhs)? == read_scalar(rhs)?);
            }
            // Guide 12.4: SCC = (S0 <relation> S1); no SGPR is written.
            Op::ScalarCompare(comparison, lhs, rhs) => {
                runtime_scc = runtime;
                scc = Some(comparison.holds(read_scalar(lhs)?, read_scalar(rhs)?));
            }
            Op::ScalarCompare64 {
                not_equal,
                src0,
                src1,
            } => {
                runtime_scc = runtime;
                let left_lo = read_scalar(Source::Register(src0))?;
                let left_hi = read_scalar(Source::Register(src0 + 1))?;
                let right_lo = read_scalar(Source::Register(src1))?;
                let right_hi = read_scalar(Source::Register(src1 + 1))?;
                let equal = left_lo == right_lo && left_hi == right_hi;
                scc = Some(if not_equal { !equal } else { equal });
            }
            Op::ScalarBitTest {
                expected_bit,
                wide,
                src0,
                src1,
            } => {
                runtime_scc = runtime;
                let lo = read_scalar(Source::Register(src0))?;
                let hi = if wide {
                    read_scalar(Source::Register(src0 + 1))?
                } else {
                    0
                };
                let index = read_scalar(Source::Register(src1))?;
                let bit = if wide && index & 32 != 0 { hi } else { lo };
                let bit_is_one = (bit >> (index & 31)) & 1 != 0;
                scc = Some(bit_is_one == expected_bit);
            }
            // Guide 12.2: SDST is also the second source; SIMM16 is
            // sign-extended except by the unsigned compares.
            Op::ScalarImmediate(kind, dst, simm16) => {
                let extended = i32::from(simm16 as i16);
                if let ScalarImmediate::Compare(comparison) = kind {
                    let constant = if comparison.signed {
                        extended as u32
                    } else {
                        u32::from(simm16)
                    };
                    let value = read_scalar(Source::Register(dst))?;
                    runtime_scc = runtime;
                    scc = Some(comparison.holds(value, constant));
                } else {
                    if dst < 8 {
                        return Err(error(offset, "write to a reserved resource SGPR"));
                    }
                    let value = match kind {
                        ScalarImmediate::ConditionalMove
                            if !scc
                                .ok_or_else(|| error(offset, "move on uninitialized SCC"))? =>
                        {
                            None
                        }
                        ScalarImmediate::Add => {
                            let exact = i64::from(read_scalar(Source::Register(dst))? as i32)
                                + i64::from(extended);
                            // SCC = the exact signed sum does not fit in i32.
                            runtime_scc = runtime;
                            scc = Some(i32::try_from(exact).is_err());
                            Some(exact as u32)
                        }
                        ScalarImmediate::Multiply => {
                            let exact = i64::from(read_scalar(Source::Register(dst))? as i32)
                                * i64::from(extended);
                            Some(exact.rem_euclid(1 << 32) as u32)
                        }
                        _ => Some(extended as u32),
                    };
                    if let Some(value) = value {
                        scalars[usize::from(dst)] = Some(value);
                    }
                }
            }
            Op::Scalar(kind, dst, lhs, rhs) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let (lhs, rhs) = (i64::from(read_scalar(lhs)?), i64::from(read_scalar(rhs)?));
                let carry = match kind {
                    ScalarAlu::AddWithCarry | ScalarAlu::SubtractWithBorrow => i64::from(
                        scc.ok_or_else(|| error(offset, "carry-in from uninitialized SCC"))?,
                    ),
                    ScalarAlu::Select => {
                        i64::from(scc.ok_or_else(|| error(offset, "select on uninitialized SCC"))?)
                    }
                    _ => 0,
                };
                let (signed_lhs, signed_rhs) =
                    (i64::from(lhs as u32 as i32), i64::from(rhs as u32 as i32));
                // Exact integer arithmetic, then reduction modulo 2^32.
                let (exact, flag) = match kind {
                    ScalarAlu::Add | ScalarAlu::AddWithCarry => {
                        let sum = lhs + rhs + carry;
                        (sum, sum >= 1 << 32)
                    }
                    ScalarAlu::Subtract | ScalarAlu::SubtractWithBorrow => {
                        let difference = lhs - rhs - carry;
                        (difference, difference < 0)
                    }
                    // The exact signed result must fit in i32, else SCC = overflow.
                    ScalarAlu::AddSigned | ScalarAlu::SubtractSigned => {
                        let signed = |value: i64| i64::from(value as u32 as i32);
                        let exact = if kind == ScalarAlu::AddSigned {
                            signed(lhs) + signed(rhs)
                        } else {
                            signed(lhs) - signed(rhs)
                        };
                        (exact, i32::try_from(exact).is_err())
                    }
                    ScalarAlu::And | ScalarAlu::Or | ScalarAlu::Xor => {
                        let bits = match kind {
                            ScalarAlu::And => lhs & rhs,
                            ScalarAlu::Or => lhs | rhs,
                            _ => lhs ^ rhs,
                        };
                        (bits, bits != 0)
                    }
                    // Guide 12.1: strict comparisons, so equal operands give
                    // S1 (the same value) and SCC = 0.
                    ScalarAlu::Minimum { signed } | ScalarAlu::Maximum { signed } => {
                        let (a, b) = if signed {
                            (signed_lhs, signed_rhs)
                        } else {
                            (lhs, rhs)
                        };
                        let first = if matches!(kind, ScalarAlu::Minimum { .. }) {
                            a < b
                        } else {
                            a > b
                        };
                        (if first { lhs } else { rhs }, first)
                    }
                    // The SCC-less forms; `flag` is unused for them below.
                    ScalarAlu::Select => (if carry == 1 { lhs } else { rhs }, false),
                    ScalarAlu::BitfieldMask => (((1 << (lhs & 0x1f)) - 1) << (rhs & 0x1f), false),
                    ScalarAlu::Multiply => (signed_lhs * signed_rhs, false),
                    ScalarAlu::MultiplyHigh { signed } => {
                        // The unsigned product fits only in u64.
                        let high = if signed {
                            (signed_lhs * signed_rhs) >> 32
                        } else {
                            ((lhs as u64 * rhs as u64) >> 32) as i64
                        };
                        (high, false)
                    }
                    // Offset S1[4:0], width S1[22:16] (0-127). A width of 32 or
                    // more keeps every bit of the shifted word.
                    ScalarAlu::BitfieldExtract { signed } => {
                        let (shift, width) = (rhs & 0x1f, (rhs >> 16) & 0x7f);
                        let data = if signed { signed_lhs } else { lhs };
                        let shifted = data >> shift;
                        let value = if width == 0 {
                            0
                        } else if width >= 32 {
                            shifted
                        } else {
                            let field = shifted & ((1 << width) - 1);
                            if signed && field >> (width - 1) == 1 {
                                field - (1 << width)
                            } else {
                                field
                            }
                        };
                        (value, value.rem_euclid(1 << 32) != 0)
                    }
                    // The 32-bit difference first (guide examples), then |D|.
                    ScalarAlu::AbsoluteDifference => {
                        let difference = (signed_lhs - signed_rhs) as u32 as i32;
                        let value = difference.unsigned_abs();
                        (i64::from(value), value != 0)
                    }
                    // The carry out of the exact (S0 << N) + S1.
                    ScalarAlu::ShiftLeftAdd(n) => {
                        let sum = (lhs << n) + rhs;
                        (sum, sum >= 1 << 32)
                    }
                    // Guide 12.1: shifts use only S1[4:0]; all set SCC = (D != 0).
                    _ => {
                        let (a, b) = (lhs as u32, rhs as u32);
                        let bits = match kind {
                            ScalarAlu::AndNot => a & !b,
                            ScalarAlu::OrNot => a | !b,
                            ScalarAlu::Nand => !(a & b),
                            ScalarAlu::Nor => !(a | b),
                            ScalarAlu::Xnor => !(a ^ b),
                            ScalarAlu::ShiftLeft => a << (b & 0x1f),
                            ScalarAlu::ShiftRight => a >> (b & 0x1f),
                            _ => ((a as i32) >> (b & 0x1f)) as u32,
                        };
                        (i64::from(bits), bits != 0)
                    }
                };
                let value = exact.rem_euclid(1 << 32) as u32;
                scalars[usize::from(dst)] = Some(value);
                // Guide 12.1 and Tables 11, 12, 14: these forms leave SCC unchanged.
                if !matches!(
                    kind,
                    ScalarAlu::Select
                        | ScalarAlu::BitfieldMask
                        | ScalarAlu::Multiply
                        | ScalarAlu::MultiplyHigh { .. }
                ) {
                    runtime_scc = runtime;
                    scc = Some(flag);
                }
            }
            // RDNA 2 ISA section 3.9: VCC[n] = EXEC[n] & test(n), fully written.
            Op::Compare(..) | Op::WideCompare(..) | Op::CompareVop3 { .. } => {
                let (dst, comparison, width, src0, src1) = match op {
                    Op::Compare(comparison, src0, src1) => {
                        (VCC_LO, comparison, CompareWidth::Word, src0, src1)
                    }
                    Op::CompareVop3 {
                        dst,
                        comparison,
                        width,
                        src0,
                        src1,
                        ..
                    } => (usize::from(dst), comparison, width, src0, src1),
                    Op::WideCompare(comparison, width, src0, src1) => {
                        (VCC_LO, comparison, width, src0, src1)
                    }
                    _ => unreachable!(),
                };
                let mut mask = 0u32;
                if exec != 0 {
                    // The registers each source occupies: a pair for 64-bit forms.
                    let span = |register: u8| {
                        if width == CompareWidth::Double {
                            vec![register, register + 1]
                        } else {
                            vec![register]
                        }
                    };
                    // Sources are checked once for the wave, even if no present lane is active.
                    let check = |register: u8| {
                        span(register).into_iter().try_for_each(|register| {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                        })
                    };
                    let join = |values: Vec<u32>| {
                        values
                            .iter()
                            .rev()
                            .fold(0u64, |acc, &value| (acc << 32) | u64::from(value))
                    };
                    let read_pair = |lane: usize, register: u8| {
                        span(register)
                            .into_iter()
                            .map(|register| read(lane, register))
                            .collect::<Result<Vec<_>, _>>()
                            .map(join)
                    };
                    let read_scalar_pair = |register: u8| {
                        span(register)
                            .into_iter()
                            .map(|register| read_scalar(Source::Register(register)))
                            .collect::<Result<Vec<_>, _>>()
                            .map(join)
                    };
                    match src0 {
                        CompareSource::Vector(register) => check(register)?,
                        CompareSource::Scalar(register) => {
                            read_scalar_pair(register)?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    check(src1)?;
                    for lane in (0..lanes).filter(|&lane| executes(lane)) {
                        let s0 = match src0 {
                            CompareSource::Vector(register) => read_pair(lane, register)?,
                            CompareSource::Scalar(register) => read_scalar_pair(register)?,
                            // Table 20: an inline integer is the value 0..64 or
                            // -1..-16 at the operand's width (sign extended).
                            CompareSource::Immediate(bits) => bits as i32 as i64 as u64,
                        };
                        let mut left = s0;
                        let mut right = read_pair(lane, src1)?;
                        if width == CompareWidth::Binary32
                            && let Op::CompareVop3 { abs, neg, .. } = op
                        {
                            let modify = |value: u64, bit: u8| {
                                let mut value = value as u32;
                                if abs & (1 << bit) != 0 {
                                    value &= 0x7fff_ffff;
                                }
                                if neg & (1 << bit) != 0 {
                                    value ^= 0x8000_0000;
                                }
                                u64::from(value)
                            };
                            left = modify(left, 0);
                            right = modify(right, 1);
                        }
                        if comparison.holds_at(width, left, right) {
                            mask |= 1 << lane;
                        }
                    }
                }
                scalars[dst] = Some(mask);
                if dst == VCC_LO {
                    scalars[VCC_HI] = None;
                    lane_derived_vcc = exec != 0 || runtime_exec;
                }
            }
            Op::Branch {
                target: destination,
                condition,
            } => {
                let tests_vcc = matches!(
                    condition,
                    BranchCondition::VccZero | BranchCondition::VccNonzero
                );
                if tests_vcc && scalars[VCC_LO].is_none() {
                    return Err(error(offset, "branch with uninitialized VCC_LO"));
                }
                let tests_runtime_scc =
                    condition == BranchCondition::SccZero && (runtime_scc || proof_scc_dynamic);
                let tests_runtime_exec = matches!(
                    condition,
                    BranchCondition::ExecZero | BranchCondition::ExecNonzero
                ) && runtime_exec;
                let runtime_branch =
                    (tests_vcc && lane_derived_vcc) || tests_runtime_scc || tests_runtime_exec;
                if runtime_branch {
                    if destination <= offset {
                        return Err(error(offset, "a run-time branch requires a forward target"));
                    }
                    runtime_branches.push(offset);
                    check_runtime_region(
                        &program[position + 1..],
                        destination,
                        &registers,
                        &scalars,
                        if runtime_exec { u32::MAX } else { exec },
                        pending_read.is_some()
                            || !pending_scalars.is_empty()
                            || pending_ds_return.is_some(),
                        tests_runtime_scc,
                        offset,
                    )?;
                }
                let take_branch = match condition {
                    BranchCondition::Always => true,
                    BranchCondition::SccZero => {
                        !scc.ok_or_else(|| error(offset, "branch with uninitialized SCC"))?
                    }
                    BranchCondition::VccZero => scalars[VCC_LO] == Some(0),
                    BranchCondition::VccNonzero => scalars[VCC_LO] != Some(0),
                    BranchCondition::ExecZero => exec == 0,
                    BranchCondition::ExecNonzero => exec != 0,
                };
                if take_branch {
                    if destination <= offset
                        && runtime_branches
                            .iter()
                            .any(|branch| (destination..=offset).contains(branch))
                    {
                        return Err(error(
                            offset,
                            "a loop body may not contain a run-time branch region",
                        ));
                    }
                    pc = program
                        .binary_search_by_key(&destination, |instruction| instruction.offset)
                        .map_err(|_| {
                            error(offset, "branch target is not an instruction boundary")
                        })?;
                }
            }
            Op::End => {
                if !pending_scalars.is_empty()
                    || pending_read.is_some()
                    || pending_ds_return.is_some()
                    || pending_write.iter().any(|pending| *pending)
                {
                    return Err(error(offset, "outstanding transfer at termination"));
                }
                return if memory.len() == 4 * buffer.len()
                    || store_executed.iter().all(|stored| *stored)
                {
                    Ok(())
                } else {
                    Err(error(offset, "lane did not write its output"))
                };
            }
            Op::ImageGetResInfo {
                dst,
                coord,
                resource,
                dmask,
            } => {
                if dmask != 0xf {
                    return Err(error(
                        offset,
                        "resource-information queries require dmask:0xf in the bounded contract",
                    ));
                }
                if dst > 252 {
                    return Err(error(
                        offset,
                        "resource-information destination span exceeds the register file",
                    ));
                }
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let (desc, _base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;

                // Read every mip source before writing any destination: the
                // destination range may overlap the coordinate register. An
                // out-of-range mip is outside the public hardware contract, so
                // Xenora's bounded query contract deterministically reads zero.
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let mip = read(lane, coord)?;
                    let valid = mip < desc.mips;
                    let layout = valid.then(|| desc.mip_layouts[mip as usize]);
                    let values = [
                        layout.map_or(0, |layout| layout.width as u32),
                        layout.map_or(0, |layout| layout.height as u32),
                        if valid { 1 } else { 0 },
                        if valid { desc.mips } else { 0 },
                    ];
                    for (component, value) in values.into_iter().enumerate() {
                        writes.push((lane, dst + component as u8, value));
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageStore {
                data,
                coord,
                resource,
                dmask,
                explicit_mip,
            } => {
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                if image_texture.is_none() {
                    let bytes = buffer
                        .iter()
                        .flat_map(|word| word.to_le_bytes())
                        .collect::<Vec<u8>>();
                    let required = desc
                        .required_size()
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let data = bytes
                        .get(base..base.saturating_add(required))
                        .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;
                    image_texture = Some(data.to_vec());
                }

                // Validate every active lane before any mutation so a refusal
                // never exposes a partial store. DMASK-selected source data is
                // packed consecutively in R,G,B,A order.
                let mut writes = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let x = read(lane, coord)?;
                    let y = read(lane, coord + 1)?;
                    let mip = if explicit_mip {
                        read(lane, coord + 2)?
                    } else {
                        0
                    };
                    if texture_sampling::load_rgba8_2d(
                        image_texture.as_ref().expect("image overlay initialized"),
                        &desc,
                        mip,
                        x,
                        y,
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?
                    .is_none()
                    {
                        return Err(error(offset, "typed image store is outside the resource"));
                    }
                    let mut components = [0u8; 4];
                    let mut slot = data;
                    for (component, output) in components.iter_mut().enumerate() {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        let bits = read(lane, slot)?;
                        *output = texture_sampling::store_unorm8_component(bits)
                            .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                        slot += 1;
                    }
                    writes.push((lane, mip, x, y, components));
                }
                for (lane, mip, x, y, components) in writes {
                    texture_sampling::store_rgba8_2d(
                        image_texture.as_mut().expect("image overlay initialized"),
                        &desc,
                        mip,
                        x,
                        y,
                        components,
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    pending_write[lane] = true;
                }
            }
            Op::ImageLoad {
                dst,
                coord,
                resource,
                dmask,
                explicit_mip,
            } => {
                if pending_write.iter().any(|pending| *pending) {
                    return Err(error(offset, "image load before the store wait"));
                }
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                if image_texture.is_none() {
                    let bytes = buffer
                        .iter()
                        .flat_map(|word| word.to_le_bytes())
                        .collect::<Vec<u8>>();
                    let required = desc
                        .required_size()
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let data = bytes
                        .get(base..base.saturating_add(required))
                        .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;
                    image_texture = Some(data.to_vec());
                }
                let data = image_texture.as_ref().expect("image overlay initialized");

                // Every source is read before any destination write. Out-of-range
                // coordinates and mip levels deterministically read zero in this
                // bounded typed-load contract.
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let x = read(lane, coord)?;
                    let y = read(lane, coord + 1)?;
                    let mip = if explicit_mip {
                        read(lane, coord + 2)?
                    } else {
                        0
                    };
                    let texel = texture_sampling::load_rgba8_2d(data, &desc, mip, x, y)
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let mut slot = dst;
                    for component in 0..4u8 {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        let value = texel.map_or(0, |texel| {
                            (f32::from(texel[usize::from(component)]) / 255.0).to_bits()
                        });
                        writes.push((lane, slot, value));
                        slot += 1;
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageGather4 {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let sampler_words = read_descriptor_words(&scalars, sampler, 4, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                texture_sampling::validate_sampler_descriptor(
                    sampler_words.try_into().unwrap(),
                    desc.mips - 1,
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let bytes = buffer
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<u8>>();
                let required = desc
                    .required_size()
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let data = bytes
                    .get(base..base.saturating_add(required))
                    .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;
                let component = usize::try_from(dmask.trailing_zeros()).unwrap();
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let u = read(lane, coord)?;
                    let v = read(lane, coord + 1)?;
                    let texels = texture_sampling::gather4_rgba8_2d(
                        data,
                        &desc,
                        f32::from_bits(u),
                        f32::from_bits(v),
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    for (index, texel) in texels.iter().enumerate() {
                        writes.push((
                            lane,
                            dst + index as u8,
                            (f32::from(texel[component]) / 255.0).to_bits(),
                        ));
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageSampleD {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let sampler_words = read_descriptor_words(&scalars, sampler, 4, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                texture_sampling::validate_sampler_descriptor(
                    sampler_words.try_into().unwrap(),
                    desc.mips - 1,
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let bytes = buffer
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<u8>>();
                let required = desc
                    .required_size()
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let data = bytes
                    .get(base..base.saturating_add(required))
                    .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;

                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let derivatives = [
                        read(lane, coord)?,
                        read(lane, coord + 1)?,
                        read(lane, coord + 2)?,
                        read(lane, coord + 3)?,
                    ];
                    let mip = texture_sampling::derivative_mip(derivatives, &desc)
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let texel = texture_sampling::sample_rgba8_2d(
                        data,
                        &desc,
                        mip,
                        f32::from_bits(read(lane, coord + 4)?),
                        f32::from_bits(read(lane, coord + 5)?),
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let mut slot = dst;
                    for component in 0..4u8 {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        writes.push((
                            lane,
                            slot,
                            (f32::from(texel[usize::from(component)]) / 255.0).to_bits(),
                        ));
                        slot += 1;
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageSample {
                dst,
                coord,
                resource,
                sampler,
                dmask,
                explicit_lod,
                biased,
            } => {
                // The T# and S# descriptors are wave-uniform: read and validate
                // them once, then sample for each active lane.
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let sampler_words = read_descriptor_words(&scalars, sampler, 4, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                texture_sampling::validate_sampler_descriptor(
                    sampler_words.try_into().unwrap(),
                    desc.mips - 1,
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let bytes = buffer
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<u8>>();
                let required = desc
                    .required_size()
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let data = bytes
                    .get(base..base.saturating_add(required))
                    .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;

                // Active lanes sample and write one VGPR per DMASK component.
                // All sources are read before any destination is written, so a
                // destination may overlap a coordinate register. A biased sample
                // is bounded to wave-uniform coordinate bits: then the derivative
                // LOD is zero and the instruction bias is the explicit mip level.
                if biased {
                    let mut uniform_coordinates = None;
                    for lane in (0..lanes).filter(|&lane| executes(lane)) {
                        let coordinates = (read(lane, coord + 1)?, read(lane, coord + 2)?);
                        if let Some(expected) = uniform_coordinates {
                            if coordinates != expected {
                                return Err(error(
                                    offset,
                                    "biased image sample coordinates are not wave-uniform",
                                ));
                            }
                        } else {
                            uniform_coordinates = Some(coordinates);
                        }
                    }
                }
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let (u, v) = if biased {
                        (read(lane, coord + 1)?, read(lane, coord + 2)?)
                    } else {
                        (read(lane, coord)?, read(lane, coord + 1)?)
                    };
                    let mip = if explicit_lod {
                        let lod_word = if biased {
                            read(lane, coord)?
                        } else {
                            read(lane, coord + 2)?
                        };
                        texture_sampling::lod_to_mip(lod_word, &desc)
                            .map_err(|detail| error(offset, descriptor_detail(detail)))?
                    } else {
                        0
                    };
                    let texel = texture_sampling::sample_rgba8_2d(
                        data,
                        &desc,
                        mip,
                        f32::from_bits(u),
                        f32::from_bits(v),
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let mut slot = dst;
                    for component in 0..4u8 {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        writes.push((
                            lane,
                            slot,
                            (f32::from(texel[usize::from(component)]) / 255.0).to_bits(),
                        ));
                        slot += 1;
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
        }
        if ds_returning {
            let mut returned = Vec::with_capacity(lanes);
            for (lane, (first, extra)) in results.into_iter().zip(extra_ds_results).enumerate() {
                let [second, third, fourth] = extra;
                let values = [first, second, third, fourth];
                for (register, _) in values.iter().flatten() {
                    registers[lane][usize::from(*register)] = None;
                }
                returned.push(values);
            }
            pending_ds_return = Some(returned);
            continue;
        }
        for (lane, result) in results.into_iter().enumerate() {
            if let Some((dst, value)) = result {
                let ds_pending = pending_ds_return
                    .as_ref()
                    .and_then(|returned| returned.get(lane))
                    .is_some_and(|values| {
                        values
                            .iter()
                            .flatten()
                            .any(|(register, _)| *register == dst)
                    });
                if dst == 0 || pending_vmem_contains(&pending_read, dst) || ds_pending {
                    return Err(error(offset, "write to immutable or pending VGPR"));
                }
                registers[lane][usize::from(dst)] = Some(value);
            }
        }
    }
    Err(error(0, "missing decoded termination"))
}
