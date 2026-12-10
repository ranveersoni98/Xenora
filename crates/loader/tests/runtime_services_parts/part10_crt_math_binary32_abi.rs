#[test]
fn crt_math_binary32_lroundf_returns_a_win64_long() {
    let (mut engine, mut memory) = aliased_guest(CRT_MATH_API_SET, "lroundf");
    for (x, expected) in [
        (2.5, 3),
        (-2.5, -3),
        (f32::from_bits(0x3EFF_FFFF), 0), // immediately below 0.5
        (-f32::from_bits(0x3EFF_FFFF), 0),
        (-0.0, 0),
        (f32::from_bits(0x4EFF_FFFF), 2_147_483_520), // 2^31 - 128
        (f32::from_bits(0xCEFF_FFFF), -2_147_483_520),
        (f32::from_bits(0xCF00_0000), i32::MIN), // -2^31, still in range
        // Xenora's existing lround policy uses LONG_MIN for invalid conversions.
        (f32::from_bits(0x4F00_0000), i32::MIN),
        (f32::from_bits(0xCF00_0001), i32::MIN),
        (f32::INFINITY, i32::MIN),
        (f32::NEG_INFINITY, i32::MIN),
        (f32::NAN, i32::MIN),
    ] {
        let mut cpu = crt_math_binary32_cpu(x, f32::NAN, JUNK_HIGH);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 8).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(
            cpu.get(Register::Rax),
            u64::from(expected as u32),
            "lroundf({x})"
        );
    }
}

#[test]
fn crt_math_binary32_modff_stores_one_float_through_rdx() {
    let (mut engine, mut memory) = aliased_guest(CRT_MATH_API_SET, "modff");
    let smallest = f32::from_bits(1);
    let output = SCRATCH + 4;
    for (x, fraction, integral) in [
        (3.75_f32, 0.75_f32, 3.0_f32),
        (-3.75, -0.75, -3.0),
        (-3.0, -0.0, -3.0),
        (-smallest, -smallest, -0.0),
        (0.25, 0.25, 0.0),
        (-0.0, -0.0, -0.0),
        (8_388_607.5, 0.5, 8_388_607.0),
        (f32::NEG_INFINITY, -0.0, f32::NEG_INFINITY),
        (f32::NAN, f32::NAN, f32::NAN),
    ] {
        memory.write_bytes(SCRATCH, &[0xAB; 12]).unwrap();
        let mut cpu = crt_math_binary32_cpu(x, f32::NAN, output);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 8).exit_reason,
            ExitReason::Halt
        );
        let mut stored = [0; 12];
        memory.read_bytes(SCRATCH, &mut stored).unwrap();
        assert_eq!(stored[..4], [0xAB; 4], "modff({x})");
        assert_eq!(stored[8..], [0xAB; 4], "modff({x})");
        let result = cpu.xmm[0] as u32;
        if x.is_nan() {
            assert!(f32::from_bits(result).is_nan());
            assert!(f32::from_le_bytes(stored[4..8].try_into().unwrap()).is_nan());
        } else {
            assert_eq!(result, fraction.to_bits(), "modff({x})");
            assert_eq!(stored[4..8], integral.to_le_bytes(), "modff({x})");
        }
    }
    for address in [0, 0x10] {
        let mut cpu = crt_math_binary32_cpu(3.75, f32::NAN, address);
        let exit = engine.run(&mut cpu, &mut memory, 8).exit_reason;
        assert!(
            matches!(exit, ExitReason::MemoryFault(_)),
            "modff({address:#x}): {exit:?}"
        );
    }
}

