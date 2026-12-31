/// Bit 63 of `BlockContext::fast_host_base`: the inline store's writable
/// mark. [`BlockContext`] has no spare word for a second proof, so the mark
/// rides in a bit no host pointer ever carries (userspace pointers are
/// below 2^63). It is set only after a store has succeeded on a span wholly
/// inside the cached region in the current epoch: by `fast_store_probe`
/// when it fills the cache for a dense writable region, and again by
/// emitted code after the probe returns (see
/// `Emitter::emit_store_writable_mark`, which re-checks epoch, span and the
/// code hull before setting it). It is cleared whenever `fast_load_probe`
/// refills the cache, because the refill overwrites the whole word. The
/// inline load clears the bit before forming its address, and the inline
/// store requires it before writing. Guest code cannot set it: no guest
/// store targets the block context.
const FAST_WRITABLE_BIT: u64 = 1 << 63;

/// ARM64 `yield` (HINT #1): the host spin-loop hint PAUSE lowers to.
const ARM64_YIELD: u32 = 0xD503_203F;

const BLOCK_CTX_CODE_START_OFFSET: u32 = std::mem::offset_of!(BlockContext, code_start) as u32;
const BLOCK_CTX_CODE_END_OFFSET: u32 = std::mem::offset_of!(BlockContext, code_end) as u32;

/// Emits one block. X19 holds the CPU state and X20 the block context; X21 is
/// the only guest value kept across helper calls.
struct Emitter<'a> {
    asm: &'a mut Arm64Assembler,
    fault_guards: Vec<usize>,
    /// False as soon as a host address, helper pointer or decoded-instruction
    /// pointer is emitted. Only portable blocks may enter the on-disk cache.
    portable: bool,
    /// Backedge target when this block is a polling loop iteration (see
    /// `polling_loop_backedge` in translate.rs). A taken branch to it sets
    /// `wait_hint`, ending a scheduled slice at the backedge. Memory reads
    /// at or after this loop head never take the inline dense-span load
    /// cache: dispatch forces them to the shared semantics, and
    /// `load_rm` refuses the inline path for them as well.
    spin_backedge: Option<u64>,
}

