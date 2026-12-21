#[cfg(test)]
mod tests {
    //! Expected values are worked by hand from the unwind rules on the public
    //! x64 exception-handling page, not taken from a run.
    use super::*;
    use crate::memory::MemoryPermissions;

    const BASE: u64 = 0x1_4000_0000;
    const IMAGE: u32 = 0x4000;
    const STACK: u64 = 0x10_0000;
    const BEGIN: u64 = 0x1000;
    const INFO: u64 = 0x2000;

    /// Headers naming an exception directory at `rva`, `size`.
    fn headers(rva: u32, size: u32) -> Vec<u8> {
        let mut bytes = vec![0; 0x40 + 24 + 240];
        bytes[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes[0x40 + 4 + 16..0x40 + 4 + 18].copy_from_slice(&240u16.to_le_bytes());
        let optional = 0x40 + 24;
        bytes[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        bytes[optional + 136..optional + 140].copy_from_slice(&rva.to_le_bytes());
        bytes[optional + 140..optional + 144].copy_from_slice(&size.to_le_bytes());
        bytes
    }

    /// An image with one function at BEGIN..BEGIN+0x100 whose prolog is
    /// `push rbp; push rbx; sub rsp, 0x28` (ends at offsets 1, 2 and 6), and
    /// an epilog `add rsp, 0x28; pop rbx; pop rbp; ret` at BEGIN+0x80.
    fn image(version_flags: u8, extra_code: Option<u16>) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let entry = [BEGIN as u32, BEGIN as u32 + 0x100, INFO as u32];
        for (index, value) in entry.iter().enumerate() {
            memory
                .write_u32(BASE + 0x3000 + 4 * index as u64, *value)
                .unwrap();
        }
        let mut codes: Vec<u16> = vec![0x4206, 0x3002, 0x5001];
        if let Some(code) = extra_code {
            codes.insert(0, code);
        }
        let header = [version_flags, 6, codes.len() as u8, 0];
        memory.write_bytes(BASE + INFO, &header).unwrap();
        for (index, code) in codes.iter().enumerate() {
            memory
                .write_u16(BASE + INFO + 4 + 2 * index as u64, *code)
                .unwrap();
        }
        memory
            .write_bytes(
                BASE + BEGIN + 0x80,
                &[0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5D, 0xC3],
            )
            .unwrap();
        register_exception_directory(&headers(0x3000, 12), BASE, IMAGE, &mut memory).unwrap();
        memory
    }

    /// The stack a body address sees: the 0x28 allocation at `rsp`, then the
    /// saved RBX, the saved RBP and the return address.
    fn stack(memory: &mut GuestMemory, rsp: u64) {
        memory.write_u64(rsp + 0x28, 0xB0B0).unwrap();
        memory.write_u64(rsp + 0x30, 0xBEBE).unwrap();
        memory.write_u64(rsp + 0x38, 0xCA11E7).unwrap();
    }

    // PHOENIX 211: a real metadata-based unwind from a nonleaf callee to
    // its leaf caller, through the same four-argument context handler.
    #[test]
    fn phoenix211_targeted_rtl_unwind_restores_caller() {
        let mut memory = image(1, None);
        let body_rsp = STACK + 0xF00;
        let service_rsp = body_rsp - 8;
        let caller_pc = BASE + 0x1200;
        let target_ip = caller_pc + 0x10;
        let target_rsp = body_rsp + 0x40;
        stack(&mut memory, body_rsp);
        memory.write_u64(service_rsp, BASE + BEGIN + 0x40).unwrap();
        memory.write_u64(body_rsp + 0x38, caller_pc).unwrap();
        memory.write_u64(target_rsp, ENTRY_RETURN).unwrap();
        memory.write_bytes(target_ip, &[0x90]).unwrap();
        let mut cpu = CpuState::new(0, service_rsp);
        cpu.set(Register::Rcx, target_rsp);
        cpu.set(Register::Rdx, target_ip);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x1234);
        cpu.set(Register::Rbx, 0x1111);
        cpu.set(Register::Rbp, 0x2222);
        let args = Win64Args::new(&cpu);
        unwind_ex(&args, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.rip, target_ip);
        assert_eq!(cpu.get(Register::Rsp), target_rsp);
        assert_eq!(cpu.get(Register::Rax), 0x1234);
        assert_eq!(cpu.get(Register::Rbx), 0xB0B0);
        assert_eq!(cpu.get(Register::Rbp), 0xBEBE);
    }

