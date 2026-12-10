// SPDX-License-Identifier: GPL-3.0-or-later
//! SKYFALL V73 regression tests: generated-source escaping, bounded and
//! precise CSV parsing, and the check-only regeneration mode.

use xenora_import_gen::manifest::ManifestEntry;
use xenora_import_gen::parse::MAX_CSV_BYTES;
use xenora_import_gen::{Classification, Manifest, SymbolDb, check, generate, parse_csv, run};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("xenora-skyfall-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_csv(dir: &std::path::Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_owned()
}

#[test]
fn generated_registrations_escape_untrusted_module_and_symbol_text() {
    let module = r#"evil", "injected\\x.dll"#;
    let manifest = Manifest {
        entries: vec![
            ManifestEntry {
                module: module.to_owned(),
                symbol: "tolower".to_owned(),
                ordinal: None,
                iat_rva: 0x1000,
                classification: Classification::CrtNative {
                    libc_sym: "tolower",
                    note: "first line\nsecond injected line",
                },
            },
            ManifestEntry {
                module: module.to_owned(),
                symbol: "CreateThing".to_owned(),
                ordinal: None,
                iat_rva: 0x1008,
                classification: Classification::Win32Stub {
                    return_zero: false,
                    note: "stub\nnote",
                },
            },
        ],
    };
    let files = generate(&manifest, &SymbolDb::builtin());
    let escaped = format!("{module:?}");
    assert!(
        files.crt_rs.contains(&escaped),
        "CRT registration must carry the escaped module literal:\n{}",
        files.crt_rs
    );
    assert!(files.stubs_rs.contains(&escaped));
    assert!(
        !files.crt_rs.contains(&format!("\"{module}\"")),
        "raw unescaped module text must never reach generated Rust"
    );
    assert!(
        !files.crt_rs.contains("\nsecond injected line\n"),
        "a newline in a note must not escape its comment"
    );
    assert!(
        !files.stubs_rs.contains("\nnote\n"),
        "a newline in a stub note must not escape its comment"
    );
    assert!(
        files.crt_rs.contains("to_ascii_lowercase"),
        "the CrtNative dispatch body must survive escaping changes"
    );
}

#[test]
fn generated_abs_dispatch_cannot_panic_on_int_min() {
    let manifest = Manifest {
        entries: vec![ManifestEntry {
            module: "api-ms-win-crt-math-l1-1-0.dll".to_owned(),
            symbol: "abs".to_owned(),
            ordinal: None,
            iat_rva: 0x1000,
            classification: Classification::CrtNative {
                libc_sym: "abs",
                note: "abs",
            },
        }],
    };
    let files = generate(&manifest, &SymbolDb::builtin());
    assert!(
        files.crt_rs.contains("x.wrapping_abs()"),
        "guest INT_MIN must not panic the host handler"
    );
    assert!(!files.crt_rs.contains("x.abs()"));
}

#[test]
fn csv_parser_rejects_malformed_rows_with_line_numbers() {
    let dir = temp_dir("malformed");
    let cases: [(&str, &str); 4] = [
        (
            "one column",
            "module,symbol_or_ordinal,iat_rva\n\"only-module\"\n",
        ),
        (
            "bad rva",
            "module,symbol_or_ordinal,iat_rva\n\"m.dll\",\"f\",0xZZ\n",
        ),
        (
            "empty symbol",
            "module,symbol_or_ordinal,iat_rva\n\"m.dll\",\"\",0x10\n",
        ),
        (
            "bad kind",
            "module,symbol_or_ordinal,iat_rva,import_kind\n\"m.dll\",\"f\",0x10,other\n",
        ),
    ];
    for (tag, content) in cases {
        let path = write_csv(&dir, &format!("{tag}.csv"), content);
        let error = parse_csv(&path).expect_err(tag);
        assert!(error.contains(":2:"), "{tag}: {error}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn csv_parser_accepts_bom_and_uppercase_hex_prefix() {
    let dir = temp_dir("bom");
    let path = write_csv(
        &dir,
        "bom.csv",
        "\u{feff}module,symbol_or_ordinal,iat_rva\n\"m.dll\",\"f\",0XAB\n",
    );
    let records = parse_csv(&path).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].iat_rva, 0xab);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn csv_parser_enforces_the_input_size_bound() {
    let dir = temp_dir("oversized");
    let path = dir.join("big.csv");
    let mut content = vec![b'a'; MAX_CSV_BYTES + 1];
    let header = b"module,symbol_or_ordinal,iat_rva\n\"m.dll\",\"f\",0x1\n";
    content[..header.len()].copy_from_slice(header);
    std::fs::write(&path, content).unwrap();
    let error = parse_csv(path.to_str().unwrap()).expect_err("oversized input must be rejected");
    assert!(error.contains("bound"), "{error}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_mode_detects_stale_outputs_without_writing() {
    let dir = temp_dir("check");
    let csv = write_csv(
        &dir,
        "imports.csv",
        "module,symbol_or_ordinal,iat_rva\n\"api-ms-win-crt-string-l1-1-0.dll\",\"tolower\",0x1000\n",
    );
    let out = dir.join("out");
    let out_str = out.to_str().unwrap();
    assert_eq!(
        check(&csv, out_str).unwrap().len(),
        5,
        "missing outputs are stale (four generated sources plus the manifest CSV)"
    );
    run(&csv, out_str).unwrap();
    assert!(check(&csv, out_str).unwrap().is_empty());
    std::fs::write(out.join("generated_crt.rs"), "// tampered\n").unwrap();
    assert_eq!(check(&csv, out_str).unwrap(), ["generated_crt.rs"]);
    assert_eq!(
        std::fs::read_to_string(out.join("generated_crt.rs")).unwrap(),
        "// tampered\n",
        "check mode must not overwrite user files"
    );
    // IRONHEART V1: a stale manifest CSV alone must also fail check mode.
    run(&csv, out_str).unwrap();
    std::fs::write(out.join("generated_manifest.csv"), "stale\n").unwrap();
    assert_eq!(check(&csv, out_str).unwrap(), ["generated_manifest.csv"]);
    std::fs::remove_dir_all(dir).unwrap();
}
