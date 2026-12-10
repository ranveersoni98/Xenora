#[test]
fn a_service_that_changes_a_nonvolatile_register_stops_the_guest() {
    use Register::{R8, R9, R10, R11, R12, R13, R14, R15, Rbp, Rbx, Rcx, Rdi, Rdx, Rsi, Rsp};
    let dispatch = |change: fn(&mut CpuState, usize), which: usize| {
        let (registry, mut memory, trampoline) = bound_service(move |_, cpu, _| {
            change(cpu, which);
            Ok(5)
        });
        let mut cpu = CpuState::new(trampoline, STACK_TOP);
        let result = registry.dispatch(trampoline, &mut cpu, &mut memory);
        (result, cpu)
    };
    for register in [Rbx, Rbp, Rdi, Rsi, Rsp, R12, R13, R14, R15] {
        let (result, _) = dispatch(|cpu, index| cpu.gpr[index] ^= 8, register as usize);
        assert_eq!(result, Err(ExitReason::ServiceAbiViolation), "{register:?}");
    }
    for register in [Rcx, Rdx, R8, R9, R10, R11] {
        let (result, cpu) = dispatch(|cpu, index| cpu.gpr[index] ^= 8, register as usize);
        assert_eq!(result, Ok(()), "{register:?}");
        assert_eq!(
            (cpu.rip, cpu.get(Rsp), cpu.get(Register::Rax)),
            (0x1234, STACK_TOP + 8, 5)
        );
    }
    for index in 0..16 {
        let (result, _) = dispatch(|cpu, index| cpu.xmm[index] ^= 1 << 127, index);
        let expected = if index < 6 {
            Ok(())
        } else {
            Err(ExitReason::ServiceAbiViolation)
        };
        assert_eq!(result, expected, "xmm{index}");
    }
}

#[test]
fn service_calls_preserve_win64_abi_state() {
    // Microsoft x64 calling convention: at entry RSP % 16 == 8 (return address
    // pushed by CALL). Callee preserves RBX,RBP,RDI,RSI,R12-R15 and XMM6-XMM15.
    // Caller owns 32-byte shadow/home space at [RSP+8, RSP+40). RAX carries the
    // return value; RCX,RDX,R8,R9,R10,R11,XMM0-XMM5 are volatile.
    use Register::{R8, R9, R10, R11, R12, R13, R14, R15, Rax, Rbp, Rbx, Rcx, Rdi, Rdx, Rsi, Rsp};
    let observed = Arc::new(Mutex::new(None::<(u64, u64, [u64; 4], u64)>));
    let seen = observed.clone();
    let (registry, mut memory, trampoline) = bound_service(move |args, cpu, mem| {
        let rsp = cpu.get(Rsp);
        let shadow = [
            mem.read_u64(rsp + 8).unwrap(),
            mem.read_u64(rsp + 16).unwrap(),
            mem.read_u64(rsp + 24).unwrap(),
            mem.read_u64(rsp + 32).unwrap(),
        ];
        *seen.lock().unwrap() = Some((rsp, cpu.rip, shadow, args.rcx));
        // Clobber volatile registers; dispatcher must still return correctly and
        // nonvolatile state must be preserved after return.
        cpu.set(Rcx, 0xA1);
        cpu.set(Rdx, 0xA2);
        cpu.set(R8, 0xA3);
        cpu.set(R9, 0xA4);
        cpu.set(R10, 0xA5);
        cpu.set(R11, 0xA6);
        for (reg, lane) in cpu.xmm[..6].iter_mut().enumerate() {
            *lane = u128::from(0xB0_u64 + reg as u64);
        }
        Ok(0x1122_3344_5566_7788)
    });
    // Win64: before CALL RSP is 16-byte aligned; CALL pushes return address,
    // so callee entry sees RSP % 16 == 8.
    let call_rsp = STACK_TOP - 8;
    assert_eq!(call_rsp % 16, 8);
    memory.write_u64(call_rsp, 0x1234).unwrap();
    for slot in 0..4u64 {
        memory
            .write_u64(call_rsp + 8 + slot * 8, 0xC000 + slot)
            .unwrap();
    }
    let mut cpu = CpuState::new(trampoline, call_rsp);
    let nonvolatile_gpr = [Rbx, Rbp, Rdi, Rsi, R12, R13, R14, R15];
    for (index, register) in nonvolatile_gpr.into_iter().enumerate() {
        cpu.set(register, 0x5AA5_0000_0001_0000 + index as u64);
    }
    for (offset, lane) in cpu.xmm[6..16].iter_mut().enumerate() {
        *lane = u128::from(0xD000_0000_0000_0000_u64 + (offset + 6) as u64);
    }
    cpu.set(Rcx, 0x1357_9BDF_2468_ACE0);
    let result = registry.dispatch(trampoline, &mut cpu, &mut memory);
    assert_eq!(result, Ok(()));
    let (entry_rsp, entry_rip, shadow, entry_rcx) = observed.lock().unwrap().expect("service ran");
    assert_eq!(entry_rip, trampoline);
    assert_eq!(
        entry_rsp, call_rsp,
        "service sees caller RSP at return address"
    );
    assert_eq!(entry_rsp % 16, 8, "Win64 entry RSP must be 8 mod 16");
    assert_eq!(entry_rcx, 0x1357_9BDF_2468_ACE0);
    // Shadow/home space is caller-owned and must be addressable by the service.
    assert_eq!(shadow, [0xC000, 0xC001, 0xC002, 0xC003]);
    for slot in 0..4u64 {
        assert_eq!(
            memory.read_u64(call_rsp + 8 + slot * 8).unwrap(),
            0xC000 + slot,
            "service call must not mutate caller shadow space"
        );
    }
    // Post-return ABI state.
    assert_eq!(cpu.get(Rax), 0x1122_3344_5566_7788);
    assert_eq!(cpu.get(Rsp), call_rsp + 8);
    assert_eq!(cpu.rip, 0x1234);
    for (index, register) in nonvolatile_gpr.into_iter().enumerate() {
        assert_eq!(
            cpu.get(register),
            0x5AA5_0000_0001_0000 + index as u64,
            "nonvolatile {register:?} must be preserved"
        );
    }
    for (offset, lane) in cpu.xmm[6..16].iter().enumerate() {
        let index = offset + 6;
        assert_eq!(
            *lane,
            u128::from(0xD000_0000_0000_0000_u64 + index as u64),
            "nonvolatile xmm{index} must be preserved"
        );
    }
}

#[test]
fn a_call_that_cannot_return_runs_no_service() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let (registry, mut memory, trampoline) = bound_service(move |_, _, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    });
    for rsp in [0x9000_0000, STACK + 0xFFC, u64::MAX - 7] {
        let mut cpu = CpuState::new(trampoline, rsp);
        let before = cpu.clone();
        assert!(
            registry
                .dispatch(trampoline, &mut cpu, &mut memory)
                .is_err()
        );
        assert_eq!(cpu, before);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let mut cpu = CpuState::new(trampoline, STACK_TOP);
    assert_eq!(registry.dispatch(trampoline, &mut cpu, &mut memory), Ok(()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
