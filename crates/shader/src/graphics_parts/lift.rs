/// V77-D forward-diamond support: the scalar/auxiliary lifter state at
/// the moment a divergent frame opens. Captured in a stack parallel to
/// `exec_frames` (kept local to `lift` so `ExecFrame` in varying.rs is
/// untouched) and restored when an unconditional branch turns the frame
/// into the alternate arm of a forward diamond; the then-arm state is
/// retained alongside it and merged per-register at the join.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ScalarArmState {
    values: [Option<(u8, u32)>; 256],
    immediate: [Option<u32>; 256],
    computed: [Option<Value>; 256],
    from_buffer: [bool; 256],
    unknown: [bool; 256],
    pending: [bool; 256],
    desc_consumed: [bool; 256],
    live_slot: [Option<u8>; 256],
    live_texture: [Option<u8>; 256],
    saved_exec: [bool; 53],
    mask_pair_predicate: [Option<Value>; 53],
    scc_value: Option<Value>,
    lane_vcc: Option<Value>,
    last_cmp_sdst: Option<u8>,
    exec_expanded: bool,
    uniform_vgpr: [bool; 256],
    vgpr_last_write: [usize; 256],
}

/// Pre-branch and then-arm scalar states for one forward diamond,
/// merged into the alternate arm's end state at the join.
struct DiamondArm {
    pre: ScalarArmState,
    then: ScalarArmState,
}

/// Scalar-pipe writers execute regardless of EXEC; when their written
/// span avoids the EXEC pair (s126/s127) they cannot disturb the compare
/// result a pending `exec_predicate` still has to consume (measured
/// shape: `v_cmpx_*_e32; s_mov_b32 s2, imm; s_cbranch_exec*`).
fn scalar_write_preserves_exec(instruction: Instruction) -> bool {
    let span = match instruction {
        Instruction::ScalarUnary { dst, .. }
        | Instruction::ScalarAlu { dst, .. }
        | Instruction::ScalarImmediate { dst, .. }
        | Instruction::NativeReadLane { dst, .. }
        | Instruction::NativeReadFirstLane { dst, .. } => Some((dst, 1u8)),
        Instruction::ScalarPointerLoad { dst, dwords, .. }
        | Instruction::NativeScalarPointerLoadReg { dst, dwords, .. }
        | Instruction::ScalarBufferLoad { dst, dwords, .. } => Some((dst, dwords)),
        _ => None,
    };
    match span {
        Some((dst, span)) => {
            !(usize::from(dst) < 128 && usize::from(dst) + usize::from(span) > 126)
        }
        None => false,
    }
}

