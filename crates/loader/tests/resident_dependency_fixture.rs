// SPDX-License-Identifier: GPL-3.0-or-later

//! Two independent provisioned DLL roots share one resident provider.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn resident_dependencies_have_one_identity_and_independent_root_lifetimes() {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("resident-dependency-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/resident-dependency/build.sh");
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
    let image = fs::read(out.join("resident-dependency.exe")).unwrap();
    for quantum in [1, 7, 64, 1024] {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut store = ProvisionedModuleStore::new();
        for name in [
            "xenora_shared_dep.dll",
            "xenora_shared_a.dll",
            "xenora_shared_b.dll",
            "xenora_shared_forwarder.dll",
            "xenora_forwarded_root.dll",
            "xenora_transition_root.dll",
            "xenora_transition_consumer.dll",
        ] {
            store
                .insert(name, fs::read(out.join(name)).unwrap(), &registry)
                .unwrap();
        }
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
        .expect("start the two-root fixture");
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "quantum {quantum}"
        );
        assert_eq!(state.exit_status(), Some(0));
    }
    fs::remove_dir_all(out).expect("remove generated C++ images");
}
