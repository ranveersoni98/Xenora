/// A retry must observe the current instruction under the exclusive window.
/// It never publishes a translation, so it needs neither a block nor a copy
/// of the source bytes.
fn decode_exclusive_retry(memory: &GuestMemory, rip: u64) -> Result<Insn, ExitReason> {
    let insn = if let Some((code, len)) = memory.instruction_bytes(rip) {
        // SAFETY: the exclusive window keeps the dense executable mapping
        // alive and immutable for the decode. No pointer escapes the retry.
        let bytes = unsafe { std::slice::from_raw_parts(code, len) };
        decode(rip, |address| {
            bytes
                .get(address.wrapping_sub(rip) as usize)
                .copied()
                .ok_or(MemoryError::UnmappedAddress(address))
        })
    } else {
        decode(rip, |address| memory.fetch_instruction_byte(address))
    }
    .map_err(ExitReason::from)?;
    if !is_translatable(&insn) {
        return Err(ExitReason::IllegalInstruction(0x05));
    }
    Ok(insn)
}

/// Decode one bounded block and keep the exact bytes the decoder consumed.
///
/// The same routine serves cold translation and cache validation. The fetched
/// bytes are authoritative only for the decode that produced them, so a stored
/// source string can never be compared with words decoded from a different
/// byte sequence.
fn decode_block(
    memory: &GuestMemory,
    start_rip: u64,
    block_limit: usize,
    decoded: &mut Vec<Insn>,
) -> Result<DecodedBlock, ExitReason> {
    debug_assert!(block_limit <= MAX_BLOCK_INSTRUCTIONS);
    decoded.clear();
    decoded.reserve_exact(block_limit);
    // Capture on the stack and allocate only the final source slice.
    let mut fetched = [0; MAX_BLOCK_INSTRUCTIONS * MAX_INSTRUCTION_LEN];
    let mut fetched_len = 0;
    let mut rip = start_rip;
    // The dense executable span resolved for an earlier instruction of this
    // block: host pointer at `base`, and the first guest address past it.
    // Consecutive instructions almost always lie in the same region, so
    // keeping the span turns the per-instruction region search
    // (`instruction_bytes` binary-searches the region table) into one
    // comparison. The span stays valid exactly as long as the one resolved
    // for a single instruction did: dense storage does not move while this
    // decode runs, and the whole decode is one such run.
    let mut dense_span: Option<(*const u8, u64, u64)> = None;
    while decoded.len() < block_limit {
        // Dense executable regions with a maximum-length instruction at
        // this RIP decode from their slice (one region scan per region the
        // block walks, not per instruction); every other shape keeps the
        // per-byte fetch. Both closures record the fetched bytes in order,
        // so the source slice below is unaffected.
        let cached = dense_span.filter(|&(_, base, end)| rip >= base && rip < end);
        let insn = if let Some((code, base, end)) = cached {
            // SAFETY: as below: the span points into the dense region's
            // storage, which does not move while this decode runs (no
            // exclusive mutation), and is only read here.
            let code = unsafe { std::slice::from_raw_parts(code, (end - base) as usize) };
            decode(rip, |address| {
                let index = address.wrapping_sub(base) as usize;
                let byte = code
                    .get(index)
                    .copied()
                    .ok_or(MemoryError::UnmappedAddress(address))?;
                if let Some(slot) = fetched.get_mut(fetched_len) {
                    *slot = byte;
                }
                fetched_len += 1;
                Ok(byte)
            })
        } else if let Some((code, code_len)) = memory.instruction_bytes(rip) {
            // SAFETY: the span points into the dense region's storage, which
            // does not move while this decode runs (no exclusive mutation),
            // and is only read here.
            let code = unsafe { std::slice::from_raw_parts(code, code_len) };
            let start = rip;
            dense_span = rip
                .checked_add(code_len as u64)
                .map(|end| (code.as_ptr(), rip, end));
            decode(rip, |address| {
                let index = address.wrapping_sub(start) as usize;
                let byte = code
                    .get(index)
                    .copied()
                    .ok_or(MemoryError::UnmappedAddress(address))?;
                if let Some(slot) = fetched.get_mut(fetched_len) {
                    *slot = byte;
                }
                fetched_len += 1;
                Ok(byte)
            })
        } else {
            dense_span = None;
            decode(rip, |address| {
                let byte = memory.fetch_instruction_byte(address)?;
                if let Some(slot) = fetched.get_mut(fetched_len) {
                    *slot = byte;
                }
                fetched_len += 1;
                Ok(byte)
            })
        }
        .map_err(ExitReason::from)?;
        if !is_translatable(&insn) {
            return Err(ExitReason::IllegalInstruction(0x05));
        }
        rip = insn.next_rip();
        decoded.push(insn);
        if insn.op.is_terminator() {
            break;
        }
    }
    let expected_source_len = rip.wrapping_sub(start_rip) as usize;
    let source = if fetched_len == expected_source_len
        && let Some(bytes) = fetched.get(..fetched_len)
    {
        Box::from(bytes)
    } else {
        // Keep the contract exact if a decoder form ever consumes bytes
        // outside its reported length.
        (0..expected_source_len)
            .map(|offset| memory.fetch_instruction_byte(start_rip.wrapping_add(offset as u64)))
            .collect::<Result<Box<[u8]>, _>>()
            .map_err(ExitReason::MemoryFault)?
    };
    Ok(DecodedBlock {
        next_rip: rip,
        source,
    })
}

/// Emit one ARM64 block. Link records are optional: cold translation supplies
/// them, while cache validation passes none and therefore cannot reproduce a
/// word sequence that would embed host addresses.
fn emit_translation_words(
    asm: &mut Arm64Assembler,
    fault_guards: &mut Vec<usize>,
    insns: &[Insn],
    rip: u64,
    block_limit: usize,
    links: Option<&mut BlockLinks>,
) -> EmittedWords {
    emit_translation_with_regions(asm, fault_guards, insns, rip, block_limit, links, false)
}

