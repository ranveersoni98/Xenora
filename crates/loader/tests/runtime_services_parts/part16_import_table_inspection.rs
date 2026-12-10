#[test]
fn malformed_import_tables_are_reported_and_never_bound() {
    let base = || {
        build(&[
            ("kernel32.dll", Symbol::Name("GetLastError")),
            ("kernel32.dll", Symbol::Name("CloseHandle")),
        ])
    };
    let end = IDATA_RVA + IDATA_LEN as u32;
    let second = IDATA_RAW + 20;
    type Damage = fn(&mut Image, usize, u32);
    type Expected = fn(&ImportTableError) -> bool;
    // (damage to the second descriptor, expected error)
    let cases: &[(&str, Damage, Expected)] = &[
        (
            "name runs off the section (issue #270)",
            |image, second, end| {
                let lookup = u32_at(image, second);
                image.bytes[file(lookup)..file(lookup) + 8]
                    .copy_from_slice(&u64::from(end - 6).to_le_bytes());
                let at = file(end - 4);
                image.bytes[at..at + 4].copy_from_slice(b"Name");
            },
            |error| matches!(error, ImportTableError::MalformedName { .. }),
        ),
        (
            "name pointer at the last byte",
            |image, second, end| {
                let lookup = u32_at(image, second);
                image.bytes[file(lookup)..file(lookup) + 8]
                    .copy_from_slice(&u64::from(end - 1).to_le_bytes());
            },
            |error| matches!(error, ImportTableError::MalformedName { .. }),
        ),
        (
            "empty name",
            |image, second, _| {
                let lookup = u32_at(image, second);
                let hint = u32_at(image, file(lookup));
                image.bytes[file(hint) + 2] = 0;
            },
            |error| matches!(error, ImportTableError::MalformedName { .. }),
        ),
        (
            "non-ASCII name",
            |image, second, _| {
                let lookup = u32_at(image, second);
                let hint = u32_at(image, file(lookup));
                image.bytes[file(hint) + 4] = 0xC3;
            },
            |error| matches!(error, ImportTableError::MalformedName { .. }),
        ),
        (
            "module name outside every section",
            |image, second, _| {
                image.bytes[second + 12..second + 16].copy_from_slice(&0x7000_0000u32.to_le_bytes())
            },
            |error| matches!(error, ImportTableError::MalformedName { .. }),
        ),
        (
            "lookup table outside every section",
            |image, second, _| {
                image.bytes[second..second + 4].copy_from_slice(&u32::MAX.to_le_bytes())
            },
            |error| matches!(error, ImportTableError::OutOfBounds { .. }),
        ),
        (
            "reserved bits in a name entry",
            |image, second, _| {
                let lookup = u32_at(image, second);
                image.bytes[file(lookup) + 5] = 1;
            },
            |error| matches!(error, ImportTableError::ReservedBits { .. }),
        ),
        (
            "bit 31 in a name entry",
            |image, second, _| {
                let lookup = u32_at(image, second);
                image.bytes[file(lookup) + 3] |= 0x80;
            },
            |error| matches!(error, ImportTableError::ReservedBits { .. }),
        ),
        (
            "name continues in bytes after the section",
            |image, second, end| {
                let lookup = u32_at(image, second);
                image.bytes[file(lookup)..file(lookup) + 8]
                    .copy_from_slice(&u64::from(end - 6).to_le_bytes());
                let at = file(end - 4);
                image.bytes[at..at + 4].copy_from_slice(b"Name");
                image.bytes.extend_from_slice(b"Tail\0");
            },
            |error| matches!(error, ImportTableError::MalformedName { .. }),
        ),
        (
            "reserved bits in an ordinal entry",
            |image, second, _| {
                let lookup = u32_at(image, second);
                image.bytes[file(lookup)..file(lookup) + 8]
                    .copy_from_slice(&(1u64 << 63 | 0x1_0000).to_le_bytes());
            },
            |error| matches!(error, ImportTableError::ReservedBits { .. }),
        ),
    ];
    for (what, damage, expected) in cases {
        let mut image = base();
        damage(&mut image, second, end);
        let (mut registry, _) = standard(0);
        let (result, _) = bind(&mut registry, &image);
        match &result {
            Err(ImportError::Table(error)) => assert!(expected(error), "{what}: {error:?}"),
            other => panic!("{what}: {other:?}"),
        }
        let report = inspect(&image);
        assert_eq!(
            report.import_error.map(ImportError::Table),
            result.err(),
            "{what}"
        );
        assert_eq!(
            report.imports.len(),
            1,
            "{what}: the first import is still listed"
        );
        assert_eq!(report.imports[0].symbol, "GetLastError");
    }
}

