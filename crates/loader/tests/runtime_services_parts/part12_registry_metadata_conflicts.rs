#[test]
fn candidate_string_api_set_imports_resolve_to_existing_handlers() {
    let (registry, _) = standard(0);

    for symbol in ["_stricmp", "_strnicmp", "strcspn", "strpbrk", "strtok"] {
        let canonical = registry.resolve("ucrtbase.dll", &named(symbol)).unwrap();
        let api_set = registry
            .resolve("api-ms-win-crt-string-l1-1-0.dll", &named(symbol))
            .unwrap();
        assert!(std::ptr::eq(api_set, canonical), "{symbol}");
    }

    let canonical = registry
        .resolve("kernel32.dll", &named("lstrcmpW"))
        .unwrap();
    let api_set = registry
        .resolve(
            "api-ms-win-core-string-obsolete-l1-1-0.dll",
            &named("lstrcmpW"),
        )
        .unwrap();
    assert!(std::ptr::eq(api_set, canonical));
}

#[test]
fn generated_metadata_matches_the_live_registry() {
    let (registry, _) = standard(0);
    for service in &SERVICES {
        let descriptor = registry
            .resolve(service.library, &named(service.symbol))
            .unwrap();
        assert_eq!(descriptor.status, service.status, "{}", service.symbol);
        assert!(!service.tests.is_empty());
        for alias in service.aliases {
            let upper = alias.to_ascii_uppercase();
            let aliased = registry.resolve(&upper, &named(service.symbol)).unwrap();
            assert!(
                std::ptr::eq(aliased, descriptor),
                "{alias}!{}",
                service.symbol
            );
        }
        // Symbol names are exact, and unlisted API sets do not resolve.
        assert!(
            registry
                .resolve(
                    service.library,
                    &named(&service.symbol.to_ascii_uppercase())
                )
                .is_none()
                || service.symbol == service.symbol.to_ascii_uppercase()
        );
        if !service.aliases.contains(&"api-ms-win-core-file-l2-1-0.dll") {
            assert!(
                registry
                    .resolve("api-ms-win-core-file-l2-1-0.dll", &named(service.symbol))
                    .is_none()
            );
        }
        assert!(
            registry
                .resolve(
                    "api-ms-win-core-unlisted-l1-1-0.dll",
                    &named(service.symbol)
                )
                .is_none()
        );
    }
}

#[test]
fn conflicting_or_invalid_registrations_are_refused() {
    let handler =
        || std::sync::Arc::new(|_: &Win64Args, _: &mut CpuState, _: &mut GuestMemory| Ok(0));
    let mut registry = ImportRegistry::new();
    let mut add = |module: &str, name: ImportName| {
        registry.try_register(module, name, ServiceStatus::Stub, handler())
    };
    assert_eq!(add("a.dll", named("F")), Ok(()));
    assert_eq!(
        add("a.dll", named("f")),
        Ok(()),
        "symbols are case-sensitive"
    );
    assert_eq!(add("b.dll", named("F")), Ok(()));
    assert!(matches!(
        add("A.DLL", named("F")),
        Err(RegistryError::Duplicate { .. })
    ));
    assert_eq!(add("a.dll", ImportName::Ordinal(7)), Ok(()));
    assert!(matches!(
        add("a.dll", ImportName::Ordinal(7)),
        Err(RegistryError::Duplicate { .. })
    ));
    assert_eq!(
        add("a.dll", named("Ordinal#7")),
        Ok(()),
        "a name is never an ordinal"
    );
    for (module, symbol) in [("", "F"), ("a.dll", ""), ("a b.dll", "F"), ("a.dll", "F\n")] {
        assert!(matches!(
            add(module, named(symbol)),
            Err(RegistryError::InvalidName { .. })
        ));
    }
    assert_eq!(registry.try_alias("set.dll", "a.dll", "F"), Ok(()));
    assert_eq!(
        registry.try_alias("set.dll", "a.dll", "F"),
        Ok(()),
        "repeating is harmless"
    );
    assert!(matches!(
        registry.try_alias("set.dll", "b.dll", "F"),
        Err(RegistryError::Duplicate { .. })
    ));
    assert!(matches!(
        registry.try_alias("b.dll", "a.dll", "F"),
        Err(RegistryError::Duplicate { .. })
    ));
    assert!(matches!(
        registry.try_alias("x.dll", "a.dll", "G"),
        Err(RegistryError::UnknownTarget { .. })
    ));
}

#[test]
#[should_panic(expected = "kernel32.dll!CloseHandle is already registered")]
fn a_host_module_cannot_replace_a_standard_service() {
    let (mut registry, _) = standard(0);
    registry.register("KERNEL32.dll", "CloseHandle", |_, _, _| Ok(1));
}
