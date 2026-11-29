// SPDX-License-Identifier: GPL-3.0-or-later

//! Golden and independent-fact coverage for the versioned static report.
//!
//! The golden JSON is checked byte for byte. The expected facts beside it come
//! from the fixture generator in `fixtures/pe/delay-imports.py`, its SHA-256
//! measured with `shasum`, and the public PE/x86-64 encodings; they are not
//! read back from the renderer under test.

use xenora_loader::compat_report::{
    COMPAT_REPORT_SCHEMA_VERSION, compat_report_error_json, compat_report_json,
    render_compat_report,
};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ServiceStatus;
use xenora_loader::probe::{ImportedSymbol, probe_pe_bytes};

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/pe/delay-imports.exe");
const DECODER_FIXTURE: &[u8] = include_bytes!("../../../fixtures/pe/com-factory.exe");
const GOLDEN: &str = include_str!("../../../fixtures/golden/compat-report-delay-imports.json");
const REJECTED_GOLDEN: &str = include_str!("../../../fixtures/golden/compat-report-rejected.json");

fn imported(
    dll: &str,
    symbol: &str,
    name: ImportName,
    status: Option<ServiceStatus>,
    supported: bool,
) -> ImportedSymbol {
    ImportedSymbol {
        dll: dll.to_owned(),
        symbol: symbol.to_owned(),
        import_name: name,
        iat_rva: 0x2050,
        category: "Static report coverage",
        is_supported: supported,
        service_status: status,
        canonical_module: None,
        canonical_symbol: None,
    }
}

#[test]
fn golden_report_describes_the_original_delay_import_fixture() {
    assert_eq!(COMPAT_REPORT_SCHEMA_VERSION, 1);
    let json = compat_report_json(FIXTURE).expect("probe the original fixture");
    assert_eq!(json, GOLDEN.trim_end_matches('\n'));

    // delay-imports.py declares 0xC00 bytes, AMD64, base 0x140000000, entry
    // 0x1000, three sections, one ordinary DLL with one named import and one
    // ordinal, two delay DLLs with two named imports and one ordinal, and one
    // block of four relocations (three DIR64 and one ABSOLUTE padding entry).
    for fact in [
        "\"schema_version\":1",
        "\"status\":\"accepted\"",
        "\"size_bytes\":3072",
        "\"sha256\":\"69f29eae2fa6820be875e38fc70860ae564e26264cced9af6202eebe0f353179\"",
        "\"machine\":34404",
        "\"image_base\":\"0x0000000140000000\"",
        "\"entry_rva\":\"0x00001000\"",
        "\"loader_validation\":\"accepted\"",
        "\"name\":\".text\"",
        "\"name\":\".rdata\"",
        "\"name\":\".data\"",
        "\"ordinary\":{\"total\":2,\"by_name\":1,\"by_ordinal\":1,\"implemented\":0,\"partial\":0,\"stub\":0,\"missing\":2,\"unsupported\":0}",
        "\"delayed\":{\"total\":3,\"by_name\":2,\"by_ordinal\":1,\"implemented\":0,\"partial\":0,\"stub\":0,\"missing\":3,\"unsupported\":0}",
        "\"total\":4,\"by_type\":{\"absolute\":1,\"dir64\":3}",
        "\"callback_count\":0",
        "\"decoded\":1,\"dbt_supported\":1,\"dbt_unsupported\":0",
        "\"first_unsupported_static\":null",
    ] {
        assert!(json.contains(fact), "missing independent fact {fact}");
    }
    assert!(json.contains("static potential blockers"), "{json}");
    assert!(json.contains("not observed runtime failures"), "{json}");
    assert!(!json.contains("/private/"), "{json}");
    assert!(!json.contains(env!("CARGO_MANIFEST_DIR")), "{json}");
}

#[test]
fn strict_loader_veto_is_reported_and_unparseable_bytes_are_rejected() {
    // The fixture's final section ends exactly at EOF; removing its last byte
    // leaves the static probe's inventory intact but makes strict validation
    // refuse the image. The report must carry the veto, not hide it.
    let truncated = compat_report_json(&FIXTURE[..FIXTURE.len() - 1]).unwrap();
    assert!(
        truncated.contains("\"loader_validation\":\"rejected\""),
        "{truncated}"
    );
    assert!(
        truncated.contains("\"code\":\"loader_validation_rejected\""),
        "{truncated}"
    );

    let error = compat_report_json(b"not a pe file").unwrap_err();
    let json = compat_report_error_json(&error.to_string());
    assert_eq!(json, REJECTED_GOLDEN.trim_end_matches('\n'));
    assert!(json.contains("\"status\":\"rejected\""), "{json}");
    assert!(
        json.contains("\"code\":\"static_probe_rejected\""),
        "{json}"
    );
}

#[test]
fn import_status_counts_stay_distinct() {
    let mut report = probe_pe_bytes(FIXTURE, &Default::default()).expect("probe fixture");
    report.imports = vec![
        imported(
            "kernel32.dll",
            "GetCurrentProcess",
            ImportName::Name("GetCurrentProcess".into()),
            Some(ServiceStatus::Implemented),
            true,
        ),
        imported(
            "kernel32.dll",
            "GetProcessId",
            ImportName::Name("GetProcessId".into()),
            Some(ServiceStatus::Partial),
            true,
        ),
        imported(
            "kernel32.dll",
            "Stopped",
            ImportName::Name("Stopped".into()),
            Some(ServiceStatus::Stub),
            true,
        ),
        imported(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "CreateThread",
            ImportName::Name("CreateThread".into()),
            None,
            false,
        ),
        imported(
            "fixture-ordinary.dll",
            "Ordinal#3",
            ImportName::Ordinal(3),
            None,
            false,
        ),
    ];
    let json = render_compat_report(&report, true);
    assert!(json.contains(
        "\"ordinary\":{\"total\":5,\"by_name\":4,\"by_ordinal\":1,\"implemented\":1,\"partial\":1,\"stub\":1,\"missing\":1,\"unsupported\":1}"
    ), "{json}");
    assert!(json.contains("\"code\":\"static_import_gap\""), "{json}");
    assert!(json.contains("\"count\":2}"), "{json}");
}

#[test]
fn static_decoder_findings_are_not_claimed_as_runtime_order() {
    let json = compat_report_json(DECODER_FIXTURE).expect("probe original decoder fixture");
    // 0xCC is the single-byte INT3 encoding. It is a decoder limitation here,
    // not evidence that the guest reached or executed that byte.
    assert!(json.contains("\"dbt_unsupported\":1"), "{json}");
    assert!(json.contains("\"rva\":\"0x000016ba\""), "{json}");
    assert!(json.contains("\"mnemonic\":\"int3\""), "{json}");
    assert!(json.contains("\"bytes\":\"cc\""), "{json}");
    assert!(
        json.contains("\"code\":\"static_unsupported_dbt_instruction\""),
        "{json}"
    );
    assert!(json.contains("not observed runtime failures"), "{json}");
}