fn emit_translation_with_regions(
    asm: &mut Arm64Assembler,
    fault_guards: &mut Vec<usize>,
    insns: &[Insn],
    rip: u64,
    block_limit: usize,
    links: Option<&mut BlockLinks>,
    integer_regions: bool,
) -> EmittedWords {
    // Function Prologue:
    // Inputs: X0 = &mut CpuState.gpr[0], X1 = &mut BlockContext
    // We preserve host callee-saved registers X19, X20, X21, X29 (FP), X30 (LR)
    asm.stp_pre_64(X29, X30, SP, -48);
    asm.str_uoff_64(X19, SP, 16);
    asm.str_uoff_64(X20, SP, 24);
    asm.str_uoff_64(X21, SP, 32);

    // Keep CPU GPR pointer in callee-saved X19
    asm.mov_reg_64(X19, X0);
    // Keep BlockContext pointer in callee-saved X20
    asm.mov_reg_64(X20, X1);
    // A link enters here, in the frame and with the X19 and X20 of the
    // first block of its chain. Every block has the same prologue and
    // epilogue, so any of them can return from that frame.
    let body = asm.current_offset();

    let guards = std::mem::take(fault_guards);
    // One classification pass serves both the per-instruction forcing below
    // and the exit-stub decision at the end of the block.
    let LoopHeads {
        polling: polling_head,
        read: backedge_read_head,
    } = loop_heads(insns);
    let mut emitter = Emitter {
        asm,
        fault_guards: guards,
        portable: true,
        spin_backedge: polling_head.map(|head| insns[head].rip),
    };
    debug_assert!(emitter.fault_guards.is_empty());
    let live = flags_live_after(insns);
    // Only a call through the shared semantics embeds its instruction's
    // address in the generated code, so those are the only instructions that
    // need an owned copy: the decoder reuses its scratch for the next block.
    // The checks are shared by the pre-pass below and the emission loop.
    let force_shared = |index: usize, insn: &Insn| {
        (polling_head.is_some_and(|head| index >= head) && insn.memory().is_some())
            || is_memory_indirect_dispatch(insn)
            || (backedge_read_head.is_some_and(|head| index >= head) && is_memory_read(insn))
    };
    let clwb_fast_path = |index: usize, insn: &Insn| {
        insn.op == Op::Clwb
            && !insn.lock
            && matches!(insn.rm, Some(RmOperand::Mem(_)))
            && !polling_head.is_some_and(|head| index >= head)
    };
    let needs_owned = |index: usize, insn: &Insn| {
        !clwb_fast_path(index, insn) && !(is_native(insn) && !force_shared(index, insn))
    };
    // Size the retained storage to the helper instructions alone. The whole
    // block used to be copied on the first shared call and kept for the
    // engine's life, so a single helper pinned every decoded instruction.
    // The set is computed up front so the box has its final address before
    // any helper call embeds a pointer to it.
    let helper_insns: Option<Box<[Insn]>> = {
        let helpers: Vec<Insn> = insns
            .iter()
            .enumerate()
            .filter(|(index, insn)| needs_owned(*index, insn))
            .map(|(_, insn)| *insn)
            .collect();
        if helpers.is_empty() {
            None
        } else {
            Some(helpers.into_boxed_slice())
        }
    };
    let mut helper_index = 0usize;
    // A block-entry watch misses linked execution; the waiter trace is
    // emitted at the traced instructions themselves (see
    // `Emitter::wait_trace`), for every RIP in the configured ranges.
    let wait_trace = wait_trace_ranges();
    let mut region_end = 0;
    for (index, insn) in insns.iter().enumerate() {
        if index < region_end {
            continue;
        }
        if integer_regions && wait_trace.is_empty() {
            let count = emitter.integer_region(&insns[index..], &live[index..]);
            if count != 0 {
                // Persistent validation reproduces baseline words only.
                emitter.portable = false;
                region_end = index + count;
                continue;
            }
        }
        if wait_trace.iter().any(|range| range.contains(&insn.rip)) {
            emitter.wait_trace(insn);
        }
        // A classified polling loop re-reads its cell through the shared
        // semantics on every iteration: any memory operand in the loop
        // body (a load, or a compare/test of the polled word) is forced
        // there even when a native lowering exists, so no iteration can
        // be served from the inline dense-span load cache. Instructions
        // before the loop head keep their ordinary lowering. The same
        // forcing applies to an indirect dispatch through guest memory
        // ([`is_memory_indirect_dispatch`]): its target word is read
        // through the shared semantics at dispatch time, never served
        // from that cache. The same freshness rule applies, without the
        // slice break, to a memory read in any self-backedge body (see
        // [`LoopHeads::read`]): a PAUSE-bearing or arithmetic
        // poll is not a classified polling loop, but its read is still
        // re-executed every chained iteration and must not be served
        // from that cache either.
        if clwb_fast_path(index, insn) {
            emitter.call_semantics(insn, index);
        } else if is_native(insn) && !force_shared(index, insn) {
            emitter.lower(insn, index, live[index]);
        } else {
            // Only a shared helper embeds an instruction address. Give it
            // an owned copy instead of exposing the decoder's reusable scratch.
            let owned = helper_insns
                .as_ref()
                .expect("a shared helper has a precomputed owned copy");
            emitter.call_semantics(&owned[helper_index], index);
            helper_index += 1;
        }
    }
    let Emitter {
        asm,
        fault_guards: mut guards,
        portable,
        spin_backedge: _,
    } = emitter;
    let mut portable = portable;

    if !insns.last().is_some_and(|insn| insn.op.is_terminator()) {
        // End of basic block quota, update RIP.
        asm.load_imm_64(X9, rip);
        asm.str_uoff_64(X9, X19, RIP_OFFSET);
    }

    // Only full blocks link, from and to: a budget-limited block is selected
    // only when less than a full block of budget is left. A portable cache
    // entry cannot contain this stub because it embeds host slot addresses.
    if block_limit == MAX_BLOCK_INSTRUCTIONS
        && let Some(links) = links
    {
        let (successors, count) = static_successors_avoiding_polling(
            insns,
            rip,
            polling_head.map(|head| insns[head].rip),
        );
        let native_return = insns
            .last()
            .is_some_and(|last| last.op == Op::Ret && is_native(last));
        if count > 0 || native_return {
            portable = false;
            let block_start = insns.first().map_or(0, |insn| insn.rip);
            emit_link_exit(
                asm,
                links,
                &successors[..count],
                insns.len() as u64,
                block_start,
            );
        }
    }

    // Return number of guest instructions executed in this block in X0
    asm.load_imm_64(X0, insns.len() as u64);

    // Epilogue: faulting paths jump here with X0 already set to the number
    // of instructions that completed before the fault.
    let epilogue = asm.current_offset();
    // A translatable x86 instruction has at most one memory operand, and its
    // read-modify-write forms can therefore emit at most two guards.
    debug_assert!(guards.len() <= MAX_BLOCK_INSTRUCTIONS * 2);
    for &index in &guards {
        asm.patch_b(index, epilogue as i32 - index as i32);
    }
    guards.clear();
    *fault_guards = guards;
    asm.ldr_uoff_64(X19, SP, 16);
    asm.ldr_uoff_64(X20, SP, 24);
    asm.ldr_uoff_64(X21, SP, 32);
    asm.ldp_post_64(X29, X30, SP, 48);
    asm.ret();
    EmittedWords {
        body,
        portable,
        helper_insns,
    }
}

/// The loop-head address when this block is one iteration of a polling
/// loop, else `None`.
///
/// The block's last instruction is a relative `JMP`/`Jcc` back to an
/// instruction inside the block, and the loop body from that head to the
/// backedge only loads memory into registers (`MOV`/`MOVZX`/`MOVSX`/
/// `MOVSXD` from memory), compares or tests, and NOPs: no store, call or
/// arithmetic, so nothing the loop itself does can change its outcome
/// between iterations. Only another agent writing the polled cell can end
/// it — the shape the native reference port lifter protects by promoting such reads
/// to shared accesses so its C compiler cannot hoist them out of the loop.
/// Xenora emits fixed ARM64 with no optimisation pass over the block, so
/// a load cannot be hoisted here: every re-entry re-executes it. What a
/// chained block would still do is iterate inside one native call until
/// the slice budget is spent, delaying the scheduler turn boundary at
/// which the writer guest thread (or a host pump) runs. Emission therefore
/// sets `wait_hint` when the backedge is taken (see the `Jmp`/`Jcc` arms
/// in the emitter) and [`static_successors`] withholds this block's link
/// stub, so a scheduled slice ends at the backedge exactly as it does for
/// `PAUSE`/`MWAITX`. Exact-budget runs ignore `wait_hint` and simply
/// re-dispatch the block per iteration. A loop spread over several blocks
/// is not classified; it keeps the existing quantum behaviour.
///
/// A `CMP`/`TEST` of a memory operand counts as a read of the polled cell
/// just as a load does: a lock-word spin is commonly `cmp [lock], 0; jne L`
/// with no register load at all.
///
/// Any `LOCK`-prefixed (or VEX) instruction in the loop — from the head
/// through the backedge itself — disqualifies the loop. A lock-acquisition
/// spin (a TLS owner check, a locked `CMPXCHG`/`XCHG`, then a spin) must
/// not be slice-broken as a polling loop: its atomic read-modify-write
/// already runs on the shared semantics (see [`is_native`]), and ending
/// slices at its backedge would only add dispatcher turns inside the
/// acquisition attempt. The exemption is scoped to the loop body, not the
/// whole block: a locked attempt *before* the head, followed by a plain
/// load/`CMP` spin back to that head, still classifies — the slice break
/// there lands between polls, after the atomic instruction has completed
/// as one shared-semantics step with register and flag state committed.
/// That plain end of a lock spin, with or without `PAUSE`, is exactly the
/// shape the slice break protects: ending each scheduled slice at the
/// backedge gives the lock holder its scheduler turn promptly instead of
/// letting this block chain against itself until the backedge bound.
///
/// Loads and compare/test reads in a classified body are forced to the
/// shared semantics at dispatch (see `emit_translation_words`), so the
/// polled word is re-read through checked guest memory on every iteration
/// and never served from the inline dense-span load cache.
fn polling_loop_backedge(insns: &[Insn]) -> Option<u64> {
    polling_loop_head(insns).map(|head| insns[head].rip)
}

/// Whether this instruction dispatches indirectly through guest memory:
/// a `CALL`/`JMP` (`FF /2`, `FF /4`) whose target is a memory operand
/// (`call [rcx]`, `jmp [rip+disp]`, …), as opposed to a direct relative
/// branch or a register target.
///
/// This is the CPU-side shape of the `DispatchX` block reported against
/// xcl-mac, where an indirect dispatch reads its arguments through
/// guest memory and a stale or out-of-view word sends the work nowhere
/// sane (there, a GPU hang before the main menu). Here the equivalent
/// hazard is the target word itself: a native lowering could serve it
/// from the inline dense-span load cache instead of re-reading current
/// guest memory. Emission therefore forces such a terminator to the
/// shared semantics (see `emit_translation_words`), which reads the
/// target through checked guest memory at dispatch time and leaves the
/// guest stack unchanged if that read faults. The classification is
/// per translation, so it covers blocks emitted at any point in a run,
/// including the post-opening code that issues indirect dispatches.
/// Register-indirect and direct branches keep their native lowering,
/// and [`static_successors`] already routes every non-relative
/// terminator through the dispatcher.
fn is_memory_indirect_dispatch(insn: &Insn) -> bool {
    matches!(insn.op, Op::Call | Op::Jmp)
        && insn.encoding != Encoding::Rel
        && matches!(insn.rm, Some(RmOperand::Mem(_)))
}

