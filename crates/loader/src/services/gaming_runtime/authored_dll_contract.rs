// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental DLL-layer contract for independently authored interoperability
//! fixtures. Public lifecycle: Microsoft XGameRuntimeInitializeWithOptions.
//! Candidate ABI: nocts-software/xgameruntime-docs (GPL-3.0), credited to
//! xodus-gaming. Community observations, not a certified Scarlett ABI.
//! No automatic registration in either production backend.
use super::{ACTIVE_OBJECTS, INVALID_ARGUMENT, VERSION_MISMATCH};
use crate::cpu::ExitReason;
use crate::import_table::ImportName;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const DLL: &str = "xgameruntime.dll";
const UNSUPPORTED: u64 = 0x80070032;
const E_POINTER: u64 = 0x80004003;
const LIMIT: usize = 64;
const MAX_MESSAGE: usize = 1024;
const S_FALSE: u64 = 1;

/// Export-table names and ordinals from the user-supplied Windows PE metadata.
/// The table establishes resolution identity, not a private function ABI.
pub const EXPORTS: [(&str, u16); 7] = [
    ("DllCanUnloadNow", 1),
    ("InitializeApiImpl", 2),
    ("InitializeApiImplEx", 3),
    ("InitializeApiImplEx2", 4),
    ("QueryApiImpl", 5),
    ("UninitializeApiImpl", 6),
    ("XErrorReport", 7),
];

/// Only a provider with a tested ABI and real interface objects may opt in.
/// Version and mode evidence must come from an independently authored fixture.
/// This interface must not be used to supply fabricated platform identity,
/// account, purchase, authentication or entitlement information.
pub trait AuthoredDllProvider: Send + Sync + 'static {
    /// Version representation is part of the authored fixture contract.
    /// Existing providers keep their original checked 32-bit ABI.
    fn version_encoding(&self) -> FixtureVersionEncoding {
        FixtureVersionEncoding::CheckedU32
    }
    fn accepts(&self, init: &InitRequest) -> bool;
    /// Acquire exactly one real guest COM reference. No host pointers.
    /// None means unsupported; providers own their actual interface lifetimes.
    fn acquire(
        &self,
        class: [u8; 16],
        iid: [u8; 16],
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<Option<u64>, ExitReason>;
    /// Count all provider-owned outstanding references/handles.
    fn active_objects(&self) -> usize;
    /// Outstanding server locks held by this authored provider.
    fn server_locks(&self) -> usize {
        0
    }
}

/// Explicitly selected by an independently authored fixture provider.
/// Packed64 is not an assertion about the retail DLL's private ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixtureVersionEncoding {
    CheckedU32,
    Packed64,
}

/// Public GDK XVersion layout: four little-endian 16-bit components.
/// Representation only; no version admission or platform identity implied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackedVersion {
    pub major: u16,
    pub minor: u16,
    pub build: u16,
    pub revision: u16,
}

impl PackedVersion {
    pub const fn from_raw(raw: u64) -> Self {
        Self {
            major: raw as u16,
            minor: (raw >> 16) as u16,
            build: (raw >> 32) as u16,
            revision: (raw >> 48) as u16,
        }
    }

