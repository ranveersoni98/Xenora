// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental DLL-layer contract for independently authored interoperability
//! fixtures. Public lifecycle: Microsoft XGameRuntimeInitializeWithOptions.
//! Candidate ABI: nocts-software/xgameruntime-docs (GPL-3.0), credited to
//! xodus-gaming. Community observations, not a certified Scarlett ABI.
//! No automatic registration in either production backend.
use super::{ACTIVE_OBJECTS, INVALID_ARGUMENT, VERSION_MISMATCH};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const DLL: &str = "xgameruntime.dll";
const UNSUPPORTED: u64 = 0x80070032;
const E_POINTER: u64 = 0x80004003;
const LIMIT: usize = 64;
const MAX_MESSAGE: usize = 1024;

/// Only a provider with a tested ABI and real interface objects may opt in.
/// Version and mode evidence must come from an independently authored fixture.
/// This interface must not be used to supply fabricated platform identity,
/// account, purchase, authentication or entitlement information.
pub trait AuthoredDllProvider: Send + Sync + 'static {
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitRequest {
    pub generation: u8,
    pub gdk_version: u32,
    pub services_version: u32,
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
    terminal: Option<u64>,
    reports: VecDeque<ErrorRecord>,
}

impl State {
    fn initialize(&mut self, admitted: bool) -> u64 {
        if let Some(hr) = self.terminal {
            return hr;
        }
        if !admitted {
            return VERSION_MISMATCH;
        }
        let Some(refs) = self.refs.checked_add(1) else {
            return UNSUPPORTED;
        };
        self.refs = refs;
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

fn request(generation: u8, args: &Win64Args, memory: &GuestMemory) -> Option<InitRequest> {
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
        gdk_version: args.rcx as u32,
        services_version: args.rdx as u32,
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

/// Register all six candidate DLL names only for an explicitly supplied,
/// independently authored provider. Do not use alongside an image backend.
/// No default version profile, class mappings, or successful dummy objects.
/// Registration is separate from the public single-library lifecycle.
pub fn register_authored_dll_contract(
    registry: &mut ImportRegistry,
    provider: Arc<dyn AuthoredDllProvider>,
) -> Result<AuthoredDllContract, &'static str> {
    let names = [
        "InitializeApiImpl",
        "InitializeApiImplEx",
        "InitializeApiImplEx2",
        "QueryApiImpl",
        "UninitializeApiImpl",
        "XErrorReport",
    ];
    if registry.is_image_provider(DLL) || names.iter().any(|name| registry.has_binding(DLL, name)) {
        return Err("runtime export ownership conflict");
    }
    let shared = Arc::new(Mutex::new(State::default()));
    for (generation, name) in names[..3].iter().enumerate() {
        let st = Arc::clone(&shared);
        let provider = Arc::clone(&provider);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let Some(req) = request(generation as u8, a, m) else {
                return Ok(INVALID_ARGUMENT);
            };
            Ok(st.lock().unwrap().initialize(provider.accepts(&req)))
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
    registry.register_with_status(
        DLL,
        "UninitializeApiImpl",
        ServiceStatus::Partial,
        move |_, _, _| {
            let mut state = st.lock().unwrap();
            Ok(state.uninitialize(provider.active_objects()))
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
    Ok(AuthoredDllContract(shared))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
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
        assert_eq!(state.initialize(true), 0);
        assert_eq!(state.initialize(true), 0);
        assert_eq!(state.uninitialize(1), 0);
        assert_eq!(state.uninitialize(1), ACTIVE_OBJECTS);
        assert_eq!(state.initialize(true), ACTIVE_OBJECTS);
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
}
