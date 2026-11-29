// SPDX-License-Identifier: GPL-3.0-or-later

//! Versioned, machine-readable static compatibility reports.
//!
//! The report is built only from the existing read-only PE probe and the
//! loader's own validation result. It never executes the file and never starts
//! a second PE parser at a higher layer. Findings describe static potential
//! blockers, not observed runtime failures.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::import_table::ImportName;
use crate::pe::{ParsedPe, PeError};
use crate::probe::{ImportedSymbol, ProbeConfig, ProbeReport, probe_pe_bytes};

/// Current static compatibility report schema.
pub const COMPAT_REPORT_SCHEMA_VERSION: u8 = 1;

/// A short, stable explanation carried in every report.
const INTERPRETATION: &str = "Findings are static potential blockers from read-only inspection, not observed runtime failures. No file bytes were executed.";

fn json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn hex32_json(value: u32) -> String {
    format!("\"0x{value:08x}\"")
}

fn hex64_json(value: u64) -> String {
    format!("\"0x{value:016x}\"")
}

fn relocation_type_name(kind: u8) -> String {
    match kind {
        0 => "absolute".to_owned(),
        10 => "dir64".to_owned(),
        other => format!("type_{other}"),
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Clone, Copy, Default)]
struct ImportCounts {
    total: usize,
    name: usize,
    ordinal: usize,
    implemented: usize,
    partial: usize,
    stub: usize,
    missing: usize,
    unsupported: usize,
}

impl ImportCounts {
    fn from_imports(imports: &[ImportedSymbol]) -> Self {
        let mut counts = Self::default();
        for import in imports {
            counts.total += 1;
            match import.import_name {
                ImportName::Name(_) => counts.name += 1,
                ImportName::Ordinal(_) => counts.ordinal += 1,
            }
            match import.coverage_label() {
                "implemented" => counts.implemented += 1,
                "partial" => counts.partial += 1,
                "stub" => counts.stub += 1,
                "unsupported" => counts.unsupported += 1,
                _ => counts.missing += 1,
            }
        }
        counts
    }

    fn render(&self, out: &mut String) {
        let _ = write!(
            out,
            "{{\"total\":{},\"by_name\":{},\"by_ordinal\":{},\"implemented\":{},\"partial\":{},\"stub\":{},\"missing\":{},\"unsupported\":{}}}",
            self.total,
            self.name,
            self.ordinal,
            self.implemented,
            self.partial,
            self.stub,
            self.missing,
            self.unsupported
        );
    }
}

/// A report for a file that the static probe rejected before it could produce
/// a schema-v1 compatibility record. The result is still machine-readable.
pub fn compat_report_error_json(reason: &str) -> String {
    let mut out = format!(
        "{{\"schema_version\":{COMPAT_REPORT_SCHEMA_VERSION},\"kind\":\"static_compatibility_report\",\"status\":\"rejected\",\"scope\":\"static_only\","
    );
    out.push_str("\"reason\":");
    json_string(&mut out, reason);
    out.push_str(",\"findings\":[{\"code\":\"static_probe_rejected\",\"severity\":\"blocker\",\"scope\":\"static\"}],\"interpretation\":");
    json_string(&mut out, INTERPRETATION);
    out.push('}');
    out
}

/// Build the versioned static report from trusted in-memory PE bytes.
pub fn compat_report_json(bytes: &[u8]) -> Result<String, PeError> {
    let report = probe_pe_bytes(bytes, &ProbeConfig::default())?;
    Ok(render_compat_report(
        &report,
        ParsedPe::parse(bytes).is_ok(),
    ))
}