    #[test]
    fn phoenix211_rejects_unmodelled_exit_unwind() {
        let mut memory = image(1, None);
        let mut cpu = CpuState::new(0, STACK + 0xF00);
        cpu.set(Register::Rcx, 0);
        let args = Win64Args::new(&cpu);
        assert_eq!(unwind_ex(&args, &mut cpu, &mut memory), Err(ExitReason::InvalidUnwind));
    }

    #[test]
    fn phoenix211_aliases_share_context_service() {
        let mut registry = ImportRegistry::new();
        register(&mut registry);
        let id = registry.service_index(KERNEL32, "RtlUnwind").unwrap();
        for module in ["ntdll.dll", "api-ms-win-core-rtlsupport-l1-1-0.dll"] {
            assert_eq!(registry.service_index(module, "RtlUnwind"), Some(id));
        }
    }

    fn unwind_at(memory: &GuestMemory, pc: u64, rsp: u64) -> Result<(CpuState, Frame), ExitReason> {
        let mut ctx = CpuState::new(pc, rsp);
        let (base, entry) = lookup(memory, pc)?.expect("the function is in the table");
        let frame = virtual_unwind(memory, base, entry, &mut ctx, UNW_FLAG_EHANDLER)?;
        Ok((ctx, frame))
    }

    fn unwind_recording_at(
        memory: &GuestMemory,
        pc: u64,
        rsp: u64,
    ) -> Result<(CpuState, NonvolatileRestores), ExitReason> {
        let mut ctx = CpuState::new(pc, rsp);
        let mut restores = NonvolatileRestores::default();
        let (base, entry) = lookup(memory, pc)?.expect("the function is in the table");
        virtual_unwind_recording(
            memory,
            base,
            entry,
            &mut ctx,
            UNW_FLAG_EHANDLER,
            &mut restores,
        )?;
        Ok((ctx, restores))
    }

    #[test]
    fn a_body_address_undoes_the_whole_prolog() {
        let mut memory = image(1, None);
        let rsp = STACK + 0x100;
        stack(&mut memory, rsp);
        let (ctx, frame) = unwind_at(&memory, BASE + BEGIN + 0x40, rsp).unwrap();
        assert_eq!(ctx.get(Register::Rbx), 0xB0B0);
        assert_eq!(ctx.get(Register::Rbp), 0xBEBE);
        assert_eq!(ctx.rip, 0xCA11E7);
        assert_eq!(ctx.get(Register::Rsp), rsp + 0x40);
        assert_eq!(
            frame,
            Frame {
                handler: None,
                establisher: rsp
            }
        );
    }

    #[test]
    fn a_prolog_address_undoes_only_what_has_run() {
        let mut memory = image(1, None);
        // After `push rbp; push rbx` (offset 2) the allocation has not happened.
        let rsp = STACK + 0x100;
        memory.write_u64(rsp, 0xB0B0).unwrap();
        memory.write_u64(rsp + 8, 0xBEBE).unwrap();
        memory.write_u64(rsp + 16, 0xCA11E7).unwrap();
        let (ctx, _) = unwind_at(&memory, BASE + BEGIN + 2, rsp).unwrap();
        assert_eq!(ctx.get(Register::Rbx), 0xB0B0);
        assert_eq!(ctx.get(Register::Rbp), 0xBEBE);
        assert_eq!(ctx.rip, 0xCA11E7);
        assert_eq!(ctx.get(Register::Rsp), rsp + 24);
    }

