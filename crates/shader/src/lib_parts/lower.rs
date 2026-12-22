/// Prove the flat access contract for one lane-affine byte offset:
/// natural alignment, proportional in-range footprint
/// `lane * coefficient + constant .. + width` inside `16 * grid` bytes for
/// every `grid >= 1`, and lane-disjoint store footprints. The worst case is
/// the highest lane `grid - 1`; the inequality reduces to
/// `coefficient <= 16` and `constant + width <= 16`.
fn prove_flat_offset(affine: AffineIndex, width_bytes: u64, store: bool) -> bool {
    affine.coefficient.is_multiple_of(width_bytes)
        && affine.constant.is_multiple_of(width_bytes)
        && affine.coefficient <= 16
        && affine.constant + width_bytes <= 16
        && (!store || affine.coefficient >= width_bytes)
}

/// Record the affine form of SSA value `index`.
///
/// Values are produced in increasing index order and the map is never
/// iterated, only queried by index, so a dense vector replaces the hash map
/// the lifting loop used to grow (and rehash) on every produced value.
fn set_affine(affine: &mut Vec<Option<AffineIndex>>, index: usize, value: AffineIndex) {
    if affine.len() <= index {
        affine.resize(index + 1, None);
    }
    affine[index] = Some(value);
}

fn lift(decoded: &[DecodedInstruction], code_len: usize) -> Result<Vec<(usize, Op)>, CompileError> {
    let mut operations = Vec::with_capacity(decoded.len());
    let mut registers = [None::<Value>; 256];
    let mut facts = Vec::<KnownBits>::with_capacity(decoded.len());
    let mut affine = Vec::<Option<AffineIndex>>::with_capacity(decoded.len());
    let mut pending_load: Option<Vec<(usize, Value)>> = None;
    let mut pending_ds_return: PendingDsReturn = None;
    let mut ds_seen = false;
    let mut addtid_address = None;
    let mut stored = false;
    let mut store_pending = false;
    let mut image_store_pending = false;
    let mut normal_footprints = Vec::<MemoryFootprint>::new();
    let mut atomic_footprints = Vec::<MemoryFootprint>::new();
    let mut scalars = [ScalarValue::Uninitialized; 128];
    // For s8..s19, the byte offset of the `s_buffer_load_dwordx4` that last
    // wrote the register, or `None` after any other write. The image sample
    // requires the synthetic binding ABI's three descriptor loads.
    let mut descriptor_origin = [None::<u32>; 128];
    let mut exec = u32::MAX; // The fixture starts with full Wave32 EXEC.
    // `Some` once an EXEC-writing form combined a lane-derived mask: the value
    // is the wave-uniform recomputed EXEC_LO, and the compile-time `exec`
    // above no longer describes the mask.
    let mut exec_runtime: Option<Value> = None;
    scalars[126] = ScalarValue::Known(exec);
    let mut scc = Scc::Uninitialized;
    // VCC_LO can forward a lane-derived mask to its supported runtime consumers.
    let mut lane_vcc: Option<Value> = None;
    let mut region: Option<Region> = None;
    let mut runtime_branches = Vec::new();

    let flat_mode = decoded.iter().any(|instruction| {
        matches!(
            instruction.instruction,
            Instruction::FlatLoadDword { .. }
                | Instruction::FlatLoadDwordx4 { .. }
                | Instruction::FlatStoreDword { .. }
                | Instruction::FlatStoreDwordx4 { .. }
                | Instruction::GlobalLoadDword { .. }
                | Instruction::GlobalLoadDwordx4 { .. }
                | Instruction::GlobalStoreDword { .. }
                | Instruction::GlobalStoreDwordx4 { .. }
        )
    });
    let mubuf_mode = decoded.iter().any(|instruction| {
        matches!(
            instruction.instruction,
            Instruction::BufferLoad { .. }
                | Instruction::BufferStore { .. }
                | Instruction::TypedBufferLoad { .. }
                | Instruction::TypedBufferStore { .. }
                | Instruction::BufferAtomicAdd { .. }
                | Instruction::BufferAtomicCmpSwap { .. }
        )
    });
    if flat_mode
        && decoded.iter().any(|instruction| {
            matches!(
                instruction.instruction,
                Instruction::ImageSampleLz { .. }
                    | Instruction::ImageSampleL { .. }
                    | Instruction::ImageSampleB { .. }
                    | Instruction::ImageGather4 { .. }
                    | Instruction::ImageLoad { .. }
                    | Instruction::ImageLoadMip { .. }
                    | Instruction::ImageGetResInfo { .. }
                    | Instruction::ImageStore { .. }
                    | Instruction::ImageStoreMip { .. }
            )
        })
    {
        return Err(CompileError::Verify {
            offset: 0,
            reason: "flat and image memory cannot be mixed",
        });
    }
    if flat_mode && mubuf_mode {
        return Err(CompileError::Verify {
            offset: 0,
            reason: "flat and buffer vector memory cannot be mixed",
        });
    }
    if decoded
        .iter()
        .filter(|instruction| {
            matches!(
                instruction.instruction,
                Instruction::FlatStoreDword { .. }
                    | Instruction::FlatStoreDwordx4 { .. }
                    | Instruction::GlobalStoreDword { .. }
                    | Instruction::GlobalStoreDwordx4 { .. }
            )
        })
        .count()
        > 1
    {
        return Err(CompileError::Verify {
            offset: 0,
            reason: "multiple flat store instructions",
        });
    }
    // Multi-word and atomic buffer forms use dynamic indexed addressing. Expose
    // the immutable initial value of v0 explicitly; single-word fixtures keep
    // their historical IR shape unless they use these forms.
    if flat_mode
        || decoded
            .iter()
            .any(|instruction| match instruction.instruction {
                Instruction::BufferLoad { index, width, .. } => {
                    index != 0
                        || matches!(width, BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4)
                }
                Instruction::BufferStore { index, width, .. } => {
                    index != 0
                        || matches!(width, BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4)
                }
                Instruction::BufferAtomicAdd { .. } | Instruction::BufferAtomicCmpSwap { .. } => {
                    true
                }
                Instruction::TypedBufferLoad { .. } | Instruction::TypedBufferStore { .. } => true,
                _ => false,
            })
    {
        operations.push((0, Op::LaneIndex));
        facts.push(KnownBits::UNKNOWN);
        set_affine(&mut affine, 0, AffineIndex::lane());
        registers[0] = Some(Value(0));
    }

    // Every decoded instruction must satisfy the fixture layout and binding
    // contract, even when a known branch skips it.
    for (index, instruction) in decoded.iter().enumerate() {
        let offset = instruction.offset;
        if let Some(target) = instruction.branch_target()
            && decoded
                .binary_search_by_key(&target, |instruction| instruction.offset)
                .is_err()
        {
            return Err(CompileError::Verify {
                offset,
                reason: "branch target must be an instruction boundary",
            });
        }
        let reason = match instruction.instruction {
            Instruction::MoveB32 {
                src: VectorSource::Dpp(_),
                ..
            }
            | Instruction::VectorUnary {
                src: VectorSource::Dpp(_),
                ..
            }
            | Instruction::VectorAlu {
                src0: VectorSource::Dpp(_),
                ..
            } => "DPP-modified source is unsupported in MSL",
            Instruction::BufferLoad {
                index,
                resource,
                width,
                ..
            } if {
                let narrowed = matches!(
                    width,
                    BufferLoadWidth::U8
                        | BufferLoadWidth::S8
                        | BufferLoadWidth::U16
                        | BufferLoadWidth::S16
                );
                resource != 0 || (narrowed && index != 0)
            } =>
            {
                "unsupported resource or buffer index"
            }
            Instruction::BufferStore {
                index,
                resource,
                width,
                ..
            } if {
                let narrowed = matches!(width, BufferStoreWidth::Byte | BufferStoreWidth::Short);
                resource != 4 || (narrowed && index != 0)
            } =>
            {
                "unsupported resource or buffer index"
            }
            Instruction::TypedBufferLoad { resource, .. } if resource != 0 => {
                "unsupported typed-buffer resource"
            }
            Instruction::TypedBufferStore { resource, .. } if resource != 4 => {
                "unsupported typed-buffer resource"
            }
            Instruction::BufferAtomicAdd { resource, .. }
            | Instruction::BufferAtomicCmpSwap { resource, .. }
                if resource != 4 =>
            {
                "unsupported resource or buffer index"
            }
            Instruction::ScalarBufferLoad { resource, .. } if resource != 0 => {
                "unsupported resource or buffer index"
            }
            Instruction::Export { .. } | Instruction::Interpolate { .. } => {
                "graphics instruction is unsupported in a compute fixture"
            }
            Instruction::ImageLoad { resource, .. }
            | Instruction::ImageLoadMip { resource, .. }
            | Instruction::ImageGetResInfo { resource, .. }
            | Instruction::ImageStore { resource, .. }
            | Instruction::ImageStoreMip { resource, .. }
                if resource != 8 =>
            {
                "typed image load outside synthetic resource binding ABI s[8:15]"
            }
            Instruction::ImageSampleLz {
                resource, sampler, ..
            }
            | Instruction::ImageSampleL {
                resource, sampler, ..
            }
            | Instruction::ImageSampleB {
                resource, sampler, ..
            }
            | Instruction::ImageSampleD {
                resource, sampler, ..
            }
            | Instruction::ImageGather4 {
                resource, sampler, ..
            } if (resource, sampler) != (8, 16) => {
                "sampling outside synthetic resource binding ABI s[8:15] and s[16:19]"
            }
            Instruction::EndProgram if index + 1 != decoded.len() => {
                return Err(CompileError::Verify {
                    offset: decoded[index + 1].offset,
                    reason: "instruction follows program termination",
                });
            }
            _ => continue,
        };
        return Err(CompileError::Verify { offset, reason });
    }

    // Index-based control flow: compile-time backward branches rewind `pc`
    // for bounded loop unrolling, and `fuel` bounds the total lifted
    // instructions so a non-terminating static loop is a compile error.
    let mut pc = 0;
    let mut fuel = 65536usize;
    while pc < decoded.len() {
        fuel = fuel.checked_sub(1).ok_or_else(|| CompileError::Verify {
            offset: decoded[pc].offset,
            reason: "compile-time loop does not terminate within the lifting budget",
        })?;
        let instruction = &decoded[pc];
        pc += 1;
        let offset = instruction.offset;
        let error = |reason| CompileError::Verify { offset, reason };
        if let Some(region) = region.take_if(|region| offset >= region.end) {
            let Region {
                end,
                test,
                mask,
                before,
                fallthrough,
            } = region;
            // Without an `else`, the taken path leaves the VGPRs as they were.
            let (fallthrough, taken) = match fallthrough {
                Some(fallthrough) => (fallthrough, registers),
                None => (registers, before),
            };
            for slot in 0..registers.len() {
                if let (Some(fallthrough), Some(taken)) = (fallthrough[slot], taken[slot])
                    && fallthrough.0 != taken.0
                {
                    let next = Value(operations.len());
                    operations.push((
                        end,
                        Op::JoinRuntime {
                            test,
                            mask,
                            fallthrough,
                            taken,
                        },
                    ));
                    let (left, right) = (facts[fallthrough.0], facts[taken.0]);
                    // Keep up to two candidate values when both edges have them.
                    let values = match (left.values, right.values) {
                        (Some([a, b]), Some([c, d])) => {
                            let mut union = vec![a, b, c, d];
                            union.sort_unstable();
                            union.dedup();
                            match union.as_slice() {
                                [only] => Some([*only; 2]),
                                [first, second] => Some([*first, *second]),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    facts.push(KnownBits {
                        zero: left.zero & right.zero,
                        one: left.one & right.one,
                        values,
                    });
                    registers[slot] = Some(next);
                }
            }
        }
        // PHOENIX_NATIVE_BATCH_V10: prefetch has no observable shader-state effect.
        if matches!(instruction.instruction, Instruction::ScalarNop { .. } | Instruction::VectorNop | Instruction::InstructionPrefetch { .. }) { continue; }
        // docs/shaders/vector-compare.md section 6: checked whatever EXEC is.
        if let Some(region) = &mut region {
            // An `s_branch` that ends the fall-through part skips an `else`. The
            // `s_cbranch_vccz` contract has none.
            if let Instruction::Branch { target } = instruction.instruction
                && region.test == "scc0"
                && region.fallthrough.is_none()
                && offset + usize::from(instruction.byte_len) == region.end
            {
                if target < region.end {
                    return Err(error("runtime else requires a forward target"));
                }
                region.fallthrough = Some(registers);
                registers = region.before;
                region.end = target;
                operations.push((offset, Op::RuntimeElse { target }));
                facts.push(KnownBits::UNKNOWN);
                continue;
            }
            let before = &region.before;
            let dst = match instruction.instruction {
                Instruction::MoveB32 { dst, .. }
                // Of the VOP3 variants, the contract admits only v_add_nc_u32_e64.
                | Instruction::VectorAluVop3 {
                    op: VectorAluVop3Op::AddNcU32,
                    dst,
                    ..
                }
                // Of the registry VOP2 forms, the contract admits only the six
                // logical and shift forms that were hand-written before (#215 M27).
                | Instruction::VectorAlu {
                    op:
                        VectorAluOp::LshlrevB32
                        | VectorAluOp::LshrrevB32
                        | VectorAluOp::AshrrevI32
                        | VectorAluOp::AndB32
                        | VectorAluOp::OrB32
                        | VectorAluOp::XorB32,
                    dst,
                    ..
                } => dst,
                _ => {
                    return Err(error(
                        "code skipped by a runtime branch may contain only v_mov_b32, v_add_nc_u32_e64 and the VOP2 logical and shift forms",
                    ));
                }
            };
            if before[usize::from(dst)].is_none() {
                return Err(error(
                    "a VGPR written under a runtime branch must be initialized before the branch",
                ));
            }
        }
        let read = |register: u8| {
            registers[usize::from(register)].ok_or_else(|| {
                error("source register is uninitialized, pending a load wait, or reserved for indexing")
            })
        };
        let read_scalar = |source| match source {
            ScalarSource::Immediate(value) => Ok(value),
            ScalarSource::Register(register) => match scalars.get(usize::from(register)) {
                Some(ScalarValue::Known(value)) => Ok(*value),
                Some(ScalarValue::RuntimeMask(_)) => Err(error(
                    "scalar source reads a runtime-only SGPR compare mask",
                )),
                Some(ScalarValue::Runtime(_)) => {
                    Err(error("scalar source reads a run-time loaded SGPR"))
                }
                Some(ScalarValue::Pending(_)) => Err(error(
                    "scalar source reads an SGPR pending a scalar load wait",
                )),
                Some(ScalarValue::Uninitialized) | None => {
                    Err(error("scalar source has no known value"))
                }
            },
        };
        let is_runtime = |source| {
            matches!(source, ScalarSource::Register(register) if matches!(
                scalars.get(usize::from(register)),
                Some(ScalarValue::Runtime(_))
            ))
        };
        // A wave-uniform operand of a vector instruction or a scalar compare.
        let read_uniform = |register: u8, operations: &mut Vec<_>, facts: &mut Vec<_>| {
            if let Some(ScalarValue::Runtime(value)) = scalars.get(usize::from(register)) {
                return Ok(*value);
            }
            let bits = read_scalar(ScalarSource::Register(register))?;
            Ok(constant(operations, facts, offset, bits))
        };
        let read_vector = |source, operations: &mut Vec<_>, facts: &mut Vec<_>| {
            Ok(match source {
                VectorSource::Register(register) => read(register)?,
                VectorSource::Scalar(register) if usize::from(register) == VCC_LO => {
                    match (lane_vcc, scalars[VCC_LO]) {
                        (Some(mask), _) => mask,
                        (None, ScalarValue::Known(bits)) => {
                            constant(operations, facts, offset, bits)
                        }
                        (None, _) => {
                            return Err(error("vector ALU reads uninitialized VCC_LO"));
                        }
                    }
                }
                VectorSource::Scalar(register) => read_uniform(register, operations, facts)?,
                VectorSource::Immediate(bits) => constant(operations, facts, offset, bits),
                VectorSource::Dpp(_) => {
                    return Err(error("DPP-modified source is unsupported in MSL"));
                }
            })
        };
        // Scalar instructions and waits still execute when all lanes are inactive.
        if exec == 0 {
            match instruction.instruction {
                Instruction::VectorAlu { op, .. } if op.writes_vcc() => {
                    // Guide 3.9: inactive lanes contribute zero to carry-out.
                    lane_vcc = None;
                    scalars[VCC_LO] = ScalarValue::Known(0);
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                    continue;
                }
                Instruction::VectorCarryVop3 { .. } => {
                    // The explicit carry destination is constrained to vcc_lo.
                    // Inactive lanes contribute zero, and the mask is still written.
                    lane_vcc = None;
                    scalars[VCC_LO] = ScalarValue::Known(0);
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                    continue;
                }
                Instruction::MoveB32 { .. }
                | Instruction::VectorCndmaskVop3 { .. }
                | Instruction::VectorAluVop3 { .. }
                | Instruction::VectorBinaryVop3 { .. }
                | Instruction::VectorBinaryMixedVop3 { .. }
                | Instruction::VectorUnaryVop3 { .. }
                | Instruction::VectorIntegerTernaryVop3 { .. }
                | Instruction::VectorIntegerMixedVop3 { .. }
                | Instruction::VectorFloatAluVop3 { .. }
                | Instruction::VectorTernaryVop3 { .. }
                | Instruction::VectorAlu { .. }
                | Instruction::VectorUnary { .. }
                | Instruction::VectorSwap { .. }
                | Instruction::DataSharePermute { .. }
                | Instruction::DataShareSwizzle { .. } => continue,
                _ => {}
            }
        }
        if (exec != u32::MAX || exec_runtime.is_some())
            && matches!(
                instruction.instruction,
                Instruction::BufferLoad { .. }
                    | Instruction::BufferStore { .. }
                    | Instruction::TypedBufferLoad { .. }
                    | Instruction::TypedBufferStore { .. }
                    | Instruction::BufferAtomicAdd { .. }
                    | Instruction::BufferAtomicCmpSwap { .. }
                    | Instruction::DataShareWrite { .. }
                    | Instruction::DataShareWriteAddTid { .. }
                    | Instruction::DataShareReadAddTid { .. }
                    | Instruction::DataShareWriteNarrow { .. }
                    | Instruction::DataShareWriteD16High { .. }
                    | Instruction::DataShareWriteWide { .. }
                    | Instruction::DataShareWrite2Wide { .. }
                    | Instruction::DataShareWrite2 { .. }
                    | Instruction::DataShareRead { .. }
                    | Instruction::DataShareReadNarrow { .. }
                    | Instruction::DataShareReadD16 { .. }
                    | Instruction::DataShareReadWide { .. }
                    | Instruction::DataShareRead2Wide { .. }
                    | Instruction::DataShareRead2 { .. }
                    | Instruction::DataShareAtomicAdd { .. }
                    | Instruction::DataShareAtomicAddReturn { .. }
                    | Instruction::DataShareAtomicAddF32 { .. }
                    | Instruction::DataShareAtomicBitwise { .. }
                    | Instruction::DataShareAtomicMinMax { .. }
                    | Instruction::DataShareAtomicArithmetic { .. }
                    | Instruction::DataShareAtomicExchange { .. }
                    | Instruction::DataShareAtomicExchange2 { .. }
                    | Instruction::Barrier
                    | Instruction::FlatLoadDword { .. }
                    | Instruction::FlatLoadDwordx4 { .. }
                    | Instruction::FlatStoreDword { .. }
                    | Instruction::FlatStoreDwordx4 { .. }
                    | Instruction::GlobalLoadDword { .. }
                    | Instruction::GlobalLoadDwordx4 { .. }
                    | Instruction::GlobalStoreDword { .. }
                    | Instruction::GlobalStoreDwordx4 { .. }
                    | Instruction::ScratchLoadUbyte { .. }
                    | Instruction::ScratchLoadSbyte { .. }
                    | Instruction::ScratchLoadUshort { .. }
                    | Instruction::ScratchLoadSshort { .. }
                    | Instruction::ScratchLoadDword { .. }
                    | Instruction::ScratchLoadDwordx2 { .. }
                    | Instruction::ScratchLoadDwordx3 { .. }
                    | Instruction::ScratchLoadDwordx4 { .. }
                    | Instruction::ScratchStoreByte { .. }
                    | Instruction::ScratchStoreShort { .. }
                    | Instruction::ScratchStoreDword { .. }
                    | Instruction::ScratchStoreDwordx2 { .. }
                    | Instruction::ScratchStoreDwordx3 { .. }
                    | Instruction::ScratchStoreDwordx4 { .. }
            )
        {
            return Err(error(
                "vector or data-share memory requires full Wave32 EXEC",
            ));
        }
        if exec_runtime.is_some() {
            let unsupported = match instruction.instruction {
                Instruction::ScalarBufferLoad { .. }
                | Instruction::WaitScalarLoad
                | Instruction::WaitLoad
                | Instruction::WaitStore
                | Instruction::ImageSampleLz { .. }
                | Instruction::ImageSampleL { .. }
                | Instruction::ImageSampleB { .. }
                | Instruction::ImageSampleD { .. }
                | Instruction::ImageLoad { .. }
                | Instruction::ImageLoadMip { .. }
                | Instruction::ImageGetResInfo { .. }
                | Instruction::ImageStore { .. }
                | Instruction::ImageStoreMip { .. }
                | Instruction::VectorUnary { .. }
                | Instruction::VectorSwap { .. }
                | Instruction::VectorUnaryVop3 { .. }
                | Instruction::VectorIntegerTernaryVop3 { .. }
                | Instruction::VectorIntegerMixedVop3 { .. }
                | Instruction::VectorBinaryVop3 { .. }
                | Instruction::VectorBinaryMixedVop3 { .. }
                | Instruction::VectorFloatAluVop3 { .. }
                | Instruction::VectorF16AluVop3 { .. }
                | Instruction::VectorLdexpF16Vop3 { .. }
                | Instruction::VectorPackF16Vop3 { .. }
                | Instruction::VectorF16TernaryVop3 { .. }
                | Instruction::VectorTernaryVop3 { .. }
                | Instruction::VectorPackedVop3 { .. }
                | Instruction::VectorPackedMadVop3 { .. }
                | Instruction::VectorPackedDotVop3 { .. }
                | Instruction::VectorPackedFloatVop3 { .. }
                | Instruction::VectorPackedFloatTernaryVop3 { .. } => true,
                Instruction::VectorAluVop3 { op, .. } => op != VectorAluVop3Op::AddNcU32,
                Instruction::VectorAlu { op, .. } => {
                    !matches!(
                        op,
                        VectorAluOp::AddNcU32
                            | VectorAluOp::LshlrevB32
                            | VectorAluOp::LshrrevB32
                            | VectorAluOp::AshrrevI32
                            | VectorAluOp::AndB32
                            | VectorAluOp::OrB32
                            | VectorAluOp::XorB32
                            | VectorAluOp::CndmaskB32
                    ) && !op.writes_vcc()
                }
                _ => false,
            };
            if unsupported {
                return Err(error(
                    "instruction is outside the bounded run-time EXEC subset",
                ));
            }
        }
        if let Instruction::BufferLoad { resource, .. }
        | Instruction::BufferStore { resource, .. }
        | Instruction::TypedBufferLoad { resource, .. }
        | Instruction::TypedBufferStore { resource, .. }
        | Instruction::BufferAtomicAdd { resource, .. }
        | Instruction::BufferAtomicCmpSwap { resource, .. } = instruction.instruction
        {
            let start = usize::from(resource);
            if scalars[start..start + 4]
                .iter()
                .any(|value| matches!(value, ScalarValue::RuntimeMask(_)))
            {
                return Err(error(
                    "resource descriptor reads a runtime-only SGPR compare mask",
                ));
            }
        }
        if let Instruction::ScalarUnary { dst, .. }
        | Instruction::ScalarAlu { dst, .. }
        | Instruction::ScalarImmediate { dst, .. }
        | Instruction::VectorCompareVop3 { sdst: dst, .. } = instruction.instruction
            && matches!(scalars.get(usize::from(dst)), Some(ScalarValue::Pending(_)))
        {
            return Err(error(
                "instruction writes an SGPR pending a scalar load wait",
            ));
        }
        let next = Value(operations.len());
        let (dest, operation) = match instruction.instruction {
            Instruction::ScalarCselectB64 { .. } => {
                return Err(error("s_cselect_b64 is not modeled in the wave compiler"));
            }
            Instruction::NativeCmpxF32 { .. } => {
                return Err(error("v_cmpx_f32 is not modeled in the wave compiler"));
            }
            Instruction::NativeImageSample2dArray { .. } => {
                return Err(error("NSA2 array samples are not modeled in the wave compiler"));
            }
            Instruction::VectorMbcntVop3 { .. } => {
                return Err(error("v_mbcnt is not modeled in the wave compiler"));
            }
            Instruction::ScalarNop { .. } | Instruction::VectorNop | Instruction::InstructionPrefetch { .. } => continue,
            Instruction::FlatLoadDword { data, addr, .. }
            | Instruction::FlatLoadDwordx4 { data, addr, .. }
            | Instruction::GlobalLoadDword { data, addr, .. }
            | Instruction::GlobalLoadDwordx4 { data, addr, .. } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::FlatLoadDwordx4 { .. } | Instruction::GlobalLoadDwordx4 { .. }
                ) {
                    4_u8
                } else {
                    1
                };
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another load is outstanding",
                    ));
                }
                let low = read(addr)?;
                let high = read(addr + 1)?;
                let aperture = affine
                    .get(high.0)
                    .copied()
                    .flatten()
                    .and_then(|high| (high.coefficient == 0).then_some(high.constant))
                    .ok_or_else(|| error("flat aperture selector is not a constant"))?;
                if aperture != 0 {
                    return Err(error("flat load outside the input aperture"));
                }
                let offset_affine = affine.get(low.0).copied().flatten().ok_or_else(|| {
                    error("flat address is not a provably affine lane expression")
                })?;
                if !prove_flat_offset(offset_affine, u64::from(dwords) * 4, false) {
                    return Err(error(
                        "flat load offset is not provably aligned and in range",
                    ));
                }
                let mut writes = Vec::new();
                for component in 0..dwords {
                    let slot = usize::from(data) + usize::from(component);
                    if pending_ds_contains(pending_ds_return, slot) {
                        return Err(error("VGPR writes pending a data-share wait"));
                    }
                    let value = Value(operations.len());
                    operations.push((
                        offset,
                        Op::FlatLoad {
                            offset: low,
                            component,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::FlatStoreDword { data, addr, .. }
            | Instruction::FlatStoreDwordx4 { data, addr, .. }
            | Instruction::GlobalStoreDword { data, addr, .. }
            | Instruction::GlobalStoreDwordx4 { data, addr, .. } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::FlatStoreDwordx4 { .. } | Instruction::GlobalStoreDwordx4 { .. }
                ) {
                    4_u8
                } else {
                    1
                };
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let low = read(addr)?;
                let high = read(addr + 1)?;
                let aperture = affine
                    .get(high.0)
                    .copied()
                    .flatten()
                    .and_then(|high| (high.coefficient == 0).then_some(high.constant))
                    .ok_or_else(|| error("flat aperture selector is not a constant"))?;
                if aperture != 1 {
                    return Err(error("flat store outside the output aperture"));
                }
                let offset_affine = affine.get(low.0).copied().flatten().ok_or_else(|| {
                    error("flat address is not a provably affine lane expression")
                })?;
                if !prove_flat_offset(offset_affine, u64::from(dwords) * 4, true) {
                    return Err(error(
                        "flat store offset is not provably aligned, in range and disjoint",
                    ));
                }
                let mut values = Vec::new();
                for component in 0..dwords {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::FlatStore {
                            offset: low,
                            value,
                            component: component as u8,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::ScratchLoadUbyte { data, addr, imm }
            | Instruction::ScratchLoadSbyte { data, addr, imm }
            | Instruction::ScratchLoadUshort { data, addr, imm }
            | Instruction::ScratchLoadSshort { data, addr, imm }
            | Instruction::ScratchLoadDword { data, addr, imm }
            | Instruction::ScratchLoadDwordx2 { data, addr, imm }
            | Instruction::ScratchLoadDwordx3 { data, addr, imm }
            | Instruction::ScratchLoadDwordx4 { data, addr, imm } => {
                let (components, kind) = match instruction.instruction {
                    Instruction::ScratchLoadUbyte { .. } => (1_u8, ScratchLoadKind::U8),
                    Instruction::ScratchLoadSbyte { .. } => (1, ScratchLoadKind::S8),
                    Instruction::ScratchLoadUshort { .. } => (1, ScratchLoadKind::U16),
                    Instruction::ScratchLoadSshort { .. } => (1, ScratchLoadKind::S16),
                    Instruction::ScratchLoadDword { .. } => (1, ScratchLoadKind::Dword),
                    Instruction::ScratchLoadDwordx2 { .. } => (2, ScratchLoadKind::Dword),
                    Instruction::ScratchLoadDwordx3 { .. } => (3, ScratchLoadKind::Dword),
                    _ => (4, ScratchLoadKind::Dword),
                };
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "scratch load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                if store_pending {
                    return Err(error(
                        "scratch load requires a completed vector-memory store",
                    ));
                }
                let address = read(addr)?;
                let width_bytes = components * kind.bytes();
                let mut writes = Vec::new();
                for component in 0..components {
                    let slot = usize::from(data) + usize::from(component);
                    if slot == 0 || pending_ds_contains(pending_ds_return, slot) {
                        return Err(error(
                            "scratch load writes the index register or a pending data-share result",
                        ));
                    }
                    let value = Value(operations.len());
                    operations.push((
                        offset,
                        Op::ScratchLoad {
                            offset: address,
                            component,
                            width_bytes,
                            kind,
                            imm,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::ScratchStoreByte { data, addr, imm }
            | Instruction::ScratchStoreShort { data, addr, imm }
            | Instruction::ScratchStoreDword { data, addr, imm }
            | Instruction::ScratchStoreDwordx2 { data, addr, imm }
            | Instruction::ScratchStoreDwordx3 { data, addr, imm }
            | Instruction::ScratchStoreDwordx4 { data, addr, imm } => {
                let (components, kind) = match instruction.instruction {
                    Instruction::ScratchStoreByte { .. } => (1_u8, ScratchStoreKind::Byte),
                    Instruction::ScratchStoreShort { .. } => (1, ScratchStoreKind::Short),
                    Instruction::ScratchStoreDword { .. } => (1, ScratchStoreKind::Dword),
                    Instruction::ScratchStoreDwordx2 { .. } => (2, ScratchStoreKind::Dword),
                    Instruction::ScratchStoreDwordx3 { .. } => (3, ScratchStoreKind::Dword),
                    _ => (4, ScratchStoreKind::Dword),
                };
                if pending_load.is_some() {
                    return Err(error(
                        "scratch store requires a completed vector-memory load",
                    ));
                }
                let address = read(addr)?;
                let width_bytes = components * kind.bytes();
                let mut values = Vec::new();
                for component in 0..components {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::ScratchStore {
                            offset: address,
                            value,
                            component: component as u8,
                            width_bytes,
                            kind,
                            imm,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                store_pending = true;
                continue;
            }
            Instruction::TypedBufferLoad {
                data, index, width, ..
            } => {
                let components = width.components();
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                let raw_index = read(index)?;
                let mut address = raw_index;
                if components != 1 {
                    let factor = Value(operations.len());
                    operations.push((offset, Op::Constant(u32::from(components))));
                    facts.push(KnownBits::constant(u32::from(components)));
                    address = Value(operations.len());
                    operations.push((
                        offset,
                        Op::Binary(Binary::Vector(VectorBinary::MulUnsigned), raw_index, factor),
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                let mut writes = Vec::new();
                for component in 0..components {
                    let slot = usize::from(data) + usize::from(component);
                    if slot == 0
                        || pending_ds_contains(pending_ds_return, slot)
                        || pending_load
                            .as_ref()
                            .is_some_and(|pending: &Vec<(usize, Value)>| {
                                pending.iter().any(|(register, _)| *register == slot)
                            })
                    {
                        return Err(error(
                            "load writes the index register or replaces a pending load",
                        ));
                    }
                    let value = Value(operations.len());
                    operations.push((
                        offset,
                        Op::TypedBufferLoad {
                            address,
                            component,
                            components,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::TypedBufferStore {
                data, index, width, ..
            } => {
                let components = width.components();
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let raw_index = read(index)?;
                let raw_affine = if index == 0 {
                    AffineIndex::lane()
                } else {
                    affine.get(raw_index.0).copied().flatten().ok_or_else(|| {
                        error("output store index is not a provably affine lane expression")
                    })?
                };
                let shift = components.trailing_zeros();
                let base = raw_affine
                    .scale(shift)
                    .ok_or_else(|| error("typed output store index overflows affine proof"))?;
                if !self_disjoint(base, components) {
                    return Err(error(
                        "typed output store lanes are not statically disjoint",
                    ));
                }
                let footprint = MemoryFootprint {
                    base,
                    width: components,
                };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                let mut address = raw_index;
                if components != 1 {
                    let factor = Value(operations.len());
                    operations.push((offset, Op::Constant(u32::from(components))));
                    facts.push(KnownBits::constant(u32::from(components)));
                    address = Value(operations.len());
                    operations.push((
                        offset,
                        Op::Binary(Binary::Vector(VectorBinary::MulUnsigned), raw_index, factor),
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                let mut values = Vec::new();
                for component in 0..components {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::TypedBufferStore {
                            address,
                            value,
                            component: component as u8,
                            components,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::BufferLoad {
                data,
                index,
                width: BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4,
                ..
            } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::BufferLoad {
                        width: BufferLoadWidth::Dwordx2,
                        ..
                    }
                ) {
                    2_u8
                } else {
                    4
                };
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                let address = read(index)?;
                let mut writes = Vec::new();
                for component in 0..dwords {
                    let slot = usize::from(data) + usize::from(component);
                    if slot == 0
                        || pending_ds_contains(pending_ds_return, slot)
                        || pending_load
                            .as_ref()
                            .is_some_and(|pending: &Vec<(usize, Value)>| {
                                pending.iter().any(|(register, _)| *register == slot)
                            })
                    {
                        return Err(error(
                            "load writes the index register or replaces a pending load",
                        ));
                    }
                    let value = Value(operations.len());
                    operations.push((offset, Op::BufferLoad { address, component }));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::BufferStore {
                data,
                index,
                width: BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4,
                ..
            } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::BufferStore {
                        width: BufferStoreWidth::Dwordx2,
                        ..
                    }
                ) {
                    2_u8
                } else {
                    4
                };
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let address = read(index)?;
                let base = if index == 0 {
                    AffineIndex::lane()
                } else {
                    affine.get(address.0).copied().flatten().ok_or_else(|| {
                        error("output store index is not a provably affine lane expression")
                    })?
                };
                if !self_disjoint(base, dwords) {
                    return Err(error("output store lanes are not statically disjoint"));
                }
                let footprint = MemoryFootprint {
                    base,
                    width: dwords,
                };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                let mut values = Vec::new();
                for component in 0..dwords {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::BufferStore {
                            address,
                            value,
                            component: component as u8,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::BufferAtomicAdd {
                data,
                index,
                returning,
                ..
            }
            | Instruction::BufferAtomicCmpSwap {
                data,
                index,
                returning,
                ..
            } => {
                let cmpswap = matches!(
                    instruction.instruction,
                    Instruction::BufferAtomicCmpSwap { .. }
                );
                let address = read(index)?;
                let base = if index == 0 {
                    AffineIndex::lane()
                } else {
                    affine.get(address.0).copied().flatten().ok_or_else(|| {
                        error("atomic index is not a provably affine lane expression")
                    })?
                };
                if !self_disjoint(base, 1) {
                    return Err(error(
                        "atomic output-memory access lanes are not statically disjoint",
                    ));
                }
                let footprint = MemoryFootprint { base, width: 1 };
                if normal_footprints
                    .iter()
                    .any(|normal| footprints_overlap(*normal, footprint))
                {
                    return Err(error(
                        "atomic output-memory access overlaps a normal output store",
                    ));
                }
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "atomic output-memory accesses are not statically disjoint",
                    ));
                }
                atomic_footprints.push(footprint);
                let source = read(data)?;
                if returning && data == 0 {
                    return Err(error("returning atomic writes immutable index VGPR"));
                }
                if returning && pending_load.is_some() {
                    return Err(error(
                        "returning atomic overlaps another vector-memory read",
                    ));
                }
                let operation = if cmpswap {
                    Op::BufferAtomicCmpSwap {
                        address,
                        source,
                        compare: read(data + 1)?,
                    }
                } else {
                    Op::BufferAtomicAdd {
                        address,
                        value: source,
                    }
                };
                let value = Value(operations.len());
                operations.push((offset, operation));
                facts.push(KnownBits::UNKNOWN);
                if returning {
                    let slot = usize::from(data);
                    registers[slot] = None;
                    pending_load = Some(vec![(slot, value)]);
                } else {
                    store_pending = true;
                }
                continue;
            }
            Instruction::BufferLoad {
                data,
                index,
                width: BufferLoadWidth::Dword,
                ..
            } if index != 0 => {
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                let slot = usize::from(data);
                if pending_ds_contains(pending_ds_return, slot) {
                    return Err(error("load overlaps an outstanding data-share return"));
                }
                let address = read(index)?;
                let value = Value(operations.len());
                operations.push((
                    offset,
                    Op::BufferLoad {
                        address,
                        component: 0,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                registers[slot] = None;
                pending_load = Some(vec![(slot, value)]);
                continue;
            }
            Instruction::BufferLoad { data, width, .. } => {
                let slot = usize::from(data);
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another load is outstanding",
                    ));
                }
                if pending_ds_contains(pending_ds_return, slot) {
                    return Err(error("load overlaps an outstanding data-share return"));
                }
                registers[slot] = None;
                pending_load = Some(vec![(slot, next)]);
                (None, Op::Load(width))
            }
            Instruction::BufferStore {
                data,
                width,
                index: 0,
                ..
            } => {
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let footprint = MemoryFootprint {
                    base: AffineIndex::lane(),
                    width: 1,
                };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                stored = true;
                store_pending = true;
                (
                    None,
                    Op::Store {
                        value: read(data)?,
                        width,
                    },
                )
            }
            Instruction::BufferStore {
                data,
                index,
                width: BufferStoreWidth::Dword,
                ..
            } => {
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let address = read(index)?;
                let base = affine.get(address.0).copied().flatten().ok_or_else(|| {
                    error("output store index is not a provably affine lane expression")
                })?;
                if !self_disjoint(base, 1) {
                    return Err(error("output store lanes are not statically disjoint"));
                }
                let footprint = MemoryFootprint { base, width: 1 };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                operations.push((
                    offset,
                    Op::BufferStore {
                        address,
                        value: read(data)?,
                        component: 0,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::BufferStore {
                width: BufferStoreWidth::Byte | BufferStoreWidth::Short,
                ..
            } => {
                return Err(error(
                    "narrowed stores require the lane-index binding of the synthetic ABI",
                ));
            }
            Instruction::WaitStore => {
                store_pending = false;
                if image_store_pending {
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((offset, Op::ImageStoreBarrier));
                    image_store_pending = false;
                }
                continue;
            }
            // docs/shaders/scalar-memory.md.
            Instruction::ScalarBufferLoad {
                dst,
                offset: immediate,
                soffset,
                dwords,
                ..
            } => {
                // Supported subset (docs/shaders/scalar-memory.md): only
                // dword, dwordx2 and dwordx4 are admitted here; other widths
                // (x8/x16) decode at ISA level but are refused at this offset.
                if !matches!(dwords, 1 | 2 | 4) {
                    return Err(error(
                        "scalar buffer load width is outside the supported subset",
                    ));
                }
                if dst < 8 {
                    return Err(error("scalar load would modify a resource descriptor"));
                }
                let extra = match soffset {
                    Some(register) => read_scalar(ScalarSource::Register(register))?,
                    None => 0,
                };
                let first = (u64::from(immediate) + u64::from(extra)) / 4;
                let mut loaded = Vec::new();
                for index in 0..dwords {
                    let old = read_uniform(dst + index, &mut operations, &mut facts)?;
                    let word = first + u64::from(index);
                    loaded.push(match u32::try_from(word) {
                        Ok(word) if word < u32::MAX => {
                            let value = Value(operations.len());
                            operations.push((offset, Op::ScalarLoad { word, old }));
                            facts.push(KnownBits::UNKNOWN);
                            value
                        }
                        // Beyond any dispatch: the word is not loaded.
                        _ => old,
                    });
                }
                for (slot, value) in (usize::from(dst)..).zip(loaded) {
                    scalars[slot] = ScalarValue::Pending(value);
                }
                // A scalar load writes every destination register. Record the
                // synthetic descriptor loads so an image sample cannot consume
                // arbitrary SGPR content.
                for slot in usize::from(dst)..usize::from(dst) + usize::from(dwords) {
                    clear_descriptor_origin(&mut descriptor_origin, slot);
                }
                let expected = if soffset.is_none() && dwords == 4 {
                    match (dst, immediate) {
                        (8, 0x0) => Some(0x0),
                        (12, 0x10) => Some(0x10),
                        (16, 0x20) => Some(0x20),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(expected) = expected {
                    for slot in &mut descriptor_origin[usize::from(dst)..usize::from(dst) + 4] {
                        *slot = Some(expected);
                    }
                }
                continue;
            }
            Instruction::WaitScalarLoad => {
                for slot in &mut scalars {
                    if let ScalarValue::Pending(value) = *slot {
                        *slot = ScalarValue::Runtime(value);
                    }
                }
                // The same LGKM counter returns data-share read and atomic
                // values (guide 4.4). The bounded model allows one outstanding
                // returning DS instruction and completes it here.
                if let Some((first, values)) = pending_ds_return.take() {
                    for (component, value) in values.into_iter().enumerate() {
                        if let Some(value) = value {
                            registers[first + component] = Some(value);
                        }
                    }
                }
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Register(src),
            } => {
                let value = read(src)?;
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    value,
                    registers[slot],
                )?);
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Immediate(value),
            } => (Some(dst), Op::Constant(value)),
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } if usize::from(register) == VCC_LO
                && let Some(mask) = lane_vcc =>
            {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    mask,
                    registers[slot],
                )?);
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } if let ScalarValue::RuntimeMask(value) = scalars[usize::from(register)] => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    value,
                    registers[slot],
                )?);
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } if let ScalarValue::Runtime(value) = scalars[usize::from(register)] => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    value,
                    registers[slot],
                )?);
                continue;
            }
            // Other SGPR values are wave-uniform and known during translation.
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } => (
                Some(dst),
                Op::Constant(read_scalar(ScalarSource::Register(register))?),
            ),
            // Guide 6.9 permits DPP on a VOP1 move, but MSL lowering has no
            // lane-permute for it; refuse rather than read `src` as if it were
            // the destination lane's own value.
            Instruction::MoveB32 {
                src: VectorSource::Dpp(_),
                ..
            } => return Err(error("DPP-modified source is unsupported in MSL")),
            Instruction::VectorAluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let op = op.base();
                let (left, right) = if op.swaps_sources() {
                    (read(src1)?, read(src0)?)
                } else {
                    (read(src0)?, read(src1)?)
                };
                let VectorLowering::Binary(binary) = op.lowering() else {
                    return Err(error("VOP3 with a lane condition is unsupported"));
                };
                (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
            }
            // PHOENIX_FIRST_LIGHT_V12
            Instruction::VectorBinaryMixedVop3 {op,dst,src0,src1} => {
                let VectorLowering::Binary(binary)=op.lowering() else {return Err(error("mixed VOP3 condition unsupported"));};
                let left=read_vector(src0,&mut operations,&mut facts)?;
                let right=read_vector(src1,&mut operations,&mut facts)?;
                (Some(dst),Op::Binary(Binary::Vector(binary),left,right))
            }
            Instruction::NativeScalarAddF32{..} | Instruction::NativeCndmaskImmediate{..} => return Err(error("V17 requires explicit native scalar/VCC state")),
            Instruction::NativeReadLane{..} | Instruction::NativeReadFirstLane{..} | Instruction::NativeCmpVop3Mixed{..} | Instruction::NativeCmpxEqU32{..} | Instruction::NativeNullMove | Instruction::NativeCmpxEqU32Mixed{..} | Instruction::NativeImageSample2d{..} | Instruction::NativeScalarPointerLoadReg{..} => return Err(error("V16 needs native Wave64 semantics")),
            Instruction::NativeBinaryF32Vop3{..} | Instruction::NativeFmaF32{..} | Instruction::NativeFmacF32{..} | Instruction::NativeMaskLogic{..} | Instruction::NativeMaskPair{..} | Instruction::NativeFloatTripleMixed{..} | Instruction::NativeFloatTriple{..} | Instruction::NativeExpF32{..} | Instruction::NativeBufferLoad4Offset{..} | Instruction::NativeImageStore{..} => return Err(error("V15 requires explicit native execution ABI")),
            Instruction::NativeWaitCounts{..} | Instruction::NativeSampleArrayL{..} | Instruction::NativeGather4Lz{..} | Instruction::NativeBufferLoad3{..} | Instruction::NativeCompressedExport{..} | Instruction::NativeSqrtF32{..} | Instruction::NativeRcpF32{..} | Instruction::NativeCosF32{..} | Instruction::NativeSinF32{..} | Instruction::NativeLogF32{..} => return Err(error("native V14 instruction requires native resource/execution ABI")),
            Instruction::ScalarPointerLoad {..} => return Err(error("raw scalar pointer requires native resource ABI")),
            Instruction::InterpolateMove {..} => return Err(error("interpolation move requires primitive parameter ABI")),
            Instruction::VectorBinaryVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let VectorLowering::Binary(binary) = op.lowering() else {
                    return Err(error("VOP3 with a lane condition is unsupported"));
                };
                (
                    Some(dst),
                    Op::Binary(Binary::Vector(binary), read(src0)?, read(src1)?),
                )
            }
            Instruction::VectorUnaryVop3 { op, dst, src } => {
                let source = read(src)?;
                (Some(dst), Op::Unary(op.base().lowering(), source))
            }
            Instruction::VectorIntegerMixedVop3 {op,dst,src0,src1,src2} => {
                let x=read_vector(src0,&mut operations,&mut facts)?;
                let y=read_vector(src1,&mut operations,&mut facts)?;
                let z=read_vector(src2,&mut operations,&mut facts)?;
                (Some(dst),Op::Ternary(op.lowering(),x,y,z))
            }
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (Some(dst), Op::Ternary(op.lowering(), first, second, third))
            }
            Instruction::VectorF16AluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let left = read_vector(src0, &mut operations, &mut facts)?;
                let right = read_vector(src1, &mut operations, &mut facts)?;
                let VectorLowering::Binary(binary) = op.base().lowering() else {
                    return Err(error(
                        "VOP3 binary16 form with a lane condition is unsupported",
                    ));
                };
                if binary.is_accumulator() {
                    let accumulator = read(dst)?;
                    (
                        Some(dst),
                        Op::Ternary(VectorTernary::FmaF16, left, right, accumulator),
                    )
                } else {
                    (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
                }
            }
            Instruction::VectorLdexpF16Vop3 {
                op: _,
                dst,
                src0,
                src1,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                (
                    Some(dst),
                    Op::Binary(Binary::Vector(VectorBinary::LdexpF16), first, second),
                )
            }
            Instruction::VectorPackF16Vop3 {
                op: _,
                dst,
                src0,
                src1,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                (
                    Some(dst),
                    Op::Binary(Binary::Vector(VectorBinary::PackB32F16), first, second),
                )
            }
            Instruction::VectorF16TernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                let third = read_vector(src2, &mut operations, &mut facts)?;
                let operation = match op {
                    VectorF16TernaryVop3Op::FmaF16 => VectorTernary::FmaF16,
                    VectorF16TernaryVop3Op::Min3F16 => VectorTernary::Min3F16,
                    VectorF16TernaryVop3Op::Max3F16 => VectorTernary::Max3F16,
                    VectorF16TernaryVop3Op::Med3F16 => VectorTernary::Med3F16,
                };
                (Some(dst), Op::Ternary(operation, first, second, third))
            }
            Instruction::VectorFloatAluVop3 {
                op,
                dst,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
            } => {
                // PHOENIX_V71_OMOD: output modifiers are lowered by the
                // graphics lifter; the wave lifter stays bounded.
                if omod != 0 || clamp {
                    return Err(error("VOP3 output modifiers are outside the wave lifter subset"));
                }
                let left = read_vector(src0, &mut operations, &mut facts)?;
                let right = read_vector(src1, &mut operations, &mut facts)?;
                let left = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    left,
                    abs & 1 != 0,
                    neg & 1 != 0,
                );
                let right = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    right,
                    abs & 2 != 0,
                    neg & 2 != 0,
                );
                let op = op.base();
                let (left, right) = if op.swaps_sources() {
                    (right, left)
                } else {
                    (left, right)
                };
                let VectorLowering::Binary(binary) = op.lowering() else {
                    return Err(error("VOP3 float ALU with a lane condition is unsupported"));
                };
                (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
            }
            Instruction::VectorTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                abs,
                neg,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                let third = read_vector(src2, &mut operations, &mut facts)?;
                let first = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    first,
                    abs & 1 != 0,
                    neg & 1 != 0,
                );
                let second = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    second,
                    abs & 2 != 0,
                    neg & 2 != 0,
                );
                let third = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    third,
                    abs & 4 != 0,
                    neg & 4 != 0,
                );
                (Some(dst), Op::Ternary(op.lowering(), first, second, third))
            }
            Instruction::VectorPackedVop3 {
                op,
                dst,
                src0,
                src1,
                select,
            } => {
                let left = read(src0)?;
                let right = read(src1)?;
                (
                    Some(dst),
                    Op::Packed {
                        op: op.lowering(),
                        first: left,
                        second: right,
                        select,
                    },
                )
            }
            Instruction::VectorPackedMadVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                select,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (
                    Some(dst),
                    Op::PackedMad {
                        op: op.lowering(),
                        first,
                        second,
                        third,
                        select,
                    },
                )
            }
            Instruction::VectorPackedDotVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                ..
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (
                    Some(dst),
                    Op::PackedDot(op.lowering(), first, second, third),
                )
            }
            Instruction::VectorPackedFloatVop3 {
                op,
                dst,
                src0,
                src1,
                low_neg,
                high_neg,
                select,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                (
                    Some(dst),
                    Op::PackedF16 {
                        op: op.lowering(),
                        first,
                        second,
                        low_neg,
                        high_neg,
                        select,
                    },
                )
            }
            Instruction::VectorPackedFloatTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                select,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (
                    Some(dst),
                    Op::PackedF16Fma {
                        op: op.lowering(),
                        first,
                        second,
                        third,
                        low_neg,
                        high_neg,
                        select,
                    },
                )
            }
            Instruction::ScalarUnary {
                op: op @ ScalarUnaryOp::MovB32,
                dst,
                src,
            } => {
                // Restoring a saved run-time mask into EXEC_LO re-enters the
                // run-time subset; a compile-time source resolves statically.
                if dst == 126
                    && let ScalarSource::Register(register) = src
                    && let ScalarValue::RuntimeMask(saved) = scalars[usize::from(register)]
                {
                    exec = u32::MAX;
                    exec_runtime = Some(saved);
                    scalars[EXEC_LO] = ScalarValue::RuntimeMask(saved);
                    continue;
                }
                let (value, _, _) = op.evaluate(read_scalar(src)?, exec);
                if dst < 8 {
                    return Err(error("scalar move would modify a resource descriptor"));
                }
                if dst == 126 {
                    exec = value;
                    exec_runtime = None;
                }
                if usize::from(dst) == VCC_LO {
                    lane_vcc = None;
                }
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                *slot = ScalarValue::Known(value);
                clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                continue;
            }
            Instruction::ScalarUnary { op, dst, src } => {
                if op.writes_exec() {
                    // Run-time EXEC subset (docs/shaders/exec-divergence.md): the
                    // source mask or the current EXEC may be lane-derived. Only
                    // the plain AND/OR/XOR combinations enter this subset.
                    let runtime_src = match src {
                        ScalarSource::Register(register) if usize::from(register) == VCC_LO => {
                            lane_vcc
                        }
                        ScalarSource::Register(register) => match scalars[usize::from(register)] {
                            ScalarValue::RuntimeMask(value) => Some(value),
                            _ => None,
                        },
                        _ => None,
                    };
                    if runtime_src.is_some() || exec_runtime.is_some() {
                        let combine = match op {
                            ScalarUnaryOp::AndSaveExecB32 => VectorBinary::And,
                            ScalarUnaryOp::OrSaveExecB32 => VectorBinary::Or,
                            ScalarUnaryOp::XorSaveExecB32 => VectorBinary::Xor,
                            _ => {
                                return Err(error(
                                    "only s_and/or/xor_saveexec_b32 accept a run-time EXEC or source mask",
                                ));
                            }
                        };
                        if dst < 8 {
                            return Err(error("scalar unary would modify a resource descriptor"));
                        }
                        let src_value = match runtime_src {
                            Some(value) => value,
                            None => {
                                constant(&mut operations, &mut facts, offset, read_scalar(src)?)
                            }
                        };
                        let exec_value = match exec_runtime {
                            Some(value) => value,
                            None => constant(&mut operations, &mut facts, offset, exec),
                        };
                        let combined = Value(operations.len());
                        operations.push((
                            offset,
                            Op::Binary(Binary::Vector(combine), src_value, exec_value),
                        ));
                        facts.push(KnownBits::UNKNOWN);
                        let slot = scalars.get_mut(usize::from(dst)).ok_or_else(|| {
                            error("scalar destination exceeds the fixture register file")
                        })?;
                        *slot = match exec_runtime {
                            Some(value) => ScalarValue::RuntimeMask(value),
                            None => ScalarValue::Known(exec),
                        };
                        clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                        scalars[EXEC_LO] = ScalarValue::RuntimeMask(combined);
                        exec = u32::MAX;
                        exec_runtime = Some(combined);
                        scc = Scc::Runtime(combined);
                        continue;
                    }
                }
                let src = read_scalar(src)?;
                if dst < 8 {
                    return Err(error("scalar unary would modify a resource descriptor"));
                }
                let (value, mask, flag) = op.evaluate(src, exec);
                if op.writes_exec() {
                    // The EXEC-writing forms combine the source with the mask and
                    // write the result back to EXEC_LO. The mask is a compile-time
                    // value here, so the destination and the mask agree.
                    exec = mask;
                    scalars[EXEC_LO] = ScalarValue::Known(mask);
                }
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                *slot = ScalarValue::Known(value);
                clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                if let Some(flag) = flag {
                    scc = Scc::Known(flag);
                }
                continue;
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let (src0, src1) = (read_scalar(src0)?, read_scalar(src1)?);
                let scc_in = if op.reads_scc() {
                    scc.known("SOP2 SCC input reads uninitialized SCC")
                        .map_err(error)?
                } else {
                    false
                };
                if dst < 8 {
                    return Err(error("scalar ALU would modify a resource descriptor"));
                }
                let (value, flag) = op.evaluate(src0, src1, scc_in);
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                *slot = ScalarValue::Known(value);
                clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                if let Some(flag) = flag {
                    scc = Scc::Known(flag);
                }
                continue;
            }
            Instruction::ScalarCompare { op, src0, src1 } if op.width() == 64 => {
                let (ScalarSource::Register(r0), ScalarSource::Register(r1)) = (src0, src1) else {
                    return Err(error("64-bit SOPC compare requires SGPR pair operands"));
                };
                if is_runtime(ScalarSource::Register(r0))
                    || is_runtime(ScalarSource::Register(r0 + 1))
                    || is_runtime(ScalarSource::Register(r1))
                    || is_runtime(ScalarSource::Register(r1 + 1))
                {
                    let left_lo = read_uniform(r0, &mut operations, &mut facts)?;
                    let left_hi = read_uniform(r0 + 1, &mut operations, &mut facts)?;
                    let right_lo = read_uniform(r1, &mut operations, &mut facts)?;
                    let right_hi = read_uniform(r1 + 1, &mut operations, &mut facts)?;
                    scc = Scc::Runtime(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::ScalarTest64Eq {
                            not_equal: op.relation() == CompareRelation::NotEqual,
                            left_lo,
                            left_hi,
                            right_lo,
                            right_hi,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    continue;
                }
                let left = u64::from(read_scalar(ScalarSource::Register(r0))?)
                    | (u64::from(read_scalar(ScalarSource::Register(r0 + 1))?) << 32);
                let right = u64::from(read_scalar(ScalarSource::Register(r1))?)
                    | (u64::from(read_scalar(ScalarSource::Register(r1 + 1))?) << 32);
                scc = Scc::Known(op.test_bits(left, right));
                continue;
            }
            Instruction::ScalarCompare { op, src0, src1 } => {
                let operand = |source, operations: &mut Vec<_>, facts: &mut Vec<_>| {
                    Ok(match source {
                        ScalarSource::Register(register) => {
                            read_uniform(register, operations, facts)?
                        }
                        ScalarSource::Immediate(bits) => constant(operations, facts, offset, bits),
                    })
                };
                if !(is_runtime(src0) || is_runtime(src1)) {
                    scc = Scc::Known(op.test(read_scalar(src0)?, read_scalar(src1)?));
                    continue;
                }
                let left = operand(src0, &mut operations, &mut facts)?;
                let right = operand(src1, &mut operations, &mut facts)?;
                let Some(relation) = op.semantics().relation else {
                    return Err(error("scalar compare without a relation"));
                };
                scc = Scc::Runtime(Value(operations.len()));
                operations.push((
                    offset,
                    Op::ScalarTest {
                        relation,
                        signed: op.semantics().signedness == Signedness::Signed,
                        left,
                        right,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                continue;
            }
            Instruction::ScalarBitTest { op, src0, src1 } => {
                let wide = op.width() == 64;
                if is_runtime(ScalarSource::Register(src0))
                    || (wide && is_runtime(ScalarSource::Register(src0 + 1)))
                    || is_runtime(ScalarSource::Register(src1))
                {
                    let low = read_uniform(src0, &mut operations, &mut facts)?;
                    let high = if wide {
                        Some(read_uniform(src0 + 1, &mut operations, &mut facts)?)
                    } else {
                        None
                    };
                    let bit_index = read_uniform(src1, &mut operations, &mut facts)?;
                    scc = Scc::Runtime(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::ScalarBitTest {
                            expected: op.expected_bit(),
                            low,
                            high,
                            bit_index,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    continue;
                }
                let lo = read_scalar(ScalarSource::Register(src0))?;
                let hi = if wide {
                    read_scalar(ScalarSource::Register(src0 + 1))?
                } else {
                    0
                };
                let index = read_scalar(ScalarSource::Register(src1))?;
                let value = u64::from(lo) | (u64::from(hi) << 32);
                scc = Scc::Known(op.test_bits(value, index));
                continue;
            }
            // docs/shaders/scalar-immediate.md.
            Instruction::ScalarImmediate { op, dst, simm16 } => {
                if dst < 8 {
                    return Err(error("scalar immediate would modify a resource descriptor"));
                }
                let scc_in = if op.reads_scc() {
                    scc.known("SOPK SCC input reads uninitialized SCC")
                        .map_err(error)?
                } else {
                    false
                };
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                let old = if op.reads_dst() {
                    match *slot {
                        ScalarValue::Known(value) => value,
                        ScalarValue::RuntimeMask(_) => {
                            return Err(error("SOPK reads a runtime-only SGPR compare mask"));
                        }
                        ScalarValue::Runtime(_) | ScalarValue::Pending(_) => {
                            return Err(error("SOPK reads a run-time loaded SGPR"));
                        }
                        ScalarValue::Uninitialized => {
                            return Err(error("SOPK reads an uninitialized SGPR"));
                        }
                    }
                } else {
                    0
                };
                let (value, flag) = op.evaluate(old, simm16, scc_in);
                if let Some(value) = value {
                    *slot = ScalarValue::Known(value);
                    clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                }
                if let Some(flag) = flag {
                    scc = Scc::Known(flag);
                }
                continue;
            }
            Instruction::ScalarImmediateCompare { op, src, simm16 } => {
                if !is_runtime(ScalarSource::Register(src)) {
                    scc = Scc::Known(op.test(read_scalar(ScalarSource::Register(src))?, simm16));
                    continue;
                }
                let signed = op.semantics().signedness == Signedness::Signed;
                // Guide 12.2: the unsigned compares zero-extend SIMM16.
                let extended = if signed {
                    i32::from(simm16 as i16) as u32
                } else {
                    u32::from(simm16)
                };
                let left = read_uniform(src, &mut operations, &mut facts)?;
                let right = constant(&mut operations, &mut facts, offset, extended);
                scc = Scc::Runtime(Value(operations.len()));
                operations.push((
                    offset,
                    Op::ScalarTest {
                        relation: op.relation(),
                        signed,
                        left,
                        right,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                continue;
            }
            // docs/shaders/vector-compare.md sections 3 and 5.
            // Both encodings share the Wave32 lane mask implementation.
            compare @ (Instruction::VectorCompare { .. }
            | Instruction::VectorCompareVop3 { .. }
            | Instruction::VectorCompareVop3Pair { .. }) => {
                // Lane masks are emitted by recomputing per-lane pure inputs.
                // Re-evaluating a data-share read would sample the wrong point
                // in the memory timeline, and re-evaluating an atomic would
                // mutate memory again, so this bounded subset keeps compares
                // before all DS instructions.
                if ds_seen {
                    return Err(error(
                        "vector compare after data-share memory is outside the bounded subset",
                    ));
                }
                let (op, name, explicit, sdst, src0, src1, abs, neg) = match compare {
                    Instruction::VectorCompare { op, src0, src1 } => {
                        (op, op.assembly_name(), false, VCC_LO, src0, src1, 0, 0)
                    }
                    Instruction::VectorCompareVop3 {
                        op,
                        sdst,
                        src0,
                        src1,
                        abs,
                        neg,
                    } => (
                        op.base(),
                        op.assembly_name(),
                        true,
                        usize::from(sdst),
                        VectorSource::Register(src0),
                        src1,
                        abs,
                        neg,
                    ),
                    Instruction::VectorCompareVop3Pair {
                        op,
                        sdst,
                        src0,
                        src1,
                    } => (
                        op.base(),
                        op.assembly_name(),
                        true,
                        usize::from(sdst),
                        VectorSource::Register(src0),
                        src1,
                        0,
                        0,
                    ),
                    _ => unreachable!("only vector compares reach this arm"),
                };
                let constant =
                    |operations: &mut Vec<(usize, Op)>, facts: &mut Vec<KnownBits>, bits: u32| {
                        let value = Value(operations.len());
                        operations.push((offset, Op::Constant(bits)));
                        facts.push(KnownBits::constant(bits));
                        value
                    };
                if exec == 0 {
                    if sdst == VCC_LO {
                        scalars[VCC_HI] = ScalarValue::Uninitialized;
                        scalars[VCC_LO] = ScalarValue::Known(0);
                        lane_vcc = None;
                    } else {
                        // The mask is fully written as zero even when EXEC is
                        // empty. Keep the conservative runtime-mask boundary:
                        // vector moves may read it, scalar operations may not.
                        let zero = constant(&mut operations, &mut facts, 0);
                        scalars[sdst] = ScalarValue::RuntimeMask(zero);
                        clear_descriptor_origin(&mut descriptor_origin, sdst);
                    }
                    continue;
                }
                let high = if op.semantics().width == 64 {
                    // Guide §3.6.3 and contract §2a put the high word at base + 1.
                    let left = match src0 {
                        VectorSource::Register(base) => read(base + 1)?,
                        VectorSource::Scalar(base) => {
                            read_uniform(base + 1, &mut operations, &mut facts)?
                        }
                        VectorSource::Immediate(bits) => {
                            let high = ((bits as i32) >> 31) as u32;
                            constant(&mut operations, &mut facts, high)
                        }
                        // The gfx1030 decoder conservatively refuses VOPC DPP.
                        VectorSource::Dpp(_) => {
                            return Err(error("DPP-modified source is unsupported in MSL"));
                        }
                    };
                    Some((left, read(src1 + 1)?))
                } else {
                    None
                };
                let src0 = match src0 {
                    VectorSource::Register(register) => read(register)?,
                    VectorSource::Scalar(register) if usize::from(register) == VCC_LO => {
                        match (lane_vcc, scalars[VCC_LO]) {
                            (Some(mask), _) => mask,
                            (None, ScalarValue::Known(bits)) => {
                                constant(&mut operations, &mut facts, bits)
                            }
                            (None, _) => {
                                return Err(error("compare reads uninitialized VCC_LO"));
                            }
                        }
                    }
                    VectorSource::Scalar(register) => {
                        read_uniform(register, &mut operations, &mut facts)?
                    }
                    VectorSource::Immediate(bits) => constant(&mut operations, &mut facts, bits),
                    // The gfx1030 decoder conservatively refuses VOPC DPP.
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP-modified source is unsupported in MSL"));
                    }
                };
                let src1 = read(src1)?;
                let mask = Value(operations.len());
                operations.push((
                    offset,
                    Op::LaneMask {
                        op,
                        name,
                        sdst: explicit.then_some(sdst),
                        src0,
                        src1,
                        high,
                        abs,
                        neg,
                        exec,
                        exec_runtime,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                if sdst == VCC_LO {
                    scalars[VCC_LO] = ScalarValue::Uninitialized;
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                    lane_vcc = Some(mask);
                } else {
                    scalars[sdst] = ScalarValue::RuntimeMask(mask);
                    clear_descriptor_origin(&mut descriptor_origin, sdst);
                }
                continue;
            }
            Instruction::Branch { .. }
            | Instruction::BranchSccZero { .. }
            | Instruction::BranchSccNonzero { .. }
            | Instruction::BranchExecZero { .. }
            | Instruction::BranchExecNonzero { .. }
            | Instruction::BranchVccZero { .. }
            | Instruction::BranchVccNonzero { .. }
            | Instruction::WaitLoad
            | Instruction::EndProgram => {
                let scc1=matches!(instruction.instruction,Instruction::BranchSccNonzero{..});
                let vccnz=matches!(instruction.instruction,Instruction::BranchVccNonzero{..});
                let control=if scc1 {SoppControlOp::BranchSccZero}else if vccnz {SoppControlOp::BranchVccZero}else{instruction.instruction.sopp_control().expect("decoded SOPP control")};
                match control {
                    SoppControlOp::WaitLoad => {
                        if let Some(writes) = pending_load.take() {
                            for (register, value) in writes {
                                registers[register] = Some(value);
                            }
                        }
                        continue;
                    }
                    SoppControlOp::EndProgram => {
                        if (!stored && !flat_mode)
                            || store_pending
                            || image_store_pending
                            || pending_load.is_some()
                            || pending_ds_return.is_some()
                            || scalar_load_pending(&scalars)
                        {
                            return Err(error(
                                "termination requires one completed store and no pending loads",
                            ));
                        }
                        return Ok(operations);
                    }
                    op => {
                        let target = instruction.branch_target().expect("decoded SOPP branch");
                        let runtime = match (op, lane_vcc, scc) {
                            (SoppControlOp::BranchVccZero, Some(mask), _) => Some((if vccnz {"vccnz"}else{"vccz"}, mask)),
                            (SoppControlOp::BranchSccZero, _, Scc::Runtime(value)) => {
                                Some((if scc1 {"scc1"}else{"scc0"}, value))
                            }
                            // EXEC-testing branches are wave-uniform even when
                            // the mask is run-time: they test EXEC_LO as a whole.
                            (SoppControlOp::BranchExecZero, _, _) => {
                                exec_runtime.map(|mask| ("execz", mask))
                            }
                            (SoppControlOp::BranchExecNonzero, _, _) => {
                                exec_runtime.map(|mask| ("execnz", mask))
                            }
                            _ => None,
                        };
                        if let Some((test, mask)) = runtime {
                            if target <= offset {
                                return Err(error("a run-time branch requires a forward target"));
                            }
                            runtime_branches.push(offset);
                            if pending_load.is_some() || pending_ds_return.is_some() {
                                return Err(error(
                                    "a runtime branch requires no outstanding memory-load return",
                                ));
                            }
                            if scalar_load_pending(&scalars) {
                                return Err(error(
                                    "a runtime branch requires no outstanding scalar load",
                                ));
                            }
                            region = Some(Region {
                                end: target,
                                test,
                                mask,
                                before: registers,
                                fallthrough: None,
                            });
                            (None, Op::RuntimeBranch { test, mask, target })
                        } else {
                            let taken = match op {
                                SoppControlOp::Branch => true,
                                SoppControlOp::BranchSccZero => scc.known("conditional branch reads uninitialized SCC").map_err(error)? == scc1,
                                SoppControlOp::BranchVccZero => {
                                    let ScalarValue::Known(bits) = scalars[VCC_LO] else {
                                        return Err(error(
                                            "conditional branch reads uninitialized VCC_LO",
                                        ));
                                    };
                                    if vccnz { bits != 0 } else { bits == 0 }
                                }
                                SoppControlOp::BranchExecZero => exec == 0,
                                SoppControlOp::BranchExecNonzero => exec != 0,
                                SoppControlOp::WaitLoad | SoppControlOp::EndProgram => {
                                    unreachable!()
                                }
                                SoppControlOp::Barrier => {
                                    return Err(error("misclassified threadgroup barrier"));
                                }
                            };
                            if taken {
                                // A compile-time branch jumps to a decoded boundary.
                                // Backward loop edges cannot enclose a run-time region.
                                if target <= offset
                                    && (region.is_some()
                                        || runtime_branches
                                            .iter()
                                            .any(|branch| (target..=offset).contains(branch)))
                                {
                                    return Err(error(
                                        "a loop body may not contain a run-time branch region",
                                    ));
                                }
                                pc = decoded
                                    .binary_search_by_key(&target, |instruction| instruction.offset)
                                    .map_err(|_| {
                                        error("branch target must be an instruction boundary")
                                    })?;
                            }
                            (None, Op::ScalarBranch { target, taken })
                        }
                    }
                }
            }
            vcc_vop3 @ (Instruction::VectorCndmaskVop3 { .. }
            | Instruction::VectorCarryVop3 { .. }) => {
                let (op, dst, src0, src1) = match vcc_vop3 {
                    Instruction::VectorCndmaskVop3 {
                        op,
                        dst,
                        src0,
                        src1,
                        cond,
                    } => {
                        // Wave path: only VGPR cndmask sources with a vcc_lo
                        // condition are modeled here; scalar/immediate
                        // sources and scalar-pair conditions are refused
                        // rather than miscompiled (the graphics lifter
                        // handles them).
                        if cond != xenora_decoder::CndmaskCondition::VccLo {
                            return Err(error("wave cndmask scalar-pair condition not modeled"));
                        }
                        let reg = |s: VectorSource| match s {
                            VectorSource::Register(r) => Ok(r),
                            _ => Err(error("wave cndmask requires VGPR sources")),
                        };
                        (op.base(), dst, reg(src0)?, reg(src1)?)
                    }
                    Instruction::VectorCarryVop3 {
                        op,
                        dst,
                        src0,
                        src1,
                        ..
                    } => (op.base(), dst, src0, src1),
                    _ => unreachable!("only explicit-mask VOP3 forms reach this arm"),
                };
                let src0 = read(src0)?;
                let src1 = read(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (src1, src0)
                } else {
                    (src0, src1)
                };
                let VectorLowering::Vcc(primitive) = op.lowering() else {
                    unreachable!("explicit-mask VOP3 forms reuse VCC lowering")
                };
                let mask = match (lane_vcc, scalars[VCC_LO]) {
                    (Some(mask), _) => mask,
                    (None, ScalarValue::Known(bits)) => {
                        constant(&mut operations, &mut facts, offset, bits)
                    }
                    (None, _) => {
                        return Err(error("explicit-mask vector ALU reads uninitialized VCC_LO"));
                    }
                };
                if op.writes_vcc() {
                    if ds_seen {
                        return Err(error(
                            "vector carry after data-share memory is outside the bounded subset",
                        ));
                    }
                    let flag = Value(operations.len());
                    operations.push((
                        offset,
                        Op::VccArithmetic {
                            primitive,
                            left,
                            right,
                            mask,
                            flag: true,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    lane_vcc = Some(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::CarryMask {
                            flag,
                            exec,
                            exec_runtime,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    scalars[VCC_LO] = ScalarValue::Uninitialized;
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                }
                (
                    Some(dst),
                    Op::VccArithmetic {
                        primitive,
                        left,
                        right,
                        mask,
                        flag: false,
                    },
                )
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let src0 = read_vector(src0, &mut operations, &mut facts)?;
                let src1 = read(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (src1, src0)
                } else {
                    (src0, src1)
                };
                match op.lowering() {
                    VectorLowering::Binary(binary) if binary.is_accumulator() => {
                        let accumulator = read(dst)?;
                        (
                            Some(dst),
                            Op::Ternary(VectorTernary::FmaF16, left, right, accumulator),
                        )
                    }
                    VectorLowering::Binary(binary) => {
                        (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
                    }
                    VectorLowering::Vcc(primitive) => {
                        let mask = match (lane_vcc, scalars[VCC_LO]) {
                            (Some(mask), _) => mask,
                            (None, ScalarValue::Known(bits)) => {
                                constant(&mut operations, &mut facts, offset, bits)
                            }
                            (None, _) => {
                                return Err(error("vector ALU reads uninitialized VCC_LO"));
                            }
                        };
                        if op.writes_vcc() {
                            if ds_seen {
                                return Err(error(
                                    "vector carry after data-share memory is outside the bounded subset",
                                ));
                            }
                            let flag = Value(operations.len());
                            operations.push((
                                offset,
                                Op::VccArithmetic {
                                    primitive,
                                    left,
                                    right,
                                    mask,
                                    flag: true,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                            lane_vcc = Some(Value(operations.len()));
                            operations.push((
                                offset,
                                Op::CarryMask {
                                    flag,
                                    exec,
                                    exec_runtime,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                            scalars[VCC_LO] = ScalarValue::Uninitialized;
                            scalars[VCC_HI] = ScalarValue::Uninitialized;
                        }
                        (
                            Some(dst),
                            Op::VccArithmetic {
                                primitive,
                                left,
                                right,
                                mask,
                                flag: false,
                            },
                        )
                    }
                }
            }
            Instruction::VectorUnary { op, dst, src } => {
                let source = read_vector(src, &mut operations, &mut facts)?;
                (Some(dst), Op::Unary(op.lowering(), source))
            }
            Instruction::VectorSwap { dst, src, .. } => {
                // Guide 12.8: capture both old values before updating either VGPR.
                // read() also rejects v0 and registers with outstanding loads.
                let old_dst = read(dst)?;
                let old_src = read(src)?;
                if dst != src {
                    registers[usize::from(dst)] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        old_src,
                        Some(old_dst),
                    )?);
                    registers[usize::from(src)] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        old_dst,
                        Some(old_src),
                    )?);
                }
                continue;
            }
            Instruction::ImageGetResInfo {
                dst, coord, dmask, ..
            } => {
                if dmask != 0xf {
                    return Err(error(
                        "resource-information queries require dmask:0xf in the bounded contract",
                    ));
                }
                let first_slot = usize::from(dst);
                if first_slot + 4 > registers.len() {
                    return Err(error(
                        "resource-information destination span exceeds the register file",
                    ));
                }
                if scalar_load_pending(&scalars) {
                    return Err(error(
                        "resource-information query before the scalar descriptor load wait",
                    ));
                }
                verify_load_descriptor_provenance(&descriptor_origin, offset)?;
                let mip = read(coord)?;
                for component in 0..4u8 {
                    let slot = first_slot + usize::from(component);
                    if slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_contains(pending_ds_return, slot)
                    {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let query = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((offset, Op::ImageGetResInfo { mip, component }));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        query,
                        registers[slot],
                    )?);
                }
                continue;
            }
            Instruction::ImageStore {
                data, coord, dmask, ..
            }
            | Instruction::ImageStoreMip {
                data, coord, dmask, ..
            } => {
                if scalar_load_pending(&scalars) {
                    return Err(error("image store before the scalar descriptor load wait"));
                }
                verify_load_descriptor_provenance(&descriptor_origin, offset)?;
                let explicit_mip =
                    matches!(instruction.instruction, Instruction::ImageStoreMip { .. });
                let x = read(coord)?;
                let y = read(coord + 1)?;
                let mip = if explicit_mip {
                    read(coord + 2)?
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0));
                    operations.push((offset, Op::Constant(0)));
                    zero
                };
                let mut components = [x; 4];
                let mut slot = data;
                for (component, output) in components.iter_mut().enumerate() {
                    if dmask & (1u8 << component) == 0 {
                        continue;
                    }
                    *output = read(slot)?;
                    slot += 1;
                }
                facts.push(KnownBits::UNKNOWN);
                operations.push((
                    offset,
                    Op::ImageStore {
                        x,
                        y,
                        mip,
                        components,
                        dmask,
                        explicit_mip,
                        exec,
                    },
                ));
                image_store_pending = true;
                continue;
            }
            Instruction::ImageLoad {
                dst, coord, dmask, ..
            }
            | Instruction::ImageLoadMip {
                dst, coord, dmask, ..
            } => {
                // PHOENIX_V70_DIM5_ARRAY: the wave/lib lifter has no
                // texture-array form yet; the graphics lifter executes
                // DIM5 loads. Reject precisely instead of misreading the
                // array index as a mip level.
                if matches!(instruction.instruction, Instruction::ImageLoad { array_coord: Some(_), .. }) {
                    return Err(error("DIM5 2D-array image_load is outside the wave lifter subset"));
                }
                if image_store_pending {
                    return Err(error("image load before the typed-store wait"));
                }
                let first_slot = usize::from(dst);
                let end_slot = first_slot + dmask.count_ones() as usize;
                if end_slot > registers.len() {
                    return Err(error(
                        "image load destination span exceeds the register file",
                    ));
                }
                if scalar_load_pending(&scalars) {
                    return Err(error("image load before the scalar descriptor load wait"));
                }
                verify_load_descriptor_provenance(&descriptor_origin, offset)?;
                let explicit_mip =
                    matches!(instruction.instruction, Instruction::ImageLoadMip { .. });
                let x = read(coord)?;
                let y = read(coord + 1)?;
                let mip = if explicit_mip {
                    read(coord + 2)?
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0));
                    operations.push((offset, Op::Constant(0)));
                    zero
                };
                let components = (0..4u8).filter(|&component| dmask & (1 << component) != 0);
                for (slot, component) in (first_slot..end_slot).zip(components) {
                    if slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_contains(pending_ds_return, slot)
                    {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let load = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((
                        offset,
                        Op::ImageLoad {
                            x,
                            y,
                            mip,
                            component,
                            explicit_mip,
                        },
                    ));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        load,
                        registers[slot],
                    )?);
                }
                continue;
            }
            Instruction::ImageSampleLz {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleL {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleB {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleD {
                dst, coord, dmask, ..
            }
            | Instruction::ImageGather4 {
                dst, coord, dmask, ..
            } => {
                let first_slot = usize::from(dst);
                let gather4 = matches!(instruction.instruction, Instruction::ImageGather4 { .. });
                let end_slot = first_slot
                    + if gather4 {
                        4
                    } else {
                        dmask.count_ones() as usize
                    };
                if end_slot > registers.len() {
                    return Err(error(
                        "image sample destination span exceeds the register file",
                    ));
                }
                // The synthetic binding (resource s[8:15] -> texture(0), sampler
                // s[16:19] -> sampler(0)) was already checked in the verify loop.
                // The descriptors must be the three s_buffer_load_dwordx4 words
                // of the synthetic input, with no later writes before the sample.
                if scalar_load_pending(&scalars) {
                    return Err(error("image sample before the scalar descriptor load wait"));
                }
                verify_descriptor_provenance(&descriptor_origin, offset)?;
                let explicit_lod = matches!(
                    instruction.instruction,
                    Instruction::ImageSampleL { .. } | Instruction::ImageSampleB { .. }
                );
                let biased = matches!(instruction.instruction, Instruction::ImageSampleB { .. });
                let derivative =
                    matches!(instruction.instruction, Instruction::ImageSampleD { .. });
                let (u, v) = if biased {
                    (read(coord + 1)?, read(coord + 2)?)
                } else if derivative {
                    (read(coord + 4)?, read(coord + 5)?)
                } else {
                    (read(coord)?, read(coord + 1)?)
                };
                let derivatives = if derivative {
                    Some((
                        read(coord)?,
                        read(coord + 1)?,
                        read(coord + 2)?,
                        read(coord + 3)?,
                    ))
                } else {
                    None
                };
                let lod = if explicit_lod {
                    if biased {
                        read(coord)?
                    } else {
                        read(coord + 2)?
                    }
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0.0f32.to_bits()));
                    operations.push((offset, Op::Constant(0.0f32.to_bits())));
                    zero
                };
                // Guide Table 41, printed page 69: DMASK bit 0 = red, bit 1 =
                // green, bit 2 = blue, bit 3 = alpha; selected components are
                // written to consecutive destination VGPRs in that order. A
                // gather has exactly one selected texture channel but always
                // writes its four footprint texels.
                let components: Vec<u8> = if gather4 {
                    vec![dmask.trailing_zeros() as u8]
                } else {
                    (0..4u8)
                        .filter(|&component| dmask & (1 << component) != 0)
                        .collect()
                };
                for (result_index, slot) in (first_slot..end_slot).enumerate() {
                    let component = if gather4 {
                        components[0]
                    } else {
                        components[result_index]
                    };
                    if slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_contains(pending_ds_return, slot)
                    {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let sample = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((
                        offset,
                        if gather4 {
                            Op::Gather4 {
                                u,
                                v,
                                component,
                                gather_index: result_index as u8,
                                exec,
                            }
                        } else if let Some((dudx, dvdx, dudy, dvdy)) = derivatives {
                            Op::SampleD {
                                dudx,
                                dvdx,
                                dudy,
                                dvdy,
                                u,
                                v,
                                component,
                                exec,
                            }
                        } else {
                            Op::Sample {
                                u,
                                v,
                                lod,
                                component,
                                explicit_lod,
                                biased,
                                exec,
                            }
                        },
                    ));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        sample,
                        registers[slot],
                    )?);
                }
                continue;
            }
            Instruction::DataShareWrite {
                addr,
                data0,
                offset: immediate,
            }
            | Instruction::DataShareWriteNarrow {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareWriteD16High {
                addr,
                data0,
                offset: immediate,
                ..
            } => {
                let address = read(addr)?;
                let mut value = read(data0)?;
                let width = match instruction.instruction {
                    Instruction::DataShareWriteNarrow { width, .. } => Some(width),
                    Instruction::DataShareWriteD16High { width, .. } => {
                        let shift = constant(&mut operations, &mut facts, offset, 16);
                        let shifted = Value(operations.len());
                        operations.push((
                            offset,
                            Op::Binary(Binary::Vector(VectorBinary::ShiftRight), value, shift),
                        ));
                        facts.push(KnownBits::UNKNOWN);
                        value = shifted;
                        Some(width)
                    }
                    _ => None,
                };
                match width {
                    None => {
                        verify_ds_address(&facts, address, &[u32::from(immediate)])
                            .map_err(error)?;
                    }
                    Some(w) => {
                        let bytes = match w {
                            DataShareWriteWidth::Byte => 1u64,
                            DataShareWriteWidth::Halfword => 2u64,
                        };
                        verify_ds_subword_address(facts[address.0], immediate, bytes)
                            .map_err(error)?;
                    }
                }
                ds_seen = true;
                (
                    None,
                    Op::DsWrite {
                        address,
                        value,
                        offset: immediate,
                        width,
                    },
                )
            }
            Instruction::DataShareWriteAddTid {
                data0,
                offset: immediate,
            } => {
                let base = ds_addtid_offset(scalars[M0], immediate).map_err(error)?;
                let value = read(data0)?;
                let address = *addtid_address.get_or_insert_with(|| {
                    ds_addtid_lane_address(&mut operations, &mut facts, offset)
                });
                ds_seen = true;
                (
                    None,
                    Op::DsWrite {
                        address,
                        value,
                        offset: base,
                        width: None,
                    },
                )
            }
            Instruction::DataShareWriteWide { addr, data0, .. }
            | Instruction::DataShareWrite2Wide { addr, data0, .. } => {
                let address = read(addr)?;
                let (first, count, second) = match instruction.instruction {
                    Instruction::DataShareWriteWide { offset, width, .. } => {
                        (u32::from(offset), width.dwords(), None)
                    }
                    Instruction::DataShareWrite2Wide {
                        data1,
                        offset0,
                        offset1,
                        stride,
                        ..
                    } => (
                        stride.qword_byte_offset(offset0),
                        2,
                        (offset0 != offset1).then_some((data1, stride.qword_byte_offset(offset1))),
                    ),
                    _ => unreachable!("only wide LDS writes reach this branch"),
                };
                for (data, base) in std::iter::once((data0, first)).chain(second) {
                    // Each preceding component has the last component's alignment and
                    // a smaller offset. The proof also makes the u16 conversion safe.
                    verify_ds_address(&facts, address, &[base + 4 * (u32::from(count) - 1)])
                        .map_err(error)?;
                    for component in 0..count {
                        let value = read(data + component)?;
                        operations.push((
                            offset,
                            Op::DsWrite {
                                address,
                                value,
                                offset: base as u16 + 4 * u16::from(component),
                                width: None,
                            },
                        ));
                        facts.push(KnownBits::UNKNOWN);
                    }
                }
                ds_seen = true;
                continue;
            }
            Instruction::DataShareWrite2 {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                stride,
            } => {
                let byte_offsets =
                    [offset0, offset1].map(|offset| u32::from(stride.byte_offset(offset)));
                let address = read(addr)?;
                let first = read(data0)?;
                let second = if offset0 == offset1 {
                    first
                } else {
                    read(data1)?
                };
                verify_ds_address(&facts, address, &byte_offsets).map_err(error)?;
                ds_seen = true;
                (
                    None,
                    Op::DsWrite2 {
                        address,
                        first,
                        second,
                        offset0,
                        offset1,
                        stride,
                    },
                )
            }
            Instruction::DataShareAtomicAdd {
                addr,
                data0,
                offset: immediate,
            }
            | Instruction::DataShareAtomicAddReturn {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicAddF32 {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicBitwise {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicMinMax {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicArithmetic {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicExchange {
                addr,
                data0,
                offset: immediate,
                ..
            } => {
                let (kind, destination) = match instruction.instruction {
                    Instruction::DataShareAtomicAddReturn { dst, .. } => {
                        (DsAtomicKind::Add, Some(dst))
                    }
                    Instruction::DataShareAtomicAddF32 { dst, .. } => (DsAtomicKind::AddF32, dst),
                    Instruction::DataShareAtomicBitwise { op, dst, .. } => {
                        (DsAtomicKind::Bitwise(op), dst)
                    }
                    Instruction::DataShareAtomicMinMax { op, dst, .. } => {
                        (DsAtomicKind::MinMax(op), dst)
                    }
                    Instruction::DataShareAtomicArithmetic { op, dst, .. } => {
                        (DsAtomicKind::Arithmetic(op), dst)
                    }
                    Instruction::DataShareAtomicExchange { op, dst, data1, .. } => (
                        DsAtomicKind::Exchange(op, data1.map(&read).transpose()?),
                        dst,
                    ),
                    _ => (DsAtomicKind::Add, None),
                };
                let slot = destination.map(usize::from);
                if let Some(slot) = slot
                    && (slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_return.is_some())
                {
                    return Err(error(
                        "data-share atomic writes the index register or overlaps an outstanding return",
                    ));
                }
                let address = read(addr)?;
                let value = read(data0)?;
                verify_ds_address(&facts, address, &[u32::from(immediate)]).map_err(error)?;
                ds_seen = true;
                let atomic = Op::DsAtomic {
                    kind,
                    address,
                    value,
                    offset: immediate,
                    returns: slot.is_some(),
                };
                if let Some(slot) = slot {
                    let old = Value(operations.len());
                    operations.push((offset, atomic));
                    facts.push(KnownBits::UNKNOWN);
                    registers[slot] = None;
                    pending_ds_return = Some((slot, [Some(old), None, None, None]));
                    continue;
                }
                (None, atomic)
            }
            Instruction::Barrier => {
                ds_seen = true;
                (None, Op::DsBarrier)
            }
            Instruction::DataSharePermute { dst, .. }
            | Instruction::DataShareSwizzle { dst, .. } => {
                if exec_runtime.is_some() {
                    return Err(error(
                        "DS lane permutation requires a static Wave32 EXEC mask",
                    ));
                }
                let slot = usize::from(dst);
                if dst == 0
                    || pending_ds_return.is_some()
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                {
                    return Err(error(
                        "data-share permutation writes the index register or overlaps an outstanding return",
                    ));
                }
                let (selection, source) = match instruction.instruction {
                    Instruction::DataSharePermute {
                        addr,
                        data0,
                        offset: byte_offset,
                        scatter,
                        ..
                    } => (
                        DsLaneSelection::Indexed {
                            address: read(addr)?,
                            byte_offset,
                            scatter,
                        },
                        data0,
                    ),
                    Instruction::DataShareSwizzle { data, pattern, .. } => {
                        (DsLaneSelection::Swizzle(pattern), data)
                    }
                    _ => unreachable!(),
                };
                let data = read(source)?;
                let previous = (exec != u32::MAX).then(|| read(dst)).transpose()?;
                let value = Value(operations.len());
                operations.push((
                    offset,
                    Op::DsPermute {
                        selection,
                        data,
                        previous,
                        exec,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                registers[slot] = None;
                pending_ds_return = Some((slot, [Some(value), None, None, None]));
                ds_seen = true;
                continue;
            }
            Instruction::DataShareRead {
                dst,
                offset: immediate,
                ..
            }
            | Instruction::DataShareReadNarrow {
                dst,
                offset: immediate,
                ..
            }
            | Instruction::DataShareReadAddTid {
                dst,
                offset: immediate,
            }
            | Instruction::DataShareReadD16 {
                dst,
                offset: immediate,
                ..
            } => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_return.is_some()
                {
                    return Err(error(
                        "data-share read writes the index register or overlaps an outstanding return",
                    ));
                }
                let (address, immediate, read_width) = match instruction.instruction {
                    Instruction::DataShareReadAddTid { .. } => {
                        let base = ds_addtid_offset(scalars[M0], immediate).map_err(error)?;
                        let address = *addtid_address.get_or_insert_with(|| {
                            ds_addtid_lane_address(&mut operations, &mut facts, offset)
                        });
                        (address, base, None)
                    }
                    Instruction::DataShareReadNarrow { addr, width, .. } => {
                        let address = read(addr)?;
                        verify_ds_narrow_address(facts[address.0], immediate, width)
                            .map_err(error)?;
                        (address, immediate, Some(width))
                    }
                    Instruction::DataShareReadD16 { addr, width, .. } => {
                        let address = read(addr)?;
                        let width = width.into();
                        verify_ds_narrow_address(facts[address.0], immediate, width)
                            .map_err(error)?;
                        (address, immediate, Some(width))
                    }
                    Instruction::DataShareRead { addr, .. } => {
                        let address = read(addr)?;
                        verify_ds_address(&facts, address, &[u32::from(immediate)])
                            .map_err(error)?;
                        (address, immediate, None)
                    }
                    _ => unreachable!(),
                };
                let value = Value(operations.len());
                operations.push((
                    offset,
                    Op::DsRead {
                        address,
                        offset: immediate,
                        second: false,
                        width: read_width,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                let value = if let Instruction::DataShareReadD16 { high, .. } =
                    instruction.instruction
                {
                    // Read the previous VDST before retiring it, also when VDST aliases ADDR.
                    let previous = read(dst)?;
                    merge_ds_halfword(&mut operations, &mut facts, offset, previous, value, high)
                } else {
                    value
                };
                registers[slot] = None;
                pending_ds_return = Some((slot, [Some(value), None, None, None]));
                ds_seen = true;
                continue;
            }
            Instruction::DataShareReadWide { dst, addr, .. }
            | Instruction::DataShareRead2Wide { dst, addr, .. } => {
                let (offsets, read_count, duplicate_pair) = match instruction.instruction {
                    Instruction::DataShareReadWide { offset, width, .. } => (
                        [0, 4, 8, 12].map(|component| u32::from(offset) + component),
                        usize::from(width.dwords()),
                        false,
                    ),
                    Instruction::DataShareRead2Wide {
                        offset0,
                        offset1,
                        stride,
                        ..
                    } => {
                        let first = stride.qword_byte_offset(offset0);
                        let second = stride.qword_byte_offset(offset1);
                        let duplicate = offset0 == offset1;
                        (
                            [first, first + 4, second, second + 4],
                            if duplicate { 2 } else { 4 },
                            duplicate,
                        )
                    }
                    _ => unreachable!("only wide LDS reads reach this branch"),
                };
                let slot = usize::from(dst);
                let slots = slot..slot + if duplicate_pair { 4 } else { read_count };
                if dst == 0
                    || pending_ds_return.is_some()
                    || pending_load.as_ref().is_some_and(|writes| {
                        writes.iter().any(|(register, _)| slots.contains(register))
                    })
                {
                    return Err(error(
                        "wide data-share read writes the index register or overlaps an outstanding return",
                    ));
                }
                let address = read(addr)?;
                let offsets = &offsets[..read_count];
                verify_ds_address(&facts, address, offsets).map_err(error)?;
                let mut values = [None; 4];
                for (result, &byte_offset) in values.iter_mut().zip(offsets) {
                    *result = Some(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::DsRead {
                            address,
                            offset: byte_offset as u16,
                            second: false,
                            width: None,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                if duplicate_pair {
                    // One qword snapshot supplies both destination pairs for equal offsets.
                    let [low, high, _, _] = values;
                    values = [low, high, low, high];
                }
                registers[slots].fill(None);
                pending_ds_return = Some((slot, values));
                ds_seen = true;
                continue;
            }
            Instruction::DataShareRead2 {
                dst,
                addr,
                offset0,
                offset1,
                stride,
            }
            | Instruction::DataShareAtomicExchange2 {
                dst,
                addr,
                offset0,
                offset1,
                stride,
                ..
            } => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_ds_return.is_some()
                    || pending_load.as_ref().is_some_and(|writes| {
                        writes
                            .iter()
                            .any(|(register, _)| *register == slot || *register == slot + 1)
                    })
                {
                    return Err(error(
                        "data-share pair writes the index register or overlaps an outstanding return",
                    ));
                }
                let address = read(addr)?;
                let [first_offset, second_offset] =
                    [offset0, offset1].map(|offset| stride.byte_offset(offset));
                verify_ds_address(
                    &facts,
                    address,
                    &[u32::from(first_offset), u32::from(second_offset)],
                )
                .map_err(error)?;
                let first = Value(operations.len());
                let second = match instruction.instruction {
                    Instruction::DataShareAtomicExchange2 { data0, data1, .. } => {
                        if first_offset == second_offset {
                            return Err(error("data-share exchange requires distinct addresses"));
                        }
                        // Both inputs are read before clearing either destination, including when
                        // VDST aliases an input. Both old words become available at the same wait.
                        let [data0, data1] = [read(data0)?, read(data1)?];
                        for (value, immediate) in [(data0, first_offset), (data1, second_offset)] {
                            operations.push((
                                offset,
                                Op::DsAtomic {
                                    kind: DsAtomicKind::Exchange(
                                        DataShareExchangeOp::Exchange,
                                        None,
                                    ),
                                    address,
                                    value,
                                    offset: immediate,
                                    returns: true,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                        }
                        Value(first.0 + 1)
                    }
                    _ => {
                        operations.push((
                            offset,
                            Op::DsRead {
                                address,
                                offset: first_offset,
                                second: false,
                                width: None,
                            },
                        ));
                        facts.push(KnownBits::UNKNOWN);
                        // Equal offsets issue one access (guide §10.4.3).
                        if first_offset == second_offset {
                            first
                        } else {
                            let second = Value(operations.len());
                            operations.push((
                                offset,
                                Op::DsRead {
                                    address,
                                    offset: second_offset,
                                    second: true,
                                    width: None,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                            second
                        }
                    }
                };
                registers[slot] = None;
                registers[slot + 1] = None;
                pending_ds_return = Some((slot, [Some(first), Some(second), None, None]));
                ds_seen = true;
                continue;
            }
            Instruction::Export { .. } | Instruction::Interpolate { .. } => {
                return Err(error(
                    "graphics instruction is unsupported in a compute fixture",
                ));
            }
        };
        let value_bits = match operation {
            Op::Constant(bits) => KnownBits::constant(bits),
            Op::Binary(Binary::Vector(VectorBinary::And), left, right) => {
                facts[left.0].and(facts[right.0])
            }
            Op::Binary(Binary::Vector(VectorBinary::Or), left, right) => {
                facts[left.0].or(facts[right.0])
            }
            Op::Binary(Binary::Vector(VectorBinary::Xor), left, right) => {
                facts[left.0].xor(facts[right.0])
            }
            _ => KnownBits::UNKNOWN,
        };
        // Arms may push operand constants first, so the result is the next slot
        // now rather than `next`.
        let produced = Value(operations.len());
        let constant_affine = |value: Value| {
            facts[value.0].values.and_then(|values| {
                (values[0] == values[1]).then_some(AffineIndex::constant(values[0]))
            })
        };
        let operand_affine = |value: Value| {
            affine
                .get(value.0)
                .copied()
                .flatten()
                .or_else(|| constant_affine(value))
        };
        let produced_affine = match operation {
            Op::LaneIndex => Some(AffineIndex::lane()),
            Op::Constant(bits) => Some(AffineIndex::constant(bits)),
            Op::Binary(Binary::Vector(VectorBinary::Add), left, right) => operand_affine(left)
                .and_then(|left| operand_affine(right).and_then(|right| left.add(right))),
            Op::Binary(Binary::Vector(VectorBinary::ShiftLeft), left, right) => {
                let shift = constant_affine(right).map(|affine| affine.constant as u32);
                operand_affine(left).and_then(|left| shift.and_then(|shift| left.scale(shift)))
            }
            _ => None,
        };
        if let Some(value) = produced_affine {
            set_affine(&mut affine, produced.0, value);
        }
        facts.push(value_bits);
        operations.push((offset, operation));
        if let Some(dest) = dest {
            let slot = usize::from(dest);
            if dest == 0
                || pending_load
                    .as_ref()
                    .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                || pending_ds_contains(pending_ds_return, slot)
            {
                return Err(error(
                    "instruction writes the index register or replaces a pending load",
                ));
            }
            registers[slot] = Some(merge_lanes(
                &mut operations,
                &mut facts,
                offset,
                exec,
                exec_runtime,
                produced,
                registers[slot],
            )?);
        }
    }
    Err(CompileError::Verify {
        offset: code_len,
        reason: "missing program termination",
    })
}

/// Reuse the first equivalent pure vector unary or binary.
///
/// Equivalence is the operation plus its operand values in order. Constant
/// operands match by bit pattern, so two temps folded to the same `const.u32`
/// compare equal. That match only selects reuse: an op that is kept keeps
/// its own constant operands, so a shader with no repeat compiles unchanged.
/// Loads, stores, the constant definitions themselves, lane masks, merges,
/// branches and other mask-dependent or side-effecting ops are never
/// candidates. A reused definition stays at its index as `reuse.u32`.
fn eliminate_common_subexpressions(operations: &mut [(usize, Op)]) {
    let mut expr_alias = vec![None; operations.len()];
    let mut const_bits: HashMap<u32, usize> = HashMap::new();
    let mut seen: Vec<(PureExpr, usize)> = Vec::new();

    for index in 0..operations.len() {
        let current = operations[index].1;
        if let Op::Constant(bits) = current {
            const_bits.entry(bits).or_insert(index);
            continue;
        }
        let canonical = match current {
            Op::Unary(operator, source) => Op::Unary(
                operator,
                equivalent_value(&expr_alias, &const_bits, operations, source),
            ),
            Op::Binary(operator, left, right) => Op::Binary(
                operator,
                equivalent_value(&expr_alias, &const_bits, operations, left),
                equivalent_value(&expr_alias, &const_bits, operations, right),
            ),
            other => other,
        };
        let rewritten = map_uses(current, |value| reused_value(&expr_alias, value));
        if let Some(key) = pure_expr(canonical) {
            if let Some(&(_, first)) = seen.iter().find(|(seen_key, _)| *seen_key == key) {
                expr_alias[index] = Some(first);
                operations[index].1 = Op::Reuse(Value(first));
                continue;
            }
            seen.push((key, index));
        }
        operations[index].1 = rewritten;
    }
}

fn reused_value(expr_alias: &[Option<usize>], value: Value) -> Value {
    match expr_alias.get(value.0).and_then(|slot| *slot) {
        Some(index) => Value(index),
        None => value,
    }
}

/// SSA value to use when matching a pure expression. Follows a reuse edge, then
/// the earliest constant with the same bits.
fn equivalent_value(
    expr_alias: &[Option<usize>],
    const_bits: &HashMap<u32, usize>,
    operations: &[(usize, Op)],
    value: Value,
) -> Value {
    let root = reused_value(expr_alias, value);
    match operations.get(root.0).map(|(_, operation)| *operation) {
        Some(Op::Constant(bits)) => const_bits.get(&bits).copied().map(Value).unwrap_or(root),
        _ => root,
    }
}

fn map_uses(operation: Op, map: impl Fn(Value) -> Value) -> Op {
    match operation {
        Op::Load(_)
        | Op::LaneIndex
        | Op::DsLaneAddress
        | Op::Constant(_)
        | Op::ScalarBranch { .. } => operation,
        Op::BufferLoad { address, component } => Op::BufferLoad {
            address: map(address),
            component,
        },
        Op::BufferStore {
            address,
            value,
            component,
        } => Op::BufferStore {
            address: map(address),
            value: map(value),
            component,
        },
        Op::TypedBufferLoad {
            address,
            component,
            components,
        } => Op::TypedBufferLoad {
            address: map(address),
            component,
            components,
        },
        Op::TypedBufferStore {
            address,
            value,
            component,
            components,
        } => Op::TypedBufferStore {
            address: map(address),
            value: map(value),
            component,
            components,
        },
        Op::BufferAtomicAdd { address, value } => Op::BufferAtomicAdd {
            address: map(address),
            value: map(value),
        },
        Op::BufferAtomicCmpSwap {
            address,
            source,
            compare,
        } => Op::BufferAtomicCmpSwap {
            address: map(address),
            source: map(source),
            compare: map(compare),
        },
        Op::FlatLoad { offset, component } => Op::FlatLoad {
            offset: map(offset),
            component,
        },
        Op::FlatStore {
            offset,
            value,
            component,
        } => Op::FlatStore {
            offset: map(offset),
            value: map(value),
            component,
        },
        Op::ScratchLoad {
            offset,
            component,
            width_bytes,
            kind,
            imm,
        } => Op::ScratchLoad {
            offset: map(offset),
            component,
            width_bytes,
            kind,
            imm,
        },
        Op::ScratchStore {
            offset,
            value,
            component,
            width_bytes,
            kind,
            imm,
        } => Op::ScratchStore {
            offset: map(offset),
            value: map(value),
            component,
            width_bytes,
            kind,
            imm,
        },
        Op::ScalarLoad { word, old } => Op::ScalarLoad {
            word,
            old: map(old),
        },
        Op::Binary(operator, left, right) => Op::Binary(operator, map(left), map(right)),
        Op::Ternary(operator, first, second, third) => {
            Op::Ternary(operator, map(first), map(second), map(third))
        }
        Op::Unary(operator, source) => Op::Unary(operator, map(source)),
        Op::Packed {
            op,
            first,
            second,
            select,
        } => Op::Packed {
            op,
            first: map(first),
            second: map(second),
            select,
        },
        Op::PackedMad {
            op,
            first,
            second,
            third,
            select,
        } => Op::PackedMad {
            op,
            first: map(first),
            second: map(second),
            third: map(third),
            select,
        },
        Op::PackedDot(operator, first, second, third) => {
            Op::PackedDot(operator, map(first), map(second), map(third))
        }
        Op::PackedF16 {
            op,
            first,
            second,
            low_neg,
            high_neg,
            select,
        } => Op::PackedF16 {
            op,
            first: map(first),
            second: map(second),
            low_neg,
            high_neg,
            select,
        },
        Op::PackedF16Fma {
            op,
            first,
            second,
            third,
            low_neg,
            high_neg,
            select,
        } => Op::PackedF16Fma {
            op,
            first: map(first),
            second: map(second),
            third: map(third),
            low_neg,
            high_neg,
            select,
        },
        Op::MergeLanes {
            mask,
            active,
            inactive,
        } => Op::MergeLanes {
            mask,
            active: map(active),
            inactive: map(inactive),
        },
        Op::MergeRuntime {
            mask,
            active,
            inactive,
        } => Op::MergeRuntime {
            mask: map(mask),
            active: map(active),
            inactive: map(inactive),
        },
        Op::Store { value, width } => Op::Store {
            value: map(value),
            width,
        },
        Op::VccArithmetic {
            primitive,
            left,
            right,
            mask,
            flag,
        } => Op::VccArithmetic {
            primitive,
            left: map(left),
            right: map(right),
            mask: map(mask),
            flag,
        },
        Op::CarryMask {
            flag,
            exec,
            exec_runtime,
        } => Op::CarryMask {
            flag: map(flag),
            exec,
            exec_runtime: exec_runtime.map(&map),
        },
        Op::LaneMask {
            op,
            name,
            sdst,
            src0,
            src1,
            high,
            abs,
            neg,
            exec,
            exec_runtime,
        } => Op::LaneMask {
            op,
            name,
            sdst,
            src0: map(src0),
            src1: map(src1),
            high: high.map(|(left, right)| (map(left), map(right))),
            abs,
            neg,
            exec,
            exec_runtime: exec_runtime.map(&map),
        },
        Op::RuntimeBranch { test, mask, target } => Op::RuntimeBranch {
            test,
            mask: map(mask),
            target,
        },
        Op::RuntimeElse { .. } => operation,
        Op::ScalarTest {
            relation,
            signed,
            left,
            right,
        } => Op::ScalarTest {
            relation,
            signed,
            left: map(left),
            right: map(right),
        },
        Op::ScalarTest64Eq {
            not_equal,
            left_lo,
            left_hi,
            right_lo,
            right_hi,
        } => Op::ScalarTest64Eq {
            not_equal,
            left_lo: map(left_lo),
            left_hi: map(left_hi),
            right_lo: map(right_lo),
            right_hi: map(right_hi),
        },
        Op::ScalarBitTest {
            expected,
            low,
            high,
            bit_index,
        } => Op::ScalarBitTest {
            expected,
            low: map(low),
            high: high.map(&map),
            bit_index: map(bit_index),
        },
        Op::JoinRuntime {
            test,
            mask,
            fallthrough,
            taken,
        } => Op::JoinRuntime {
            test,
            mask: map(mask),
            fallthrough: map(fallthrough),
            taken: map(taken),
        },
        Op::Reuse(source) => Op::Reuse(map(source)),
        Op::DsPermute {
            selection,
            data,
            previous,
            exec,
        } => Op::DsPermute {
            selection: match selection {
                DsLaneSelection::Indexed {
                    address,
                    byte_offset,
                    scatter,
                } => DsLaneSelection::Indexed {
                    address: map(address),
                    byte_offset,
                    scatter,
                },
                DsLaneSelection::Swizzle(_) => selection,
            },
            data: map(data),
            previous: previous.map(map),
            exec,
        },
        Op::DsWrite {
            address,
            value,
            offset,
            width,
        } => Op::DsWrite {
            address: map(address),
            value: map(value),
            offset,
            width,
        },
        Op::DsWrite2 {
            address,
            first,
            second,
            offset0,
            offset1,
            stride,
        } => Op::DsWrite2 {
            address: map(address),
            first: map(first),
            second: map(second),
            offset0,
            offset1,
            stride,
        },
        Op::DsRead {
            address,
            offset,
            second,
            width,
        } => Op::DsRead {
            address: map(address),
            offset,
            second,
            width,
        },
        Op::DsAtomic {
            kind,
            address,
            value,
            offset,
            returns,
        } => Op::DsAtomic {
            kind: match kind {
                DsAtomicKind::Exchange(op, second) => DsAtomicKind::Exchange(op, second.map(&map)),
                other => other,
            },
            address: map(address),
            value: map(value),
            offset,
            returns,
        },
        Op::DsBarrier => operation,
        Op::ImageLoad {
            x,
            y,
            mip,
            component,
            explicit_mip,
        } => Op::ImageLoad {
            x: map(x),
            y: map(y),
            mip: map(mip),
            component,
            explicit_mip,
        },
        Op::ImageGetResInfo { mip, component } => Op::ImageGetResInfo {
            mip: map(mip),
            component,
        },
        Op::ImageStoreBarrier => Op::ImageStoreBarrier,
        Op::ImageStore {
            x,
            y,
            mip,
            components,
            dmask,
            explicit_mip,
            exec,
        } => Op::ImageStore {
            x: map(x),
            y: map(y),
            mip: map(mip),
            components: components.map(&map),
            dmask,
            explicit_mip,
            exec,
        },
        Op::Sample {
            u,
            v,
            lod,
            component,
            explicit_lod,
            biased,
            exec,
        } => Op::Sample {
            u: map(u),
            v: map(v),
            lod: map(lod),
            component,
            explicit_lod,
            biased,
            exec,
        },
        Op::SampleD {
            dudx,
            dvdx,
            dudy,
            dvdy,
            u,
            v,
            component,
            exec,
        } => Op::SampleD {
            dudx: map(dudx),
            dvdx: map(dvdx),
            dudy: map(dudy),
            dvdy: map(dvdy),
            u: map(u),
            v: map(v),
            component,
            exec,
        },
        Op::Gather4 {
            u,
            v,
            component,
            gather_index,
            exec,
        } => Op::Gather4 {
            u: map(u),
            v: map(v),
            component,
            gather_index,
            exec,
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PureExpr {
    Unary(VectorUnary, usize),
    Binary(Binary, usize, usize),
}

fn pure_expr(operation: Op) -> Option<PureExpr> {
    match operation {
        Op::Unary(operator, source) => Some(PureExpr::Unary(operator, source.0)),
        Op::Binary(operator, left, right) => Some(PureExpr::Binary(operator, left.0, right.0)),
        _ => None,
    }
}

/// Replace pure constant expressions with `Op::Constant` in place.
///
/// Operands stay addressable by their original `Value` indices so later uses
/// need no rewrite. Side-effecting and mask-dependent ops are left unchanged.
fn fold_constant_ops(operations: &mut [(usize, Op)]) {
    for index in 0..operations.len() {
        let folded = match operations[index].1 {
            Op::Unary(operator, source) => {
                const_value(operations, source).and_then(|bits| eval_unary(operator, bits))
            }
            Op::Binary(operator, left, right) => {
                match (
                    const_value(operations, left),
                    const_value(operations, right),
                ) {
                    (Some(left), Some(right)) => eval_binary(operator, left, right),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(bits) = folded {
            operations[index].1 = Op::Constant(bits);
        }
    }
}

fn const_value(operations: &[(usize, Op)], value: Value) -> Option<u32> {
    match operations.get(value.0).map(|(_, operation)| *operation)? {
        Op::Constant(bits) => Some(bits),
        _ => None,
    }
}

/// MSL for a binary32 rounding form, on the register bits only: no Metal
/// float operation runs, so fast math, subnormal flushing and NaN
/// canonicalization cannot change the result. A magnitude of at least 2^23
/// (including infinities and NaNs) is already integral and passes through;
/// below 1.0 the result is a signed zero or one; otherwise the `m` fraction
/// bits are cleared and, when rounding away from zero, one unit is added to the
/// magnitude (a carry into the exponent is the next binade).
fn float_rounding_expression(op: VectorUnary, src: &str) -> String {
    let magnitude = format!("({src} & 0x7fffffffu)");
    let sign = format!("({src} & 0x80000000u)");
    let fraction = format!("(0x007fffffu >> (((({src} >> 23u) & 0xffu) - 127u) & 31u))");
    let below_one = match op {
        VectorUnary::TruncateF32 => sign.clone(),
        VectorUnary::FloorF32 => format!("({src} > 0x80000000u ? 0xbf800000u : {sign})"),
        VectorUnary::CeilingF32 => {
            format!("(({src} != 0u && {src} < 0x80000000u) ? 0x3f800000u : {sign})")
        }
        VectorUnary::RoundNearestEvenF32 => {
            format!("({magnitude} > 0x3f000000u ? ({sign} | 0x3f800000u) : {sign})")
        }
        VectorUnary::ConvertRpiF32ToI32 => format!(
            "(({magnitude} > 0x3f000000u || ({magnitude} == 0x3f000000u && {sign} == 0u)) ? ({sign} | 0x3f800000u) : {sign})"
        ),
        _ => unreachable!("not a binary32 rounding form"),
    };
    let whole = format!("({src} & ~{fraction})");
    if op == VectorUnary::TruncateF32 {
        return format!(
            "{magnitude} >= 0x4b000000u ? {src} : {magnitude} < 0x3f800000u ? {below_one} : {whole}"
        );
    }
    let frac = format!("({src} & {fraction})");
    let unit = format!("({fraction} + 1u)");
    let away = match op {
        VectorUnary::FloorF32 => format!("({frac} != 0u && {sign} != 0u)"),
        VectorUnary::CeilingF32 => format!("({frac} != 0u && {sign} == 0u)"),
        VectorUnary::RoundNearestEvenF32 => format!(
            "({frac} > ({unit} >> 1u) || ({frac} == ({unit} >> 1u) && ({src} & {unit}) != 0u))"
        ),
        VectorUnary::ConvertRpiF32ToI32 => {
            format!("({frac} > ({unit} >> 1u) || ({frac} == ({unit} >> 1u) && {sign} == 0u))")
        }
        _ => unreachable!("not a binary32 rounding form"),
    };
    format!(
        "{magnitude} >= 0x4b000000u ? {src} : {magnitude} < 0x3f800000u ? {below_one} : ({whole} + ({away} ? {unit} : 0u))"
    )
}

/// MSL for an integer to binary32 conversion, on the register bits only, as
/// for the rounding forms: no Metal float conversion runs, so its rounding
/// mode and fast math cannot change a result. For a nonzero magnitude `m`
/// with its highest set bit `e`, below 2^24 the value is exact: the exponent
/// field `e + 126` plus `m` shifted so bit `e` lands on bit 23 (the implicit
/// one carries the exponent to `e + 127`). From 2^24 the `s = e - 23` low bits
/// are dropped and the kept part rounds to nearest, ties to even
/// (MODE.FP_ROUND[1:0] = 0, the pinned mode); a carry out of 24 bits moves
/// into the next binade. A signed source converts its magnitude (`0 - S0`
/// for a negative S0, which is also right for INT_MIN) and keeps the sign.
fn int_to_f32_expression(op: VectorUnary, src: &str) -> String {
    let (sign, magnitude) = match op {
        VectorUnary::ConvertI32ToF32 => (
            Some(format!("({src} & 0x80000000u)")),
            format!("(({src} & 0x80000000u) != 0u ? 0u - {src} : {src})"),
        ),
        VectorUnary::ConvertU32ToF32 => (None, src.to_owned()),
        VectorUnary::ConvertUbyte0ToF32 => (None, format!("({src} & 0xffu)")),
        VectorUnary::ConvertUbyte1ToF32 => (None, format!("(({src} >> 8u) & 0xffu)")),
        VectorUnary::ConvertUbyte2ToF32 => (None, format!("(({src} >> 16u) & 0xffu)")),
        VectorUnary::ConvertUbyte3ToF32 => (None, format!("({src} >> 24u)")),
        _ => unreachable!("not an integer to binary32 conversion"),
    };
    let m = magnitude;
    let e = format!("(31u - clz({m}))");
    let exponent = format!("(({e} + 126u) << 23u)");
    let exact = format!("({exponent} + ({m} << ((23u - {e}) & 31u)))");
    let converted = if matches!(
        op,
        VectorUnary::ConvertI32ToF32 | VectorUnary::ConvertU32ToF32
    ) {
        let s = format!("(({e} - 23u) & 31u)");
        let kept = format!("({m} >> {s})");
        let dropped = format!("({m} & ((1u << {s}) - 1u))");
        let half = format!("(1u << (({s} - 1u) & 31u))");
        let rounded = format!(
            "({exponent} + {kept} + (({dropped} > {half} || ({dropped} == {half} && ({kept} & 1u) != 0u)) ? 1u : 0u))"
        );
        format!("({m} == 0u ? 0u : {m} < 0x01000000u ? {exact} : {rounded})")
    } else {
        // A byte is below 2^8, so every result is exact.
        format!("({m} == 0u ? 0u : {exact})")
    };
    match sign {
        Some(sign) => format!("{sign} | {converted}"),
        None => converted,
    }
}

fn eval_unary(operator: VectorUnary, source: u32) -> Option<u32> {
    Some(match operator {
        // Not folded: constant sources still run the MSL above, so the
        // translator has one implementation of these forms.
        VectorUnary::TruncateF32
        | VectorUnary::CeilingF32
        | VectorUnary::RoundNearestEvenF32
        | VectorUnary::FloorF32
        | VectorUnary::ConvertI32ToF32
        | VectorUnary::ConvertU32ToF32
        | VectorUnary::ConvertUbyte0ToF32
        | VectorUnary::ConvertUbyte1ToF32
        | VectorUnary::ConvertUbyte2ToF32
        | VectorUnary::ConvertUbyte3ToF32
        | VectorUnary::ConvertF16ToF32
        | VectorUnary::ConvertF32ToF16
        | VectorUnary::ConvertU16ToF16
        | VectorUnary::ConvertI16ToF16
        | VectorUnary::ConvertF16ToU16
        | VectorUnary::ConvertF16ToI16
        | VectorUnary::ConvertF32ToU32
        | VectorUnary::ConvertF32ToI32
        | VectorUnary::ConvertRpiF32ToI32
        | VectorUnary::ConvertFlrF32ToI32
        | VectorUnary::ConvertI4ToF32
        | VectorUnary::TruncateF16
        | VectorUnary::FloorF16
        | VectorUnary::CeilingF16
        | VectorUnary::RoundNearestEvenF16
        | VectorUnary::SatPackU8I16
        | VectorUnary::FractF16
        | VectorUnary::FrexpMantF16
        | VectorUnary::FrexpExpI16F16
        | VectorUnary::FractF32
        | VectorUnary::FrexpMantF32
        | VectorUnary::FrexpExpI32F32 => return None,
        VectorUnary::Not => !source,
        VectorUnary::ReverseBits => source.reverse_bits(),
        VectorUnary::FindHighUnsigned => {
            if source == 0 {
                0xffff_ffff
            } else {
                source.leading_zeros()
            }
        }
        VectorUnary::FindLow => {
            if source == 0 {
                0xffff_ffff
            } else {
                source.trailing_zeros()
            }
        }
        VectorUnary::FindHighSigned => {
            if source == 0 || source == 0xffff_ffff {
                0xffff_ffff
            } else {
                (source ^ (0u32.wrapping_sub(source >> 31))).leading_zeros()
            }
        }
    })
}

fn eval_binary(operator: Binary, left: u32, right: u32) -> Option<u32> {
    match operator {
        // Binary32 results are not folded on the CPU: the MSL is the only
        // translator path for them.
        Binary::Vector(operation) if operation.is_float() || operation.is_f16() => None,
        Binary::Vector(operation) => Some(eval_vector_binary(operation, left, right)),
    }
}

fn eval_vector_binary(operation: VectorBinary, left: u32, right: u32) -> u32 {
    let i24 = |value: u32| ((value as i32) << 8) >> 8;
    let u24 = |value: u32| value & 0x00ff_ffff;
    match operation {
        VectorBinary::AddF16
        | VectorBinary::SubF16
        | VectorBinary::MulF16
        | VectorBinary::MinF16
        | VectorBinary::MaxF16
        | VectorBinary::FmacF16
        | VectorBinary::CvtPkrtzF16F32
        | VectorBinary::PackB32F16
        | VectorBinary::LdexpF16 => {
            unreachable!("binary16 operations are not constant-folded")
        }
        VectorBinary::Add => left.wrapping_add(right),
        VectorBinary::Sub => left.wrapping_sub(right),
        VectorBinary::Xnor => !(left ^ right),
        VectorBinary::MinSigned => (left as i32).min(right as i32) as u32,
        VectorBinary::MinUnsigned => left.min(right),
        VectorBinary::MaxSigned => (left as i32).max(right as i32) as u32,
        VectorBinary::MaxUnsigned => left.max(right),
        VectorBinary::Mul24Signed => (i24(left) as u32).wrapping_mul(i24(right) as u32),
        VectorBinary::Mul24Unsigned => u24(left).wrapping_mul(u24(right)),
        VectorBinary::MulHi24Signed => {
            ((i64::from(i24(left)) * i64::from(i24(right))) >> 32) as u32
        }
        VectorBinary::MulHi24Unsigned => {
            ((u64::from(u24(left)) * u64::from(u24(right))) >> 32) as u32
        }
        VectorBinary::MulUnsigned => left.wrapping_mul(right),
        VectorBinary::MulHiUnsigned => ((u64::from(left) * u64::from(right)) >> 32) as u32,
        VectorBinary::MulHiSigned => {
            ((i64::from(left as i32) * i64::from(right as i32)) >> 32) as u32
        }
        VectorBinary::And => left & right,
        VectorBinary::Or => left | right,
        VectorBinary::Xor => left ^ right,
        VectorBinary::ShiftLeft => left << (right & 31),
        VectorBinary::ShiftRight => left >> (right & 31),
        VectorBinary::ArithmeticShiftRight => ((left as i32) >> (right & 31)) as u32,
        VectorBinary::AddF32
        | VectorBinary::SubF32
        | VectorBinary::MulF32
        | VectorBinary::MulLegacyF32
        | VectorBinary::MinF32
        | VectorBinary::MaxF32 => unreachable!("binary32 operations are not folded"),
    }
}

/// Whether `slot` is a destination of the one outstanding returning DS instruction.
fn pending_ds_contains(pending: PendingDsReturn, slot: usize) -> bool {
    pending.is_some_and(|(first, values)| {
        slot.checked_sub(first)
            .and_then(|component| values.get(component))
            .is_some_and(Option::is_some)
    })
}

/// The ADDTID byte base must leave room for every Wave32 lane's complete dword.
fn ds_addtid_offset(m0: ScalarValue, immediate: u16) -> Result<u16, &'static str> {
    let ScalarValue::Known(m0) = m0 else {
        return Err("LDS ADDTID requires a statically known M0");
    };
    let m0_base = m0 & 0xffff;
    if !m0_base.is_multiple_of(4) {
        return Err("LDS ADDTID requires dword-aligned M0");
    }
    let base = m0_base + u32::from(immediate);
    if !base.is_multiple_of(4) {
        return Err("LDS ADDTID address is not dword-aligned");
    }
    if base + 32 * 4 > 1024 {
        return Err("LDS ADDTID exceeds the 1024-byte Wave32 allocation");
    }
    Ok(base as u16)
}

fn ds_addtid_lane_address(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
) -> Value {
    // Internal lane arithmetic does not expose v0 or select indexed output.
    let address = Value(operations.len());
    operations.push((offset, Op::DsLaneAddress));
    facts.push(KnownBits {
        zero: !124,
        ..KnownBits::UNKNOWN
    });
    address
}

/// Conservative static proof of the bounded LDS contract. `facts.zero` bits
/// are certainly zero; setting every other bit gives a safe maximum. Every
/// effective byte offset must keep the dword aligned and inside 1024 bytes.
fn verify_ds_address(
    facts: &[KnownBits],
    address: Value,
    offsets: &[u32],
) -> Result<(), &'static str> {
    let bits = facts[address.0];
    let maximum = u64::from(!bits.zero);
    if (bits.zero | bits.one) & 3 != 3
        || offsets
            .iter()
            .any(|offset| ((bits.one & 3) + (offset & 3)) & 3 != 0)
    {
        return Err("data-share address is not provably dword-aligned");
    }
    if offsets
        .iter()
        .any(|offset| maximum + u64::from(*offset) + 3 >= 1024)
    {
        return Err("data-share address is not provably inside the 1024-byte LDS allocation");
    }
    Ok(())
}

fn verify_ds_subword_address(bits: KnownBits, offset: u16, bytes: u64) -> Result<(), &'static str> {
    if bytes == 2 {
        let aligned = if offset & 1 == 0 {
            bits.zero & 1 != 0
        } else {
            bits.one & 1 != 0
        };
        if !aligned {
            return Err("data-share halfword address is not provably aligned");
        }
    }
    if u64::from(!bits.zero) + u64::from(offset) + bytes > 1024 {
        return Err("data-share address is not provably inside the 1024-byte LDS allocation");
    }
    Ok(())
}

fn verify_ds_narrow_address(
    bits: KnownBits,
    offset: u16,
    width: DataShareReadWidth,
) -> Result<(), &'static str> {
    let bytes = match width {
        DataShareReadWidth::U8 | DataShareReadWidth::I8 => 1u64,
        DataShareReadWidth::U16 | DataShareReadWidth::I16 => 2u64,
    };
    verify_ds_subword_address(bits, offset, bytes)
}

fn emit_ds_narrow_load(
    dest: Value,
    address: Value,
    offset: u16,
    width: DataShareReadWidth,
) -> String {
    let effective = if offset == 0 {
        format!("({address})")
    } else {
        format!("({address} + {offset}u)")
    };
    let index = ds_index_expression(&effective);
    let (mask, sign) = match width {
        DataShareReadWidth::U8 => (0xff, None),
        DataShareReadWidth::I8 => (0xff, Some(0x80)),
        DataShareReadWidth::U16 => (0xffff, None),
        DataShareReadWidth::I16 => (0xffff, Some(0x8000)),
    };
    let mut statement = format!(
        "uint {dest} = (atomic_load_explicit(&xenora_lds[{index}], memory_order_relaxed) >> (({effective} & 3u) * 8u)) & {mask:#x}u;"
    );
    if let Some(sign) = sign {
        write!(statement, " {dest} = ({dest} ^ {sign:#x}u) - {sign:#x}u;").unwrap();
    }
    statement
}

fn emit_ds_bitwise(op: DataShareBitwiseOp, index: &str, value: &str, dest: Option<&str>) -> String {
    let intrinsic = match op {
        DataShareBitwiseOp::And => "atomic_fetch_and_explicit",
        DataShareBitwiseOp::Or => "atomic_fetch_or_explicit",
        DataShareBitwiseOp::Xor => "atomic_fetch_xor_explicit",
    };
    let call = format!("{intrinsic}(&xenora_lds[{index}], {value}, memory_order_relaxed)");
    match dest {
        Some(dest) => format!("uint {dest} = {call};"),
        None => format!("{call};"),
    }
}

fn emit_ds_minmax(op: DataShareMinMaxOp, index: &str, value: &str, dest: Option<&str>) -> String {
    use DataShareMinMaxOp::{MaxI32, MaxU32, MinI32, MinU32};
    let comparison = match op {
        MinI32 => "<",
        MaxI32 => ">",
        MinU32 | MaxU32 => {
            let intrinsic = if op == MinU32 {
                "atomic_fetch_min_explicit"
            } else {
                "atomic_fetch_max_explicit"
            };
            let call = format!("{intrinsic}(&xenora_lds[{index}], {value}, memory_order_relaxed);");
            return match dest {
                Some(dest) => format!("uint {dest} = {call}"),
                None => call,
            };
        }
    };

    // Keep the storage atomic_uint when an LDS program mixes signed atomics
    // with unsigned word, byte or halfword accesses.
    let mut msl = String::new();
    if let Some(dest) = dest {
        writeln!(msl, "uint {dest};").unwrap();
    }
    write!(
        msl,
        "{{ threadgroup atomic_uint *target = &xenora_lds[{index}];\n\
         \x20   uint operand = {value};\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   while (as_type<int>(operand) {comparison} as_type<int>(expected)) {{\n\
         \x20       if (atomic_compare_exchange_weak_explicit(target, &expected, operand, memory_order_relaxed, memory_order_relaxed)) {{ break; }}\n\
         \x20   }}\n"
    ).unwrap();
    if let Some(dest) = dest {
        writeln!(msl, "    {dest} = expected;").unwrap();
    }
    msl.push('}');
    msl
}

fn emit_ds_arith(
    op: DataShareArithmeticOp,
    index: &str,
    value: &str,
    dest: Option<&str>,
) -> String {
    let desired = match op {
        DataShareArithmeticOp::Sub => {
            let fetch = format!(
                "atomic_fetch_sub_explicit(&xenora_lds[{index}], {value}, memory_order_relaxed);"
            );
            return match dest {
                Some(dest) => format!("uint {dest} = {fetch}"),
                None => fetch,
            };
        }
        DataShareArithmeticOp::Rsub => "operand - expected",
        DataShareArithmeticOp::Inc => "expected >= operand ? 0u : expected + 1u",
        DataShareArithmeticOp::Dec => {
            "(expected == 0u || expected > operand) ? operand : expected - 1u"
        }
    };
    emit_ds_cas(index, value, desired, dest)
}

fn emit_ds_cas(index: &str, value: &str, desired: &str, dest: Option<&str>) -> String {
    let mut msl = String::new();
    if let Some(dest) = dest {
        writeln!(msl, "uint {dest};").unwrap();
    }
    write!(
        msl,
        "{{ threadgroup atomic_uint *target = &xenora_lds[{index}];\n\
         \x20   uint operand = {value};\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   for (;;) {{\n\
         \x20       uint desired = {desired};\n\
         \x20       if (atomic_compare_exchange_weak_explicit(target, &expected, desired, memory_order_relaxed, memory_order_relaxed)) {{ break; }}\n\
         \x20   }}\n"
    ).unwrap();
    if let Some(dest) = dest {
        writeln!(msl, "    {dest} = expected;").unwrap();
    }
    msl.push('}');
    msl
}

fn emit_ds_exchange(
    op: DataShareExchangeOp,
    index: &str,
    data0: &str,
    data1: Option<&str>,
    dest: Option<&str>,
) -> String {
    let float_condition;
    let (condition, desired) = match op {
        DataShareExchangeOp::MaskedOr => ("true", "(expected & ~first) | second"),
        DataShareExchangeOp::CompareStore => ("expected == first", "second"),
        DataShareExchangeOp::CompareStoreF32 => {
            float_condition = float_compare_expression(CompareRelation::Equal, "expected", "first");
            (float_condition.as_str(), "second")
        }
        DataShareExchangeOp::Exchange => {
            let fetch = format!(
                "atomic_exchange_explicit(&xenora_lds[{index}], {data0}, memory_order_relaxed);"
            );
            return match dest {
                Some(dest) => format!("uint {dest} = {fetch}"),
                None => fetch,
            };
        }
    };
    let data1 = data1.expect("MSKOR and CMPST have two data sources");
    let mut msl = String::new();
    if let Some(dest) = dest {
        writeln!(msl, "uint {dest};").unwrap();
    }
    write!(
        msl,
        "{{ threadgroup atomic_uint *target = &xenora_lds[{index}];\n\
         \x20   uint first = {data0};\n\
         \x20   uint second = {data1};\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   while ({condition}) {{\n\
         \x20       uint desired = {desired};\n\
         \x20       if (atomic_compare_exchange_weak_explicit(target, &expected, desired, memory_order_relaxed, memory_order_relaxed)) {{ break; }}\n\
         \x20   }}\n"
    ).unwrap();
    if let Some(dest) = dest {
        writeln!(msl, "    {dest} = expected;").unwrap();
    }
    msl.push('}');
    msl
}

fn emit_ds_narrow_store(
    address: Value,
    value: Value,
    offset: u16,
    width: DataShareWriteWidth,
) -> String {
    let effective = format!("({address} + {offset}u)");
    let index = ds_index_expression("effective");
    let low_mask = match width {
        DataShareWriteWidth::Byte => "0xffu",
        DataShareWriteWidth::Halfword => "0xffffu",
    };

    format!(
        "{{\n\
         \x20   uint effective = uint({effective});\n\
         \x20   uint shift = ((effective & 3u) * 8u);\n\
         \x20   uint mask = {low_mask} << shift;\n\
         \x20   uint data = (uint({value}) & {low_mask}) << shift;\n\
         \x20   threadgroup atomic_uint* target = &xenora_lds[{index}];\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   uint desired = (expected & ~mask) | data;\n\
         \x20   while (!atomic_compare_exchange_weak_explicit(target, &expected, desired, memory_order_relaxed, memory_order_relaxed)) {{\n\
         \x20       desired = (expected & ~mask) | data;\n\
         \x20   }}\n\
         }}\n"
    )
}

/// A wave-uniform constant operand at `offset`.
fn constant(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    bits: u32,
) -> Value {
    let value = Value(operations.len());
    operations.push((offset, Op::Constant(bits)));
    facts.push(KnownBits::constant(bits));
    value
}

/// Assemble the returning word while the prior destination is still live.
fn merge_ds_halfword(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    previous: Value,
    loaded: Value,
    high: bool,
) -> Value {
    let (preserve_bits, operation, operand) = if high {
        (0x0000_ffff, VectorBinary::ShiftLeft, 16)
    } else {
        (0xffff_0000, VectorBinary::And, 0x0000_ffff)
    };
    let preserve = constant(operations, facts, offset, preserve_bits);
    let preserved = Value(operations.len());
    operations.push((
        offset,
        Op::Binary(Binary::Vector(VectorBinary::And), previous, preserve),
    ));
    facts.push(facts[previous.0].and(facts[preserve.0]));

    let operand = constant(operations, facts, offset, operand);
    let updated = Value(operations.len());
    operations.push((
        offset,
        Op::Binary(Binary::Vector(operation), loaded, operand),
    ));
    facts.push(KnownBits {
        zero: preserve_bits,
        ..KnownBits::UNKNOWN
    });

    let merged = Value(operations.len());
    operations.push((
        offset,
        Op::Binary(Binary::Vector(VectorBinary::Or), preserved, updated),
    ));
    facts.push(facts[preserved.0].or(facts[updated.0]));
    merged
}

/// Applies the VOP3 ABS then NEG input modifier to one binary32 source. The
/// bit operations are exact for every encoding, including NaN payloads.
fn float_source_modifier(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    source: Value,
    abs: bool,
    neg: bool,
) -> Value {
    let mut value = source;
    if abs {
        let mask = constant(operations, facts, offset, 0x7fff_ffff);
        let next = Value(operations.len());
        operations.push((
            offset,
            Op::Binary(Binary::Vector(VectorBinary::And), value, mask),
        ));
        facts.push(KnownBits::UNKNOWN);
        value = next;
    }
    if neg {
        let sign = constant(operations, facts, offset, 0x8000_0000);
        let next = Value(operations.len());
        operations.push((
            offset,
            Op::Binary(Binary::Vector(VectorBinary::Xor), value, sign),
        ));
        facts.push(KnownBits::UNKNOWN);
        value = next;
    }
    value
}

// Keeping a value for inactive lanes requires a previously initialized destination.
fn merge_lanes(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    mask: u32,
    runtime: Option<Value>,
    active: Value,
    inactive: Option<Value>,
) -> Result<Value, CompileError> {
    if runtime.is_none() && mask == u32::MAX {
        return Ok(active);
    }
    let inactive = inactive.ok_or(CompileError::Verify {
        offset,
        reason: "partial EXEC requires an initialized vector destination",
    })?;
    let next = Value(operations.len());
    if let Some(mask) = runtime {
        operations.push((
            offset,
            Op::MergeRuntime {
                mask,
                active,
                inactive,
            },
        ));
        facts.push(KnownBits {
            zero: facts[active.0].zero & facts[inactive.0].zero,
            one: facts[active.0].one & facts[inactive.0].one,
            values: None,
        });
        return Ok(next);
    }
    operations.push((
        offset,
        Op::MergeLanes {
            mask,
            active,
            inactive,
        },
    ));
    facts.push(KnownBits {
        zero: facts[active.0].zero & facts[inactive.0].zero,
        one: facts[active.0].one & facts[inactive.0].one,
        values: None,
    });
    Ok(next)
}
