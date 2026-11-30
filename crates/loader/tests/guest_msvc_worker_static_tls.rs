// SPDX-License-Identifier: GPL-3.0-or-later

//! Scheduled-worker static TLS for an original Microsoft x64 EXE and DLL.
//! The initial thread mutates its own copies before creating two workers;
//! each worker must read the initialized template values from independent
//! per-thread storage through the compiler-emitted `gs:0x58` access sequence.
//!
//! Run `cargo test --locked -p xenora-loader --test guest_msvc_worker_static_tls`
//! on Apple Silicon to build each image from source and run the package.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::run_package_startup;
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, PackageStartupLayout, ServicesState,
    register_standard_services,
};

const ROOT: &str = "msvc-worker-static-tls.exe";
const PROVIDER: &str = "xenora_worker_tls_provider.dll";

#[test]
fn compiled_package_workers_read_independent_static_tls() {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-worker-static-tls-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-worker-static-tls/build.sh");
    let build = Command::new("sh")
        .arg(&script)
        .arg(&out)
        .output()
        .expect("run the native worker TLS package builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let root = fs::read(out.join(ROOT)).expect("read EXE");
    let provider = fs::read(out.join(PROVIDER)).expect("read provider DLL");

    // Interleaving quanta must not change the outcome: the copies are
    // independent storage, not a race on shared template bytes.
    for quantum in [1, 7, 64] {
        let package = [
            PackageModule {
                file_name: ROOT,
                bytes: &root,
            },
            PackageModule {
                file_name: PROVIDER,
                bytes: &provider,
            },
        ];
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut imports = ImportRegistry::new();
        register_standard_services(&mut imports, Arc::clone(&state));
        let result = run_package_startup(
            &package,
            PackageStartupLayout {
                arena: ModuleLayoutArena {
                    base: 0x1_5000_0000,
                    size: 0x20_0000,
                },
                stack_top: 0x2_0001_0000,
                thread_tls_base: 0x3_0000_0000,
            },
            0,
            imports,
            400_000,
            Some((Arc::clone(&state), quantum)),
        )
        .expect("start the explicit package");
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "quantum {quantum}"
        );
        assert_eq!(state.open_handle_count(), 0, "quantum {quantum} handles");
    }

    fs::remove_dir_all(&out).expect("remove generated fixture images");
}