/// Index of the loop head when this block is one iteration of a polling
/// loop (see [`polling_loop_backedge`]), else `None`.
/// Whether the native CLZERO lowering is enabled. Off by default: the
/// first native version (eight XZR stores over a proven writable span)
/// passed the CLZERO differential suite but crashed a live title run
/// within ~1.5 minutes (thread 16724, access violation at rip 0), while
/// the same binary with `XENORA_CLZERO_NATIVE=0` ran past that point.
/// The cause is not yet identified, so the proven shared-semantics
/// helper stays the default; `XENORA_CLZERO_NATIVE=1` re-enables the
/// experiment for debugging.
fn clzero_native_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("XENORA_CLZERO_NATIVE").is_some_and(|value| value == "1"))
}

#[cfg(test)]
thread_local! {
    /// Test-only count of block loop classifications, so a test can prove
    /// the translation path classifies a block once rather than once per
    /// consumer.
    static LOOP_CLASSIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The two facts [`emit_translation_words`] needs about a block's trailing
/// self-backedge, computed in one pass over the block.
///
/// They are separate rules over the same branch, so one scan can answer
/// both: the branch ends the iteration for both, and the body walk that
/// decides `polling` also sees every instruction `read` inspects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LoopHeads {
    /// Head of a classified polling loop: the body only loads or compares
    /// memory (see [`polling_loop_head`]), so the block is slice-broken at
    /// its backedge.
    polling: Option<usize>,
    /// Head of a self-backedge body that contains a memory read, without
    /// the slice-break rule: the same relative-backedge shape, but no
    /// restriction on the rest of the body, so a poll carrying `PAUSE`,
    /// arithmetic, or a store between the read and the backedge still
    /// qualifies. Such a loop keeps its ordinary linking and scheduling (in
    /// particular a `PAUSE` loop is not reclassified, and locked bodies keep
    /// their exemption); only its reads are forced to the shared semantics
    /// in `emit_translation_words`, because a chained block re-executes
    /// them every iteration and the inline dense-span load cache cannot
    /// prove the word still holds its current value. The transferable
    /// pattern is Percy6Stars' (gitlab.com/Ahmet-Dedeler/Percy6Stars,
    /// PortWatch scout substance 44): where a decode cannot be proven, fall
    /// back to the checked path and label it, rather than serving the wrong
    /// bytes silently - its `docs/format-coverage.md` shows the largest
    /// smaller decodable mip and says which variant blocked the full-size
    /// one. Here the checked path is the shared semantics, and the read is
    /// never native-cached.
    read: Option<usize>,
}

fn loop_heads(insns: &[Insn]) -> LoopHeads {
    #[cfg(test)]
    LOOP_CLASSIFICATIONS.with(|count| count.set(count.get() + 1));
    let none = LoopHeads::default();
    // A trailing halt (test fixtures append 0xF4 after the backedge)
    // does not disqualify the loop: the backedge is the last terminator.
    let Some(branch_index) = insns.iter().rposition(|insn| !matches!(insn.op, Op::Hlt)) else {
        return none;
    };
    let branch = &insns[branch_index];
    if !matches!(branch.op, Op::Jmp | Op::Jcc)
        || branch.encoding != Encoding::Rel
        || branch.imm > branch.rip
    {
        return none;
    }
    let Some(head) = insns.iter().position(|insn| insn.rip == branch.imm) else {
        return none;
    };
    // The branch is the backedge itself, not part of the iteration body.
    let body = &insns[head..branch_index];
    let read = body.iter().any(is_memory_read);
    // The polling rule keeps its stricter shape: the branch must be the
    // block's final instruction (a trailing halt only appears in fixtures,
    // and disqualified it before this pass was shared), the whole iteration
    // must be lock- and VEX-free, and every body instruction must be a plain
    // load, compare/test or NOP with at least one memory read.
    let polling = if branch_index + 1 == insns.len()
        && !insns[head..]
            .iter()
            .any(|insn| insn.lock || insn.vex.is_some())
    {
        let mut reads = 0usize;
        let mut plain = true;
        for insn in body {
            match insn.op {
                Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd
                    if insn.encoding == Encoding::RegRm
                        && matches!(insn.rm, Some(RmOperand::Mem(_))) =>
                {
                    reads += 1;
                }
                Op::Cmp | Op::Test => {
                    if insn.memory().is_some() {
                        reads += 1;
                    }
                }
                Op::Nop => {}
                _ => {
                    plain = false;
                    break;
                }
            }
        }
        (plain && reads > 0).then_some(head)
    } else {
        None
    };
    LoopHeads {
        polling,
        read: read.then_some(head),
    }
}

fn polling_loop_head(insns: &[Insn]) -> Option<usize> {
    loop_heads(insns).polling
}

/// Whether this instruction only reads guest memory into a register or
/// compares/tests a memory word (the read shapes [`polling_loop_head`]
/// counts, plus the byte-swapping load `MOVBE` in its load direction).
fn is_memory_read(insn: &Insn) -> bool {
    matches!(
        insn.op,
        Op::Mov | Op::Movbe | Op::Movzx | Op::Movsx | Op::Movsxd
    ) && insn.encoding == Encoding::RegRm
        && matches!(insn.rm, Some(RmOperand::Mem(_)))
        || matches!(insn.op, Op::Cmp | Op::Test) && insn.memory().is_some()
}

/// Guest addresses a block's last instruction passes control to that are
/// known when it is translated, in the order its exit stub tests them, and
/// how many there are. `next` is the address after the block.
fn static_successors(insns: &[Insn], next: u64) -> ([u64; 2], usize) {
    static_successors_avoiding_polling(insns, next, polling_loop_backedge(insns))
}

/// [`static_successors`] for a caller that already classified the block:
/// `polling_backedge` is [`polling_loop_backedge`] for `insns`, so the block
/// is not scanned a second time just to decide its exit stub.
fn static_successors_avoiding_polling(
    insns: &[Insn],
    next: u64,
    polling_backedge: Option<u64>,
) -> ([u64; 2], usize) {
    // A polling loop returns to the dispatcher at its backedge instead of
    // chaining to itself (see [`polling_loop_backedge`]); its exit edge
    // goes through the dispatcher too, once per loop exit.
    if polling_backedge.is_some() {
        return ([0; 2], 0);
    }
    let Some(last) = insns.last() else {
        return ([0; 2], 0);
    };
    if !last.op.is_terminator() {
        // The block ended at the instruction quota.
        return ([next, 0], 1);
    }
    if !is_native(last) || last.encoding != Encoding::Rel {
        // Native returns get a separate dynamic exit; indirect branches
        // and shared terminators go through the dispatcher.
        return ([0; 2], 0);
    }
    match last.op {
        Op::Jmp | Op::Call => ([last.imm, 0], 1),
        Op::Jcc if last.imm == next => ([next, 0], 1),
        Op::Jcc => ([last.imm, next], 2),
        _ => ([0; 2], 0),
    }
}