    #[test]
    fn nonvolatile_restore_locations_cover_prolog_body_and_epilog() {
        let mut memory = image(1, None);
        let rsp = STACK + 0x100;
        stack(&mut memory, rsp);

        // In the body both pushed nonvolatile registers are restored from the
        // stack slots proven by the unwind metadata. No XMM slot is invented.
        let (_, restores) = unwind_recording_at(&memory, BASE + BEGIN + 0x40, rsp).unwrap();
        assert_eq!(restores.integer_mask, (1 << 3) | (1 << 5));
        assert_eq!(restores.integer[3], rsp + 0x28);
        assert_eq!(restores.integer[5], rsp + 0x30);
        assert_eq!(restores.floating_mask, 0);

        // At offset zero neither push has executed, so no restore location is
        // reported even though the final return-address pop still occurs.
        memory.write_u64(rsp, 0xBEBE).unwrap();
        memory.write_u64(rsp + 8, 0xCA11E7).unwrap();
        let (_, restores) = unwind_recording_at(&memory, BASE + BEGIN, rsp).unwrap();
        assert_eq!(restores.integer_mask, 0);

        // From the epilog's first pop, emulation records the same locations;
        // the already released allocation does not confuse them.
        let (_, restores) = unwind_recording_at(&memory, BASE + BEGIN + 0x84, rsp + 0x28).unwrap();
        assert_eq!(restores.integer[3], rsp + 0x28);
        assert_eq!(restores.integer[5], rsp + 0x30);
        assert_eq!(restores.integer_mask, (1 << 3) | (1 << 5));
    }

    #[test]
    fn an_epilog_address_finishes_the_epilog_instead() {
        let mut memory = image(1, None);
        let rsp = STACK + 0x100;
        stack(&mut memory, rsp);
        // At `pop rbx`: the allocation is already released.
        let (ctx, _) = unwind_at(&memory, BASE + BEGIN + 0x84, rsp + 0x28).unwrap();
        assert_eq!(ctx.get(Register::Rbx), 0xB0B0);
        assert_eq!(ctx.get(Register::Rbp), 0xBEBE);
        assert_eq!(ctx.rip, 0xCA11E7);
        assert_eq!(ctx.get(Register::Rsp), rsp + 0x40);
    }

    /// The handler a framed function names, and its data after the slot.
    const HANDLER: u32 = 0x1F00;
    /// Where the framed function's fixed allocation starts, and the values
    /// saved above it: RBX, R12 and the return address.
    const ALLOCATION: u64 = STACK + 0x200;
    const SAVED_RBX: u64 = 0xB0B0_B0B0;
    const SAVED_R12: u64 = 0x1212_1212_1212;
    const RETURN: u64 = 0xCA11E7;

