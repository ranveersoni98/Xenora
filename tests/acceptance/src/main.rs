// SPDX-License-Identifier: GPL-3.0-or-later

//! Run vertical acceptance milestones and write their evidence as JSON lines.
//!
//! ```sh
//! cargo run --release -p xenora-acceptance -- v1 --report artifacts/acceptance/v1.jsonl
//! ```
//!
//! Exit status is 0 when every record passed, 1 when any failed and 2 for a
//! command line the runner does not accept.

use std::io::Write as _;
use std::process::ExitCode;

use xenora_acceptance::record::{Environment, Record, Status};
use xenora_acceptance::scene::{self, Config};
use xenora_acceptance::{backend, concurrency, cpu, lifecycle, modules};

const USAGE: &str = "usage: xenora-acceptance <v1|v2|v3|v4|v5> [--report FILE]";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let (milestone, report) = match arguments.as_slice() {
        [milestone] => (milestone.as_str(), None),
        [milestone, flag, path] if flag == "--report" => (milestone.as_str(), Some(path)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let records: Vec<Record> = match milestone {
        "v1" => cpu::run_v1(),
        "v2" => modules::run_v2(),
        "v3" => concurrency::run_v3(),
        "v4" => lifecycle::run_v4(),
        "v5" => [
            Config::Reference,
            Config::MetalHosted,
            Config::MetalTextured,
        ]
        .into_iter()
        .flat_map(scene::run_config)
        .chain(backend::run_backend())
        .collect(),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let environment = Environment::detect();
    let lines: String = records
        .iter()
        .map(|record| record.to_json(&environment) + "\n")
        .collect();
    let written = match report {
        Some(path) => {
            let path = std::path::Path::new(path);
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(path, &lines))
        }
        None => std::io::stdout().write_all(lines.as_bytes()),
    };
    if let Err(error) = written {
        eprintln!("could not write the report: {error}");
        return ExitCode::from(2);
    }
    let count = |status| records.iter().filter(|r| r.status() == status).count();
    let failed = count(Status::Fail) + count(Status::Resolved);
    eprintln!(
        "{milestone}: {} records, {} passed, {} blocked, {failed} failed",
        records.len(),
        count(Status::Pass),
        count(Status::Blocked)
    );
    ExitCode::from(u8::from(failed != 0))
}
