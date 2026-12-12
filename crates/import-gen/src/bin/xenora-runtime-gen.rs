// SPDX-License-Identifier: GPL-3.0-or-later

//! Generate the typed runtime adapters and report. Run from the repository root.
//! `--check` regenerates in memory and fails if a committed file differs.

use std::{path::Path, process::ExitCode};
use xenora_import_gen::typed::{generate_report, generate_rust, parse_with_test_suites};

const REGISTRY: &str = "crates/loader/runtime/services.txt";
const RUST: &str = "crates/loader/src/runtime_table.rs";
const REPORT: &str = "docs/runtime/services.md";

fn run(mode: &str, root: &Path) -> Result<String, String> {
    let read =
        |path: &str| std::fs::read_to_string(root.join(path)).map_err(|e| format!("{path}: {e}"));
    // Resolve literal split-suite includes only. Scanning all files in the
    // directory would incorrectly count unreferenced test witnesses.
    let read_suite = |name: &str| -> Result<String, String> {
        let suite = read(&format!("crates/loader/tests/{name}.rs"))?;
        let prefix = format!("include!(\"{name}_parts/");
        let mut witnesses = String::new();
        for line in suite.lines() {
            let Some(part) = line
                .strip_prefix(&prefix)
                .and_then(|line| line.strip_suffix(r#"");"#))
            else {
                continue;
            };
            if !part.ends_with(".rs")
                || !part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.'))
            {
                return Err(format!("invalid test suite part {part:?}"));
            }
            witnesses.push_str(&read(&format!("crates/loader/tests/{name}_parts/{part}"))?);
            witnesses.push('\n');
        }
        witnesses.push_str(&suite);
        Ok(witnesses)
    };
    let services = parse_with_test_suites(
        &read(REGISTRY)?,
        &read_suite("runtime_services")?,
        read_suite,
    )
    .map_err(|e| format!("{REGISTRY}: {e}"))?;
    let outputs = [
        (RUST, generate_rust(&services)),
        (REPORT, generate_report(&services)),
    ];
    for (path, text) in &outputs {
        match mode {
            "generate" => {
                std::fs::write(root.join(path), text).map_err(|e| format!("{path}: {e}"))?
            }
            "--check" if read(path)? != *text => {
                return Err(format!(
                    "{path} is out of date; run xenora-runtime-gen generate"
                ));
            }
            "--check" | "validate" => {}
            _ => return Err("usage: xenora-runtime-gen validate|generate|--check".into()),
        }
    }
    Ok(format!("{} services", services.len()))
}

fn main() -> ExitCode {
    let mode = std::env::args().nth(1).unwrap_or_default();
    match run(&mode, Path::new(".")) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_in_outputs_match_the_authoritative_catalog() {
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        run("--check", &crate_dir.join("../..")).unwrap();
    }
}
