#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn win64_arguments_follow_register_and_stack_layout() {
        let args = Win64Args {
            rcx: 11,
            rdx: 12,
            r8: 13,
            r9: 14,
            rsp: 0x1000,
        };
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 56, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(0x1028, 15).unwrap();
        memory.write_u64(0x1030, 16).unwrap();
        for (index, expected) in (11..=16).enumerate() {
            assert_eq!(args.get(index, &memory), Ok(expected));
        }
        assert_eq!(
            args.get(6, &memory),
            Err(MemoryError::UnmappedAddress(0x1038))
        );
    }

    #[test]
    fn win64_stack_arguments_reject_overflow_in_offsets_and_addresses() {
        let mut args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x1000,
        };
        let memory = GuestMemory::new();
        assert_eq!(args.get(usize::MAX, &memory), Err(MemoryError::Overflow));
        assert_eq!(
            args.get(usize::MAX / 8 + 4, &memory),
            Err(MemoryError::Overflow)
        );
        args.rsp = u64::MAX - 39;
        assert_eq!(args.get(4, &memory), Err(MemoryError::Overflow));
    }

    #[test]
    fn service_status_explicitness_is_tracked_without_changing_the_status() {
        let mut registry = ImportRegistry::new();
        registry.register("kernel32.dll", "Defaulted", |_, _, _| Ok(0));
        let defaulted = registry
            .binding("KERNEL32.DLL", "Defaulted")
            .expect("defaulted service");
        assert_eq!(defaulted.status, ServiceStatus::Implemented);
        assert!(!defaulted.status_explicit);

        registry.set_status("kernel32.dll", "Defaulted", ServiceStatus::Implemented);
        let reviewed = registry
            .binding("kernel32.dll", "Defaulted")
            .expect("reviewed service");
        assert_eq!(reviewed.status, ServiceStatus::Implemented);
        assert!(reviewed.status_explicit);

        registry.register_with_status("kernel32.dll", "Stopped", ServiceStatus::Stub, |_, _, _| {
            Ok(0)
        });
        assert!(
            registry
                .binding("kernel32.dll", "Stopped")
                .expect("explicit service")
                .status_explicit
        );

        registry
            .try_register(
                "xenora.dll",
                ImportName::Name("Direct".to_owned()),
                ServiceStatus::Partial,
                Arc::new(|_, _, _| Ok(0)),
            )
            .expect("direct registration");
        assert!(
            registry
                .binding("xenora.dll", "Direct")
                .expect("try_register service")
                .status_explicit
        );
    }

    #[test]
    fn resolution_keys_cover_canonical_named_and_ordinal_bindings() {
        let mut registry = ImportRegistry::new();
        registry.register("kernel32.dll", "SyntheticExport", |_, _, _| Ok(0));
        registry
            .try_alias(
                "api-ms-win-core-test-l1-1-0.dll",
                "kernel32.dll",
                "SyntheticExport",
            )
            .expect("named alias");
        registry
            .try_ordinal_alias("kernel32.dll", "SyntheticExport", 42)
            .expect("ordinal alias");

        let rows: Vec<(String, String, ImportKind, String, String, ImportKind)> = registry
            .iter_resolution_keys()
            .map(|(module, name, descriptor)| {
                (
                    module.to_owned(),
                    name.to_string(),
                    name.kind(),
                    descriptor.module.clone(),
                    descriptor.symbol.clone(),
                    descriptor.kind,
                )
            })
            .collect();
        assert_eq!(rows.len(), 3);
        for (module, symbol, kind) in [
            ("kernel32.dll", "SyntheticExport", ImportKind::Name),
            (
                "api-ms-win-core-test-l1-1-0.dll",
                "SyntheticExport",
                ImportKind::Name,
            ),
            ("kernel32.dll", "Ordinal#42", ImportKind::Ordinal),
        ] {
            assert!(
                rows.iter().any(|row| {
                    row.0 == module
                        && row.1 == symbol
                        && row.2 == kind
                        && row.3 == "kernel32.dll"
                        && row.4 == "SyntheticExport"
                        && row.5 == ImportKind::Name
                }),
                "missing resolution key {module}!{symbol}"
            );
        }
    }

    #[test]
    fn canonical_identity_distinguishes_a_name_spelled_like_an_ordinal() {
        let mut registry = ImportRegistry::new();
        registry.register("collision.dll", "Ordinal#7", |_, _, _| Ok(1));
        registry
            .try_register(
                "collision.dll",
                ImportName::Ordinal(7),
                ServiceStatus::Partial,
                Arc::new(|_, _, _| Ok(2)),
            )
            .expect("ordinal registration");

        let named = registry
            .resolve("collision.dll", &ImportName::Name("Ordinal#7".into()))
            .expect("named service");
        let ordinal = registry
            .resolve("collision.dll", &ImportName::Ordinal(7))
            .expect("ordinal service");
        assert!(!std::ptr::eq(named, ordinal));
        assert_eq!(named.kind, ImportKind::Name);
        assert_eq!(ordinal.kind, ImportKind::Ordinal);
        assert_eq!(named.symbol, "Ordinal#7");
        assert_eq!(ordinal.symbol, "Ordinal#7");

        let identities: Vec<_> = registry
            .iter_service_descriptors()
            .map(|service| {
                (
                    service.module.as_str(),
                    service.kind,
                    service.symbol.as_str(),
                )
            })
            .collect();
        assert_eq!(
            identities,
            [
                ("collision.dll", ImportKind::Name, "Ordinal#7"),
                ("collision.dll", ImportKind::Ordinal, "Ordinal#7"),
            ]
        );
        let mut resolution_rows: Vec<_> = registry
            .iter_resolution_keys()
            .map(|(module, name, descriptor)| (module.to_owned(), name.clone(), descriptor.kind))
            .collect();
        resolution_rows.sort();
        assert_eq!(
            resolution_rows,
            [
                (
                    "collision.dll".to_owned(),
                    ImportName::Name("Ordinal#7".to_owned()),
                    ImportKind::Name,
                ),
                (
                    "collision.dll".to_owned(),
                    ImportName::Ordinal(7),
                    ImportKind::Ordinal,
                ),
            ]
        );
    }

    #[test]
    fn missing_import_diagnostic_keeps_exact_key_and_kind() {
        let mut registry = ImportRegistry::new();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x2000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        let ordinal = ImportName::Ordinal(42);
        let error = registry
            .bind_slot("absent.dll", &ordinal, 0x2000, &mut memory)
            .unwrap_err();
        // Normal rejection is unchanged.
        assert_eq!(
            error,
            ImportError::UnresolvedImport {
                module: "absent.dll".to_owned(),
                symbol: "Ordinal#42".to_owned(),
            }
        );
        assert_eq!(
            registry.diagnostics(),
            vec![ImportDiagnostic {
                module: "absent.dll".to_owned(),
                symbol: "Ordinal#42".to_owned(),
                kind: ImportKind::Ordinal,
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::Missing,
            }]
        );
        // A named spelling that looks like an ordinal stays a name.
        registry.clear_diagnostics();
        let named = ImportName::Name("Ordinal#42".to_owned());
        let _ = registry
            .bind_slot("absent.dll", &named, 0x2000, &mut memory)
            .unwrap_err();
        assert_eq!(registry.diagnostics()[0].kind, ImportKind::Name);
        assert!(
            registry
                .diagnostics()
                .iter()
                .all(|d| d.image.is_none() && d.iat_rva.is_none())
        );
    }

    #[test]
    fn bind_imports_records_missing_import_with_iat_rva() {
        let bytes = include_bytes!("../../../../fixtures/pe/trusted-runner.exe");
        let pe = ParsedPe::parse(bytes).unwrap();
        let mut memory = pe.load_into_memory(bytes).unwrap().memory;
        let mut registry = ImportRegistry::new();
        let error = registry
            .bind_imports(&pe, bytes, pe.image_base, &mut memory)
            .unwrap_err();
        assert!(matches!(error, ImportError::UnresolvedImport { .. }));
        let missing = registry
            .diagnostics()
            .into_iter()
            .find(|diagnostic| diagnostic.symbol == "fixture_draw")
            .expect("the fixture's unregistered draw import is reported");
        assert_eq!(missing.module.to_ascii_lowercase(), "xenora.dll");
        assert_eq!(missing.kind, ImportKind::Name);
        assert!(missing.iat_rva.is_some());
        assert_eq!(missing.status, ImportDiagnosticStatus::Missing);
        // No successful slot binding is reported for an unresolved image.
        assert!(
            registry
                .diagnostics()
                .iter()
                .all(|d| d.kind == ImportKind::Name)
        );
    }

    #[test]
    fn explicit_unsupported_stub_invocation_is_recorded_without_a_value() {
        let mut registry = ImportRegistry::new();
        registry.register_with_status("trap.dll", "RefuseMe", ServiceStatus::Stub, |_, _, _| {
            Err(ExitReason::IllegalInstruction(0xFE))
        });
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x3000, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(0x3000, 0x4000).unwrap(); // return address
        let slot = 0x3010;
        let binding = registry
            .bind_slot(
                "trap.dll",
                &ImportName::Name("RefuseMe".to_owned()),
                slot,
                &mut memory,
            )
            .unwrap();
        let SlotBinding::Function { trampoline, .. } = binding else {
            panic!("a function stub binds as a function import");
        };
        assert!(registry.diagnostics().is_empty());

        let mut cpu = CpuState::new(trampoline, 0x3000);
        assert_eq!(
            registry.dispatch(trampoline, &mut cpu, &mut memory),
            Err(ExitReason::IllegalInstruction(0xFE))
        );
        assert_eq!(
            registry.diagnostics(),
            vec![ImportDiagnostic {
                module: "trap.dll".to_owned(),
                symbol: "RefuseMe".to_owned(),
                kind: ImportKind::Name,
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::UnsupportedStub,
            }]
        );
        // The handler did not complete: no return address was consumed and no
        // value was fabricated by the diagnostic layer.
        assert_eq!(cpu.get(Register::Rsp), 0x3000);
    }

    /// Every return sentinel sits on one contiguous stride grid below the
    /// trampoline base, and `is_service_trampoline` accepts exactly that
    /// grid: this pins the arithmetic test that replaced the nine-way
    /// comparison chain.
    #[test]
    fn return_sentinels_are_one_stride_grid_and_off_grid_addresses_are_refused() {
        let registry = ImportRegistry::new();
        let sentinels = [
            crate::exceptions::VECTORED_RETURN,
            crate::exceptions::EH3_CATCH,
            crate::exceptions::EH3_RETURN,
            crate::services::threads::THREAD_RETURN,
            crate::tls::TLS_CALLBACK_RETURN,
            crate::exceptions::FILTER_RETURN,
            crate::exceptions::SCOPE_RETURN,
            crate::exceptions::EXCEPTION_RETURN,
            ENTRY_RETURN,
            CALLBACK_RETURN,
        ];
        for (index, &sentinel) in sentinels.iter().enumerate() {
            assert_eq!(
                sentinel,
                crate::exceptions::VECTORED_RETURN + index as u64 * IMPORT_TRAMPOLINE_STRIDE,
                "sentinel {index} left the stride grid"
            );
            assert!(registry.is_service_trampoline(sentinel), "{sentinel:#x}");
        }
        // The grid ends exactly at the trampoline base, which carries no
        // registered service index in an empty registry.
        assert_eq!(
            CALLBACK_RETURN + IMPORT_TRAMPOLINE_STRIDE,
            IMPORT_TRAMPOLINE_BASE_VA
        );
        assert!(!registry.is_service_trampoline(IMPORT_TRAMPOLINE_BASE_VA));
        // Off-grid words are refused, including one just below the grid and
        // one just inside it.
        assert!(
            !registry.is_service_trampoline(
                crate::exceptions::VECTORED_RETURN - IMPORT_TRAMPOLINE_STRIDE
            )
        );
        assert!(!registry.is_service_trampoline(crate::exceptions::EH3_CATCH + 1));
        assert!(!registry.is_service_trampoline(CALLBACK_RETURN - 8));
        assert!(!registry.is_service_trampoline(IMPORT_TRAMPOLINE_BASE_VA + 8));
    }

    /// Manual microbenchmark for the per-call cost of the import registry,
    /// isolated from the DBT: the `is_service_trampoline` check performed at
    /// every block entry (hit and ordinary-guest-code miss), and a full
    /// dispatch of one bound synthetic service whose handler returns a
    /// constant. Run in release on an idle host:
    /// `cargo test --release -p xenora-loader --lib manual_dispatch_timing -- --ignored --nocapture`
    #[test]
    #[ignore = "manual dispatch timing run; release build on an otherwise idle host"]
    fn manual_dispatch_timing() {
        use std::hint::black_box;
        use std::time::Instant;

        const CALLS: usize = 1_000_000;
        const BATCHES: usize = 15;
        const STACK: u64 = 0x1000;
        const RETURN: u64 = 0x2000;

        let mut registry = ImportRegistry::new();
        registry.register("bench.dll", "Constant", |_, _, _| Ok(0x1234));
        let mut memory = GuestMemory::new();
        memory
            .map_region(STACK, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(STACK, RETURN).unwrap();
        let trampoline = registry
            .bind_slot(
                "bench.dll",
                &ImportName::Name("Constant".to_owned()),
                STACK + 8,
                &mut memory,
            )
            .unwrap()
            .address();
        assert!(registry.is_service_trampoline(trampoline));
        assert!(!registry.is_service_trampoline(RETURN));

        let mut cpu = CpuState::new(trampoline, STACK);
        let mut measure = |name: &str, f: &mut dyn FnMut()| {
            let mut samples = Vec::with_capacity(BATCHES);
            for batch in 0..=BATCHES {
                let start = Instant::now();
                for _ in 0..CALLS {
                    f();
                }
                let ns = start.elapsed().as_nanos() as f64 / CALLS as f64;
                if batch > 0 {
                    samples.push(ns);
                }
            }
            samples.sort_by(f64::total_cmp);
            println!(
                "{name}: {:.2} ns/call median, {:.2} min",
                samples[BATCHES / 2],
                samples[0]
            );
        };

        let mut dispatch = || {
            cpu.set(Register::Rsp, STACK);
            cpu.rip = trampoline;
            black_box(registry.dispatch(trampoline, &mut cpu, &mut memory).unwrap());
        };
        measure("dispatch, bound constant service", &mut dispatch);

        let mut hit = || {
            black_box(registry.is_service_trampoline(black_box(trampoline)));
        };
        measure("is_service_trampoline, trampoline hit", &mut hit);

        let mut miss = || {
            black_box(registry.is_service_trampoline(black_box(0x40_1000)));
        };
        measure("is_service_trampoline, ordinary guest code", &mut miss);
    }

    #[test]
    fn park_trace_specs_parse_and_reject() {
        assert_eq!(
            parse_park_trace(Some("0x614f00000"), None, None, None, false),
            Some((Some(0x614f_00000), 4, Vec::new(), None, false))
        );
        assert_eq!(
            parse_park_trace(
                Some("614F00000"),
                Some("3"),
                Some("0x156e04e00, 0x1571c0f10"),
                None,
                false
            ),
            Some((
                Some(0x614f_00000),
                3,
                vec![0x156e04e00, 0x1571c0f10],
                None,
                false
            ))
        );
        assert_eq!(parse_park_trace(None, Some("3"), None, None, false), None);
        assert_eq!(parse_park_trace(Some("not-hex"), None, None, None, false), None);
        assert_eq!(
            parse_park_trace(Some("0x10"), Some("nope"), Some("zz,0x20"), None, false),
            Some((Some(0x10), 4, vec![0x20], None, false))
        );
        // An RCX filter alone traces one handle's calls from any thread.
        assert_eq!(
            parse_park_trace(None, None, None, Some("0x4c0"), false),
            Some((None, 4, Vec::new(), Some(0x4c0), false))
        );
        // `XENORA_PARK_TRACE_ALL=1` traces every wait with no filters.
        assert_eq!(
            parse_park_trace(None, Some("2"), None, None, true),
            Some((None, 2, Vec::new(), None, true))
        );
    }
}

