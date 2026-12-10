#[test]
fn crt_rounding_services_resolve_as_the_direct_ucrt_imports() {
    let (registry, _) = standard(0);
    for symbol in ["fegetround", "fesetround"] {
        let name = ImportName::Name(symbol.into());
        let service = registry
            .resolve("api-ms-win-crt-runtime-l1-1-0.dll", &name)
            .unwrap_or_else(|| panic!("api-ms-win-crt-runtime-l1-1-0.dll!{symbol}"));
        let canonical = registry.resolve("ucrtbase.dll", &name).unwrap();
        assert!(std::ptr::eq(service, canonical), "{symbol}");
        assert_eq!(service.status, ServiceStatus::Partial, "{symbol}");
    }
}

#[test]
fn crt_rounding_services_translate_modes_to_the_real_guest_mxcsr() {
    const ROUNDING_CONTROL: u32 = 0x6000;
    let (registry, _) = standard(0);
    let mut memory = GuestMemory::new();
    let mut cpu = CpuState::default();
    let mut call = |symbol, cpu: &mut CpuState, argument| {
        call_rounding_service(&registry, symbol, cpu, &mut memory, argument)
    };

    assert_eq!(call("fegetround", &mut cpu, 0), 0);
    // Every exception mask, flag, DAZ and FTZ bit is outside the two-bit
    // rounding control and must survive a mode change.
    let environment = 0x1f80 | 0x7f | 0x8000;
    for (mode, control) in [
        (0x000_u32, 0),
        (0x100, 1 << 13),
        (0x200, 2 << 13),
        (0x300, 3 << 13),
    ] {
        cpu.mxcsr.0 = environment;
        // Bits above a Win64 int argument are not part of it.
        assert_eq!(call("fesetround", &mut cpu, u64::from(mode) | JUNK_HIGH), 0);
        assert_eq!(cpu.mxcsr.0 & ROUNDING_CONTROL, control);
        assert_eq!(cpu.mxcsr.0 & !ROUNDING_CONTROL, environment);
        assert_eq!(call("fegetround", &mut cpu, 0), u64::from(mode));
    }

    // A direct architectural write, not a service-private shadow copy,
    // determines what the query answers.
    cpu.mxcsr.0 = environment | (2 << 13);
    assert_eq!(call("fegetround", &mut cpu, 0), 0x200);

    cpu.mxcsr.0 = environment | (1 << 13);
    let before = cpu.mxcsr.0;
    for invalid in [
        -1_i32 as u32,
        1,
        0x0ff,
        0x101,
        0x201,
        0x301,
        0x400,
        0x1000,
        0x10000,
        0x7fff_ffff,
    ] {
        assert_ne!(
            call("fesetround", &mut cpu, u64::from(invalid) | JUNK_HIGH),
            0,
            "{invalid:#x}"
        );
        assert_eq!(cpu.mxcsr.0, before, "{invalid:#x}");
        assert_eq!(call("fegetround", &mut cpu, 0), 0x100, "{invalid:#x}");
    }

    // The environment lives in the thread's CPU state. Changing one state
    // does not make a fresh state start anywhere but the architectural reset.
    assert_eq!(call("fegetround", &mut cpu, 0), 0x100);
    let mut fresh = CpuState::default();
    assert_eq!(call("fegetround", &mut fresh, 0), 0);
}

/// `WerRegisterFile` (werapi.h) returns `S_OK` for files the synthetic guest
/// registers. The registration is forgotten because Xenora has no host WER
/// integration. The canonical and API-set names share this partial service.
#[test]
fn wer_register_file_accepts_and_forgets_the_registration() {
    let mut guest = Guest::new();
    let path = place_wide(&mut guest, SCRATCH, r"C:\xenora\report.txt");
    // WerRegFileTypeUserDocument (1), WerRegFileTypeOther (2), and
    // WER_FILE_DELETE_WHEN_DONE (1).
    for (kind, flags) in [(1, 0), (2, 1)] {
        assert_eq!(
            guest.call("WerRegisterFile", &[path, kind, flags]),
            0,
            "{kind} {flags}"
        );
    }
    let (registry, _) = standard(0);
    let canonical = registry
        .resolve("kernel32.dll", &named("WerRegisterFile"))
        .unwrap();
    let api_set = registry
        .resolve(
            "api-ms-win-core-windowserrorreporting-l1-1-0.dll",
            &named("WerRegisterFile"),
        )
        .unwrap();
    assert!(std::ptr::eq(api_set, canonical));
    assert_eq!(canonical.status, ServiceStatus::Partial);
}

