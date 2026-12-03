// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in synthetic single-library Gaming Runtime lifecycle.
use super::ServicesState;
use crate::imports::{ImportRegistry, ServiceStatus};
use std::sync::{Arc, Mutex};

const ACTIVE_OBJECTS: u64 = 0x8924_0105;
const VERSION_MISMATCH: u64 = 0x8924_0102;

/// Host-declared version of an independently authored synthetic interface.
/// This is Xenora's fixture contract, NOT a private GDK wire structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticInterfaceVersion<'a> {
    pub name: &'a str,
    pub version: u32,
}

/// Require explicit evidence for every requested version. No assumed
/// backward compatibility or fallback to a different interface version.
fn compatible(
    requested: &[SyntheticInterfaceVersion<'_>],
    supported: &[SyntheticInterfaceVersion<'_>],
) -> bool {
    !requested.is_empty()
        && requested.iter().enumerate().all(|(i, entry)| {
            !entry.name.is_empty()
                && entry.version != 0
                && !requested[..i].iter().any(|other| other.name == entry.name)
                && supported.contains(entry)
        })
}

#[derive(Default)]
struct Lifecycle {
    initialized: bool,
    terminal_error: Option<u64>,
    version_mismatch: bool,
}

impl Lifecycle {
    fn initialize(&mut self) -> u64 {
        if let Some(error) = self.terminal_error {
            return error;
        }
        if self.version_mismatch {
            return VERSION_MISMATCH;
        }
        self.initialized = true;
        0
    }

    fn uninitialize(&mut self, active: usize) {
        if !self.initialized {
            return;
        }
        self.initialized = false;
        if active != 0 {
            self.terminal_error = Some(ACTIVE_OBJECTS);
        }
    }
}

/// Register the bounded synthetic lifecycle explicitly. Standard services do
/// not opt in. One registration represents one linked library; repeated init
/// calls are idempotent. No runtime DLL or platform capabilities are supplied.
/// Call once per registry, with its matching service state.
pub fn register_synthetic_lifecycle(registry: &mut ImportRegistry, state: Arc<ServicesState>) {
    register_lifecycle(registry, state, Lifecycle::default());
}

/// Explicit opt-in for versioned synthetic fixtures. Both profiles must be
/// derived from the fixture's actual implemented interfaces by its author.
/// This registers only the documented public lifecycle entry points; it
/// neither supplies private runtime exports nor redirects loaded images.
/// Call instead of (not in addition to) register_synthetic_lifecycle.
pub fn register_versioned_synthetic_lifecycle(
    registry: &mut ImportRegistry,
    state: Arc<ServicesState>,
    requested: &[SyntheticInterfaceVersion<'_>],
    supported: &[SyntheticInterfaceVersion<'_>],
) {
    let lifecycle = Lifecycle {
        version_mismatch: !compatible(requested, supported),
        ..Lifecycle::default()
    };
    register_lifecycle(registry, state, lifecycle);
}

fn register_lifecycle(
    registry: &mut ImportRegistry,
    state: Arc<ServicesState>,
    lifecycle: Lifecycle,
) {
    let lifecycle = Arc::new(Mutex::new(lifecycle));
    let init = lifecycle.clone();
    registry.register_with_status(
        "xgameruntime.dll",
        "XGameRuntimeInitialize",
        ServiceStatus::Partial,
        move |_, _, _| Ok(init.lock().unwrap().initialize()),
    );
    registry.register_with_status(
        "xgameruntime.dll",
        "XGameRuntimeUninitialize",
        ServiceStatus::Partial,
        move |_, _, _| {
            let queue_resources = { state.gdk_queues.lock().unwrap().active_runtime_resources() };

            let async_resources = { state.xasync_ops.lock().unwrap().active_runtime_resources() };

            lifecycle
                .lock()
                .unwrap()
                .uninitialize(queue_resources.saturating_add(async_resources));
            Ok(0)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(name: &str, version: u32) -> SyntheticInterfaceVersion<'_> {
        SyntheticInterfaceVersion { name, version }
    }

    #[test]
    fn versioned_fixture_requires_each_exact_interface() {
        let supported = [
            version("fixture.queue", 1),
            version("fixture.queue", 2),
            version("fixture.storage", 1),
        ];
        assert!(compatible(
            &[version("fixture.queue", 2), version("fixture.storage", 1)],
            &supported
        ));
        assert!(!compatible(&[version("fixture.queue", 3)], &supported));
        assert!(!compatible(&[version("fixture.missing", 1)], &supported));
        assert!(!compatible(&[], &supported));
        assert!(!compatible(
            &[version("fixture.queue", 1), version("fixture.queue", 2)],
            &supported
        ));
        assert!(!compatible(&[version("", 0)], &[version("", 0)]));
    }

    #[test]
    fn version_mismatch_never_initializes_or_becomes_success_after_shutdown() {
        let mut lifecycle = Lifecycle {
            version_mismatch: true,
            ..Lifecycle::default()
        };
        assert_eq!(lifecycle.initialize(), VERSION_MISMATCH);
        assert!(!lifecycle.initialized);
        lifecycle.uninitialize(1);
        assert_eq!(lifecycle.initialize(), VERSION_MISMATCH);
        assert!(!lifecycle.initialized);
    }

    #[test]
    fn versioned_lifecycle_dispatches_public_contract_only() {
        use crate::cpu::CpuState;
        use crate::imports::Win64Args;
        use crate::memory::GuestMemory;
        for (requested_version, expected) in [(1, 0), (2, VERSION_MISMATCH)] {
            let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
                0,
            ))));
            let mut registry = ImportRegistry::new();
            register_versioned_synthetic_lifecycle(
                &mut registry,
                state,
                &[version("fixture.queue", requested_version)],
                &[version("fixture.queue", 1)],
            );
            assert!(
                registry
                    .binding("xgameruntime.dll", "InitializeApiImplEx2")
                    .is_none()
            );
            let mut cpu = CpuState::new(0x1000, 0x8000);
            let mut memory = GuestMemory::new();
            let args = Win64Args {
                rcx: 0,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x8000,
            };
            let init = registry
                .binding("xgameruntime.dll", "XGameRuntimeInitialize")
                .unwrap();
            assert_eq!(
                (init.handler)(&args, &mut cpu, &mut memory).unwrap(),
                expected
            );
            let uninit = registry
                .binding("xgameruntime.dll", "XGameRuntimeUninitialize")
                .unwrap();
            assert_eq!((uninit.handler)(&args, &mut cpu, &mut memory).unwrap(), 0);
            assert_eq!(
                (init.handler)(&args, &mut cpu, &mut memory).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn repeated_library_initialization_is_idempotent() {
        let mut lifecycle = Lifecycle::default();
        lifecycle.uninitialize(1);
        assert_eq!(lifecycle.initialize(), 0);
        assert_eq!(lifecycle.initialize(), 0);
        lifecycle.uninitialize(0);
        assert!(!lifecycle.initialized);
        assert_eq!(lifecycle.initialize(), 0);
    }

    #[test]
    fn active_objects_make_failure_terminal() {
        let mut lifecycle = Lifecycle::default();
        assert_eq!(lifecycle.initialize(), 0);
        lifecycle.uninitialize(1);
        assert!(!lifecycle.initialized);
        assert_eq!(lifecycle.initialize(), 0x8924_0105);
        lifecycle.uninitialize(0);
        assert_eq!(lifecycle.initialize(), 0x8924_0105);
    }
    #[test]
    fn scarlett_guest_runs_through_normal_startup() {
        use crate::ExitReason;
        use crate::startup::{StartupLayout, run_synthetic_startup};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/lifecycle-767");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/build-xbox-launch.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let bytes = std::fs::read(out.join("scarlett-runtime.exe")).unwrap();
        for _ in 0..2 {
            let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
                0,
            ))));
            let mut registry = ImportRegistry::new();
            super::super::register_standard_services(&mut registry, state.clone());
            register_synthetic_lifecycle(&mut registry, state.clone());
            let result = run_synthetic_startup(
                &bytes,
                StartupLayout {
                    image_base: 0x1_4000_0000,
                    stack_top: 0x2_0001_0000,
                    tls_base: 0x3_0000_0000,
                },
                registry,
                1000,
            )
            .unwrap();
            assert_eq!(result.bound_imports, 2);
            assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
            assert!(state.standard_output().is_empty());
            assert!(state.standard_error().is_empty());
        }
    }
}