/// Emit the exit stub of a full block. Empty successors denote a native
/// return, which can always be a backedge and never gets a patch site.
/// It follows the link for the guest RIP when the conditions in the
/// [`DbtEngine`] documentation hold. Otherwise it records that slot for the
/// dispatcher and falls through to the block's ordinary return of `len`.
///
/// A block with a backedge successor (a successor at or before
/// `block_start`: a loop head branching to itself, or a loop body jumping
/// back) additionally refuses the link once this native call has followed
/// [`MAX_CHAINED_BACKEDGES_PER_DISPATCH`] links. Instruction headroom
/// already bounds a chain by the caller's budget; this bound guarantees a
/// long self-looping chain still returns to the dispatcher periodically,
/// so block-entry checks (services, pressure polls, witnesses) and the
/// dispatcher's missed-slot installation run between slices of the loop
/// even when the budget is far larger than a scheduler quantum. Refusing
/// charges no headroom and records the missed slot like every other
/// refusal, so the return of `len` plus the headroom already spent still
/// accounts every executed instruction, with guest RIP, registers and
/// flags already holding the successor state the dispatcher resumes from.
fn emit_link_exit(
    asm: &mut Arm64Assembler,
    links: &mut BlockLinks,
    successors: &[u64],
    len: u64,
    block_start: u64,
) {
    let slots = &mut links.slots;
    let dynamic_return = successors.is_empty();
    if dynamic_return {
        asm.load_imm_64(X11, std::ptr::from_mut(&mut slots[0]) as u64);
    }
    if successors.len() > 1 {
        asm.ldr_uoff_64(X9, X19, RIP_OFFSET);
    }
    // With two successors, the first (a Jcc's target) is tested and the
    // second is taken otherwise. No target-start check follows: `install_link`
    // only ever installs a target whose `start` equals this slot's successor
    // RIP, and the selection above (or the block's own RIP store for a quota
    // block) makes the guest RIP that successor, so the epoch compare below
    // is the stub's remaining identity guard.
    let mut to_check = None;
    for (index, (&rip, slot)) in successors.iter().zip(slots.iter_mut()).enumerate() {
        slot.static_rip = Some(rip);
        let address = std::ptr::from_mut(slot) as u64;
        if index + 1 < successors.len() {
            asm.load_imm_64(X10, rip);
            asm.cmp_reg_64(X9, X10);
            let mismatch = asm.current_offset();
            asm.b_cond(Condition::Ne, 0);
            asm.load_imm_64(X11, address);
            to_check = Some(asm.current_offset());
            asm.b(0);
            let next = asm.current_offset();
            asm.patch_b_cond(mismatch, Condition::Ne, next as i32 - mismatch as i32);
        } else {
            asm.load_imm_64(X11, address);
        }
    }
    // X11 holds the selected slot. For a conditional exit, X9 and X10
    // retain the guest RIP and the first target across the X12-X14 guards.
    let check = asm.current_offset();
    if let Some(branch) = to_check {
        asm.patch_b(branch, check as i32 - branch as i32);
    }
    asm.ldr_uoff_64(X12, X11, SLOT_TARGET_OFFSET);
    let no_target = asm.current_offset();
    asm.cbz_64(X12, 0);
    // A stopped chain has STOPPED_EPOCH, in which no target is verified.
    // The epoch is read with a load-acquire: the body load below must not be
    // observed before this check. A plain LDR would leave the two loads
    // ordered only by the conditional branch's control dependency, and the
    // ARMv8 memory model does not order memory accesses through a control
    // dependency (Arm ARM Part B, "The AArch64 Application Level Memory
    // Model"; Arm, "Memory Systems, Ordering, and Barriers"): a sibling host
    // thread could then read the new epoch with the old body. LDAR orders
    // every later load and store after it (Arm ARM B2.6.10, "Load-Acquire,
    // Load-AcquirePC, and Store-Release"), matching the release store that
    // publishes the epoch on the writer side.
    debug_assert_eq!(TARGET_EPOCH_OFFSET, 0, "LDAR has no offset form");
    asm.emit(LDAR_64 | (u32::from(X12) << 5) | u32::from(X13));
    asm.ldr_uoff_64(X14, X20, BLOCK_CTX_EPOCH_OFFSET);
    asm.cmp_reg_64(X13, X14);
    let unverified = asm.current_offset();
    asm.b_cond(Condition::Ne, 0);
    // Compare the actual stack result with the same acquired target whose
    // body we enter. A sibling can replace the slot at any time.
    let wrong_return = dynamic_return.then(|| {
        asm.ldr_uoff_64(X13, X12, TARGET_START_OFFSET);
        asm.ldr_uoff_64(X14, X19, RIP_OFFSET);
        asm.cmp_reg_64(X13, X14);
        let mismatch = asm.current_offset();
        asm.b_cond(Condition::Ne, 0);
        mismatch
    });
    // Backedge bound (see the fn doc): only blocks that can branch
    // backward pay for this check.
    let mut backedge_exit = None;
    if dynamic_return || successors.iter().any(|&rip| rip <= block_start) {
        asm.ldr_uoff_64(X13, X20, BLOCK_CTX_LINKS_FOLLOWED_OFFSET);
        asm.load_imm_64(X14, MAX_CHAINED_BACKEDGES_PER_DISPATCH);
        asm.cmp_reg_64(X13, X14);
        backedge_exit = Some(asm.current_offset());
        asm.b_cond(Condition::Cs, 0);
    }
    // headroom - len, refusing to wrap.
    asm.ldr_uoff_64(X13, X20, BLOCK_CTX_HEADROOM_OFFSET);
    asm.load_imm_64(X14, len);
    asm.subs_reg_64(X13, X13, X14);
    let over_budget = asm.current_offset();
    asm.b_cond(Condition::Cc, 0);
    // Follow the link: charge this block, then enter the target.
    asm.str_uoff_64(X13, X20, BLOCK_CTX_HEADROOM_OFFSET);
    asm.ldr_uoff_64(X13, X20, BLOCK_CTX_LINKS_FOLLOWED_OFFSET);
    asm.add_imm_64(X13, X13, 1);
    asm.str_uoff_64(X13, X20, BLOCK_CTX_LINKS_FOLLOWED_OFFSET);
    // All patch sites are reached only after the epoch and budget guards
    // (target-start equality is the install-side invariant above). Select the same successor as X11 above. A NOP in either
    // slot falls through (or jumps over the other slot) to the indirect path.
    if links.native_branch_publication {
        match successors {
            [_] => {
                links.branch_words[0] = Some(asm.current_offset());
                asm.nop();
            }
            [_, _] => {
                asm.cmp_reg_64(X9, X10);
                let second = asm.current_offset();
                asm.b_cond(Condition::Ne, 0);
                links.branch_words[0] = Some(asm.current_offset());
                asm.nop();
                let skip_second = asm.current_offset();
                asm.b(0);
                let second_word = asm.current_offset();
                asm.patch_b_cond(second, Condition::Ne, second_word as i32 - second as i32);
                links.branch_words[1] = Some(second_word);
                asm.nop();
                let fallback = asm.current_offset();
                asm.patch_b(skip_second, fallback as i32 - skip_second as i32);
            }
            _ => {}
        }
    }
    asm.ldr_uoff_64(X13, X12, TARGET_BODY_OFFSET);
    asm.br(X13);
    let exit = asm.current_offset();
    asm.patch_cbz_64(no_target, X12, exit as i32 - no_target as i32);
    if let Some(site) = wrong_return {
        asm.patch_b_cond(site, Condition::Ne, exit as i32 - site as i32);
    }
    for (branch, condition) in [(unverified, Condition::Ne), (over_budget, Condition::Cc)] {
        asm.patch_b_cond(branch, condition, exit as i32 - branch as i32);
    }
    if let Some(site) = backedge_exit {
        asm.patch_b_cond(site, Condition::Cs, exit as i32 - site as i32);
    }
    asm.str_uoff_64(X11, X20, BLOCK_CTX_MISSED_SLOT_OFFSET);
}

/// Links one native call may follow before a backedge-having block's exit
/// stub returns the chain to the dispatcher (see [`emit_link_exit`]).
const MAX_CHAINED_BACKEDGES_PER_DISPATCH: u64 = 4096;

const RIP_OFFSET: u32 = std::mem::offset_of!(CpuState, rip) as u32;
const DF_OFFSET: u32 = std::mem::offset_of!(CpuState, df) as u32;
const FS_BASE_OFFSET: u32 = std::mem::offset_of!(CpuState, fs_base) as u32;
const GS_BASE_OFFSET: u32 = std::mem::offset_of!(CpuState, gs_base) as u32;
const FLAGS_OFFSET: u32 = std::mem::offset_of!(CpuState, flags) as u32;
const CF: u32 = FLAGS_OFFSET + std::mem::offset_of!(RFlags, cf) as u32;
const ZF: u32 = FLAGS_OFFSET + std::mem::offset_of!(RFlags, zf) as u32;
const SF: u32 = FLAGS_OFFSET + std::mem::offset_of!(RFlags, sf) as u32;
const OF: u32 = FLAGS_OFFSET + std::mem::offset_of!(RFlags, of) as u32;
const PF: u32 = FLAGS_OFFSET + std::mem::offset_of!(RFlags, pf) as u32;
const AF: u32 = FLAGS_OFFSET + std::mem::offset_of!(RFlags, af) as u32;
// Flag mask bits, as in `Op::flags_read` and `Op::flags_written`.
const CF_BIT: u8 = 1;
const ZF_BIT: u8 = 2;
const SF_BIT: u8 = 4;
const OF_BIT: u8 = 8;
const PF_BIT: u8 = 16;
const AF_BIT: u8 = 32;
const ALL_FLAGS: u8 = 0x3F;

/// LDAR Xt, [Xn]: 64-bit load-acquire, no offset form. `arm64.rs` has no
/// helper for it, so the encoder is written out here (verified against
/// `clang -target arm64-apple-darwin` + `otool -tvV`).
const LDAR_64: u32 = 0xc8df_fc00;

const NEON_EOR: u32 = 0x6e20_1c00; // EOR Vd.16B, Vn.16B, Vm.16B
const NEON_BSL: u32 = 0x6e60_1c00; // BSL Vd.16B, Vn.16B, Vm.16B
// SXTL and UXTL of the low lanes; the lane width in bits goes at bit 16.
const NEON_SXTL: u32 = 0x0f00_a400;
const NEON_UXTL: u32 = 0x2f00_a400;

fn xmm_offset(index: u8) -> u32 {
    std::mem::offset_of!(CpuState, xmm) as u32 + u32::from(index) * 16
}

fn ymm_high_offset(index: u8) -> u32 {
    std::mem::offset_of!(CpuState, ymm_high) as u32 + u32::from(index) * 16
}

fn reg_offset(index: u8) -> u32 {
    u32::from(index) * 8
}