fn lift(
    stage: Stage,
    decoded: &[DecodedInstruction],
    length: usize,
    abi: &GraphicsAbi,
    synthetic: bool,
) -> Result<StageIr, CompileError> {
    let mut ir = StageIr::default();
    let mut registers = [None; 256];
    if stage == Stage::Vertex {
        if synthetic {
            let (positions, remaining) = registers.split_at_mut(4);
            for (slots, input) in [
                (positions, Float4Input::Position),
                (&mut remaining[..4], Float4Input::Color),
            ] {
                for (component, register) in slots.iter_mut().enumerate() {
                    *register = Some(ir.push(None, Op::VertexInput(input, component as u8)));
                }
            }
        } else {
            for attribute in &abi.vertex_attributes {
                for component in 0..attribute.format.components() {
                    let register = usize::from(attribute.vgpr) + usize::from(component);
                    if register >= registers.len() {
                        return Err(CompileError::GraphicsAbi {
                            reason: "vertex attribute writes past v255",
                        });
                    }
                    if registers[register].is_some() {
                        return Err(CompileError::GraphicsAbi {
                            reason: "vertex attribute VGPR ranges overlap",
                        });
                    }
                    registers[register] = Some(
                        ir.push(
                            None,
                            Op::VertexAttribute {
                                buffer: attribute.buffer,
                                stride: abi
                                    .vertex_buffers
                                    .iter()
                                    .find(|buffer| buffer.slot == attribute.buffer)
                                    .expect("validated vertex buffer")
                                    .stride,
                                offset: attribute.offset,
                                format: attribute.format,
                                component,
                                step_rate: abi
                                    .vertex_buffers
                                    .iter()
                                    .find(|buffer| buffer.slot == attribute.buffer)
                                    .expect("validated vertex buffer")
                                    .step_rate,
                            },
                        ),
                    );
                }
            }
        }
    }

    let mut scalar_values: [Option<(u8, u32)>; 256] = [None; 256];
    let mut scalar_from_buffer = [false; 256];
    let mut scalar_immediate: [Option<u32>; 256] = [None; 256];
    // Computed uniform SSA definitions coexist with the old constant and
    // fixed-word sources. Exactly one representation may be live per SGPR.
    let mut scalar_computed: [Option<Value>; 256] = [None; 256];
    for constant in &abi.scalar_constants {
        scalar_values[usize::from(constant.sgpr)] = Some((constant.slot, constant.word));
    }
    let mut scalar_pending = [false; 256];
    // PHOENIX_V70_UNKNOWN_SCALAR: entry user-data SGPRs the ABI does not
    // bind as constants (compact-root words, system registers) read as
    // unknown-but-present values. MOV/ALU chains over them stay unknown
    // and may only die unused; any data consumption still errors through
    // the existing unbound checks. Pending loads remain hard errors.
    let mut scalar_unknown = [false; 256];
    // PHOENIX_V70_DESC_LIFETIME: per-SGPR descriptor consumption. A timed
    // transfer (or raw load) materializes a quad (consumed=false); each
    // typed consumer marks its span consumed. EXEC saves may reuse a quad
    // only after its last consumer, never while it is pending or live.
    let mut desc_consumed = [false; 256];
    // PHOENIX_V70_DESC_LIFETIME: Metal slot of the descriptor quad most
    // recently materialized by a timed tag at each SGPR (see
    // GraphicsAbi::descriptor_origin_slots).
    let mut live_slot: [Option<u8>; 256] = [None; 256];
    // PHOENIX_V70_DESC_LIFETIME: texture slot most recently materialized
    // at each resource SGPR (8-word tags), for sequential SRV reuse.
    let mut live_texture: [Option<u8>; 256] = [None; 256];
    let mut saved_exec = [false; 53];
    // V77-D: per-lane predicate value carried by a saved mask pair
    // (exec copy = 1.0; andn2 exec,~cmp save = 1-cmp), consumed when
    // the pair is moved into VCC for a branch.
    let mut mask_pair_predicate: [Option<Value>; 53] = [None; 53];
    let mut exec_expanded = false;

    // PHOENIX_V70_INTERPOLATION: first-phase results are in flight.
    // Cell storage lets the per-iteration read closure observe them without
    // borrow conflicts with the phase arms that update them.
    // V77D_DEAD_INTERP_SCRATCH: the third field marks a first phase proven
    // dead at its definition (see the First arm): its destination is
    // overwritten unconditionally, in straight-line full-EXEC code with
    // no intervening branch or loop header, before any read of it and
    // before any second phase. Such a scratch result is dropped at the
    // overwrite instead of refusing the program, and it never reaches a
    // second phase, so it emits no interpolation. Every pending phase
    // not so proven keeps the historical refusals (overwrite, read,
    // unpaired second phase, end of program).
    let pending_interp: [std::cell::Cell<Option<(u8, u8, bool)>>; 256] =
        std::array::from_fn(|_| std::cell::Cell::new(None));
    // PHOENIX_V70_PIXEL_VGPR_LIVENESS: byte offset of the last read of each
    // reserved pixel input VGPR. Per AMD's public RDNA ISA
    // (SPI_PS_INPUT_ENA/ADDR): VGPR0/1 = PERSP_SAMPLE I/J, VGPR2/3 =
    // PERSP_CENTER I/J. usize::MAX when a read shape is unrecognized, so
    // the input stays live for the whole program.
    let mut pixel_last_read = [0usize; 4];
    // PHOENIX_V70_BARYCENTRIC: VGPR0-3 read before any write (the hardware
    // barycentric inputs). Seeded below only when actually read.
    let mut bary_read = [false; 4];
    if stage == Stage::Pixel {
        // Flow-sensitive: only reads before the first write consume the
        // original barycentric input; later reads see the new definition.
        let mut written = [false; 4];
        for node in decoded {
            let (reads, complete) = phoenix_v70_vgpr_reads(node.instruction);
            if !complete {
                pixel_last_read = [usize::MAX; 4];
                bary_read = [true; 4];
                break;
            }
            // Interpolation coordinates always consume the hardware
            // barycentric input: the lifter maps the pair to rasterizer
            // interpolation and ignores the source register, so a prior
            // write must not make such a read invisible here.
            let hardware_read = matches!(node.instruction, Instruction::Interpolate { .. });
            // V77-D: interpolation coordinate sources do not consume the
            // VGPR value (the rasterizer supplies I/J directly), so they
            // neither seed nor reserve the register. Only genuine data
            // reads before the first write count. This admits guest code
            // that writes v0/v1 between interpolation phases.
            for &r in &reads {
                if r < 4 && !hardware_read && !written[usize::from(r)] {
                    pixel_last_read[usize::from(r)] =
                        pixel_last_read[usize::from(r)].max(node.offset);
                    bary_read[usize::from(r)] = true;
                }
            }
            if let Some((dst, span)) = phoenix_v70_vgpr_write_span(node.instruction) {
                for r in u16::from(dst)..u16::from(dst).saturating_add(span).min(4) {
                    written[usize::from(r)] = true;
                }
            }
        }
    }
    // PHOENIX_V70_BARYCENTRIC: seed only inputs the program actually
    // reads before writing, so unaffected shaders keep identical IR.
    // Writes still obey pixel_reserved liveness computed above.
    if stage == Stage::Pixel {
        if bary_read[0] {
            registers[0] = Some(ir.push(None, Op::Barycentric(0)));
        }
        if bary_read[1] {
            registers[1] = Some(ir.push(None, Op::Barycentric(1)));
        }
        // V77-D: VGPR2/3 are PERSP_CENTER I/J (AMD RDNA ISA,
        // SPI_PS_INPUT_ADDR with PERSP_CENTER at VGPR2/3). Guest pixel
        // shaders read them directly without any defining instruction
        // (maintainer PE log: v_cvt/v_mul on v2/v3 with last_write=0).
        // Seeded with the same barycentric op: at one sample per pixel
        // center and sample positions coincide; at multiple samples the
        // Metal barycentric_coord remains the sample position, so center
        // reads are approximated by sample values there (previously such
        // shaders were rejected outright).
        if bary_read[2] {
            registers[2] = Some(ir.push(None, Op::Barycentric(0)));
        }
        if bary_read[3] {
            registers[3] = Some(ir.push(None, Op::Barycentric(1)));
        }
    }
    // PHOENIX_V70_READFIRSTLANE: VGPRs proven lane-uniform (defined from
    // scalar/immediate sources, or copied from a uniform VGPR). Cleared at
    // every VGPR write at loop top; arms that produce a uniform result
    // from uniform inputs set it again. All other definitions stay false.
    let mut uniform_vgpr = [false; 256];
    // V77-D diagnostic: byte offset of the most recent prior write to each
    // VGPR (0 = never written), reported by XENORA_DIAG_UNINITIALIZED_VGPR
    // so a rejected read names the instruction expected to define it.
    let mut vgpr_last_write = [0usize; 256];
    // PHOENIX_V70_EXEC_REGION state (see ExecFrame).
    let mut exec_predicate: Option<Value> = None;
    // PHOENIX_V70_CMP_MIXED: SGPR pair of the most recent mixed VOP3 compare.
    let mut last_cmp_sdst: Option<u8> = None;
    let mut exec_frames: Vec<ExecFrame> = Vec::new();
    // V77-D forward diamond: scalar state captured when each frame
    // opened, plus the then-arm state once a frame becomes the
    // alternate arm of a diamond. Both stacks stay parallel to
    // exec_frames (push/pop at exactly the same sites).
    let mut frame_snapshots: Vec<ScalarArmState> = Vec::new();
    let mut diamond_arms: Vec<Option<DiamondArm>> = Vec::new();
    // V77-D loop support: index backward conditional branches by header
    // offset. Nested loops, exports, interpolation, and descriptor
    // transfers inside a body are honest rejections (one symbolic pass
    // cannot model them).
    let mut loop_backedge: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    for (idx, item) in decoded.iter().enumerate() {
        let target = match item.instruction {
            Instruction::BranchVccZero { target }
            | Instruction::BranchVccNonzero { target }
            | Instruction::BranchSccZero { target }
            | Instruction::BranchSccNonzero { target }
                if target < item.offset =>
            {
                target
            }
            _ => continue,
        };
        let Some(header_idx) = decoded.iter().position(|n| n.offset == target) else {
            return Err(CompileError::Verify {
                offset: item.offset,
                reason: "loop header is not an instruction boundary",
            });
        };
        for n in &decoded[header_idx..idx] {
            match n.instruction {
                Instruction::Export { .. } | Instruction::NativeCompressedExport { .. } => {
                    return Err(CompileError::Verify {
                        offset: n.offset,
                        reason: "export inside a loop body is unsupported",
                    });
                }
                Instruction::Interpolate { .. } | Instruction::InterpolateMove { .. } => {
                    return Err(CompileError::Verify {
                        offset: n.offset,
                        reason: "interpolation inside a loop body is unsupported",
                    });
                }
                _ => {}
            }
        }
        if loop_backedge.insert(target, idx).is_some() {
            return Err(CompileError::Verify {
                offset: item.offset,
                reason: "multiple loop backedges for one header",
            });
        }
    }
    let mut loop_stack: Vec<LoopState> = Vec::new();
    let mut pc = 0usize;
    let mut exporting = false;
    let mut lane_vcc: Option<Value> = None;
    // V77-D SCC SSA: scalar condition code as a 0.0/1.0 float Value,
    // written by modeled compares and nonzero-SCC scalar ALU ops,
    // consumed by s_cselect and s_cbranch_scc. None = unknown/invalidated.
    let mut scc_value: Option<Value> = None;
    // V77-D diagnostic ring: the last 16 decoded instructions, dumped when
    // XENORA_DIAG_UNINITIALIZED_VGPR is set and a read hits a register with
    // no recorded value. Shows whether a defining instruction (for example
    // an interpolation phase) reached the lifter at all.
    let diag_vgpr = std::env::var_os("XENORA_DIAG_UNINITIALIZED_VGPR").is_some();
    let mut recent_instructions: Vec<String> = Vec::new();
    // V77-D forward diamond: capture/restore of the scalar state above.
    macro_rules! scalar_snapshot {
        () => {
            ScalarArmState {
                values: scalar_values,
                immediate: scalar_immediate,
                computed: scalar_computed,
                from_buffer: scalar_from_buffer,
                unknown: scalar_unknown,
                pending: scalar_pending,
                desc_consumed,
                live_slot,
                live_texture,
                saved_exec,
                mask_pair_predicate,
                scc_value,
                lane_vcc,
                last_cmp_sdst,
                exec_expanded,
                uniform_vgpr,
                vgpr_last_write,
            }
        };
    }
    macro_rules! restore_scalar_snapshot {
        ($snap:expr) => {{
            let snap = $snap;
            scalar_values = snap.values;
            scalar_immediate = snap.immediate;
            scalar_computed = snap.computed;
            scalar_from_buffer = snap.from_buffer;
            scalar_unknown = snap.unknown;
            scalar_pending = snap.pending;
            desc_consumed = snap.desc_consumed;
            live_slot = snap.live_slot;
            live_texture = snap.live_texture;
            saved_exec = snap.saved_exec;
            mask_pair_predicate = snap.mask_pair_predicate;
            scc_value = snap.scc_value;
            lane_vcc = snap.lane_vcc;
            last_cmp_sdst = snap.last_cmp_sdst;
            exec_expanded = snap.exec_expanded;
            uniform_vgpr = snap.uniform_vgpr;
            vgpr_last_write = snap.vgpr_last_write;
        }};
    }
    while pc < decoded.len() {
        let DecodedInstruction {
            instruction,
            offset,
            ..
        } = decoded[pc];
        pc += 1;
        if diag_vgpr {
            let (reads, _) = phoenix_v70_vgpr_reads(instruction);
            // Interpolation coordinate sources (v0/v1) are consumed
            // implicitly by the interpolation arms, never via read(), so
            // they are not uninitialized reads.
            let is_interp = matches!(instruction, Instruction::Interpolate { .. });
            for r in reads {
                if !is_interp
                    && registers[usize::from(r)].is_none()
                    && pending_interp[usize::from(r)].get().is_none()
                {
                    eprintln!(
                        "[shader-vgpr-context] stage={} offset={offset:#x} register=v{r} last_write={:#x}",
                        stage.name(),
                        vgpr_last_write[usize::from(r)]
                    );
                    for node in decoded {
                        let marker = if node.offset == offset { ">>" } else { "  " };
                        eprintln!(
                            "[shader-vgpr-context] {marker} {:#x}: {}",
                            node.offset, node.instruction
                        );
                    }
                }
            }
        }
        // PHOENIX_V70_EXEC_REGION: merge a completed divergent block at its
        // branch target, and require the EXEC compare to branch immediately.
        if exec_frames.last().is_some_and(|f| f.target == offset) {
            let frame = exec_frames.pop().unwrap();
            let _ = frame_snapshots.pop();
            let diamond = diamond_arms.pop().unwrap_or(None);
            for r in 0..256 {
                if frame.written[r] {
                    if let (Some(new_value), Some(old_value)) = (registers[r], frame.saved[r]) {
                        let merged = if frame.invert {
                            Op::LaneSelect(frame.predicate, new_value, old_value)
                        } else {
                            Op::LaneSelect(frame.predicate, old_value, new_value)
                        };
                        registers[r] = Some(ir.push(Some(offset), merged));
                    }
                    // A diamond join value is a per-lane select of the
                    // two arms; uniformity is not re-proven here.
                    if diamond.is_some() {
                        uniform_vgpr[r] = false;
                    }
                    if let Some(parent) = exec_frames.last_mut() {
                        parent.written[r] = true;
                    }
                }
            }
            // V77-D forward diamond: merge the scalar state. A register
            // changed in only one arm keeps that arm's definition;
            // changed differently in both arms it becomes a per-lane
            // LaneSelect of the two materialized values (computed,
            // immediate, or uniform/buffer leaf, in that priority --
            // the consumer resolution order). Pending flags union, so
            // a post-join read still requires the wait either arm
            // left outstanding. Anything else is an honest refusal.
            if let Some(diamond) = diamond {
                for r in 0..256 {
                    let pre = &diamond.pre;
                    let then = &diamond.then;
                    let changed_then = then.values[r] != pre.values[r]
                        || then.immediate[r] != pre.immediate[r]
                        || then.computed[r] != pre.computed[r]
                        || then.from_buffer[r] != pre.from_buffer[r]
                        || then.unknown[r] != pre.unknown[r];
                    let changed_else = scalar_values[r] != pre.values[r]
                        || scalar_immediate[r] != pre.immediate[r]
                        || scalar_computed[r] != pre.computed[r]
                        || scalar_from_buffer[r] != pre.from_buffer[r]
                        || scalar_unknown[r] != pre.unknown[r];
                    let pending = then.pending[r] || scalar_pending[r];
                    if changed_then && !changed_else {
                        scalar_values[r] = then.values[r];
                        scalar_immediate[r] = then.immediate[r];
                        scalar_computed[r] = then.computed[r];
                        scalar_from_buffer[r] = then.from_buffer[r];
                        scalar_unknown[r] = then.unknown[r];
                    } else if changed_then && changed_else {
                        let same = then.values[r] == scalar_values[r]
                            && then.immediate[r] == scalar_immediate[r]
                            && then.computed[r] == scalar_computed[r]
                            && then.from_buffer[r] == scalar_from_buffer[r]
                            && then.unknown[r] == scalar_unknown[r];
                        if !same {
                            let materialize = |computed: Option<Value>,
                                               immediate: Option<u32>,
                                               values: Option<(u8, u32)>,
                                               from_buffer: bool,
                                               ir: &mut StageIr|
                             -> Option<Value> {
                                if let Some(value) = computed {
                                    Some(value)
                                } else if let Some(bits) = immediate {
                                    Some(ir.push(Some(offset), Op::Constant(bits)))
                                } else if let Some((slot, word)) = values {
                                    Some(ir.push(
                                        Some(offset),
                                        if from_buffer {
                                            Op::BufferLoad { slot, word }
                                        } else {
                                            Op::UniformConstant { slot, word }
                                        },
                                    ))
                                } else {
                                    None
                                }
                            };
                            let then_value = materialize(
                                then.computed[r],
                                then.immediate[r],
                                then.values[r],
                                then.from_buffer[r],
                                &mut ir,
                            );
                            let else_value = materialize(
                                scalar_computed[r],
                                scalar_immediate[r],
                                scalar_values[r],
                                scalar_from_buffer[r],
                                &mut ir,
                            );
                            match (then_value, else_value) {
                                (Some(then_value), Some(else_value)) => {
                                    // frame is the alternate-arm frame:
                                    // invert == !original invert, so the
                                    // then condition is pred != 0 exactly
                                    // when frame.invert is set. LaneSelect
                                    // (p, a, b) emits (p != 0) ? b : a.
                                    let merged = if frame.invert {
                                        Op::LaneSelect(frame.predicate, else_value, then_value)
                                    } else {
                                        Op::LaneSelect(frame.predicate, then_value, else_value)
                                    };
                                    scalar_computed[r] = Some(ir.push(Some(offset), merged));
                                    scalar_values[r] = None;
                                    scalar_immediate[r] = None;
                                    scalar_from_buffer[r] = false;
                                    scalar_unknown[r] = false;
                                }
                                _ => {
                                    return Err(CompileError::Verify {
                                        offset,
                                        reason: "V70 diamond join merges incompatible scalar definitions",
                                    });
                                }
                            }
                        }
                    }
                    scalar_pending[r] = pending;
                    // Descriptor lifetime joins conservatively.
                    if then.desc_consumed[r] != pre.desc_consumed[r]
                        && desc_consumed[r] == pre.desc_consumed[r]
                    {
                        desc_consumed[r] = then.desc_consumed[r];
                    }
                    if then.live_slot[r] != pre.live_slot[r] && live_slot[r] == pre.live_slot[r] {
                        live_slot[r] = then.live_slot[r];
                    } else if then.live_slot[r] != pre.live_slot[r]
                        && live_slot[r] != pre.live_slot[r]
                        && then.live_slot[r] != live_slot[r]
                    {
                        live_slot[r] = None;
                    }
                    if then.live_texture[r] != pre.live_texture[r]
                        && live_texture[r] == pre.live_texture[r]
                    {
                        live_texture[r] = then.live_texture[r];
                    } else if then.live_texture[r] != pre.live_texture[r]
                        && live_texture[r] != pre.live_texture[r]
                        && then.live_texture[r] != live_texture[r]
                    {
                        live_texture[r] = None;
                    }
                    if then.vgpr_last_write[r] != pre.vgpr_last_write[r]
                        && vgpr_last_write[r] == pre.vgpr_last_write[r]
                    {
                        vgpr_last_write[r] = then.vgpr_last_write[r];
                    } else if then.vgpr_last_write[r] != pre.vgpr_last_write[r]
                        && vgpr_last_write[r] != pre.vgpr_last_write[r]
                    {
                        vgpr_last_write[r] = then.vgpr_last_write[r].max(vgpr_last_write[r]);
                    }
                }
                for p in 0..53 {
                    let pre_pair = (
                        diamond.pre.saved_exec[p],
                        diamond.pre.mask_pair_predicate[p],
                    );
                    let then_pair = (
                        diamond.then.saved_exec[p],
                        diamond.then.mask_pair_predicate[p],
                    );
                    let else_pair = (saved_exec[p], mask_pair_predicate[p]);
                    if then_pair != pre_pair && else_pair == pre_pair {
                        saved_exec[p] = then_pair.0;
                        mask_pair_predicate[p] = then_pair.1;
                    } else if then_pair != pre_pair
                        && else_pair != pre_pair
                        && then_pair != else_pair
                    {
                        saved_exec[p] = false;
                        mask_pair_predicate[p] = None;
                    }
                }
                // Predicate-carrying state: one-sided changes keep the
                // changed side; two-sided changes select (they are
                // Values) or drop to unknown (last_cmp_sdst is not).
                let merge_predicate = |pre: Option<Value>,
                                       then: Option<Value>,
                                       else_: Option<Value>,
                                       ir: &mut StageIr|
                 -> Option<Value> {
                    if then != pre && else_ == pre {
                        then
                    } else if then != pre && else_ != pre && then != else_ {
                        match (then, else_) {
                            (Some(then_value), Some(else_value)) => {
                                let merged = if frame.invert {
                                    Op::LaneSelect(frame.predicate, else_value, then_value)
                                } else {
                                    Op::LaneSelect(frame.predicate, then_value, else_value)
                                };
                                Some(ir.push(Some(offset), merged))
                            }
                            _ => None,
                        }
                    } else {
                        else_
                    }
                };
                scc_value = merge_predicate(
                    diamond.pre.scc_value,
                    diamond.then.scc_value,
                    scc_value,
                    &mut ir,
                );
                lane_vcc = merge_predicate(
                    diamond.pre.lane_vcc,
                    diamond.then.lane_vcc,
                    lane_vcc,
                    &mut ir,
                );
                if diamond.then.last_cmp_sdst != diamond.pre.last_cmp_sdst
                    && last_cmp_sdst == diamond.pre.last_cmp_sdst
                {
                    last_cmp_sdst = diamond.then.last_cmp_sdst;
                } else if diamond.then.last_cmp_sdst != diamond.pre.last_cmp_sdst
                    && last_cmp_sdst != diamond.pre.last_cmp_sdst
                    && diamond.then.last_cmp_sdst != last_cmp_sdst
                {
                    last_cmp_sdst = None;
                }
                exec_expanded = diamond.then.exec_expanded || exec_expanded;
            }
        }
        let error = |reason| CompileError::Verify { offset, reason };
        // V77-D loop support: at a loop header, every VGPR written in the
        // body and every scalar ALU-written SGPR becomes a mutable phi
        // variable initialized from its pre-loop value. The body is then
        // lifted once; reads before writes inside the body observe the phi.
        if !loop_stack.iter().any(|st| st.header == offset) {
            if let Some(&backedge_idx) = loop_backedge.get(&offset) {
                let header_idx = pc - 1;
                let mut written_vgpr = [false; 256];
                let mut written_scalar = [false; 106];
                for n in &decoded[header_idx..backedge_idx] {
                    if let Some((dst, span)) = phoenix_v70_vgpr_write_span(n.instruction) {
                        if span >= 256 {
                            return Err(error("unrecognized VGPR write in loop body"));
                        }
                        for r in usize::from(dst)..(usize::from(dst) + usize::from(span)).min(256) {
                            written_vgpr[r] = true;
                        }
                    }
                    match n.instruction {
                        Instruction::ScalarUnary { dst, .. }
                        | Instruction::ScalarAlu { dst, .. }
                        | Instruction::ScalarImmediate { dst, .. } => {
                            if usize::from(dst) < 106 {
                                written_scalar[usize::from(dst)] = true;
                            }
                        }
                        Instruction::ScalarCselectB64 { dst, .. } => {
                            if usize::from(dst) + 1 < 106 {
                                written_scalar[usize::from(dst)] = true;
                                written_scalar[usize::from(dst) + 1] = true;
                            }
                        }
                        _ => {}
                    }
                }
                // V77-D: a phi is required only for upward-exposed uses
                // (read in the body before any write there) and live-outs
                // (read after the backedge before a later write). Pure
                // body-local temps (written before read, dead at exit)
                // need none; when a live-out has no pre-loop value the
                // do-while shape still executes the body once, so the
                // phi init is never observed and a dummy zero is sound.
                let mut upward = [false; 256];
                {
                    let mut seen_write = [false; 256];
                    for n in &decoded[header_idx..backedge_idx] {
                        let (reads, complete) = phoenix_v70_vgpr_reads(n.instruction);
                        if !complete {
                            upward = written_vgpr;
                            break;
                        }
                        for &r in &reads {
                            if written_vgpr[usize::from(r)] && !seen_write[usize::from(r)] {
                                upward[usize::from(r)] = true;
                            }
                        }
                        if let Some((dst, span)) = phoenix_v70_vgpr_write_span(n.instruction) {
                            if span < 256 {
                                for r in usize::from(dst)
                                    ..(usize::from(dst) + usize::from(span)).min(256)
                                {
                                    seen_write[r] = true;
                                }
                            }
                        }
                    }
                }
                let mut live_out = [false; 256];
                {
                    let mut seen_write = [false; 256];
                    for n in &decoded[backedge_idx + 1..] {
                        let (reads, complete) = phoenix_v70_vgpr_reads(n.instruction);
                        if !complete {
                            for r in 0..256 {
                                if written_vgpr[r] && !seen_write[r] {
                                    live_out[r] = true;
                                }
                            }
                            break;
                        }
                        for &r in &reads {
                            if written_vgpr[usize::from(r)] && !seen_write[usize::from(r)] {
                                live_out[usize::from(r)] = true;
                            }
                        }
                        if let Some((dst, span)) = phoenix_v70_vgpr_write_span(n.instruction) {
                            if span < 256 {
                                for r in usize::from(dst)
                                    ..(usize::from(dst) + usize::from(span)).min(256)
                                {
                                    seen_write[r] = true;
                                }
                            }
                        }
                    }
                }
                let in_frame = !exec_frames.is_empty();
                let mut vgpr_phis = Vec::new();
                for r in 0..256 {
                    if !written_vgpr[r] {
                        continue;
                    }
                    // Inside a divergent frame the merge select may
                    // reference the register after the loop even when no
                    // instruction reads it; phi any initialized register.
                    let need_phi = upward[r] || live_out[r] || (in_frame && registers[r].is_some());
                    if !need_phi {
                        continue;
                    }
                    let init = match registers[r] {
                        Some(v) => v,
                        None if upward[r] => {
                            return Err(error("loop-carried VGPR has no initial value"));
                        }
                        None => ir.push(Some(offset), Op::Constant(0)),
                    };
                    let phi = ir.push(Some(offset), Op::LoopPhi { init });
                    registers[r] = Some(phi);
                    uniform_vgpr[r] = false;
                    vgpr_phis.push((r as u8, phi));
                }
                let mut scalar_phis = Vec::new();
                for r in 0..106 {
                    if written_scalar[r] {
                        if scalar_pending[r] {
                            return Err(error("loop-carried scalar is pending at loop header"));
                        }
                        let init = if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            return Err(error("loop-carried scalar has no initial value"));
                        };
                        let phi = ir.push(Some(offset), Op::LoopPhi { init });
                        scalar_computed[r] = Some(phi);
                        scalar_immediate[r] = None;
                        scalar_values[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_unknown[r] = false;
                        scalar_phis.push((r as u8, phi));
                    }
                }
                ir.push(Some(offset), Op::LoopBegin);
                loop_stack.push(LoopState {
                    header: offset,
                    vgpr_phis,
                    scalar_phis,
                    frame_depth: exec_frames.len(),
                });
            }
        }
        // PHOENIX_V70_PIXEL_VGPR_LIVENESS: VGPR0-3 are the barycentric
        // inputs (sample I/J, center I/J). A write is legal once no later
        // instruction reads the original value (an accumulator read in the
        // writing instruction itself happens first). Span starts below 4
        // check their first reserved register; callers with wider spans
        // use the span form.
        let pixel_reserved = |dst: u8| {
            stage == Stage::Pixel && dst < 4 && offset < pixel_last_read[usize::from(dst)]
        };
        let pixel_span_reserved =
            |dst: u8, span: u16| (0..span).any(|i| pixel_reserved(dst.wrapping_add(i as u8)));
        let read = |register: u8| {
            if pending_interp[usize::from(register)].get().is_some() {
                return Err(error("source VGPR holds an incomplete interpolation phase"));
            }
            registers[usize::from(register)].ok_or_else(|| {
                if std::env::var_os("XENORA_DIAG_UNINITIALIZED_VGPR").is_some() {
                    eprintln!("[shader-vgpr] stage={} offset={offset:#x} register=v{register} last_write={:#x}", stage.name(), vgpr_last_write[usize::from(register)]);
                }
                error("source VGPR is uninitialized or reserved")
            })
        };
        // PHOENIX_V70_READFIRSTLANE: a definition destroys uniformity
        // unless the producing arm re-proves it below.
        let write_span = phoenix_v70_vgpr_write_span(instruction);
        if let Some((wdst, wspan)) = write_span {
            let end = u16::from(wdst).saturating_add(wspan).min(256);
            for r in u16::from(wdst)..end {
                uniform_vgpr[usize::from(r)] = false;
            }
        }
        // PHOENIX_V70_INTERPOLATION: no instruction between phases may
        // overwrite a pending destination or read an unrecognized shape.
        if !matches!(instruction, Instruction::Interpolate { .. }) {
            let any_pending = pending_interp.iter().any(|p| p.get().is_some());
            if any_pending {
                if let Some((dst, span)) = write_span {
                    let end = u16::from(dst).saturating_add(span).min(256);
                    for r in u16::from(dst)..end {
                        if let Some((_, _, dead_scratch)) =
                            pending_interp[usize::from(r)].get()
                        {
                            // Dead-scratch drop (proven at the first
                            // phase): straight-line full-EXEC code only,
                            // and this overwriting instruction must not
                            // itself read the pending register (an
                            // accumulator operand consumes the partial).
                            let (reads, complete) = phoenix_v70_vgpr_reads(instruction);
                            if dead_scratch
                                && span < 256
                                && exec_frames.is_empty()
                                && loop_stack.is_empty()
                                && complete
                                && !reads.contains(&(r as u8))
                            {
                                pending_interp[usize::from(r)].set(None);
                                continue;
                            }
                            return Err(error(
                                "interpolation destination overwritten before second phase",
                            ));
                        }
                    }
                }
                if !phoenix_v70_vgpr_reads(instruction).1 {
                    return Err(error(
                        "unrecognized instruction between interpolation phases",
                    ));
                }
            }
        }
        // PHOENIX_V70_EXEC_REGION: require the EXEC compare to branch
        // promptly (merge runs above, before the read closure borrows
        // registers). Waits/nops and scalar-pipe writes that avoid the
        // EXEC pair do not disturb EXEC (their predicate stays in SSA);
        // only an instruction that can touch EXEC breaks immediacy.
        // EXEC-masked lane materialization: pure-VGPR writes (no SGPR
        // effect, no VCC/EXEC/SCC/memory/control effect — the
        // relocation exec-neutral criterion at lib.rs V58, narrowed
        // here to value-writing classes only) may execute while a
        // predicate is pending; the post-match pass below selects
        // each intervening VGPR write as LaneSelect(pending, old,
        // new), mirroring the frame merge at the loop top. A second
        // EXEC compare overwrites the pending predicate outright.
        // MaskLogic/MaskPair consumer shapes that rewrite
        // exec_predicate from their saved-mask operands are exempt
        // only in the exact forms their arms handle below; every
        // other EXEC-pair writer still breaks immediacy.
        let pure_vgpr_write = decoded[pc - 1].branch_target().is_none()
            && (matches!(
                instruction,
                Instruction::MoveB32 { .. }
                    | Instruction::VectorUnary { .. }
                    | Instruction::VectorSwap { .. }
                    | Instruction::VectorUnaryVop3 { .. }
                    | Instruction::VectorIntegerMixedVop3 { .. }
                    | Instruction::VectorIntegerTernaryVop3 { .. }
                    | Instruction::VectorAluVop3 { .. }
                    | Instruction::VectorBinaryMixedVop3 { .. }
                    | Instruction::VectorBinaryVop3 { .. }
                    | Instruction::VectorCndmaskVop3 { .. }
                    | Instruction::VectorFloatAluVop3 { .. }
                    | Instruction::NativeBinaryF32Vop3 { .. }
                    | Instruction::VectorF16AluVop3 { .. }
                    | Instruction::VectorLdexpF16Vop3 { .. }
                    | Instruction::VectorPackF16Vop3 { .. }
                    | Instruction::VectorF16TernaryVop3 { .. }
                    | Instruction::VectorTernaryVop3 { .. }
                    | Instruction::VectorPackedVop3 { .. }
                    | Instruction::VectorPackedMadVop3 { .. }
                    | Instruction::VectorPackedDotVop3 { .. }
                    | Instruction::VectorPackedFloatVop3 { .. }
                    | Instruction::VectorPackedFloatTernaryVop3 { .. }
                    | Instruction::NativeFmacF32 { .. }
                    | Instruction::NativeFmaF32 { .. }
                    | Instruction::NativeFloatTriple { .. }
                    | Instruction::NativeFloatTripleMixed { .. }
                    | Instruction::NativeExpF32 { .. }
                    | Instruction::NativeLogF32 { .. }
                    | Instruction::NativeRcpF32 { .. }
                    | Instruction::NativeSqrtF32 { .. }
                    | Instruction::NativeCosF32 { .. }
                    | Instruction::NativeSinF32 { .. }
                    | Instruction::NativeBufferLoad4Offset { .. }
                    | Instruction::NativeBufferLoad3 { .. }
                    | Instruction::BufferLoad { .. }
                    | Instruction::TypedBufferLoad { .. }
                    | Instruction::FlatLoadDword { .. }
                    | Instruction::FlatLoadDwordx4 { .. }
                    | Instruction::GlobalLoadDword { .. }
                    | Instruction::GlobalLoadDwordx4 { .. }
                    | Instruction::ScratchLoadUbyte { .. }
                    | Instruction::ScratchLoadSbyte { .. }
                    | Instruction::ScratchLoadUshort { .. }
                    | Instruction::ScratchLoadSshort { .. }
                    | Instruction::ScratchLoadDword { .. }
                    | Instruction::ScratchLoadDwordx2 { .. }
                    | Instruction::ScratchLoadDwordx3 { .. }
                    | Instruction::ScratchLoadDwordx4 { .. }
                    | Instruction::ImageLoad { .. }
                    | Instruction::ImageLoadMip { .. }
                    | Instruction::ImageGetResInfo { .. }
                    | Instruction::ImageSampleLz { .. }
                    | Instruction::ImageSampleL { .. }
                    | Instruction::NativeImageSample2d { .. }
                    | Instruction::NativeImageSample2dArray { .. }
                    | Instruction::NativeSampleArrayL { .. }
                    | Instruction::NativeGather4Lz { .. }
                    | Instruction::Interpolate { .. }
                    | Instruction::InterpolateMove { .. }
            ) || matches!(instruction, Instruction::VectorAlu { op, .. } if !op.writes_vcc()));
        let second_cmpx = matches!(
            instruction,
            Instruction::NativeCmpxEqU32 { .. }
                | Instruction::NativeCmpxEqU32Mixed { .. }
                | Instruction::NativeCmpxF32 { .. }
        );
        let exec_consumer = matches!(
            instruction,
            Instruction::NativeMaskLogic {
                dst: 126,
                src0: 0,
                src1: 126,
                op: 3,
            } | Instruction::NativeMaskLogic {
                dst: 126,
                op: 0,
                ..
            }
        ) || matches!(
            instruction,
            Instruction::NativeMaskPair {
                dst: 126,
                src,
                wqm: false,
            } if src <= 104
        ) || matches!(
            instruction,
            Instruction::NativeMaskPair {
                dst,
                src: 126,
                wqm: false,
            } if dst <= 104 && dst % 2 == 0
        );
        if exec_predicate.is_some()
            && !matches!(
                instruction,
                Instruction::BranchExecZero { .. }
                    | Instruction::BranchExecNonzero { .. }
                    | Instruction::WaitLoad
                    | Instruction::WaitStore
                    | Instruction::WaitScalarLoad
                    | Instruction::NativeWaitCounts { .. }
                    | Instruction::VectorNop
                    | Instruction::InstructionPrefetch { .. }
            )
            && !matches!(instruction, Instruction::ScalarNop { cycles } if cycles < 0x8000)
            && !scalar_write_preserves_exec(instruction)
            && !pure_vgpr_write
            && !second_cmpx
            && !exec_consumer
        {
            return Err(error(
                "V70 EXEC-setting compare must be consumed by an immediate BranchExecZero or BranchExecNonzero",
            ));
        }
        if let Some((wdst, wspan)) = write_span {
            if let Some(frame) = exec_frames.last_mut() {
                let end = u16::from(wdst).saturating_add(wspan).min(256);
                for r in u16::from(wdst)..end {
                    frame.written[usize::from(r)] = true;
                }
            }
        }
        // PHOENIX_V81_GENERIC_MASKLOGIC: snapshot generic-pair masklogic
        // source provenance before the destination-write invalidation
        // below clears an aliased destination (dst == src0 is the guest
        // accumulator shape, e.g. s_or_b64 s[0:1], s[0:1], s[2:3]).
        let masklogic_src0 = match instruction {
            Instruction::NativeMaskLogic { src0, .. } if src0 <= 104 && src0 % 2 == 0 => Some((
                saved_exec[usize::from(src0) / 2],
                mask_pair_predicate[usize::from(src0) / 2],
            )),
            _ => None,
        };
        let masklogic_src1 = match instruction {
            Instruction::NativeMaskLogic { src1, .. } if src1 <= 104 && src1 % 2 == 0 => Some((
                saved_exec[usize::from(src1) / 2],
                mask_pair_predicate[usize::from(src1) / 2],
            )),
            _ => None,
        };
        // Invalidate saved mask provenance on ordinary scalar writes.
        let write = match instruction {
            Instruction::ScalarUnary { dst, .. }
            | Instruction::ScalarAlu { dst, .. }
            | Instruction::NativeReadFirstLane { dst, .. } => Some((dst, 1)),
            Instruction::NativeMaskLogic { dst, .. } => Some((dst, 2)),
            Instruction::ScalarPointerLoad { dst, dwords, .. }
            | Instruction::ScalarBufferLoad { dst, dwords, .. }
            | Instruction::NativeScalarPointerLoadReg { dst, dwords, .. } => Some((dst, dwords)),
            _ => None,
        };
        if let Some((dst, n)) = write {
            for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(106) {
                saved_exec[r / 2] = false;
                mask_pair_predicate[r / 2] = None;
            }
        }
        if exec_expanded
            && matches!(
                instruction,
                Instruction::Export { .. }
                    | Instruction::NativeCompressedExport { .. }
                    | Instruction::EndProgram
            )
        {
            return Err(error("V51 WQM not restored before export or termination"));
        }
        // EXEC-masked lane materialization snapshot: the pending
        // predicate and VGPR values before this instruction, used by
        // the post-match pass to select intervening writes.
        let exec_snapshot = exec_predicate.map(|p| (p, registers));
        match instruction {
            // PHOENIX_V70_EXEC_REGION: EXEC-setting compares. The mixed
            // form compares a vector/scalar source against a VGPR; the
            // plain form compares a VGPR against zero. Both produce the
            // per-lane predicate the following BranchExecZero consumes.
            Instruction::NativeCmpxEqU32Mixed { src0, src1 } => {
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V70 EXEC compare reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V70 EXEC compare reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V70 EXEC compare unsupported source")),
                };
                let b = read(src1)?;
                exec_predicate = Some(ir.push(Some(offset), Op::IntEquality(a, b)));
            }
            Instruction::NativeCmpxEqU32 { src } => {
                let a = read(src)?;
                let zero = ir.push(Some(offset), Op::Constant(0));
                exec_predicate = Some(ir.push(Some(offset), Op::IntEquality(a, zero)));
            }
            Instruction::NativeCmpxF32 { op, src0, src1 } => {
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V70 EXEC compare reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V70 EXEC compare reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V70 EXEC compare unsupported source")),
                };
                let b = read(src1)?;
                exec_predicate = Some(if op == xenora_decoder::VectorCompareOp::CmpFF32 {
                    ir.push(Some(offset), Op::Constant(0))
                } else {
                    ir.push(Some(offset), Op::F32Predicate(op, a, b))
                });
            }
            Instruction::BranchExecZero { target } | Instruction::BranchExecNonzero { target } => {
                // s_cbranch_execz falls through when EXEC is nonzero;
                // s_cbranch_execnz (the symmetric skip edge relocation
                // already merges) falls through when EXEC is zero, so
                // its frame predicate is inverted, as for BranchVccNonzero.
                let invert = matches!(instruction, Instruction::BranchExecNonzero { .. });
                let predicate = exec_predicate
                    .take()
                    .ok_or_else(|| error("V70 EXEC branch without a preceding EXEC compare"))?;
                if target <= offset {
                    return Err(error("V70 EXEC branch target must be forward"));
                }
                exec_frames.push(ExecFrame {
                    predicate,
                    target,
                    saved: registers,
                    written: [false; 256],
                    invert,
                });
                frame_snapshots.push(scalar_snapshot!());
                diamond_arms.push(None);
            }
            // AND(original EXEC, WQM(original EXEC)) == original EXEC.
            // Only a proven restore is legal in this per-fragment backend.
            // SCC is not observed by the accepted straight-line subset.
            // PHOENIX_V70_CMP_MIXED: VOP3 compare with scalar/vector mixed
            // sources writing a mask pair. The lifter records the per-lane
            // predicate (lane_vcc); a following MaskLogic AND into VCC and
            // BranchVccZero consume it at full EXEC.
            Instruction::NativeCmpVop3Mixed {
                op,
                sdst,
                src0,
                src1,
                abs,
                neg,
            } => {
                use xenora_decoder::VectorCompareVop3Op;
                let base_op = match op {
                    VectorCompareVop3Op::CmpLtF32 => xenora_decoder::VectorCompareOp::CmpLtF32,
                    VectorCompareVop3Op::CmpEqF32 => xenora_decoder::VectorCompareOp::CmpEqF32,
                    VectorCompareVop3Op::CmpLeF32 => xenora_decoder::VectorCompareOp::CmpLeF32,
                    VectorCompareVop3Op::CmpGtF32 => xenora_decoder::VectorCompareOp::CmpGtF32,
                    VectorCompareVop3Op::CmpLgF32 => xenora_decoder::VectorCompareOp::CmpLgF32,
                    VectorCompareVop3Op::CmpGeF32 => xenora_decoder::VectorCompareOp::CmpGeF32,
                    VectorCompareVop3Op::CmpOF32 => xenora_decoder::VectorCompareOp::CmpOF32,
                    VectorCompareVop3Op::CmpUF32 => xenora_decoder::VectorCompareOp::CmpUF32,
                    VectorCompareVop3Op::CmpNgeF32 => xenora_decoder::VectorCompareOp::CmpNgeF32,
                    VectorCompareVop3Op::CmpNlgF32 => xenora_decoder::VectorCompareOp::CmpNlgF32,
                    VectorCompareVop3Op::CmpNgtF32 => xenora_decoder::VectorCompareOp::CmpNgtF32,
                    VectorCompareVop3Op::CmpNleF32 => xenora_decoder::VectorCompareOp::CmpNleF32,
                    VectorCompareVop3Op::CmpNeqF32 => xenora_decoder::VectorCompareOp::CmpNeqF32,
                    VectorCompareVop3Op::CmpNltF32 => xenora_decoder::VectorCompareOp::CmpNltF32,
                    VectorCompareVop3Op::CmpFF32 => xenora_decoder::VectorCompareOp::CmpFF32,
                    _ => {
                        return Err(error(
                            "V70 mixed VOP3 compare op is outside the f32 predicate subset",
                        ));
                    }
                };
                let resolve = |src: VectorSource,
                               ir: &mut StageIr|
                 -> Result<Value, CompileError> {
                    Ok(match src {
                        VectorSource::Register(r) => registers[usize::from(r)]
                            .ok_or_else(|| {
                                if std::env::var_os("XENORA_DIAG_UNINITIALIZED_VGPR").is_some() {
                                    eprintln!("[shader-vgpr] stage={} offset={offset:#x} register=v{r} last_write={:#x}", stage.name(), vgpr_last_write[usize::from(r)]);
                                }
                                error("source VGPR is uninitialized or reserved")
                            })?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] { return Err(error("V70 mixed compare reads pending scalar")); }
                            if let Some(v) = scalar_computed[r] { v }
                            else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                            else if let Some((slot, word)) = scalar_values[r] {
                                if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                                else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                            } else { return Err(error("V70 mixed compare reads unbound scalar")); }
                        }
                        _ => return Err(error("V70 mixed compare unsupported source")),
                    })
                };
                let a0 = resolve(src0, &mut ir)?;
                let a = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(a0, abs & 1 != 0, neg & 1 != 0),
                );
                let b0 = resolve(src1, &mut ir)?;
                let b = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(b0, abs & 2 != 0, neg & 2 != 0),
                );
                lane_vcc = Some(ir.push(Some(offset), Op::F32Predicate(base_op, a, b)));
                last_cmp_sdst = Some(sdst);
            }
            // PHOENIX_V70_CMP_MIXED: vcc = exec & cmp_mask at full EXEC is
            // the compare predicate itself (the guest's masklogic into VCC).
            Instruction::NativeMaskLogic {
                dst: 106,
                src0,
                src1,
                op: 0,
            } if !exporting => {
                // V77-D: guest loops re-derive VCC inside divergent
                // regions (s_and_b64 vcc, exec, vcc after an e32 compare
                // at the backedge). The predicate is lane-local SSA state
                // either way; region merges already model EXEC masking.
                if synthetic || stage != Stage::Pixel || exec_predicate.is_some() {
                    return Err(error(
                        "V70 masklogic-to-VCC outside full-EXEC pixel context",
                    ));
                }
                let other = if src0 == 126 {
                    src1
                } else if src1 == 126 {
                    src0
                } else {
                    return Err(error("V70 masklogic-to-VCC lacks EXEC operand"));
                };
                if other != 106 && Some(other) != last_cmp_sdst {
                    return Err(error(
                        "V70 masklogic-to-VCC source is not the mixed compare destination",
                    ));
                }
                if lane_vcc.is_none() {
                    return Err(error("V70 masklogic-to-VCC without a compare predicate"));
                }
            }
            // s_andn2_b64 vcc, exec, vcc (measured word 0x8aea6a7e at
            // 709-PS offset 3952 / 711-PS offset 3896, right after
            // v_cmp_eq_u32 and before s_cbranch_vccnz): op 3 is Andn2,
            // so per 64-bit half VCC = EXEC & ~VCC (generic arm and
            // phoenix_v36_wave pair-logic emit agree). At full EXEC
            // the per-lane predicate inverts (1 - pred, like the
            // exec-save arm's mask-pair predicate). The hardware form
            // also defines SCC, which is not modeled here (generic
            // arm precedent): clear it so a later SCC consumer
            // rejects instead of reading a stale predicate.
            Instruction::NativeMaskLogic {
                dst: 106,
                src0: 126,
                src1: 106,
                op: 3,
            } if !exporting => {
                if synthetic || stage != Stage::Pixel || exec_predicate.is_some() {
                    return Err(error(
                        "andn2 masklogic-to-VCC outside full-EXEC pixel context",
                    ));
                }
                let pred = lane_vcc
                    .ok_or_else(|| error("andn2 masklogic-to-VCC without a compare predicate"))?;
                let one = ir.push(None, Op::Constant(0x3f800000));
                lane_vcc = Some(ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                        one,
                        pred,
                    ),
                ));
                scc_value = None;
            }
            Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } => {
                let invert = matches!(instruction, Instruction::BranchVccNonzero { .. });
                let predicate = lane_vcc
                    .ok_or_else(|| error("V70 branch-on-VCC without a preceding compare"))?;
                if target < offset {
                    // V77-D loop support: backward conditional branch closes
                    // the do-while. Carried registers update their phis
                    // first; after the loop they read the phi variables,
                    // which hold the final iteration's end-of-body values.
                    // continue_when_nonzero == invert: the Nonzero form is
                    // taken (loop repeats) exactly when the predicate is
                    // nonzero.
                    let state = match loop_stack.pop() {
                        Some(st) if st.header == target => st,
                        _ => return Err(error("loop backedge without an active loop")),
                    };
                    if state.frame_depth != exec_frames.len() {
                        return Err(error(
                            "loop body leaves a divergent region open at the backedge",
                        ));
                    }
                    if pending_interp.iter().any(|pending| pending.get().is_some()) {
                        return Err(error("loop backedge with incomplete interpolation"));
                    }
                    if scalar_pending.iter().any(|pending| *pending) {
                        return Err(error("loop backedge with pending scalar load"));
                    }
                    for (reg, phi) in &state.vgpr_phis {
                        let next = registers[usize::from(*reg)]
                            .ok_or_else(|| error("loop-carried VGPR undefined at backedge"))?;
                        ir.push(
                            Some(offset),
                            Op::LoopUpdate {
                                target: *phi,
                                source: next,
                            },
                        );
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        let next = if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            return Err(error("loop-carried scalar undefined at backedge"));
                        };
                        ir.push(
                            Some(offset),
                            Op::LoopUpdate {
                                target: *phi,
                                source: next,
                            },
                        );
                    }
                    ir.push(
                        Some(offset),
                        Op::LoopBackedge {
                            predicate,
                            continue_when_nonzero: invert,
                        },
                    );
                    for (reg, phi) in &state.vgpr_phis {
                        registers[usize::from(*reg)] = Some(*phi);
                        uniform_vgpr[usize::from(*reg)] = false;
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        scalar_computed[r] = Some(*phi);
                        scalar_immediate[r] = None;
                        scalar_values[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_unknown[r] = false;
                    }
                } else {
                    exec_frames.push(ExecFrame {
                        predicate,
                        target,
                        saved: registers,
                        written: [false; 256],
                        invert,
                    });
                    frame_snapshots.push(scalar_snapshot!());
                    diamond_arms.push(None);
                }
            }
            Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } => {
                let invert = matches!(instruction, Instruction::BranchSccNonzero { .. });
                let predicate = scc_value
                    .ok_or_else(|| error("branch-on-SCC without a preceding scalar compare"))?;
                if target < offset {
                    // V77-D loop support: backward conditional branch closes
                    // the do-while. Carried registers update their phis
                    // first; after the loop they read the phi variables,
                    // which hold the final iteration's end-of-body values.
                    // continue_when_nonzero == invert: the Nonzero form is
                    // taken (loop repeats) exactly when the predicate is
                    // nonzero.
                    let state = match loop_stack.pop() {
                        Some(st) if st.header == target => st,
                        _ => return Err(error("loop backedge without an active loop")),
                    };
                    if state.frame_depth != exec_frames.len() {
                        return Err(error(
                            "loop body leaves a divergent region open at the backedge",
                        ));
                    }
                    if pending_interp.iter().any(|pending| pending.get().is_some()) {
                        return Err(error("loop backedge with incomplete interpolation"));
                    }
                    if scalar_pending.iter().any(|pending| *pending) {
                        return Err(error("loop backedge with pending scalar load"));
                    }
                    for (reg, phi) in &state.vgpr_phis {
                        let next = registers[usize::from(*reg)]
                            .ok_or_else(|| error("loop-carried VGPR undefined at backedge"))?;
                        ir.push(
                            Some(offset),
                            Op::LoopUpdate {
                                target: *phi,
                                source: next,
                            },
                        );
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        let next = if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            return Err(error("loop-carried scalar undefined at backedge"));
                        };
                        ir.push(
                            Some(offset),
                            Op::LoopUpdate {
                                target: *phi,
                                source: next,
                            },
                        );
                    }
                    ir.push(
                        Some(offset),
                        Op::LoopBackedge {
                            predicate,
                            continue_when_nonzero: invert,
                        },
                    );
                    for (reg, phi) in &state.vgpr_phis {
                        registers[usize::from(*reg)] = Some(*phi);
                        uniform_vgpr[usize::from(*reg)] = false;
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        scalar_computed[r] = Some(*phi);
                        scalar_immediate[r] = None;
                        scalar_values[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_unknown[r] = false;
                    }
                } else {
                    exec_frames.push(ExecFrame {
                        predicate,
                        target,
                        saved: registers,
                        written: [false; 256],
                        invert,
                    });
                    frame_snapshots.push(scalar_snapshot!());
                    diamond_arms.push(None);
                }
            }
            Instruction::NativeMaskLogic {
                dst: 126,
                src0,
                src1,
                op: 0,
            } if !exporting => {
                if synthetic || stage != Stage::Pixel {
                    return Err(error("V53 mask restoration requires pixel ABI"));
                }
                let saved = if src0 == 126 {
                    src1
                } else if src1 == 126 {
                    src0
                } else {
                    return Err(error("V53 AND does not restore EXEC"));
                };
                if saved > 104 || saved % 2 != 0 || !saved_exec[usize::from(saved) / 2] {
                    return Err(error("V53 EXEC AND lacks original mask provenance"));
                }
                // While an EXEC predicate is pending this AND
                // rewrites EXEC := saved & EXEC_old; combine on the
                // float predicates (generic arm op0 idiom: AND is
                // MinF32 on 0.0/1.0 values). Without a pending
                // predicate the restore keeps the existing behavior.
                if let Some(old) = exec_predicate {
                    let saved_pred = mask_pair_predicate[usize::from(saved) / 2]
                        .ok_or_else(|| error("V53 EXEC AND without predicate provenance"))?;
                    exec_predicate = Some(ir.push(
                        Some(offset),
                        Op::Binary(
                            Binary::Vector(xenora_decoder::VectorBinary::MinF32),
                            old,
                            saved_pred,
                        ),
                    ));
                }
                exec_expanded = false;
            }
            // s_andn2_b64 exec, s[0:1], exec (measured word
            // 0x8afe7e00 at 709-PS offset 4048 / 711-PS offset 3992):
            // EXEC := saved_pair & ~EXEC_old. The saved pair carries
            // no scalar data (poisoned by the exec-save arm); its
            // per-lane value is mask_pair_predicate[0], proven by
            // saved_exec[0] like the restore arm above. The old EXEC
            // predicate is the pending exec_predicate, or 1.0 at
            // full EXEC. Combination mirrors the generic arm's op3
            // predicate combo: min(pa, 1 - pb). SCC is not modeled
            // (generic-arm precedent): clear it rather than leave a
            // stale predicate.
            Instruction::NativeMaskLogic {
                dst: 126,
                src0: 0,
                src1: 126,
                op: 3,
            } if !exporting => {
                if synthetic || stage != Stage::Pixel {
                    return Err(error("V53 andn2 EXEC requires pixel ABI"));
                }
                if !saved_exec[0] {
                    return Err(error("V53 andn2 EXEC lacks saved-mask provenance"));
                }
                let pa = mask_pair_predicate[0]
                    .ok_or_else(|| error("V53 andn2 EXEC without predicate provenance"))?;
                let pb = match exec_predicate {
                    Some(p) => p,
                    None => ir.push(Some(offset), Op::Constant(0x3f800000)),
                };
                let one = ir.push(None, Op::Constant(0x3f800000));
                let nb = ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                        one,
                        pb,
                    ),
                );
                let combined = ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(xenora_decoder::VectorBinary::MinF32),
                        pa,
                        nb,
                    ),
                );
                exec_predicate = Some(combined);
                scc_value = None;
            }
            // V77-D: exec-derived mask save (observed s_andn2_b64
            // saved, exec, cmp_pair): the destination pair keeps no
            // scalar value (poisoned as data; consumed only by the
            // dst126 restore AND, which checks saved_exec provenance).
            Instruction::NativeMaskLogic {
                dst,
                src0,
                src1,
                op: 3,
            } if !exporting => {
                if synthetic || stage != Stage::Pixel {
                    return Err(error("V53 mask save requires pixel ABI"));
                }
                if dst > 104 || dst % 2 != 0 || (src0 != 126 && src1 != 126) {
                    return Err(error("V53 unsupported masklogic save shape"));
                }
                let d = usize::from(dst);
                if scalar_pending[d] || scalar_pending[d + 1] {
                    return Err(error("V53 masklogic save writes pending scalar"));
                }
                for r in d..d + 2 {
                    scalar_values[r] = None;
                    scalar_immediate[r] = None;
                    scalar_computed[r] = None;
                    scalar_unknown[r] = true;
                    live_slot[r] = None;
                    desc_consumed[r] = true;
                }
                live_texture[d] = None;
                saved_exec[d / 2] = true;
                if let Some(pred) = lane_vcc {
                    let one = ir.push(None, Op::Constant(0x3f800000));
                    mask_pair_predicate[d / 2] = Some(ir.push(
                        Some(offset),
                        Op::Binary(
                            Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                            one,
                            pred,
                        ),
                    ));
                }
            }
            // PHOENIX_V81_GENERIC_MASKLOGIC: aligned ordinary-pair logic
            // (s_and/s_or/s_xor/s_andn2_b64 on generic SGPR pairs; the
            // measured guest PS combines two saved-mask pairs with
            // s_or_b64 s[0:1], s[0:1], s[2:3]). Each half is a uniform
            // scalar ALU op over the bound halves. When both sources are
            // saved masks, the destination inherits the boolean
            // combination of their per-lane predicates (every producer
            // stores 0.0/1.0 floats), so a later EXEC restore or VCC move
            // keeps its proof; unbound saved-mask halves poison only the
            // data result, exactly as in the s_cselect_b64 arm. This is
            // ordinary scalar SSA work in the per-lane graphics lifter:
            // no separate native-wave (compute-dispatch) executor is
            // required or claimed.
            Instruction::NativeMaskLogic {
                dst,
                src0,
                src1,
                op,
            } if !exporting
                && dst <= 104
                && dst % 2 == 0
                && src0 <= 104
                && src0 % 2 == 0
                && src1 <= 104
                && src1 % 2 == 0 =>
            {
                let scalar_op = match op {
                    0 => xenora_decoder::ScalarAluOp::AndB32,
                    1 => xenora_decoder::ScalarAluOp::OrB32,
                    2 => xenora_decoder::ScalarAluOp::XorB32,
                    3 => xenora_decoder::ScalarAluOp::Andn2B32,
                    _ => return Err(error("generic masklogic opcode is unsupported")),
                };
                let d = usize::from(dst);
                if scalar_pending[d] || scalar_pending[d + 1] {
                    return Err(error("generic masklogic writes pending scalar"));
                }
                let mut poisoned = false;
                macro_rules! resolve_half {
                    ($r:expr) => {{
                        let r = usize::from($r);
                        if scalar_pending[r] {
                            return Err(error("generic masklogic reads pending SGPR"));
                        }
                        if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            poisoned = true;
                            ir.push(Some(offset), Op::Constant(0))
                        }
                    }};
                }
                let (a_lo, a_hi) = (resolve_half!(src0), resolve_half!(src0 + 1));
                let (b_lo, b_hi) = (resolve_half!(src1), resolve_half!(src1 + 1));
                let lo = ir.push(Some(offset), Op::ScalarAlu(scalar_op, a_lo, b_lo));
                let hi = ir.push(Some(offset), Op::ScalarAlu(scalar_op, a_hi, b_hi));
                for (reg, value) in [(d, lo), (d + 1, hi)] {
                    scalar_values[reg] = None;
                    scalar_immediate[reg] = None;
                    scalar_from_buffer[reg] = false;
                    scalar_pending[reg] = false;
                    live_slot[reg] = None;
                    live_texture[reg] = None;
                    desc_consumed[reg] = true;
                    if poisoned {
                        scalar_computed[reg] = None;
                        scalar_unknown[reg] = true;
                    } else {
                        scalar_computed[reg] = Some(value);
                        scalar_unknown[reg] = false;
                    }
                }
                // The hardware form also defines SCC from the pair
                // result; that uniform value is not modeled here, so any
                // later SCC consumer rejects as unbound instead of
                // reading a stale predicate.
                scc_value = None;
                if let (Some((saved0, pred0)), Some((saved1, pred1))) =
                    (masklogic_src0, masklogic_src1)
                {
                    if saved0 && saved1 {
                        saved_exec[d / 2] = true;
                        if let (Some(pa), Some(pb)) = (pred0, pred1) {
                            let combined = match op {
                                0 => ir.push(
                                    Some(offset),
                                    Op::Binary(
                                        Binary::Vector(xenora_decoder::VectorBinary::MinF32),
                                        pa,
                                        pb,
                                    ),
                                ),
                                1 => ir.push(
                                    Some(offset),
                                    Op::Binary(
                                        Binary::Vector(xenora_decoder::VectorBinary::MaxF32),
                                        pa,
                                        pb,
                                    ),
                                ),
                                2 => {
                                    let mx = ir.push(
                                        Some(offset),
                                        Op::Binary(
                                            Binary::Vector(xenora_decoder::VectorBinary::MaxF32),
                                            pa,
                                            pb,
                                        ),
                                    );
                                    let mn = ir.push(
                                        Some(offset),
                                        Op::Binary(
                                            Binary::Vector(xenora_decoder::VectorBinary::MinF32),
                                            pa,
                                            pb,
                                        ),
                                    );
                                    ir.push(
                                        Some(offset),
                                        Op::Binary(
                                            Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                                            mx,
                                            mn,
                                        ),
                                    )
                                }
                                _ => {
                                    let one = ir.push(None, Op::Constant(0x3f800000));
                                    let nb = ir.push(
                                        Some(offset),
                                        Op::Binary(
                                            Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                                            one,
                                            pb,
                                        ),
                                    );
                                    ir.push(
                                        Some(offset),
                                        Op::Binary(
                                            Binary::Vector(xenora_decoder::VectorBinary::MinF32),
                                            pa,
                                            nb,
                                        ),
                                    )
                                }
                            };
                            mask_pair_predicate[d / 2] = Some(combined);
                        }
                    }
                }
            }
            Instruction::NativeMaskPair { dst, src, wqm } if !exporting => {
                if synthetic || stage != Stage::Pixel {
                    return Err(error("V51 mask proof requires explicit pixel ABI"));
                }
                if wqm {
                    if dst != 126 || src != 126 || exec_expanded {
                        return Err(error("V51 unsupported WQM mask source"));
                    }
                    exec_expanded = true;
                } else if dst == 126 && src == 126 {
                    // s_mov_b64 exec, exec: no-op.
                } else if dst == 126 {
                    if src > 104 || src % 2 != 0 || !saved_exec[usize::from(src) / 2] {
                        return Err(error("V51 EXEC restore without original-mask proof"));
                    }
                    // While an EXEC predicate is pending the restore
                    // overwrites EXEC with the saved pair's predicate.
                    // A saved full-EXEC pair is stored by the save arm
                    // as the constant-1.0 predicate; restoring it
                    // clears the pending state back to full EXEC.
                    if exec_predicate.is_some() {
                        let saved_pred = mask_pair_predicate[usize::from(src) / 2]
                            .ok_or_else(|| {
                                error("V51 EXEC restore without predicate provenance")
                            })?;
                        exec_predicate =
                            match ir.values.get(saved_pred.0).map(|(_, op)| op) {
                                Some(Op::Constant(0x3f800000)) => None,
                                _ => Some(saved_pred),
                            };
                    }
                    exec_expanded = false;
                } else if src == 126 && !exec_expanded && dst <= 104 && dst % 2 == 0 {
                    let d = usize::from(dst);
                    // PHOENIX_V70_DESC_LIFETIME: reject only live spans --
                    // a quad whose descriptor was already consumed (its
                    // last consumer executed earlier in this stream) may
                    // be reused to save EXEC, exactly as the guest does.
                    // A span materialized only after the matching restore
                    // is likewise safe: the saved mask is consumed-equivalent
                    // dead by then in the guest's own scheduling.
                    let overlaps_live = |base: usize, n: usize| {
                        base < d + 2 && d < base + n && !(desc_consumed[d] && desc_consumed[d + 1])
                    };
                    let typed_live = abi
                        .scalar_buffers
                        .iter()
                        .any(|b| overlaps_live(usize::from(b.sgpr), 4))
                        || abi.texture_bindings.iter().any(|b| {
                            overlaps_live(usize::from(b.resource), 8)
                                || overlaps_live(usize::from(b.sampler), 4)
                        });
                    let materializes_before_restore = {
                        let mut found = false;
                        for n in &decoded[pc..] {
                            match n.instruction {
                                Instruction::NativeMaskPair {
                                    dst: 126,
                                    src: r,
                                    wqm: false,
                                } if r == dst => break,
                                // EXEC restore via AND with the saved pair.
                                Instruction::NativeMaskLogic {
                                    dst: 126,
                                    src0,
                                    src1,
                                    op: 0,
                                } if src0 == dst || src1 == dst => break,
                                Instruction::ScalarNop { cycles } if cycles & 0xf000 == 0x8000 => {
                                    let td = (cycles & 127) as usize;
                                    let tw = ((cycles >> 7) & 31) as usize;
                                    if td < d + 2 && d < td + tw {
                                        found = true;
                                        break;
                                    }
                                }
                                Instruction::ScalarPointerLoad { dst: td, .. }
                                | Instruction::ScalarBufferLoad { dst: td, .. }
                                | Instruction::NativeScalarPointerLoadReg { dst: td, .. }
                                    if usize::from(td) < d + 2 && d < usize::from(td) + 4 =>
                                {
                                    found = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        found
                    };
                    if scalar_pending[d..d + 2].iter().any(|p| *p)
                        || (typed_live && materializes_before_restore)
                    {
                        return Err(error("V51 saved EXEC overlaps pending or typed resource"));
                    }
                    saved_exec[d / 2] = true;
                    // The saved pair carries the current EXEC value:
                    // the pending predicate while one is outstanding,
                    // else the full-EXEC constant.
                    mask_pair_predicate[d / 2] = Some(match exec_predicate {
                        Some(p) => p,
                        None => ir.push(Some(offset), Op::Constant(0x3f800000)),
                    });
                    for r in d..d + 2 {
                        scalar_values[r] = None;
                        scalar_immediate[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_computed[r] = None;
                        desc_consumed[r] = true;
                    }
                } else if dst == 106 && !wqm {
                    // s_mov_b64 vcc, saved_pair: branch predicate becomes
                    // the predicate the saved pair carries.
                    if src == 126 {
                        lane_vcc = Some(ir.push(Some(offset), Op::Constant(0x3f800000)));
                    } else if src <= 104 && src % 2 == 0 {
                        lane_vcc =
                            Some(mask_pair_predicate[usize::from(src) / 2].ok_or_else(|| {
                                error("V51 mask pair to VCC without predicate provenance")
                            })?);
                    } else {
                        return Err(error("V51 unsupported mask pair to VCC"));
                    }
                } else if src == 106 && !exec_expanded && dst <= 104 && dst % 2 == 0 {
                    // s_mov_b64 saved, vcc: pair now carries lane_vcc.
                    let d = usize::from(dst);
                    let pred =
                        lane_vcc.ok_or_else(|| error("V51 mask pair save of unbound VCC"))?;
                    if scalar_pending[d..d + 2].iter().any(|p| *p) {
                        return Err(error("V51 saved VCC overlaps pending scalar"));
                    }
                    for r in d..d + 2 {
                        scalar_values[r] = None;
                        scalar_immediate[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_computed[r] = None;
                        desc_consumed[r] = true;
                    }
                    mask_pair_predicate[d / 2] = Some(pred);
                } else {
                    return Err(error("V51 unsupported mask pair in raster lowering"));
                }
            }
            Instruction::VectorUnaryVop3 { op, dst, src } if graphics_unary(op.base()) => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::Unary(op.base().lowering(), read(src)?)));
                uniform_vgpr[usize::from(dst)] = uniform_vgpr[usize::from(src)];
            }
            Instruction::VectorUnary { op, dst, src } if graphics_unary(op) => {
                // PHOENIX_FIRST_LIGHT_V32: existing unary helpers also accept explicit scalar operands.
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let source = match src {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("scalar load read before wait"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("unbound unary scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    VectorSource::Dpp(_) => {
                        return Err(error("graphics unary DPP requires wave execution"));
                    }
                };
                // PHOENIX_V70_READFIRSTLANE: scalar/immediate unary sources
                // (the guest converts a uniform scalar to a VGPR this way)
                // and copies of uniform VGPRs stay lane-uniform.
                uniform_vgpr[usize::from(dst)] = match src {
                    VectorSource::Register(r) => uniform_vgpr[usize::from(r)],
                    VectorSource::Scalar(_) | VectorSource::Immediate(_) => true,
                    VectorSource::Dpp(_) => false,
                };
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::Unary(op.lowering(), source)));
            }
            Instruction::VectorPackF16Vop3 {
                op: _,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(VectorBinary::PackB32F16),
                        read(src0)?,
                        read(src1)?,
                    ),
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorLdexpF16Vop3 {
                op: _,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(VectorBinary::LdexpF16),
                        read(src0)?,
                        read(src1)?,
                    ),
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorF16TernaryVop3 {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
                src2: VectorSource::Register(src2),
            } if true
                && matches!(
                    op,
                    VectorF16TernaryVop3Op::FmaF16
                        | VectorF16TernaryVop3Op::Min3F16
                        | VectorF16TernaryVop3Op::Max3F16
                        | VectorF16TernaryVop3Op::Med3F16
                ) =>
            {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let node = match op {
                    VectorF16TernaryVop3Op::Min3F16 => Op::F16Min3,
                    VectorF16TernaryVop3Op::Max3F16 => Op::F16Max3,
                    VectorF16TernaryVop3Op::Med3F16 => Op::F16Med3,
                    _ => Op::F16Fma,
                };
                let value = ir.push(Some(offset), node(read(src0)?, read(src1)?, read(src2)?));
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorF16AluVop3 {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let first = read(src0)?;
                let second = read(src1)?;
                let value = if op == VectorF16Vop3Op::FmacF16 {
                    let accumulator = read(dst)?;
                    ir.push(Some(offset), Op::F16Fma(first, second, accumulator))
                } else {
                    let VectorLowering::Binary(binary) = op.base().lowering() else {
                        return Err(error(
                            "VOP3 binary16 form with a lane condition is unsupported",
                        ));
                    };
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(binary), first, second),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedFloatVop3 {
                op:
                    op @ (VectorPackedOp::AddF16
                    | VectorPackedOp::MulF16
                    | VectorPackedOp::MinF16
                    | VectorPackedOp::MaxF16),
                dst,
                src0,
                src1,
                low_neg,
                high_neg,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedF16 {
                        op,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: None,
                        low_neg,
                        high_neg,
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedFloatTernaryVop3 {
                op: VectorPackedOp::FmaF16,
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedF16 {
                        op: VectorPackedOp::FmaF16,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: Some(read(src2)?),
                        low_neg,
                        high_neg,
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedVop3 {
                op,
                dst,
                src0,
                src1,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedInteger {
                        op,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: None,
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedMadVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedInteger {
                        op,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: Some(read(src2)?),
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedDotVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedDot(op, read(src0)?, read(src1)?, read(src2)?),
                );
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_V63_INTERPOLATION: Metal owns rasterizer parameter
            // storage. This opt-in maps only the observed implicit system SGPR
            // setup to the existing paired-varying path, not arbitrary M0 uses.
            Instruction::ScalarUnary {
                op: xenora_decoder::ScalarUnaryOp::MovB32,
                dst: 124,
                src: xenora_decoder::ScalarSource::Register(source @ (10 | 12 | 14)),
            } => {
                // V77-D: guest programs re-issue this M0 setup after EXEC
                // regions for later interpolation batches (maintainer PE
                // log: second move at 0xd4 after the merge at 0xd0). The
                // move itself produces no IR (Metal owns rasterizer
                // parameter storage), so repeats under the same source and
                // consumer checks are accepted; the once-only guard was
                // removed.
                if synthetic
                    || stage != Stage::Pixel
                    || !std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v| v == "1")
                {
                    return Err(error("V63 M0 requires explicit pixel interpolation ABI"));
                }
                // Temporal overlap only: descriptor quads that merely share
                // the source in the ABI but materialize later (timed transfers)
                // do not conflict with reading the entry system register
                // here; a currently-bound constant or pending load does.
                let source = usize::from(source);
                if scalar_values[source].is_some()
                    || scalar_immediate[source].is_some()
                    || scalar_computed[source].is_some()
                    || scalar_pending[source]
                {
                    return Err(error("V63 M0 source overlaps explicit user data"));
                }
                if !decoded[pc..].iter().any(|n| {
                    matches!(
                        n.instruction,
                        Instruction::Interpolate {
                            phase: InterpolationPhase::First,
                            coordinate: 0,
                            ..
                        } | Instruction::InterpolateMove {
                            parameter: 2,
                            attribute: 0..=7,
                            ..
                        }
                    )
                }) {
                    return Err(error("V63 M0 has no supported interpolation consumer"));
                }
            }
            // V88: EXEC_LO restore (`s_mov_b32 exec_lo, sN`) with no EXEC
            // branch consumer later in the stage. The per-lane SSA model
            // executes every lane unconditionally, so an unconsumed EXEC
            // write is a no-op here; a later EXEC branch keeps the honest
            // refusal via the branch's own unbound-EXEC errors.
            Instruction::ScalarUnary {
                op: xenora_decoder::ScalarUnaryOp::MovB32,
                dst: 124,
                src: xenora_decoder::ScalarSource::Register(source),
            } if source <= 105 => {
                if scalar_pending[usize::from(source)] {
                    return Err(error("V88 EXEC move reads pending SGPR"));
                }
                if decoded[pc + 1..].iter().any(|n| {
                    matches!(
                        n.instruction,
                        Instruction::BranchExecZero { .. }
                            | Instruction::BranchExecNonzero { .. }
                    )
                }) {
                    return Err(error("V88 EXEC move consumed by later EXEC branch"));
                }
            }
            Instruction::ScalarUnary {
                op: xenora_decoder::ScalarUnaryOp::MovB32,
                dst,
                src,
            } => {
                let d = usize::from(dst);
                if d > 105 || scalar_pending[d] {
                    return Err(error("V47 invalid or pending scalar MOV destination"));
                }
                let (value, immediate, from_buffer, computed, unknown) = match src {
                    xenora_decoder::ScalarSource::Immediate(bits) => {
                        (None, Some(bits), false, None, false)
                    }
                    xenora_decoder::ScalarSource::Register(src) if src <= 105 => {
                        let r = usize::from(src);
                        if scalar_pending[r] {
                            return Err(error("V47 scalar MOV reads pending SGPR"));
                        }
                        if scalar_values[r].is_none()
                            && scalar_immediate[r].is_none()
                            && scalar_computed[r].is_none()
                        {
                            // PHOENIX_V70_UNKNOWN_SCALAR: unbound entry word
                            // (compact-root/system register) copies as unknown.
                            (None, None, false, None, true)
                        } else {
                            (
                                scalar_values[r],
                                scalar_immediate[r],
                                scalar_from_buffer[r],
                                scalar_computed[r],
                                false,
                            )
                        }
                    }
                    _ => return Err(error("V47 scalar MOV special register is unsupported")),
                };
                scalar_values[d] = value;
                scalar_immediate[d] = immediate;
                scalar_from_buffer[d] = from_buffer;
                scalar_computed[d] = computed;
                scalar_unknown[d] = unknown;
            }
            // V88 (splash PS byte 0x4c): `s_movk_i32` materializes a sign-
            // extended 16-bit immediate; guest shaders use it to build the
            // first dword of an immediate sampler quad.
            Instruction::ScalarImmediate { op, dst, simm16 } => {
                let d = usize::from(dst);
                if d > 105 || scalar_pending[d] {
                    return Err(error("V88 scalar immediate invalid or pending destination"));
                }
                match op {
                    xenora_decoder::ScalarImmediateOp::MovkI32 => {
                        scalar_values[d] = None;
                        scalar_immediate[d] = Some(i32::from(simm16 as i16) as u32);
                        scalar_from_buffer[d] = false;
                        scalar_computed[d] = None;
                        scalar_unknown[d] = false;
                    }
                    _ => return Err(error("V88 scalar immediate op unsupported")),
                }
            }
            Instruction::ScalarCompare { op, src0, src1 } => {
                // V77-D SCC: 32-bit equality compares produce the SCC SSA
                // value consumed by s_cselect/s_cbranch_scc. Other compare
                // kinds invalidate SCC (their result is dead unless a later
                // SCC consumer rejects it as unbound, which is honest).
                if op.width() != 32 {
                    scc_value = None;
                } else {
                    let mut poisoned = false;
                    let mut operand =
                        |src: xenora_decoder::ScalarSource| -> Result<Value, CompileError> {
                            Ok(match src {
                                xenora_decoder::ScalarSource::Immediate(bits) => {
                                    ir.push(Some(offset), Op::Constant(bits))
                                }
                                xenora_decoder::ScalarSource::Register(r) if r <= 105 => {
                                    let r = usize::from(r);
                                    if scalar_pending[r] {
                                        return Err(error("scalar compare reads pending SGPR"));
                                    }
                                    if let Some(v) = scalar_computed[r] {
                                        v
                                    } else if let Some(bits) = scalar_immediate[r] {
                                        ir.push(Some(offset), Op::Constant(bits))
                                    } else if let Some((slot, word)) = scalar_values[r] {
                                        if scalar_from_buffer[r] {
                                            ir.push(Some(offset), Op::BufferLoad { slot, word })
                                        } else {
                                            ir.push(
                                                Some(offset),
                                                Op::UniformConstant { slot, word },
                                            )
                                        }
                                    } else {
                                        poisoned = true;
                                        ir.push(Some(offset), Op::Constant(0))
                                    }
                                }
                                _ => return Err(error("scalar compare unsupported source")),
                            })
                        };
                    let a = operand(src0)?;
                    let b = operand(src1)?;
                    if poisoned {
                        scc_value = None;
                    } else {
                        use xenora_decoder::ScalarCompareOp::*;
                        scc_value = match op {
                            CmpEqI32 | CmpEqU32 => {
                                Some(ir.push(Some(offset), Op::IntEquality(a, b)))
                            }
                            CmpLgI32 | CmpLgU32 => {
                                let eq = ir.push(Some(offset), Op::IntEquality(a, b));
                                let one = ir.push(None, Op::Constant(0x3f800000));
                                Some(ir.push(
                                    Some(offset),
                                    Op::Binary(
                                        Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                                        one,
                                        eq,
                                    ),
                                ))
                            }
                            _ => None,
                        };
                    }
                }
            }
            Instruction::ScalarAlu {
                op: xenora_decoder::ScalarAluOp::CselectB32,
                dst,
                src0,
                src1,
            } => {
                let d = usize::from(dst);
                if d > 105 || scalar_pending[d] {
                    return Err(error("s_cselect_b32 invalid or pending destination"));
                }
                let predicate =
                    scc_value.ok_or_else(|| error("s_cselect_b32 reads unbound SCC"))?;
                let mut poisoned = false;
                let mut operand =
                    |src: xenora_decoder::ScalarSource| -> Result<Value, CompileError> {
                        Ok(match src {
                            xenora_decoder::ScalarSource::Immediate(bits) => {
                                ir.push(Some(offset), Op::Constant(bits))
                            }
                            xenora_decoder::ScalarSource::Register(r) if r <= 105 => {
                                let r = usize::from(r);
                                if scalar_pending[r] {
                                    return Err(error("s_cselect_b32 reads pending SGPR"));
                                }
                                if let Some(v) = scalar_computed[r] {
                                    v
                                } else if let Some(bits) = scalar_immediate[r] {
                                    ir.push(Some(offset), Op::Constant(bits))
                                } else if let Some((slot, word)) = scalar_values[r] {
                                    if scalar_from_buffer[r] {
                                        ir.push(Some(offset), Op::BufferLoad { slot, word })
                                    } else {
                                        ir.push(Some(offset), Op::UniformConstant { slot, word })
                                    }
                                } else {
                                    poisoned = true;
                                    ir.push(Some(offset), Op::Constant(0))
                                }
                            }
                            _ => return Err(error("s_cselect_b32 unsupported source")),
                        })
                    };
                let a = operand(src0)?;
                let b = operand(src1)?;
                let value = ir.push(Some(offset), Op::LaneSelect(predicate, a, b));
                scalar_values[d] = None;
                scalar_immediate[d] = None;
                scalar_from_buffer[d] = false;
                scalar_pending[d] = false;
                if poisoned {
                    scalar_computed[d] = None;
                    scalar_unknown[d] = true;
                } else {
                    scalar_computed[d] = Some(value);
                    scalar_unknown[d] = false;
                }
            }
            Instruction::ScalarCselectB64 { dst, src0, src1 } => {
                let d = usize::from(dst);
                if d > 104 || d % 2 != 0 || scalar_pending[d] || scalar_pending[d + 1] {
                    return Err(error("s_cselect_b64 invalid or pending destination pair"));
                }
                let predicate =
                    scc_value.ok_or_else(|| error("s_cselect_b64 reads unbound SCC"))?;
                let mut poisoned = false;
                let mut exec_derived = false;
                // Resolve one SGPR half through the same bound-state rules
                // as the V65 scalar operand resolution.
                macro_rules! resolve_half {
                    ($r:expr) => {{
                        let r = usize::from($r);
                        if scalar_pending[r] {
                            return Err(error("s_cselect_b64 reads pending SGPR"));
                        }
                        if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            poisoned = true;
                            ir.push(Some(offset), Op::Constant(0))
                        }
                    }};
                }
                macro_rules! resolve_pair {
                    ($src:expr) => {{
                        match $src {
                            xenora_decoder::ScalarSource::Register(126) => {
                                exec_derived = true;
                                // Full EXEC pair outside divergent regions.
                                // The high half assumes wave64 (all-ones);
                                // wave32 programs consuming the high half
                                // through this select would observe ones
                                // instead of zero.
                                (
                                    ir.push(Some(offset), Op::Constant(0xffff_ffff)),
                                    ir.push(Some(offset), Op::Constant(0xffff_ffff)),
                                )
                            }
                            xenora_decoder::ScalarSource::Register(r) if r <= 104 && r % 2 == 0 => {
                                (resolve_half!(r), resolve_half!(r + 1))
                            }
                            xenora_decoder::ScalarSource::Immediate(bits) => (
                                ir.push(Some(offset), Op::Constant(bits)),
                                ir.push(Some(offset), Op::Constant(0)),
                            ),
                            _ => return Err(error("s_cselect_b64 unsupported pair source")),
                        }
                    }};
                }
                let (a_lo, a_hi) = resolve_pair!(src0);
                let (b_lo, b_hi) = resolve_pair!(src1);
                let lo = ir.push(Some(offset), Op::LaneSelect(predicate, a_lo, b_lo));
                let hi = ir.push(Some(offset), Op::LaneSelect(predicate, a_hi, b_hi));
                for (reg, value) in [(d, lo), (d + 1, hi)] {
                    scalar_values[reg] = None;
                    scalar_immediate[reg] = None;
                    scalar_from_buffer[reg] = false;
                    scalar_pending[reg] = false;
                    if poisoned {
                        scalar_computed[reg] = None;
                        scalar_unknown[reg] = true;
                    } else {
                        scalar_computed[reg] = Some(value);
                        scalar_unknown[reg] = false;
                    }
                }
                if exec_derived {
                    saved_exec[d / 2] = true;
                }
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } if super::phoenix_v65_scalar_op(op) => {
                let d = usize::from(dst);
                if d > 105 || scalar_pending[d] {
                    return Err(error("V65 invalid or pending scalar ALU destination"));
                }
                // PHOENIX_V70_UNKNOWN_SCALAR: ALU over an unknown entry word
                // stays unknown (dead pointer arithmetic); a dummy operand
                // keeps the SSA shape without inventing a value.
                let mut poisoned = false;
                let mut operand =
                    |src: xenora_decoder::ScalarSource| -> Result<Value, CompileError> {
                        Ok(match src {
                            xenora_decoder::ScalarSource::Immediate(bits) => {
                                ir.push(Some(offset), Op::Constant(bits))
                            }
                            xenora_decoder::ScalarSource::Register(r) if r <= 105 => {
                                let r = usize::from(r);
                                if scalar_pending[r] {
                                    return Err(error("V65 scalar ALU reads pending SGPR"));
                                }
                                if let Some(v) = scalar_computed[r] {
                                    v
                                } else if let Some(bits) = scalar_immediate[r] {
                                    ir.push(Some(offset), Op::Constant(bits))
                                } else if let Some((slot, word)) = scalar_values[r] {
                                    if scalar_from_buffer[r] {
                                        ir.push(Some(offset), Op::BufferLoad { slot, word })
                                    } else {
                                        ir.push(Some(offset), Op::UniformConstant { slot, word })
                                    }
                                } else {
                                    poisoned = true;
                                    ir.push(Some(offset), Op::Constant(0))
                                }
                            }
                            _ => return Err(error("V65 unsupported scalar ALU source")),
                        })
                    };
                let a = operand(src0)?;
                let b = operand(src1)?;
                let value = ir.push(Some(offset), Op::ScalarAlu(op, a, b));
                scalar_values[d] = None;
                scalar_immediate[d] = None;
                scalar_from_buffer[d] = false;
                if poisoned {
                    scalar_computed[d] = None;
                    scalar_unknown[d] = true;
                } else {
                    scalar_computed[d] = Some(value);
                    scalar_unknown[d] = false;
                }
                // SCC model (V77-D): ops whose SCC is the nonzero test of
                // the result produce a fresh SCC value; carry/overflow/
                // selected-source SCC definitions are not modeled and
                // invalidate SCC rather than leaving a stale value live.
                if op.writes_scc() {
                    use xenora_decoder::ScalarAluOp::*;
                    if poisoned
                        || matches!(
                            op,
                            AddU32
                                | SubU32
                                | AddcU32
                                | SubbU32
                                | AddI32
                                | SubI32
                                | MinI32
                                | MinU32
                                | MaxI32
                                | MaxU32
                                | Lshl1AddU32
                                | Lshl2AddU32
                                | Lshl3AddU32
                                | Lshl4AddU32
                        )
                    {
                        scc_value = None;
                    } else {
                        let zero = ir.push(None, Op::Constant(0));
                        let eq = ir.push(Some(offset), Op::IntEquality(value, zero));
                        let one = ir.push(None, Op::Constant(0x3f800000));
                        scc_value = Some(ir.push(
                            Some(offset),
                            Op::Binary(
                                Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                                one,
                                eq,
                            ),
                        ));
                    }
                }
            }
            Instruction::BufferLoad {
                data,
                index,
                resource,
                width: xenora_decoder::BufferLoadWidth::Dwordx4,
            } => {
                if synthetic || !abi.indexed_cbvs.contains(&resource) {
                    return Err(error("V60 indexed load requires typed CBV contract"));
                }
                if data > 252 || pixel_reserved(data) {
                    return Err(error("V60 invalid indexed load destination"));
                }
                let r = usize::from(resource);
                if r + 4 > 106
                    || scalar_values[r..r + 4].iter().any(Option::is_some)
                    || scalar_immediate[r..r + 4].iter().any(Option::is_some)
                    || scalar_computed[r..r + 4].iter().any(Option::is_some)
                    || scalar_pending[r..r + 4].iter().any(|p| *p)
                {
                    return Err(error("V60 CBV descriptor overwritten or pending"));
                }
                for r in r..r + 4 {
                    desc_consumed[r] = true;
                }
                let b = abi
                    .scalar_buffers
                    .iter()
                    .find(|b| b.sgpr == resource)
                    .ok_or_else(|| error("V60 missing CBV descriptor"))?;
                if !abi
                    .constant_buffers
                    .iter()
                    .any(|c| c.slot == b.slot && c.size == 65536)
                {
                    return Err(error("V60 missing full bounded CBV snapshot"));
                }
                let address = read(index)?;
                for component in 0..4u8 {
                    registers[usize::from(data + component)] = Some(ir.push(
                        Some(offset),
                        Op::IndexedCbvLoad {
                            slot: b.slot,
                            index: address,
                            component,
                        },
                    ));
                }
            }
            Instruction::ScalarBufferLoad {
                dst,
                resource,
                offset,
                soffset,
                dwords,
            } => {
                // PHOENIX_V70_DESC_LIFETIME: a timed tag may have rebound
                // this quad to a later slot; prefer the live materialization.
                let binding = live_slot[usize::from(resource)]
                    .and_then(|slot| abi.scalar_buffers.iter().find(|b| b.slot == slot && b.sgpr == resource))
                    .or_else(|| abi.scalar_buffers.iter().find(|binding| binding.sgpr == resource))
                    .ok_or_else(|| {
                        error("scalar buffer load uses an SGPR quad that the graphics ABI does not bind")
                    })?;
                let buffer = abi
                    .constant_buffers
                    .iter()
                    .find(|buffer| buffer.slot == binding.slot)
                    .ok_or(CompileError::GraphicsAbi {
                        reason: "scalar buffer names an undeclared constant buffer",
                    })?;
                let descriptor_base = usize::from(resource);
                if descriptor_base + 4 > scalar_values.len()
                    || scalar_values[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(Option::is_some)
                    || scalar_immediate[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(Option::is_some)
                    || scalar_computed[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(Option::is_some)
                    || scalar_pending[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(|v| *v)
                {
                    return Err(error("V46 scalar buffer descriptor overwritten or pending"));
                }
                for r in descriptor_base..descriptor_base + 4 {
                    desc_consumed[r] = true;
                }
                // Register-offset SMEM consumes a bounded draw-time CBV snapshot.
                // Do not interpret descriptor words as arbitrary guest pointers.
                if let Some(reg) = soffset {
                    if synthetic
                        || buffer.size != 65536
                        || offset % 4 != 0
                        || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                        || reg > 105
                        || u16::from(dst) + u16::from(dwords) > 106
                    {
                        return Err(error("V65 dynamic scalar CBV shape"));
                    }
                    let r = usize::from(reg);
                    if scalar_pending[r] {
                        return Err(error("V65 dynamic CBV offset pending"));
                    }
                    let address = if let Some(v) = scalar_computed[r] {
                        v
                    } else if let Some(bits) = scalar_immediate[r] {
                        ir.push(None, Op::Constant(bits))
                    } else if let Some((slot, word)) = scalar_values[r] {
                        if scalar_from_buffer[r] {
                            ir.push(None, Op::BufferLoad { slot, word })
                        } else {
                            ir.push(None, Op::UniformConstant { slot, word })
                        }
                    } else {
                        return Err(error("V65 dynamic CBV offset unbound"));
                    };
                    let first = usize::from(dst);
                    let end = first + usize::from(dwords);
                    if scalar_pending[first..end].iter().any(|p| *p) {
                        return Err(error("V65 overlapping pending dynamic CBV"));
                    }
                    for (i, d) in (first..end).enumerate() {
                        let displacement = offset
                            .checked_add(i as u32 * 4)
                            .ok_or_else(|| error("V65 CBV displacement overflow"))?;
                        scalar_computed[d] = Some(ir.push(
                            None,
                            Op::DynamicCbvWord {
                                slot: buffer.slot,
                                byte_offset: address,
                                displacement,
                            },
                        ));
                        scalar_values[d] = None;
                        scalar_immediate[d] = None;
                        scalar_from_buffer[d] = false;
                        scalar_pending[d] = true;
                    }
                    continue;
                }
                if offset % 4 != 0 || !matches!(dwords, 1 | 2 | 4 | 8 | 16) {
                    return Err(error("unaligned or invalid scalar buffer load"));
                }
                let first = offset / 4;
                let end = first
                    .checked_add(u32::from(dwords))
                    .ok_or_else(|| error("scalar buffer load offset overflows"))?;
                if end.saturating_mul(4) > buffer.size {
                    return Err(error(
                        "scalar buffer load exceeds the declared constant buffer",
                    ));
                }
                if u16::from(dst) + u16::from(dwords) > 256 {
                    return Err(error("scalar buffer load destination exceeds s255"));
                }
                for index in 0..usize::from(dwords) {
                    let word = first + index as u32;
                    let register = usize::from(dst) + index;
                    if scalar_pending[register] {
                        return Err(error("V47 overlapping pending scalar load"));
                    }
                    scalar_immediate[register] = None;
                    scalar_computed[register] = None;
                    scalar_unknown[register] = false;
                    scalar_values[register] = Some((buffer.slot, word));
                    scalar_from_buffer[register] = true;
                    scalar_pending[register] = true;
                }
            }
            Instruction::WaitScalarLoad | Instruction::NativeWaitCounts { lgkm: 0, .. } => {
                for pending in &mut scalar_pending {
                    *pending = false;
                }
            }
            Instruction::MoveB32 { dst, src } => {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let value = match src {
                    VectorSource::Register(register) => read(register)?,
                    VectorSource::Immediate(bits) if f32::from_bits(bits).is_finite() => {
                        ir.push(Some(offset), Op::Constant(bits))
                    }
                    VectorSource::Immediate(_) => {
                        return Err(error("graphics move requires finite FP32 bits"));
                    }
                    VectorSource::Scalar(register) => {
                        let register = usize::from(register);
                        if scalar_pending[register] {
                            return Err(error(
                                "scalar load result is read before s_waitcnt lgkmcnt(0)",
                            ));
                        }
                        if let Some(value) = scalar_computed[register] {
                            value
                        } else if let Some(bits) = scalar_immediate[register] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[register] else {
                                return Err(error(
                                    "source SGPR is not initialized by the graphics ABI",
                                ));
                            };
                            if scalar_from_buffer[register] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP-modified source is unsupported in MSL"));
                    }
                };
                // PHOENIX_V70_READFIRSTLANE: scalar/immediate moves and
                // copies of uniform VGPRs stay lane-uniform.
                uniform_vgpr[usize::from(dst)] = match src {
                    VectorSource::Register(r) => uniform_vgpr[usize::from(r)],
                    VectorSource::Scalar(_) | VectorSource::Immediate(_) => true,
                    VectorSource::Dpp(_) => false,
                };
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_V70_CNDMASK: v_cndmask_b32 dst, src0, src1 selects
            // per-lane on VCC: dst = VCC ? src1 : src0 (the operand order
            // proven by the native-wave witness and the VOP3 immediate
            // form). The predicate is the lane_vcc recorded by the
            // preceding vector compare; no compare, no select.
            Instruction::VectorAlu {
                op: xenora_decoder::VectorAluOp::CndmaskB32,
                dst,
                src0,
                src1,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let predicate = lane_vcc.ok_or_else(|| error("V70 cndmask reads unbound VCC"))?;
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V70 cndmask reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V70 cndmask reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V70 cndmask unsupported source")),
                };
                let b = read(src1)?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::LaneSelect(predicate, a, b)));
            }
            // V77-D: VOP3 (E64) form of the same select, with VGPR numeric
            // sources and the vcc_lo lane mask in SRC2 (decoder-enforced).
            // Operand order matches the proven E32 form above.
            Instruction::VectorCndmaskVop3 {
                dst,
                src0,
                src1,
                cond,
                ..
            } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let predicate = match cond {
                    xenora_decoder::CndmaskCondition::VccLo => {
                        lane_vcc.ok_or_else(|| error("V70 cndmask reads unbound VCC"))?
                    }
                    xenora_decoder::CndmaskCondition::ScalarPair(126) => {
                        // Full EXEC pair outside divergent regions (wave64
                        // halves; see the cselect arm for the caveat).
                        ir.push(Some(offset), Op::Constant(0x3f800000))
                    }
                    xenora_decoder::CndmaskCondition::ScalarPair(base) => {
                        // Uniform condition mask in an SGPR pair: predicate
                        // is (lo != 0) + (hi != 0) as a float sum.
                        let mut pair_poisoned = false;
                        let mut half = |r: u8, ir: &mut StageIr| -> Result<Value, CompileError> {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V70 cndmask reads pending scalar"));
                            }
                            if let Some(v) = scalar_computed[r] {
                                Ok(v)
                            } else if let Some(bits) = scalar_immediate[r] {
                                Ok(ir.push(Some(offset), Op::Constant(bits)))
                            } else if let Some((slot, word)) = scalar_values[r] {
                                if scalar_from_buffer[r] {
                                    Ok(ir.push(Some(offset), Op::BufferLoad { slot, word }))
                                } else {
                                    Ok(ir.push(Some(offset), Op::UniformConstant { slot, word }))
                                }
                            } else {
                                pair_poisoned = true;
                                Ok(ir.push(Some(offset), Op::Constant(0)))
                            }
                        };
                        let lo = half(base, &mut ir)?;
                        let hi = half(base + 1, &mut ir)?;
                        if pair_poisoned {
                            return Err(error("V70 cndmask reads unbound scalar condition pair"));
                        }
                        let zero = ir.push(None, Op::Constant(0));
                        let one = ir.push(None, Op::Constant(0x3f800000));
                        let eq_lo = ir.push(Some(offset), Op::IntEquality(lo, zero));
                        let nz_lo = ir.push(
                            Some(offset),
                            Op::Binary(
                                Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                                one,
                                eq_lo,
                            ),
                        );
                        let eq_hi = ir.push(Some(offset), Op::IntEquality(hi, zero));
                        let nz_hi = ir.push(
                            Some(offset),
                            Op::Binary(
                                Binary::Vector(xenora_decoder::VectorBinary::SubF32),
                                one,
                                eq_hi,
                            ),
                        );
                        ir.push(
                            Some(offset),
                            Op::Binary(
                                Binary::Vector(xenora_decoder::VectorBinary::AddF32),
                                nz_lo,
                                nz_hi,
                            ),
                        )
                    }
                };
                let resolve = |src: VectorSource,
                               ir: &mut StageIr|
                 -> Result<Value, CompileError> {
                    Ok(match src {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V70 cndmask reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V70 cndmask reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V70 cndmask unsupported source")),
                    })
                };
                let a = resolve(src0, &mut ir)?;
                let b = resolve(src1, &mut ir)?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::LaneSelect(predicate, a, b)));
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if true
                && matches!(op.lowering(), VectorLowering::Binary(operation) if operation.is_float()) =>
            {
                // Explicit graphics SSA has the same per-lane FP32 arithmetic
                // in both stages. Preserve synthetic ABI restrictions and the
                // reserved interpolation VGPRs in the fragment stage.
                if synthetic && stage != Stage::Vertex {
                    return Err(error(
                        "graphics binary32 arithmetic is supported in the vertex stage only",
                    ));
                }
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                if op.writes_vcc() {
                    return Err(error("V49 arithmetic writes wave state"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                // PHOENIX_FIRST_LIGHT_V13: checked floating register/constant sources.
                let first = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) if f32::from_bits(bits).is_finite() => {
                        ir.push(Some(offset), Op::Constant(bits))
                    }
                    VectorSource::Immediate(_) => {
                        return Err(error("nonfinite graphics inline FP32"));
                    }
                    VectorSource::Scalar(r) => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("scalar load read before wait"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("unbound scalar source"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP requires native wave execution"));
                    }
                };
                let second = read(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (second, first)
                } else {
                    (first, second)
                };
                let value = if matches!(
                    operation,
                    VectorBinary::MinF32 | VectorBinary::MaxF32 | VectorBinary::MulLegacyF32
                ) {
                    ir.push(Some(offset), Op::IntegerBinary(operation, left, right))
                } else {
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(operation), left, right),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_V33B_VOP3: the measured guest PS encodes v_add_f32
            // in VOP3 form (v5 = v5 + v5); it is the same per-lane FP32
            // binary operation as the VOP2 form above, with VGPR-only
            // sources and no modifiers.
            Instruction::VectorAluVop3 {
                op,
                dst,
                src0,
                src1,
            } if matches!(op.base().lowering(), VectorLowering::Binary(operation) if operation.is_float()) =>
            {
                if synthetic && stage != Stage::Vertex {
                    return Err(error(
                        "graphics binary32 arithmetic is supported in the vertex stage only",
                    ));
                }
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let base = op.base();
                if base.writes_vcc() {
                    return Err(error("V49 arithmetic writes wave state"));
                }
                let VectorLowering::Binary(operation) = base.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let (left, right) = if base.swaps_sources() {
                    (read(src1)?, read(src0)?)
                } else {
                    (read(src0)?, read(src1)?)
                };
                let value = if matches!(
                    operation,
                    VectorBinary::MinF32 | VectorBinary::MaxF32 | VectorBinary::MulLegacyF32
                ) {
                    ir.push(Some(offset), Op::IntegerBinary(operation, left, right))
                } else {
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(operation), left, right),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1,
            } if true
                && matches!(op.lowering(), VectorLowering::Binary(operation) if operation.is_f16()) =>
            {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let (left, right) = if op.swaps_sources() {
                    (read(src1)?, read(src0)?)
                } else {
                    (read(src0)?, read(src1)?)
                };
                let value = if operation.is_accumulator() {
                    let accumulator = read(dst)?;
                    ir.push(Some(offset), Op::F16Fma(left, right, accumulator))
                } else {
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(operation), left, right),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if matches!(
                op.lowering(),
                VectorLowering::Binary(VectorBinary::CvtPkrtzF16F32)
            ) =>
            {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let first = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V47 pack reads pending SGPR"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V47 pack reads unbound SGPR"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    VectorSource::Dpp(_) => return Err(error("V47 pack requires wave execution")),
                };
                let second = read(src1)?;
                let (l, r) = if op.swaps_sources() {
                    (second, first)
                } else {
                    (first, second)
                };
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32, l, r),
                ));
            }
            // PHOENIX_FIRST_LIGHT_V11: integer source classes retain their ABI.
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if true
                && matches!(op.lowering(), VectorLowering::Binary(operation) if !operation.is_float()
                    && !operation.is_f16()
                    && !operation.is_pkrtz()
                    && !operation.is_pack_f16()) =>
            {
                if pixel_reserved(dst) {
                    return Err(error(
                        "pixel input VGPRs 0-3 are reserved for interpolation",
                    ));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let source0 = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("scalar load read before wait"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("unbound scalar source"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    VectorSource::Dpp(_) => {
                        return Err(error("graphics DPP source requires wave execution"));
                    }
                };
                let source1 = read(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (source1, source0)
                } else {
                    (source0, source1)
                };
                let value = ir.push(Some(offset), Op::IntegerBinary(operation, left, right));
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_FIRST_LIGHT_V12: integer VOP3 with explicit SGPR sources.
            Instruction::VectorBinaryMixedVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    return Err(error("unsupported mixed integer operation"));
                };
                if operation.is_float() || operation.is_f16() {
                    return Err(error("not an integer VOP3"));
                }
                let mut operands = Vec::with_capacity(2);
                for source in [src0, src1] {
                    let value = match source {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("scalar load read before wait"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("unbound scalar source"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        VectorSource::Dpp(_) => {
                            return Err(error("DPP requires native wave execution"));
                        }
                    };
                    operands.push(value);
                }
                let value = ir.push(
                    Some(offset),
                    Op::IntegerBinary(operation, operands[0], operands[1]),
                );
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_FIRST_LIGHT_V31: integer VOP3 in both graphics stages.
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let (a, b, c) = (read(src0)?, read(src1)?, read(src2)?);
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::IntegerTernary(op.lowering(), a, b, c)));
            }
            Instruction::VectorIntegerMixedVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let mut operands = Vec::with_capacity(3);
                for source in [src0, src1, src2] {
                    let value = match source {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("scalar load read before wait"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("unbound scalar source"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        VectorSource::Dpp(_) => {
                            return Err(error("DPP requires native wave execution"));
                        }
                    };
                    operands.push(value);
                }
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::IntegerTernary(op.lowering(), operands[0], operands[1], operands[2]),
                ));
            }
            // PHOENIX_V59_LEGACY: route the existing typed DX9 multiply
            // through the established legacy semantics, not ordinary fmul.
            Instruction::VectorFloatAluVop3 {
                dst,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
                ..
            } if abs < 4 && neg < 4 => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let mut operands = Vec::with_capacity(2);
                for src in [src0, src1] {
                    let v = match src {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("legacy multiply reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("legacy multiply reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("legacy multiply unsupported source")),
                    };
                    operands.push(v);
                }
                let a = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[0], abs & 1 != 0, neg & 1 != 0),
                );
                let b = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[1], abs & 2 != 0, neg & 2 != 0),
                );
                let mut value = ir.push(
                    Some(offset),
                    Op::IntegerBinary(VectorBinary::MulLegacyF32, a, b),
                );
                if omod != 0 {
                    let scale = ir.push(
                        Some(offset),
                        Op::Constant([0.0f32, 2.0, 4.0, 0.5][omod as usize].to_bits()),
                    );
                    value = ir.push(
                        Some(offset),
                        Op::IntegerBinary(VectorBinary::MulF32, value, scale),
                    );
                }
                if clamp {
                    value = ir.push(Some(offset), Op::F32ClampUnit(value));
                }
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::NativeSqrtF32 { dst, src } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error(
                        "V70 sqrt requires explicit ABI and nonreserved destination",
                    ));
                }
                let a = match src {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V70 sqrt reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V70 sqrt reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V70 sqrt unsupported source")),
                };
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::F32Sqrt(a)));
            }
            Instruction::NativeRcpF32 { dst, src } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error(
                        "V54 reciprocal requires explicit ABI and nonreserved destination",
                    ));
                }
                let a = match src {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V54 reciprocal reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V54 reciprocal reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V54 reciprocal unsupported source")),
                };
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::F32Reciprocal(a)));
            }
            Instruction::NativeCosF32 { dst, src } | Instruction::NativeSinF32 { dst, src } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error(
                        "trig requires explicit ABI and nonreserved destination",
                    ));
                }
                let a = match src {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("trig reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("trig reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("trig unsupported source")),
                };
                let value = if matches!(instruction, Instruction::NativeCosF32 { .. }) {
                    ir.push(Some(offset), Op::F32Cos(a))
                } else {
                    ir.push(Some(offset), Op::F32Sin(a))
                };
                registers[usize::from(dst)] = Some(value);
            }
            // AMD v_exp_f32 is 2^x (exp2), lane-local like rcp/sqrt above.
            Instruction::NativeExpF32 { dst, src } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error("exp requires explicit ABI and nonreserved destination"));
                }
                let a = match src {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("exp reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("exp reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("exp unsupported source")),
                };
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::F32Exp2(a)));
            }
            // AMD v_log_f32 is log2(x), lane-local like exp2 above
            // (native_v15/native_wave64 both emit MSL log2).
            Instruction::NativeLogF32 { dst, src } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error("log requires explicit ABI and nonreserved destination"));
                }
                let a = match src {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("log reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("log reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("log unsupported source")),
                };
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::F32Log2(a)));
            }
            // PHOENIX_V70_READFIRSTLANE: v_readfirstlane_b32 sDst, src takes
            // lane 0's source value in every lane; the destination is an
            // SGPR, not a VGPR. In this per-lane lifter that is exactly the
            // identity copy when the source is proven lane-uniform
            // (scalar/immediate definition, or a uniform VGPR); a varying
            // VGPR source is rejected rather than approximated -- the wave
            // compilers execute the true cross-lane exchange.
            Instruction::NativeReadFirstLane { dst, src } => {
                let d = usize::from(dst);
                if d > 105 || scalar_pending[d] {
                    return Err(error(
                        "V70 readfirstlane invalid or pending scalar destination",
                    ));
                }
                let value = match src {
                    VectorSource::Register(r) => {
                        if !uniform_vgpr[usize::from(r)] {
                            return Err(error("V70 readfirstlane source VGPR is not lane-uniform"));
                        }
                        read(r)?
                    }
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V70 readfirstlane reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V70 readfirstlane reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V70 readfirstlane unsupported source")),
                };
                scalar_values[d] = None;
                scalar_immediate[d] = None;
                scalar_from_buffer[d] = false;
                scalar_computed[d] = Some(value);
                scalar_unknown[d] = false;
            }
            // V88: integer equality compares (`v_cmp_eq_u32`/`v_cmp_neq_u32`,
            // e.g. `v_cmp_eq_u32 vcc, -1, v11`) feed VCC exactly like the
            // float compares below, but compare as u32 bit patterns via
            // Op::IntEquality (float equality would mishandle NaN payloads
            // and signed zero in the operand bit patterns).
            Instruction::VectorCompare { op, src0, src1 }
                if matches!(
                    op,
                    xenora_decoder::VectorCompareOp::CmpEqU32
                        | xenora_decoder::VectorCompareOp::CmpNeU32
                ) =>
            {
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("compare reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("compare reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("unsupported compare source")),
                };
                let b = read(src1)?;
                let eq = ir.push(Some(offset), Op::IntEquality(a, b));
                lane_vcc = Some(if matches!(op, xenora_decoder::VectorCompareOp::CmpEqU32) {
                    eq
                } else {
                    let one = ir.push(None, Op::Constant(0x3f80_0000));
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::SubF32), one, eq),
                    )
                });
            }
            Instruction::VectorCompare { op, src0, src1 }
                if matches!(
                    op,
                    xenora_decoder::VectorCompareOp::CmpFF32
                        | xenora_decoder::VectorCompareOp::CmpLtF32
                        | xenora_decoder::VectorCompareOp::CmpEqF32
                        | xenora_decoder::VectorCompareOp::CmpGtF32
                        | xenora_decoder::VectorCompareOp::CmpLeF32
                        | xenora_decoder::VectorCompareOp::CmpGeF32
                        | xenora_decoder::VectorCompareOp::CmpLgF32
                        | xenora_decoder::VectorCompareOp::CmpNeqF32
                        | xenora_decoder::VectorCompareOp::CmpNgeF32
                        | xenora_decoder::VectorCompareOp::CmpNleF32
                        | xenora_decoder::VectorCompareOp::CmpNltF32
                        | xenora_decoder::VectorCompareOp::CmpNgtF32
                        | xenora_decoder::VectorCompareOp::CmpNlgF32
                        | xenora_decoder::VectorCompareOp::CmpOF32
                        | xenora_decoder::VectorCompareOp::CmpUF32
                ) =>
            {
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("compare reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("compare reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("unsupported compare source")),
                };
                let b = read(src1)?;
                lane_vcc = Some(ir.push(Some(offset), Op::F32Predicate(op, a, b)));
            }
            Instruction::NativeCndmaskImmediate { dst, src0, src1 } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let p = lane_vcc.ok_or_else(|| error("conditional mask reads unbound VCC"))?;
                let a = ir.push(Some(offset), Op::Constant(src0));
                let b = ir.push(Some(offset), Op::Constant(src1));
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::LaneSelect(p, a, b)));
            }

            // PHOENIX_V62_MIXED_F32: lane-local arithmetic, ordinary sources only.
            Instruction::NativeBinaryF32Vop3 {
                op,
                dst,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("V62 reserved pixel VGPR"));
                }
                if abs >= 4 || neg >= 4 {
                    return Err(error("V62 invalid modifiers"));
                }
                let base = op.base();
                let VectorLowering::Binary(operation) = base.lowering() else {
                    return Err(error("V62 not binary"));
                };
                if !matches!(
                    operation,
                    VectorBinary::AddF32
                        | VectorBinary::SubF32
                        | VectorBinary::MulF32
                        | VectorBinary::MinF32
                        | VectorBinary::MaxF32
                ) {
                    return Err(error("V62 not supported FP32"));
                }
                let mut operands = Vec::with_capacity(2);
                for src in [src0, src1] {
                    let v = match src {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V62 reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V62 reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V62 unsupported source")),
                    };
                    operands.push(v);
                }
                // ABS then NEG affect raw binary32 bits, including signed zero.
                let a = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[0], abs & 1 != 0, neg & 1 != 0),
                );
                let b = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[1], abs & 2 != 0, neg & 2 != 0),
                );
                let (a, b) = if base.swaps_sources() { (b, a) } else { (a, b) };
                let mut value = ir.push(Some(offset), Op::IntegerBinary(operation, a, b));
                if omod != 0 {
                    let scale = ir.push(
                        Some(offset),
                        Op::Constant([0.0f32, 2.0, 4.0, 0.5][omod as usize].to_bits()),
                    );
                    value = ir.push(
                        Some(offset),
                        Op::IntegerBinary(VectorBinary::MulF32, value, scale),
                    );
                }
                if clamp {
                    value = ir.push(Some(offset), Op::F32ClampUnit(value));
                }
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::NativeFmaF32 {
                dst,
                sources,
                abs,
                neg,
                omod,
                clamp,
            } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error(
                        "V50 FMA requires explicit ABI and nonreserved destination",
                    ));
                }
                let mut operands = Vec::with_capacity(3);
                for source in sources {
                    let value = match source {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V50 FMA reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V50 FMA reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V50 FMA unsupported source")),
                    };
                    operands.push(value);
                }
                let mut value = ir.push(
                    Some(offset),
                    Op::F32Fma(operands[0], operands[1], operands[2], abs, neg),
                );
                if omod != 0 {
                    let scale = ir.push(
                        Some(offset),
                        Op::Constant([0.0f32, 2.0, 4.0, 0.5][omod as usize].to_bits()),
                    );
                    value = ir.push(
                        Some(offset),
                        Op::IntegerBinary(VectorBinary::MulF32, value, scale),
                    );
                }
                if clamp {
                    value = ir.push(Some(offset), Op::F32ClampUnit(value));
                }
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::NativeFmacF32 {
                dst,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
            } => {
                if synthetic || pixel_reserved(dst) {
                    return Err(error(
                        "V50 FMAC requires explicit ABI and nonreserved destination",
                    ));
                }
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V50 FMAC reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V50 FMAC reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V50 FMAC unsupported source")),
                };
                let b = match src1 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V50 FMAC reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V50 FMAC reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V50 FMAC unsupported source")),
                };
                let c = read(dst)?;
                let mut value = ir.push(Some(offset), Op::F32Fma(a, b, c, abs, neg));
                if omod != 0 {
                    let scale = ir.push(
                        Some(offset),
                        Op::Constant([0.0f32, 2.0, 4.0, 0.5][omod as usize].to_bits()),
                    );
                    value = ir.push(
                        Some(offset),
                        Op::IntegerBinary(VectorBinary::MulF32, value, scale),
                    );
                }
                if clamp {
                    value = ir.push(Some(offset), Op::F32ClampUnit(value));
                }
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::NativeFloatTriple { dst, sources, mode } => {
                if synthetic || pixel_reserved(dst) || mode > 2 {
                    return Err(error("V51 triple ABI"));
                }
                let a = read(sources[0])?;
                let b = read(sources[1])?;
                let c = read(sources[2])?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::F32Triple(a, b, c, mode, 0, 0)));
            }
            Instruction::NativeFloatTripleMixed {
                dst,
                sources,
                mode,
                abs,
                neg,
            } => {
                if synthetic || pixel_reserved(dst) || mode > 2 {
                    return Err(error("V51 triple ABI"));
                }
                let mut values = Vec::with_capacity(3);
                for source in sources {
                    let value = match source {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V51 triple pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V51 triple unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V51 triple source")),
                    };
                    values.push(value);
                }
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::F32Triple(values[0], values[1], values[2], mode, abs, neg),
                ));
            }
            // Flat single-phase parameter read: v_interp_mov_f32 with the
            // P0 selector (parameter 2; display names p10/p20/p0 index by
            // selector 0/1/2) loads the base parameter value directly,
            // with no I/J pairing. P0 is the first vertex's value (the
            // provoking vertex), so this maps to flat interpolation of
            // that attribute; decode.rs selects the Metal `flat`
            // qualifier for attributes read only this way. The P10/P20
            // delta selectors stay refused below: they are terms of a
            // computed barycentric interpolation, not flat values.
            Instruction::InterpolateMove {
                dst,
                parameter: 2,
                attribute: attribute @ 0..=7,
                component,
            } if stage == Stage::Pixel && (dst >= 2 || !pixel_reserved(dst)) && !exporting => {
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::Interpolate(attribute, component)));
            }
            Instruction::InterpolateMove { .. } => {
                return Err(error("primitive parameter coefficients are not yet bound"));
            }
            // V27: explicit raw pointer binding. The host resolves its live
            // root and supplies the shader-derived byte extent before draw.
            // Do not treat a pointer overwritten by a scalar load as the root.
            Instruction::ScalarPointerLoad {
                dst,
                base,
                offset: byte_offset,
                dwords,
            } => {
                let b = usize::from(base);
                let d = usize::from(dst);
                let n = usize::from(dwords);
                if b % 2 != 0
                    || b + 2 > 106
                    || d + n > 106
                    || byte_offset % 4 != 0
                    || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                {
                    return Err(error("invalid V27 raw scalar pointer load"));
                }
                if scalar_values[b..b + 2].iter().any(Option::is_some)
                    || scalar_immediate[b..b + 2].iter().any(Option::is_some)
                    || scalar_computed[b..b + 2].iter().any(Option::is_some)
                    || scalar_pending[b..b + 2].iter().any(|v| *v)
                {
                    return Err(error("raw pointer has been overwritten"));
                }
                let binding = abi
                    .scalar_buffers
                    .iter()
                    .find(|binding| binding.sgpr == base)
                    .ok_or_else(|| error("raw pointer has no explicit ABI binding"))?;
                let buffer = abi
                    .constant_buffers
                    .iter()
                    .find(|buffer| buffer.slot == binding.slot)
                    .ok_or(CompileError::GraphicsAbi {
                        reason: "raw pointer buffer missing",
                    })?;
                let end = byte_offset
                    .checked_add(u32::from(dwords) * 4)
                    .ok_or_else(|| error("raw pointer load overflows"))?;
                if end > buffer.size {
                    return Err(error("raw pointer load outside declared buffer"));
                }
                for i in 0..n {
                    if scalar_pending[d + i] {
                        return Err(error("overlapping pending scalar load"));
                    }
                }
                for i in 0..n {
                    scalar_immediate[d + i] = None;
                    scalar_computed[d + i] = None;
                    scalar_unknown[d + i] = false;
                    scalar_values[d + i] = Some((binding.slot, byte_offset / 4 + i as u32));
                    scalar_from_buffer[d + i] = true;
                    scalar_pending[d + i] = true;
                }
            }
            // PHOENIX_V66_DYNAMIC_SMEM: register-offset load through an entry
            // root pointer. The host binds the live root as a 64 KiB window
            // holding only the guest resource's real bytes; each destination
            // SGPR becomes `window[base + soffset + offset + 4i]`, evaluated
            // with the runtime value of `soffset`. No pointer chasing.
            Instruction::NativeScalarPointerLoadReg {
                dst,
                base,
                offset: byte_offset,
                soffset,
                dwords,
            } => {
                let b = usize::from(base);
                let d = usize::from(dst);
                let n = usize::from(dwords);
                if synthetic
                    || b % 2 != 0
                    || b + 2 > 106
                    || d + n > 106
                    || soffset > 105
                    || byte_offset % 4 != 0
                    || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                {
                    return Err(error("invalid V66 dynamic scalar pointer load"));
                }
                if scalar_values[b..b + 2].iter().any(Option::is_some)
                    || scalar_immediate[b..b + 2].iter().any(Option::is_some)
                    || scalar_computed[b..b + 2].iter().any(Option::is_some)
                    || scalar_pending[b..b + 2].iter().any(|v| *v)
                {
                    return Err(error("V66 dynamic pointer has been overwritten"));
                }
                let binding = abi
                    .scalar_buffers
                    .iter()
                    .find(|binding| binding.sgpr == base)
                    .ok_or_else(|| error("V66 dynamic pointer has no explicit ABI binding"))?;
                let buffer = abi
                    .constant_buffers
                    .iter()
                    .find(|buffer| buffer.slot == binding.slot)
                    .ok_or(CompileError::GraphicsAbi {
                        reason: "V66 dynamic pointer buffer missing",
                    })?;
                if buffer.size != 65536 {
                    return Err(error("V66 dynamic pointer requires a 64 KiB root window"));
                }
                let r = usize::from(soffset);
                if scalar_pending[r] {
                    return Err(error("V66 dynamic pointer offset pending"));
                }
                let address = if let Some(v) = scalar_computed[r] {
                    v
                } else if let Some(bits) = scalar_immediate[r] {
                    ir.push(Some(offset), Op::Constant(bits))
                } else if let Some((slot, word)) = scalar_values[r] {
                    if scalar_from_buffer[r] {
                        ir.push(Some(offset), Op::BufferLoad { slot, word })
                    } else {
                        ir.push(Some(offset), Op::UniformConstant { slot, word })
                    }
                } else {
                    return Err(error("V66 dynamic pointer offset unbound"));
                };
                if scalar_pending[d..d + n].iter().any(|p| *p) {
                    return Err(error("overlapping pending scalar load"));
                }
                for i in 0..n {
                    let displacement = byte_offset
                        .checked_add(i as u32 * 4)
                        .ok_or_else(|| error("V66 displacement overflow"))?;
                    scalar_computed[d + i] = Some(ir.push(
                        Some(offset),
                        Op::DynamicCbvWord {
                            slot: binding.slot,
                            byte_offset: address,
                            displacement,
                        },
                    ));
                    scalar_values[d + i] = None;
                    scalar_immediate[d + i] = None;
                    scalar_unknown[d + i] = false;
                    scalar_from_buffer[d + i] = false;
                    scalar_pending[d + i] = true;
                }
            }
            // PHOENIX_V70_INTERPOLATION: phase lifetimes, not adjacency.
            // A first phase records its (attribute, component) against the
            // destination; the matching second phase completes it. Programs
            // may batch several first phases, interleave independent work,
            // and schedule second phases afterwards. Loop-top guards reject
            // intervening writes to a pending destination and the read
            // closure rejects reads of a pending register. The intermediate
            // value is never observable independently. Exception
            // (V77D_DEAD_INTERP_SCRATCH): a first phase proven dead at its
            // definition is dropped at its overwriting instruction.
            Instruction::Interpolate {
                phase: InterpolationPhase::First,
                dst,
                coordinate: 0,
                attribute: attribute @ 0..=7,
                component,
            } if stage == Stage::Pixel && (dst >= 2 || !pixel_reserved(dst)) && !exporting => {
                if pending_interp[usize::from(dst)].get().is_some() {
                    return Err(error(
                        "interpolation first phase repeated before second phase",
                    ));
                }
                // V77D_DEAD_INTERP_SCRATCH: prove the partial result dead
                // before recording it. Scan forward in the decoded
                // stream: the destination must be overwritten before
                // any read of it, any interpolation phase naming it,
                // any branch, any loop header, and program end, with
                // every intervening instruction's read set modeled by
                // phoenix_v70_vgpr_reads. Full EXEC at the phase and no
                // loop at the phase: inside a divergent frame the merge
                // would blend the overwrite with the pre-phase SSA
                // value, not with the hardware partial, and a loop
                // header would make the overwrite conditional on entry
                // phis. When proven, the loop-top guard drops the
                // pending entry at that overwrite; the partial was
                // never read (the read closure refuses pending reads),
                // so dropping it is unobservable. When not proven, the
                // entry stays strictly pending as before.
                let dead_scratch = exec_frames.is_empty() && loop_stack.is_empty() && {
                    let mut dead = false;
                    for node in &decoded[pc..] {
                        match node.instruction {
                            Instruction::Interpolate { dst: d, .. } if d == dst => break,
                            Instruction::Branch { .. }
                            | Instruction::BranchVccZero { .. }
                            | Instruction::BranchVccNonzero { .. }
                            | Instruction::BranchExecZero { .. }
                            | Instruction::BranchExecNonzero { .. }
                            | Instruction::BranchSccZero { .. }
                            | Instruction::BranchSccNonzero { .. }
                            | Instruction::EndProgram => break,
                            _ => {}
                        }
                        if loop_backedge.contains_key(&node.offset) {
                            break;
                        }
                        let (reads, complete) = phoenix_v70_vgpr_reads(node.instruction);
                        if !complete || reads.contains(&dst) {
                            break;
                        }
                        if let Some((wdst, span)) = phoenix_v70_vgpr_write_span(node.instruction) {
                            // Only a modeled write span proves a full
                            // overwrite; the catch-all span is not
                            // evidence about this destination.
                            if span >= 256 {
                                break;
                            }
                            let end = u16::from(wdst).saturating_add(span).min(256);
                            if u16::from(dst) >= u16::from(wdst) && u16::from(dst) < end {
                                dead = true;
                                break;
                            }
                        }
                    }
                    dead
                };
                pending_interp[usize::from(dst)].set(Some((attribute, component, dead_scratch)));
            }
            Instruction::Interpolate {
                phase: InterpolationPhase::Second,
                dst,
                coordinate: 1,
                attribute: attribute @ 0..=7,
                component,
            } if stage == Stage::Pixel && (dst >= 2 || !pixel_reserved(dst)) && !exporting => {
                match pending_interp[usize::from(dst)].get() {
                    Some((pending_attribute, pending_component, _))
                        if pending_attribute == attribute && pending_component == component =>
                    {
                        pending_interp[usize::from(dst)].set(None);
                    }
                    _ => {
                        return Err(error(
                            "interpolation second phase without matching first phase",
                        ));
                    }
                }
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::Interpolate(attribute, component)));
            }
            // PHOENIX_V70_IMAGE_LOAD: MIMG image_load reads integer texels
            // through the resource quad with no sampler. The ABI binding is
            // found by resource SGPR; the quad must be untouched (a timed
            // transfer tag may materialize it before the wait, exactly as
            // for sampled resources).
            Instruction::ImageLoad {
                dst,
                coord,
                resource,
                dmask,
                array_coord,
                tfe,
            } if stage == Stage::Pixel
                && (dst >= 2
                    || !pixel_span_reserved(dst, dmask.count_ones() as u16 + u16::from(tfe)))
                && !exporting =>
            {
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource)
                    .ok_or_else(|| {
                        error("image_load resource is not mapped by the graphics ABI")
                    })?;
                let base = usize::from(resource);
                if base + 8 > scalar_values.len()
                    || scalar_values[base..base + 8].iter().any(Option::is_some)
                    || scalar_immediate[base..base + 8].iter().any(Option::is_some)
                    || scalar_computed[base..base + 8].iter().any(Option::is_some)
                    || scalar_pending[base..base + 8].iter().any(|v| *v)
                {
                    return Err(error("V70 image_load descriptor overwritten or pending"));
                }
                for r in base..base + 8 {
                    desc_consumed[r] = true;
                }
                if !(1..=15).contains(&dmask) {
                    return Err(error("image_load requires a nonempty RGBA mask"));
                }
                let u = read(coord)?;
                let v = read(coord.wrapping_add(1))?;
                // PHOENIX_V70_DIM5_ARRAY: third coordinate is the array
                // index for DIM=5 loads; TFE appends a fail-flag VGPR.
                let slice = array_coord.map(|z| read(z)).transpose()?;
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let texel = ir.push(
                    Some(offset),
                    Op::TexelLoad {
                        u,
                        v,
                        slice,
                        texture_index,
                    },
                );
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)
                    ..=usize::from(dst).saturating_add((dmask.count_ones() - 1) as usize)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register = Some(ir.push(
                        Some(offset),
                        Op::SampleChannel {
                            sample: texel,
                            component,
                        },
                    ));
                }
                if tfe {
                    let flag = ir.push(
                        Some(offset),
                        Op::TexelLoadFail {
                            u,
                            v,
                            slice: slice.expect("TFE implies DIM5 array form"),
                            texture_index,
                        },
                    );
                    let slot = usize::from(dst) + dmask.count_ones() as usize;
                    registers[slot] = Some(flag);
                }
            }
            Instruction::ImageSampleLz {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Instruction::ImageSampleL {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } if stage == Stage::Pixel
                && (dst >= 2 || !pixel_span_reserved(dst, dmask.count_ones() as u16))
                && !exporting =>
            {
                // The ABI maps the resource and sampler register pair to the
                // Metal texture and sampler slots. The synthetic ABI keeps the
                // historical s[0:7]/s[8:11] -> texture 0/sampler 0 mapping.
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource && binding.sampler == sampler)
                    .ok_or_else(|| {
                        if synthetic {
                            error(
                                "sampling outside synthetic resource binding ABI s[0:7] and s[8:11]",
                            )
                        } else {
                            error("sampling register pair is not mapped by the graphics ABI")
                        }
                    })?;
                // No mutable/raw descriptor register is silently treated as an
                // unchanged Metal texture binding.
                for (base, count) in [
                    (usize::from(resource), 8usize),
                    (usize::from(sampler), 4usize),
                ] {
                    if base + count > scalar_values.len() {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    // PHOENIX_XBOX_IMMEDIATE_SAMPLER: a sampler quad (count
                    // 4) whose dwords are all proven immediates at this
                    // point — s_mov_b32/s_movk writes in this shader, with
                    // no computed or pending state — is consumed as
                    // immediate sampler words, not refused as an overwritten
                    // descriptor. The resource span keeps the strict check.
                    let immediate_sampler = count == 4
                        && (base..base + count).all(|r| scalar_immediate[r].is_some())
                        && (base..base + count).all(|r| {
                            scalar_values[r].is_none()
                                && scalar_computed[r].is_none()
                                && !scalar_pending[r]
                        });
                    if !immediate_sampler
                        && (scalar_values[base..base + count]
                            .iter()
                            .any(Option::is_some)
                            || scalar_immediate[base..base + count]
                                .iter()
                                .any(Option::is_some)
                            || scalar_computed[base..base + count]
                                .iter()
                                .any(Option::is_some)
                            || scalar_pending[base..base + count].iter().any(|v| *v))
                    {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    for r in base..base + count {
                        desc_consumed[r] = true;
                    }
                }
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let sampler_index = binding.sampler_index;
                let coord_end = coord
                    .checked_add(1)
                    .ok_or_else(|| error("image sample coordinate pair exceeds v255"))?;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u = read(coord)?;
                let v = read(coord_end)?;
                let lod = if matches!(instruction, Instruction::ImageSampleL { .. }) {
                    let register = coord
                        .checked_add(2)
                        .ok_or_else(|| error("image sample coordinate triple exceeds v255"))?;
                    Some(read(register)?)
                } else {
                    None
                };
                let sample = ir.push(
                    Some(offset),
                    Op::Sample2d {
                        lod,
                        u,
                        v,
                        texture_index,
                        sampler_index,
                    },
                );
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register =
                        Some(ir.push(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            Instruction::NativeImageSample2d {
                dst,
                coords,
                resource,
                sampler,
                dmask,
            } if stage == Stage::Pixel
                && (dst >= 2 || !pixel_span_reserved(dst, dmask.count_ones() as u16))
                && !exporting =>
            {
                // The ABI maps the resource and sampler register pair to the
                // Metal texture and sampler slots. The synthetic ABI keeps the
                // historical s[0:7]/s[8:11] -> texture 0/sampler 0 mapping.
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource && binding.sampler == sampler)
                    .ok_or_else(|| {
                        if synthetic {
                            error(
                                "sampling outside synthetic resource binding ABI s[0:7] and s[8:11]",
                            )
                        } else {
                            error("sampling register pair is not mapped by the graphics ABI")
                        }
                    })?;
                // No mutable/raw descriptor register is silently treated as an
                // unchanged Metal texture binding.
                for (base, count) in [
                    (usize::from(resource), 8usize),
                    (usize::from(sampler), 4usize),
                ] {
                    if base + count > scalar_values.len() {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    // PHOENIX_XBOX_IMMEDIATE_SAMPLER: a sampler quad (count
                    // 4) whose dwords are all proven immediates at this
                    // point — s_mov_b32/s_movk writes in this shader, with
                    // no computed or pending state — is consumed as
                    // immediate sampler words, not refused as an overwritten
                    // descriptor. The resource span keeps the strict check.
                    let immediate_sampler = count == 4
                        && (base..base + count).all(|r| scalar_immediate[r].is_some())
                        && (base..base + count).all(|r| {
                            scalar_values[r].is_none()
                                && scalar_computed[r].is_none()
                                && !scalar_pending[r]
                        });
                    if !immediate_sampler
                        && (scalar_values[base..base + count]
                            .iter()
                            .any(Option::is_some)
                            || scalar_immediate[base..base + count]
                                .iter()
                                .any(Option::is_some)
                            || scalar_computed[base..base + count]
                                .iter()
                                .any(Option::is_some)
                            || scalar_pending[base..base + count].iter().any(|v| *v))
                    {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    for r in base..base + count {
                        desc_consumed[r] = true;
                    }
                }
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let sampler_index = binding.sampler_index;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u = read(coords[0])?;
                let v = read(coords[1])?;
                let sample = ir.push(
                    Some(offset),
                    Op::Sample2dImplicit {
                        u,
                        v,
                        texture_index,
                        sampler_index,
                    },
                );
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register =
                        Some(ir.push(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            Instruction::NativeImageSample2dArray {
                dst,
                coords,
                resource,
                sampler,
                dmask,
            } if stage == Stage::Pixel
                && (dst >= 2 || !pixel_span_reserved(dst, dmask.count_ones() as u16))
                && !exporting =>
            {
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource && binding.sampler == sampler)
                    .ok_or_else(|| {
                        error("array sampling register pair is not mapped by the graphics ABI")
                    })?;
                for (base, count) in [
                    (usize::from(resource), 8usize),
                    (usize::from(sampler), 4usize),
                ] {
                    if base + count > scalar_values.len() {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    // PHOENIX_XBOX_IMMEDIATE_SAMPLER: a sampler quad (count
                    // 4) whose dwords are all proven immediates at this
                    // point — s_mov_b32/s_movk writes in this shader, with
                    // no computed or pending state — is consumed as
                    // immediate sampler words, not refused as an overwritten
                    // descriptor. The resource span keeps the strict check.
                    let immediate_sampler = count == 4
                        && (base..base + count).all(|r| scalar_immediate[r].is_some())
                        && (base..base + count).all(|r| {
                            scalar_values[r].is_none()
                                && scalar_computed[r].is_none()
                                && !scalar_pending[r]
                        });
                    if !immediate_sampler
                        && (scalar_values[base..base + count]
                            .iter()
                            .any(Option::is_some)
                            || scalar_immediate[base..base + count]
                                .iter()
                                .any(Option::is_some)
                            || scalar_computed[base..base + count]
                                .iter()
                                .any(Option::is_some)
                            || scalar_pending[base..base + count].iter().any(|v| *v))
                    {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    for r in base..base + count {
                        desc_consumed[r] = true;
                    }
                }
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let sampler_index = binding.sampler_index;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u = read(coords[0])?;
                let v = read(coords[1])?;
                let array = read(coords[2])?;
                let sample = ir.push(
                    Some(offset),
                    Op::Sample2dArray {
                        u,
                        v,
                        array,
                        texture_index,
                        sampler_index,
                    },
                );
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register =
                        Some(ir.push(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            // PHOENIX_V41_PACKED_EXPORT: lower the documented full RGBA
            // packed binary16 color export in the ordinary graphics compiler.
            Instruction::NativeCompressedExport {
                target,
                sources,
                done,
                valid_mask,
            } => {
                if !exec_frames.is_empty() {
                    return Err(error(
                        "V70 export inside a divergent EXEC region is unsupported",
                    ));
                }
                if stage != Stage::Pixel || usize::from(target) >= ir.colors.len() || !valid_mask {
                    return Err(error("invalid packed color export"));
                }
                if ir.colors[usize::from(target)].is_some() {
                    return Err(error("export target is written more than once"));
                }
                let rg = read(sources[0])?;
                let ba = read(sources[1])?;
                let values = [
                    ir.push(Some(offset), Op::ExportHalf(rg, false)),
                    ir.push(Some(offset), Op::ExportHalf(rg, true)),
                    ir.push(Some(offset), Op::ExportHalf(ba, false)),
                    ir.push(Some(offset), Op::ExportHalf(ba, true)),
                ];
                ir.colors[usize::from(target)] = Some(Export {
                    offset,
                    values,
                    done,
                });
                exporting = true;
            }
            Instruction::Export {
                target,
                sources: [a, b, c, d],
            } => {
                if !exec_frames.is_empty() {
                    return Err(error(
                        "V70 export inside a divergent EXEC region is unsupported",
                    ));
                }
                let slot = match (stage, target) {
                    (Stage::Vertex, ExportTarget::Position0) => &mut ir.position,
                    (Stage::Vertex, ExportTarget::Parameter(index)) => {
                        &mut ir.parameters[usize::from(index)]
                    }
                    (Stage::Pixel, ExportTarget::RenderTarget { index, .. }) => {
                        &mut ir.colors[usize::from(index)]
                    }
                    (Stage::Pixel, ExportTarget::Depth { .. }) => &mut ir.depth,
                    _ => return Err(error("export target is invalid for this stage")),
                };
                if slot.is_some() {
                    return Err(error("export target is written more than once"));
                }
                *slot = Some(Export {
                    offset,
                    values: [read(a)?, read(b)?, read(c)?, read(d)?],
                    done: matches!(
                        target,
                        ExportTarget::Position0
                            | ExportTarget::RenderTarget { done: true, .. }
                            | ExportTarget::Depth { done: true }
                    ),
                });
                exporting = true;
            }
            // PHOENIX_NATIVE_BATCH_V9: NOPs preserve all stage state,
            // including export ordering and pending memory operations.
            // PHOENIX_NATIVE_BATCH_V10: translated code is resident.
            // PHOENIX_V58_DESCRIPTOR_LIFETIME: materialization is a reaching
            // definition, not a preexisting scalar value. Invalidate the old
            // scalar values only at the actual, validated transfer point.
            Instruction::ScalarNop { cycles } if cycles & 0xf000 == 0x8000 => {
                if synthetic {
                    return Err(error("V58 internal transfer requires explicit stage ABI"));
                }
                let dst = (cycles & 127) as usize;
                let words = ((cycles >> 7) & 31) as usize;
                if !matches!(words, 4 | 8 | 16) || dst % 4 != 0 || dst + words > 106 {
                    return Err(error("V58 invalid descriptor transfer tag"));
                }
                // PHOENIX_V70_DESC_LIFETIME: resolve the origin code first;
                // a CBV slot match disambiguates spans shared with a texture
                // binding at the same SGPR (sequential rematerialization).
                let tag_code = decoded.get(pc).and_then(|n| match n.instruction {
                    Instruction::ScalarNop { cycles } if cycles & 0xf000 != 0x8000 => {
                        Some(cycles as u8)
                    }
                    _ => None,
                });
                let code_slot = tag_code.and_then(|code| {
                    abi.descriptor_origin_slots
                        .iter()
                        .find(|&&(d, c, _)| usize::from(d) == dst && c == code)
                        .map(|&(_, _, slot)| slot)
                });
                let mut cursor = dst;
                while cursor < dst + words {
                    if cursor == dst && words == 4 && code_slot.is_some() {
                        cursor += 4;
                        continue;
                    }
                    // PHOENIX_V71_V58_TEXSPAN: sibling fast path for 8-word
                    // texture transfers whose SGPR quad also carries a
                    // sampler binding (sequential rematerialization); the
                    // origin code resolved above is authoritative.
                    if cursor == dst
                        && words == 8
                        && code_slot.is_some_and(|slot| {
                            abi.texture_bindings
                                .iter()
                                .any(|b| usize::from(b.resource) == cursor && b.texture == slot)
                        })
                    {
                        cursor += 8;
                        continue;
                    }
                    let cb = abi
                        .scalar_buffers
                        .iter()
                        .any(|b| usize::from(b.sgpr) == cursor);
                    let tex = abi
                        .texture_bindings
                        .iter()
                        .any(|b| usize::from(b.resource) == cursor);
                    let samp = abi
                        .texture_bindings
                        .iter()
                        .any(|b| usize::from(b.sampler) == cursor);
                    // V77-D: a dynamic (tag code >= 8) 4-word transfer whose
                    // quad is classified ambiguously (shared texture/
                    // sampler bases, or CBV/sampler sharing one quad) is
                    // accepted at span 4: dynamic transfers are proven by
                    // relocation and are 4-word CBV/sampler shaped, texture
                    // transfers are 8 words, and the consumer resolves its
                    // binding statically by (resource, sampler) pair or
                    // scalar-buffer slot. Static transfers keep the strict
                    // unique-binding rule below.
                    let dynamic4 = words == 4 && tag_code.is_some_and(|c| c >= 8);
                    let span = match (cb, tex, samp) {
                        (true, false, false) | (false, false, true) => 4,
                        (false, true, false) => 8,
                        (true, true, false) if words == 8 => 8,
                        _ if dynamic4 && (cb || tex || samp) => 4,
                        _ => {
                            if std::env::var_os("XENORA_V58_TRACE").is_some() {
                                eprintln!(
                                    "[v58-trace] offset={offset:#x} dst=s{dst} words={words} cursor=s{cursor} cb={cb} tex={tex} samp={samp} code_slot={code_slot:?} tag_code={tag_code:?} origin_slots={:?} tex_bindings={:?} scalar_buffers={:?}",
                                    abi.descriptor_origin_slots,
                                    abi.texture_bindings
                                        .iter()
                                        .map(|b| (
                                            b.resource,
                                            b.sampler,
                                            b.texture,
                                            b.sampler_index
                                        ))
                                        .collect::<Vec<_>>(),
                                    abi.scalar_buffers
                                        .iter()
                                        .map(|b| (b.sgpr, b.slot))
                                        .collect::<Vec<_>>()
                                );
                            }
                            return Err(error(
                                "V58 transfer lacks unique typed descriptor binding",
                            ));
                        }
                    };
                    if cursor + span > dst + words {
                        return Err(error("V58 incomplete descriptor transfer"));
                    }
                    cursor += span;
                }
                // PHOENIX_V70_DESC_LIFETIME: bind this span to the slot the
                // tag's origin code resolved to (validated above).
                if words == 4 {
                    if let Some(slot) = code_slot {
                        for r in dst..dst + 4 {
                            live_slot[r] = Some(slot);
                        }
                    }
                } else if words == 8 {
                    if let Some(slot) = code_slot {
                        live_texture[dst] = Some(slot);
                    }
                }
                for r in dst..dst + words {
                    if scalar_pending[r] {
                        return Err(error("V58 overlapping pending scalar transfer"));
                    }
                    scalar_values[r] = None;
                    scalar_immediate[r] = None;
                    scalar_from_buffer[r] = false;
                    scalar_computed[r] = None;
                    scalar_unknown[r] = false;
                    scalar_pending[r] = true;
                    desc_consumed[r] = false;
                }
            }
            // PHOENIX_V59_SYNCHRONOUS_WAITS: SSA samples and exports have
            // no asynchronous VM/EXP queue. A nonzero LGKM count must not
            // release pending scalar loads. Only the existing LGKM=0 path does.
            Instruction::WaitLoad | Instruction::WaitStore => {}
            Instruction::NativeWaitCounts { lgkm, .. } if lgkm != 0 => {}
            // V77-D: s_mov_b32 null, 0 writes a discarded destination.
            Instruction::NativeNullMove => {}
            Instruction::ScalarNop { .. }
            | Instruction::VectorNop
            | Instruction::InstructionPrefetch { .. } => {}
            Instruction::EndProgram => {
                if !loop_stack.is_empty() {
                    return Err(error("loop is not closed by a backward branch"));
                }
                if !exec_frames.is_empty() {
                    return Err(error(
                        "V70 divergent EXEC region is not closed by its branch target",
                    ));
                }
                if pending_interp.iter().any(|pending| pending.get().is_some()) {
                    return Err(error("interpolation first phase without second phase"));
                }
                if scalar_pending.iter().any(|pending| *pending) {
                    return Err(error("program terminates with an outstanding scalar load"));
                }
                if let Some(next) = decoded.get(pc) {
                    return Err(CompileError::Verify {
                        offset: next.offset,
                        reason: "instruction follows program termination",
                    });
                }
                return Ok(ir);
            }
            // V77-D: unconditional forward branch. Outside a divergent
            // region it opens a constant-false frame, so block writes merge
            // back to the pre-branch values at the target. Inside a frame
            // whose target it jumps to, fallthrough already models it.
            Instruction::Branch { target } => {
                if target <= offset {
                    return Err(error("V70 backward unconditional branch is unsupported"));
                }
                // pc already points past this branch.
                let next_offset = decoded.get(pc).map(|n| n.offset);
                if exec_frames.last().is_some_and(|f| f.target == target) {
                    // Fallthrough into the join: the enclosing frame merge
                    // at the target decides the values.
                } else if exec_frames.is_empty() {
                    let zero = ir.push(Some(offset), Op::Constant(0));
                    exec_frames.push(ExecFrame {
                        predicate: zero,
                        target,
                        saved: registers,
                        written: [false; 256],
                        invert: false,
                    });
                    frame_snapshots.push(scalar_snapshot!());
                    diamond_arms.push(None);
                } else if next_offset == Some(target) {
                    // V77-D: an unconditional branch to the immediately
                    // following instruction inside a divergent region is
                    // a no-op for every lane; fallthrough models it.
                } else if exec_frames.last().is_some_and(|f| {
                    next_offset == Some(f.target)
                        && target > f.target
                        && decoded.iter().any(|n| n.offset == target)
                        && loop_stack.is_empty()
                        && exec_predicate.is_none()
                        && !pending_interp.iter().any(|p| p.get().is_some())
                        && !loop_backedge.contains_key(&f.target)
                        && exec_frames[..exec_frames.len() - 1]
                            .iter()
                            .all(|parent| parent.target < f.target || parent.target > target)
                }) {
                    // V77-D forward diamond (the guest shape at byte
                    // 0xa0 of the captured slot86 pixel shader: a
                    // per-lane conditional branch over the then arm to
                    // the alternate arm, the then arm ends with
                    // s_branch to the join past the alternate arm).
                    // The innermost frame's target is the alternate
                    // arm, which starts at the next instruction. Turn
                    // the frame into the alternate arm's frame: merge
                    // the then arm against the pre-branch values now,
                    // restart VGPR and scalar state from the
                    // pre-branch snapshot, and merge both arms at the
                    // join (VGPR selects there, scalar join above).
                    let frame = exec_frames.last_mut().unwrap();
                    let pre = *frame_snapshots.last().unwrap();
                    let then_state = scalar_snapshot!();
                    let mut then_merged = registers;
                    for r in 0..256 {
                        if frame.written[r] {
                            if let (Some(new_value), Some(old_value)) =
                                (registers[r], frame.saved[r])
                            {
                                let merged = if frame.invert {
                                    Op::LaneSelect(frame.predicate, new_value, old_value)
                                } else {
                                    Op::LaneSelect(frame.predicate, old_value, new_value)
                                };
                                then_merged[r] = Some(ir.push(Some(offset), merged));
                            }
                        }
                    }
                    let saved_pre = frame.saved;
                    frame.invert = !frame.invert;
                    frame.target = target;
                    frame.saved = then_merged;
                    // frame.written already holds the then-arm writes;
                    // alternate-arm writes accumulate into it from here.
                    *diamond_arms.last_mut().unwrap() = Some(DiamondArm {
                        pre,
                        then: then_state,
                    });
                    registers = saved_pre;
                    restore_scalar_snapshot!(pre);
                } else if exec_frames
                    .last()
                    .is_some_and(|f| next_offset == Some(f.target) && target > f.target)
                    && !decoded.iter().any(|n| n.offset == target)
                {
                    return Err(error(
                        "V70 unconditional branch target is not an instruction boundary",
                    ));
                } else {
                    return Err(error("V70 unconditional branch crosses a divergent region"));
                }
            }
            _ => {
                return Err(error(
                    "instruction is unsupported at this point in the graphics stage",
                ));
            }
        }
        // EXEC-masked lane materialization: if this instruction ran
        // under a still-pending EXEC predicate (not consumed by a
        // BranchExec, overwritten by a second compare, or rewritten
        // by a mask consumer), every VGPR it wrote takes the
        // pre-instruction value on predicate-off lanes, exactly the
        // frame merge convention above (LaneSelect(pred, old, new)
        // emits pred ? new : old). A write with no pre-bound value
        // rejects rather than inventing one.
        if let Some((pred0, before)) = exec_snapshot {
            if exec_predicate == Some(pred0) {
                for r in 0..256 {
                    if registers[r] != before[r] {
                        match (before[r], registers[r]) {
                            (Some(old), Some(new)) if old != new => {
                                registers[r] = Some(ir.push(
                                    Some(offset),
                                    Op::LaneSelect(pred0, old, new),
                                ));
                                uniform_vgpr[r] = false;
                            }
                            (Some(_), Some(_)) => {}
                            _ => {
                                return Err(error(
                                    "EXEC-masked write lacks pre-bound VGPR value",
                                ))
                            }
                        }
                    }
                }
            }
        }
        if let Some((wdst, wspan)) = write_span {
            let end = u16::from(wdst).saturating_add(wspan).min(256);
            for r in u16::from(wdst)..end {
                vgpr_last_write[usize::from(r)] = offset;
            }
        }
        if diag_vgpr {
            recent_instructions.push(format!("{offset:#x}: {instruction}"));
            if recent_instructions.len() > 512 {
                recent_instructions.remove(0);
            }
        }
    }
    Err(CompileError::Verify {
        offset: length,
        reason: "missing program termination",
    })
}
