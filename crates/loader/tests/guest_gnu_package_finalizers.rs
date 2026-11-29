// SPDX-License-Identifier: GPL-3.0-or-later

//! Observe normal shutdown of an explicitly packaged, single-threaded
//! MinGW-w64 EXE and DLL through their compiler-selected UCRT exit tables.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::import_table::ImportName;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::{
    ImportDisposition, ImportFailure, InitializationOutcome, InitializationPhase,
    PackageEntryEvent, PackageStartupError, PackageStartupLayout,
    run_package_startup_with_entry_observer,
};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ExitReason, ImportRegistry};

const ROOT: &str = "consumer.exe";
const PROVIDER: &str = "lifetime.dll";
const CRT_RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
const EXPECTED_OUTPUT: &str = concat!(
    "executable-global\r\n",
    "local-static\r\n",
    "global-second\r\n",
    "global-first\r\n",
);

#[test]
fn compiled_gnu_package_finalizes_each_static_once_in_order() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("gnu-package-finalizers-{}", std::process::id()));
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/gnu-package-finalizers/build.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&directory)
        .output()
        .expect("build the original GNU C++ package");
    assert!(
        build.status.success(),
        "package build failed:\n{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    for optimization in ["O1", "O2"] {
        let names = [ROOT, PROVIDER];
        let contents = names.map(|name| {
            std::fs::read(directory.join(optimization).join(name))
                .unwrap_or_else(|error| panic!("{optimization}/{name}: {error}"))
        });
        let package = std::array::from_fn::<_, 2, _>(|index| PackageModule {
            file_name: names[index],
            bytes: &contents[index],
        });
        let touch_local = ImportName::Name("TouchLocal".to_owned());
        for image_count in [2, 1, 2] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state.set_program_arguments(&[ROOT]).unwrap();
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let mut events = Vec::new();
            let result = run_package_startup_with_entry_observer(
                &package[..image_count],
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
                None,
                |event| events.push(event),
            );

            if image_count == 1 {
                let Err(PackageStartupError::UnresolvedImports(diagnostics)) = result else {
                    panic!(
                        "{optimization}: omitted DLL must fail during import binding: {result:?}"
                    );
                };
                let mut unresolved = diagnostics.unresolved_imports();
                let binding = unresolved.next().expect("missing TouchLocal import");
                assert_eq!(binding.file_name, ROOT);
                assert_eq!(binding.requested_module, PROVIDER);
                assert_eq!(binding.symbol, touch_local);
                assert_eq!(
                    binding.disposition,
                    ImportDisposition::Unresolved(ImportFailure::MissingModule {
                        module: PROVIDER.to_owned(),
                    })
                );
                assert!(unresolved.next().is_none());
                assert!(diagnostics.initialization.is_empty());
                assert!(diagnostics.shutdown.is_empty());
                assert!(events.is_empty());
                assert_eq!(state.exit_status(), None);
                assert!(state.standard_output().is_empty());
                assert_eq!(state.open_handle_count(), 0);
                continue;
            }

            let result = result.unwrap_or_else(|error| panic!("{optimization}: {error}"));
            assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
            assert_eq!(state.exit_status(), Some(0));
            assert_eq!(state.standard_output(), EXPECTED_OUTPUT.as_bytes());
            assert_eq!(state.open_handle_count(), 0);
            assert!(result.dbt_metrics.native_bytes_emitted > 0);
            assert!(matches!(
                events.as_slice(),
                [
                    PackageEntryEvent::Entering { image_index: 0, .. },
                    PackageEntryEvent::Leaving
                ]
            ));
            assert!(result.diagnostics.imports.iter().any(|binding| {
                binding.file_name == ROOT
                    && binding.requested_module == PROVIDER
                    && binding.symbol == touch_local
                    && matches!(
                        binding.disposition,
                        ImportDisposition::Package {
                            provider_index: 1,
                            ..
                        }
                    )
            }));
            for (caller, symbol) in [
                (ROOT, "_crt_atexit"),
                (PROVIDER, "_initialize_onexit_table"),
                (PROVIDER, "_register_onexit_function"),
                (PROVIDER, "_execute_onexit_table"),
            ] {
                assert!(
                    result.diagnostics.imports.iter().any(|binding| {
                        binding.file_name == caller
                            && binding.requested_module == CRT_RUNTIME
                            && matches!(&binding.symbol, ImportName::Name(name) if name == symbol)
                            && matches!(
                                &binding.disposition,
                                ImportDisposition::Service { module, data: false, address, .. }
                                    if module == CRT_RUNTIME && *address != 0
                            )
                    }),
                    "{optimization}: {caller} must bind {CRT_RUNTIME}!{symbol}"
                );
            }
            let detached: Vec<_> = result
                .diagnostics
                .shutdown
                .iter()
                .filter(|record| record.phase == InitializationPhase::DllDetach)
                .collect();
            assert_eq!(detached.len(), 1);
            assert_eq!(detached[0].file_name, PROVIDER);
            assert_eq!(detached[0].outcome, InitializationOutcome::Returned(1));
        }
    }
}