/// Whether a VEX vector form has a native ARM64 lowering.
/// A 256-bit form is two independent 128-bit halves, low from XMM and high from
/// the YMM upper half; a 128-bit form clears the destination's upper half
/// (Intel SDM Vol. 1, 14.1.3).
fn vex_vector_native(insn: &Insn) -> bool {
    let Some(vex) = insn.vex else {
        return false;
    };
    // Scalar moves and broadcasts access less than a full vector in memory.
    match (insn.op, insn.encoding) {
        (Op::Movss | Op::Movsd, Encoding::XmmRm | Encoding::RmXmm) => {
            let width = if insn.op == Op::Movss { 4 } else { 8 };
            return vex.length == 16
                && match insn.rm {
                    Some(RmOperand::Reg(_)) => vex.source.is_some(),
                    Some(RmOperand::Mem(_)) => vex.source.is_none() && insn.rm_size == width,
                    None => false,
                };
        }
        (Op::Shufps, Encoding::XmmRmImm) => {
            // All four selectors must agree, and both halves must read the same register.
            return vex.length == 16
                && matches!(insn.imm, 0 | 0x55 | 0xaa | 0xff)
                && matches!(insn.rm, Some(RmOperand::Reg(r)) if vex.source == Some(r.index));
        }
        (Op::Vpbroadcastb, Encoding::XmmRm) => {
            return vex.source.is_none() && insn.rm_size == 1;
        }
        (Op::Vpbroadcastq, Encoding::XmmRm) => {
            return vex.source.is_none() && insn.rm_size == 8;
        }
        // SSE-style broadcasts of a scalar element: the source is one dword
        // (single) or quadword (double), the same element width the NEON
        // `DUP` lowering replicates.
        (Op::Vbroadcastss, Encoding::XmmRm) => {
            return vex.source.is_none() && insn.rm_size == 4;
        }
        (Op::Vbroadcastsd, Encoding::XmmRm) => {
            return vex.source.is_none() && insn.rm_size == 8;
        }
        (Op::Movq, Encoding::XmmRm) => {
            return vex.length == 16 && vex.source.is_none() && insn.rm_size == 8;
        }
        // VMOVQ from a general register or memory decodes as MOVD with a
        // general ModRM operand and VEX.W set.
        (Op::Movd, Encoding::XmmGpr) => return vex.length == 16,
        _ => {}
    }
    if insn.memory().is_some() && insn.rm_size != vex.length {
        return false;
    }
    match (insn.op, insn.encoding) {
        (Op::Movaps | Op::Movups | Op::Movdqa | Op::Movdqu, Encoding::XmmRm | Encoding::RmXmm) => {
            vex.source.is_none()
        }
        (op, Encoding::XmmRm) => {
            vex.source.is_some()
                && (lane_binary_rule(op).is_some_and(|rule| rule.neon.is_some())
                    || (matches!(insn.rm, Some(RmOperand::Reg(_))) && neon_unpack(op).is_some()))
        }
        _ => false,
    }
}

/// Whether the DBT runs an instruction at all. It dispatches guest services only
/// through registered imports, so a raw SYSCALL is refused.
pub fn is_translatable(insn: &Insn) -> bool {
    insn.op != Op::Syscall
}

/// Whether an instruction is lowered to ARM64. Every other decoded instruction
/// calls the shared semantics and is counted in
/// [`DbtMetrics::interpreter_fallbacks`].
/// Whether the host can execute the AArch64 CRC32C instructions used by the
/// SSE4.2 lowering. Detection is runtime state rather than a target feature so
/// translated code remains portable to ARM64 hosts without the extension.
fn crc32_native_available() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("crc")
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        false
    }
}

/// Whether a memory read-modify-write is lowered by the locked-RMW path in
/// the emitter (a CAS loop on the proven dense span, with a checked RMW
/// probe on a miss; see `Emitter::locked_rmw`). Lockable decoder forms are
/// memory-only by construction, and every form listed here writes the ModRM
/// memory operand at exactly `insn.size` bytes. `XADD`/`CMPXCHG` to memory
/// take this path with or without the LOCK prefix (a single-instruction
/// atomic update is stronger than an unlocked RMW requires, which is
/// unobservable); every other form requires `insn.lock`, because its
/// unlocked memory form already has a cheaper non-atomic lowering.
fn locked_rmw_native(insn: &Insn) -> bool {
    if insn.vex.is_some() || !matches!(insn.size, 1 | 2 | 4 | 8) || insn.rm_size != insn.size {
        return false;
    }
    let Some(operand) = insn.memory() else {
        return false;
    };
    if operand.vsib {
        return false;
    }
    match insn.op {
        Op::Add | Op::Adc | Op::Sub | Op::Sbb | Op::And | Op::Or | Op::Xor => {
            insn.lock && matches!(insn.encoding, Encoding::RmReg | Encoding::RmImm)
        }
        Op::Inc | Op::Dec | Op::Neg | Op::Not => insn.lock && insn.encoding == Encoding::Rm,
        Op::Bts | Op::Btr | Op::Btc => insn.lock && insn.encoding == Encoding::RmImm,
        Op::Xadd | Op::Cmpxchg => insn.encoding == Encoding::RmReg,
        // Memory XCHG is implicitly atomic on x86, so both prefixed and
        // unprefixed RmReg forms take the locked-RMW path.
        Op::Xchg => insn.encoding == Encoding::RmReg,
        _ => false,
    }
}

