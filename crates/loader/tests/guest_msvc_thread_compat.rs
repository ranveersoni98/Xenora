// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduce on Apple Silicon with `cargo test --locked --target
//! aarch64-apple-darwin -p xenora-loader --test guest_msvc_thread_compat`.
//! The test builds the original witness with native ARM64 clang and lld.
//! To build the image separately, run
//! `sh fixtures/pe/msvc-thread-compat/build.sh OUTPUT`.
//!
//! The witness covers the hardware-concurrency topology matching the Win32
//! system information processor count, and the abrupt abort exit taken from
//! the main thread and from a worker thread: the process ends with the CRT
//! abort status without running a registered exit callback. An ordinary CRT
//! exit control runs that same callback.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

fn build_witness(output: &Path) {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-thread-compat/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(output)
        .output()
        .expect("build the original thread-compat witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
}

fn run(image: &[u8], name: &str, processors: u32) -> (ExitReason, Arc<ServicesState>) {
    let mut services = ServicesState::new(Arc::new(MockClock::new(0)));
    services.guest_profile.processors = processors;
    let state = Arc::new(services);
    state.set_program_arguments(&[name]).unwrap();
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        image,
        StartupLayout {
            image_base: 0x2_5000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        imports,
        Arc::clone(&state),
        2_000_000,
        64,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("{name} witness: {error}"));
    (result.execution.exit_reason, state)
}

#[test]
fn thread_compat_topology_and_abort_follow_the_microsoft_contract() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-thread-compat-{}", std::process::id()));
    build_witness(&output);

    let topology = "msvc-thread-compat.exe";
    let image = std::fs::read(output.join(topology)).expect("read the compiled topology PE");
    let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
    assert_eq!(probe.import_error, None);
    assert!(probe.imports.iter().any(|import| {
        import.dll.eq_ignore_ascii_case("msvcp140.dll")
            && import.symbol == "_Thrd_hardware_concurrency"
    }));

    for (configured, expected) in [(0, 1), (1, 1), (7, 7), (64, 64), (65, 64)] {
        let (reason, state) = run(&image, topology, configured);
        assert_eq!(
            reason,
            ExitReason::ProcessExit(0x100 + expected),
            "processor profile {configured}"
        );
        assert_eq!(state.exit_status(), Some(0x100 + expected));
    }

    let control = "msvc-thread-normal-exit.exe";
    let image = std::fs::read(output.join(control)).expect("read the compiled normal exit PE");
    let (reason, state) = run(&image, control, 1);
    assert_eq!(reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.standard_output(), b"normal-exit");

    for binary in ["msvc-thread-abort-main.exe", "msvc-thread-abort-worker.exe"] {
        let image = std::fs::read(output.join(binary)).expect("read the compiled abort PE");
        let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
        assert_eq!(probe.import_error, None);
        assert!(
            probe.imports.iter().any(|import| {
                import.dll.eq_ignore_ascii_case("msvcp140.dll") && import.symbol == "_Thrd_abort"
            }),
            "{binary}: missing the MSVCP140 abort import"
        );
        assert!(
            probe.imports.iter().any(|import| {
                import.dll.eq_ignore_ascii_case("ucrtbase.dll") && import.symbol == "atexit"
            }),
            "{binary}: missing atexit registration"
        );

        let (reason, state) = run(&image, binary, 1);
        assert_eq!(reason, ExitReason::ProcessExit(3), "{binary}");
        assert_eq!(state.exit_status(), Some(3));
        assert!(
            state.standard_output().is_empty(),
            "{binary}: exit callback ran"
        );
        assert!(
            state.standard_error().is_empty(),
            "{binary}: a diagnostic was printed"
        );
    }

    std::fs::remove_dir_all(&output).expect("remove generated fixture images");
}