/// Render a report from an already computed probe result. Kept public so the
/// FFI and CLI adapters share one implementation.
pub fn render_compat_report(report: &ProbeReport, loader_validation: bool) -> String {
    let parsed = &report.parsed;
    let ordinary = ImportCounts::from_imports(&report.imports);
    let delayed = ImportCounts::from_imports(&report.delayed_imports);
    let dbt_unsupported = report
        .instruction_records
        .iter()
        .filter(|record| !record.is_supported_dbt)
        .count();
    let interp_unsupported = report
        .instruction_records
        .iter()
        .filter(|record| !record.is_supported_interp)
        .count();

    let mut out = format!(
        "{{\"schema_version\":{COMPAT_REPORT_SCHEMA_VERSION},\"kind\":\"static_compatibility_report\",\"status\":\"accepted\",\"scope\":\"static_only\",\"file\":"
    );
    let _ = write!(out, "{{\"size_bytes\":{},\"sha256\":", report.file_size);
    json_string(&mut out, &report.sha256);
    out.push_str("},\"image\":{");
    let _ = write!(
        out,
        "\"machine\":{},\"image_base\":{},\"entry_rva\":{},\"size_of_image\":{}",
        parsed.machine,
        hex64_json(parsed.image_base),
        hex32_json(parsed.entry_point_rva),
        hex32_json(parsed.size_of_image)
    );
    out.push_str("},\"loader_validation\":");
    json_string(
        &mut out,
        if loader_validation {
            "accepted"
        } else {
            "rejected"
        },
    );

    out.push_str(",\"sections\":[");
    for (index, section) in parsed.sections.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        json_string(&mut out, &section.name);
        let _ = write!(
            out,
            ",\"rva\":{},\"virtual_size\":{},\"raw_size\":{},\"read\":{},\"write\":{},\"execute\":{}}}",
            hex32_json(section.virtual_address),
            hex32_json(section.virtual_size),
            hex32_json(section.raw_data_size),
            section.permissions.read,
            section.permissions.write,
            section.permissions.execute
        );
    }
    out.push_str("],\"imports\":{\"ordinary\":");
    ordinary.render(&mut out);
    out.push_str(",\"delayed\":");
    delayed.render(&mut out);
    out.push_str(",\"ordinary_table_truncated\":");
    out.push_str(if report.import_error.is_some() {
        "true"
    } else {
        "false"
    });
    out.push_str(",\"delay_table_truncated\":");
    out.push_str(if report.delay_import_error.is_some() {
        "true"
    } else {
        "false"
    });
    out.push_str("},\"relocations\":{");
    let _ = write!(
        out,
        "\"total\":{},\"by_type\":{{",
        report.relocations.total_entries
    );
    for (index, (kind, count)) in report.relocations.type_counts.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        json_string(&mut out, &relocation_type_name(*kind));
        let _ = write!(out, ":{count}");
    }
    let _ = write!(
        out,
        "}}}},\"tls\":{{\"directory_start\":{},\"directory_end\":{},\"index_address\":{},\"callbacks_address\":{},\"zero_fill_size\":{},\"characteristics\":{},\"callback_count\":{}}}",
        hex64_json(report.tls.raw_data_start_va),
        hex64_json(report.tls.raw_data_end_va),
        hex64_json(report.tls.index_address),
        hex64_json(report.tls.callbacks_address),
        report.tls.zero_fill_size,
        report.tls.characteristics,
        report.tls.callback_targets.len()
    );
    let _ = write!(
        out,
        ",\"instructions\":{{\"decoded\":{},\"dbt_supported\":{},\"dbt_unsupported\":{},\"interpreter_supported\":{},\"interpreter_unsupported\":{},\"first_unsupported_static\":",
        report.instruction_records.len(),
        report.instruction_records.len() - dbt_unsupported,
        dbt_unsupported,
        report.instruction_records.len() - interp_unsupported,
        interp_unsupported
    );
    if let Some(first) = &report.first_unsupported_dbt_insn {
        out.push_str("{\"rva\":");
        out.push_str(&hex32_json(first.rva));
        out.push_str(",\"va\":");
        out.push_str(&hex64_json(first.va));
        out.push_str(",\"mnemonic\":");
        json_string(&mut out, &first.mnemonic);
        out.push_str(",\"bytes\":");
        json_string(&mut out, &hex_bytes(&first.bytes));
        out.push('}');
    } else {
        out.push_str("null");
    }
    out.push_str("},\"findings\":[");

    let mut finding_index = 0;
    let mut push_finding = |out: &mut String, body: String| {
        if finding_index != 0 {
            out.push(',');
        }
        finding_index += 1;
        out.push_str(&body);
    };
    if !loader_validation {
        push_finding(
            &mut out,
            "{\"code\":\"loader_validation_rejected\",\"severity\":\"blocker\",\"scope\":\"static\"}".to_owned(),
        );
    }
    if report.import_error.is_some() || report.delay_import_error.is_some() {
        push_finding(
            &mut out,
            "{\"code\":\"static_import_table_truncated\",\"severity\":\"potential_blocker\",\"scope\":\"static\"}".to_owned(),
        );
    }
    let mut gaps: BTreeMap<&str, usize> = BTreeMap::new();
    for import in report.imports.iter().chain(report.delayed_imports.iter()) {
        if !import.is_supported {
            *gaps.entry(import.category).or_default() += 1;
        }
    }
    for (category, count) in gaps {
        let mut finding = String::from(
            "{\"code\":\"static_import_gap\",\"severity\":\"potential_blocker\",\"scope\":\"static\",\"category\":",
        );
        json_string(&mut finding, category);
        let _ = write!(finding, ",\"count\":{count}}}");
        push_finding(&mut out, finding);
    }
    if dbt_unsupported != 0 {
        push_finding(
            &mut out,
            "{\"code\":\"static_unsupported_dbt_instruction\",\"severity\":\"potential_blocker\",\"scope\":\"static\"}".to_owned(),
        );
    }
    out.push_str("],\"interpretation\":");
    json_string(&mut out, INTERPRETATION);
    out.push('}');
    out
}