pub fn is_native(insn: &Insn) -> bool {
    // The locked-RMW forms lowered by the emitter never reach the shared
    // semantics; every other LOCK-prefixed form still does. VEX-encoded
    // forms other than the vector forms `vex_vector_native` accepts and the
    // scalar BMI2 operations lowered below also stay shared; their operation
    // may be one that is otherwise lowered.
    if locked_rmw_native(insn) {
        return true;
    }
    if !insn.lock && vex_vector_native(insn) {
        return true;
    }
    if !insn.lock && matches!(insn.op, Op::Vzeroupper | Op::Vzeroall) {
        return true;
    }
    if insn.lock
        || (insn.vex.is_some()
            && !matches!(
                insn.op,
                Op::Bextr
                    | Op::Bzhi
                    | Op::Blsi
                    | Op::Blsmsk
                    | Op::Blsr
                    | Op::Andn
                    | Op::Shlx
                    | Op::Shrx
                    | Op::Sarx
                    | Op::Rorx
                    | Op::Mulx
                    | Op::Pdep
                    | Op::Pext
            ))
    {
        return false;
    }
    let wide = matches!(insn.size, 4 | 8);
    // The bit scans work on any register or memory source, and the bit test
    // needs the index in a register.
    let scanned = matches!(insn.size, 2 | 4 | 8);
    match insn.op {
        // Narrow (8/16-bit) ALU forms are lowered on zero-extended operands
        // with width-exact flag derivation (see `Emitter::store_flags_sized`).
        Op::Add | Op::Sub | Op::Cmp | Op::And | Op::Or | Op::Xor | Op::Test => {
            matches!(insn.size, 1 | 2 | 4 | 8)
        }
        // Memory destinations included: the emitter's memory-destination
        // path stores first and then recomputes the result and flags with
        // the guest carry byte still holding its pre-instruction value,
        // because no flag store intervenes.
        Op::Adc | Op::Sbb => matches!(insn.size, 1 | 2 | 4 | 8),
        Op::Inc | Op::Dec | Op::Neg | Op::Not => matches!(insn.size, 1 | 2 | 4 | 8),
        Op::Cmov => matches!(insn.size, 2 | 4 | 8),
        // Register destinations keep the local lowering below; memory
        // destinations were accepted by `locked_rmw_native` above.
        Op::Cmpxchg => {
            matches!(insn.size, 1 | 2 | 4 | 8) && matches!(insn.rm, Some(RmOperand::Reg(_)))
        }
        Op::Mul | Op::Imul | Op::Imul2 => matches!(insn.size, 1 | 2 | 4 | 8),
        // Classic shifts/rotates in all widths and count forms (1, CL,
        // imm8); the emitter mirrors `x86_exec::shift` exactly, including
        // the masked-count-zero no-op. Double shifts take a register source
        // and a CL/imm8 count, in word-or-wider widths only.
        Op::Shl | Op::Shr | Op::Sar | Op::Rol | Op::Ror | Op::Rcl | Op::Rcr => {
            matches!(insn.size, 1 | 2 | 4 | 8)
                && matches!(
                    insn.encoding,
                    Encoding::RmImm | Encoding::RmOne | Encoding::RmCl
                )
        }
        Op::Shld | Op::Shrd => {
            matches!(insn.size, 2 | 4 | 8)
                && matches!(insn.encoding, Encoding::RmRegCl | Encoding::RmRegImm)
        }
        Op::Xchg => {
            insn.encoding == Encoding::OpReg || matches!(insn.rm, Some(RmOperand::Reg(_)))
        }
        // Register-destination XADD; the memory form takes the locked-RMW
        // path above (with or without a LOCK prefix).
        Op::Xadd => {
            matches!(insn.size, 1 | 2 | 4 | 8) && matches!(insn.rm, Some(RmOperand::Reg(_)))
        }
        Op::Crc32 => {
            crc32_native_available()
                && insn.encoding == Encoding::RegRm
                && matches!(insn.size, 2 | 4 | 8)
                && matches!(insn.rm_size, 1 | 2 | 4 | 8)
        }
        Op::Bsf | Op::Bsr | Op::Tzcnt | Op::Lzcnt | Op::Popcnt => scanned,
        // Both BT forms lower: `0F A3` takes the bit index from a register,
        // `0F BA /4` from the immediate. The immediate form is register-only
        // here because its memory form adjusts the effective address by the
        // bit index (Intel SDM Vol. 2B, "BT"), which neither the shared
        // semantics nor the emitter models; the register bit base masks the
        // index to the operand width and needs no adjustment. BTS/BTR/BTC
        // stay on the shared semantics (their immediate form may write
        // memory), except for the locked forms `locked_rmw_native` takes.
        Op::Bt => {
            scanned
                && (insn.encoding == Encoding::RmReg
                    || (insn.encoding == Encoding::RmImm
                        && matches!(insn.rm, Some(RmOperand::Reg(_)))))
        }
        Op::Blsi | Op::Blsmsk | Op::Blsr => {
            wide && insn.vex.is_some() && insn.encoding == Encoding::VvvvRm
        }
        Op::Bextr | Op::Bzhi => {
            wide && insn.vex.is_some() && insn.encoding == Encoding::RegVvvvRm
        }
        Op::Andn => wide && insn.vex.is_some() && insn.encoding == Encoding::RegVvvvRm,
        Op::Shlx | Op::Shrx | Op::Sarx => {
            wide && insn.vex.is_some() && insn.encoding == Encoding::RegVvvvRm
        }
        Op::Rorx => wide && insn.vex.is_some() && insn.encoding == Encoding::RegRmImm,
        Op::Mulx => wide && insn.vex.is_some() && insn.encoding == Encoding::RegVvvvRm,
        Op::Pdep | Op::Pext => {
            wide && insn.vex.is_some() && insn.encoding == Encoding::RegVvvvRm
        }
        Op::Pop => insn.encoding == Encoding::OpReg,
        // Native fast path for the title's clear loops: the emitter zeros a
        // proven writable dense span inline and falls back to the shared
        // semantics for every other backing. `XENORA_CLZERO_NATIVE=0`
        // restores the helper-only path for A/B runs.
        Op::Clzero => clzero_native_enabled(),
        Op::Mov
        | Op::Movbe
        | Op::Movzx
        | Op::Movsx
        | Op::Movsxd
        | Op::Lea
        | Op::Bswap
        | Op::Setcc
        | Op::Push
        | Op::Call
        | Op::Jmp
        | Op::Jcc
        | Op::Ret
        | Op::Nop
        | Op::Monitorx
        | Op::Mwaitx
        | Op::Pause
        | Op::Rdpru
        | Op::Rdpid
        | Op::Extrq
        | Op::Insertq
        // PREFETCHh is an architecturally invisible hint. The DBT consumes its
        // decoded address bytes and emits nothing, just like the interpreter.
        | Op::Prefetchnta
        | Op::Prefetcht0
        | Op::Prefetcht1
        | Op::Prefetcht2
        | Op::Lfence
        | Op::Mfence
        | Op::Sfence
        | Op::Pushfq
        | Op::Popfq
        | Op::Lahf
        | Op::Sahf
        | Op::Clc
        | Op::Stc
        | Op::Cmc
        | Op::Cld
        | Op::Std
        | Op::Leave
        | Op::Cwde
        | Op::Cdq
        | Op::Vzeroupper
        | Op::Vzeroall
        | Op::Hlt => true,
        Op::Movaps
        | Op::Movups
        | Op::Movdqa
        | Op::Movdqu
        | Op::Movntdq
        | Op::Movntdqa
        | Op::Movntps
        | Op::Ptest
        | Op::Pblendvb
        | Op::Blendvps
        | Op::Blendvpd
        | Op::Movd
        | Op::Movq
        | Op::Movss
        | Op::Movsd
        | Op::Movlps
        | Op::Movhps => true,
        op if insn.encoding == Encoding::XmmRm => {
            neon_operation(op).is_some() || neon_widening(op).is_some()
        }
        Op::Psllw
        | Op::Pslld
        | Op::Psllq
        | Op::Psrlw
        | Op::Psrld
        | Op::Psrlq
        | Op::Psraw
        | Op::Psrad => insn.encoding == Encoding::RmImmXmm,
        _ => false,
    }
}

/// NEON base word for a packed operation with identical lane semantics, and
/// whether its sources are swapped (BIC is `Vn & !Vm`, PANDN is `!dst & src`).
/// Lane-wise operations use the table generated from the x86 registry; the
/// unpack forms below remain handwritten until the registry models lane
/// permutation as its own rule family.
fn neon_operation(op: Op) -> Option<(u32, bool)> {
    if let Some(rule) = lane_binary_rule(op) {
        return rule.neon;
    }
    neon_unpack(op)
}

// VPUNPCK interleaves within each 128-bit half, even for YMM operands.
#[rustfmt::skip]
fn neon_unpack(op: Op) -> Option<(u32, bool)> {
    Some(match op {
        Op::Punpcklbw => (0x4e00_3800, false), // zip1.16b
        Op::Punpcklwd => (0x4e40_3800, false), // zip1.8h
        Op::Punpckldq => (0x4e80_3800, false), // zip1.4s
        Op::Punpcklqdq => (0x4ec0_3800, false), // zip1.2d
        Op::Punpckhbw => (0x4e00_7800, false), // zip2.16b
        Op::Punpckhwd => (0x4e40_7800, false), // zip2.8h
        Op::Punpckhdq => (0x4e80_7800, false), // zip2.4s
        Op::Punpckhqdq => (0x4ec0_7800, false), // zip2.2d
        _ => return None,
    })
}

/// Whether a PMOVSX or PMOVZX extends the sign, and the lane widths to pass
/// through, each doubling by one SXTL or UXTL.
fn neon_widening(op: Op) -> Option<(bool, &'static [u32])> {
    Some(match op {
        Op::Pmovsxbw => (true, &[8]),
        Op::Pmovsxbd => (true, &[8, 16]),
        Op::Pmovsxbq => (true, &[8, 16, 32]),
        Op::Pmovsxwd => (true, &[16]),
        Op::Pmovsxwq => (true, &[16, 32]),
        Op::Pmovsxdq => (true, &[32]),
        Op::Pmovzxbw => (false, &[8]),
        Op::Pmovzxbd => (false, &[8, 16]),
        Op::Pmovzxbq => (false, &[8, 16, 32]),
        Op::Pmovzxwd => (false, &[16]),
        Op::Pmovzxwq => (false, &[16, 32]),
        Op::Pmovzxdq => (false, &[32]),
        _ => return None,
    })
}

/// The flags a condition code tests (Intel SDM Vol. 1, Appendix B, "EFLAGS
/// Condition Codes"). The low bit only negates the test. This matches the
/// loads in [`Emitter::load_condition`].
fn condition_flags(code: u8) -> u8 {
    match (code >> 1) & 7 {
        0 => OF_BIT,
        1 => CF_BIT,
        2 => ZF_BIT,
        3 => CF_BIT | ZF_BIT,
        4 => SF_BIT,
        5 => PF_BIT,
        6 => SF_BIT | OF_BIT,
        _ => ZF_BIT | SF_BIT | OF_BIT,
    }
}

/// The flags an instruction reads. A conditional instruction reads only the
/// flags of its condition; the table value is the union over all conditions.
fn flags_read(insn: &Insn) -> u8 {
    match insn.op {
        Op::Setcc | Op::Cmov | Op::Jcc => condition_flags(insn.condition),
        op => op.flags_read(),
    }
}

/// Whether the block can stop at or inside this instruction, so that every
/// flag must hold its architectural value before it runs. VEX forms run on the
/// shared semantics, which can report an illegal instruction for them.
fn may_leave_block(insn: &Insn) -> bool {
    insn.op.is_terminator()
        || insn.memory().is_some()
        || matches!(
            insn.op,
            Op::Push | Op::Pop | Op::Leave | Op::Pushfq | Op::Popfq
        )
        || insn.op.can_fault()
        || insn.vex.is_some()
}

/// For each instruction, the flags it produces that can be observed: a later
/// instruction reads them, or the block may stop before a later instruction
/// writes them. The others need not be stored. Every flag is live at the end
/// of the block, so the guest state at every block boundary, fault and budget
/// stop is unchanged.
fn flags_live_after(insns: &[Insn]) -> [u8; MAX_BLOCK_INSTRUCTIONS] {
    let mut live = ALL_FLAGS;
    let mut after = [ALL_FLAGS; MAX_BLOCK_INSTRUCTIONS];
    for (index, insn) in insns.iter().enumerate().rev() {
        after[index] = live;
        live = if may_leave_block(insn) {
            ALL_FLAGS
        } else {
            (live & !insn.op.flags_written()) | flags_read(insn)
        };
    }
    after
}

#[cfg(test)]
mod lock_spin_polling_tests {
    use super::*;