#[test]
fn endless_tables_are_bounded() {
    // A descriptor at 0, a module name at 0x40, a hint and name at 0x60 and a
    // lookup entry at 0x80. The mapping repeats one structure without end.
    let mut bytes = vec![0u8; 0x88];
    bytes[0..4].copy_from_slice(&0x80u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&0x40u32.to_le_bytes());
    bytes[16..20].copy_from_slice(&0x80u32.to_le_bytes());
    bytes[0x40..0x46].copy_from_slice(b"m.dll\0");
    bytes[0x62..0x64].copy_from_slice(b"F\0");
    bytes[0x80] = 0x60;

    // Lookup entries repeat from 0x80 on.
    let (entries, error) = parse_imports(&bytes, 0, 20, |rva| {
        let rva = rva as usize;
        Some(if rva < 0x80 { rva } else { 0x80 + rva % 8 })
    });
    assert_eq!(error, Some(ImportTableError::TooManyImports));
    assert_eq!(entries.len(), MAX_IMPORTS);

    // Descriptors repeat from 0x1000 on; each has one symbol.
    bytes.extend([0; 8]);
    let (entries, error) = parse_imports(&bytes, 0x1000, 0x10000, |rva| {
        let rva = rva as usize;
        Some(if rva < 0x1000 {
            rva
        } else {
            (rva - 0x1000) % 20
        })
    });
    assert_eq!(error, Some(ImportTableError::TooManyDescriptors));
    assert_eq!(entries.len(), 1024);
}

#[test]
fn inspection_and_binding_agree_on_damaged_tables() {
    let base = build(&[
        ("kernel32.dll", Symbol::Name("GetLastError")),
        (
            "api-ms-win-core-handle-l1-1-0.dll",
            Symbol::Name("CloseHandle"),
        ),
        ("ucrtbase.dll", Symbol::Name("sqrt")),
        ("o.dll", Symbol::Ordinal(3)),
    ]);
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    };
    let (mut bound, mut malformed, mut unresolved) = (0, 0, 0);
    for _ in 0..6000 {
        let mut image = Image {
            bytes: base.bytes.clone(),
            slots: base.slots.clone(),
        };
        for _ in 0..1 + next() % 3 {
            let at = IDATA_RAW + (next() % 0x220) as usize;
            image.bytes[at] = match next() % 4 {
                0 => 0,
                1 => 0xFF,
                _ => next() as u8,
            };
        }
        let (mut registry, _) = standard(0);
        registry
            .try_register(
                "o.dll",
                ImportName::Ordinal(3),
                ServiceStatus::Stub,
                std::sync::Arc::new(|_, _, _| Ok(0)),
            )
            .unwrap();
        let pe = ParsedPe::parse(&image.bytes).unwrap();
        let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
        let result = registry.bind_imports(&pe, &image.bytes, BASE, &mut memory);
        let report = inspect(&image);
        match result {
            Ok(count) => {
                bound += 1;
                assert_eq!(report.import_error, None);
                assert_eq!(report.imports.len(), count);
            }
            Err(ImportError::Table(error)) => {
                malformed += 1;
                assert_eq!(report.import_error, Some(error));
            }
            Err(ImportError::UnresolvedImport { module, symbol }) => {
                unresolved += 1;
                assert_eq!(report.import_error, None);
                assert!(
                    report
                        .imports
                        .iter()
                        .any(|import| import.dll == module && import.symbol == symbol)
                );
            }
            Err(ImportError::Memory(_)) => {}
        }
    }
    assert!(
        bound > 100 && malformed > 100 && unresolved > 100,
        "{bound} {malformed} {unresolved}"
    );
}

#[test]
fn inspection_reports_exactly_what_binding_resolves() {
    let image = build(&[
        ("KERNEL32.dll", Symbol::Name("GetLastError")),
        ("kernel32.dll", Symbol::Name("getlasterror")),
        (
            "api-ms-win-core-errorhandling-l1-1-0.dll",
            Symbol::Name("SetLastError"),
        ),
        (
            "api-ms-win-core-errorhandling-l1-1-3.dll",
            Symbol::Name("SetLastError"),
        ),
        ("kernel32.dll", Symbol::Ordinal(1)),
    ]);
    let report = inspect(&image);
    let supported: Vec<bool> = report
        .imports
        .iter()
        .map(|import| import.is_supported)
        .collect();
    assert_eq!(supported, [true, false, true, false, false]);
    assert_eq!(
        report.imports[2].canonical_module.as_deref(),
        Some("kernel32.dll")
    );
    assert_eq!(report.imports[4].symbol, "Ordinal#1");
}