#[test]
fn crt_math_binary32_nextafterf_steps_to_adjacent_values() {
    let (mut engine, mut memory) = aliased_guest(CRT_MATH_API_SET, "nextafterf");
    let smallest = f32::from_bits(1);
    for (x, y, expected) in [
        (0.0, -0.0, 0x8000_0000),
        (-0.0, 0.0, 0),
        (0.0, -1.0, 0x8000_0001),
        (-0.0, 1.0, 1),
        (-smallest, 1.0, 0x8000_0000),
        (smallest, -1.0, 0),
        (f32::MIN_POSITIVE, 0.0, 0x007F_FFFF),
        (f32::from_bits(0x007F_FFFF), 1.0, 0x0080_0000),
        (1.0, 2.0, 0x3F80_0001),
        (1.0, 0.0, 0x3F7F_FFFF),
        (-1.0, -2.0, 0xBF80_0001),
        (-1.0, 0.0, 0xBF7F_FFFF),
        (f32::MAX, f32::INFINITY, 0x7F80_0000),
        (f32::NEG_INFINITY, 0.0, 0xFF7F_FFFF),
        (f32::INFINITY, f32::INFINITY, 0x7F80_0000),
    ] {
        let mut cpu = crt_math_binary32_cpu(x, y, JUNK_HIGH);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 8).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.xmm[0] as u32, expected, "nextafterf({x}, {y})");
    }
}

#[test]
fn crt_math_binary32_remainderf_rounds_quotient_ties_to_even() {
    let (mut engine, mut memory) = aliased_guest(CRT_MATH_API_SET, "remainderf");
    for (x, y, expected) in [
        (5.0, 2.0, 1.0_f32), // 5 - 2*2
        (7.0, 2.0, -1.0),    // 7 - 4*2
        (7.0, -2.0, -1.0),
        (-7.0, 2.0, 1.0),
        (4.0, -2.0, 0.0),
        (-4.0, 2.0, -0.0),
        (-0.0, 2.0, -0.0),
        (1.5, f32::NEG_INFINITY, 1.5),
        // In units of the smallest subnormal, 2^249 leaves 2 modulo 3.
        (
            f32::from_bits(0x7180_0000),
            f32::from_bits(3),
            -f32::from_bits(1),
        ),
        (1.0, -0.0, f32::NAN),
        (f32::INFINITY, 2.0, f32::NAN),
        (f32::NAN, 2.0, f32::NAN),
        (2.0, f32::NAN, f32::NAN),
    ] {
        let mut cpu = crt_math_binary32_cpu(x, y, JUNK_HIGH);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 8).exit_reason,
            ExitReason::Halt
        );
        let result = cpu.xmm[0] as u32;
        if expected.is_nan() {
            assert!(f32::from_bits(result).is_nan(), "remainderf({x}, {y})");
        } else {
            assert_eq!(result, expected.to_bits(), "remainderf({x}, {y})");
        }
    }
}