    const BASE: u64 = 0x1000;

    fn decoded(code: &[u8]) -> Vec<Insn> {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(BASE, code.len(), MemoryPermissions::READ_EXECUTE, code)
            .unwrap();
        let mut insns = Vec::new();
        decode_block(&memory, BASE, MAX_BLOCK_INSTRUCTIONS, &mut insns)
            .unwrap_or_else(|e| panic!("test bytes must decode as a block: {code:02x?}: {e:?}"));
        insns
    }

    fn classified(code: &[u8]) -> Option<u64> {
        polling_loop_backedge(&decoded(code))
    }

    #[test]
    fn plain_load_spin_on_a_lock_word_classifies_without_pause() {
        // mov eax, [rcx]; test eax, eax; jne L — no PAUSE, no LOCK prefix:
        // the backedge slice break is what lets the holder run.
        assert_eq!(
            classified(&[0x8B, 0x01, 0x84, 0xC0, 0x75, 0xFA, 0xF4]),
            Some(BASE)
        );
        // cmp dword [rcx], 0; jne L — the polled word is read by the
        // compare itself, with no register load.
        assert_eq!(
            classified(&[0x83, 0x39, 0x00, 0x75, 0xFB, 0xF4]),
            Some(BASE)
        );
        // test dword [rcx], 1; jne L (the F7 form takes a 32-bit immediate)
        assert_eq!(
            classified(&[0xF7, 0x01, 0x01, 0x00, 0x00, 0x00, 0x75, 0xF8, 0xF4]),
            Some(BASE)
        );
    }

    #[test]
    fn locked_atomic_loops_are_exempt_from_the_slice_break() {
        // L: lock cmpxchg [rcx], edx; jne L
        assert_eq!(
            classified(&[0xF0, 0x0F, 0xB1, 0x11, 0x75, 0xFA, 0xF4]),
            None
        );
        // L: lock xchg [rcx], eax; jne L
        assert_eq!(classified(&[0xF0, 0x87, 0x01, 0x75, 0xFA, 0xF4]), None);
        // L: lock inc dword [rcx]; jne L
        assert_eq!(classified(&[0xF0, 0xFF, 0x01, 0x75, 0xFA, 0xF4]), None);
        // Unlocked cmpxchg to memory is not a polling read either.
        assert_eq!(classified(&[0x0F, 0xB1, 0x11, 0x75, 0xFB, 0xF4]), None);
        // A register-only cmpxchg loop carries no external read.
        assert_eq!(classified(&[0x0F, 0xB1, 0xD1, 0x75, 0xFB, 0xF4]), None);
    }

    #[test]
    fn lock_prefix_on_any_loop_instruction_disqualifies() {
        // The decoder only sets `lock` on lockable memory forms, whose ops
        // the classifier already rejects; stamp it onto an otherwise
        // polling shape to prove the explicit guard, on the body load and
        // on the backedge itself.
        let plain = [0x8B, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9, 0xF4];
        let mut on_load = decoded(&plain);
        on_load[0].lock = true;
        assert_eq!(polling_loop_backedge(&on_load), None);
        let mut on_backedge = decoded(&plain);
        let last = on_backedge.len() - 1;
        on_backedge[last].lock = true;
        assert_eq!(polling_loop_backedge(&on_backedge), None);
    }

    #[test]
    fn lock_spin_scopes_the_exemption_to_the_loop_body() {
        // Owner check via TLS runs once before the spin head:
        //   mov rax, gs:[0]; test eax, eax
        // L: mov eax, [rcx]; cmp eax, 8; jne L
        // The pre-head TLS load does not exempt the plain spin.
        assert_eq!(
            classified(&[
                0x65, 0x48, 0x8B, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x85, 0xC0, 0x8B, 0x01, 0x83,
                0xF8, 0x08, 0x75, 0xF9, 0xF4,
            ]),
            Some(BASE + 11)
        );
        // A failed locked attempt before the head, then a plain spin on
        // the same word back to the spin head only:
        //   lock cmpxchg [rcx], edx
        // L: mov eax, [rcx]; cmp eax, 8; jne L
        assert_eq!(
            classified(&[
                0xF0, 0x0F, 0xB1, 0x11, 0x8B, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9, 0xF4,
            ]),
            Some(BASE + 4)
        );
    }

    #[test]
    fn pause_spin_is_not_double_classified() {
        // mov eax, [rcx]; pause; cmp eax, 8; jne L — PAUSE already ends
        // the slice natively, so the polling classifier stays out.
        assert_eq!(
            classified(&[0x8B, 0x01, 0xF3, 0x90, 0x83, 0xF8, 0x08, 0x75, 0xF7, 0xF4]),
            None
        );
    }

    #[test]
    fn memory_cmpxchg_lowers_to_the_locked_rmw_path() {
        // Locked and unlocked memory CMPXCHG lower to the locked-RMW CAS
        // path (see `locked_rmw_native`); neither is a polling read, so the
        // loop classifier above still rejects a spin built on one. The
        // register form keeps its own native lowering.
        for code in [
            &[0xF0, 0x0F, 0xB1, 0x11, 0xF4][..],
            &[0x0F, 0xB1, 0x11, 0xF4][..],
        ] {
            let insns = decoded(code);
            assert_eq!(insns[0].op, Op::Cmpxchg);
            assert!(locked_rmw_native(&insns[0]), "{code:02x?}");
            assert!(is_native(&insns[0]), "{code:02x?}");
            assert_eq!(polling_loop_backedge(&insns), None, "{code:02x?}");
        }
        let register = decoded(&[0x0F, 0xB1, 0xD1, 0xF4]);
        assert!(is_native(&register[0]));
        assert!(!locked_rmw_native(&register[0]));
    }

    #[test]
    fn locked_and_narrow_native_classification_matrix() {
        // Every locked-RMW shape the emitter lowers classifies native;
        // locked forms outside that set (CMPXCHG8B to memory) still fall
        // back, and so do the shapes the task leaves shared.
        for (code, expected) in [
            // lock add [rcx], edx / lock add byte [rcx], imm8
            (&[0xF0, 0x01, 0x11, 0xF4][..], true),
            (&[0xF0, 0x80, 0x01, 0x01, 0xF4][..], true),
            // lock inc dword [rcx]; lock inc byte [rcx]
            (&[0xF0, 0xFF, 0x01, 0xF4][..], true),
            (&[0xF0, 0xFE, 0x01, 0xF4][..], true),
            // lock xadd [rcx], edx (lock optional for the RMW path)
            (&[0xF0, 0x0F, 0xC1, 0x11, 0xF4][..], true),
            (&[0x0F, 0xC1, 0x11, 0xF4][..], true),
            // lock xchg [rcx], edx; and the unprefixed form, which is
            // implicitly atomic on x86 and lowers through the same path.
            (&[0xF0, 0x87, 0x11, 0xF4][..], true),
            (&[0x87, 0x11, 0xF4][..], true),
            // lock neg / not dword [rcx]
            (&[0xF0, 0xF7, 0x19, 0xF4][..], true),
            (&[0xF0, 0xF7, 0x11, 0xF4][..], true),
            // lock bts dword [rcx], 3 (0F BA /5)
            (&[0xF0, 0x0F, 0xBA, 0x29, 0x03, 0xF4][..], true),
            // lock cmpxchg8b [rcx] stays on the shared semantics.
            (&[0xF0, 0x0F, 0xC7, 0x09, 0xF4][..], false),
            // Narrow ALU: add ax, 1 / add al, 1 / inc ah / adc byte [rax], 1.
            (&[0x66, 0x83, 0xC0, 0x01, 0xF4][..], true),
            (&[0x04, 0x01, 0xF4][..], true),
            (&[0xFE, 0xC4, 0xF4][..], true),
            (&[0x80, 0x10, 0x01, 0xF4][..], true),
            // cmov word only (there is no 8-bit CMOV).
            (&[0x66, 0x0F, 0x44, 0xC1, 0xF4][..], true),
        ] {
            let insns = decoded(code);
            assert_eq!(is_native(&insns[0]), expected, "{code:02x?}");
        }
        // The locked shapes really are the gated ones: stripping the LOCK
        // prefix from a locked ALU form keeps it native through the plain
        // ALU lowering, never through the RMW path.
        let unlocked = decoded(&[0x01, 0x11, 0xF4]);
        assert!(!unlocked[0].lock && !locked_rmw_native(&unlocked[0]));
        assert!(is_native(&unlocked[0]));
    }

