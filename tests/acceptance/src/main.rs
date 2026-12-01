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
use xenora_acceptance::{
    backend, bench, concurrency, cpu, interactive, lifecycle, modules, reliability, seam,
};
use xenora_xtre::GraphicsBackend;

const USAGE: &str = "usage: xenora-acceptance <v1|v2|v3|v4|v5|v6|v7> [--report FILE]
       [--pe-session BINARY] [--iterations N]
   or: xenora-acceptance v8 [--report FILE] [--quick]";

fn main() -> ExitCode {
    let mut arguments = std::env::args().skip(1);
    let milestone = arguments.next().unwrap_or_default();
    if milestone == "v8" || milestone == "v8-group" {
        return performance(&milestone, arguments.collect());
    }
    let (mut report, mut pe_session) = (None, None);
    let mut iterations = 50;
    while let Some(flag) = arguments.next() {
        match (flag.as_str(), arguments.next()) {
            ("--report", Some(path)) => report = Some(path),
            ("--pe-session", Some(path)) => pe_session = Some(path),
            ("--iterations", Some(count)) if count.parse::<usize>().is_ok() => {
                iterations = count.parse().expect("checked above");
            }
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let milestone = milestone.as_str();
    let records: Vec<Record> = match milestone {
        "v1" => cpu::run_v1(),
        "v2" => modules::run_v2(),
        "v3" => concurrency::run_v3(),
        "v4" => lifecycle::run_v4(),
        "v7" => {
            let mut records = reliability::run_v7(&reliability::HEADLESS, iterations);
            records.extend(reliability::run_v7(&reliability::METAL, iterations));
            records
        }
        "v6" => {
            let backends = [GraphicsBackend::Reference, GraphicsBackend::Metal];
            let mut records: Vec<Record> = backends
                .into_iter()
                .flat_map(interactive::run_backend)
                .collect();
            if let Some(binary) = &pe_session {
                records.extend(backends.map(|backend| {
                    interactive::check_pe_session(std::path::Path::new(binary), backend)
                }));
            }
            records
        }
        "v5" => [
            Config::Reference,
            Config::MetalHosted,
            Config::MetalTextured,
        ]
        .into_iter()
        .flat_map(scene::run_config)
        .chain(backend::run_backend())
        .chain(seam::run(false))
        .chain(seam::run(true))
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
            let path = std::path::Path::new(&path);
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

/// V8 measures rather than judges, so it has its own records. `v8` runs every
/// group in a child process; `v8-group` is that child.
fn performance(command: &str, arguments: Vec<String>) -> ExitCode {
    let quick = arguments.iter().any(|argument| argument == "--quick");
    let rest: Vec<&str> = arguments
        .iter()
        .map(String::as_str)
        .filter(|&argument| argument != "--quick")
        .collect();
    let report = match (command, rest.as_slice()) {
        ("v8", ["--report", path]) => Some(*path),
        _ => None,
    };
    let lines = match (command, rest.as_slice()) {
        ("v8-group", [group]) => bench::group_lines(group, quick).ok_or_else(|| USAGE.into()),
        ("v8", [] | ["--report", _]) => {
            // Debug timings are not performance evidence.
            if cfg!(debug_assertions) && !quick {
                Err("v8 needs a release build: cargo run --release".to_string())
            } else {
                std::env::current_exe()
                    .map_err(|error| error.to_string())
                    .and_then(|binary| {
                        bench::run_isolated(&binary, quick, std::time::Duration::from_secs(600))
                    })
            }
        }
        _ => Err(USAGE.into()),
    };
    let lines = match lines {
        Ok(lines) => lines,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    };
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
    let failed = lines
        .lines()
        .filter(|line| line.contains("\"status\":\"failed\""))
        .count();
    if command == "v8" {
        eprintln!("v8: {} metrics, {failed} failed", lines.lines().count());
    }
    ExitCode::from(u8::from(failed != 0))
}