    pub const fn to_raw(self) -> u64 {
        (self.major as u64)
            | ((self.minor as u64) << 16)
            | ((self.build as u64) << 32)
            | ((self.revision as u64) << 48)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitRequest {
    pub generation: u8,
    pub gdk_version: u64,
    pub services_version: u64,
    pub mode: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ErrorRecord {
    pub status: u32,
    pub message: Vec<u8>,
}

#[derive(Default)]
struct State {
    refs: u32,
    request: Option<InitRequest>,
    terminal: Option<u64>,
    reports: VecDeque<ErrorRecord>,
}

impl State {
    fn initialize(&mut self, request: InitRequest, admitted: bool) -> u64 {
        if let Some(hr) = self.terminal {
            return hr;
        }
        if !admitted {
            return VERSION_MISMATCH;
        }
        if let Some(previous) = self.request
            && (previous.gdk_version != request.gdk_version
                || previous.services_version != request.services_version
                || previous.mode.zip(request.mode).is_some_and(|(a, b)| a != b))
        {
            return INVALID_ARGUMENT;
        }
        let Some(refs) = self.refs.checked_add(1) else {
            return UNSUPPORTED;
        };
        self.refs = refs;
        if self.request.is_none() {
            self.request = Some(request);
        }
        0
    }
    fn uninitialize(&mut self, active: usize) -> u64 {
        if let Some(hr) = self.terminal {
            return hr;
        }
        if self.refs == 0 {
            return UNSUPPORTED;
        }
        self.refs -= 1;
        if self.refs == 0 {
            self.request = None;
        }
        if self.refs == 0 && active != 0 {
            self.terminal = Some(ACTIVE_OBJECTS);
            return ACTIVE_OBJECTS;
        }
        0
    }
}

#[derive(Clone)]
pub struct AuthoredDllContract(Arc<Mutex<State>>);
impl AuthoredDllContract {
    pub fn references(&self) -> u32 {
        self.0.lock().unwrap().refs
    }
    pub fn drain_reports(&self) -> Vec<ErrorRecord> {
        self.0.lock().unwrap().reports.drain(..).collect()
    }
}

fn request(
    generation: u8,
    args: &Win64Args,
    memory: &GuestMemory,
    encoding: FixtureVersionEncoding,
) -> Option<InitRequest> {
    if (encoding == FixtureVersionEncoding::CheckedU32
        && (args.rcx > u32::MAX as u64 || args.rdx > u32::MAX as u64))
        || (generation != 0 && args.r8 > u8::MAX as u64)
    {
        return None;
    }
    // Only a null/default options payload is admitted in this fixture slice.
    // Community documentation leaves the mode flags incompletely explained.
    if generation == 2 && args.r9 != 0 {
        let p = args.r9;
        if memory.read_u32(p).ok()? != 1
            || memory.read_u32(p.checked_add(4)?).ok()? != 0
            || memory.read_u64(p.checked_add(8)?).ok()? != 0
        {
            return None;
        }
    }
    Some(InitRequest {
        generation,
        gdk_version: args.rcx,
        services_version: args.rdx,
        mode: (generation != 0).then_some(args.r8 as u8),
    })
}

fn bounded_message(memory: &GuestMemory, at: u64) -> Option<Vec<u8>> {
    if at == 0 {
        return Some(Vec::new());
    }
    let mut result = Vec::new();
    for i in 0..MAX_MESSAGE {
        let mut byte = [0];
        memory
            .read_bytes(at.checked_add(i as u64)?, &mut byte)
            .ok()?;
        if byte[0] == 0 {
            return Some(result);
        }
        result.push(byte[0]);
    }
    None
}

/// Register the six candidate handlers and public COM unload query only for an explicitly supplied,
/// independently authored provider. Do not use alongside an image backend.
/// No default version profile, class mappings, or successful dummy objects.
/// Registration is separate from the public single-library lifecycle.
pub fn register_authored_dll_contract(
    registry: &mut ImportRegistry,
    provider: Arc<dyn AuthoredDllProvider>,
) -> Result<AuthoredDllContract, &'static str> {
    if registry.is_image_provider(DLL)
        || EXPORTS.iter().any(|(name, ordinal)| {
            registry.has_binding(DLL, name)
                || registry.has_binding_key(DLL, &ImportName::Ordinal(*ordinal))
        })
    {
        return Err("runtime export ownership conflict");
    }
    let shared = Arc::new(Mutex::new(State::default()));
    for (generation, (name, _)) in EXPORTS[1..4].iter().enumerate() {
        let st = Arc::clone(&shared);
        let provider = Arc::clone(&provider);
        let traced = *name;
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let Some(req) = request(generation as u8, a, m, provider.version_encoding()) else {
                if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                    eprintln!("[runtime-contract] api={traced} result=invalid-arguments");
                }
                return Ok(INVALID_ARGUMENT);
            };
            let result = st.lock().unwrap().initialize(req, provider.accepts(&req));
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                let status = match result {
                    0 => "initialized",
                    VERSION_MISMATCH => "unsupported-interface-version",
                    ACTIVE_OBJECTS => "terminal-active-objects",
                    INVALID_ARGUMENT => "inconsistent-configuration",
                    _ => "initialization-failed",
                };
                eprintln!(
                    "[runtime-contract] api={traced} generation={} result={status} hresult={result:#x}",
                    req.generation
                );
            }
            Ok(result)
        });
    }
    let st = Arc::clone(&shared);
    let p = Arc::clone(&provider);
    registry.register_with_status(
        DLL,
        "QueryApiImpl",
        ServiceStatus::Partial,
        move |a, cpu, m| {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            m.check_write(a.r8, 8).map_err(ExitReason::MemoryFault)?;
            let mut class = [0; 16];
            let mut iid = [0; 16];
            if a.rcx == 0 || a.rdx == 0 {
                m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
                return Ok(E_POINTER);
            }
            // Capture input before writing the output, including aliasing cases.
            m.read_bytes(a.rcx, &mut class)
                .map_err(ExitReason::MemoryFault)?;
            m.read_bytes(a.rdx, &mut iid)
                .map_err(ExitReason::MemoryFault)?;
            m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
            let state = st.lock().unwrap();
            if state.refs == 0 || state.terminal.is_some() {
                return Ok(UNSUPPORTED);
            }
            // The provider returns a genuine acquired guest reference or refuses.
            match p.acquire(class, iid, cpu.gs_base, m)? {
                Some(object) if object != 0 => {
                    m.write_u64(a.r8, object).map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                _ => Ok(UNSUPPORTED),
            }
        },
    );
    let st = Arc::clone(&shared);
    let shutdown_provider = Arc::clone(&provider);
    registry.register_with_status(
        DLL,
        "UninitializeApiImpl",
        ServiceStatus::Partial,
        move |_, _, _| {
            let active = shutdown_provider.active_objects();
            let mut state = st.lock().unwrap();
            let result = state.uninitialize(active);
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                eprintln!(
                    "[runtime-contract] api=UninitializeApiImpl active-objects={active} result={result:#x}"
                );
            }
            Ok(result)
        },
    );
    let st = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "XErrorReport",
        ServiceStatus::Partial,
        move |a, _, m| {
            let Some(message) = bounded_message(m, a.rdx) else {
                return Ok(INVALID_ARGUMENT);
            };
            let mut state = st.lock().unwrap();
            if state.reports.len() == LIMIT {
                state.reports.pop_front();
            }
            state.reports.push_back(ErrorRecord {
                status: a.rcx as u32,
                message,
            });
            Ok(0) // Local fixture capture only; no telemetry sent externally.
        },
    );
    let st = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "DllCanUnloadNow",
        ServiceStatus::Partial,
        move |_, _, _| {
            let state = st.lock().unwrap();
            Ok(
                if state.refs == 0
                    && state.terminal.is_none()
                    && provider.active_objects() == 0
                    && provider.server_locks() == 0
                {
                    0
                } else {
                    S_FALSE
                },
            )
        },
    );
    for (name, ordinal) in EXPORTS {
        registry
            .try_ordinal_alias(DLL, name, ordinal)
            .expect("preflighted ordinal alias");
    }
    Ok(AuthoredDllContract(shared))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Fixture;
    impl AuthoredDllProvider for Fixture {
        fn accepts(&self, r: &InitRequest) -> bool {
            r.gdk_version == 123 && r.services_version == 456 && r.mode.is_none_or(|m| m == 2)
        }
        fn acquire(
            &self,
            _: [u8; 16],
            _: [u8; 16],
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<Option<u64>, ExitReason> {
            Ok(None)
        }
        fn active_objects(&self) -> usize {
            0
        }
    }
    fn call(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        name: &str,
        args: [u64; 4],
    ) -> u64 {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (registry.binding(DLL, name).unwrap().handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }
    // Arbitrary authored fixture versions, not values from any retail title.
    const PACKED_GDK: u64 = 0x0004_0003_0002_0001;
    const PACKED_SERVICES: u64 = 0x0008_0007_0006_0005;

    struct PackedFixture;
    impl AuthoredDllProvider for PackedFixture {
        fn version_encoding(&self) -> FixtureVersionEncoding {
            FixtureVersionEncoding::Packed64
        }
        fn accepts(&self, r: &InitRequest) -> bool {
            r.gdk_version == PACKED_GDK
                && r.services_version == PACKED_SERVICES
                && r.mode.is_none_or(|m| m == 2)
        }
        fn acquire(
            &self,
            _: [u8; 16],
            _: [u8; 16],
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<Option<u64>, ExitReason> {
            Ok(None)
        }
        fn active_objects(&self) -> usize {
            0
        }
    }

    #[test]
    fn lxxviii_packed_version_roundtrip() {
        let v = PackedVersion::from_raw(PACKED_GDK);
        assert_eq!((v.major, v.minor, v.build, v.revision), (1, 2, 3, 4));
        assert_eq!(v.to_raw(), PACKED_GDK);
        for raw in [0, u64::MAX, 1 << 32, 1 << 48, PACKED_SERVICES] {
            assert_eq!(PackedVersion::from_raw(raw).to_raw(), raw);
        }
    }

    #[test]
    fn lxxviii_packed_fixture_requires_exact_full_versions() {
        let mut registry = ImportRegistry::new();
        let contract =
            register_authored_dll_contract(&mut registry, Arc::new(PackedFixture)).unwrap();
        let mut memory = GuestMemory::new();
        for (gdk, services) in [
            (PACKED_GDK ^ (1 << 32), PACKED_SERVICES),
            (PACKED_GDK, PACKED_SERVICES ^ (1 << 48)),
            (PACKED_GDK & 0xffff_ffff, PACKED_SERVICES),
        ] {
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    "InitializeApiImplEx2",
                    [gdk, services, 2, 0]
                ),
                VERSION_MISMATCH
            );
            assert_eq!(contract.references(), 0);
        }
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [PACKED_GDK, PACKED_SERVICES, 2, 0]
            ),
            0
        );
        assert_eq!(contract.references(), 1);
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [PACKED_GDK, PACKED_SERVICES, 3, 0]
            ),
            VERSION_MISMATCH
        );
        assert_eq!(contract.references(), 1);
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            0
        );
        assert_eq!(contract.references(), 0);
    }

    #[test]
    fn lxxviii_legacy_fixture_still_rejects_wide_arguments() {
        let mut registry = ImportRegistry::new();
        let contract = register_authored_dll_contract(&mut registry, Arc::new(Fixture)).unwrap();
        let mut memory = GuestMemory::new();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [(1 << 32) | 123, 456, 0, 0]
            ),
            INVALID_ARGUMENT
        );
        assert_eq!(contract.references(), 0);
    }

    #[test]
    fn phoenix_vii_dll_reference_count_and_refusals() {
        let mut registry = ImportRegistry::new();
        let contract = register_authored_dll_contract(&mut registry, Arc::new(Fixture)).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [123, 999, 0, 0]
            ),
            VERSION_MISMATCH
        );
        assert_eq!(contract.references(), 0);
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [123, 456, 0, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [123, 456, 2, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [123, 456, 2, 0]
            ),
            0
        );
        assert_eq!(contract.references(), 3);
        memory.write_u64(0x10040, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10040, 0]
            ),
            UNSUPPORTED
        );
        assert_eq!(memory.read_u64(0x10040).unwrap(), 0);
        for n in (0..3).rev() {
            assert_eq!(
                call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
                0
            );
            assert_eq!(contract.references(), n);
        }
        assert_ne!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            0
        );
        assert!(register_authored_dll_contract(&mut registry, Arc::new(Fixture)).is_err());
    }
    #[test]
    fn phoenix_vii_terminal_shutdown() {
        let mut state = State::default();
        let request = InitRequest {
            generation: 0,
            gdk_version: 123,
            services_version: 456,
            mode: None,
        };
        assert_eq!(state.initialize(request, true), 0);
        assert_eq!(state.initialize(request, true), 0);
        assert_eq!(state.uninitialize(1), 0);
        assert_eq!(state.uninitialize(1), ACTIVE_OBJECTS);
        assert_eq!(state.initialize(request, true), ACTIVE_OBJECTS);
        assert_eq!(state.terminal, Some(ACTIVE_OBJECTS));
    }
    #[test]
    fn phoenix_vii_local_error_capture() {
        let mut registry = ImportRegistry::new();
        let contract = register_authored_dll_contract(&mut registry, Arc::new(Fixture)).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, b"fixture error\0").unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x80004005, 0x10000, 0, 0]
            ),
            0
        );
        assert_eq!(
            contract.drain_reports(),
            vec![ErrorRecord {
                status: 0x80004005,
                message: b"fixture error".to_vec()
            }]
        );
    }

    #[test]
    fn repeated_init_requires_consistent_configuration_and_rolls_back() {
        let first = InitRequest {
            generation: 1,
            gdk_version: 123,
            services_version: 456,
            mode: Some(2),
        };
        let changed_version = InitRequest {
            services_version: 457,
            ..first
        };
        let changed_mode = InitRequest {
            mode: Some(3),
            ..first
        };
        let mut state = State::default();
        assert_eq!(state.initialize(first, true), 0);
        assert_eq!(state.initialize(changed_version, true), INVALID_ARGUMENT);
        assert_eq!(state.initialize(changed_mode, true), INVALID_ARGUMENT);
        assert_eq!(state.refs, 1);
        assert_eq!(state.uninitialize(0), 0);
        assert_eq!(state.initialize(changed_version, true), 0);

        let mut registry = ImportRegistry::new();
        let contract = register_authored_dll_contract(&mut registry, Arc::new(Fixture)).unwrap();
        let mut memory = GuestMemory::new();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [123, 456, 0, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [123, 456, 3, 0]
            ),
            VERSION_MISMATCH
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [124, 456, 0, 0]
            ),
            VERSION_MISMATCH
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [123, 456, 2, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [123, 456, 2, 0]
            ),
            0
        );
        assert_eq!(contract.references(), 3);
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [u64::from(u32::MAX) + 1, 456, 0, 0]
            ),
            INVALID_ARGUMENT
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [123, 456, 258, 0]
            ),
            INVALID_ARGUMENT
        );
        assert_eq!(contract.references(), 3);
        for _ in 0..3 {
            assert_eq!(
                call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
                0
            );
        }
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [123, 456, 0, 0]
            ),
            0
        );
    }

    struct CountedProvider {
        objects: AtomicUsize,
        locks: AtomicUsize,
    }
    impl AuthoredDllProvider for CountedProvider {
        fn accepts(&self, _: &InitRequest) -> bool {
            true
        }
        fn acquire(
            &self,
            _: [u8; 16],
            _: [u8; 16],
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<Option<u64>, ExitReason> {
            Ok(None)
        }
        fn active_objects(&self) -> usize {
            self.objects.load(Ordering::SeqCst)
        }
        fn server_locks(&self) -> usize {
            self.locks.load(Ordering::SeqCst)
        }
    }
    #[test]
    fn named_and_ordinal_exports_share_identity_and_unload_tracks_lifetimes() {
        let provider = Arc::new(CountedProvider {
            objects: AtomicUsize::new(0),
            locks: AtomicUsize::new(0),
        });
        let mut registry = ImportRegistry::new();
        register_authored_dll_contract(&mut registry, provider.clone()).unwrap();
        for (name, ordinal) in EXPORTS {
            let named = registry.binding(DLL, name).unwrap();
            let numbered = registry
                .binding_key(DLL, &ImportName::Ordinal(ordinal))
                .unwrap();
            assert!(std::ptr::eq(named, numbered), "{name} ordinal {ordinal}");
        }
        let mut memory = GuestMemory::new();
        assert_eq!(call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]), 0);
        provider.locks.store(1, Ordering::SeqCst);
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        provider.locks.store(0, Ordering::SeqCst);
        provider.objects.store(1, Ordering::SeqCst);
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        provider.objects.store(0, Ordering::SeqCst);
        assert_eq!(
            call(&registry, &mut memory, "InitializeApiImpl", [1, 1, 0, 0]),
            0
        );
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            0
        );
        assert_eq!(call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]), 0);
        assert_eq!(
            call(&registry, &mut memory, "InitializeApiImpl", [1, 1, 0, 0]),
            0
        );
        provider.objects.store(1, Ordering::SeqCst);
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            ACTIVE_OBJECTS
        );
        provider.objects.store(0, Ordering::SeqCst);
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
    }

    #[test]
    fn ordinal_conflict_leaves_contract_unregistered() {
        let mut registry = ImportRegistry::new();
        registry
            .try_register(
                DLL,
                ImportName::Ordinal(5),
                ServiceStatus::Partial,
                Arc::new(|_, _, _| Ok(0)),
            )
            .unwrap();
        assert!(register_authored_dll_contract(&mut registry, Arc::new(Fixture)).is_err());
        for (name, ordinal) in EXPORTS {
            assert!(registry.binding(DLL, name).is_none());
            if ordinal != 5 {
                assert!(!registry.has_binding_key(DLL, &ImportName::Ordinal(ordinal)));
            }
        }
    }

    #[test]
    fn authored_pe_calls_all_seven_exports_by_name_and_ordinal() {
        use crate::startup::{StartupLayout, run_synthetic_startup};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/lxvii-authored-test");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/build-xbox-launch.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let image = std::fs::read(out.join("authored-runtime.exe")).unwrap();
        let mut registry = ImportRegistry::new();
        let contract = register_authored_dll_contract(&mut registry, Arc::new(Fixture)).unwrap();
        let result = run_synthetic_startup(
            &image,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            10_000,
        )
        .unwrap();
        assert_eq!(result.bound_imports, 9);
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(contract.references(), 0);
        assert_eq!(
            contract.drain_reports(),
            vec![ErrorRecord {
                status: 0x8000_4005,
                message: b"authored guest".to_vec(),
            }]
        );
    }
}