    #[test]
    fn memory_indirect_call_and_jmp_are_indirect_dispatches() {
        // call qword [rcx] (FF /2) and jmp qword [rcx] (FF /4): the
        // DispatchX shape, target read through guest memory.
        let call_mem = decoded(&[0xFF, 0x11, 0xF4]);
        assert_eq!(call_mem[0].op, Op::Call);
        assert!(is_memory_indirect_dispatch(&call_mem[0]));
        let jmp_mem = decoded(&[0xFF, 0x21, 0xF4]);
        assert_eq!(jmp_mem[0].op, Op::Jmp);
        assert!(is_memory_indirect_dispatch(&jmp_mem[0]));
        // call rax (FF /2, register): target is not in guest memory.
        let call_reg = decoded(&[0xFF, 0xD0, 0xF4]);
        assert_eq!(call_reg[0].op, Op::Call);
        assert!(!is_memory_indirect_dispatch(&call_reg[0]));
        // Direct relative call/jmp carry their target in the encoding.
        let call_rel = decoded(&[0xE8, 0x00, 0x00, 0x00, 0x00, 0xF4]);
        assert!(!is_memory_indirect_dispatch(&call_rel[0]));
        let jmp_rel = decoded(&[0xEB, 0x00, 0xF4]);
        assert!(!is_memory_indirect_dispatch(&jmp_rel[0]));
        // The lock-spin classifier is preserved: a plain load spin on a
        // lock word still classifies, and a locked atomic loop still
        // does not.
        assert_eq!(
            classified(&[0x8B, 0x01, 0x84, 0xC0, 0x75, 0xFA, 0xF4]),
            Some(BASE)
        );
        assert_eq!(
            classified(&[0xF0, 0x0F, 0xB1, 0x11, 0x75, 0xFA, 0xF4]),
            None
        );
    }

    #[test]
    fn backedge_memory_reads_force_shared_without_reclassifying_the_loop() {
        fn read_head(code: &[u8]) -> Option<usize> {
            loop_heads(&decoded(code)).read
        }
        // PAUSE poll: mov eax, [rcx]; pause; cmp eax, 8; jne L — still not
        // a classified polling loop (PAUSE ends its slice natively), but
        // the load's freshness is forced on every chained iteration.
        let pause_poll = decoded(&[0x8B, 0x01, 0xF3, 0x90, 0x83, 0xF8, 0x08, 0x75, 0xF7, 0xF4]);
        assert_eq!(polling_loop_backedge(&pause_poll), None);
        assert!(is_memory_read(&pause_poll[0]));
        assert!(!is_memory_read(&pause_poll[1]));
        // The block ends at the pause (its slice break), so the jne
        // backedge is in the next linked block: no backedge head here,
        // and the load re-executes through the dispatcher each
        // iteration where the epoch check guards the inline cache.
        assert_eq!(loop_heads(&pause_poll).read, None);
        // Arithmetic poll: mov eax, [rcx]; inc eax; cmp eax, 8; jne L —
        // arithmetic carries loop state, so no slice break, but the
        // load is still re-read through the shared semantics.
        let arithmetic_poll =
            decoded(&[0x8B, 0x01, 0xFF, 0xC0, 0x83, 0xF8, 0x08, 0x75, 0xF7, 0xF4]);
        assert_eq!(polling_loop_backedge(&arithmetic_poll), None);
        assert_eq!(
            read_head(&[0x8B, 0x01, 0xFF, 0xC0, 0x83, 0xF8, 0x08, 0x75, 0xF7, 0xF4]),
            Some(0)
        );
        // A forward exit branch is not a backedge.
        assert_eq!(
            read_head(&[0x8B, 0x01, 0x83, 0xF8, 0x08, 0x74, 0x02, 0xF4]),
            None
        );
        // A store-only loop reads no external word.
        assert_eq!(
            read_head(&[0x89, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF7, 0xF4]),
            None
        );
        // A register-only loop reads no guest memory.
        assert_eq!(read_head(&[0x8B, 0xC1, 0x84, 0xC0, 0x75, 0xFA, 0xF4]), None);
        // The preserved guards are untouched: a plain load spin still
        // classifies, a locked atomic loop still does not, and a memory
        // indirect dispatch is still forced shared.
        assert_eq!(
            classified(&[0x8B, 0x01, 0x84, 0xC0, 0x75, 0xFA, 0xF4]),
            Some(BASE)
        );
        assert_eq!(
            classified(&[0xF0, 0x0F, 0xB1, 0x11, 0x75, 0xFA, 0xF4]),
            None
        );
        let call_mem = decoded(&[0xFF, 0x11, 0xF4]);
        assert!(is_memory_indirect_dispatch(&call_mem[0]));
    }
}

#[cfg(test)]
mod link_stub_tests {
    use super::*;

    /// The link stub reads the target epoch with a load-acquire before it
    /// reads the target body. A plain LDR plus the epoch compare's
    /// conditional branch orders the two loads only by control dependency,
    /// which the ARMv8 memory model does not order: a sibling host thread
    /// could observe the newly published epoch together with the old body.
    #[test]
    fn link_stub_epoch_load_is_acquire_and_precedes_the_body_load() {
        let mut asm = Arm64Assembler::new();
        let mut links = BlockLinks::vacant();
        emit_link_exit(&mut asm, &mut links, &[0x2000], 4, 0x1000);
        let words = asm.instructions();

        let acquire = LDAR_64 | (u32::from(X12) << 5) | u32::from(X13);
        let epoch_at = words
            .iter()
            .position(|&word| word == acquire)
            .unwrap_or_else(|| panic!("no LDAR X13, [X12]: {words:08x?}"));
        // The epoch access must not also appear as a plain load.
        let plain = 0xf940_0000 | (u32::from(X12) << 5) | u32::from(X13);
        assert!(
            !words.contains(&plain),
            "epoch read is still a plain LDR: {words:08x?}"
        );

        let body = 0xf940_0000
            | (((TARGET_BODY_OFFSET / 8) & 0x0fff) << 10)
            | (u32::from(X12) << 5)
            | u32::from(X13);
        let body_at = words
            .iter()
            .position(|&word| word == body)
            .expect("body load");
        assert!(epoch_at < body_at, "body load before the epoch acquire");

        // The epoch-first check is kept: a conditional branch to the exit
        // sits between the acquire and the body load (the `b.ne` on a
        // mismatched epoch; the budget check is a `b.cc`).
        assert!(
            words[epoch_at..body_at]
                .iter()
                .any(|&word| word & 0xff00_001f == 0x5400_0001),
            "no B.NE between the epoch acquire and the body load: {words:08x?}"
        );
    }
}

#[cfg(test)]
mod loop_head_tests {
    use super::*;

    const BASE: u64 = 0x1000;

    fn decoded(code: &[u8]) -> Vec<Insn> {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(BASE, code.len(), MemoryPermissions::READ_EXECUTE, code)
            .unwrap();
        let mut insns = Vec::new();
        decode_block(&memory, BASE, MAX_BLOCK_INSTRUCTIONS, &mut insns)
            .unwrap_or_else(|e| panic!("test bytes must decode as a block: {code:02x?}: {e:?}"));
        insns
    }

    fn reset_loop_classifications() {
        LOOP_CLASSIFICATIONS.with(|count| count.set(0));
    }

    fn loop_classifications() -> usize {
        LOOP_CLASSIFICATIONS.with(std::cell::Cell::get)
    }

    /// The emit loop uses the polling head for the per-instruction forcing
    /// decisions and the exit-stub decision uses it again. Both now read one
    /// classification pass: before, a full linked block scanned itself twice.
    #[test]
    fn a_full_block_is_classified_once_for_both_consumers() {
        // add rax, 1; jne back to the start: a self-backedge with no memory
        // read, so both rules answer None and the exit stub emits its slots.
        let insns = decoded(&[0x48, 0x83, 0xC0, 0x01, 0x75, 0xFA]);
        assert_eq!(insns.len(), 2);
        let arena = SharedLinkArena::new();
        let links = arena.allocate(BASE, false);
        assert!(!links.is_null());
        let mut asm = Arm64Assembler::new();
        let mut guards = Vec::new();
        reset_loop_classifications();
        // SAFETY: the record is owned by `arena`, which outlives this call,
        // and no emitted code runs here.
        let _ = emit_translation_words(
            &mut asm,
            &mut guards,
            &insns,
            BASE + 6,
            MAX_BLOCK_INSTRUCTIONS,
            Some(unsafe { &mut *links }),
        );
        assert_eq!(loop_classifications(), 1);
    }

    /// The pre-classified entry point keeps the polling rule: a classified
    /// loop gets no static successors, so its exit edge goes to the
    /// dispatcher and its backedge can be slice-broken.
    #[test]
    fn a_polling_backedge_withholds_static_successors() {
        // mov eax, [rcx]; test eax, eax; jne back.
        let polling = decoded(&[0x8B, 0x01, 0x84, 0xC0, 0x75, 0xFA]);
        assert_eq!(polling_loop_head(&polling), Some(0));
        assert_eq!(static_successors(&polling, BASE + 6), ([0; 2], 0));
        // The same backedge with arithmetic in the body is not a polling
        // loop, so the exit stub keeps both successors.
        let plain = decoded(&[0x48, 0x83, 0xC0, 0x01, 0x75, 0xFA]);
        assert_eq!(polling_loop_head(&plain), None);
        assert_eq!(static_successors(&plain, BASE + 6), ([BASE, BASE + 6], 2));
    }
}
