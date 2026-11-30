// SPDX-License-Identifier: GPL-3.0-or-later
//! Original Microsoft x64 EH3 scalar guests crossing an EXE, relay DLL and
//! provider DLL. Run `cargo test --locked -p xenora-loader --test
//! guest_msvc_eh3_scalar` on native Apple Silicon.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{ExitReason, ImportRegistry, PackageStartupLayout, run_package_startup};

const ROOT: &str = "msvc-eh3-scalar.exe";
const CONTROL: &str = "msvc-eh3-control.exe";
const RELAY: &str = "xenora_eh3_relay.dll";
const PROVIDER: &str = "xenora_eh3_provider.dll";

fn directory() -> &'static Path {
    static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
    OUTPUT.get_or_init(|| {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("msvc-eh3-scalar-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/msvc-eh3-scalar/build.sh");
        let build = Command::new("sh")
            .arg(&script)
            .arg(&directory)
            .output()
            .expect("run the Microsoft EH3 scalar fixture builder");
        assert!(
            build.status.success(),
            "{} failed:\n{}{}",
            script.display(),
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        directory
    })
}

fn fixture(name: &str) -> Vec<u8> {
    fs::read(directory().join(name)).unwrap_or_else(|error| panic!("read {name}: {error}"))
}

fn services() -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    (state, registry)
}

#[test]
fn scalar_references_ellipsis_and_lock_cleanup_cross_three_images() {
    let root = fixture(ROOT);
    let relay = fixture(RELAY);
    let provider = fixture(PROVIDER);
    let package = [
        PackageModule {
            file_name: ROOT,
            bytes: &root,
        },
        PackageModule {
            file_name: RELAY,
            bytes: &relay,
        },
        PackageModule {
            file_name: PROVIDER,
            bytes: &provider,
        },
    ];
    let (state, registry) = services();
    let result = run_package_startup(
        &package,
        PackageStartupLayout {
            arena: ModuleLayoutArena {
                base: 0x1_0000_0000,
                size: 0x1000_0000,
            },
            stack_top: 0x2_0001_0000,
            thread_tls_base: 0x3_0000_0000,
        },
        0,
        registry,
        20_000_000,
        Some((Arc::clone(&state), 256)),
    )
    .unwrap_or_else(|error| panic!("EH3 scalar package failed: {error}"));
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.open_handle_count(), 0);
    assert_eq!(result.diagnostics.unresolved_imports().count(), 0);
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert!(
        result
            .exceptions
            .iter()
            .filter(|report| report.function_entries > 0)
            .count()
            >= 3,
        "EXE, relay and provider all carry x64 exception directories"
    );
}

#[test]
fn synchronous_ellipsis_does_not_catch_a_non_cpp_exception() {
    let bytes = fixture(CONTROL);
    let (state, registry) = services();
    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        1_000_000,
    )
    .unwrap();
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0xE000_0045)
    );
    assert_eq!(state.exit_status(), None);
}