#[cfg(test)]
mod wave78_provider_tests {
    use super::*;

    #[test]
    fn wave78_default_registry_preserves_host_provider() {
        let mut registry = ImportRegistry::new();

        registry.register("xenora_provider_test.dll", "Probe", |_, _, _| Ok(78));

        assert!(registry.has_binding("xenora_provider_test.dll", "Probe"));
    }

    #[test]
    fn wave78_selected_image_rejects_host_registration() {
        let mut registry =
            ImportRegistry::with_image_providers(&["xenora_provider_test.dll"]).unwrap();

        let result = registry.try_register(
            "XENORA_PROVIDER_TEST.DLL",
            ImportName::Name("Probe".to_owned()),
            ServiceStatus::Implemented,
            Arc::new(|_, _, _| Ok(78)),
        );

        assert!(matches!(
            result,
            Err(RegistryError::ImageProviderSelected { .. })
        ));

        assert!(!registry.has_binding("xenora_provider_test.dll", "Probe"));

        assert!(registry.is_image_provider("XENORA_PROVIDER_TEST.DLL"));
    }

    #[test]
    fn wave78_alias_cannot_override_image_provider() {
        let mut registry =
            ImportRegistry::with_image_providers(&["xenora_provider_test.dll"]).unwrap();

        registry.register("xenora_host_test.dll", "Probe", |_, _, _| Ok(78));

        let result =
            registry.try_alias("xenora_provider_test.dll", "xenora_host_test.dll", "Probe");

        assert!(matches!(
            result,
            Err(RegistryError::ImageProviderSelected { .. })
        ));

        assert!(registry.has_binding("xenora_host_test.dll", "Probe"));

        assert!(!registry.has_binding("xenora_provider_test.dll", "Probe"));
    }
}
