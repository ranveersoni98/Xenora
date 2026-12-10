#[test]
fn an_unresolved_import_leaves_every_slot_unbound() {
    let image = build(&[
        ("kernel32.dll", Symbol::Name("GetLastError")),
        ("kernel32.dll", Symbol::Name("NoSuchFunction")),
    ]);
    let (mut registry, _) = standard(0);
    let (result, memory) = bind(&mut registry, &image);
    let expected = ImportError::UnresolvedImport {
        module: "kernel32.dll".into(),
        symbol: "NoSuchFunction".into(),
    };
    assert_eq!(result, Err(expected));
    for slot in &image.slots {
        let file = IDATA_RAW + (slot - IDATA_RVA) as usize;
        let original = u64::from_le_bytes(image.bytes[file..file + 8].try_into().unwrap());
        assert_eq!(memory.read_u64(BASE + u64::from(*slot)).unwrap(), original);
    }
}

#[test]
fn aliases_share_a_trampoline_and_ordinals_bind_only_ordinals() {
    let (mut registry, _) = standard(0);
    registry
        .try_register(
            "o.dll",
            ImportName::Ordinal(7),
            ServiceStatus::Partial,
            std::sync::Arc::new(|_, _, _| Ok(77)),
        )
        .unwrap();
    let image = build(&[
        ("KERNEL32.dll", Symbol::Name("GetLastError")),
        (
            "API-MS-Win-Core-ErrorHandling-L1-1-0.dll",
            Symbol::Name("GetLastError"),
        ),
        ("O.DLL", Symbol::Ordinal(7)),
    ]);
    let (result, memory) = bind(&mut registry, &image);
    assert_eq!(result, Ok(3));
    let slot = |index: usize| {
        memory
            .read_u64(BASE + u64::from(image.slots[index]))
            .unwrap()
    };
    assert_eq!(slot(0), slot(1));
    assert_ne!(slot(0), slot(2));
    for symbol in [Symbol::Name("Ordinal#7"), Symbol::Ordinal(8)] {
        let (result, _) = bind(&mut registry, &build(&[("o.dll", symbol)]));
        assert!(
            matches!(result, Err(ImportError::UnresolvedImport { .. })),
            "{result:?}"
        );
    }
}