    /// An image with one function at BEGIN..BEGIN+0x100 that uses R12 as its
    /// frame register, laid out from Microsoft's "x64 prolog and epilog" and
    /// "x64 exception handling" pages. The encodings, epilogs included, were
    /// checked with LLVM `llvm-mc`:
    ///
    /// ```text
    /// 0:  push r12              41 54
    /// 2:  push rbx              53
    /// 3:  sub rsp, 0x40         48 83 EC 40
    /// 7:  lea r12, [rsp + 0x20] 4C 8D 64 24 20
    /// ```
    ///
    /// UNWIND_INFO names R12 (12) with a scaled frame offset of 2, which is
    /// 0x20 bytes, and an exception handler. `epilog` is written at
    /// BEGIN+0x80. It also fills the stack: RBX, R12 and the return address
    /// above the 0x40 allocation at ALLOCATION.
    fn r12_image(epilog: &[u8]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let entry = [BEGIN as u32, BEGIN as u32 + 0x100, INFO as u32];
        for (index, value) in entry.iter().enumerate() {
            memory
                .write_u32(BASE + 0x3000 + 4 * index as u64, *value)
                .unwrap();
        }
        // Version 1 with UNW_FLAG_EHANDLER, a 12-byte prolog, four codes, and
        // frame register 12 with scaled offset 2.
        memory
            .write_bytes(BASE + INFO, &[1 | UNW_FLAG_EHANDLER << 3, 12, 4, 0x2C])
            .unwrap();
        // UWOP_SET_FPREG at 12, UWOP_ALLOC_SMALL of 0x40 at 7, then
        // UWOP_PUSH_NONVOL of RBX at 3 and of R12 at 2: offset, then the
        // operation in the low and its information in the high nibble.
        for (index, code) in [0x030C_u16, 0x7207, 0x3003, 0xC002].iter().enumerate() {
            memory
                .write_u16(BASE + INFO + 4 + 2 * index as u64, *code)
                .unwrap();
        }
        memory.write_u32(BASE + INFO + 12, HANDLER).unwrap();
        memory
            .write_bytes(
                BASE + BEGIN,
                &[
                    0x41, 0x54, 0x53, 0x48, 0x83, 0xEC, 0x40, 0x4C, 0x8D, 0x64, 0x24, 0x20,
                ],
            )
            .unwrap();
        memory.write_bytes(BASE + BEGIN + 0x80, epilog).unwrap();
        memory.write_u64(ALLOCATION + 0x40, SAVED_RBX).unwrap();
        memory.write_u64(ALLOCATION + 0x48, SAVED_R12).unwrap();
        memory.write_u64(ALLOCATION + 0x50, RETURN).unwrap();
        register_exception_directory(&headers(0x3000, 12), BASE, IMAGE, &mut memory).unwrap();
        memory
    }

    /// `lea rsp, [r12 + 0x20]; pop rbx; pop r12; ret`, with an 8-bit
    /// displacement as assemblers emit it.
    const R12_EPILOG: [u8; 9] = [0x49, 0x8D, 0x64, 0x24, 0x20, 0x5B, 0x41, 0x5C, 0xC3];
    /// The same epilog with a 32-bit displacement.
    const R12_EPILOG_DISP32: [u8; 12] = [
        0x49, 0x8D, 0xA4, 0x24, 0x20, 0x00, 0x00, 0x00, 0x5B, 0x41, 0x5C, 0xC3,
    ];

    /// Unwind from `pc` with RSP, RBX and R12 as given. The frame register
    /// R12 holds ALLOCATION + 0x20 until the epilog pops it.
    fn unwind_r12(
        memory: &GuestMemory,
        pc: u64,
        rsp: u64,
        rbx: u64,
        r12: u64,
    ) -> (CpuState, Frame) {
        let mut ctx = CpuState::new(pc, rsp);
        ctx.set(Register::Rbx, rbx);
        ctx.set(Register::R12, r12);
        let (base, entry) = lookup(memory, pc).unwrap().expect("in the table");
        let frame = virtual_unwind(memory, base, entry, &mut ctx, UNW_FLAG_EHANDLER).unwrap();
        (ctx, frame)
    }

    /// The caller's registers after any unwind of the framed function.
    fn assert_caller(ctx: &CpuState, what: &str) {
        assert_eq!(ctx.get(Register::Rbx), SAVED_RBX, "{what}");
        assert_eq!(ctx.get(Register::R12), SAVED_R12, "{what}");
        assert_eq!(ctx.rip, RETURN, "{what}");
        assert_eq!(ctx.get(Register::Rsp), ALLOCATION + 0x58, "{what}");
    }

    const R12_FRAME: u64 = ALLOCATION + 0x20;
    /// RSP in the body, below a further 0x100 bytes the body allocated, so only
    /// the frame register locates the fixed allocation.
    const BODY_RSP: u64 = ALLOCATION - 0x100;

