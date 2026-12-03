// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in synthetic single-library Gaming Runtime lifecycle.
use super::ServicesState;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::module_store::ProvisionedModuleStore;
use std::sync::{Arc, Mutex};

const ACTIVE_OBJECTS: u64 = 0x8924_0105;
const VERSION_MISMATCH: u64 = 0x8924_0102;
const OPTIONS_NOT_SUPPORTED: u64 = 0x8924_010a;
const INVALID_ARGUMENT: u64 = 0x8007_0057;

fn trace_initialization(api: &str, result: u64) -> u64 {
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        let status = match result {
            0 => "initialized",
            VERSION_MISMATCH => "unsupported-interface-version",
            ACTIVE_OBJECTS => "previous-shutdown-had-active-objects",
            OPTIONS_NOT_SUPPORTED => "configuration-provider-unavailable",
            INVALID_ARGUMENT => "invalid-options",
            _ => "initialization-failed",
        };
        eprintln!("[runtime-init] api={api} result={status} hresult={result:#x}");
    }
    result
}

/// Explicit source of guest Gaming Runtime exports. The provisioned mode
/// never substitutes synthetic lifecycle or version handlers for image code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeBackend {
    #[default]
    None,
    Synthetic,
    ProvisionedImage,
}

impl RuntimeBackend {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "synthetic" => Some(Self::Synthetic),
            "image" => Some(Self::ProvisionedImage),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Synthetic => "synthetic",
            Self::ProvisionedImage => "image",
        }
    }
}

/// Select exactly one runtime backend after validating provisioned snapshots.
/// An image still runs through ordinary guest module loading and its own
/// exports. This function does not authenticate, patch, or emulate that image.
pub fn select_runtime_backend(
    registry: &mut ImportRegistry,
    state: Arc<ServicesState>,
    store: &ProvisionedModuleStore,
    backend: RuntimeBackend,
) -> Result<(), &'static str> {
    let image = store.is_runtime_image("xgameruntime.dll");
    let occupied = store.get("xgameruntime.dll").is_some();
    match backend {
        RuntimeBackend::None if !occupied => Ok(()),
        RuntimeBackend::None => Err("a Gaming Runtime image requires --gdk-runtime image"),
        RuntimeBackend::Synthetic if !occupied => {
            if !registry.has_binding("xgameruntime.dll", "XGameRuntimeInitialize") {
                register_synthetic_lifecycle(registry, state);
            }
            Ok(())
        }
        RuntimeBackend::Synthetic => {
            Err("synthetic Gaming Runtime cannot share a provisioned xgameruntime.dll")
        }
        RuntimeBackend::ProvisionedImage if image => Ok(()),
        RuntimeBackend::ProvisionedImage => {
            Err("--gdk-runtime image requires --runtime-image xgameruntime.dll=<path>")
        }
    }
}

/// Host-declared version of an independently authored synthetic interface.
/// This is Xenora's fixture contract, NOT a private GDK wire structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticInterfaceVersion<'a> {
    pub name: &'a str,
    pub version: u32,
}

/// Host-side evidence for a requested runtime interface. An implementation
/// must be supplied explicitly by the caller; discovering an undocumented
/// guest export never creates one. This is not a guest ABI or an entitlement
/// grant, and the provisioned-image backend never uses this provider.
pub trait RuntimeInterfaceProvider: Send + Sync {
    fn supports(&self, name: &str, version: u32) -> bool;
}

struct DeclaredFixtureInterfaces<'a> {
    supported: &'a [SyntheticInterfaceVersion<'a>],
}

impl RuntimeInterfaceProvider for DeclaredFixtureInterfaces<'_> {
    fn supports(&self, name: &str, version: u32) -> bool {
        self.supported
            .iter()
            .any(|entry| entry.name == name && entry.version == version)
    }
}

