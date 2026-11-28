// SPDX-License-Identifier: GPL-3.0-or-later

//! Run `cargo test --locked --target aarch64-apple-darwin -p xenora
//! --test guest_gnu_mutex_contention` on Apple Silicon with native MinGW-w64 GCC.
//! `sh fixtures/pe/gnu-mutex-contention/build.sh OUTPUT` builds both original
//! modes at `-O1` and `-O2` and records the installed libgcc path.
//!
//! GNU `std::mutex` and direct pthread locking run the same thread handoff.
//! The owner stays alive while a worker waits, and the worker sees the new
//! value after unlock. Each thread verifies its own C++ thread-local value.
//! See [C++ mutex requirements] and [thread-local storage duration].
//!
//! [C++ mutex requirements]: https://eel.is/c++draft/thread.mutex.requirements.mutex
//! [thread-local storage duration]: https://eel.is/c++draft/basic.stc.thread

use std::path::Path;
use std::process::{Command, Output};

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};

const CONTROL: &[u8] =
    b"mutex: uncontended published=17\r\ntls: main=17->101 initializations=1\r\n";
const CONTENDED: &[u8] = b"mutex: before=258 after=0 observed=42 published=42\r\n\
tls: main=17->101 worker=29->202 distinct=1 initializations=1/1\r\n";

fn run(image: &Path, unwinder: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .args([
            "run",
            "--experimental",
            "--startup-report",
            "--max-steps",
            "1000000",
            "--wall-seconds",
            "8",
            "--pe",
        ])
        .arg(image);
    if let Some(unwinder) = unwinder {
        command.arg("--package").arg(unwinder);
    }
    command.output().expect("run the original mutex guest")
}

fn assert_success(output: Output, expected: &[u8], name: &str) {
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{name}: {diagnostics}");
    assert_eq!(output.stdout, expected, "{name}: {diagnostics}");
    assert!(diagnostics.contains(r#""last_completed_stage":"entry_returned""#));
    assert!(diagnostics.contains(r#""kind":"guest_exit","guest_status":0"#));
}

fn assert_imports_and_tls(out: &Path, name: &str, image: &Path) {
    let bytes = std::fs::read(image).unwrap_or_else(|error| panic!("{name}: {error}"));
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect the built guest");
    assert_eq!(probe.import_error, None, "{name}");
    for (module, symbol) in [
        ("libwinpthread-1.dll", "pthread_mutex_lock"),
        ("libwinpthread-1.dll", "pthread_mutex_unlock"),
        ("libgcc_s_seh-1.dll", "__emutls_get_address"),
    ] {
        assert!(
            probe.imports.iter().any(|import| {
                import.dll.eq_ignore_ascii_case(module) && import.symbol == symbol
            }),
            "{name}: missing import {module}!{symbol}"
        );
    }
    let symbols = std::fs::read_to_string(out.join(format!("{name}.symbols")))
        .expect("read the compiler's TLS symbols");
    for symbol in ["__emutls_v._ZL5value", "__emutls_v.__tls_guard"] {
        assert!(
            symbols
                .lines()
                .any(|line| line.split_whitespace().last() == Some(symbol)),
            "{name}: missing TLS symbol {symbol}"
        );
    }
}

#[test]
fn hosted_gnu_mutex_handoff_keeps_thread_local_state() {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("gnu-mutex-contention-{}", std::process::id()));
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/gnu-mutex-contention/build.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&out)
        .output()
        .expect("build original guests");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let runtime = std::fs::read_to_string(out.join("unwinder-path.txt"))
        .expect("read the installed GNU unwinder path");
    let unwinder = Path::new(runtime.trim_end_matches(['\r', '\n']));

    for optimization in ["O1", "O2"] {
        for (provider, dependency) in [("pthread", None), ("standard", Some(unwinder))] {
            for (case, expected) in [("control", CONTROL), ("contended", CONTENDED)] {
                let name = format!("{provider}-{case}-{optimization}");
                let image = out.join(format!("{name}.exe"));
                assert_imports_and_tls(&out, &name, &image);
                assert_success(run(&image, dependency), expected, &name);
            }
        }
        let name = format!("standard-contended-{optimization}");
        let image = out.join(format!("{name}.exe"));
        let missing = run(&image, None);
        let diagnostics = String::from_utf8_lossy(&missing.stderr);
        assert_eq!(missing.status.code(), Some(125), "{name}: {diagnostics}");
        assert!(missing.stdout.is_empty(), "{name}");
        assert!(
            diagnostics
                .contains("unresolved import dependency: libgcc_s_seh-1.dll!_GCC_specific_handler")
        );
        assert!(diagnostics.contains(r#""last_completed_stage":"relocated""#));
        assert!(!diagnostics.contains(r#""stage":"entry_started""#));
        assert_success(run(&image, Some(unwinder)), CONTENDED, &name);
    }
}