    #[test]
    fn an_r12_frame_body_address_unwinds_from_the_frame_register() {
        let memory = r12_image(&R12_EPILOG);
        let (ctx, frame) = unwind_r12(&memory, BASE + BEGIN + 0x40, BODY_RSP, 0x5555, R12_FRAME);
        assert_caller(&ctx, "body");
        // R12 - 0x20 is the fixed allocation, and the body selects the handler.
        assert_eq!(
            frame,
            Frame {
                handler: Some((BASE + u64::from(HANDLER), BASE + INFO + 16)),
                establisher: ALLOCATION,
            }
        );
    }

    #[test]
    fn an_r12_frame_epilog_is_finished_from_each_of_its_instructions() {
        for (epilog, lea) in [(&R12_EPILOG[..], 5), (&R12_EPILOG_DISP32[..], 8)] {
            let memory = r12_image(epilog);
            let start = BASE + BEGIN + 0x80;
            // (PC, RSP, RBX, R12) as each instruction of the epilog finds them.
            let points = [
                (start, BODY_RSP, 0x5555, R12_FRAME),
                (start + lea, ALLOCATION + 0x40, 0x5555, R12_FRAME),
                (start + lea + 1, ALLOCATION + 0x48, SAVED_RBX, R12_FRAME),
                (start + lea + 3, ALLOCATION + 0x50, SAVED_RBX, SAVED_R12),
            ];
            for (pc, rsp, rbx, r12) in points {
                let what = format!("{epilog:02X?} at {:#x}", pc - start);
                let (ctx, frame) = unwind_r12(&memory, pc, rsp, rbx, r12);
                assert_caller(&ctx, &what);
                // An epilog address calls no handler (Microsoft, "x64
                // exception handling", RtlVirtualUnwind).
                assert_eq!(frame.handler, None, "{what}");
                if r12 == R12_FRAME {
                    assert_eq!(frame.establisher, ALLOCATION, "{what}");
                }
            }
        }
    }

    #[test]
    fn an_r12_frame_lea_of_another_form_is_body_code() {
        let pops = [0x5B, 0x41, 0x5C, 0xC3];
        for lea in [
            &[0x49, 0x8D, 0x64, 0x04, 0x20][..], // lea rsp, [r12 + rax + 0x20]: an index
            &[0x48, 0x8D, 0x64, 0x24, 0x20],     // lea rsp, [rsp + 0x20]: RSP is no frame
            &[0x49, 0x8D, 0x65, 0x20],           // lea rsp, [r13 + 0x20]: not the frame register
        ] {
            let memory = r12_image(&[lea, &pops[..]].concat());
            let (ctx, frame) =
                unwind_r12(&memory, BASE + BEGIN + 0x80, BODY_RSP, 0x5555, R12_FRAME);
            // The body rules apply: the same caller state, and the handler.
            assert_caller(&ctx, &format!("{lea:02X?}"));
            assert!(frame.handler.is_some(), "{lea:02X?}");
        }
    }

