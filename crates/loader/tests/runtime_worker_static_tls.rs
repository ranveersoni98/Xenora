// SPDX-License-Identifier: GPL-3.0-or-later

//! Late-loaded compiler-emitted static TLS across existing guest workers.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

const ROOT: &str = "runtime-worker-tls.exe";
const DLL: &str = "xenora_runtime_worker_tls.dll";

#[test]
fn runtime_static_tls_is_initialized_for_existing_and_new_workers() {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("runtime-worker-tls-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/runtime-worker-tls/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&out)
        .output()
        .expect("compile original C++ fixture");
    assert!(
        build.status.success(),
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let image = fs::read(out.join(ROOT)).expect("read EXE");
    let provider: Arc<[u8]> = fs::read(out.join(DLL)).expect("read DLL").into();
    for quantum in [1, 7, 64, 1024] {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut store = ProvisionedModuleStore::new();
        store.insert(DLL, Arc::clone(&provider), &registry).unwrap();
        state.set_provisioned_modules(store);
        let result = run_synthetic_startup_scheduled(
            &image,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            Arc::clone(&state),
            400_000,
            quantum,
            |_| {},
        )
        .expect("run runtime TLS fixture");
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "quantum {quantum}"
        );
        assert_eq!(state.exit_status(), Some(0));
        assert_eq!(state.open_handle_count(), 0, "quantum {quantum}");
    }
    fs::remove_dir_all(out).expect("remove generated fixtures");
}
