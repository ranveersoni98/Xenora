// SPDX-License-Identifier: GPL-3.0-or-later

//! Original compiled x86-64 guests for the basic_ios virtual-table contracts.
//! Rebuild with `fixtures/pe/msvc-vtable-contract/build.sh`. Every guest is
//! compiled independently for Microsoft's x64 C++ ABI without vendor headers
//! or binaries. The guests check stable data-import identity, zero RTTI,
//! read-only table storage, correct deleting-destructor dispatch and explicit
//! refusal of unsupported flags. Local Apple Silicon results are Xenora facts,
//! not claims about a Windows or Xbox host.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::MemoryError;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

fn build_fixture() -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-vtable-contract/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-vtable-contract-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native virtual-table fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    directory
}

fn run_image(directory: &Path, name: &str) -> ExitReason {
    let bytes = fs::read(directory.join(name)).expect("read the compiled guest image");
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .expect("the original guest starts");
    result.execution.exit_reason
}

#[test]
fn microsoft_x64_virtual_table_contracts_are_bounded() {
    let directory = build_fixture();

    // Data imports resolve to stable, distinct, zero-RTTI tables and slot 0
    // dispatches the documented base destruction for all three exports.
    assert_eq!(
        run_image(&directory, "vtable-contract-NORMAL.exe"),
        ExitReason::ProcessExit(0)
    );
    // The type-information locator is zero, so no fabricated RTTI is exposed.
    assert_eq!(
        run_image(&directory, "vtable-contract-RTTI.exe"),
        ExitReason::ProcessExit(0)
    );
    // A guest write to the table faults with a write-permission violation.
    let readonly = run_image(&directory, "vtable-contract-READONLY.exe");
    assert!(
        matches!(
            readonly,
            ExitReason::MemoryFault(MemoryError::PermissionViolation {
                required: "write",
                ..
            })
        ),
        "read-only table write must fault, got {readonly:?}"
    );
    // Delete flags outside the documented scalar bit are refused before any
    // object mutation, so the guest never reaches its failure exit.
    assert_eq!(
        run_image(&directory, "vtable-contract-UNSUPPORTED_FLAGS.exe"),
        ExitReason::IllegalInstruction(0xFE)
    );
}