    /// An image whose function saves XMM6 and XMM7 in its fixed allocation.
    /// The prolog shape is `sub rsp, 0x28` (ends at offset 4), a save of XMM6
    /// ending at offset 8 and a save of XMM7 ending at offset 12. The unwind
    /// codes are in reverse order: the far XMM7 form, the near XMM6 form and
    /// then the allocation.
    fn xmm_image() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let entry = [BEGIN as u32, BEGIN as u32 + 0x100, INFO as u32];
        for (index, value) in entry.iter().enumerate() {
            memory
                .write_u32(BASE + 0x3000 + 4 * index as u64, *value)
                .unwrap();
        }
        // Version 1, no flags, a 12-byte prolog and six unwind-code slots.
        memory.write_bytes(BASE + INFO, &[1, 12, 6, 0]).unwrap();
        // UWOP_SAVE_XMM128_FAR of XMM7 at offset 12 with byte displacement
        // 0x10; UWOP_SAVE_XMM128 of XMM6 at offset 8 with scaled displacement
        // zero; UWOP_ALLOC_SMALL of 0x28 at offset 4.
        for (index, code) in [0x790c_u16, 0x0010, 0x0000, 0x6808, 0x0000, 0x4204]
            .iter()
            .enumerate()
        {
            memory
                .write_u16(BASE + INFO + 4 + 2 * index as u64, *code)
                .unwrap();
        }
        register_exception_directory(&headers(0x3000, 12), BASE, IMAGE, &mut memory).unwrap();
        memory
    }

    #[test]
    fn near_and_far_xmm_saves_restore_before_the_allocation_is_undone() {
        let mut memory = xmm_image();
        let rsp = STACK + 0x100;
        let xmm6 = 0x6677_8899_AABB_CCDD_EEFF_0011_2233_4455u128;
        let xmm7 = 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210u128;
        memory.write_bytes(rsp, &xmm6.to_le_bytes()).unwrap();
        memory.write_bytes(rsp + 0x10, &xmm7.to_le_bytes()).unwrap();
        memory.write_u64(rsp + 0x28, RETURN).unwrap();

        let (ctx, frame) = unwind_at(&memory, BASE + BEGIN + 0x40, rsp).unwrap();
        assert_eq!(ctx.xmm[6], xmm6);
        assert_eq!(ctx.xmm[7], xmm7);
        assert_eq!(ctx.rip, RETURN);
        assert_eq!(ctx.get(Register::Rsp), rsp + 0x30);
        assert_eq!(
            frame,
            Frame {
                handler: None,
                establisher: rsp
            }
        );
    }

    /// An image whose primary unwind info undoes the later `sub rsp, 0x28`
    /// and whose chained entry undoes the earlier `push rbp`. The chained
    /// RUNTIME_FUNCTION begins after the primary's one code slot and its
    /// padding slot, exactly where UNW_FLAG_CHAININFO places it.
    fn chained_image() -> GuestMemory {
        const CHAINED_INFO: u32 = 0x2100;
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let entry = [BEGIN as u32, BEGIN as u32 + 0x100, INFO as u32];
        for (index, value) in entry.iter().enumerate() {
            memory
                .write_u32(BASE + 0x3000 + 4 * index as u64, *value)
                .unwrap();
        }
        // Primary: version 1 with UNW_FLAG_CHAININFO, a five-byte prolog and
        // UWOP_ALLOC_SMALL of 0x28 at offset 5.
        memory
            .write_bytes(BASE + INFO, &[1 | UNW_FLAG_CHAININFO << 3, 5, 1, 0])
            .unwrap();
        memory.write_u16(BASE + INFO + 4, 0x4205).unwrap();
        for (index, value) in [BEGIN as u32, BEGIN as u32 + 0x100, CHAINED_INFO]
            .iter()
            .enumerate()
        {
            memory
                .write_u32(BASE + INFO + 8 + 4 * index as u64, *value)
                .unwrap();
        }
        // Chained: UWOP_PUSH_NONVOL of RBP at offset 1. It must run after the
        // primary allocation has been undone, or it pops the wrong word.
        memory
            .write_bytes(BASE + u64::from(CHAINED_INFO), &[1, 1, 1, 0])
            .unwrap();
        memory
            .write_u16(BASE + u64::from(CHAINED_INFO) + 4, 0x5001)
            .unwrap();
        register_exception_directory(&headers(0x3000, 12), BASE, IMAGE, &mut memory).unwrap();
        memory
    }

    #[test]
    fn chained_unwind_applies_the_primary_codes_before_the_chained_codes() {
        let mut memory = chained_image();
        let rsp = STACK + 0x100;
        let saved_rbp = 0x5EBE_5EBE_5EBE_5EBEu64;
        memory.write_u64(rsp + 0x28, saved_rbp).unwrap();
        memory.write_u64(rsp + 0x30, RETURN).unwrap();

        let (ctx, frame) = unwind_at(&memory, BASE + BEGIN + 0x40, rsp).unwrap();
        assert_eq!(ctx.get(Register::Rbp), saved_rbp);
        assert_eq!(ctx.rip, RETURN);
        assert_eq!(ctx.get(Register::Rsp), rsp + 0x38);
        assert_eq!(
            frame,
            Frame {
                handler: None,
                establisher: rsp
            }
        );
    }

    #[test]
    fn backtrace_uses_unwind_metadata_for_a_prolog_body_frame() {
        let mut memory = image(1, None);
        let service_rsp = STACK + 0xC00;
        let frame_rsp = service_rsp + 8;
        let first = BASE + BEGIN + 0x40;
        let second = BASE + BEGIN + 0x84;
        let output = STACK + 0xE00;
        memory.write_u64(service_rsp, first).unwrap();
        memory.write_u64(frame_rsp + 0x28, 0xB0B0).unwrap();
        memory.write_u64(frame_rsp + 0x30, 0xBEBE).unwrap();
        memory.write_u64(frame_rsp + 0x38, second).unwrap();
        // The raw qword at the leaf fallback position is zero. The capture
        // reaches the caller only because the frame IP has unwind metadata.
        assert_eq!(memory.read_u64(frame_rsp).unwrap(), 0);
        let mut cpu = CpuState::new(0, service_rsp);
        cpu.set(Register::Rcx, 0);
        cpu.set(Register::Rdx, 2);
        cpu.set(Register::R8, output);
        cpu.set(Register::R9, 0);
        let args = Win64Args::new(&cpu);
        let count = capture_stack_backtrace(&args, &mut cpu, &mut memory).unwrap();
        assert_eq!(count, 2);
        assert_eq!(memory.read_u64(output).unwrap(), first);
        assert_eq!(memory.read_u64(output + 8).unwrap(), second);
    }

    #[test]
    fn unknown_versions_and_operations_are_refused() {
        let rsp = STACK + 0x100;
        // Version 2, and operation 6 which the public page does not describe.
        for memory in [image(2, None), image(1, Some(0x0606))] {
            let mut memory = memory;
            stack(&mut memory, rsp);
            assert_eq!(
                unwind_at(&memory, BASE + BEGIN + 0x40, rsp).unwrap_err(),
                ExitReason::InvalidUnwind
            );
        }
    }

    #[test]
    fn addresses_outside_every_function_are_not_found() {
        let memory = image(1, None);
        assert_eq!(lookup(&memory, BASE + BEGIN + 0x100), Ok(None));
        assert_eq!(lookup(&memory, BASE + BEGIN - 1), Ok(None));
        assert_eq!(lookup(&memory, 0x1000), Ok(None));
    }

    #[test]
    fn malformed_exception_directories_are_refused() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE)
            .unwrap();
        let entries = |memory: &mut GuestMemory, list: &[[u32; 3]]| {
            for (index, entry) in list.iter().enumerate() {
                for (field, value) in entry.iter().enumerate() {
                    memory
                        .write_u32(BASE + 0x3000 + 12 * index as u64 + 4 * field as u64, *value)
                        .unwrap();
                }
            }
        };
        let mut check = |list: &[[u32; 3]], rva: u32, size: u32| {
            entries(&mut memory, list);
            register_exception_directory(&headers(rva, size), BASE, IMAGE, &mut memory)
        };
        let good = [0x1000, 0x1100, 0x2000];
        assert!(check(&[good], 0x3000, 12).is_ok());
        assert!(check(&[good], 0x3000, 13).is_err(), "not whole entries");
        assert!(check(&[good], 0x3002, 12).is_err(), "misaligned");
        assert!(check(&[good], 0x3FF8, 12).is_err(), "past the image");
        assert!(
            check(&[[0x1100, 0x1000, 0x2000]], 0x3000, 12).is_err(),
            "empty range"
        );
        assert!(
            check(&[[0x1000, 0x5000, 0x2000]], 0x3000, 12).is_err(),
            "range outside the image"
        );
        assert!(
            check(&[good, [0x1080, 0x1200, 0x2000]], 0x3000, 24).is_err(),
            "overlap"
        );
        assert!(
            check(&[[0x1000, 0x1100, 0x2002]], 0x3000, 12).is_err(),
            "misaligned unwind data"
        );
    }

    /// The record a capture writes is the record a resume reads: MXCSR from
    /// the header field, every modelled flag, DF, the EFLAGS bits without a
    /// model (kept in `rflags_system`) and the GPR, RIP and XMM fields.
    #[test]
    fn a_context_round_trips_mxcsr_full_eflags_gprs_rip_and_xmm() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(STACK, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(BASE + BEGIN, STACK + 0x1000);
        cpu.gpr[Register::Rax as usize] = 0x1122_3344_5566_7788;
        cpu.gpr[Register::R15 as usize] = 0x99AA_BBCC_DDEE_FF00;
        cpu.xmm[3] = 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210;
        cpu.mxcsr = crate::cpu::Mxcsr(0x9FC0);
        cpu.flags.cf = true;
        cpu.flags.pf = true;
        cpu.flags.af = true;
        cpu.flags.zf = true;
        cpu.flags.sf = true;
        cpu.flags.of = true;
        cpu.df = true;
        // IF and AC have no model, but a handler's edit must survive.
        cpu.rflags_system = 0x4_0200;

        write_context(&mut memory, STACK, &cpu).unwrap();
        assert_eq!(memory.read_u32(STACK + 0x30).unwrap(), CONTEXT_FULL);
        // Both copies of MXCSR a CONTEXT carries.
        assert_eq!(memory.read_u32(STACK + 0x34).unwrap(), 0x9FC0);
        assert_eq!(memory.read_u32(STACK + 0x118).unwrap(), 0x9FC0);
        // Every modelled flag, DF and both unmodelled bits, plus fixed bit 1.
        let word = memory.read_u32(STACK + 0x44).unwrap();
        assert_eq!(word & 0xCD5, 0xCD5);
        assert_eq!(word & 0x4_0200, 0x4_0200);

        let mut loaded = cpu.clone();
        loaded.gpr = [0; 16];
        loaded.xmm = [0; 16];
        loaded.mxcsr = crate::cpu::Mxcsr::default();
        loaded.flags = crate::cpu::RFlags::default();
        loaded.df = false;
        loaded.rflags_system = 0;
        loaded.rip = 0;
        load_registers(&memory, STACK, &mut loaded).unwrap();
        assert_eq!(loaded, cpu);
    }

    /// A MXCSR word with a reserved bit set is refused as `LDMXCSR` refuses it.
    #[test]
    fn a_context_with_reserved_mxcsr_bits_is_refused() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let cpu = CpuState::new(0, 0);
        write_context(&mut memory, STACK, &cpu).unwrap();
        memory.write_u32(STACK + 0x34, 0x1_0000).unwrap();
        let mut loaded = cpu.clone();
        assert_eq!(
            load_registers(&memory, STACK, &mut loaded),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(loaded.mxcsr, cpu.mxcsr, "refused, not half applied");
    }

    /// A CONTEXT carries FS/GS selectors, never their bases: the thread's TEB
    /// mapping must survive a resume unchanged.
    #[test]
    fn a_context_leaves_the_threads_fs_and_gs_bases_alone() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(0, 0);
        cpu.gs_base = 0x3_0000_0000;
        cpu.fs_base = 0x3_0000_1000;
        write_context(&mut memory, STACK, &cpu).unwrap();
        for (offset, selector) in [
            (0x38, 0x33),
            (0x3A, 0x2B),
            (0x3C, 0x2B),
            (0x3E, 0x53),
            (0x40, 0x2B),
            (0x42, 0x2B),
        ] {
            memory.write_u16(STACK + offset, selector).unwrap();
        }
        let mut loaded = cpu.clone();
        load_registers(&memory, STACK, &mut loaded).unwrap();
        assert_eq!(loaded.gs_base, cpu.gs_base);
        assert_eq!(loaded.fs_base, cpu.fs_base);
    }
}