/// Refuse empty, duplicate, zero-version and unprovided interfaces. A caller
/// cannot infer backward compatibility from a higher declared version.
pub fn negotiate_interfaces(
    requested: &[SyntheticInterfaceVersion<'_>],
    provider: &dyn RuntimeInterfaceProvider,
) -> Result<(), u64> {
    if requested.is_empty() {
        return Err(VERSION_MISMATCH);
    }
    for (index, entry) in requested.iter().enumerate() {
        if entry.name.is_empty()
            || entry.version == 0
            || requested[..index]
                .iter()
                .any(|other| other.name == entry.name)
            || !provider.supports(entry.name, entry.version)
        {
            return Err(VERSION_MISMATCH);
        }
    }
    Ok(())
}

/// Require explicit evidence for every requested version. No assumed
/// backward compatibility or fallback to a different interface version.
fn compatible(
    requested: &[SyntheticInterfaceVersion<'_>],
    supported: &[SyntheticInterfaceVersion<'_>],
) -> bool {
    negotiate_interfaces(requested, &DeclaredFixtureInterfaces { supported }).is_ok()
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
    super::xsystem_runtime::register_unavailable_runtime_info(registry);
    let lifecycle = Arc::new(Mutex::new(lifecycle));
    let init = lifecycle.clone();
    registry.register_with_status(
        "xgameruntime.dll",
        "XGameRuntimeInitialize",
        ServiceStatus::Partial,
        move |_, _, _| {
            Ok(trace_initialization(
                "XGameRuntimeInitialize",
                init.lock().unwrap().initialize(),
            ))
        },
    );
    let init_with_options = lifecycle.clone();
    registry.register_with_status(
        "xgameruntime.dll",
        "XGameRuntimeInitializeWithOptions",
        ServiceStatus::Partial,
        move |args, _, memory| {
            // The public x64 layout is a 32-bit source at offset zero and a
            // pointer at offset eight. Only the default source is modeled:
            // inline and file sources require real package configuration.
            if args.rcx == 0 {
                return Ok(trace_initialization(
                    "XGameRuntimeInitializeWithOptions",
                    INVALID_ARGUMENT,
                ));
            }
            let source = match memory.read_u32(args.rcx) {
                Ok(value) => value,
                Err(_) => {
                    return Ok(trace_initialization(
                        "XGameRuntimeInitializeWithOptions",
                        INVALID_ARGUMENT,
                    ));
                }
            };
            let config = match args
                .rcx
                .checked_add(8)
                .and_then(|at| memory.read_u64(at).ok())
            {
                Some(value) => value,
                None => {
                    return Ok(trace_initialization(
                        "XGameRuntimeInitializeWithOptions",
                        INVALID_ARGUMENT,
                    ));
                }
            };
            if source != 0 {
                return Ok(trace_initialization(
                    "XGameRuntimeInitializeWithOptions",
                    OPTIONS_NOT_SUPPORTED,
                ));
            }
            if config != 0 {
                return Ok(trace_initialization(
                    "XGameRuntimeInitializeWithOptions",
                    INVALID_ARGUMENT,
                ));
            }
            Ok(trace_initialization(
                "XGameRuntimeInitializeWithOptions",
                init_with_options.lock().unwrap().initialize(),
            ))
        },
    );
    registry.register_with_status(
        "xgameruntime.dll",
        "XGameRuntimeUninitialize",
        ServiceStatus::Partial,
        move |_, _, _| {
            let queue_resources = { state.gdk_queues.lock().unwrap().active_runtime_resources() };

            let async_resources = { state.xasync_ops.lock().unwrap().active_runtime_resources() };

            let active = queue_resources.saturating_add(async_resources);
            let mut lifecycle = lifecycle.lock().unwrap();
            lifecycle.uninitialize(active);
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                eprintln!(
                    "[runtime-shutdown] active-objects={active} result={}",
                    if lifecycle.terminal_error.is_some() {
                        "terminal-active-objects"
                    } else {
                        "uninitialized"
                    }
                );
            }
            Ok(0)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_backend_selection_does_not_invent_image_exports() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let store = ProvisionedModuleStore::new();
        let mut registry = ImportRegistry::new();
        assert!(
            select_runtime_backend(
                &mut registry,
                Arc::clone(&state),
                &store,
                RuntimeBackend::None
            )
            .is_ok()
        );
        assert!(
            registry
                .binding("xgameruntime.dll", "XGameRuntimeInitialize")
                .is_none()
        );
        assert!(
            select_runtime_backend(
                &mut registry,
                Arc::clone(&state),
                &store,
                RuntimeBackend::ProvisionedImage
            )
            .is_err()
        );
        assert!(
            registry
                .binding("xgameruntime.dll", "XGameRuntimeInitialize")
                .is_none()
        );
        assert!(
            select_runtime_backend(&mut registry, state, &store, RuntimeBackend::Synthetic).is_ok()
        );
        assert!(
            registry
                .binding("xgameruntime.dll", "XGameRuntimeInitialize")
                .is_some()
        );
        assert!(
            registry
                .binding("xgameruntime.dll", "XSystemGetRuntimeInfo")
                .is_some()
        );
    }

    fn version(name: &str, version: u32) -> SyntheticInterfaceVersion<'_> {
        SyntheticInterfaceVersion { name, version }
    }

    #[test]
    fn absent_provider_refuses_every_requested_interface() {
        struct Absent;
        impl RuntimeInterfaceProvider for Absent {
            fn supports(&self, _name: &str, _version: u32) -> bool {
                false
            }
        }
        assert_eq!(
            negotiate_interfaces(&[version("fixture.queue", 1)], &Absent),
            Err(VERSION_MISMATCH)
        );
        assert_eq!(negotiate_interfaces(&[], &Absent), Err(VERSION_MISMATCH));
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
    fn default_options_use_guest_layout_and_reject_unmodeled_config() {
        use crate::cpu::CpuState;
        use crate::imports::Win64Args;
        use crate::memory::{GuestMemory, MemoryPermissions};

        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        register_synthetic_lifecycle(&mut registry, state);
        let handler = &registry
            .binding("xgameruntime.dll", "XGameRuntimeInitializeWithOptions")
            .unwrap()
            .handler;
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut args = Win64Args {
            rcx: 0x10000,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x8000,
        };
        memory.write_u32(args.rcx, 0).unwrap();
        memory.write_u64(args.rcx + 8, 0).unwrap();
        assert_eq!(handler(&args, &mut cpu, &mut memory).unwrap(), 0);
        memory.write_u32(args.rcx, 1).unwrap();
        assert_eq!(
            handler(&args, &mut cpu, &mut memory).unwrap(),
            OPTIONS_NOT_SUPPORTED
        );
        memory.write_u32(args.rcx, 0).unwrap();
        memory.write_u64(args.rcx + 8, 0x11000).unwrap();
        assert_eq!(
            handler(&args, &mut cpu, &mut memory).unwrap(),
            INVALID_ARGUMENT
        );
        args.rcx = 0;
        assert_eq!(
            handler(&args, &mut cpu, &mut memory).unwrap(),
            INVALID_ARGUMENT
        );
        args.rcx = 0x20000;
        assert_eq!(
            handler(&args, &mut cpu, &mut memory).unwrap(),
            INVALID_ARGUMENT
        );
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