/// `__C_specific_handler` (a partial service) resolves by the module and
/// symbol pairs a program built with mingw-w64 14.0.0 (UCRT) imports it by.
#[test]
fn memory_and_exception_services_bind_and_are_declared() {
    let (registry, _) = standard(0);
    let named = |name: &str| ImportName::Name(name.to_owned());
    for (module, symbol, canonical) in [
        ("KERNEL32.dll", "VirtualProtect", "kernel32.dll"),
        ("KERNEL32.dll", "VirtualQuery", "kernel32.dll"),
        (
            "api-ms-win-core-memory-l1-1-0.dll",
            "VirtualProtect",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-memory-l1-1-0.dll",
            "VirtualQuery",
            "kernel32.dll",
        ),
    ] {
        let service = registry
            .resolve(module, &named(symbol))
            .unwrap_or_else(|| panic!("{module}!{symbol}"));
        let target = registry.resolve(canonical, &named(symbol)).unwrap();
        assert!(std::ptr::eq(service, target), "{module}!{symbol}");
        assert_eq!(service.status, ServiceStatus::Partial, "{symbol}");
    }
    let handler = registry
        .resolve(
            "api-ms-win-crt-private-l1-1-0.dll",
            &named("__C_specific_handler"),
        )
        .expect("api-ms-win-crt-private-l1-1-0.dll!__C_specific_handler");
    let canonical = registry
        .resolve("ucrtbase.dll", &named("__C_specific_handler"))
        .unwrap();
    assert!(std::ptr::eq(handler, canonical));
    assert_eq!(handler.status, ServiceStatus::Partial);
    for (module, symbol) in [
        ("api-ms-win-crt-private-l1-1-0.dll", "VirtualProtect"),
        ("api-ms-win-core-memory-l1-1-0.dll", "__C_specific_handler"),
        ("kernel32.dll", "__C_specific_handler"),
    ] {
        assert!(
            registry.resolve(module, &named(symbol)).is_none(),
            "{module}!{symbol}"
        );
    }
    for service in SERVICES
        .iter()
        .filter(|service| service.status == ServiceStatus::Stub)
    {
        assert!(
            !service.failure.is_empty() && !service.tests.is_empty(),
            "stub {} must declare a bounded non-trapping failure contract and test",
            service.symbol
        );
    }
}

#[test]
fn floating_arguments_and_results_use_xmm_registers() {
    let mut guest = Guest::new();
    let mut float = |symbol: &str, bits: u64| {
        // Only the low lane is the argument, and RCX must be ignored.
        guest.xmm[0] = 0xFFFF_FFFF_FFFF_FFFF << 64 | u128::from(bits);
        let (cpu, exit) = guest.run(symbol, &[0x4022_0000_0000_0000]);
        assert_eq!(exit, ExitReason::Halt);
        cpu.xmm[0]
    };
    assert_eq!(
        float("sqrt", 0x4030_0000_0000_0000) as u64,
        0x4010_0000_0000_0000
    ); // 16 -> 4
    assert_eq!(
        float("sqrt", 0x4000_0000_0000_0000) as u64,
        0x3FF6_A09E_667F_3BCD
    ); // sqrt 2
    assert_eq!(
        float("sqrt", 0x8000_0000_0000_0000) as u64,
        0x8000_0000_0000_0000
    ); // -0
    assert_eq!(
        float("sqrt", 0x7FF0_0000_0000_0000) as u64,
        0x7FF0_0000_0000_0000
    );
    let nan = float("sqrt", 0xBFF0_0000_0000_0000) as u64;
    assert!(f64::from_bits(nan).is_nan());
    assert_eq!(
        float("fabs", 0xC004_0000_0000_0000) as u64,
        0x4004_0000_0000_0000
    ); // -2.5
    assert_eq!(float("fabs", 0x8000_0000_0000_0000) as u64, 0);
    let garbage = 0xDEAD_BEEF_0000_0000;
    assert_eq!(float("sqrtf", garbage | 0x4110_0000) as u32, 0x4040_0000); // 9 -> 3
    assert_eq!(float("fabsf", garbage | 0xBF80_0000) as u32, 0x3F80_0000); // -1
}