#[test]
fn guest_call_through_dbt_preserves_win64_abi_state() {
    use Register::{R8, R9, R12, R13, R14, R15, Rax, Rbp, Rbx, Rcx, Rdi, Rdx, Rsi, Rsp};
    let observed = Arc::new(Mutex::new(None::<(u64, u64, [u64; 4])>));
    let seen = observed.clone();
    let mut registry = ImportRegistry::new();
    registry.register("t.dll", "F", move |_args, cpu, mem| {
        let rsp = cpu.get(Rsp);
        let shadow = [
            mem.read_u64(rsp + 8).unwrap(),
            mem.read_u64(rsp + 16).unwrap(),
            mem.read_u64(rsp + 24).unwrap(),
            mem.read_u64(rsp + 32).unwrap(),
        ];
        *seen.lock().unwrap() = Some((rsp, cpu.rip, shadow));
        cpu.set(Rcx, 0x11);
        cpu.set(Rdx, 0x22);
        cpu.set(R8, 0x33);
        cpu.set(R9, 0x44);
        for (reg, lane) in cpu.xmm[..6].iter_mut().enumerate() {
            *lane = u128::from(0x55_u64 + reg as u64);
        }
        Ok(0x99AA_BBCC_DDEE_F001)
    });
    let image = build(&[("t.dll", Symbol::Name("F"))]);
    let pe = ParsedPe::parse(&image.bytes).unwrap();
    let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
    memory
        .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    registry
        .bind_imports(&pe, &image.bytes, BASE, &mut memory)
        .unwrap();
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_import_registry(registry);
    // Before CALL RSP is 16-byte aligned; CALL pushes return address so the
    // callee sees RSP % 16 == 8. Shadow space is [entry_rsp+8, entry_rsp+40).
    let initial_rsp = STACK_TOP;
    assert_eq!(initial_rsp % 16, 0);
    let entry_rsp_expected = initial_rsp - 8;
    for slot in 0..4u64 {
        memory
            .write_u64(entry_rsp_expected + 8 + slot * 8, 0x7000 + slot)
            .unwrap();
    }
    let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA), initial_rsp);
    let nonvolatile_gpr = [Rbx, Rbp, Rdi, Rsi, R12, R13, R14, R15];
    for (index, register) in nonvolatile_gpr.into_iter().enumerate() {
        cpu.set(register, 0x6100 + index as u64);
    }
    for (offset, lane) in cpu.xmm[6..16].iter_mut().enumerate() {
        *lane = u128::from(0x6200_u64 + (offset + 6) as u64);
    }
    let result = engine.run(&mut cpu, &mut memory, 1000);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    let (entry_rsp, _, shadow) = observed.lock().unwrap().expect("service ran");
    assert_eq!(entry_rsp, entry_rsp_expected);
    assert_eq!(entry_rsp % 16, 8);
    assert_eq!(shadow, [0x7000, 0x7001, 0x7002, 0x7003]);
    assert_eq!(cpu.get(Rax), 0x99AA_BBCC_DDEE_F001);
    assert_eq!(cpu.get(Rsp), initial_rsp);
    for (index, register) in nonvolatile_gpr.into_iter().enumerate() {
        assert_eq!(cpu.get(register), 0x6100 + index as u64, "{register:?}");
    }
    for (offset, lane) in cpu.xmm[6..16].iter().enumerate() {
        let index = offset + 6;
        assert_eq!(*lane, u128::from(0x6200_u64 + index as u64), "xmm{index}");
    }
}

#[test]
fn arguments_are_assigned_by_position_and_read_the_stack_after_the_fourth() {
    let mut memory = GuestMemory::new();
    memory
        .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    // [RSP] return address, 32 bytes of shadow space, then arguments 4 and 5.
    memory
        .write_u64(STACK_TOP + 40, 0x1122_3344_5566_7788)
        .unwrap();
    memory
        .write_u64(STACK_TOP + 48, 0x4008_0000_0000_0000)
        .unwrap();
    let mut cpu = CpuState::new(0, STACK_TOP);
    for (index, register) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
        .into_iter()
        .enumerate()
    {
        cpu.set(register, 0xFFFF_FFFF_0000_0010 + index as u64);
        cpu.xmm[index] = (1 << 100) + 0xAAAA_AAAA_0000_0020 + index as u128;
    }
    let args = Win64Args::new(&cpu);
    let call = Call::new(&args, &cpu, &memory);
    assert_eq!(call.u32(0), Ok(0x10));
    assert_eq!(call.f64(1), Ok(Float64(0xAAAA_AAAA_0000_0021)));
    assert_eq!(call.f32(2), Ok(Float32(0x22)));
    assert_eq!(call.u64(3), Ok(0xFFFF_FFFF_0000_0013));
    assert_eq!(call.i32(4), Ok(0x5566_7788));
    assert_eq!(call.f64(5), Ok(Float64(0x4008_0000_0000_0000)));
    cpu.set(Register::Rsp, STACK + 0xFF0);
    let args = Win64Args::new(&cpu);
    let call = Call::new(&args, &cpu, &memory);
    assert!(matches!(call.u64(4), Err(ExitReason::MemoryFault(_))));
    cpu.set(Register::Rsp, u64::MAX - 8);
    let args = Win64Args::new(&cpu);
    assert!(Call::new(&args, &cpu, &memory).f64(4).is_err());
}
