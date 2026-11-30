// SPDX-License-Identifier: GPL-3.0-or-later

//! An original compiler-built Microsoft x64 package exercises local-static
//! initialization retry, worker TLS and CRT destruction through scheduled
//! package startup. Build and run on native Apple Silicon with
//! `cargo test --locked -p xenora-loader --test msvc_static_initialization`.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::import_table::ImportName;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::{
    ImportDisposition, ImportFailure, PackageEntryEvent, PackageStartupError,
    run_package_startup_with_entry_observer,
};
use xenora_loader::{
    ExitReason, ImportRegistry, InitializationOutcome, InitializationPhase, MockClock,
    PackageStartupLayout, PackageStartupResult, ServicesState, register_standard_services,
};

const ROOT: &str = "msvc-static-initialization.exe";
const PROVIDER: &str = "xenora_static_init.dll";
const JOURNAL: &str = r"C:\msvc-static-initialization.bin";
const PROVIDER_SYMBOLS: [&str; 2] = ["read_provider_tls", "write_provider_tls"];
const LAYOUT: PackageStartupLayout = PackageStartupLayout {
    arena: ModuleLayoutArena {
        base: 0x1_0000_0000,
        size: 0x1000_0000,
    },
    stack_top: 0x2_0001_0000,
    thread_tls_base: 0x3_0000_0000,
};

fn start(
    package: &[PackageModule<'_>],
    quantum: usize,
) -> (
    Result<PackageStartupResult, PackageStartupError>,
    Arc<ServicesState>,
    Vec<PackageEntryEvent>,
) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut entry_events = Vec::new();
    let result = run_package_startup_with_entry_observer(
        package,
        LAYOUT,
        0,
        registry,
        5_000_000,
        Some((Arc::clone(&state), quantum)),
        |event| entry_events.push(event),
    );
    (result, state, entry_events)
}

#[test]
fn local_static_retries_after_a_throw_and_is_destroyed_at_crt_exit() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-static-initialization-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-static-initialization/build.sh");
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native static-initialization fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let root = fs::read(directory.join(ROOT)).expect("read the compiled executable");
    let provider = fs::read(directory.join(PROVIDER)).expect("read the compiled provider");
    fs::remove_dir_all(directory).expect("remove generated fixture images");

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

    let (result, refused, entry_events) = start(&package[..1], 64);
    assert!(entry_events.is_empty());
    let Err(PackageStartupError::UnresolvedImports(diagnostics)) = result else {
        panic!("omitting the provider must fail import binding: {result:?}");
    };
    assert_eq!(
        diagnostics.unresolved_imports().count(),
        PROVIDER_SYMBOLS.len()
    );
    for symbol in PROVIDER_SYMBOLS {
        assert!(
            diagnostics.unresolved_imports().any(|import| {
                import.file_name == ROOT
                    && import.requested_module.eq_ignore_ascii_case(PROVIDER)
                    && matches!(&import.symbol, ImportName::Name(name) if name == symbol)
                    && matches!(
                        &import.disposition,
                        ImportDisposition::Unresolved(ImportFailure::MissingModule { module })
                            if module.eq_ignore_ascii_case(PROVIDER)
                    )
            }),
            "missing diagnostic for {PROVIDER}!{symbol}"
        );
    }
    assert!(diagnostics.initialization.is_empty());
    assert!(diagnostics.shutdown.is_empty());
    assert_eq!(refused.exit_status(), None);
    assert_eq!(refused.open_handle_count(), 0);
    assert!(refused.file_contents(JOURNAL).is_none());
    assert!(refused.standard_output().is_empty());
    assert!(refused.standard_error().is_empty());

    for quantum in [1, 7, 64] {
        let (started, state, entry_events) = start(&package, quantum);
        assert!(matches!(
            entry_events.as_slice(),
            [
                PackageEntryEvent::Entering { image_index: 0, .. },
                PackageEntryEvent::Leaving
            ]
        ));
        let result = started.unwrap_or_else(|error| panic!("quantum {quantum}: {error}"));
        let journal = state.file_contents(JOURNAL).unwrap_or_default();
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "quantum {quantum}, journal {:?}",
            String::from_utf8_lossy(&journal)
        );
        assert_eq!(state.exit_status(), Some(0), "quantum {quantum}");
        assert_eq!(state.open_handle_count(), 0, "quantum {quantum}");
        assert!(state.standard_output().is_empty(), "quantum {quantum}");
        assert!(state.standard_error().is_empty(), "quantum {quantum}");
        // First constructor, waiter, catch, successful constructor, joined
        // workers, and destruction through the normal CRT exit callbacks.
        assert_eq!(journal, b"AWHCRD", "quantum {quantum}");

        let diagnostics = &result.diagnostics;
        assert_eq!(diagnostics.unresolved_imports().count(), 0);
        assert_eq!(diagnostics.modules.len(), 2);
        assert_eq!(diagnostics.modules[0].dependencies, [1]);
        assert!(diagnostics.modules[1].dependencies.is_empty());
        for symbol in PROVIDER_SYMBOLS {
            assert!(
                diagnostics.imports.iter().any(|import| {
                    import.file_name == ROOT
                        && import.requested_module.eq_ignore_ascii_case(PROVIDER)
                        && matches!(&import.symbol, ImportName::Name(name) if name == symbol)
                        && matches!(
                            &import.disposition,
                            ImportDisposition::Package { provider_index: 1, provider, .. }
                                if provider == PROVIDER
                        )
                }),
                "the root did not bind {symbol} to the companion"
            );
        }
        for symbol in ["_CxxThrowException", "__CxxFrameHandler3", "atexit", "exit"] {
            assert!(
                diagnostics.imports.iter().any(|import| {
                    import.file_name == ROOT
                        && matches!(&import.symbol, ImportName::Name(name) if name == symbol)
                        && matches!(&import.disposition, ImportDisposition::Service { .. })
                }),
                "the root did not bind the {symbol} service"
            );
        }
        assert!(diagnostics.initialization.iter().any(|record| {
            record.file_name == ROOT
                && record.phase == InitializationPhase::ProcessEntry
                && record.outcome == InitializationOutcome::ProcessExit(0)
        }));

        assert_eq!(result.tls.len(), 2);
        let mut tls = result.tls.iter().map(|report| {
            let prepared = report.prepared.as_ref().expect("static TLS directory");
            let storage = prepared.storage.expect("initial-thread TLS storage");
            assert!(storage.template_bytes >= 4);
            assert!(prepared.callbacks.is_empty());
            assert_eq!(
                diagnostics.modules[report.image_index].tls_index,
                Some(prepared.tls_index)
            );
            (prepared.tls_index, storage.base)
        });
        let (root_index, root_base) = tls.next().unwrap();
        let (provider_index, provider_base) = tls.next().unwrap();
        assert_ne!(root_index, provider_index);
        assert_ne!(root_base, provider_base);

        assert!(
            result
                .exceptions
                .iter()
                .any(|report| { report.image_index == 0 && report.function_entries > 0 }),
            "root did not register compiler-emitted x64 exception data"
        );
        assert!(result.dbt_metrics.native_bytes_emitted > 0);
    }
}