impl Emitter<'_> {
    fn call_helper(&mut self, helper: u64) {
        self.portable = false;
        self.asm.mov_reg_64(X0, X20);
        self.asm.load_imm_64(X4, helper);
        self.asm.blr(X4);
    }

    fn watch_pc(&mut self, insn: &Insn) {
        if va_watch_enabled() {
            self.asm.load_imm_64(X1, insn.rip);
            self.call_helper(watch_set_pc as *const () as u64);
        }
    }

    /// PC-watch block entry, emitted only ahead of a block's first
    /// instruction (`completed == 0` at both call sites in `translate.rs`).
    /// A link branches to the block body, which starts at that first
    /// instruction's code, so linked and dispatcher entries alike pass
    /// through this call exactly once per entry.
    fn block_entry_watch(&mut self, insn: &Insn) {
        if pc_watch_enabled() {
            self.asm.load_imm_64(X1, insn.rip);
            self.call_helper(watch_pc_block_entry as *const () as u64);
        }
    }

    /// Link-aware waiter trace: emitted immediately before the traced
    /// instruction, so it runs wherever that instruction does - including
    /// inside a chained block that never returns to the dispatcher. The
    /// block-entry hook in the dispatcher is only a lower bound once
    /// blocks are linked; this hook is the exact count. Diagnostic only,
    /// gated by `XENORA_WAIT_TRACE_RIP` at translation time.
    fn wait_trace(&mut self, insn: &Insn) {
        self.asm.mov_reg_64(X1, X19);
        self.asm.load_imm_64(X2, insn.rip);
        self.call_helper(wait_trace_instruction as *const () as u64);
    }

    fn guard(&mut self, insn: &Insn, completed: usize) {
        emit_fault_guard(self.asm, &mut self.fault_guards, completed, insn.rip);
    }

    /// Execute through the shared semantics.
    fn call_semantics(&mut self, insn: &Insn, completed: usize) {
        if completed == 0 {
            self.block_entry_watch(insn);
        }
        self.watch_pc(insn);
        // CLWB fast path (an earlier emulator patches CLWB to NOP on the first
        // VEH trap, cutting 2M+ traps to 4): the shared semantics only
        // reads one byte at the effective address, SeqCst-fences, and
        // discards it — a cache writeback moves no guest-visible state on
        // coherent host memory, and guest fences still lower to DMB. So
        // emit the inline dense-span load with the byte thrown away: a
        // cache hit is one LDRB with no helper call, and a miss runs the
        // checked probe, so an unmapped address faults exactly as the
        // shared read does. A polling-body or LOCK-prefixed form keeps
        // the shared path below.
        if insn.op == Op::Clwb
            && !insn.lock
            && !self.spin_backedge.is_some_and(|head| insn.rip >= head)
            && let Some(RmOperand::Mem(operand)) = insn.rm
        {
            self.effective_address(&operand, true);
            self.emit_inline_load(X9, insn, completed, 1);
            return;
        }
        self.asm.mov_reg_64(X1, X19);
        self.asm
            .load_imm_64(X2, std::ptr::from_ref(insn) as usize as u64);
        let helper = if matches!(insn.op, Op::Addps | Op::Mulps)
            && insn.encoding == Encoding::XmmRm
            && insn.vex.is_none()
            && !insn.lock
            && matches!(insn.rm, Some(RmOperand::Reg(_)))
        {
            // Precise legacy packed arithmetic with a register source only
            // reads and writes CPU state. It cannot change translated bytes.
            execute_helper::<true> as *const ()
        } else {
            execute_helper::<false> as *const ()
        };
        self.call_helper(helper as u64);
        self.guard(insn, completed);
        // PAUSE/MWAITX normally lower natively and set `wait_hint`
        // themselves; one that reaches the shared semantics (e.g. with a
        // LOCK prefix) sets the same word here, after the fault guard, so
        // the dispatcher ends a scheduled slice at this block boundary
        // instead of re-dispatching the spin until the budget is spent.
        if matches!(insn.op, Op::Pause | Op::Mwaitx) {
            if insn.op == Op::Pause {
                self.asm.emit(ARM64_YIELD);
            }
            self.asm.load_imm_64(X9, 1);
            self.asm.str_uoff_64(
                X9,
                X20,
                std::mem::offset_of!(BlockContext, wait_hint) as u32,
            );
        }
    }

    /// Load a register operand into `xd`, with AH/CH/DH/BH in bits 7:0. Bits
    /// above the operand width are not cleared.
    fn load_reg(&mut self, xd: u8, reg: RegOperand) {
        self.asm.ldr_uoff_64(xd, X19, reg_offset(reg.index));
        if reg.high {
            self.asm.lsr_imm_64(xd, xd, 8);
        }
    }

    /// Store `xs` (not X13 or X14) with x86 partial-register rules.
    fn store_reg(&mut self, reg: RegOperand, size: u8, xs: u8) {
        let offset = reg_offset(reg.index);
        match size {
            8 => self.asm.str_uoff_64(xs, X19, offset),
            4 => {
                self.asm.mov_reg_32(X13, xs);
                self.asm.str_uoff_64(X13, X19, offset);
            }
            2 => {
                self.asm.uxth_32(X13, xs);
                self.asm.ldr_uoff_64(X14, X19, offset);
                self.asm.load_imm_64(X15, !0xFFFF);
                self.asm.and_reg_64(X14, X14, X15);
                self.asm.orr_reg_64(X13, X13, X14);
                self.asm.str_uoff_64(X13, X19, offset);
            }
            _ => self.asm.strb_uoff(xs, X19, offset + u32::from(reg.high)),
        }
    }

    /// Zero-extend the low `size` bytes of `xd` to the full 64-bit register.
    ///
    /// An operation narrower than the register reads only the low bytes of its
    /// source, so the bits above them must not take part in a bit scan.
    fn zero_extend(&mut self, xd: u8, size: u8) {
        match size {
            8 => {}
            4 => self.asm.mov_reg_32(xd, xd),
            2 => self.asm.uxth_32(xd, xd),
            _ => self.asm.uxtb_32(xd, xd),
        }
    }

    /// Effective address into X1, clobbering X9.
    fn effective_address(&mut self, operand: &MemOperand, with_segment: bool) {
        let asm = &mut *self.asm;
        match operand.base {
            Some(base) => {
                asm.ldr_uoff_64(X1, X19, reg_offset(base));
                let disp = operand.disp;
                if (1..=4095).contains(&disp) {
                    asm.add_imm_64(X1, X1, disp as u16);
                } else if (-4095..=-1).contains(&disp) {
                    asm.sub_imm_64(X1, X1, -disp as u16);
                } else if disp != 0 {
                    asm.load_imm_64(X9, disp as u64);
                    asm.add_reg_64(X1, X1, X9);
                }
            }
            None => asm.load_imm_64(X1, operand.disp as u64),
        }
        if let Some((index, scale)) = operand.index {
            asm.ldr_uoff_64(X9, X19, reg_offset(index));
            if scale > 0 {
                asm.add_reg_shifted_64(X1, X1, X9, scale);
            } else {
                asm.add_reg_64(X1, X1, X9);
            }
        }
        // A 67H address-size override truncates the computed effective
        // address to 32 bits and zero-extends it, before any segment base is
        // added (Intel SDM Vol. 1, section 3.3.7.1 and Vol. 2A, 2.2.1.6). A
        // 32-bit register write zero-extends on ARM64.
        if operand.addr32 {
            asm.mov_reg_32(X1, X1);
        }
        if with_segment && let Some(segment) = operand.segment {
            let offset = match segment {
                Segment::Fs => FS_BASE_OFFSET,
                Segment::Gs => GS_BASE_OFFSET,
            };
            asm.ldr_uoff_64(X9, X19, offset);
            asm.add_reg_64(X1, X1, X9);
        }
    }

    /// Load the ModRM operand into `xd`. A register is loaded whole; a memory
    /// operand is zero-extended.
    fn load_rm(&mut self, xd: u8, insn: &Insn, completed: usize) {
        match insn.rm {
            Some(RmOperand::Reg(reg)) => self.load_reg(xd, reg),
            Some(RmOperand::Mem(operand)) => {
                self.effective_address(&operand, true);
                // A load in a classified polling-loop body (its RIP is at
                // or after the loop head, which is the backedge target)
                // must re-read through checked guest memory every
                // iteration, never through the cached dense-span proof.
                // Dispatch already forces such loads to the shared
                // semantics; this guard keeps the invariant if one ever
                // reaches `lower` again. The same refusal covers a
                // memory-indirect dispatch (`call [rcx]`, `jmp [rip+…]`):
                // its target word is control flow, and serving it from
                // the cache would send post-opening indirect dispatches
                // to a stale address (the DispatchX shape documented on
                // `is_memory_indirect_dispatch` in translate.rs). Pattern
                // after SixNG `crates/sixng-core/src/bounds.rs`
                // (`walk`/`geometry` re-resolve every embedded pointer
                // through `sys_off` and pre-check each span before any
                // dereference) and `gfx10.rs` (`untile_slice` fetches
                // only through a guarded `src.get(..)`): a cached or
                // embedded address is never trusted for a fresh read.
                let must_reread = self.spin_backedge.is_some_and(|head| insn.rip >= head)
                    || is_memory_indirect_dispatch(insn);
                match inline_load_size(insn) {
                    // The effective address is already in X1, segment base
                    // included, so the inline guard compares the address the
                    // helper would have received.
                    Some(size) if !must_reread => self.emit_inline_load(xd, insn, completed, size),
                    // No inline form, or a load refused above: the checked
                    // load helper reads current guest memory.
                    _ => {
                        self.call_helper(load_helper(insn.rm_size));
                        self.guard(insn, completed);
                        self.asm.mov_reg_64(xd, X0);
                    }
                }
            }
            None => {}
        }
    }

    /// Inline load of `size` bytes from the effective address in X1 into
    /// `xd`, zero-extended. On a hit — the address lies wholly inside one of
    /// the two dense regions mirrored in the block context for the current
    /// epoch (most recently proven first) — a single ARM64 load reads the
    /// host bytes directly; unaligned accesses are ordinary LDRs to normal
    /// memory. Every miss (different epoch, stopped chain, address outside
    /// both regions, or a span straddling a region's end, overflow
    /// included) falls through to [`fast_load_probe`], which performs the
    /// access with the ordinary helpers' fault semantics and refreshes the
    /// cache. The checks never write X1, so the probe receives the same
    /// address the helper path would have.
    fn emit_inline_load(&mut self, xd: u8, insn: &Insn, completed: usize, size: u8) {
        let done_branch;
        let miss_label;
        {
            let asm = &mut *self.asm;
            // Epoch unchanged. One compare suffices: `fast_epoch` is
            // stamped only by the probes under a live epoch (never the
            // stopped MAX, and zero-initialised with an empty span), so
            // equality with the current epoch already implies neither span
            // is stopped.
            asm.ldr_uoff_64(X13, X20, BLOCK_CTX_FAST_EPOCH_OFFSET);
            asm.ldr_uoff_64(X14, X20, BLOCK_CTX_EPOCH_OFFSET);
            asm.cmp_reg_64(X13, X14);
            let epoch_miss = asm.current_offset();
            asm.b_cond(Condition::Ne, 0);
            // Bounds compare per mirrored span: offset = address -
            // guest_base (wrapping huge below the base), span = guest_end -
            // guest_base. The access fits iff offset + size <= span; the
            // flag-setting add rejects the wrap case (an address below the
            // base within `size` of it), and every other below-base address
            // lands above the span in the unsigned compare. X12 holds the
            // operand width for both checks. A failed first span falls
            // through to the second; a failed second span to the probe.
            asm.movz_64(X12, u16::from(size), 0);
            let mirrors = [
                (
                    BLOCK_CTX_FAST_GUEST_BASE_OFFSET,
                    BLOCK_CTX_FAST_GUEST_END_OFFSET,
                    BLOCK_CTX_FAST_HOST_BASE_OFFSET,
                ),
                (
                    BLOCK_CTX_FAST_GUEST_BASE2_OFFSET,
                    BLOCK_CTX_FAST_GUEST_END2_OFFSET,
                    BLOCK_CTX_FAST_HOST_BASE2_OFFSET,
                ),
            ];
            let mut span_misses = [[(0usize, Condition::Al); 2]; 2];
            let mut span_loads = [0usize; 2];
            for (index, &(base, end, host)) in mirrors.iter().enumerate() {
                if index > 0 {
                    let here = asm.current_offset();
                    for &(site, condition) in &span_misses[index - 1] {
                        asm.patch_b_cond(site, condition, here as i32 - site as i32);
                    }
                }
                asm.ldr_uoff_64(X9, X20, base);
                asm.ldr_uoff_64(X10, X20, end);
                asm.sub_reg_64(X10, X10, X9);
                asm.sub_reg_64(X11, X1, X9);
                asm.adds_reg_64(X11, X11, X12);
                span_misses[index][0] = (asm.current_offset(), Condition::Cs);
                asm.b_cond(Condition::Cs, 0);
                asm.cmp_reg_64(X11, X10);
                span_misses[index][1] = (asm.current_offset(), Condition::Hi);
                asm.b_cond(Condition::Hi, 0);
                // Host address = host_base + (address - guest_base). The
                // cached word may carry the inline store's writable mark in
                // bit 63 (see [`FAST_WRITABLE_BIT`]); clear it before
                // forming the address so a load on a store-proven span
                // reads the same bytes a store just wrote. X10 held the
                // span length for the bounds check above and is dead here.
                asm.ldr_uoff_64(X13, X20, host);
                asm.load_imm_64(X10, !FAST_WRITABLE_BIT);
                asm.and_reg_64(X13, X13, X10);
                asm.sub_reg_64(X14, X1, X9);
                asm.add_reg_64(X14, X13, X14);
                span_loads[index] = asm.current_offset();
                asm.b(0);
            }
            // Shared load: both span checks that passed arrive here with
            // X14 holding the host address.
            let load_label = asm.current_offset();
            for site in span_loads {
                asm.patch_b(site, load_label as i32 - site as i32);
            }
            // LDRH (unsigned offset) at offset 0; the assembler has no
            // 16-bit form. The 8/32/64-bit forms zero-extend into `xd`
            // exactly as the load helpers do.
            match size {
                1 => asm.ldrb_uoff(xd, X14, 0),
                2 => {
                    asm.emit(0x7940_0000 | ((u32::from(X14) & 0x1f) << 5) | (u32::from(xd) & 0x1f))
                }
                4 => asm.ldr_uoff_32(xd, X14, 0),
                _ => asm.ldr_uoff_64(xd, X14, 0),
            }
            if va_watch_enabled() {
                // X1 still holds the EA. Return the actual loaded value
                // through X0 without re-reading guest memory.
                asm.mov_reg_64(X2, xd);
                asm.movz_64(X3, u16::from(size), 0);
                asm.mov_reg_64(X0, X20);
                asm.load_imm_64(X4, watch_inline_load as *const () as u64);
                asm.blr(X4);
                asm.mov_reg_64(xd, X0);
            }
            done_branch = asm.current_offset();
            asm.b(0);
            miss_label = asm.current_offset();
            asm.patch_b_cond(epoch_miss, Condition::Ne, miss_label as i32 - epoch_miss as i32);
            for &(site, condition) in &span_misses[1] {
                asm.patch_b_cond(site, condition, miss_label as i32 - site as i32);
            }
        }
        // Probe miss: X1 still holds the effective address; X2 carries the
        // operand width. The probe faults exactly as the load helper would,
        // and the shared fault guard then exits the block identically.
        self.asm.movz_64(X2, u16::from(size), 0);
        self.call_helper(fast_load_probe as *const () as u64);
        self.guard(insn, completed);
        self.asm.mov_reg_64(xd, X0);
        let done = self.asm.current_offset();
        self.asm
            .patch_b(done_branch, done as i32 - done_branch as i32);
    }

    /// The epoch/span(/writable/code-hull) checks shared by the inline
    /// store and by [`Self::emit_store_writable_mark`]. The effective
    /// address is in X1 and is never written; X2 (the store value) and
    /// X21 (the one guest value kept across helpers) are preserved, and
    /// X9-X14 are clobbered. Every failed check appends a `(branch index,
    /// condition)` pair to `misses` for the caller to patch onto its miss
    /// (inline store) or skip (mark) label. On fallthrough the span of
    /// `size` bytes at X1 lies wholly inside the region cached for the
    /// current epoch, outside the hull of all cached code, and — when
    /// `require_writable` — in a region a successful store in this epoch
    /// has proven writable; X9 then still holds `fast_guest_base` and, for
    /// `require_writable`, X13 holds the tagged `fast_host_base`.
    ///
    /// The hull test is the emitted half of `note_store`: a span outside
    /// `[code_start, code_end)` cannot touch a code page, so the checked
    /// store would not stop the epoch for it and an inline write needs no
    /// page test. A hull span always misses, dropping to the probe/helper
    /// whose `note_store` runs the exact page test. The test never forms
    /// `address + size` before the span check has passed, and the span
    /// check bounds that sum by `fast_guest_end`, so it cannot overflow.
    /// An empty hull (`code_end == 0`, the engine's no-blocks state) passes
    /// every address, exactly as `note_store`'s prefilter does.
    fn emit_fast_cache_checks(
        &mut self,
        size: u8,
        misses: &mut Vec<(usize, Condition)>,
        require_writable: bool,
    ) {
        let asm = &mut *self.asm;
        // Epoch unchanged (same one-compare test as the inline load: the
        // probes stamp `fast_epoch` only under a live epoch).
        asm.ldr_uoff_64(X13, X20, BLOCK_CTX_FAST_EPOCH_OFFSET);
        asm.ldr_uoff_64(X14, X20, BLOCK_CTX_EPOCH_OFFSET);
        asm.cmp_reg_64(X13, X14);
        misses.push((asm.current_offset(), Condition::Ne));
        asm.b_cond(Condition::Ne, 0);
        // One bounds compare (same form as the inline load): the access
        // fits iff (address - guest_base) + size <= guest_end - guest_base,
        // with the flag-setting add rejecting the below-base wrap case.
        // No overflow is possible on the hull test below: fallthrough here
        // has already bounded address + size by fast_guest_end.
        asm.ldr_uoff_64(X9, X20, BLOCK_CTX_FAST_GUEST_BASE_OFFSET);
        asm.ldr_uoff_64(X10, X20, BLOCK_CTX_FAST_GUEST_END_OFFSET);
        asm.sub_reg_64(X10, X10, X9);
        asm.sub_reg_64(X11, X1, X9);
        asm.movz_64(X12, u16::from(size), 0);
        asm.adds_reg_64(X11, X11, X12);
        misses.push((asm.current_offset(), Condition::Cs));
        asm.b_cond(Condition::Cs, 0);
        asm.cmp_reg_64(X11, X10);
        misses.push((asm.current_offset(), Condition::Hi));
        asm.b_cond(Condition::Hi, 0);
        if require_writable {
            // The writable mark: bit 63 of the tagged host base. A zero
            // result means no successful store has proven this span yet.
            asm.ldr_uoff_64(X13, X20, BLOCK_CTX_FAST_HOST_BASE_OFFSET);
            asm.load_imm_64(X14, FAST_WRITABLE_BIT);
            asm.tst_reg_64(X13, X14);
            misses.push((asm.current_offset(), Condition::Eq));
            asm.b_cond(Condition::Eq, 0);
        }
        // Code hull: miss when address < code_end and code_start <
        // address + size. The first test jumps over the second when it
        // already proves there is no overlap.
        asm.ldr_uoff_64(X12, X20, BLOCK_CTX_CODE_END_OFFSET);
        asm.cmp_reg_64(X1, X12);
        let hull_ok_branch = asm.current_offset();
        asm.b_cond(Condition::Cs, 0);
        asm.add_imm_64(X11, X1, u16::from(size));
        asm.ldr_uoff_64(X12, X20, BLOCK_CTX_CODE_START_OFFSET);
        asm.cmp_reg_64(X12, X11);
        misses.push((asm.current_offset(), Condition::Cc));
        asm.b_cond(Condition::Cc, 0);
        let hull_ok = asm.current_offset();
        asm.patch_b_cond(
            hull_ok_branch,
            Condition::Cs,
            hull_ok as i32 - hull_ok_branch as i32,
        );
    }

    /// CLZERO: zero the 64-byte line containing RAX (masked to the line,
    /// address-size aware). On a proven writable dense span outside the
    /// code hull this is eight XZR stores; every other case (unmapped,
    /// read-only, code page, sparse/physical backing, LOCK-like polling
    /// body) branches to the shared semantics, which validates, writes
    /// through the guest path and invalidates as before.
    fn clzero(&mut self, insn: &Insn, completed: usize) {
        self.load_reg(
            X1,
            RegOperand {
                index: 0,
                high: false,
            },
        );
        if insn.addr32 {
            self.asm.mov_reg_32(X1, X1);
        }
        self.asm.load_imm_64(X10, !63u64);
        self.asm.and_reg_64(X1, X1, X10);
        let mut misses = Vec::new();
        self.emit_fast_cache_checks(64, &mut misses, true);
        let done_branch;
        {
            let asm = &mut *self.asm;
            asm.load_imm_64(X10, !FAST_WRITABLE_BIT);
            asm.and_reg_64(X13, X13, X10);
            asm.sub_reg_64(X14, X1, X9);
            asm.add_reg_64(X14, X13, X14);
            let mut offset = 0u32;
            for _ in 0..8 {
                asm.str_uoff_64(XZR, X14, offset);
                offset += 8;
            }
            done_branch = asm.current_offset();
            asm.b(0);
        }
        let miss_label = self.asm.current_offset();
        self.call_semantics(insn, completed);
        let done = self.asm.current_offset();
        self.asm
            .patch_b(done_branch, done as i32 - done_branch as i32);
        for (index, condition) in misses {
            self.asm
                .patch_b_cond(index, condition, miss_label as i32 - index as i32);
        }
    }

    /// Set the writable mark ([`FAST_WRITABLE_BIT`]) on the cached span if
    /// — and only if — the address in X1 (recomputed by the caller after
    /// the store probe returns, since a helper call clobbers X1) still lies
    /// wholly inside the region cached for the current epoch, outside the
    /// code hull. Emitted after `fast_store_probe` and its fault guard, so
    /// it runs only when that store succeeded: a fault exits the block at
    /// the guard, a code-page store has stopped the epoch (the epoch check
    /// then fails), and a non-dense store leaves a span the checks reject.
    /// X1 and X2 are preserved; every failed check branches to the end.
    fn emit_store_writable_mark(&mut self, size: u8) {
        let mut skips = Vec::new();
        self.emit_fast_cache_checks(size, &mut skips, false);
        let asm = &mut *self.asm;
        asm.ldr_uoff_64(X13, X20, BLOCK_CTX_FAST_HOST_BASE_OFFSET);
        asm.load_imm_64(X14, FAST_WRITABLE_BIT);
        asm.orr_reg_64(X13, X13, X14);
        asm.str_uoff_64(X13, X20, BLOCK_CTX_FAST_HOST_BASE_OFFSET);
        let done = asm.current_offset();
        for (index, condition) in skips {
            asm.patch_b_cond(index, condition, done as i32 - index as i32);
        }
    }

    /// Inline store of `size` bytes: the value is in X2, the effective
    /// address in X1. On a hit — epoch current, span wholly inside the
    /// cached region, writable mark set, and span outside the code hull
    /// (see [`Self::emit_fast_cache_checks`]) — a single ARM64 store writes
    /// the host bytes directly; unaligned accesses are ordinary STRs to
    /// normal memory. An inline hit relies on the first store to this span
    /// in this native call having gone through the probe/helper (the mark
    /// cannot be set before it), which is the store that reported the
    /// write to the counted guest-write scope. Every miss falls through to
    /// [`fast_store_probe`], which performs the access with the ordinary
    /// store helpers' fault semantics (including the code-page epoch stop)
    /// and refreshes the cache; the fault guard then exits the block on
    /// failure, and only on success does the recomputed address reach
    /// [`Self::emit_store_writable_mark`]. `mark_operand` recomputes the
    /// address in X1 for that mark after the probe returns: the memory
    /// operand for `store_rm`, or `None` for a stack push, whose address
    /// is `rsp - 8` with `rsp` still uncommitted in the CPU state. On
    /// either exit path X1 holds the effective address, which the push
    /// path relies on to commit `rsp`.
    fn emit_inline_store(
        &mut self,
        insn: &Insn,
        completed: usize,
        size: u8,
        mark_operand: Option<MemOperand>,
    ) {
        let mut misses = Vec::new();
        self.emit_fast_cache_checks(size, &mut misses, true);
        let done_branch;
        let miss_label;
        {
            let asm = &mut *self.asm;
            // Host address = (host_base with the mark cleared) +
            // (address - guest_base), from values the checks left in X13
            // and X9. X10 is dead after the span check.
            asm.load_imm_64(X10, !FAST_WRITABLE_BIT);
            asm.and_reg_64(X13, X13, X10);
            asm.sub_reg_64(X14, X1, X9);
            asm.add_reg_64(X14, X13, X14);
            // STRH (unsigned offset) at offset 0; the assembler has no
            // 16-bit store form. The 8/32/64-bit forms store exactly the
            // low `size` bytes of X2, as the store helpers do.
            match size {
                1 => asm.strb_uoff(X2, X14, 0),
                2 => {
                    asm.emit(0x7900_0000 | ((u32::from(X14) & 0x1f) << 5) | (u32::from(X2) & 0x1f))
                }
                4 => asm.str_uoff_32(X2, X14, 0),
                _ => asm.str_uoff_64(X2, X14, 0),
            }
            done_branch = asm.current_offset();
            asm.b(0);
            miss_label = asm.current_offset();
        }
        // Probe miss: X1 still holds the effective address and X2 the
        // value (the checks preserve both); X3 carries the operand width.
        // The probe faults exactly as the store helper would, and the
        // shared fault guard then exits the block identically.
        self.asm.movz_64(X3, u16::from(size), 0);
        self.call_helper(fast_store_probe as *const () as u64);
        self.guard(insn, completed);
        match mark_operand {
            Some(operand) => self.effective_address(&operand, true),
            None => {
                let rsp_offset = reg_offset(Register::Rsp as u8);
                self.asm.ldr_uoff_64(X1, X19, rsp_offset);
                self.asm.sub_imm_64(X1, X1, 8);
            }
        }
        self.emit_store_writable_mark(size);
        let done = self.asm.current_offset();
        for (index, condition) in misses {
            self.asm
                .patch_b_cond(index, condition, miss_label as i32 - index as i32);
        }
        self.asm
            .patch_b(done_branch, done as i32 - done_branch as i32);
    }

    /// Store `xs` to the ModRM operand. A memory store leaves no other effect
    /// behind if it faults, so callers commit registers and flags afterwards.
    fn store_rm(&mut self, insn: &Insn, xs: u8, completed: usize) {
        match insn.rm {
            Some(RmOperand::Reg(reg)) => self.store_reg(reg, insn.rm_size, xs),
            Some(RmOperand::Mem(operand)) => {
                // The value rides in X2 across the effective-address
                // computation and the inline checks, neither of which
                // writes X2; the helpers receive it there as before.
                self.asm.mov_reg_64(X2, xs);
                self.effective_address(&operand, true);
                // Two compile-time refusals keep the checked helper path:
                // a store in a classified polling-loop body (its RIP is at
                // or after the loop head) re-resolves through the helper
                // every iteration, never the cached span proof, exactly as
                // `load_rm` refuses its inline load there; and with the
                // VA watch compiled in, the helper records the transfer
                // (`dbt-helpers` coverage) instead of an inline store the
                // watch would have to observe after the fact.
                let must_use_helper =
                    self.spin_backedge.is_some_and(|head| insn.rip >= head) || va_watch_enabled();
                match inline_store_size(insn) {
                    Some(size) if !must_use_helper => {
                        self.emit_inline_store(insn, completed, size, Some(operand))
                    }
                    _ => {
                        self.call_helper(store_helper(insn.rm_size));
                        self.guard(insn, completed);
                    }
                }
            }
            None => {}
        }
    }

    /// X11 = X9 op X10, setting host NZCV only for the arithmetic operations.
    /// ADC and SBB also read the guest CF and clobber X12 and X13.
    fn compute(&mut self, op: Op, wide: bool) {
        let asm = &mut *self.asm;
        if matches!(op, Op::Adc | Op::Sbb) {
            // ADCS adds the host C, so C must equal the guest CF. SBCS
            // subtracts NOT C, while x86 SBB subtracts the borrow CF, so there
            // C must be its inverse. A compare sets C when it does not borrow.
            asm.ldrb_uoff(X12, X19, CF);
            if op == Op::Adc {
                asm.load_imm_64(X13, 1);
                asm.cmp_reg_32(X12, X13); // C = CF >= 1
            } else {
                asm.cmp_reg_32(XZR, X12); // C = 0 >= CF
            }
        }
        match (op, wide) {
            (Op::Adc, true) => asm.adcs_reg_64(X11, X9, X10),
            (Op::Adc, false) => asm.adcs_reg_32(X11, X9, X10),
            (Op::Sbb, true) => asm.sbcs_reg_64(X11, X9, X10),
            (Op::Sbb, false) => asm.sbcs_reg_32(X11, X9, X10),
            (Op::Add | Op::Inc, true) => asm.adds_reg_64(X11, X9, X10),
            (Op::Add | Op::Inc, false) => asm.adds_reg_32(X11, X9, X10),
            (Op::And | Op::Test, true) => asm.ands_reg_64(X11, X9, X10),
            (Op::And | Op::Test, false) => asm.ands_reg_32(X11, X9, X10),
            (Op::Or, true) => asm.orr_reg_64(X11, X9, X10),
            (Op::Or, false) => asm.orr_reg_32(X11, X9, X10),
            (Op::Xor, true) => asm.eor_reg_64(X11, X9, X10),
            // EOR Wd, Wn, Wm (the shifted-register form with LSR #0 is the
            // unshifted EOR) writes 32 bits and so zero-extends into X11,
            // exactly like the ORR W above: the follow-up MOV W11, W11 that
            // used to widen a 64-bit EOR is redundant for every consumer,
            // which reads X11 at the operand width only (32-bit TST for
            // ZF/SF, the low byte for PF/AF, and a 32-bit guest store).
            (Op::Xor, false) => asm.eor_reg_32(X11, X9, X10),
            (_, true) => asm.subs_reg_64(X11, X9, X10),
            (_, false) => asm.subs_reg_32(X11, X9, X10),
        }
    }

    /// Store the guest flags of `X11 = X9 op X10` after [`Self::compute`].
    /// Store the flags in `live` that `op` writes. A flag outside `live` is
    /// overwritten later in the block before anything can observe it.
    /// `acc |= guest_flag_byte << bit`. `acc` must be X2 or X9 (never the
    /// X10/X11 scratch this uses).
    fn pack_flag(&mut self, acc: u8, flag_offset: u32, bit: u8) {
        self.asm.ldrb_uoff(X10, X19, flag_offset);
        self.asm.tst_reg_32(X10, X10);
        self.asm.load_imm_64(X11, 1u64 << bit);
        self.asm.csel_64(X10, X11, XZR, Condition::Ne);
        self.asm.orr_reg_64(acc, acc, X10);
    }

    fn store_flags(&mut self, op: Op, wide: bool, live: u8) {
        let asm = &mut *self.asm;
        let logical = matches!(op, Op::And | Op::Or | Op::Xor | Op::Test);
        if logical {
            if live & (ZF_BIT | SF_BIT) != 0 {
                if wide {
                    asm.tst_reg_64(X11, X11);
                } else {
                    asm.tst_reg_32(X11, X11);
                }
            }
            if live & CF_BIT != 0 {
                asm.strb_uoff(XZR, X19, CF);
            }
            if live & OF_BIT != 0 {
                asm.strb_uoff(XZR, X19, OF);
            }
        } else {
            if live & CF_BIT != 0 {
                match op {
                    // INC and DEC leave CF unchanged.
                    Op::Inc | Op::Dec => {}
                    Op::Add | Op::Adc => {
                        asm.cset_32(X12, Condition::Cs);
                        asm.strb_uoff(X12, X19, CF);
                    }
                    // ARM C is set when a subtraction does not borrow; x86 CF
                    // is the borrow itself.
                    _ => {
                        asm.cset_32(X12, Condition::Cc);
                        asm.strb_uoff(X12, X19, CF);
                    }
                }
            }
            if live & OF_BIT != 0 {
                asm.cset_32(X12, Condition::Vs);
                asm.strb_uoff(X12, X19, OF);
            }
        }
        if live & ZF_BIT != 0 {
            asm.cset_32(X12, Condition::Eq);
            asm.strb_uoff(X12, X19, ZF);
        }
        if live & SF_BIT != 0 {
            asm.cset_32(X12, Condition::Mi);
            asm.strb_uoff(X12, X19, SF);
        }
        if !logical && live & AF_BIT != 0 {
            // AF is the carry into bit 4: bit 4 of a ^ b ^ result.
            asm.eor_lsr_32(X12, X9, X10, 0);
            asm.eor_lsr_32(X12, X12, X11, 0);
            asm.ubfx_bit_32(X12, X12, 4);
            asm.strb_uoff(X12, X19, AF);
        }
        if live & PF_BIT != 0 {
            // PF is set when the low result byte has an even number of ones.
            asm.eor_lsr_32(X12, X11, X11, 4);
            asm.eor_lsr_32(X12, X12, X12, 2);
            asm.eor_lsr_32(X12, X12, X12, 1);
            asm.load_imm_64(X13, 1);
            asm.bic_reg_32(X12, X13, X12);
            asm.strb_uoff(X12, X19, PF);
        }
    }

    /// Store the guest flags of `X11 = X9 op X10` at the operand `size`.
    /// Four- and eight-byte forms delegate to [`Self::store_flags`], whose
    /// host NZCV comes from the 32/64-bit `compute`. One- and two-byte forms
    /// cannot read CF/SF/OF from that NZCV (it describes bit 31), so every
    /// flag is re-derived from the zero-extended operands and the 32-bit
    /// result in X11, which the caller guarantees: with `a` and `b` below
    /// `2^bits`, bit `bits` of the 32-bit result is the carry out of an
    /// addition and the borrow out of a subtraction (a wrapped subtraction
    /// of a smaller operand leaves every bit from `bits` up set), SF is bit
    /// `bits - 1`, OF is the sign rule below, and ZF tests the result
    /// masked back to the operand width (an addition wrapping to zero at
    /// the operand width still has bit `bits` set in X11). AF and PF read
    /// only low bits and are width-exact as in `store_flags`. X9, X10 and
    /// X11 are preserved; X12 and X13 are scratch.
    fn store_flags_sized(&mut self, op: Op, size: u8, live: u8) {
        if size >= 4 {
            self.store_flags(op, size == 8, live);
            return;
        }
        let bits = 8 * u32::from(size);
        let sign = (bits - 1) as u8;
        let logical = matches!(op, Op::And | Op::Or | Op::Xor | Op::Test);
        if logical {
            if live & CF_BIT != 0 {
                self.asm.strb_uoff(XZR, X19, CF);
            }
            if live & OF_BIT != 0 {
                self.asm.strb_uoff(XZR, X19, OF);
            }
        } else {
            if live & CF_BIT != 0 && !matches!(op, Op::Inc | Op::Dec) {
                self.asm.ubfx_bit_32(X12, X11, bits as u8);
                self.asm.strb_uoff(X12, X19, CF);
            }
            if live & OF_BIT != 0 {
                // Addition overflows when the operand signs agree and the
                // result sign differs from them; subtraction mirrors it.
                self.asm.eor_reg_64(X12, X9, X10);
                if matches!(op, Op::Add | Op::Adc | Op::Inc) {
                    self.asm.mvn_64(X12, X12);
                }
                self.asm.eor_reg_64(X13, X9, X11);
                self.asm.and_reg_64(X12, X12, X13);
                self.asm.ubfx_bit_32(X12, X12, sign);
                self.asm.strb_uoff(X12, X19, OF);
            }
        }
        if live & ZF_BIT != 0 {
            self.asm.mov_reg_64(X12, X11);
            self.zero_extend(X12, size);
            self.asm.tst_reg_32(X12, X12);
            self.asm.cset_32(X12, Condition::Eq);
            self.asm.strb_uoff(X12, X19, ZF);
        }
        if live & SF_BIT != 0 {
            self.asm.ubfx_bit_32(X12, X11, sign);
            self.asm.strb_uoff(X12, X19, SF);
        }
        if !logical && live & AF_BIT != 0 {
            self.asm.eor_reg_32(X12, X9, X10);
            self.asm.eor_lsr_32(X12, X12, X11, 0);
            self.asm.ubfx_bit_32(X12, X12, 4);
            self.asm.strb_uoff(X12, X19, AF);
        }
        if live & PF_BIT != 0 {
            self.asm.eor_lsr_32(X12, X11, X11, 4);
            self.asm.eor_lsr_32(X12, X12, X12, 2);
            self.asm.eor_lsr_32(X12, X12, X12, 1);
            self.asm.load_imm_64(X13, 1);
            self.asm.bic_reg_32(X12, X13, X12);
            self.asm.strb_uoff(X12, X19, PF);
        }
    }

    /// W12 = 1 if the guest condition holds, else 0. Clobbers X13 and X14.
    fn load_condition(&mut self, code: u8) {
        let asm = &mut *self.asm;
        match code >> 1 {
            0 => asm.ldrb_uoff(X12, X19, OF),
            1 => asm.ldrb_uoff(X12, X19, CF),
            2 => asm.ldrb_uoff(X12, X19, ZF),
            3 => {
                asm.ldrb_uoff(X12, X19, CF);
                asm.ldrb_uoff(X13, X19, ZF);
                asm.orr_reg_32(X12, X12, X13);
            }
            4 => asm.ldrb_uoff(X12, X19, SF),
            5 => asm.ldrb_uoff(X12, X19, PF),
            other => {
                asm.ldrb_uoff(X12, X19, SF);
                asm.ldrb_uoff(X13, X19, OF);
                asm.eor_lsr_32(X12, X12, X13, 0);
                if other == 7 {
                    asm.ldrb_uoff(X13, X19, ZF);
                    asm.orr_reg_32(X12, X12, X13);
                }
            }
        }
        if code & 1 != 0 {
            asm.load_imm_64(X13, 1);
            asm.eor_lsr_32(X12, X12, X13, 0);
        }
    }

    /// Push `X2` on the guest stack, committing RSP only after the store.
    /// The store at `rsp - 8` takes the inline dense-span path symmetric
    /// to `store_rm` (value already in X2, address formed in X1), except
    /// that an underflowing `rsp` keeps its exact `push_helper` behaviour:
    /// it faults `StackUnderflow` there instead of probing a wrapped
    /// address. The inline path commits RSP from the address left in X1
    /// (preserved on a hit, recomputed for the writable mark on a miss);
    /// a fault exits at the guard before either commit. A polling-body
    /// push, or any push with the VA watch compiled in, keeps the helper
    /// sequence below, as in `store_rm`.
    fn push(&mut self, insn: &Insn, completed: usize) {
        let rsp_offset = reg_offset(Register::Rsp as u8);
        let must_use_helper =
            self.spin_backedge.is_some_and(|head| insn.rip >= head) || va_watch_enabled();
        if must_use_helper {
            self.asm.ldr_uoff_64(X1, X19, rsp_offset);
            self.call_helper(push_helper as *const () as u64);
            self.guard(insn, completed);
            self.asm.str_uoff_64(X0, X19, rsp_offset);
            return;
        }
        self.asm.ldr_uoff_64(X1, X19, rsp_offset);
        self.asm.load_imm_64(X9, 8);
        self.asm.cmp_reg_64(X1, X9);
        let underflow_branch = self.asm.current_offset();
        self.asm.b_cond(Condition::Cc, 0);
        self.asm.sub_imm_64(X1, X1, 8);
        self.emit_inline_store(insn, completed, 8, None);
        self.asm.str_uoff_64(X1, X19, rsp_offset);
        let done_branch = self.asm.current_offset();
        self.asm.b(0);
        let underflow_label = self.asm.current_offset();
        // Reached only with X1 still holding `rsp` and X2 the value; the
        // helper faults `StackUnderflow`, so its guard always exits here.
        self.call_helper(push_helper as *const () as u64);
        self.guard(insn, completed);
        self.asm.str_uoff_64(X0, X19, rsp_offset);
        let done = self.asm.current_offset();
        self.asm.patch_b_cond(
            underflow_branch,
            Condition::Cc,
            underflow_label as i32 - underflow_branch as i32,
        );
        self.asm
            .patch_b(done_branch, done as i32 - done_branch as i32);
    }

    /// Read the guest stack top into X0, through the inline dense-span
    /// load when eligible (the stack top is an ordinary 8-byte load from
    /// `rsp`): a hit reads the cached span directly (the VA watch, when
    /// compiled in, is reported by the inline load itself), a miss probes
    /// exactly as `load_rm` does. A polling-body read keeps the checked
    /// load helper, as loads there do.
    fn read_stack(&mut self, insn: &Insn, completed: usize) {
        if self.spin_backedge.is_some_and(|head| insn.rip >= head) {
            self.asm
                .ldr_uoff_64(X1, X19, reg_offset(Register::Rsp as u8));
            self.call_helper(load_helper(8));
            self.guard(insn, completed);
            return;
        }
        self.asm
            .ldr_uoff_64(X1, X19, reg_offset(Register::Rsp as u8));
        self.emit_inline_load(X0, insn, completed, 8);
    }

    fn release_stack(&mut self, bytes: u64) {
        let offset = reg_offset(Register::Rsp as u8);
        self.asm.ldr_uoff_64(X10, X19, offset);
        self.asm.load_imm_64(X9, bytes);
        self.asm.add_reg_64(X10, X10, X9);
        self.asm.str_uoff_64(X10, X19, offset);
    }

    /// Branch target into `xd`.
    fn load_target(&mut self, xd: u8, insn: &Insn, completed: usize) {
        if insn.encoding == Encoding::Rel {
            self.asm.load_imm_64(xd, insn.imm);
        } else {
            self.load_rm(xd, insn, completed);
        }
    }

    /// Source operand of a two-operand ALU form into X10; memory sources of
    /// `reg, r/m` forms are loaded by the caller.
    fn load_source(&mut self, insn: &Insn) {
        match insn.encoding {
            Encoding::RmReg => self.load_reg(X10, insn.reg),
            _ => {
                let imm = match insn.op {
                    Op::Inc | Op::Dec => 1,
                    _ => insn.imm,
                };
                self.asm.load_imm_64(X10, imm);
            }
        }
    }

    /// Keep one accumulator in X9 until the last operation. Only dead flag
    /// writes may be skipped; the final operation uses ordinary ALU lowering
    /// so carry and overflow see its actual inputs, including after wrap.
    fn integer_region(&mut self, insns: &[Insn], live: &[u8]) -> usize {
        fn accumulator(insn: &Insn) -> Option<RegOperand> {
            if !matches!(insn.size, 4 | 8)
                || !matches!(insn.op, Op::Add | Op::Sub)
                || insn.lock
                || may_leave_block(insn)
                || !is_native(insn)
            {
                return None;
            }
            match (insn.encoding, insn.rm) {
                (Encoding::AccImm, _) => Some(insn.reg),
                (Encoding::RmImm | Encoding::RmReg, Some(RmOperand::Reg(reg))) => Some(reg),
                (Encoding::RegRm, Some(RmOperand::Reg(_))) => Some(insn.reg),
                _ => None,
            }
        }

        let Some(reg) = accumulator(&insns[0]) else {
            return 0;
        };
        let mut count = 1;
        while count < insns.len().min(16) {
            let prev = &insns[count - 1];
            if live[count - 1] & prev.op.flags_written() != 0
                || !matches!(prev.encoding, Encoding::AccImm | Encoding::RmImm)
                || insns[count].size != prev.size
                || prev.imm > 0xfff
                || accumulator(&insns[count]) != Some(reg)
            {
                break;
            }
            count += 1;
        }
        if count < 2 {
            return 0;
        }
        self.load_reg(X9, reg);
        // For a 32-bit chain only the low word feeds the final W operation.
        // Carries into the high word cannot affect later low-word add/sub.
        for insn in &insns[..count - 1] {
            if insn.op == Op::Add {
                self.asm.add_imm_64(X9, X9, insn.imm as u16);
            } else {
                self.asm.sub_imm_64(X9, X9, insn.imm as u16);
            }
        }
        let last = &insns[count - 1];
        let source = match (last.encoding, last.rm) {
            (Encoding::RmReg, _) => Some(last.reg),
            (Encoding::RegRm, Some(RmOperand::Reg(src))) => Some(src),
            _ => None,
        };
        match source {
            Some(src) if src == reg => self.asm.mov_reg_64(X10, X9),
            Some(src) => self.load_reg(X10, src),
            None => self.load_source(last),
        }
        self.compute(last.op, last.size == 8);
        if live[count - 1] & last.op.flags_written() != 0 {
            self.store_flags_sized(last.op, last.size, live[count - 1]);
        }
        self.store_alu_result(reg, last.size);
        count
    }

    fn store_alu_result(&mut self, reg: RegOperand, size: u8) {
        // compute writes W11 for dword operations, clearing the upper half.
        if size == 4 {
            self.asm.str_uoff_64(X11, X19, reg_offset(reg.index));
        } else {
            self.store_reg(reg, size, X11);
        }
    }

    fn alu(&mut self, insn: &Insn, completed: usize, live: u8) {
        let flags = live & insn.op.flags_written() != 0;
        let wide = insn.size == 8;
        // The decoder sign-extends x86 immediates. A value in the unsigned
        // 12-bit range can use ARM64 immediate arithmetic without setting NZCV
        // when the guest flags are dead.
        if wide && !flags && insn.imm <= 0x0fff && matches!(insn.op, Op::Add | Op::Sub) {
            let destination = match (insn.encoding, insn.rm) {
                (Encoding::AccImm, _) => Some(insn.reg),
                (Encoding::RmImm, Some(RmOperand::Reg(reg))) => Some(reg),
                _ => None,
            };
            if let Some(reg) = destination {
                self.load_reg(X9, reg);
                if insn.op == Op::Add {
                    self.asm.add_imm_64(X11, X9, insn.imm as u16);
                } else {
                    self.asm.sub_imm_64(X11, X9, insn.imm as u16);
                }
                self.store_reg(reg, insn.size, X11);
                return;
            }
        }
        let writes = !matches!(insn.op, Op::Cmp | Op::Test);
        // Narrow operands reach `compute`/`store_flags_sized` zero-extended
        // to the operand width, as that flag derivation requires. Memory
        // loads already return zero-extended values, so only register and
        // immediate sources are cleaned here.
        let narrow = insn.size < 4;
        let rm_is_reg = matches!(insn.rm, Some(RmOperand::Reg(_)));
        match insn.encoding {
            Encoding::RegRm => {
                self.load_rm(X10, insn, completed);
                if narrow && rm_is_reg {
                    self.zero_extend(X10, insn.size);
                }
                self.load_reg(X9, insn.reg);
                if narrow {
                    self.zero_extend(X9, insn.size);
                }
                self.compute(insn.op, wide);
                if flags {
                    self.store_flags_sized(insn.op, insn.size, live);
                }
                if writes {
                    self.store_alu_result(insn.reg, insn.size);
                }
            }
            Encoding::AccImm => {
                self.load_reg(X9, insn.reg);
                if narrow {
                    self.zero_extend(X9, insn.size);
                }
                self.load_source(insn);
                if narrow {
                    self.zero_extend(X10, insn.size);
                }
                self.compute(insn.op, wide);
                if flags {
                    self.store_flags_sized(insn.op, insn.size, live);
                }
                if writes {
                    self.store_alu_result(insn.reg, insn.size);
                }
            }
            _ => {
                self.load_rm(X9, insn, completed);
                if narrow && rm_is_reg {
                    self.zero_extend(X9, insn.size);
                }
                self.load_source(insn);
                if narrow {
                    self.zero_extend(X10, insn.size);
                }
                if insn.memory().is_some() && writes {
                    // Keep the old value across the store, then recompute the
                    // flags so a faulting store leaves them unchanged. The
                    // recompute also covers ADC/SBB: the guest CF byte still
                    // holds its pre-instruction value here, because no flag
                    // store intervenes between the two computes.
                    self.asm.mov_reg_64(X21, X9);
                    self.compute(insn.op, wide);
                    self.store_rm(insn, X11, completed);
                    if flags {
                        self.asm.mov_reg_64(X9, X21);
                        self.load_source(insn);
                        if narrow {
                            self.zero_extend(X10, insn.size);
                        }
                        self.compute(insn.op, wide);
                        self.store_flags_sized(insn.op, insn.size, live);
                    }
                    return;
                }
                self.compute(insn.op, wide);
                if flags {
                    self.store_flags_sized(insn.op, insn.size, live);
                }
                if writes {
                    if let Some(RmOperand::Reg(reg)) = insn.rm {
                        self.store_alu_result(reg, insn.rm_size);
                    } else {
                        self.store_rm(insn, X11, completed);
                    }
                }
            }
        }
    }

    /// Store CMPXCHG comparison flags. Four- and eight-byte comparisons use
    /// the host SUBS result directly. Byte and word comparisons need their
    /// sign and overflow bits taken at the x86 operand width rather than at
    /// bit 31 of the widened host subtraction.
    fn store_cmpxchg_flags(&mut self, size: u8, live: u8) {
        if matches!(size, 4 | 8) {
            self.store_flags(Op::Sub, size == 8, live);
            return;
        }
        let asm = &mut *self.asm;
        if live & CF_BIT != 0 {
            asm.cset_32(X12, Condition::Cc);
            asm.strb_uoff(X12, X19, CF);
        }
        if live & ZF_BIT != 0 {
            asm.cset_32(X12, Condition::Eq);
            asm.strb_uoff(X12, X19, ZF);
        }
        let sign = 8 * size - 1;
        if live & SF_BIT != 0 {
            asm.ubfx_bit_32(X12, X11, sign);
            asm.strb_uoff(X12, X19, SF);
        }
        if live & OF_BIT != 0 {
            // Overflow of acc - destination: the input signs differ and the
            // result sign differs from the accumulator sign.
            asm.eor_reg_64(X12, X9, X10);
            asm.eor_reg_64(X13, X9, X11);
            asm.and_reg_64(X12, X12, X13);
            asm.ubfx_bit_32(X12, X12, sign);
            asm.strb_uoff(X12, X19, OF);
        }
        if live & AF_BIT != 0 {
            asm.eor_lsr_32(X12, X9, X10, 0);
            asm.eor_lsr_32(X12, X12, X11, 0);
            asm.ubfx_bit_32(X12, X12, 4);
            asm.strb_uoff(X12, X19, AF);
        }
        if live & PF_BIT != 0 {
            asm.eor_lsr_32(X12, X11, X11, 4);
            asm.eor_lsr_32(X12, X12, X12, 2);
            asm.eor_lsr_32(X12, X12, X12, 1);
            asm.load_imm_64(X13, 1);
            asm.bic_reg_32(X12, X13, X12);
            asm.strb_uoff(X12, X19, PF);
        }
    }

    /// Lower register-destination CMPXCHG. The comparison is accumulator -
    /// destination. Equality stores the source into the destination and does
    /// not write the accumulator at all; inequality stores the old destination
    /// into the accumulator. Both results are selected before either write, so
    /// aliasing cannot expose an intermediate value.
    fn cmpxchg(&mut self, insn: &Insn, completed: usize, live: u8) {
        let accumulator = RegOperand {
            index: 0,
            high: false,
        };
        self.load_rm(X10, insn, completed);
        self.zero_extend(X10, insn.size);
        self.load_reg(X9, accumulator);
        self.zero_extend(X9, insn.size);
        self.load_reg(X21, insn.reg);
        self.zero_extend(X21, insn.size);
        self.compute(Op::Sub, insn.size == 8);
        self.asm.cset_32(X16, Condition::Eq);
        self.store_cmpxchg_flags(insn.size, live);

        // Re-read the full accumulator after flag generation. On equality the
        // exact untouched value is needed, including bits above a 32-bit
        // accumulator; on inequality the width-truncated old destination is
        // merged according to the accumulator width.
        self.load_reg(X14, accumulator);
        match insn.size {
            1 | 2 => {
                let mask = if insn.size == 1 { !0xFF } else { !0xFFFF };
                self.asm.load_imm_64(X15, mask);
                self.asm.and_reg_64(X17, X14, X15);
                self.asm.orr_reg_64(X17, X17, X10);
            }
            _ => self.asm.mov_reg_64(X17, X10),
        }
        self.asm.tst_reg_32(X16, X16);
        self.asm.csel_64(X11, X21, X10, Condition::Ne);
        self.asm.csel_64(X12, X14, X17, Condition::Ne);
        // X12 is already the complete accumulator image for both outcomes, so
        // this must be a full-width state write rather than the partial-write
        // helper: even a 32-bit CMPXCHG leaves RAX entirely unchanged when the
        // comparison succeeds.
        self.asm.str_uoff_64(X12, X19, reg_offset(0));
        // If the destination is the accumulator itself equality is certain;
        // writing the accumulator image first and the destination second
        // therefore leaves the required source value in the shared register.
        self.store_rm(insn, X11, completed);
    }

    /// Emit `CASAL` (acquire-release compare-and-swap, ARMv8.1 LSE) at the
    /// access `size`: compares `[xn]` against the low bits of `rs`, stores
    /// `rt` on a match, and always writes the loaded memory value back into
    /// `rs` zero-extended. Word verified against llvm-mc 23.1.6 encodings
    /// for `casal{b,h,,} w17, w16, [x14]` / `casal x17, x16, [x14]`.
    fn emit_casal(&mut self, size: u8, rs: u8, rt: u8, rn: u8) {
        let size_bits = match size {
            1 => 0u32,
            2 => 1 << 30,
            4 => 2 << 30,
            _ => 3 << 30,
        };
        self.asm.emit(
            0x08e0_fc00
                | size_bits
                | ((u32::from(rs) & 0x1f) << 16)
                | ((u32::from(rn) & 0x1f) << 5)
                | (u32::from(rt) & 0x1f),
        );
    }

    /// Desired locked-RMW result into X16 from X15 (old), X2 (source) and
    /// X12 (carry-in for ADC/SBB, single-bit mask for BTS/BTR/BTC), all
    /// zero-extended to the operand width. CMPXCHG never reaches here: its
    /// desired value is the source register itself.
    fn locked_desired(&mut self, opcode: u64, size: u8) {
        let asm = &mut *self.asm;
        match opcode {
            LOCKED_RMW_ADC => {
                asm.add_reg_64(X16, X15, X2);
                asm.add_reg_64(X16, X16, X12);
            }
            LOCKED_RMW_SUB => asm.sub_reg_64(X16, X15, X2),
            LOCKED_RMW_SBB => {
                asm.sub_reg_64(X16, X15, X2);
                asm.sub_reg_64(X16, X16, X12);
            }
            LOCKED_RMW_AND => {
                asm.and_reg_64(X16, X15, X2);
            }
            LOCKED_RMW_OR => {
                asm.orr_reg_64(X16, X15, X2);
            }
            LOCKED_RMW_XOR => {
                asm.eor_reg_64(X16, X15, X2);
            }
            LOCKED_RMW_NEG => asm.sub_reg_64(X16, XZR, X15),
            LOCKED_RMW_NOT => asm.mvn_64(X16, X15),
            LOCKED_RMW_XCHG => asm.mov_reg_64(X16, X2),
            LOCKED_RMW_BTS => asm.orr_reg_64(X16, X15, X12),
            LOCKED_RMW_BTR => {
                asm.mvn_64(X16, X12);
                asm.and_reg_64(X16, X15, X16);
            }
            LOCKED_RMW_BTC => asm.eor_reg_64(X16, X15, X12),
            // ADD covers INC (source 1) and XADD.
            _ => asm.add_reg_64(X16, X15, X2),
        }
        self.zero_extend(X16, size);
    }

    /// Lower a memory read-modify-write accepted by `locked_rmw_native`.
    ///
    /// On a proven-dense hit (the same epoch/span/code-hull/writable checks
    /// as the inline store, plus natural alignment, which ARM64 atomics
    /// require) the update is one CASAL retry loop on the host pointer, or a
    /// single CASAL for CMPXCHG: the loop needs no helper call and never
    /// stops the link epoch. Every other shape — no writable proof yet, an
    /// unaligned or non-dense span, a polling body, the VA watch — takes
    /// [`locked_rmw_helper`], which performs the checked read/compute/write
    /// the interpreter performs (same fault names, same read-before-write
    /// order) and fills the cache proof so the next locked form to the span
    /// in this epoch hits the CAS path. Flags and register writeback are
    /// committed by emitted code only after the miss path's fault guard, so
    /// a faulting access leaves registers and flags unchanged on both paths.
    /// A DMB ISH brackets the update: LOCK is a full fence, and the
    /// acquire-release CAS alone is not sequentially consistent.
    fn locked_rmw(&mut self, insn: &Insn, completed: usize, live: u8) {
        let Some(operand) = insn.memory() else {
            unreachable!("locked_rmw_native requires a memory operand")
        };
        let size = insn.size;
        let opcode = locked_rmw_opcode(insn.op).expect("locked RMW op");
        let is_cmpxchg = opcode == LOCKED_RMW_CMPXCHG;
        let control = opcode | ((u64::from(size)) << 8);
        self.asm.dmb_ish();
        // X1 = effective address, X2 = source zero-extended to the width.
        // Both survive the fast-cache checks below.
        self.effective_address(&operand, true);
        match insn.encoding {
            Encoding::RmReg => {
                self.load_reg(X2, insn.reg);
                self.zero_extend(X2, size);
            }
            Encoding::RmImm => {
                self.asm.load_imm_64(X2, insn.imm);
                self.zero_extend(X2, size);
            }
            _ => match insn.op {
                Op::Inc | Op::Dec => {
                    self.asm.movz_64(X2, 1, 0);
                }
                _ => {
                    self.asm.movz_64(X2, 0, 0);
                }
            },
        }
        let inline_ok = !self.spin_backedge.is_some_and(|head| insn.rip >= head)
            && !va_watch_enabled()
            && !crate::host_threads::word_watch_active()
            // The CASAL fast path writes through a host pointer with no
            // region lock; with two guest threads executing, it must take
            // the checked helper instead (see `concurrent_execution`).
            && !crate::scheduler::guest_overlap_possible();
        let mut misses: Vec<(usize, Condition)> = Vec::new();
        let mut inline_done_branch = None;
        if inline_ok {
            self.emit_fast_cache_checks(size, &mut misses, true);
            if size > 1 {
                // ARM64 atomics fault on an address not naturally aligned
                // to the access size; unaligned locked forms take the
                // checked probe, which reproduces the interpreter's
                // byte-granular access.
                self.asm.load_imm_64(X10, u64::from(size - 1));
                self.asm.tst_reg_64(X1, X10);
                misses.push((self.asm.current_offset(), Condition::Ne));
                self.asm.b_cond(Condition::Ne, 0);
            }
            // Host pointer into X14 from the checks' X13 (tagged base) and
            // X9 (guest base), as in the inline store.
            self.asm.load_imm_64(X10, !FAST_WRITABLE_BIT);
            self.asm.and_reg_64(X13, X13, X10);
            self.asm.sub_reg_64(X14, X1, X9);
            self.asm.add_reg_64(X14, X13, X14);
            // Carry-in / bit mask into X12, loaded only now: the checks
            // clobber X9-X14.
            match opcode {
                LOCKED_RMW_ADC | LOCKED_RMW_SBB => {
                    self.asm.ldrb_uoff(X12, X19, CF);
                }
                LOCKED_RMW_BTS | LOCKED_RMW_BTR | LOCKED_RMW_BTC => {
                    self.asm.movz_64(X12, 1, 0);
                    self.asm
                        .load_imm_64(X13, u64::from(8 * u32::from(size) - 1));
                    self.asm.and_reg_64(X13, X2, X13);
                    self.asm.lslv_64(X12, X12, X13);
                }
                _ => {}
            }
            if is_cmpxchg {
                // Expected accumulator into X15, source desired into X16,
                // compared copy into X17; the CAS leaves the actual memory
                // value in X17. One attempt is the whole instruction.
                self.load_reg(
                    X15,
                    RegOperand {
                        index: 0,
                        high: false,
                    },
                );
                self.zero_extend(X15, size);
                self.asm.mov_reg_64(X16, X2);
                self.asm.mov_reg_64(X17, X15);
                self.emit_casal(size, X17, X16, X14);
                inline_done_branch = Some(self.asm.current_offset());
                self.asm.b(0);
            } else {
                // Initial old value into X15 (zero-extended load forms).
                match size {
                    1 => self.asm.emit(
                        0x3940_0000 | ((u32::from(X14) & 0x1f) << 5) | (u32::from(X15) & 0x1f),
                    ),
                    2 => self.asm.emit(
                        0x7940_0000 | ((u32::from(X14) & 0x1f) << 5) | (u32::from(X15) & 0x1f),
                    ),
                    4 => self.asm.ldr_uoff_32(X15, X14, 0),
                    _ => self.asm.ldr_uoff_64(X15, X14, 0),
                }
                let loop_head = self.asm.current_offset();
                self.locked_desired(opcode, size);
                self.asm.mov_reg_64(X17, X15);
                self.emit_casal(size, X17, X16, X14);
                if size == 8 {
                    self.asm.cmp_reg_64(X17, X15);
                } else {
                    self.asm.cmp_reg_32(X17, X15);
                }
                inline_done_branch = Some(self.asm.current_offset());
                self.asm.b_cond(Condition::Eq, 0);
                if size < 8 {
                    self.asm.mov_reg_32(X15, X17);
                } else {
                    self.asm.mov_reg_64(X15, X17);
                }
                let retry = self.asm.current_offset();
                self.asm.b(loop_head as i32 - retry as i32);
            }
        }
        // Miss path: park the value the post section still needs in X21
        // (the source, or the expected accumulator for CMPXCHG), set the
        // helper arguments (X0 ctx, X1 address, X2 source, X3 carry-in or
        // expected accumulator, X4 control), and call the checked probe.
        let miss_label = self.asm.current_offset();
        if is_cmpxchg {
            self.load_reg(
                X21,
                RegOperand {
                    index: 0,
                    high: false,
                },
            );
            self.zero_extend(X21, size);
            self.asm.mov_reg_64(X3, X21);
        } else {
            self.asm.mov_reg_64(X21, X2);
            match opcode {
                LOCKED_RMW_ADC | LOCKED_RMW_SBB => {
                    self.asm.ldrb_uoff(X3, X19, CF);
                }
                _ => {
                    self.asm.movz_64(X3, 0, 0);
                }
            }
        }
        self.asm.movz_64(X4, control as u16, 0);
        self.portable = false;
        self.asm.mov_reg_64(X0, X20);
        self.asm
            .load_imm_64(X5, locked_rmw_helper as *const () as u64);
        self.asm.blr(X5);
        self.guard(insn, completed);
        if is_cmpxchg {
            // X15 = expected accumulator, X17 = actual old memory value.
            self.asm.mov_reg_64(X15, X21);
            self.asm.mov_reg_64(X17, X0);
        } else {
            // X15 = old memory value, X2 = source again for flag derivation.
            self.asm.mov_reg_64(X15, X0);
            self.asm.mov_reg_64(X2, X21);
        }
        let post = self.asm.current_offset();
        if let Some(index) = inline_done_branch {
            if is_cmpxchg {
                self.asm.patch_b(index, post as i32 - index as i32);
            } else {
                self.asm
                    .patch_b_cond(index, Condition::Eq, post as i32 - index as i32);
            }
        }
        for (index, condition) in misses {
            self.asm
                .patch_b_cond(index, condition, miss_label as i32 - index as i32);
        }
        self.asm.dmb_ish();
        if is_cmpxchg {
            self.locked_cmpxchg_post(insn, live);
            return;
        }
        // Flags from the final old/source pair: recomputing the arithmetic
        // in X9/X10 sets the same NZCV (and narrow derivation inputs) the
        // unlocked ALU path uses, with the guest CF byte still untouched.
        match opcode {
            LOCKED_RMW_NOT | LOCKED_RMW_XCHG => {}
            LOCKED_RMW_BTS | LOCKED_RMW_BTR | LOCKED_RMW_BTC => {
                if live & CF_BIT != 0 {
                    self.asm.movz_64(X12, 1, 0);
                    self.asm
                        .load_imm_64(X13, u64::from(8 * u32::from(size) - 1));
                    self.asm.and_reg_64(X13, X2, X13);
                    self.asm.lslv_64(X12, X12, X13);
                    self.asm.and_reg_64(X13, X15, X12);
                    self.asm.tst_reg_64(X13, X13);
                    self.asm.cset_32(X12, Condition::Ne);
                    self.asm.strb_uoff(X12, X19, CF);
                }
            }
            LOCKED_RMW_NEG => {
                self.asm.mov_reg_64(X9, XZR);
                self.asm.mov_reg_64(X10, X15);
                self.compute(Op::Sub, size == 8);
                if live & insn.op.flags_written() != 0 {
                    self.store_flags_sized(Op::Sub, size, live);
                }
            }
            _ => {
                let (compute_op, store_op) = match insn.op {
                    Op::Inc => (Op::Add, Op::Inc),
                    Op::Dec => (Op::Sub, Op::Dec),
                    Op::Xadd => (Op::Add, Op::Add),
                    op => (op, op),
                };
                self.asm.mov_reg_64(X9, X15);
                self.asm.mov_reg_64(X10, X2);
                self.compute(compute_op, size == 8);
                if live & insn.op.flags_written() != 0 {
                    self.store_flags_sized(store_op, size, live);
                }
            }
        }
        if matches!(insn.op, Op::Xadd | Op::Xchg) {
            // The old memory value replaces the source register, merged by
            // the operand width exactly as the interpreter's `write_reg`.
            self.store_reg(insn.reg, size, X15);
        }
    }

    /// Flag and accumulator commit for a memory CMPXCHG after its CAS (or
    /// probe) produced the actual old value: X15 = expected accumulator,
    /// X17 = actual old value, both zero-extended to the operand width.
    /// Mirrors the register form in [`Self::cmpxchg`]: flags are
    /// accumulator - old, a match leaves the accumulator untouched, and a
    /// mismatch merges the old value into it at the operand width.
    fn locked_cmpxchg_post(&mut self, insn: &Insn, live: u8) {
        let size = insn.size;
        if size < 8 {
            self.asm.mov_reg_32(X17, X17);
        }
        self.asm.mov_reg_64(X9, X15);
        self.asm.mov_reg_64(X10, X17);
        self.compute(Op::Sub, size == 8);
        self.store_cmpxchg_flags(size, live);
        if size == 8 {
            self.asm.cmp_reg_64(X17, X15);
        } else {
            self.asm.cmp_reg_32(X17, X15);
        }
        self.asm.cset_32(X12, Condition::Eq);
        self.load_reg(
            X14,
            RegOperand {
                index: 0,
                high: false,
            },
        );
        match size {
            1 | 2 => {
                let mask = if size == 1 { !0xFFu64 } else { !0xFFFFu64 };
                self.asm.load_imm_64(X13, mask);
                self.asm.and_reg_64(X17, X14, X13);
                self.asm.orr_reg_64(X17, X17, X10);
            }
            _ => self.asm.mov_reg_64(X17, X10),
        }
        self.asm.tst_reg_32(X12, X12);
        // X12 holds the match bit (1 on equality), so `Ne` after the TST
        // is the match case: it keeps the full untouched accumulator, and
        // a mismatch selects the merged old image, as in `cmpxchg`.
        self.asm.csel_64(X13, X14, X17, Condition::Ne);
        self.asm.str_uoff_64(X13, X19, reg_offset(0));
    }

    /// Sign-extend the low `size` bytes of `xd` to 64 bits (no-op at size 8).
    fn sign_extend_operand(&mut self, xd: u8, size: u8) {
        match size {
            1 => self.asm.sxtb_64(xd, xd),
            2 => self.asm.sxth_64(xd, xd),
            4 => self.asm.sxtw_64(xd, xd),
            _ => {}
        }
    }

    /// Lower MUL/IMUL (one-operand `RDX:RAX` forms) and IMUL2 (two-operand
    /// register destination). X9 is the ModRM operand; X10 is the accumulator
    /// or the register operand (or the immediate, for the three-operand
    /// IMUL2 encoding, where the destination register is `insn.reg`).
    /// Only CF/OF are written, and only when live (`flags_written` is 9):
    /// overflow of the unsigned high half, or of the signed high half against
    /// the sign extension of the low half — the same rule the shared
    /// semantics apply (`x86_exec` Mul/Imul arms).
    fn mul(&mut self, insn: &Insn, completed: usize, live: u8) {
        let two_operand = insn.op == Op::Imul2;
        let signed = insn.op == Op::Imul || two_operand;
        let bits = 8 * u32::from(insn.size);
        self.load_rm(X9, insn, completed);
        self.zero_extend(X9, insn.size);
        if signed {
            self.sign_extend_operand(X9, insn.size);
        }
        if two_operand && insn.encoding == Encoding::RegRmImm {
            self.asm.load_imm_64(X10, insn.imm);
        } else if two_operand {
            self.load_reg(X10, insn.reg);
        } else {
            self.load_reg(
                X10,
                RegOperand {
                    index: 0,
                    high: false,
                },
            );
        }
        self.zero_extend(X10, insn.size);
        if signed {
            self.sign_extend_operand(X10, insn.size);
        }
        self.asm.mul_64(X11, X10, X9);
        self.asm.umulh_64(X12, X10, X9);
        if signed {
            // SMULH correction: subtract a factor when the other is negative.
            self.asm.mov_reg_64(X13, X10);
            self.asm.tst_reg_64(X9, X9);
            self.asm.csel_64(X13, X10, XZR, Condition::Mi);
            self.asm.mov_reg_64(X14, X9);
            self.asm.tst_reg_64(X10, X10);
            self.asm.csel_64(X14, X9, XZR, Condition::Mi);
            self.asm.sub_reg_64(X12, X12, X13);
            self.asm.sub_reg_64(X12, X12, X14);
        }
        // X13 = the high half at the operand width. At size 8 it is the
        // 64-bit high product in X12; below 8 the widened product fits in
        // X11, so the high half is its shift by the operand width. The
        // one-operand forms always need it for the RDX write; IMUL2 needs
        // it only for the overflow flags.
        let need_high = !two_operand || live & (CF_BIT | OF_BIT) != 0;
        if need_high {
            if insn.size == 8 {
                self.asm.mov_reg_64(X13, X12);
            } else if signed {
                self.asm.movz_64(X15, u16::try_from(bits).unwrap(), 0);
                self.asm.asrv(X13, X11, X15, true);
                let mask = if insn.size == 4 {
                    0xFFFF_FFFF
                } else if insn.size == 2 {
                    0xFFFF
                } else {
                    0xFF
                };
                self.asm.load_imm_64(X14, mask);
                self.asm.and_reg_64(X13, X13, X14);
            } else {
                self.asm.lsr_imm_64(X13, X11, bits as u8);
                let mask = if insn.size == 4 {
                    0xFFFF_FFFF
                } else if insn.size == 2 {
                    0xFFFF
                } else {
                    0xFF
                };
                self.asm.load_imm_64(X14, mask);
                self.asm.and_reg_64(X13, X13, X14);
            }
        }
        if live & (CF_BIT | OF_BIT) != 0 {
            if signed {
                // X14 = the sign fill at the operand width: all ones when the
                // low half is negative, else zero. Overflow is the masked
                // high half differing from it (the shared semantics' rule).
                match insn.size {
                    8 => {
                        self.asm.lsr_imm_64(X14, X11, 63);
                        self.asm.sub_reg_64(X14, XZR, X14);
                    }
                    4 => {
                        // The sign fill is 0 or 0xFFFF_FFFF. A 32-bit SUB
                        // writes exactly that and zero-extends into X14, so
                        // no separate mask is needed.
                        self.asm.ubfx_bit_32(X14, X11, 31);
                        self.asm.sub_reg_32(X14, XZR, X14);
                    }
                    2 => {
                        self.asm.ubfx_bit_32(X14, X11, 15);
                        self.asm.sub_reg_64(X14, XZR, X14);
                        self.asm.load_imm_64(X15, 0xFFFF);
                        self.asm.and_reg_64(X14, X14, X15);
                    }
                    _ => {
                        self.asm.ubfx_bit_32(X14, X11, 7);
                        self.asm.sub_reg_64(X14, XZR, X14);
                        self.asm.load_imm_64(X15, 0xFF);
                        self.asm.and_reg_64(X14, X14, X15);
                    }
                }
                self.asm.cmp_reg_64(X13, X14);
            } else {
                self.asm.tst_reg_64(X13, X13);
            }
            // The overflow bit goes in X15: X13 still holds the high half
            // the one-operand forms store into RDX below.
            self.asm.cset_32(X15, Condition::Ne);
            self.asm.strb_uoff(X15, X19, CF);
            self.asm.strb_uoff(X15, X19, OF);
        }
        if two_operand {
            self.store_reg(insn.reg, insn.size, X11);
        } else if insn.size == 1 {
            // The 8-bit product lands in AX.
            self.store_reg(
                RegOperand {
                    index: 0,
                    high: false,
                },
                2,
                X11,
            );
        } else {
            // RDX first: store_reg uses X13 as scratch, and X13 holds the
            // high half until it is stored.
            self.store_reg(
                RegOperand {
                    index: 2,
                    high: false,
                },
                insn.size,
                X13,
            );
            self.store_reg(
                RegOperand {
                    index: 0,
                    high: false,
                },
                insn.size,
                X11,
            );
        }
    }

    /// Masked x86 shift count into X10, exactly as the shared semantics mask
    /// it (`x86_exec::shift`/`double_shift`): the low 6 bits at 64-bit
    /// operands, the low 5 bits below. The count source is 1, CL or imm8.
    fn shift_count(&mut self, insn: &Insn) {
        let mask = if insn.size == 8 { 0x3F } else { 0x1F };
        match insn.encoding {
            Encoding::RmOne => self.asm.load_imm_64(X10, 1),
            Encoding::RmCl | Encoding::RmRegCl => {
                self.load_reg(
                    X10,
                    RegOperand {
                        index: Register::Rcx as u8,
                        high: false,
                    },
                );
                self.zero_extend(X10, 1);
                self.asm.load_imm_64(X13, mask);
                self.asm.and_reg_64(X10, X10, X13);
            }
            _ => {
                self.asm.load_imm_64(X10, insn.imm);
                self.asm.load_imm_64(X13, mask);
                self.asm.and_reg_64(X10, X10, X13);
            }
        }
    }

    /// Double-shift source register into X14, zero-extended to the operand
    /// width (the shared semantics read it at `insn.size`).
    fn shift_double_source(&mut self, insn: &Insn) {
        self.load_reg(X14, insn.reg);
        self.zero_extend(X14, insn.size);
    }

    /// Left-rotation amount of the (bits+1)-bit RCL/RCR ring into X14:
    /// `count % (bits + 1)` for RCL, `(bits + 1 - count % (bits + 1)) %
    /// (bits + 1)` for RCR, matching `x86_exec::shift`. The masked count is
    /// at most 31 (or 63 at 64-bit), so a bounded number of conditional
    /// subtracts emitted here reaches the remainder; no division needed.
    fn shift_ring_amount(&mut self, insn: &Insn, bits: u64) {
        self.asm.mov_reg_64(X14, X10);
        let width = bits + 1;
        let max_count = if insn.size == 8 { 63 } else { 31 };
        for _ in 0..(max_count / width) {
            self.asm.load_imm_64(X13, width);
            self.asm.sub_reg_64(X15, X14, X13);
            self.asm.cmp_reg_64(X14, X13);
            self.asm.csel_64(X14, X15, X14, Condition::Cs);
        }
        if insn.op == Op::Rcr {
            self.asm.load_imm_64(X13, width);
            self.asm.sub_reg_64(X15, X13, X14);
            self.asm.tst_reg_64(X14, X14);
            self.asm.csel_64(X14, X15, XZR, Condition::Ne);
        }
    }

    /// Shift/rotate/double-shift result into X11. Inputs: X9 = destination
    /// zero-extended to the operand width, X10 = masked count, X14 = source
    /// (SHLD/SHRD only), X16 = old CF. A masked count of zero yields the
    /// destination unchanged, as in the shared semantics (the final CSEL
    /// also covers the SHLD/SHRD formulas, whose cross-operand term would
    /// otherwise leak in at count zero through ARM64's modulo-64 shift
    /// amounts).
    fn shift_result(&mut self, insn: &Insn, bits: u64) {
        match insn.op {
            Op::Shl => self.asm.lslv(X11, X9, X10, true),
            Op::Shr => self.asm.lsrv(X11, X9, X10, true),
            Op::Sar => {
                self.asm.mov_reg_64(X12, X9);
                self.sign_extend_operand(X12, insn.size);
                self.asm.asrv(X11, X12, X10, true);
            }
            Op::Rol | Op::Ror => {
                // X12 = count % bits (bits is a power of two). Operating on
                // the zero-extended 64-bit value and truncating to the
                // operand width afterwards gives the width-domain rotate,
                // including the count % bits == 0 identity.
                self.asm.mov_reg_64(X12, X10);
                if bits < 64 {
                    self.asm.load_imm_64(X13, bits - 1);
                    self.asm.and_reg_64(X12, X12, X13);
                }
                self.asm.load_imm_64(X13, bits);
                self.asm.sub_reg_64(X13, X13, X12);
                if insn.op == Op::Rol {
                    self.asm.lslv(X11, X9, X12, true);
                    self.asm.lsrv(X15, X9, X13, true);
                } else {
                    self.asm.lsrv(X11, X9, X12, true);
                    self.asm.lslv(X15, X9, X13, true);
                }
                self.asm.orr_reg_64(X11, X11, X15);
            }
            Op::Rcl | Op::Rcr => {
                // Ring left-rotate by k (see `shift_ring_amount`): the low
                // bits are dst<<k, dst>>(bits+1-k) and old-CF<<(k-1), the
                // last term zero at k=0.
                self.shift_ring_amount(insn, bits);
                self.asm.lslv(X11, X9, X14, true);
                // k=64 (RCR by 1 at 64-bit): ARM64 masks the shift amount
                // to 0, but the ring term dst<<64 has no low bits.
                self.asm.load_imm_64(X12, 64);
                self.asm.cmp_reg_64(X14, X12);
                self.asm.csel_64(X11, XZR, X11, Condition::Cs);
                self.asm.load_imm_64(X13, bits + 1);
                self.asm.sub_reg_64(X13, X13, X14);
                self.asm.lsrv(X15, X9, X13, true);
                // At bits=64, k=1 the amount is 64, which ARM64 would mask
                // to 0 (yielding dst) instead of the ring's zero term.
                self.asm.load_imm_64(X12, 64);
                self.asm.cmp_reg_64(X13, X12);
                self.asm.csel_64(X15, XZR, X15, Condition::Cs);
                self.asm.tst_reg_64(X14, X14);
                self.asm.csel_64(X15, X15, XZR, Condition::Ne);
                self.asm.load_imm_64(X13, 1);
                self.asm.sub_reg_64(X13, X14, X13);
                self.asm.lslv(X12, X16, X13, true);
                self.asm.tst_reg_64(X14, X14);
                self.asm.csel_64(X12, X12, XZR, Condition::Ne);
                self.asm.orr_reg_64(X11, X11, X15);
                self.asm.orr_reg_64(X11, X11, X12);
            }
            Op::Shld => {
                self.asm.lslv(X11, X9, X10, true);
                self.asm.load_imm_64(X13, bits);
                self.asm.sub_reg_64(X13, X13, X10);
                self.asm.lsrv(X15, X14, X13, true);
                self.asm.orr_reg_64(X11, X11, X15);
                if insn.size == 2 {
                    // Only 16-bit double shifts can have count > bits: the
                    // 32-bit pair still fits the 64-bit register.
                    self.asm.load_imm_64(X13, bits);
                    self.asm.lslv(X15, X9, X13, true);
                    self.asm.orr_reg_64(X15, X15, X14);
                    self.asm.lslv(X15, X15, X10, true);
                    self.asm.load_imm_64(X13, bits);
                    self.asm.lsrv(X15, X15, X13, true);
                    self.asm.load_imm_64(X13, bits);
                    self.asm.cmp_reg_64(X10, X13);
                    self.asm.csel_64(X11, X11, X15, Condition::Ls);
                }
            }
            Op::Shrd => {
                self.asm.lsrv(X11, X9, X10, true);
                self.asm.load_imm_64(X13, bits);
                self.asm.sub_reg_64(X13, X13, X10);
                self.asm.lslv(X15, X14, X13, true);
                self.asm.orr_reg_64(X11, X11, X15);
                if insn.size == 2 {
                    self.asm.load_imm_64(X13, bits);
                    self.asm.lslv(X15, X14, X13, true);
                    self.asm.orr_reg_64(X15, X15, X9);
                    self.asm.lsrv(X15, X15, X10, true);
                    self.asm.load_imm_64(X13, bits);
                    self.asm.cmp_reg_64(X10, X13);
                    self.asm.csel_64(X11, X11, X15, Condition::Ls);
                }
            }
            _ => unreachable!("shift_result runs only for shift/rotate ops"),
        }
        self.asm.tst_reg_64(X10, X10);
        self.asm.csel_64(X11, X11, X9, Condition::Ne);
        self.zero_extend(X11, insn.size);
    }

    /// Store the flags a shift writes, mirroring `x86_exec::shift` and
    /// `double_shift` on the defined flags only. Inputs as in
    /// [`Self::shift_result`], plus X11 = masked result and X17 = old OF
    /// (loaded when OF is live). The caller guarantees a nonzero masked
    /// count, so no store here needs its own count check except OF (only
    /// defined at count one) and the 16-bit double-shift count>bits case,
    /// which writes no flags at all. AF is never written by a shift.
    /// `flags_written` stays 0 for this family in `x86_table`, so block
    /// liveness keeps earlier flag writers live across a shift: that is
    /// the safe conservative choice precisely because a zero masked count
    /// writes nothing, and this routine's own stores are gated on the
    /// runtime count instead.
    fn shift_flags(&mut self, insn: &Insn, bits: u64, live: u8) {
        let double = matches!(insn.op, Op::Shld | Op::Shrd);
        let mut skip_all = None;
        if double && insn.size == 2 {
            self.asm.load_imm_64(X13, bits);
            self.asm.cmp_reg_64(X10, X13);
            skip_all = Some(self.asm.current_offset());
            self.asm.b_cond(Condition::Hi, 0);
        }
        if live & (CF_BIT | OF_BIT) != 0 {
            match insn.op {
                Op::Shl => {
                    self.asm.load_imm_64(X13, bits);
                    self.asm.sub_reg_64(X13, X13, X10);
                    self.asm.lsrv(X12, X9, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                    self.asm.load_imm_64(X13, bits);
                    self.asm.cmp_reg_64(X10, X13);
                    self.asm.csel_64(X12, X16, X12, Condition::Cs);
                }
                Op::Shr => {
                    self.asm.load_imm_64(X13, 1);
                    self.asm.sub_reg_64(X13, X10, X13);
                    self.asm.lsrv(X12, X9, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                    self.asm.load_imm_64(X13, bits);
                    self.asm.cmp_reg_64(X10, X13);
                    self.asm.csel_64(X12, X16, X12, Condition::Cs);
                }
                Op::Sar => {
                    self.asm.mov_reg_64(X14, X9);
                    self.sign_extend_operand(X14, insn.size);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.sub_reg_64(X13, X10, X13);
                    self.asm.lsrv(X12, X14, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                }
                Op::Rol => {
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X11, X13);
                }
                Op::Ror => {
                    self.asm.load_imm_64(X13, bits - 1);
                    self.asm.lsrv(X12, X11, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                }
                Op::Rcl | Op::Rcr => {
                    self.shift_ring_amount(insn, bits);
                    self.asm.load_imm_64(X13, bits);
                    self.asm.sub_reg_64(X13, X13, X14);
                    self.asm.lsrv(X12, X9, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                    self.asm.tst_reg_64(X14, X14);
                    self.asm.csel_64(X12, X16, X12, Condition::Eq);
                }
                Op::Shld => {
                    self.asm.load_imm_64(X13, bits);
                    self.asm.sub_reg_64(X13, X13, X10);
                    self.asm.lsrv(X12, X9, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                }
                Op::Shrd => {
                    self.asm.load_imm_64(X13, 1);
                    self.asm.sub_reg_64(X13, X10, X13);
                    self.asm.lsrv(X12, X9, X13, true);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.and_reg_64(X12, X12, X13);
                }
                _ => unreachable!("shift_flags runs only for shift/rotate ops"),
            }
            if live & CF_BIT != 0 {
                self.asm.strb_uoff(X12, X19, CF);
            }
        }
        if matches!(insn.op, Op::Shl | Op::Shr | Op::Sar | Op::Shld | Op::Shrd) {
            if live & ZF_BIT != 0 {
                self.asm.cmp_reg_64(X11, XZR);
                self.asm.cset_32(X13, Condition::Eq);
                self.asm.strb_uoff(X13, X19, ZF);
            }
            if live & SF_BIT != 0 {
                if insn.size == 8 {
                    self.asm.tst_reg_64(X11, X11);
                    self.asm.cset_32(X13, Condition::Mi);
                } else {
                    self.asm.ubfx_bit_32(X13, X11, (bits - 1) as u8);
                }
                self.asm.strb_uoff(X13, X19, SF);
            }
            if live & PF_BIT != 0 {
                self.asm.eor_lsr_32(X13, X11, X11, 4);
                self.asm.eor_lsr_32(X13, X13, X13, 2);
                self.asm.eor_lsr_32(X13, X13, X13, 1);
                self.asm.load_imm_64(X14, 1);
                self.asm.bic_reg_32(X13, X14, X13);
                self.asm.strb_uoff(X13, X19, PF);
            }
        }
        if live & OF_BIT != 0 {
            match insn.op {
                Op::Sar => self.asm.mov_reg_64(X13, XZR),
                Op::Shl | Op::Rol | Op::Rcl => {
                    self.asm.load_imm_64(X14, bits - 1);
                    self.asm.lsrv(X13, X11, X14, true);
                    self.asm.load_imm_64(X14, 1);
                    self.asm.and_reg_64(X13, X13, X14);
                    self.asm.eor_reg_64(X13, X13, X12);
                }
                Op::Shr => {
                    self.asm.load_imm_64(X14, bits - 1);
                    self.asm.lsrv(X13, X9, X14, true);
                    self.asm.load_imm_64(X14, 1);
                    self.asm.and_reg_64(X13, X13, X14);
                }
                Op::Ror | Op::Rcr => {
                    self.asm.load_imm_64(X14, bits - 1);
                    self.asm.lsrv(X13, X11, X14, true);
                    self.asm.load_imm_64(X15, bits - 2);
                    self.asm.lsrv(X15, X11, X15, true);
                    self.asm.load_imm_64(X14, 1);
                    self.asm.and_reg_64(X13, X13, X14);
                    self.asm.and_reg_64(X15, X15, X14);
                    self.asm.eor_reg_64(X13, X13, X15);
                }
                Op::Shld | Op::Shrd => {
                    self.asm.load_imm_64(X14, bits - 1);
                    self.asm.lsrv(X13, X11, X14, true);
                    self.asm.lsrv(X15, X9, X14, true);
                    self.asm.load_imm_64(X14, 1);
                    self.asm.and_reg_64(X13, X13, X14);
                    self.asm.and_reg_64(X15, X15, X14);
                    self.asm.eor_reg_64(X13, X13, X15);
                }
                _ => unreachable!("shift_flags runs only for shift/rotate ops"),
            }
            self.asm.load_imm_64(X14, 1);
            self.asm.cmp_reg_64(X10, X14);
            self.asm.csel_64(X13, X13, X17, Condition::Eq);
            self.asm.strb_uoff(X13, X19, OF);
        }
        if let Some(skip) = skip_all {
            let end = self.asm.current_offset();
            self.asm
                .patch_b_cond(skip, Condition::Hi, end as i32 - skip as i32);
        }
    }

    /// Lower SHL/SHR/SAR/ROL/ROR/RCL/RCR/SHLD/SHRD. Register destinations
    /// compute the result and flags, then store once. A memory destination
    /// keeps the old value in X21 across the store helper and recomputes
    /// the flags afterwards (the `alu` pattern), so a faulting store or
    /// load leaves destination and flags unchanged, exactly as the shared
    /// semantics commit them. The count, double-shift source and old
    /// CF/OF bytes are re-read after the store: the helper cannot change
    /// guest registers or the not-yet-stored flags. A zero masked count
    /// still stores the destination back (the shared semantics'
    /// permission check and 32-bit zero-extension) and writes no flags.
    fn shift_rotate(&mut self, insn: &Insn, completed: usize, live: u8) {
        let bits = 8 * u64::from(insn.size);
        let double = matches!(insn.op, Op::Shld | Op::Shrd);
        self.load_rm(X9, insn, completed);
        self.zero_extend(X9, insn.size);
        if double {
            self.shift_double_source(insn);
        }
        self.shift_count(insn);
        self.asm.ldrb_uoff(X16, X19, CF);
        if live & OF_BIT != 0 {
            self.asm.ldrb_uoff(X17, X19, OF);
        }
        if insn.memory().is_some() {
            self.asm.mov_reg_64(X21, X9);
            self.shift_result(insn, bits);
            self.store_rm(insn, X11, completed);
            self.asm.mov_reg_64(X9, X21);
            if double {
                self.shift_double_source(insn);
            }
            self.shift_count(insn);
            self.asm.ldrb_uoff(X16, X19, CF);
            if live & OF_BIT != 0 {
                self.asm.ldrb_uoff(X17, X19, OF);
            }
            let skip_flags = self.asm.current_offset();
            self.asm.cbz_64(X10, 0);
            self.shift_result(insn, bits);
            self.shift_flags(insn, bits, live);
            let end = self.asm.current_offset();
            self.asm
                .patch_cbz_64(skip_flags, X10, end as i32 - skip_flags as i32);
        } else {
            self.shift_result(insn, bits);
            let skip_flags = self.asm.current_offset();
            self.asm.cbz_64(X10, 0);
            self.shift_flags(insn, bits, live);
            let end = self.asm.current_offset();
            self.asm
                .patch_cbz_64(skip_flags, X10, end as i32 - skip_flags as i32);
            self.store_rm(insn, X11, completed);
        }
    }

    /// Load a 16-byte memory operand into X0 (low) and X1 (high).
    fn load_wide(&mut self, insn: &Insn, operand: &MemOperand, completed: usize) {
        self.effective_address(operand, true);
        let helper = if FORMS[usize::from(insn.form)].unaligned {
            read_u128_helper as *const ()
        } else {
            read_aligned_u128_helper as *const ()
        };
        self.call_helper(helper as u64);
        self.guard(insn, completed);
    }

    /// Store both halves of a guest XMM register.
    fn store_halves(&mut self, index: u8, low: u8, high: u8) {
        self.asm.str_uoff_64(low, X19, xmm_offset(index));
        self.asm.str_uoff_64(high, X19, xmm_offset(index) + 8);
    }

    /// Clear bits 255:128 of a guest YMM register.
    fn clear_upper(&mut self, index: u8) {
        self.asm.str_uoff_64(XZR, X19, ymm_high_offset(index));
        self.asm.str_uoff_64(XZR, X19, ymm_high_offset(index) + 8);
    }

    /// Call a 256-bit memory helper on the operand's effective address; the
    /// value moves through [`BlockContext::vector_scratch`].
    fn wide_memory(&mut self, insn: &Insn, operand: &MemOperand, unaligned: u64, aligned: u64) {
        self.effective_address(operand, true);
        let unaligned_form = FORMS[usize::from(insn.form)].unaligned;
        self.call_helper(if unaligned_form { unaligned } else { aligned });
    }

    /// Read the ModRM source of a VEX form into V1 (low) and, at 256 bits, V3
    /// (high). Nothing architectural is written, so a fault here is precise.
    fn load_vex_source(&mut self, insn: &Insn, wide: bool, completed: usize) {
        match insn.rm {
            Some(RmOperand::Mem(operand)) if wide => {
                self.wide_memory(
                    insn,
                    &operand,
                    read_u256_helper as *const () as u64,
                    read_aligned_u256_helper as *const () as u64,
                );
                self.guard(insn, completed);
                self.asm.ldr_q_uoff(1, X20, BLOCK_CTX_VECTOR_SCRATCH_OFFSET);
                self.asm
                    .ldr_q_uoff(3, X20, BLOCK_CTX_VECTOR_SCRATCH_OFFSET + 16);
            }
            Some(RmOperand::Mem(operand)) => {
                self.load_wide(insn, &operand, completed);
                self.asm.fmov_d_from_x(1, X0);
                self.asm.ins_d1_from_x(1, X1);
            }
            Some(RmOperand::Reg(source)) => {
                self.asm.ldr_q_uoff(1, X19, xmm_offset(source.index));
                if wide {
                    self.asm.ldr_q_uoff(3, X19, ymm_high_offset(source.index));
                }
            }
            None => {}
        }
    }

    /// Lower the VEX forms [`vex_vector_native`] accepts. All sources are read
    /// before any destination is written, so a destination that is also a
    /// source, or a faulting memory operand, behaves as in the shared semantics.
    fn vex_vector(&mut self, insn: &Insn, completed: usize) {
        let Some(vex) = insn.vex else {
            return;
        };
        let wide = vex.length == 32;
        let reg = insn.reg.index;
        match (insn.op, insn.encoding, insn.rm) {
            (Op::Movss | Op::Movsd, encoding, Some(RmOperand::Reg(rm))) => {
                let (target, scalar) = if encoding == Encoding::XmmRm {
                    (reg, rm.index)
                } else {
                    (rm.index, reg)
                };
                // Save the low lane before copying the merge source: the
                // destination may itself supply the scalar.
                let merge = vex.source.expect("native register move has a merge source");
                self.asm.ldr_uoff_64(X9, X19, xmm_offset(scalar));
                if merge != target {
                    self.asm.ldr_q_uoff(0, X19, xmm_offset(merge));
                    self.asm.str_q_uoff(0, X19, xmm_offset(target));
                }
                if insn.op == Op::Movss {
                    self.asm.str_uoff_32(X9, X19, xmm_offset(target));
                } else {
                    self.asm.str_uoff_64(X9, X19, xmm_offset(target));
                }
                self.clear_upper(target);
            }
            (Op::Movss | Op::Movsd, Encoding::XmmRm, Some(RmOperand::Mem(_))) => {
                self.vector_load(insn, completed);
                self.clear_upper(reg);
            }
            // Scalar and full-width stores leave the source intact.
            (_, Encoding::RmXmm, Some(RmOperand::Mem(operand))) => {
                if wide {
                    self.asm.ldr_q_uoff(0, X19, xmm_offset(reg));
                    self.asm.str_q_uoff(0, X20, BLOCK_CTX_VECTOR_SCRATCH_OFFSET);
                    self.asm.ldr_q_uoff(0, X19, ymm_high_offset(reg));
                    self.asm
                        .str_q_uoff(0, X20, BLOCK_CTX_VECTOR_SCRATCH_OFFSET + 16);
                    self.wide_memory(
                        insn,
                        &operand,
                        write_u256_helper as *const () as u64,
                        write_aligned_u256_helper as *const () as u64,
                    );
                    self.guard(insn, completed);
                } else {
                    self.vector_store(insn, completed);
                }
            }
            // Register-to-register store form: the ModRM register is written.
            (_, Encoding::RmXmm, Some(RmOperand::Reg(target))) => {
                self.asm.ldr_q_uoff(0, X19, xmm_offset(reg));
                if wide {
                    self.asm.ldr_q_uoff(2, X19, ymm_high_offset(reg));
                }
                self.asm.str_q_uoff(0, X19, xmm_offset(target.index));
                if wide {
                    self.asm.str_q_uoff(2, X19, ymm_high_offset(target.index));
                } else {
                    self.clear_upper(target.index);
                }
            }
            // Loads and register moves.
            (Op::Movaps | Op::Movups | Op::Movdqa | Op::Movdqu, _, _) => {
                self.load_vex_source(insn, wide, completed);
                self.asm.str_q_uoff(1, X19, xmm_offset(reg));
                if wide {
                    self.asm.str_q_uoff(3, X19, ymm_high_offset(reg));
                } else {
                    self.clear_upper(reg);
                }
            }
            // Broadcasts replicate one element of the source; a memory
            // operand is exactly that element, not a whole vector.
            (
                Op::Vpbroadcastb | Op::Vpbroadcastq | Op::Vbroadcastss | Op::Vbroadcastsd,
                Encoding::XmmRm,
                _,
            ) => {
                let lane = match insn.op {
                    Op::Vpbroadcastb => 8,
                    Op::Vpbroadcastq | Op::Vbroadcastsd => 64,
                    _ => 32,
                };
                match insn.rm {
                    Some(RmOperand::Reg(source)) => {
                        self.asm.ldr_q_uoff(1, X19, xmm_offset(source.index));
                    }
                    Some(RmOperand::Mem(_)) => {
                        self.load_rm(X9, insn, completed);
                        self.asm.fmov_d_from_x(1, X9);
                    }
                    None => return,
                }
                self.asm.dup_element(0, 1, lane, 0);
                self.asm.str_q_uoff(0, X19, xmm_offset(reg));
                if wide {
                    // Both halves of a 256-bit broadcast are the same splat.
                    self.asm.str_q_uoff(0, X19, ymm_high_offset(reg));
                } else {
                    self.clear_upper(reg);
                }
            }
            // VMOVQ XMM, r/m64: the scalar is zero-extended into the low half
            // and the upper half of the destination is cleared.
            (Op::Movd, Encoding::XmmGpr, _) => {
                self.load_rm(X9, insn, completed);
                if insn.size == 4 {
                    self.asm.mov_reg_32(X9, X9);
                }
                self.store_halves(reg, X9, XZR);
                self.clear_upper(reg);
            }
            (Op::Movq, Encoding::XmmRm, _) => {
                match insn.rm {
                    Some(RmOperand::Reg(source)) => {
                        self.asm.ldr_uoff_64(X9, X19, xmm_offset(source.index));
                    }
                    Some(RmOperand::Mem(_)) => self.load_rm(X9, insn, completed),
                    None => return,
                }
                self.store_halves(reg, X9, XZR);
                self.clear_upper(reg);
            }
            (Op::Shufps, Encoding::XmmRmImm, Some(RmOperand::Reg(source))) => {
                self.asm.ldr_q_uoff(0, X19, xmm_offset(source.index));
                self.asm.dup_element(0, 0, 32, insn.imm as u32 & 3);
                self.asm.str_q_uoff(0, X19, xmm_offset(reg));
                self.clear_upper(reg);
            }
            // Lane-wise operations: destination = op(VEX.vvvv, ModRM source).
            (op, _, _) => {
                let (Some((base, swapped)), Some(first)) = (neon_operation(op), vex.source) else {
                    return;
                };
                self.load_vex_source(insn, wide, completed);
                let asm = &mut *self.asm;
                asm.ldr_q_uoff(0, X19, xmm_offset(first));
                if wide {
                    asm.ldr_q_uoff(2, X19, ymm_high_offset(first));
                }
                // BIC is `Vn & !Vm`; VPANDN is `!first & source`.
                let (n, m) = if swapped { (1, 0) } else { (0, 1) };
                asm.neon3(base, 0, n, m);
                if wide {
                    asm.neon3(base, 2, n + 2, m + 2);
                }
                asm.str_q_uoff(0, X19, xmm_offset(reg));
                if wide {
                    asm.str_q_uoff(2, X19, ymm_high_offset(reg));
                } else {
                    self.clear_upper(reg);
                }
            }
        }
    }

    fn vector(&mut self, insn: &Insn, completed: usize, live: u8) {
        if insn.vex.is_some() {
            return self.vex_vector(insn, completed);
        }
        let reg = insn.reg.index;
        match (insn.op, insn.encoding) {
            (Op::Ptest, _) => self.ptest(insn, completed, live),
            (Op::Movd, Encoding::XmmGpr) => {
                self.load_rm(X9, insn, completed);
                if insn.size == 4 {
                    self.asm.mov_reg_32(X9, X9);
                }
                self.store_halves(reg, X9, XZR);
            }
            (Op::Movd, _) => {
                self.asm.ldr_uoff_64(X10, X19, xmm_offset(reg));
                self.store_rm(insn, X10, completed);
            }
            (_, Encoding::RmXmm) => self.vector_store(insn, completed),
            (
                Op::Movaps
                | Op::Movups
                | Op::Movdqa
                | Op::Movdqu
                | Op::Movntdqa
                | Op::Movq
                | Op::Movss
                | Op::Movsd
                | Op::Movlps
                | Op::Movhps,
                _,
            ) => self.vector_load(insn, completed),
            (Op::Pblendvb | Op::Blendvps | Op::Blendvpd, _) => {
                let lane = match insn.op {
                    Op::Pblendvb => 8,
                    Op::Blendvps => 32,
                    _ => 64,
                };
                self.load_vector_source(insn, completed);
                let asm = &mut *self.asm;
                asm.ldr_q_uoff(0, X19, xmm_offset(reg));
                asm.ldr_q_uoff(2, X19, xmm_offset(0));
                // The sign of each lane of XMM0 selects the source.
                asm.sshr_vector(2, 2, lane, lane - 1);
                asm.neon3(NEON_BSL, 2, 1, 0);
                asm.str_q_uoff(2, X19, xmm_offset(reg));
            }
            (op, _) if neon_widening(op).is_some() => {
                let Some((signed, steps)) = neon_widening(op) else {
                    return;
                };
                self.load_vector_source(insn, completed);
                let extend = if signed { NEON_SXTL } else { NEON_UXTL };
                for lane in steps {
                    self.asm.neon3(extend | lane << 16, 1, 1, 0);
                }
                self.asm.str_q_uoff(1, X19, xmm_offset(reg));
            }
            (op, Encoding::RmImmXmm) => {
                let Some(RmOperand::Reg(target)) = insn.rm else {
                    return;
                };
                let offset = xmm_offset(target.index);
                let lane = match op {
                    Op::Psllw | Op::Psrlw | Op::Psraw => 16,
                    Op::Pslld | Op::Psrld | Op::Psrad => 32,
                    _ => 64,
                };
                let count = insn.imm.min(u64::from(lane)) as u32;
                if count == 0 {
                    return;
                }
                let asm = &mut *self.asm;
                asm.ldr_q_uoff(0, X19, offset);
                match op {
                    Op::Psllw | Op::Pslld | Op::Psllq if count == lane => {
                        asm.neon3(NEON_EOR, 0, 0, 0);
                    }
                    Op::Psllw | Op::Pslld | Op::Psllq => asm.shl_vector(0, 0, lane, count),
                    Op::Psraw | Op::Psrad => asm.sshr_vector(0, 0, lane, count),
                    _ => asm.ushr_vector(0, 0, lane, count),
                }
                asm.str_q_uoff(0, X19, offset);
            }
            (op, _) => {
                let Some((base, swapped)) = neon_operation(op) else {
                    return;
                };
                self.load_vector_source(insn, completed);
                let asm = &mut *self.asm;
                asm.ldr_q_uoff(0, X19, xmm_offset(reg));
                if swapped {
                    asm.neon3(base, 0, 1, 0);
                } else {
                    asm.neon3(base, 0, 0, 1);
                }
                asm.str_q_uoff(0, X19, xmm_offset(reg));
            }
        }
    }

    /// Lower legacy PTEST. The XMM state is already two scalar qwords, so the
    /// conjunctions are cheaper and easier to audit in GPRs than through NEON.
    /// A memory source is loaded completely before any flag is committed.
    fn ptest(&mut self, insn: &Insn, completed: usize, live: u8) {
        match insn.rm {
            Some(RmOperand::Mem(operand)) => {
                self.load_wide(insn, &operand, completed);
                self.asm.mov_reg_64(X11, X0);
                self.asm.mov_reg_64(X12, X1);
            }
            Some(RmOperand::Reg(source)) => {
                self.asm.ldr_uoff_64(X11, X19, xmm_offset(source.index));
                self.asm.ldr_uoff_64(X12, X19, xmm_offset(source.index) + 8);
            }
            None => unreachable!("PTEST always has a ModRM source"),
        }
        self.asm.ldr_uoff_64(X9, X19, xmm_offset(insn.reg.index));
        self.asm
            .ldr_uoff_64(X10, X19, xmm_offset(insn.reg.index) + 8);

        // ZF = ((dst & src) == 0), OR-reduced across both qwords.
        self.asm.and_reg_64(X13, X9, X11);
        self.asm.and_reg_64(X14, X10, X12);
        self.asm.orr_reg_64(X13, X13, X14);
        // CF = ((~dst & src) == 0), likewise across both qwords.
        self.asm.mvn_64(X15, X9);
        self.asm.and_reg_64(X15, X15, X11);
        self.asm.mvn_64(X16, X10);
        self.asm.and_reg_64(X16, X16, X12);
        self.asm.orr_reg_64(X15, X15, X16);

        if live & ZF_BIT != 0 {
            self.asm.tst_reg_64(X13, X13);
            self.asm.cset_32(X17, Condition::Eq);
            self.asm.strb_uoff(X17, X19, ZF);
        }
        if live & CF_BIT != 0 {
            self.asm.tst_reg_64(X15, X15);
            self.asm.cset_32(X17, Condition::Eq);
            self.asm.strb_uoff(X17, X19, CF);
        }
        // PTEST clears OF, SF, AF and PF (Intel SDM Vol. 2B, "PTEST").
        for (bit, offset) in [(OF_BIT, OF), (SF_BIT, SF), (AF_BIT, AF), (PF_BIT, PF)] {
            if live & bit != 0 {
                self.asm.strb_uoff(XZR, X19, offset);
            }
        }
    }

    /// The XMM or memory source in V1, with zeros above a narrow memory operand.
    fn load_vector_source(&mut self, insn: &Insn, completed: usize) {
        match insn.rm {
            Some(RmOperand::Mem(operand)) if insn.rm_size == 16 => {
                self.load_wide(insn, &operand, completed);
                self.asm.fmov_d_from_x(1, X0);
                self.asm.ins_d1_from_x(1, X1);
            }
            Some(RmOperand::Mem(_)) => {
                self.load_rm(X9, insn, completed);
                self.asm.fmov_d_from_x(1, X9);
            }
            Some(RmOperand::Reg(source)) => {
                self.asm.ldr_q_uoff(1, X19, xmm_offset(source.index));
            }
            None => {}
        }
    }

    fn vector_load(&mut self, insn: &Insn, completed: usize) {
        let reg = insn.reg.index;
        let target = xmm_offset(reg);
        match insn.rm {
            Some(RmOperand::Mem(operand)) if insn.rm_size == 16 => {
                self.load_wide(insn, &operand, completed);
                self.store_halves(reg, X0, X1);
            }
            Some(RmOperand::Mem(_)) => {
                self.load_rm(X9, insn, completed);
                match insn.op {
                    Op::Movlps => self.asm.str_uoff_64(X9, X19, target),
                    Op::Movhps => self.asm.str_uoff_64(X9, X19, target + 8),
                    _ => self.store_halves(reg, X9, XZR),
                }
            }
            Some(RmOperand::Reg(source)) => {
                let from = xmm_offset(source.index);
                let asm = &mut *self.asm;
                match insn.op {
                    Op::Movss => {
                        asm.ldr_uoff_32(X9, X19, from);
                        asm.str_uoff_32(X9, X19, target);
                    }
                    Op::Movsd => {
                        asm.ldr_uoff_64(X9, X19, from);
                        asm.str_uoff_64(X9, X19, target);
                    }
                    Op::Movq => {
                        asm.ldr_uoff_64(X9, X19, from);
                        self.store_halves(reg, X9, XZR);
                    }
                    // MOVHLPS and MOVLHPS.
                    Op::Movlps => {
                        asm.ldr_uoff_64(X9, X19, from + 8);
                        asm.str_uoff_64(X9, X19, target);
                    }
                    Op::Movhps => {
                        asm.ldr_uoff_64(X9, X19, from);
                        asm.str_uoff_64(X9, X19, target + 8);
                    }
                    _ => {
                        asm.ldr_q_uoff(0, X19, from);
                        asm.str_q_uoff(0, X19, target);
                    }
                }
            }
            None => {}
        }
    }

    fn vector_store(&mut self, insn: &Insn, completed: usize) {
        let from = xmm_offset(insn.reg.index);
        match insn.rm {
            Some(RmOperand::Mem(operand)) if insn.rm_size == 16 => {
                self.asm.ldr_uoff_64(X2, X19, from);
                self.asm.ldr_uoff_64(X3, X19, from + 8);
                self.effective_address(&operand, true);
                let helper = if FORMS[usize::from(insn.form)].unaligned {
                    write_u128_helper as *const ()
                } else {
                    write_aligned_u128_helper as *const ()
                };
                self.call_helper(helper as u64);
                self.guard(insn, completed);
            }
            Some(RmOperand::Mem(_)) => {
                let half = if insn.op == Op::Movhps { 8 } else { 0 };
                self.asm.ldr_uoff_64(X10, X19, from + half);
                self.store_rm(insn, X10, completed);
            }
            Some(RmOperand::Reg(target)) => {
                let to = xmm_offset(target.index);
                match insn.op {
                    Op::Movss => {
                        self.asm.ldr_uoff_32(X9, X19, from);
                        self.asm.str_uoff_32(X9, X19, to);
                    }
                    Op::Movsd => {
                        self.asm.ldr_uoff_64(X9, X19, from);
                        self.asm.str_uoff_64(X9, X19, to);
                    }
                    Op::Movq => {
                        self.asm.ldr_uoff_64(X9, X19, from);
                        self.store_halves(target.index, X9, XZR);
                    }
                    _ => {
                        self.asm.ldr_q_uoff(0, X19, from);
                        self.asm.str_q_uoff(0, X19, to);
                    }
                }
            }
            None => {}
        }
    }

    /// Lower one BMI2 variable shift. Both inputs are read before the
    /// destination is written, so aliasing the destination with the value or
    /// the count cannot change the result.
    fn bmi_variable_shift(&mut self, insn: &Insn, completed: usize) {
        let count = insn
            .vex
            .and_then(|vex| vex.source)
            .expect("native BMI variable shift has a VEX count register");
        self.load_rm(X9, insn, completed);
        self.load_reg(
            X10,
            RegOperand {
                index: count,
                high: false,
            },
        );
        let wide = insn.size == 8;
        match insn.op {
            Op::Shlx => self.asm.lslv(X11, X9, X10, wide),
            Op::Shrx => self.asm.lsrv(X11, X9, X10, wide),
            _ => self.asm.asrv(X11, X9, X10, wide),
        }
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower PDEP or PEXT with a bounded data-dependent ARM64 bit loop. The
    /// loop consumes one lowest set mask bit per iteration and stops when the
    /// width-masked control reaches zero, so a 64-bit form executes at most 64
    /// iterations. Both inputs are read and width-masked before the one
    /// destination write, preserving checked-memory faults and aliasing.
    fn parallel_bit_transfer(&mut self, insn: &Insn, completed: usize) {
        let source = insn
            .vex
            .and_then(|vex| vex.source)
            .expect("native PDEP/PEXT has a VEX source register");
        self.load_rm(X9, insn, completed);
        self.load_reg(
            X10,
            RegOperand {
                index: source,
                high: false,
            },
        );
        if insn.size == 4 {
            self.zero_extend(X9, 4);
            self.zero_extend(X10, 4);
        }
        self.asm.mov_reg_64(X13, X9); // remaining mask
        self.asm.mov_reg_64(X11, XZR); // result
        // PEXT uses this as the next compressed bit; PDEP uses it as the
        // constant one in the low-source-bit test. Both start at one.
        self.asm.movz_64(X12, 1, 0);

        let loop_start = self.asm.current_offset();
        let exit = self.asm.current_offset();
        self.asm.cbz_64(X13, 0);
        // lowest = mask & -mask.
        self.asm.sub_reg_64(X14, XZR, X13);
        self.asm.and_reg_64(X14, X13, X14);
        if insn.op == Op::Pdep {
            // contribution = lowest & -(source & 1).
            self.asm.and_reg_64(X15, X10, X12);
            self.asm.sub_reg_64(X15, XZR, X15);
            self.asm.and_reg_64(X15, X15, X14);
            self.asm.orr_reg_64(X11, X11, X15);
            self.asm.lsr_imm_64(X10, X10, 1);
        } else {
            // contribution = outbit & -(source_bit != 0).
            self.asm.and_reg_64(X15, X10, X14);
            self.asm.cmp_reg_64(X15, XZR);
            self.asm.cset_32(X15, Condition::Ne);
            self.asm.sub_reg_64(X15, XZR, X15);
            self.asm.and_reg_64(X15, X15, X12);
            self.asm.orr_reg_64(X11, X11, X15);
            self.asm.add_reg_64(X12, X12, X12);
        }
        // mask &= mask - 1, then repeat while it is nonzero.
        self.asm.sub_imm_64(X16, X13, 1);
        self.asm.and_reg_64(X13, X13, X16);
        let back = loop_start as i32 - self.asm.current_offset() as i32;
        self.asm.b(back);
        let end = self.asm.current_offset();
        self.asm.patch_cbz_64(exit, X13, end as i32 - exit as i32);
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower TZCNT or LZCNT. The source is zero-extended to its operand
    /// width first, so ARM64's 64-bit counts need only the width adjustment
    /// or zero-source clamp documented for the x86 forms.
    fn bit_count(&mut self, insn: &Insn, completed: usize, live: u8) {
        self.load_rm(X9, insn, completed);
        self.zero_extend(X9, insn.size);
        let bits = u64::from(8 * insn.size);
        if insn.op == Op::Tzcnt {
            self.asm.rbit_64(X10, X9);
            self.asm.clz_64(X10, X10);
            self.asm.load_imm_64(X11, bits);
            self.asm.cmp_reg_64(X10, X11);
            self.asm.csel_64(X11, X10, X11, Condition::Cc);
        } else {
            self.asm.clz_64(X10, X9);
            if insn.size != 8 {
                self.asm.load_imm_64(X11, 64 - bits);
                self.asm.sub_reg_64(X11, X10, X11);
            } else {
                self.asm.mov_reg_64(X11, X10);
            }
        }
        if live & CF_BIT != 0 {
            self.asm.cmp_reg_64(X9, XZR);
            self.asm.cset_32(X12, Condition::Eq);
            self.asm.strb_uoff(X12, X19, CF);
        }
        if live & ZF_BIT != 0 {
            self.asm.cmp_reg_64(X11, XZR);
            self.asm.cset_32(X12, Condition::Eq);
            self.asm.strb_uoff(X12, X19, ZF);
        }
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower POPCNT with a fixed straight-line SWAR reduction. The source is
    /// zero-extended before the reduction, so one 64-bit reduction covers all
    /// three x86 operand widths without a data-dependent loop or helper call.
    fn popcnt(&mut self, insn: &Insn, completed: usize) {
        self.load_rm(X9, insn, completed);
        self.zero_extend(X9, insn.size);
        self.asm.mov_reg_64(X10, X9);

        // x -= (x >> 1) & 0x5555...
        self.asm.load_imm_64(X11, 0x5555_5555_5555_5555);
        self.asm.lsr_imm_64(X12, X10, 1);
        self.asm.and_reg_64(X12, X12, X11);
        self.asm.sub_reg_64(X10, X10, X12);
        // x = (x & 0x3333...) + ((x >> 2) & 0x3333...).
        self.asm.load_imm_64(X11, 0x3333_3333_3333_3333);
        self.asm.and_reg_64(X13, X10, X11);
        self.asm.lsr_imm_64(X12, X10, 2);
        self.asm.and_reg_64(X12, X12, X11);
        self.asm.add_reg_64(X10, X13, X12);
        // x = (x + (x >> 4)) & 0x0f0f..., then horizontally add its bytes.
        self.asm.load_imm_64(X11, 0x0F0F_0F0F_0F0F_0F0F);
        self.asm.lsr_imm_64(X12, X10, 4);
        self.asm.add_reg_64(X10, X10, X12);
        self.asm.and_reg_64(X10, X10, X11);
        for shift in [8, 16, 32] {
            self.asm.lsr_imm_64(X12, X10, shift);
            self.asm.add_reg_64(X10, X10, X12);
        }
        self.asm.load_imm_64(X11, 0x7F);
        self.asm.and_reg_64(X11, X10, X11);

        // POPCNT writes ZF from a zero source and clears the other five flags
        // its table entry owns (Intel SDM Vol. 2A, POPCNT).
        self.asm.cmp_reg_64(X9, XZR);
        self.asm.cset_32(X12, Condition::Eq);
        self.asm.strb_uoff(X12, X19, ZF);
        for flag in [CF, OF, SF, PF, AF] {
            self.asm.strb_uoff(XZR, X19, flag);
        }
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower ANDN (`~src1 & src2`). Both inputs are read and width-masked
    /// before the single destination write, so aliasing and memory faults keep
    /// architectural behavior exact.
    fn andn(&mut self, insn: &Insn, completed: usize) {
        self.load_rm(X10, insn, completed);
        self.zero_extend(X10, insn.size);
        self.load_reg(
            X9,
            RegOperand {
                index: insn.vex.unwrap().source.unwrap(),
                high: false,
            },
        );
        self.zero_extend(X9, insn.size);
        self.asm.mvn_64(X11, X9);
        self.asm.and_reg_64(X11, X11, X10);
        if insn.size == 4 {
            self.asm.mov_reg_32(X11, X11);
            self.asm.tst_reg_32(X11, X11);
        } else {
            self.asm.tst_reg_64(X11, X11);
        }
        self.asm.strb_uoff(XZR, X19, CF);
        self.asm.strb_uoff(XZR, X19, OF);
        self.asm.cset_32(X12, Condition::Eq);
        self.asm.strb_uoff(X12, X19, ZF);
        self.asm.cset_32(X12, Condition::Mi);
        self.asm.strb_uoff(X12, X19, SF);
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower BLSI, BLSMSK or BLSR. Unlike the other BMI forms here, the
    /// destination is VEX.vvvv; the ModRM operand is the only source.
    fn bls(&mut self, insn: &Insn, completed: usize) {
        self.load_rm(X9, insn, completed);
        self.zero_extend(X9, insn.size);
        match insn.op {
            Op::Blsi => {
                self.asm.sub_reg_64(X10, XZR, X9);
                self.asm.and_reg_64(X11, X9, X10);
            }
            Op::Blsmsk => {
                self.asm.load_imm_64(X10, 1);
                self.asm.sub_reg_64(X10, X9, X10);
                self.asm.eor_reg_64(X11, X10, X9);
            }
            _ => {
                self.asm.load_imm_64(X10, 1);
                self.asm.sub_reg_64(X10, X9, X10);
                self.asm.and_reg_64(X11, X10, X9);
            }
        }
        if insn.size == 4 {
            self.asm.mov_reg_32(X11, X11);
            self.asm.tst_reg_32(X11, X11);
        } else {
            self.asm.tst_reg_64(X11, X11);
        }

        self.asm.strb_uoff(XZR, X19, OF);
        if insn.op == Op::Blsmsk {
            self.asm.strb_uoff(XZR, X19, ZF);
        } else {
            self.asm.cset_32(X12, Condition::Eq);
            self.asm.strb_uoff(X12, X19, ZF);
        }
        self.asm.cset_32(X12, Condition::Mi);
        self.asm.strb_uoff(X12, X19, SF);

        // CF comes from the source, not from the result: nonzero for BLSI,
        // zero for BLSMSK and BLSR (Intel SDM Vol. 2A).
        self.asm.cmp_reg_64(X9, XZR);
        self.asm.cset_32(
            X12,
            if insn.op == Op::Blsi {
                Condition::Ne
            } else {
                Condition::Eq
            },
        );
        self.asm.strb_uoff(X12, X19, CF);
        self.store_reg(
            RegOperand {
                index: insn.vex.unwrap().source.unwrap(),
                high: false,
            },
            insn.size,
            X11,
        );
    }

    /// Lower BEXTR or BZHI with fixed branchless extraction and masking.
    fn bit_extract(&mut self, insn: &Insn, completed: usize) {
        let control = insn
            .vex
            .and_then(|vex| vex.source)
            .expect("native bit extraction has a VEX control register");
        self.load_rm(X9, insn, completed);
        self.zero_extend(X9, insn.size);
        self.load_reg(
            X10,
            RegOperand {
                index: control,
                high: false,
            },
        );
        let bits = u64::from(8 * insn.size);
        self.asm.load_imm_64(X15, 0xFF);
        self.asm.and_reg_64(X13, X10, X15);
        if insn.op == Op::Bextr {
            self.asm.lsr_imm_64(X14, X10, 8);
            self.asm.and_reg_64(X14, X14, X15);
            self.asm.load_imm_64(X15, 63);
            self.asm.cmp_reg_64(X13, X15);
            self.asm.csel_64(X12, X13, X15, Condition::Cc);
            self.asm.lsrv(X11, X9, X12, true);
            self.asm.load_imm_64(X15, bits);
            self.asm.sub_reg_64(X15, X15, X13);
            self.asm.cmp_reg_64(X14, X15);
            self.asm.csel_64(X15, X14, X15, Condition::Cc);
            self.asm.load_imm_64(X12, 64);
            self.asm.sub_reg_64(X12, X12, X15);
            self.asm.load_imm_64(X15, u64::MAX);
            self.asm.lsrv(X15, X15, X12, true);
            self.asm.and_reg_64(X11, X11, X15);
            self.asm.load_imm_64(X15, bits);
            self.asm.cmp_reg_64(X13, X15);
            self.asm.cset_32(X12, Condition::Cc);
            self.asm.cmp_reg_64(X14, XZR);
            self.asm.cset_32(X15, Condition::Ne);
            self.asm.and_reg_64(X12, X12, X15);
            self.asm.cmp_reg_64(X12, XZR);
            self.asm.csel_64(X11, X11, XZR, Condition::Ne);
            if insn.size == 4 {
                self.asm.tst_reg_32(X11, X11);
            } else {
                self.asm.tst_reg_64(X11, X11);
            }
            self.asm.strb_uoff(XZR, X19, CF);
            self.asm.strb_uoff(XZR, X19, OF);
            self.asm.cset_32(X12, Condition::Eq);
            self.asm.strb_uoff(X12, X19, ZF);
        } else {
            self.asm.load_imm_64(X14, 64);
            self.asm.sub_reg_64(X14, X14, X13);
            self.asm.load_imm_64(X15, u64::MAX);
            self.asm.lsrv(X15, X15, X14, true);
            self.asm.cmp_reg_64(X13, XZR);
            self.asm.csel_64(X15, XZR, X15, Condition::Eq);
            self.asm.and_reg_64(X14, X9, X15);
            self.asm.load_imm_64(X15, bits);
            self.asm.cmp_reg_64(X13, X15);
            self.asm.csel_64(X11, X9, X14, Condition::Cs);
            self.asm.cset_32(X12, Condition::Cs);
            self.asm.strb_uoff(X12, X19, CF);
            self.asm.strb_uoff(XZR, X19, OF);
            if insn.size == 4 {
                self.asm.tst_reg_32(X11, X11);
            } else {
                self.asm.tst_reg_64(X11, X11);
            }
            self.asm.cset_32(X12, Condition::Eq);
            self.asm.strb_uoff(X12, X19, ZF);
            self.asm.cset_32(X12, Condition::Mi);
            self.asm.strb_uoff(X12, X19, SF);
        }
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower SSE4.2 CRC32 through the corresponding-width AArch64 CRC32C
    /// instruction. The x86 instruction consumes source bytes low-first, which
    /// is the same byte order implemented by CRC32CB/CH/CW/CX.
    fn crc32(&mut self, insn: &Insn, completed: usize) {
        self.load_rm(X10, insn, completed);
        match insn.rm_size {
            1 => self.asm.uxtb_32(X10, X10),
            2 => self.asm.uxth_32(X10, X10),
            4 => self.asm.mov_reg_32(X10, X10),
            _ => {}
        }
        self.load_reg(X9, insn.reg);
        self.asm.mov_reg_32(X9, X9);
        self.asm.crc32c(X11, X9, X10, insn.rm_size);
        self.store_reg(insn.reg, insn.size.max(4), X11);
    }

    /// Lower RORX. AArch64 uses the same operand-width count mask as x86.
    fn rorx(&mut self, insn: &Insn, completed: usize) {
        self.load_rm(X9, insn, completed);
        let bits = 8 * insn.size;
        let count = (insn.imm as u8) & (bits - 1);
        if count == 0 {
            if insn.size == 4 {
                self.asm.mov_reg_32(X11, X9);
            } else {
                self.asm.mov_reg_64(X11, X9);
            }
        } else {
            self.asm.ror_imm(X11, X9, count, insn.size == 8);
        }
        self.store_reg(insn.reg, insn.size, X11);
    }

    /// Lower MULX. The r/m operand is the multiplicand and RDX is the
    /// implicit multiplier. Both are read before either destination is
    /// written. The low destination is written first so the high half wins
    /// when the two destination operands alias, matching the shared semantics.
    fn mulx(&mut self, insn: &Insn, completed: usize) {
        let low_destination = insn
            .vex
            .and_then(|vex| vex.source)
            .expect("native MULX has a VEX low destination");
        self.load_rm(X9, insn, completed);
        self.load_reg(
            X10,
            RegOperand {
                index: Register::Rdx as u8,
                high: false,
            },
        );
        if insn.size == 4 {
            self.zero_extend(X9, 4);
            self.zero_extend(X10, 4);
        }
        self.asm.mul_64(X11, X9, X10);
        if insn.size == 4 {
            self.asm.mov_reg_64(X12, X11);
            self.asm.lsr_imm_64(X12, X12, 32);
        } else {
            self.asm.umulh_64(X12, X9, X10);
        }
        self.store_reg(
            RegOperand {
                index: low_destination,
                high: false,
            },
            insn.size,
            X11,
        );
        self.store_reg(insn.reg, insn.size, X12);
    }

    fn sse4a_field(&mut self, insn: &Insn) {
        let Some(RmOperand::Reg(src)) = insn.rm else {
            unreachable!("register-only SSE4a")
        };
        let dst = if insn.encoding == Encoding::RmImmXmm {
            src.index
        } else {
            insn.reg.index
        };
        let insert = insn.op == Op::Insertq;
        self.asm.ldr_uoff_64(X9, X19, xmm_offset(dst));
        if insn.encoding == Encoding::XmmRm {
            self.asm
                .ldr_uoff_64(X10, X19, xmm_offset(src.index) + if insert { 8 } else { 0 });
        } else {
            self.asm.load_imm_64(X10, insn.imm);
        }
        // ARM64 variable shifts use the low six bits. Shifting all ones
        // right by -length modulo 64 also handles length zero (all bits).
        self.asm.lsr_imm_64(X11, X10, 8);
        self.asm.sub_reg_64(X12, XZR, X10);
        self.asm.load_imm_64(X13, u64::MAX);
        self.asm.lsrv(X13, X13, X12, true);
        if insert {
            self.asm.ldr_uoff_64(X14, X19, xmm_offset(src.index));
            self.asm.and_reg_64(X14, X14, X13);
            self.asm.lslv_64(X14, X14, X11);
            self.asm.lslv_64(X13, X13, X11);
            self.asm.mvn_64(X13, X13);
            self.asm.and_reg_64(X9, X9, X13);
            self.asm.orr_reg_64(X9, X9, X14);
        } else {
            self.asm.lsrv(X9, X9, X11, true);
            self.asm.and_reg_64(X9, X9, X13);
        }
        self.store_halves(dst, X9, XZR);
    }

    /// Lower an instruction accepted by [`is_native`].
    fn lower(&mut self, insn: &Insn, completed: usize, live: u8) {
        if completed == 0 {
            self.block_entry_watch(insn);
        }
        if matches!(insn.rm, Some(RmOperand::Mem(_)))
            || matches!(insn.op, Op::Push | Op::Pop | Op::Call | Op::Ret)
        {
            self.watch_pc(insn);
        }
        let flags = live & insn.op.flags_written() != 0;
        // Memory read-modify-writes accepted by `locked_rmw_native` (every
        // LOCK form in that set, plus memory XADD/CMPXCHG) lower atomically
        // here, ahead of the per-op arms their unlocked forms use.
        if locked_rmw_native(insn) {
            self.locked_rmw(insn, completed, live);
            return;
        }
        match insn.op {
            // The title's big clears run CLZERO in tight loops
            // (0x144e8aa70 and friends): one helper call per 64 bytes is
            // the single hottest per-instruction cost in the front-end
            // clear phase, which keeps a command list recording for
            // hundreds of millions of steps while the submitter waits.
            Op::Clzero => self.clzero(insn, completed),
            Op::Vzeroupper | Op::Vzeroall => {
                self.asm.neon3(NEON_EOR, 31, 31, 31);
                if insn.op == Op::Vzeroall {
                    for i in 0..16u8 {
                        self.asm.str_q_uoff(31, X19, xmm_offset(i));
                    }
                }
                for i in 0..16u8 {
                    self.asm.str_q_uoff(31, X19, ymm_high_offset(i));
                }
            }
            Op::Clc => self.asm.strb_uoff(XZR, X19, CF),
            Op::Stc => {
                self.asm.movz_64(X9, 1, 0);
                self.asm.strb_uoff(X9, X19, CF);
            }
            Op::Cmc => {
                self.asm.ldrb_uoff(X9, X19, CF);
                self.asm.movz_64(X10, 1, 0);
                self.asm.eor_reg_64(X9, X9, X10);
                self.asm.strb_uoff(X9, X19, CF);
            }
            Op::Cld => self.asm.strb_uoff(XZR, X19, DF_OFFSET),
            Op::Std => {
                self.asm.movz_64(X9, 1, 0);
                self.asm.strb_uoff(X9, X19, DF_OFFSET);
            }
            Op::Lahf => {
                self.asm.movz_64(X9, 2, 0);
                self.pack_flag(X9, SF, 7);
                self.pack_flag(X9, ZF, 6);
                self.pack_flag(X9, AF, 4);
                self.pack_flag(X9, PF, 2);
                self.pack_flag(X9, CF, 0);
                self.store_reg(
                    RegOperand {
                        index: 0,
                        high: true,
                    },
                    1,
                    X9,
                );
            }
            Op::Sahf => {
                self.load_reg(
                    X9,
                    RegOperand {
                        index: 0,
                        high: true,
                    },
                );
                for (bit, offset) in [(7, SF), (6, ZF), (4, AF), (2, PF), (0, CF)] {
                    self.asm.ubfx_bit_32(X10, X9, bit);
                    self.asm.strb_uoff(X10, X19, offset);
                }
            }
            Op::Pushfq => {
                self.asm.movz_64(X2, 2, 0);
                self.pack_flag(X2, CF, 0);
                self.pack_flag(X2, PF, 2);
                self.pack_flag(X2, AF, 4);
                self.pack_flag(X2, ZF, 6);
                self.pack_flag(X2, SF, 7);
                self.pack_flag(X2, DF_OFFSET, 10);
                self.pack_flag(X2, OF, 11);
                self.push(insn, completed);
            }
            Op::Popfq => {
                self.read_stack(insn, completed);
                for (bit, offset) in [
                    (0, CF),
                    (2, PF),
                    (4, AF),
                    (6, ZF),
                    (7, SF),
                    (11, OF),
                    (10, DF_OFFSET),
                ] {
                    self.asm.ubfx_bit_32(X10, X0, bit);
                    self.asm.strb_uoff(X10, X19, offset);
                }
                self.release_stack(8);
            }
            Op::Leave => {
                self.load_reg(
                    X9,
                    RegOperand {
                        index: Register::Rbp as u8,
                        high: false,
                    },
                );
                // X9 is caller-saved across the helper call; park the frame
                // in X21 (the only guest value kept across helpers) first.
                self.asm.mov_reg_64(X21, X9);
                self.asm.mov_reg_64(X1, X9);
                self.call_helper(load_helper(8));
                self.guard(insn, completed);
                self.asm.add_imm_64(X10, X21, 8);
                self.asm.mov_reg_64(X21, X0);
                self.store_reg(
                    RegOperand {
                        index: Register::Rsp as u8,
                        high: false,
                    },
                    8,
                    X10,
                );
                self.store_reg(
                    RegOperand {
                        index: Register::Rbp as u8,
                        high: false,
                    },
                    8,
                    X21,
                );
            }
            Op::Cwde => {
                self.load_reg(
                    X9,
                    RegOperand {
                        index: 0,
                        high: false,
                    },
                );
                match insn.size {
                    2 => self.asm.sxtb_32(X10, X9),
                    4 => self.asm.sxth_32(X10, X9),
                    _ => self.asm.sxtw_64(X10, X9),
                }
                self.store_reg(
                    RegOperand {
                        index: 0,
                        high: false,
                    },
                    insn.size,
                    X10,
                );
            }
            Op::Cdq => {
                self.load_reg(
                    X9,
                    RegOperand {
                        index: 0,
                        high: false,
                    },
                );
                if insn.size == 8 {
                    self.asm.lsr_imm_64(X10, X9, 63);
                } else {
                    self.asm.ubfx_bit_32(X10, X9, 8 * insn.size - 1);
                }
                self.asm.sub_reg_64(X10, XZR, X10);
                self.store_reg(
                    RegOperand {
                        index: 2,
                        high: false,
                    },
                    insn.size,
                    X10,
                );
            }
            Op::Xchg => {
                if insn.encoding == Encoding::OpReg {
                    let accumulator = RegOperand {
                        index: 0,
                        high: false,
                    };
                    self.load_reg(X9, accumulator);
                    self.load_reg(X10, insn.reg);
                    self.store_reg(accumulator, insn.size, X10);
                    self.store_reg(insn.reg, insn.size, X9);
                } else {
                    self.load_rm(X9, insn, completed);
                    self.load_reg(X10, insn.reg);
                    // The register receives the old memory value only after
                    // the memory store has succeeded: store_rm can fault and
                    // exit the block, and a faulting exchange must leave the
                    // register unchanged. X21 keeps the value across the
                    // store, which uses X9 for its address.
                    self.asm.mov_reg_64(X21, X9);
                    self.store_rm(insn, X10, completed);
                    self.store_reg(insn.reg, insn.size, X21);
                }
            }
            Op::Xadd => {
                // Register destination only: the memory form was lowered by
                // `locked_rmw` above. The source receives the old destination
                // unless both name the same register, in which case the sum
                // the destination store already wrote stands (the interpreter
                // reads both operands before either write).
                self.load_rm(X9, insn, completed);
                if insn.size < 4 {
                    self.zero_extend(X9, insn.size);
                }
                self.load_reg(X10, insn.reg);
                if insn.size < 4 {
                    self.zero_extend(X10, insn.size);
                }
                self.compute(Op::Add, insn.size == 8);
                if flags {
                    self.store_flags_sized(Op::Add, insn.size, live);
                }
                self.store_rm(insn, X11, completed);
                if insn.rm != Some(RmOperand::Reg(insn.reg)) {
                    self.store_reg(insn.reg, insn.size, X9);
                }
            }
            Op::Pause => {
                // PAUSE is a host spin-loop hint: emit ARM64 YIELD (HINT #1)
                // before ending the block, and set the wait-hint word so a
                // scheduled slice gives up its turn at the block boundary.
                self.asm.emit(ARM64_YIELD);
                self.asm.load_imm_64(X9, insn.next_rip());
                self.asm.str_uoff_64(X9, X19, RIP_OFFSET);
                self.asm.load_imm_64(X9, 1);
                self.asm.str_uoff_64(
                    X9,
                    X20,
                    std::mem::offset_of!(BlockContext, wait_hint) as u32,
                );
            }
            Op::Mwaitx => {
                // MWAITX is the monitor wait: a shared slice parks on the
                // monitored word inside the helper (bounded, woken by the
                // word's store), while an exclusive slice keeps the YIELD
                // hint. Either way the helper sets `wait_hint`, so the
                // scheduled slice ends at the block boundary.
                self.asm.emit(ARM64_YIELD);
                self.asm.mov_reg_64(X1, X19);
                self.call_helper(mwaitx_helper as *const () as u64);
                self.asm.load_imm_64(X9, insn.next_rip());
                self.asm.str_uoff_64(X9, X19, RIP_OFFSET);
            }
            Op::Monitorx => {
                // Record the monitored address (RAX, or EAX with a 32-bit
                // address size) and the word read there in the guest
                // thread's non-architectural monitor state.
                self.asm.mov_reg_64(X1, X19);
                self.asm
                    .ldr_uoff_64(X2, X19, reg_offset(Register::Rax as u8));
                if insn.addr32 {
                    self.asm.mov_reg_32(X2, X2);
                }
                self.call_helper(monitorx_helper as *const () as u64);
            }
            Op::Rdpid => {
                let Some(RmOperand::Reg(dst)) = insn.rm else {
                    unreachable!("register-only RDPID")
                };
                self.asm.str_uoff_64(XZR, X19, reg_offset(dst.index));
            }
            Op::Rdpru => {
                self.asm
                    .ldr_uoff_32(X1, X19, reg_offset(Register::Rcx as u8));
                self.call_helper(rdpru_helper as *const () as u64);
                self.asm.lsr_imm_64(X9, X0, 32);
                self.asm.mov_reg_32(X10, X0);
                self.asm
                    .str_uoff_64(X9, X19, reg_offset(Register::Rdx as u8));
                self.asm
                    .str_uoff_64(X10, X19, reg_offset(Register::Rax as u8));
            }
            Op::Extrq | Op::Insertq => self.sse4a_field(insn),
            Op::Nop
            | Op::Prefetchnta
            | Op::Prefetcht0
            | Op::Prefetcht1
            | Op::Prefetcht2 => {}
            // x86 LFENCE/SFENCE differ in which access classes they order.
            // A full inner-shareable ARM64 barrier is deliberately stronger
            // than either and is the same barrier MFENCE needs. Keeping one
            // conservative lowering avoids inventing per-instruction reordering
            // rules before concurrent guest scheduling exists.
            Op::Lfence | Op::Mfence | Op::Sfence => self.asm.dmb_ish(),
            _ if insn.op.is_vector() => self.vector(insn, completed, live),
            Op::Neg => {
                self.load_rm(X10, insn, completed);
                if insn.size < 4 && matches!(insn.rm, Some(RmOperand::Reg(_))) {
                    self.zero_extend(X10, insn.size);
                }
                self.asm.mov_reg_64(X21, X10);
                self.asm.mov_reg_64(X9, XZR);
                self.compute(Op::Sub, insn.size == 8);
                self.store_rm(insn, X11, completed);
                if flags {
                    self.asm.mov_reg_64(X10, X21);
                    self.asm.mov_reg_64(X9, XZR);
                    self.compute(Op::Sub, insn.size == 8);
                    self.store_flags_sized(Op::Sub, insn.size, live);
                }
            }
            Op::Not => {
                self.load_rm(X9, insn, completed);
                self.asm.mvn_64(X11, X9);
                self.store_rm(insn, X11, completed);
            }
            Op::Shl
            | Op::Shr
            | Op::Sar
            | Op::Rol
            | Op::Ror
            | Op::Rcl
            | Op::Rcr
            | Op::Shld
            | Op::Shrd => self.shift_rotate(insn, completed, live),
            Op::Mul | Op::Imul | Op::Imul2 => self.mul(insn, completed, live),
            Op::Cmpxchg => self.cmpxchg(insn, completed, live),
            Op::Mov => match insn.encoding {
                Encoding::RmReg => {
                    self.load_reg(X10, insn.reg);
                    self.store_rm(insn, X10, completed);
                }
                Encoding::RegRm => {
                    self.load_rm(X10, insn, completed);
                    self.store_reg(insn.reg, insn.size, X10);
                }
                Encoding::OpRegImm => {
                    self.asm.load_imm_64(X10, insn.imm);
                    self.store_reg(insn.reg, insn.size, X10);
                }
                _ => {
                    self.asm.load_imm_64(X10, insn.imm);
                    self.store_rm(insn, X10, completed);
                }
            },
            Op::Movbe => {
                match insn.encoding {
                    Encoding::RmReg => self.load_reg(X9, insn.reg),
                    Encoding::RegRm => self.load_rm(X9, insn, completed),
                    _ => unreachable!("MOVBE has only memory register forms"),
                }
                match insn.size {
                    2 => self.asm.rev16_32(X10, X9),
                    4 => self.asm.rev(X10, X9, false),
                    _ => self.asm.rev(X10, X9, true),
                }
                match insn.encoding {
                    Encoding::RmReg => self.store_rm(insn, X10, completed),
                    Encoding::RegRm => self.store_reg(insn.reg, insn.size, X10),
                    _ => unreachable!("MOVBE has only memory register forms"),
                }
            }
            Op::Movzx | Op::Movsx | Op::Movsxd => {
                self.load_rm(X9, insn, completed);
                match (insn.op, insn.rm_size) {
                    (Op::Movzx, 1) => self.asm.uxtb_32(X10, X9),
                    (Op::Movzx, _) => self.asm.uxth_32(X10, X9),
                    (_, 1) => self.asm.sxtb_64(X10, X9),
                    (_, 2) => self.asm.sxth_64(X10, X9),
                    _ => self.asm.sxtw_64(X10, X9),
                }
                self.store_reg(insn.reg, insn.size, X10);
            }
            Op::Lea => {
                if let Some(operand) = insn.memory() {
                    self.effective_address(&operand, false);
                    self.store_reg(insn.reg, insn.size, X1);
                }
            }
            Op::Bswap => {
                self.load_reg(X9, insn.reg);
                self.asm.rev(X10, X9, insn.size == 8);
                self.store_reg(insn.reg, insn.size, X10);
            }
            Op::Setcc => {
                self.load_condition(insn.condition);
                self.store_rm(insn, X12, completed);
            }
            Op::Shlx | Op::Shrx | Op::Sarx => self.bmi_variable_shift(insn, completed),
            Op::Bextr | Op::Bzhi => self.bit_extract(insn, completed),
            Op::Blsi | Op::Blsmsk | Op::Blsr => self.bls(insn, completed),
            Op::Andn => self.andn(insn, completed),
            Op::Crc32 => self.crc32(insn, completed),
            Op::Rorx => self.rorx(insn, completed),
            Op::Mulx => self.mulx(insn, completed),
            Op::Pdep | Op::Pext => self.parallel_bit_transfer(insn, completed),
            Op::Tzcnt | Op::Lzcnt => self.bit_count(insn, completed, live),
            Op::Popcnt => self.popcnt(insn, completed),
            Op::Bsf | Op::Bsr => {
                // BSF and BSR write the index of the lowest or the highest set
                // bit of the source into the destination and set the zero flag
                // when the source is zero (Intel SDM Volume 2B, "BSF" and
                // "BSR"). A zero source leaves the destination undefined, so
                // the destination keeps its value, which is the same rule the
                // interpreter and the reference apply.
                self.load_rm(X9, insn, completed);
                self.zero_extend(X9, insn.size);
                match insn.op {
                    // The lowest set bit is the highest set bit of the
                    // reversed value, so its index is the leading zero count
                    // of the reversed value.
                    Op::Bsf => {
                        self.asm.rbit_64(X10, X9);
                        self.asm.clz_64(X10, X10);
                    }
                    // The highest set bit sits at 63 minus the leading zero
                    // count.
                    _ => {
                        self.asm.clz_64(X10, X9);
                        self.asm.movz_64(X13, 63, 0);
                        self.asm.sub_reg_64(X10, X13, X10);
                    }
                }
                self.load_reg(X11, insn.reg);
                self.asm.tst_reg_64(X9, X9);
                // CSEL takes the first operand when the condition holds, so
                // the index is the value that replaces the destination.
                self.asm.csel_64(X11, X10, X11, Condition::Ne);
                match insn.size {
                    // A 16-bit destination keeps the bits above it, so the
                    // register is merged rather than replaced.
                    2 => self.store_reg(insn.reg, insn.size, X11),
                    // A 32-bit or 64-bit destination is written in full. The
                    // index has no bits above the operand width, so this
                    // matches the interpreter's 32-bit write, and a zero
                    // source keeps the whole register unchanged.
                    _ => self.asm.str_uoff_64(X11, X19, reg_offset(insn.reg.index)),
                }
                if flags {
                    // The zero flag is set when the source is zero. The other
                    // flags are undefined and keep their value.
                    self.asm.cset_32(X12, Condition::Eq);
                    self.asm.strb_uoff(X12, X19, ZF);
                }
            }
            Op::Bt => {
                // BT sets the carry flag from the tested bit and leaves the
                // other flags undefined (Intel SDM Volume 2B, "BT"). The bit
                // index is masked to the operand width; it comes from the
                // register operand in `0F A3`, and from the immediate in
                // `0F BA /4` (register bit base only, see `is_native`).
                self.load_rm(X9, insn, completed);
                self.zero_extend(X9, insn.size);
                match insn.encoding {
                    Encoding::RmImm => {
                        // The index is a decode-time constant, so the mask
                        // and the single-bit selector fold into one move.
                        let bit = insn.imm & u64::from(8 * insn.size - 1);
                        self.asm.load_imm_64(X11, 1u64 << bit);
                    }
                    _ => {
                        self.load_reg(X10, insn.reg);
                        self.asm.load_imm_64(X13, u64::from(8 * insn.size - 1));
                        self.asm.and_reg_64(X10, X10, X13);
                        self.asm.load_imm_64(X11, 1);
                        self.asm.lslv_64(X11, X11, X10);
                    }
                }
                self.asm.tst_reg_64(X9, X11);
                if flags {
                    self.asm.cset_32(X12, Condition::Ne);
                    self.asm.strb_uoff(X12, X19, CF);
                }
            }
            Op::Cmov => {
                self.load_rm(X10, insn, completed);
                self.load_reg(X9, insn.reg);
                self.load_condition(insn.condition);
                self.asm.tst_reg_32(X12, X12);
                self.asm.csel_64(X11, X10, X9, Condition::Ne);
                self.store_reg(insn.reg, insn.size, X11);
            }
            Op::Push => {
                match insn.encoding {
                    Encoding::OpReg => self.load_reg(X2, insn.reg),
                    Encoding::Imm => self.asm.load_imm_64(X2, insn.imm),
                    _ => self.load_rm(X2, insn, completed),
                }
                self.push(insn, completed);
            }
            Op::Pop => {
                self.read_stack(insn, completed);
                // POP RSP keeps the popped value, so it is written last.
                self.asm.mov_reg_64(X21, X0);
                self.release_stack(8);
                self.store_reg(insn.reg, 8, X21);
            }
            Op::Call => {
                // The target is read before the return address is pushed.
                self.load_target(X21, insn, completed);
                self.asm.load_imm_64(X2, insn.next_rip());
                self.push(insn, completed);
                self.asm.str_uoff_64(X21, X19, RIP_OFFSET);
            }
            Op::Jmp => {
                self.load_target(X9, insn, completed);
                self.asm.str_uoff_64(X9, X19, RIP_OFFSET);
                if insn.encoding == Encoding::Rel && self.spin_backedge == Some(insn.imm) {
                    self.asm.load_imm_64(X13, 1);
                    self.asm.str_uoff_64(
                        X13,
                        X20,
                        std::mem::offset_of!(BlockContext, wait_hint) as u32,
                    );
                }
            }
            Op::Jcc => {
                self.load_condition(insn.condition);
                self.asm.load_imm_64(X9, insn.next_rip());
                self.asm.load_imm_64(X10, insn.imm);
                self.asm.tst_reg_32(X12, X12);
                if insn.encoding == Encoding::Rel && self.spin_backedge == Some(insn.imm) {
                    // Taken backedge: end a scheduled slice here, like a
                    // PAUSE. Nothing between the TST and the CSEL sets
                    // flags (MOVZ/STR do not), so the CSEL still reads
                    // the condition the TST produced.
                    let skip = self.asm.current_offset();
                    self.asm.b_cond(Condition::Eq, 0);
                    self.asm.load_imm_64(X13, 1);
                    self.asm.str_uoff_64(
                        X13,
                        X20,
                        std::mem::offset_of!(BlockContext, wait_hint) as u32,
                    );
                    let done = self.asm.current_offset();
                    self.asm
                        .patch_b_cond(skip, Condition::Eq, done as i32 - skip as i32);
                }
                self.asm.csel_64(X9, X10, X9, Condition::Ne);
                self.asm.str_uoff_64(X9, X19, RIP_OFFSET);
            }
            Op::Ret => {
                self.read_stack(insn, completed);
                self.asm.str_uoff_64(X0, X19, RIP_OFFSET);
                self.release_stack(8u64.wrapping_add(insn.imm));
            }
            Op::Hlt => {
                self.asm.load_imm_64(X9, insn.next_rip());
                self.asm.str_uoff_64(X9, X19, RIP_OFFSET);
                self.asm.load_imm_64(X1, 1); // 1 = Halt
                self.call_helper(set_exit_reason_helper as *const () as u64);
            }
            _ => self.alu(insn, completed, live),
        }
    }
}

/// Whether a memory load may use the inline fast path, and its operand width
/// in bytes. The addressing form does not qualify or disqualify the access:
/// the caller has already computed the final effective address in X1 —
/// base, index/scale, RIP-relative displacement, 67H truncation and any
/// FS/GS segment base all folded by `effective_address` — and the guard
/// compares exactly that address, exactly as the helper path receives it.
/// Only VSIB (gather) forms are refused, because their index is a vector
/// register `effective_address` does not resolve, and they never lower
/// natively here. Locked and VEX forms never reach `load_rm` from `lower`
/// (they are not native), but are refused here as well so the fast path has
/// one definition.
fn inline_load_size(insn: &Insn) -> Option<u8> {
    inline_mem_size(insn)
}

/// Whether a memory store may use the inline fast path, and its operand
/// width in bytes: the store twin of [`inline_load_size`], with the same
/// reasoning — the effective address in X1 is already final when `store_rm`
/// reaches the guard, and the writable mark recomputes it from the same
/// operand after the probe with the guest registers unchanged. Locked and
/// VEX forms never reach a native `store_rm` (they are not native), but are
/// refused here as well so the fast path has one definition. The stack push
/// is not an `rm` operand at all; `push` forms its `rsp - 8` address itself
/// and calls the inline store directly.
fn inline_store_size(insn: &Insn) -> Option<u8> {
    inline_mem_size(insn)
}

/// The one eligibility definition behind [`inline_load_size`] and
/// [`inline_store_size`]: a scalar (1/2/4/8-byte) unlocked, non-VEX,
/// non-VSIB memory operand.
fn inline_mem_size(insn: &Insn) -> Option<u8> {
    if insn.lock || insn.vex.is_some() {
        return None;
    }
    if !matches!(insn.rm_size, 1 | 2 | 4 | 8) {
        return None;
    }
    let RmOperand::Mem(operand) = insn.rm? else {
        return None;
    };
    if operand.vsib {
        return None;
    }
    Some(insn.rm_size)
}

/// Locked-RMW operation codes carried to [`locked_rmw_helper`] in the low
/// byte of its control argument (the operand size rides at bit 8). INC and
/// DEC ride as ADD/SUB with a source of 1, and XADD as ADD, matching the
/// desired-value computation in `Emitter::locked_desired`.
const LOCKED_RMW_ADD: u64 = 0;
const LOCKED_RMW_ADC: u64 = 1;
const LOCKED_RMW_SUB: u64 = 2;
const LOCKED_RMW_SBB: u64 = 3;
const LOCKED_RMW_AND: u64 = 4;
const LOCKED_RMW_OR: u64 = 5;
const LOCKED_RMW_XOR: u64 = 6;
const LOCKED_RMW_NEG: u64 = 7;
const LOCKED_RMW_NOT: u64 = 8;
const LOCKED_RMW_XCHG: u64 = 9;
const LOCKED_RMW_BTS: u64 = 10;
const LOCKED_RMW_BTR: u64 = 11;
const LOCKED_RMW_BTC: u64 = 12;
const LOCKED_RMW_CMPXCHG: u64 = 13;

fn locked_rmw_opcode(op: Op) -> Option<u64> {
    Some(match op {
        Op::Add | Op::Inc | Op::Xadd => LOCKED_RMW_ADD,
        Op::Adc => LOCKED_RMW_ADC,
        Op::Sub | Op::Dec => LOCKED_RMW_SUB,
        Op::Sbb => LOCKED_RMW_SBB,
        Op::And => LOCKED_RMW_AND,
        Op::Or => LOCKED_RMW_OR,
        Op::Xor => LOCKED_RMW_XOR,
        Op::Neg => LOCKED_RMW_NEG,
        Op::Not => LOCKED_RMW_NOT,
        Op::Xchg => LOCKED_RMW_XCHG,
        Op::Bts => LOCKED_RMW_BTS,
        Op::Btr => LOCKED_RMW_BTR,
        Op::Btc => LOCKED_RMW_BTC,
        Op::Cmpxchg => LOCKED_RMW_CMPXCHG,
        _ => return None,
    })
}

fn locked_rmw_mask(size: u8) -> u64 {
    if size == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * u32::from(size))) - 1
    }
}

/// The value a locked RMW writes for a given old value, source and extra
/// (carry-in for ADC/SBB, expected accumulator for CMPXCHG), masked to the
/// operand width. This is the interpreter's arithmetic for the same forms
/// (`x86_exec` ALU/XADD/CMPXCHG/BT arms) with the flags left to the emitted
/// post section, which recomputes them from the same old/source pair.
fn locked_rmw_result(opcode: u64, old: u64, src: u64, extra: u64, size: u8) -> u64 {
    let mask = locked_rmw_mask(size);
    // Bit-test-and-set forms index the operand itself: the mask wraps at
    // the operand width, as the interpreter masks the index.
    let bit = 1u64 << ((src & mask) & u64::from(8 * u32::from(size) - 1));
    let value = match opcode {
        LOCKED_RMW_ADC => old.wrapping_add(src).wrapping_add(extra & 1),
        LOCKED_RMW_SUB => old.wrapping_sub(src),
        LOCKED_RMW_SBB => old.wrapping_sub(src).wrapping_sub(extra & 1),
        LOCKED_RMW_AND => old & src,
        LOCKED_RMW_OR => old | src,
        LOCKED_RMW_XOR => old ^ src,
        LOCKED_RMW_NEG => 0u64.wrapping_sub(old),
        LOCKED_RMW_NOT => !old,
        LOCKED_RMW_XCHG => src,
        LOCKED_RMW_BTS => old | bit,
        LOCKED_RMW_BTR => old & !bit,
        LOCKED_RMW_BTC => old ^ bit,
        LOCKED_RMW_CMPXCHG => {
            if old & mask == extra & mask {
                src
            } else {
                old
            }
        }
        _ => old.wrapping_add(src),
    };
    value & mask
}

/// Checked locked-RMW probe for the emitted miss path (see
/// `Emitter::locked_rmw`). Arguments ride X1-X4 as documented there; the
/// old memory value returns in X0. The order mirrors the interpreter and
/// the store probes exactly: helper-call accounting, the
/// already-recorded-exit shortcut, the canonical-address fault, the read
/// (faulting with the load's first bad byte, nothing written), `note_store`
/// before the write, then the write (a faulting write — a read-only span —
/// leaves the memory, and with it the not-yet-committed registers and
/// flags, unchanged). A dense writable span in a live epoch also fills the
/// fast-cache proof with the writable mark, as `fast_store_probe` does, so
/// the next locked form to the span in this epoch takes the CAS path.
extern "C" fn locked_rmw_helper(
    ctx: *mut BlockContext,
    address: u64,
    src: u64,
    extra: u64,
    control: u64,
) -> u64 {
    let opcode = control & 0xff;
    let size = ((control >> 8) & 0xff) as u8;
    debug_assert!(matches!(size, 1 | 2 | 4 | 8));
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return 0;
        }
        if !check_guest_address(ctx, address, size) {
            return 0;
        }
        if (*ctx).shared != 0 {
            // A read-modify-write must be one atomic step: perform read,
            // compute and write under one region or page write lock.
            // Spans requiring multiple locks retry exclusively.
            let size_usize = usize::from(size);
            let shared = SharedMemory::new(&*(*ctx).memory_ptr);
            note_store(ctx, address, u64::from(size));
            let outcome = shared.atomic_rmw(address, size_usize, |bytes| {
                let mut old_buf = [0u8; 8];
                old_buf[..size_usize].copy_from_slice(bytes);
                let old = u64::from_le_bytes(old_buf);
                let value = locked_rmw_result(opcode, old, src, extra, size);
                bytes.copy_from_slice(&value.to_le_bytes()[..size_usize]);
                (old, true)
            });
            return match outcome {
                Ok(old) => {
                    let old_bytes = old.to_le_bytes();
                    watch_access("load", address, &old_bytes[..size_usize]);
                    let value = locked_rmw_result(opcode, old, src, extra, size);
                    watch_access("store", address, &value.to_le_bytes()[..size_usize]);
                    old
                }
                Err(error) if shared_backing_refused(&error) => {
                    (*ctx).pending_exclusive = 1;
                    fault(ctx, ExitReason::GuestYield);
                    0
                }
                Err(error) => {
                    fault(ctx, ExitReason::MemoryFault(error));
                    0
                }
            };
        }
        let mem = &mut *(*ctx).memory_ptr;
        let old = match size {
            1 => mem.guest_read_u8(address).map(u64::from),
            2 => mem.guest_read_u16(address).map(u64::from),
            4 => mem.guest_read_u32(address).map(u64::from),
            _ => mem.guest_read_u64(address),
        };
        let old = match old {
            Ok(value) => value,
            Err(error) => {
                fault(ctx, ExitReason::MemoryFault(error));
                return 0;
            }
        };
        // The read half of the RMW is a completed transfer, reported as
        // the load helpers report it; the store half reports below.
        watch_access("load", address, &old.to_le_bytes()[..usize::from(size)]);
        note_store(ctx, address, u64::from(size));
        if (*ctx).epoch != STOPPED_EPOCH
            && let Some((host_base, guest_base, guest_end)) =
                dense_write_span(mem, address, u64::from(size))
        {
            (*ctx).fast_guest_base = guest_base;
            (*ctx).fast_guest_end = guest_end;
            (*ctx).fast_host_base = (host_base as u64) | FAST_WRITABLE_BIT;
            (*ctx).fast_epoch = (*ctx).epoch;
        }
        let value = locked_rmw_result(opcode, old, src, extra, size);
        let result = match size {
            1 => mem.guest_write_u8(address, value as u8),
            2 => mem.guest_write_u16(address, value as u16),
            4 => mem.guest_write_u32(address, value as u32),
            _ => mem.guest_write_u64(address, value),
        };
        match result {
            Ok(()) => {
                watch_access("store", address, &value.to_le_bytes()[..usize::from(size)]);
                old
            }
            Err(error) => {
                fault(ctx, ExitReason::MemoryFault(error));
                0
            }
        }
    }
}

/// Emit the post-helper fault check for a translated memory access.
///
/// The helper records a fault in the block context instead of unwinding through
/// the native frame. This guard lets translated code observe that flag, restore
/// nothing (no architectural effect may have been committed yet), report the
/// number of fully executed instructions, point guest RIP at the faulting
/// instruction, and jump to the shared epilogue.
fn emit_fault_guard(
    asm: &mut Arm64Assembler,
    guards: &mut Vec<usize>,
    executed_before: usize,
    fault_rip: u64,
) {
    asm.ldr_uoff_64(X5, X20, BLOCK_CTX_FAULTED_OFFSET);
    let skip = asm.current_offset();
    asm.cbz_64(X5, 0);
    asm.load_imm_64(X6, fault_rip);
    asm.str_uoff_64(X6, X19, 16 * 8); // Guest RIP lives at byte offset 128.
    asm.load_imm_64(X0, executed_before as u64);
    guards.push(asm.current_offset());
    asm.b(0);
    let resume = asm.current_offset();
    asm.patch_cbz_64(skip, X5, resume as i32 - skip as i32);
}

#[cfg(test)]
mod inline_load_tests {
    use super::*;

    const RIP: u64 = 0x1000;

    fn decode_one(code: &[u8]) -> Insn {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, code)
            .unwrap();
        match decode(RIP, |address| memory.fetch_instruction_byte(address)) {
            Ok(insn) => insn,
            Err(_) => panic!("test bytes must decode: {code:02x?}"),
        }
    }

    #[test]
    fn inline_load_size_accepts_plain_base_plus_displacement_loads() {
        // mov rcx, [rax+8]
        assert_eq!(
            inline_load_size(&decode_one(&[0x48, 0x8B, 0x48, 0x08])),
            Some(8)
        );
        // mov eax, [rax]
        assert_eq!(inline_load_size(&decode_one(&[0x8B, 0x00])), Some(4));
        // mov ax, [rax]
        assert_eq!(inline_load_size(&decode_one(&[0x66, 0x8B, 0x00])), Some(2));
        // mov al, [rax]
        assert_eq!(inline_load_size(&decode_one(&[0x8A, 0x00])), Some(1));
        // mov eax, fs:[rax] — the segment base is folded into the effective
        // address before the guard, so it stays eligible.
        assert_eq!(inline_load_size(&decode_one(&[0x64, 0x8B, 0x00])), Some(4));
        // mov eax, [rax+rcx*4] — indexed: the scaled index is already in
        // the final effective address in X1, so the form stays eligible.
        assert_eq!(inline_load_size(&decode_one(&[0x8B, 0x04, 0x88])), Some(4));
        // mov eax, [rip+0] — RIP-relative: the absolute address is folded
        // into X1 before the guard, so it stays eligible.
        assert_eq!(
            inline_load_size(&decode_one(&[0x8B, 0x05, 0x00, 0x00, 0x00, 0x00])),
            Some(4)
        );
        // mov eax, [eax] with a 67H address-size override — truncated and
        // zero-extended into X1 before the guard, so it stays eligible.
        assert_eq!(inline_load_size(&decode_one(&[0x67, 0x8B, 0x00])), Some(4));
    }

    #[test]
    fn inline_load_size_rejects_non_scalar_and_register_operands() {
        // mov rax, rcx — a register operand has no memory address.
        assert_eq!(inline_load_size(&decode_one(&[0x48, 0x8B, 0xC1])), None);
        // movaps xmm0, [rax] — a 16-byte vector operand is not a scalar
        // inline load.
        assert_eq!(inline_load_size(&decode_one(&[0x0F, 0x28, 0x00])), None);
        // lock add [rax], eax — locked forms are never inline loads. (A
        // LOCK-prefixed MOV is architecturally invalid and does not decode.)
        assert_eq!(inline_load_size(&decode_one(&[0xF0, 0x01, 0x00])), None);
    }

    #[test]
    fn inline_load_emission_reads_the_cache_and_keeps_a_probe_call() {
        // mov rcx, [rax+8]
        let insn = decode_one(&[0x48, 0x8B, 0x48, 0x08]);
        let mut asm = Arm64Assembler::new();
        let mut guards = Vec::new();
        let emitted = emit_translation_words(
            &mut asm,
            &mut guards,
            std::slice::from_ref(&insn),
            insn.next_rip(),
            1,
            None,
        );
        let words = asm.instructions();
        // The probe call embeds a host address, so the block is not portable.
        assert!(!emitted.portable);
        // LDR X13, [X20, #offset_of(fast_epoch)]: the first cache check.
        let epoch_load = 0xf940_0000
            | (((std::mem::offset_of!(BlockContext, fast_epoch) as u32) / 8) << 10)
            | ((u32::from(X20) & 0x1f) << 5)
            | (u32::from(X13) & 0x1f);
        assert!(words.contains(&epoch_load), "{words:08x?}");
        // Somewhere below, the miss path calls the probe through BLR.
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
    }

    fn fast_epoch_load_word() -> u32 {
        // LDR X13, [X20, #offset_of(fast_epoch)]: the inline-load cache check.
        0xf940_0000
            | (((std::mem::offset_of!(BlockContext, fast_epoch) as u32) / 8) << 10)
            | ((u32::from(X20) & 0x1f) << 5)
            | (u32::from(X13) & 0x1f)
    }

    fn emit_block(code: &[u8]) -> (Vec<u32>, bool) {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, code)
            .unwrap();
        let mut insns = Vec::new();
        decode_block(&memory, RIP, MAX_BLOCK_INSTRUCTIONS, &mut insns).unwrap();
        let next = insns.last().map_or(RIP, Insn::next_rip);
        let mut asm = Arm64Assembler::new();
        let mut guards = Vec::new();
        let emitted = emit_translation_words(
            &mut asm,
            &mut guards,
            &insns,
            next,
            MAX_BLOCK_INSTRUCTIONS,
            None,
        );
        // helper_insns is Some exactly when a shared-semantics call (which
        // embeds the decoded instruction) was emitted.
        (asm.instructions().to_vec(), emitted.helper_insns.is_some())
    }

    #[test]
    fn polling_loads_bypass_the_inline_cache_for_shared_semantics() {
        let epoch_load = fast_epoch_load_word();
        // L: mov eax, [rcx]; cmp eax, 8; jne L — the polled load is forced
        // to the shared semantics: no inline cache check is emitted.
        let (words, shared) = emit_block(&[0x8B, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9]);
        assert!(shared, "{words:08x?}");
        assert!(!words.contains(&epoch_load), "{words:08x?}");
        // L: cmp dword [rcx], 0; jne L — the compare reads the polled word
        // the same way, so it is forced too.
        let (words, shared) = emit_block(&[0x83, 0x39, 0x00, 0x75, 0xFB]);
        assert!(shared, "{words:08x?}");
        assert!(!words.contains(&epoch_load), "{words:08x?}");
    }

    #[test]
    fn polling_forcing_starts_at_the_loop_head() {
        // mov eax, [rax]                       (once, before the head)
        // L: mov eax, [rcx]; cmp eax, 8; jne L (the polling body)
        // Exactly one of the two plain loads keeps the inline path.
        let (words, shared) = emit_block(&[0x8B, 0x00, 0x8B, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9]);
        assert!(shared, "{words:08x?}");
        assert_eq!(
            words
                .iter()
                .filter(|&&word| word == fast_epoch_load_word())
                .count(),
            1,
            "{words:08x?}"
        );
    }

    #[test]
    fn locked_cmpxchg_spin_keeps_no_polling_forcing_or_inline_load() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // L: lock cmpxchg [rcx], edx; jne L — not classified polling (the
        // LOCK prefix disqualifies the body), so nothing is forced shared
        // for freshness; the RMW itself takes the locked path: the
        // fast-cache epoch check and one CASAL W (llvm-mc encoding for
        // `casal w17, w16, [x14]`) on the hit path, the checked probe on
        // the miss path, and no shared-semantics call at all.
        let (words, shared) = emit_block(&[0xF0, 0x0F, 0xB1, 0x11, 0x75, 0xFA]);
        assert!(!shared, "{words:08x?}");
        assert!(words.contains(&fast_epoch_load_word()), "{words:08x?}");
        assert!(words.contains(&0x88f1_fdd0), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
    }

    #[test]
    fn indirect_dispatch_target_bypasses_inline_cache_in_load_rm() {
        // call [rax] — if a memory-indirect dispatch ever reaches `lower`
        // again, its target word must come from the checked load helper,
        // never from the inline dense-span cache: no epoch-cache check is
        // emitted and the helper call (BLR) is present.
        let insn = decode_one(&[0xFF, 0x10]);
        assert!(is_memory_indirect_dispatch(&insn));
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: None,
            };
            emitter.load_rm(X9, &insn, 0);
        }
        let words = asm.instructions();
        assert!(!words.contains(&fast_epoch_load_word()), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
    }

    #[test]
    fn xor_32_emits_a_single_zero_extending_eor() {
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: None,
            };
            emitter.compute(Op::Xor, false);
        }
        // EOR W11, W9, W10: one 32-bit EOR. Its 32-bit write zero-extends
        // into X11, so the separate MOV W11, W11 is gone.
        assert_eq!(asm.instructions(), [0x4a0a_012b].as_slice());
        // The 64-bit form still uses the full-width EOR X11, X9, X10.
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: None,
            };
            emitter.compute(Op::Xor, true);
        }
        assert_eq!(asm.instructions(), [0xca0a_012b].as_slice());
    }

    #[test]
    fn inline_store_size_accepts_plain_base_plus_displacement_stores() {
        // mov [rax+8], rcx
        assert_eq!(
            inline_store_size(&decode_one(&[0x48, 0x89, 0x48, 0x08])),
            Some(8)
        );
        // mov [rax], eax
        assert_eq!(inline_store_size(&decode_one(&[0x89, 0x00])), Some(4));
        // mov [rax], ax
        assert_eq!(inline_store_size(&decode_one(&[0x66, 0x89, 0x00])), Some(2));
        // mov [rax], al
        assert_eq!(inline_store_size(&decode_one(&[0x88, 0x00])), Some(1));
        // mov fs:[rax], eax — the segment base is folded into the effective
        // address before the guard, so it stays eligible.
        assert_eq!(inline_store_size(&decode_one(&[0x64, 0x89, 0x00])), Some(4));
        // mov [rax+rcx*4], eax — indexed: the scaled index is already in
        // the final effective address, and the mark recomputes it from the
        // unchanged guest registers after the probe.
        assert_eq!(inline_store_size(&decode_one(&[0x89, 0x04, 0x88])), Some(4));
        // mov [rip+0], eax — RIP-relative: the absolute address is folded
        // both into X1 and back into the mark recomputation.
        assert_eq!(
            inline_store_size(&decode_one(&[0x89, 0x05, 0x00, 0x00, 0x00, 0x00])),
            Some(4)
        );
        // mov [eax], eax with a 67H address-size override.
        assert_eq!(inline_store_size(&decode_one(&[0x67, 0x89, 0x00])), Some(4));
        // The load twins keep their widths on the same plain forms.
        assert_eq!(
            inline_load_size(&decode_one(&[0x48, 0x8B, 0x48, 0x08])),
            Some(8)
        );
    }

    #[test]
    fn inline_store_size_rejects_non_scalar_and_register_operands() {
        // mov rcx, rax as a store target — a register operand has no
        // memory address at all.
        assert_eq!(inline_store_size(&decode_one(&[0x48, 0x89, 0xC1])), None);
        // movaps [rax], xmm0 — a 16-byte vector operand is not a scalar
        // inline store.
        assert_eq!(inline_store_size(&decode_one(&[0x0F, 0x29, 0x00])), None);
        // lock add [rax], eax — locked forms are never inline stores. (A
        // LOCK-prefixed MOV is architecturally invalid and does not decode.)
        assert_eq!(inline_store_size(&decode_one(&[0xF0, 0x01, 0x00])), None);
    }

    fn code_start_load_word() -> u32 {
        // LDR X12, [X20, #offset_of(code_start)]: the code-hull check.
        0xf940_0000
            | (((BLOCK_CTX_CODE_START_OFFSET) / 8) << 10)
            | ((u32::from(X20) & 0x1f) << 5)
            | (u32::from(X12) & 0x1f)
    }

    #[test]
    fn inline_store_emission_checks_the_cache_and_keeps_a_probe_call() {
        // mov [rax+8], rcx; hlt — the inline store checks the cached span
        // (epoch load present), consults the code hull (code_start load
        // present), and keeps the store probe on the miss path (BLR).
        let (words, shared) = emit_block(&[0x48, 0x89, 0x48, 0x08, 0xF4]);
        assert!(!shared, "{words:08x?}");
        assert!(words.contains(&fast_epoch_load_word()), "{words:08x?}");
        assert!(words.contains(&code_start_load_word()), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
        // The writable-mark re-check after the probe emits its own epoch
        // check, so the block carries more than one.
        assert!(
            words
                .iter()
                .filter(|&&word| word == fast_epoch_load_word())
                .count()
                >= 2,
            "{words:08x?}"
        );
    }

    #[test]
    fn inline_load_masks_the_writable_bit_from_the_host_base() {
        // mov rcx, [rax+8]; hlt — after a store has stamped bit 63 of
        // `fast_host_base`, the inline load must mask it back off before
        // forming its address: the mask constant for X10 and the AND of
        // X13 with it are both emitted.
        let insn = decode_one(&[0x48, 0x8B, 0x48, 0x08]);
        let mut asm = Arm64Assembler::new();
        let mut guards = Vec::new();
        emit_translation_words(
            &mut asm,
            &mut guards,
            std::slice::from_ref(&insn),
            insn.next_rip(),
            1,
            None,
        );
        let words = asm.instructions();
        let mut mask_asm = Arm64Assembler::new();
        mask_asm.load_imm_64(X10, !FAST_WRITABLE_BIT);
        for &word in mask_asm.instructions() {
            assert!(words.contains(&word), "{words:08x?}");
        }
        // AND X13, X13, X10
        let and_word = 0x8a00_0000
            | ((u32::from(X10) & 0x1f) << 16)
            | ((u32::from(X13) & 0x1f) << 5)
            | (u32::from(X13) & 0x1f);
        assert!(words.contains(&and_word), "{words:08x?}");
    }

    #[test]
    fn spinning_store_rm_bypasses_the_inline_cache_for_the_helper() {
        // mov [rax], eax with the block classified as a polling loop at
        // this instruction: the store must take the checked helper (BLR
        // present) with no inline epoch-cache check, mirroring `load_rm`.
        let insn = decode_one(&[0x89, 0x00]);
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: Some(insn.rip),
            };
            emitter.store_rm(&insn, X11, 0);
        }
        let words = asm.instructions();
        assert!(!words.contains(&fast_epoch_load_word()), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
    }

    #[test]
    fn push_and_read_stack_take_the_inline_paths() {
        // push rax; hlt — the stack store at rsp-8 checks the cache.
        let (words, shared) = emit_block(&[0x50, 0xF4]);
        assert!(!shared, "{words:08x?}");
        assert!(words.contains(&fast_epoch_load_word()), "{words:08x?}");
        // pop rax; hlt — the stack-top read checks the cache as a load.
        let (words, shared) = emit_block(&[0x58, 0xF4]);
        assert!(!shared, "{words:08x?}");
        assert!(words.contains(&fast_epoch_load_word()), "{words:08x?}");
    }

    #[test]
    fn spinning_push_and_read_stack_bypass_the_inline_cache() {
        // push rax classified as polling-body: helper sequence only.
        let insn = decode_one(&[0x50]);
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: Some(insn.rip),
            };
            emitter.push(&insn, 0);
        }
        let words = asm.instructions().to_vec();
        assert!(!words.contains(&fast_epoch_load_word()), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
        // pop rax classified as polling-body: checked load helper only.
        let insn = decode_one(&[0x58]);
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: Some(insn.rip),
            };
            emitter.read_stack(&insn, 0);
        }
        let words = asm.instructions();
        assert!(!words.contains(&fast_epoch_load_word()), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
    }

    #[test]
    fn repeated_stores_then_a_load_round_trip_through_the_inline_cache() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // mov rax, 0x2000
        // mov dword [rax], 0x11223344     (first store: probe + mark)
        // mov dword [rax+4], 0x55667788   (inline hit)
        // mov ecx, [rax]                  (inline load, mark masked off)
        // mov [rax+8], ecx                (inline hit)
        // hlt
        let code: [u8; 29] = [
            0x48, 0xB8, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
            0xC7, 0x00, 0x44, 0x33, 0x22, 0x11, //
            0xC7, 0x40, 0x04, 0x88, 0x77, 0x66, 0x55, //
            0x8B, 0x08, //
            0x89, 0x48, 0x08, //
            0xF4,
        ];
        assert_eq!(code.len(), 29);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_profiling(true);
        let mut cpu = CpuState::new(RIP, 0);
        let result = engine.run(&mut cpu, &mut memory, 32);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x1122_3344);
        assert_eq!(memory.read_u32(0x2004).unwrap(), 0x5566_7788);
        assert_eq!(memory.read_u32(0x2008).unwrap(), 0x1122_3344);
        assert_eq!(cpu.get(Register::Rcx), 0x1122_3344);
        // Only the first store needed a helper call; the remaining store,
        // the load and the last store all hit the inline cache.
        assert_eq!(engine.profile().guest_memory_helper_calls, 1);
    }

    #[test]
    fn indexed_store_load_store_round_trip_through_the_inline_cache() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // mov rax, 0x2000
        // mov dword [rax+rcx], 0x11223344   (rcx = 8; first store: probe)
        // mov edx, [rax+rcx]                (inline load hit)
        // mov [rax+rcx+4], edx              (inline store hit)
        // hlt
        let code: [u8; 32] = [
            0x48, 0xB8, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
            0x48, 0xC7, 0xC1, 0x08, 0x00, 0x00, 0x00, //
            0xC7, 0x04, 0x08, 0x44, 0x33, 0x22, 0x11, //
            0x8B, 0x14, 0x08, //
            0x89, 0x54, 0x08, 0x04, //
            0xF4,
        ];
        assert_eq!(code.len(), 32);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_profiling(true);
        let mut cpu = CpuState::new(RIP, 0);
        let result = engine.run(&mut cpu, &mut memory, 32);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(memory.read_u32(0x2008).unwrap(), 0x1122_3344);
        assert_eq!(memory.read_u32(0x200C).unwrap(), 0x1122_3344);
        assert_eq!(cpu.get(Register::Rdx), 0x1122_3344);
        // Only the first (indexed) store probed; the indexed load and the
        // displaced indexed store both hit the cache.
        assert_eq!(engine.profile().guest_memory_helper_calls, 1);
    }

    #[test]
    fn rip_relative_load_store_round_trip_through_the_inline_cache() {
        // mov eax, [rip+0xffa]   ; -> 0x2000 (loads 0x10)
        // add eax, 1
        // mov [rip+0xff1], eax   ; -> 0x2000 (stores 0x11)
        // hlt
        // Two runs: each run's load probes (fresh block context) and its
        // store then takes the store probe over the load-filled cache, so
        // two helper calls per run.
        let code: [u8; 16] = [
            0x8B, 0x05, 0xFA, 0x0F, 0x00, 0x00, //
            0x83, 0xC0, 0x01, //
            0x89, 0x05, 0xF1, 0x0F, 0x00, 0x00, //
            0xF4,
        ];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region_with_data(
                0x2000,
                16,
                MemoryPermissions::READ_WRITE,
                &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_profiling(true);
        for expected in [0x11u32, 0x12] {
            let mut cpu = CpuState::new(RIP, 0);
            let result = engine.run(&mut cpu, &mut memory, 32);
            assert_eq!(result.exit_reason, ExitReason::Halt);
            assert_eq!(cpu.get(Register::Rax), u64::from(expected));
            assert_eq!(memory.read_u32(0x2000).unwrap(), expected);
        }
        assert_eq!(engine.profile().guest_memory_helper_calls, 4);
    }

    #[test]
    fn inline_store_to_a_read_only_region_faults_like_the_helper() {
        // mov rax, 0x2000; mov dword [rax], 1; hlt — the first store takes
        // the probe, which must fault "write" at the data address and
        // leave the bytes unchanged.
        let code: [u8; 17] = [
            0x48, 0xB8, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
            0xC7, 0x00, 0x01, 0x00, 0x00, 0x00, //
            0xF4,
        ];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_ONLY, &[7u8; 16])
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        let mut cpu = CpuState::new(RIP, 0);
        let result = engine.run(&mut cpu, &mut memory, 32);
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: 0x2000,
                required: "write",
            })
        );
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x0707_0707);
    }

    #[test]
    fn push_then_pop_round_trips_through_the_inline_stack_paths() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // mov rax, 0x1122334455667788; push rax; pop rcx; hlt
        // The push probes and marks the stack span; the pop reads it back
        // through the inline load cache.
        let code: [u8; 13] = [
            0x48, 0xB8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, //
            0x50, 0x59, 0xF4, // push rax; pop rcx
        ];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region(0x3000, 0x20, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_profiling(true);
        let mut cpu = CpuState::new(RIP, 0x3010);
        let result = engine.run(&mut cpu, &mut memory, 32);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(cpu.get(Register::Rcx), 0x1122_3344_5566_7788);
        assert_eq!(cpu.get(Register::Rsp), 0x3010);
        assert_eq!(memory.read_u64(0x3008).unwrap(), 0x1122_3344_5566_7788);
        // Only the push probe called a helper; the pop hit the cache.
        assert_eq!(engine.profile().guest_memory_helper_calls, 1);
    }

    #[test]
    fn clwb_takes_the_inline_load_fast_path_without_shared_semantics() {
        // clwb [rax] — the discarded one-byte read goes through the inline
        // dense-span cache (epoch check present) and embeds no helper call,
        // so no shared-semantics instruction is emitted for it.
        // Trailing jmp self terminates the block inside the mapped code
        // page; clwb alone is not a terminator, so decode would run off.
        let (words, shared) = emit_block(&[0x66, 0x0F, 0xAE, 0x30, 0xEB, 0xFE]);
        assert!(!shared, "{words:08x?}");
        assert!(words.contains(&fast_epoch_load_word()), "{words:08x?}");
    }

    /// Run `code` (at `RIP`, trailing HLT) on the DBT and on the independent
    /// interpreter with the same preset data word at 0x2000 and CPU setup,
    /// requiring identical architectural state and data bytes. Returns the
    /// DBT CPU, its memory, and its fallback/helper-call counts so callers
    /// can pin explicit known answers on top of the agreement.
    fn run_both(
        code: &[u8],
        data: u32,
        setup: impl Fn(&mut CpuState),
    ) -> (CpuState, GuestMemory, u64, u64) {
        let build = |memory: &mut GuestMemory| {
            memory
                .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, code)
                .unwrap();
            memory
                .map_region_with_data(
                    0x2000,
                    16,
                    MemoryPermissions::READ_WRITE,
                    &data
                        .to_le_bytes()
                        .iter()
                        .chain(&[0u8; 12])
                        .copied()
                        .collect::<Vec<_>>(),
                )
                .unwrap();
        };
        let mut native_memory = GuestMemory::new();
        build(&mut native_memory);
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_profiling(true);
        let mut native = CpuState::new(RIP, 0);
        setup(&mut native);
        let translated = engine.run(&mut native, &mut native_memory, 64);
        assert_eq!(translated.exit_reason, ExitReason::Halt);
        let fallbacks = engine.metrics.interpreter_fallbacks as u64;
        let guest_calls = engine.profile().guest_memory_helper_calls;

        let mut memory = GuestMemory::new();
        build(&mut memory);
        let mut interpreted = CpuState::new(RIP, 0);
        setup(&mut interpreted);
        let result = crate::cpu::Interpreter::new(interpreted, &mut memory, 64).run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.final_state, native);
        let mut native_bytes = [0u8; 16];
        let mut interp_bytes = [0u8; 16];
        native_memory.read_bytes(0x2000, &mut native_bytes).unwrap();
        memory.read_bytes(0x2000, &mut interp_bytes).unwrap();
        assert_eq!(native_bytes, interp_bytes);
        (native, native_memory, fallbacks, guest_calls)
    }

    #[test]
    fn narrow_alu_forms_are_native_with_exact_flags() {
        // add ax, 1 with ax = 0xFFFF: wraps to zero with carry.
        let (cpu, _, fallbacks, calls) = run_both(&[0x66, 0x83, 0xC0, 0x01, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x1234_FFFF);
        });
        assert_eq!((fallbacks, calls), (0, 0));
        assert_eq!(cpu.get(Register::Rax), 0x1234_0000);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: true,
                pf: true,
                af: true,
                zf: true,
                sf: false,
                of: false,
            }
        );

        // sub ax, bx: 0x8000 - 1 = 0x7FFF overflows signed, no borrow.
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0x29, 0xD8, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0xABCD_8000);
            cpu.set(Register::Rbx, 1);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0xABCD_7FFF);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: false,
                pf: true,
                af: true,
                zf: false,
                sf: false,
                of: true,
            }
        );

        // cmp al, 1 with al = 0x80: 0x7F remains, overflow, no borrow.
        let (cpu, _, fallbacks, _) = run_both(&[0x3C, 0x01, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x7777_0080);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x7777_0080);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: false,
                pf: false,
                af: true,
                zf: false,
                sf: false,
                of: true,
            }
        );

        // and al, 7 clears CF/OF and leaves AF untouched (all flags preset).
        let all_true = |cpu: &mut CpuState| {
            cpu.set(Register::Rax, 0xFF);
            cpu.flags = RFlags {
                cf: true,
                pf: true,
                af: true,
                zf: true,
                sf: true,
                of: true,
            };
        };
        let (cpu, _, fallbacks, _) = run_both(&[0x24, 0x07, 0xF4], 0, all_true);
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x07);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: false,
                pf: false,
                af: true,
                zf: false,
                sf: false,
                of: false,
            }
        );

        // xor word [rax], 1 (memory destination, narrow recompute path).
        let (cpu, memory, fallbacks, _) =
            run_both(&[0x66, 0x83, 0x30, 0x01, 0xF4], 0x0000_FFFF, |cpu| {
                cpu.set(Register::Rax, 0x2000);
                cpu.flags.cf = true;
                cpu.flags.of = true;
            });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u16(0x2000).unwrap(), 0xFFFE);
        assert!(!cpu.flags.cf && !cpu.flags.of && cpu.flags.sf);

        // inc ah preserves CF; the high byte wraps FF -> 00.
        let (cpu, _, fallbacks, _) = run_both(&[0xFE, 0xC4, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x1234_FF34);
            cpu.flags.cf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x1234_0034);
        assert!(cpu.flags.cf && cpu.flags.zf && cpu.flags.af && !cpu.flags.of);

        // dec al from zero preserves a clear CF and sets SF.
        let (cpu, _, fallbacks, _) = run_both(&[0xFE, 0xC8, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x100);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x1FF);
        assert!(!cpu.flags.cf && cpu.flags.sf && !cpu.flags.zf && !cpu.flags.of);

        // neg ax at INT16_MIN: result is itself, OF and CF set, AF clear.
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0xF7, 0xD8, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x99AA_8000);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x99AA_8000);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: true,
                pf: true,
                af: false,
                zf: false,
                sf: true,
                of: true,
            }
        );

        // not ax writes no flags (preset all-true flags survive).
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0xF7, 0xD0, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x0F0F);
            cpu.flags = RFlags {
                cf: true,
                pf: true,
                af: true,
                zf: true,
                sf: true,
                of: true,
            };
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0xF0F0);
        assert!(cpu.flags.cf && cpu.flags.zf && cpu.flags.sf && cpu.flags.of);

        // adc ax, 0 with carry in at 0xFFFF wraps through the carry.
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0x83, 0xD0, 0x00, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x5555_FFFF);
            cpu.flags.cf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x5555_0000);
        assert!(cpu.flags.cf && cpu.flags.zf && cpu.flags.af && !cpu.flags.of);

        // sbb byte [rax], 2 with borrow in: 5 - 2 - 1 = 2, no borrow out.
        let (cpu, memory, fallbacks, _) = run_both(&[0x80, 0x18, 0x02, 0xF4], 0x05, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.flags.cf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u8(0x2000).unwrap(), 2);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: false,
                pf: false,
                af: false,
                zf: false,
                sf: false,
                of: false,
            }
        );

        // adc dword [rax], ecx: memory destination with carry in wraps.
        let (cpu, memory, fallbacks, _) = run_both(&[0x11, 0x08, 0xF4], 0xFFFF_FFFF, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.set(Register::Rcx, 0);
            cpu.flags.cf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0);
        assert!(cpu.flags.cf && cpu.flags.zf);
        assert_eq!(cpu.get(Register::Rax), 0x2000);

        // cmove ax, cx taken and not taken.
        let taken = |cpu: &mut CpuState| {
            cpu.set(Register::Rax, 0x1111);
            cpu.set(Register::Rcx, 0x2222);
            cpu.flags.zf = true;
        };
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0x0F, 0x44, 0xC1, 0xF4], 0, taken);
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x2222);
        let not_taken = |cpu: &mut CpuState| {
            cpu.set(Register::Rax, 0x1111);
            cpu.set(Register::Rcx, 0x2222);
        };
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0x0F, 0x44, 0xC1, 0xF4], 0, not_taken);
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x1111);

        // xadd ax, cx (register destination) and xadd ax, ax (aliasing).
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0x0F, 0xC1, 0xC8, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0xFFFF);
            cpu.set(Register::Rcx, 1);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(cpu.get(Register::Rcx), 0xFFFF);
        assert!(cpu.flags.cf && cpu.flags.zf);
        let (cpu, _, fallbacks, _) = run_both(&[0x66, 0x0F, 0xC1, 0xC0, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x8001);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.get(Register::Rax), 0x0002);
        assert!(cpu.flags.cf && cpu.flags.of && !cpu.flags.zf);
    }

    #[test]
    fn locked_rmw_forms_are_native_with_exact_results() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // lock xadd dword [rax], ecx on the probe path (first touch):
        // memory wraps, ecx receives the old value, flags are the add's.
        let (cpu, memory, fallbacks, calls) =
            run_both(&[0xF0, 0x0F, 0xC1, 0x08, 0xF4], 0xFFFF_FFFF, |cpu| {
                cpu.set(Register::Rax, 0x2000);
                cpu.set(Register::Rcx, 5);
            });
        assert_eq!(fallbacks, 0);
        assert_eq!(calls, 1, "one checked probe for the first locked touch");
        assert_eq!(memory.read_u32(0x2000).unwrap(), 4);
        assert_eq!(cpu.get(Register::Rcx), 0xFFFF_FFFF);
        assert!(cpu.flags.cf && cpu.flags.af && !cpu.flags.zf && !cpu.flags.of);

        // Primed by a plain store, the same lock xadd takes the CAS path:
        // zero helper calls for the locked form itself.
        let (cpu, memory, fallbacks, calls) = run_both(
            &[
                0xC7, 0x00, 0x41, 0x00, 0x00, 0x00, // mov dword [rax], 0x41
                0xF0, 0x0F, 0xC1, 0x08, // lock xadd [rax], ecx
                0xF4,
            ],
            0,
            |cpu| {
                cpu.set(Register::Rax, 0x2000);
                cpu.set(Register::Rcx, 1);
            },
        );
        assert_eq!(fallbacks, 0);
        assert_eq!(calls, 1, "only the priming store probes; the CAS hits");
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x42);
        assert_eq!(cpu.get(Register::Rcx), 0x41);
        assert!(!cpu.flags.cf && !cpu.flags.zf && !cpu.flags.sf && !cpu.flags.of);

        // lock add [rax], ecx: signed overflow into the sign bit.
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0x01, 0x08, 0xF4], 0x7FFF_FFFF, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.set(Register::Rcx, 1);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x8000_0000);
        assert!(cpu.flags.of && cpu.flags.sf && !cpu.flags.cf && cpu.flags.af);

        // lock sub dword [rax], 3 after priming to 5 (CAS hit path).
        let (cpu, memory, fallbacks, calls) = run_both(
            &[
                0xC7, 0x00, 0x05, 0x00, 0x00, 0x00, // mov dword [rax], 5
                0xF0, 0x83, 0x28, 0x03, // lock sub dword [rax], 3
                0xF4,
            ],
            0,
            |cpu| cpu.set(Register::Rax, 0x2000),
        );
        assert_eq!((fallbacks, calls), (0, 1));
        assert_eq!(memory.read_u32(0x2000).unwrap(), 2);
        assert!(!cpu.flags.cf && !cpu.flags.zf && !cpu.flags.of);

        // lock inc dword [rax] at 0xFFFFFFFF preserves the preset CF.
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0xFF, 0x00, 0xF4], 0xFFFF_FFFF, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.flags.cf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0);
        assert!(cpu.flags.cf && cpu.flags.zf && cpu.flags.af && !cpu.flags.of);

        // lock dec byte [rax] from zero sets SF and preserves a clear CF.
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0xFE, 0x08, 0xF4], 0, |cpu| {
            cpu.set(Register::Rax, 0x2000);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u8(0x2000).unwrap(), 0xFF);
        assert!(!cpu.flags.cf && cpu.flags.sf && !cpu.flags.of);

        // lock and dword [rax], 7 clears CF/OF (preset set), result 7.
        let (cpu, memory, fallbacks, _) =
            run_both(&[0xF0, 0x83, 0x20, 0x07, 0xF4], 0xFFFF_FFFF, |cpu| {
                cpu.set(Register::Rax, 0x2000);
                cpu.flags.cf = true;
                cpu.flags.of = true;
            });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 7);
        assert!(!cpu.flags.cf && !cpu.flags.of && !cpu.flags.pf);

        // lock xor dword [rax], ecx on the probe path.
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0x31, 0x08, 0xF4], 0xFFFF_00FF, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.set(Register::Rcx, 0xFF00_FF00);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x00FF_FFFF);
        assert!(!cpu.flags.sf && !cpu.flags.cf);

        // lock adc dword [rax], 0 with carry in wraps at 2^32.
        let (cpu, memory, fallbacks, _) =
            run_both(&[0xF0, 0x83, 0x10, 0x00, 0xF4], 0xFFFF_FFFF, |cpu| {
                cpu.set(Register::Rax, 0x2000);
                cpu.flags.cf = true;
            });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0);
        assert!(cpu.flags.cf && cpu.flags.zf);

        // lock sbb dword [rax], ecx with borrow in: 5 - 2 - 1 = 2.
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0x19, 0x08, 0xF4], 5, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.set(Register::Rcx, 2);
            cpu.flags.cf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 2);
        assert!(!cpu.flags.cf && !cpu.flags.zf);

        // lock neg dword [rax] from 1, and lock not dword [rax] flags-free.
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0xF7, 0x18, 0xF4], 1, |cpu| {
            cpu.set(Register::Rax, 0x2000);
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0xFFFF_FFFF);
        assert!(cpu.flags.cf && cpu.flags.sf && !cpu.flags.of);
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0xF7, 0x10, 0xF4], 0x0F0F_0F0F, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.flags.cf = true;
            cpu.flags.zf = true;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0xF0F0_F0F0);
        assert!(cpu.flags.cf && cpu.flags.zf);

        // lock xchg dword [rax], ecx writes no flags (preset survives).
        let (cpu, memory, fallbacks, _) = run_both(&[0xF0, 0x87, 0x08, 0xF4], 7, |cpu| {
            cpu.set(Register::Rax, 0x2000);
            cpu.set(Register::Rcx, 9);
            cpu.flags = RFlags {
                cf: true,
                pf: true,
                af: true,
                zf: true,
                sf: true,
                of: true,
            };
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 9);
        assert_eq!(cpu.get(Register::Rcx), 7);
        assert!(cpu.flags.cf && cpu.flags.zf && cpu.flags.of);

        // lock bts/btc word [rax], 3: CF reports each old bit, both hit
        // the CAS path after the priming word store (one probe total).
        let (cpu, memory, fallbacks, calls) = run_both(
            &[
                0x66, 0xC7, 0x00, 0x00, 0x00, // mov word [rax], 0
                0xF0, 0x66, 0x0F, 0xBA, 0x28, 0x03, // lock bts word [rax], 3
                0xF0, 0x66, 0x0F, 0xBA, 0x38, 0x03, // lock btc word [rax], 3
                0xF4,
            ],
            0,
            |cpu| cpu.set(Register::Rax, 0x2000),
        );
        assert_eq!((fallbacks, calls), (0, 1));
        assert_eq!(memory.read_u16(0x2000).unwrap(), 0);
        assert!(cpu.flags.cf, "the second form's old bit was set");
    }

    #[test]
    fn locked_cmpxchg_memory_match_and_mismatch_are_exact() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // Match on the CAS path (primed): source lands, accumulator and
        // its upper bits are untouched, ZF set by the comparison. RBX is
        // the address base so RAX can be the pure accumulator.
        let (cpu, memory, fallbacks, calls) = run_both(
            &[
                0xC7, 0x03, 0x44, 0x33, 0x22, 0x11, // mov dword [rbx], 0x11223344
                0xF0, 0x0F, 0xB1, 0x0B, // lock cmpxchg [rbx], ecx
                0xF4,
            ],
            0,
            |cpu| {
                cpu.set(Register::Rbx, 0x2000);
                cpu.set(Register::Rax, 0x2000_0000_1122_3344);
                cpu.set(Register::Rcx, 0x5566_7788);
            },
        );
        assert_eq!((fallbacks, calls), (0, 1));
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x5566_7788);
        assert_eq!(cpu.get(Register::Rax), 0x2000_0000_1122_3344);
        assert!(cpu.flags.zf && !cpu.flags.cf && !cpu.flags.sf && !cpu.flags.of);

        // Mismatch (probe path): memory unchanged, accumulator receives
        // the old memory dword, flags are accumulator - old (borrow).
        let (cpu, memory, fallbacks, calls) =
            run_both(&[0xF0, 0x0F, 0xB1, 0x0B, 0xF4], 0xAABB_CCDD, |cpu| {
                cpu.set(Register::Rbx, 0x2000);
                cpu.set(Register::Rax, 0x1122_3344);
                cpu.set(Register::Rcx, 0x99);
            });
        assert_eq!(fallbacks, 0);
        assert_eq!(calls, 1);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0xAABB_CCDD);
        assert_eq!(cpu.get(Register::Rax), 0xAABB_CCDD);
        assert!(cpu.flags.cf && !cpu.flags.zf && !cpu.flags.sf && !cpu.flags.of);
    }

    #[test]
    fn unaligned_locked_rmw_takes_the_checked_probe_every_time() {
        // Two lock adds at 0x2001: the first fills the cache proof, the
        // second passes the span checks but fails natural alignment, so
        // both take the probe (two helper calls, zero fallbacks).
        let (cpu, memory, fallbacks, calls) = run_both(
            &[0xF0, 0x01, 0x08, 0xF0, 0x01, 0x08, 0xF4],
            0x0403_0201,
            |cpu| {
                cpu.set(Register::Rax, 0x2001);
                cpu.set(Register::Rcx, 1);
            },
        );
        assert_eq!(fallbacks, 0);
        assert_eq!(calls, 2);
        assert_eq!(cpu.get(Register::Rcx), 1);
        let mut bytes = [0u8; 4];
        memory.read_bytes(0x2001, &mut bytes).unwrap();
        // Dword at 0x2001 was 0x00040302; two increments make it 0x00040304.
        assert_eq!(bytes, [0x04, 0x03, 0x04, 0x00]);
    }

    #[test]
    fn vex_scalar_moves_lower_natively() {
        for (prefix, mask, offset) in [
            (0xfa, u128::from(u32::MAX), 12),
            (0xfb, u128::from(u64::MAX), 8),
        ] {
            // xmm3 = merge(xmm9, xmm3) or merge(xmm9, xmm10), opposite ModRM directions.
            let merge = 0xaaaa_bbbb_cccc_dddd_eeee_ffff_1111_2222;
            let scalar = 0x8000_0000_7f80_0001;
            for code in [
                [0xc5, prefix & 0xb3, 0x10, 0xdb, 0xf4],
                [0xc5, prefix & 0x33, 0x11, 0xd3, 0xf4],
            ] {
                let (cpu, _, fallbacks, _) = run_both(&code, 0, |cpu| {
                    cpu.xmm[3] = if code[2] == 0x10 { scalar } else { 0 };
                    cpu.xmm[9] = merge;
                    cpu.xmm[10] = scalar;
                    cpu.ymm_high[3] = u128::MAX;
                });
                assert_eq!(fallbacks, 0);
                assert_eq!(cpu.xmm[3], (merge & !mask) | (scalar & mask));
                assert_eq!(cpu.ymm_high[3], 0);
            }
            // Store xmm1 then load xmm2 at the end of the mapped span.
            let code = [0xc5, prefix, 0x11, 0x0b, 0xc5, prefix, 0x10, 0x13, 0xf4];
            let (cpu, _, fallbacks, _) = run_both(&code, 0, |cpu| {
                cpu.set(Register::Rbx, 0x2000 + offset);
                cpu.xmm[1] = scalar;
                cpu.ymm_high[1] = merge;
                cpu.xmm[2] = u128::MAX;
                cpu.ymm_high[2] = u128::MAX;
            });
            assert_eq!(fallbacks, 0);
            assert_eq!(cpu.xmm[2], scalar & mask);
            assert_eq!(cpu.ymm_high[2], 0);
            assert_eq!(cpu.ymm_high[1], merge);
        }
    }

    /// The VEX scalar broadcasts the shader code repeats: VBROADCASTSS and
    /// VBROADCASTSD read one dword/quadword and replicate it into every lane
    /// of each 128-bit half. Both run natively, so the shared semantics is
    /// never reached, and the final vector state must match the interpreter.
    #[test]
    fn vex_scalar_broadcasts_lower_natively() {
        // vbroadcastss xmm1, xmm2
        let (cpu, _, fallbacks, _) = run_both(&[0xC4, 0xE2, 0x79, 0x18, 0xCA, 0xF4], 0, |cpu| {
            cpu.xmm[2] = 0x1111_2222_3333_4444_5555_6666_7777_8899;
        });
        assert_eq!(fallbacks, 0);
        assert_eq!(cpu.xmm[1], 0x7777_8899_7777_8899_7777_8899_7777_8899);
        assert_eq!(cpu.ymm_high[1], 0);

        // vbroadcastss ymm1, dword ptr [rbx]
        let (cpu, _, fallbacks, _) =
            run_both(&[0xC4, 0xE2, 0x7D, 0x18, 0x0B, 0xF4], 0xA1B2_C3D4, |cpu| {
                cpu.set(Register::Rbx, 0x2000);
            });
        assert_eq!(fallbacks, 0);
        let splat = 0xA1B2_C3D4_A1B2_C3D4_A1B2_C3D4_A1B2_C3D4;
        assert_eq!(cpu.xmm[1], splat);
        assert_eq!(cpu.ymm_high[1], splat);

        // vbroadcastsd ymm1, xmm2
        let (cpu, _, fallbacks, _) = run_both(&[0xC4, 0xE2, 0x7D, 0x19, 0xCA, 0xF4], 0, |cpu| {
            cpu.xmm[2] = 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210;
        });
        assert_eq!(fallbacks, 0);
        let splat = 0xFEDC_BA98_7654_3210_FEDC_BA98_7654_3210;
        assert_eq!(cpu.xmm[1], splat);
        assert_eq!(cpu.ymm_high[1], splat);
    }

    #[test]
    fn locked_rmw_to_a_read_only_span_faults_without_commits() {
        // lock add dword [rax], ecx against a read-only span: the write
        // faults by name, memory is unchanged, and neither the source
        // register nor the preset flags move.
        let code = [0xF0, 0x01, 0x08, 0xF4];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(RIP, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_ONLY, &[7u8; 16])
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        let mut cpu = CpuState::new(RIP, 0);
        cpu.set(Register::Rax, 0x2000);
        cpu.set(Register::Rcx, 1);
        cpu.flags = RFlags {
            cf: true,
            pf: false,
            af: true,
            zf: false,
            sf: true,
            of: false,
        };
        let result = engine.run(&mut cpu, &mut memory, 16);
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: 0x2000,
                required: "write",
            })
        );
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x0707_0707);
        assert_eq!(cpu.get(Register::Rcx), 1);
        assert_eq!(
            cpu.flags,
            RFlags {
                cf: true,
                pf: false,
                af: true,
                zf: false,
                sf: true,
                of: false,
            }
        );
        assert_eq!(cpu.rip, RIP);
    }

    #[test]
    fn locked_hit_emission_contains_the_casal_word_and_no_shared_call() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        // mov dword [rax], 0x41; lock xadd [rax], ecx; hlt — the hit path
        // carries the CASAL W word and the block needs no shared-semantics
        // instruction (the miss probe is the only helper call).
        let (words, shared) = emit_block(&[
            0xC7, 0x00, 0x41, 0x00, 0x00, 0x00, 0xF0, 0x0F, 0xC1, 0x08, 0xF4,
        ]);
        assert!(!shared, "{words:08x?}");
        assert!(words.contains(&0x88f1_fdd0), "{words:08x?}");
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
        let _concurrent = crate::scheduler::ConcurrentOverride::set(true);
        let (concurrent, _) = emit_block(&[
            0xC7, 0x00, 0x41, 0x00, 0x00, 0x00, 0xF0, 0x0F, 0xC1, 0x08, 0xF4,
        ]);
        assert!(!concurrent.contains(&0x88f1_fdd0), "{concurrent:08x?}");
    }

    #[test]
    fn concurrent_mode_takes_the_locked_helper_instead_of_the_inline_casal() {
        // Same block as above, but while two guest threads may execute the
        // inline CASAL (a host pointer with no region lock) is not emitted;
        // the checked locked-RMW helper is called instead.
        let _concurrent = crate::scheduler::ConcurrentOverride::set(true);
        let (words, shared) = emit_block(&[
            0xC7, 0x00, 0x41, 0x00, 0x00, 0x00, 0xF0, 0x0F, 0xC1, 0x08, 0xF4,
        ]);
        assert!(!shared, "{words:08x?}");
        assert!(
            !words.contains(&0x88f1_fdd0),
            "concurrent mode must not emit the inline CASAL: {words:08x?}"
        );
        assert!(words.iter().any(|word| word & 0xffff_fc1f == 0xd63f_0000));
    }

    #[test]
    fn mul_32_signed_overflow_masks_with_a_zero_extending_sub() {
        // imul eax, ecx with CF/OF live forces the signed overflow arm. The
        // sign fill is 0 or 0xffff_ffff; SUB W14, WZR, W14 writes exactly
        // that and zero-extends into X14, so the 64-bit SUB plus the
        // 0xffff_ffff mask it needed are gone.
        let insn = decode_one(&[0x0F, 0xAF, 0xC1]);
        let mut asm = Arm64Assembler::new();
        {
            let mut emitter = Emitter {
                asm: &mut asm,
                fault_guards: Vec::new(),
                portable: true,
                spin_backedge: None,
            };
            emitter.mul(&insn, 0, CF_BIT | OF_BIT);
        }
        let words = asm.instructions();
        let arm = [0x531f_7d6e, 0x4b0e_03ee]; // UBFX W14,W11,#31,#1 ; SUB W14,WZR,W14
        assert!(
            words
                .windows(arm.len())
                .any(|pair| pair[0] == arm[0] && pair[1] == arm[1]),
            "{words:08x?}"
        );
        assert!(!words.contains(&0xcb0e_03ee), "{words:08x?}"); // SUB X14, XZR, X14
        assert!(!words.contains(&0xb240_7fef), "{words:08x?}"); // ORR X15, XZR, #0xffff_ffff
        assert!(!words.contains(&0x8a0f_01ce), "{words:08x?}"); // AND X14, X14, X15
        assert_eq!(words.len(), 28, "{words:08x?}");
    }

    #[test]
    fn mul_32_signed_overflow_flags_match_the_interpreter() {
        // imul eax, ecx; jo +1; nop; hlt -- the branch keeps OF live, so the
        // overflow arm above is emitted and its flags are observable.
        let code = [0x0F, 0xAF, 0xC1, 0x70, 0x01, 0x90, 0xF4];
        for (eax, ecx, overflow) in [
            (0x4000_0000u32, 2u32, true),
            (0x0000_0002, 3, false),
            (0xFFFF_FFFF, 0xFFFF_FFFF, false),
            (0x8000_0000, 0xFFFF_FFFF, true),
            (0x1000_0000, 0x10, true),
            (0x7FFF_FFFF, 1, false),
        ] {
            let (cpu, _, fallbacks, _) = run_both(&code, 0, |cpu| {
                cpu.set(Register::Rax, u64::from(eax));
                cpu.set(Register::Rcx, u64::from(ecx));
            });
            assert_eq!(fallbacks, 0, "eax={eax:#x} ecx={ecx:#x}");
            assert_eq!(cpu.flags.of, overflow, "eax={eax:#x} ecx={ecx:#x}");
        }
    }
}
