// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit per-session COM provider dispatch. No built-in private classes.
//! Providers must implement the real ABI, object ownership and any IPC themselves.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
use std::sync::Arc;

const MAX_CLASSES: usize = 64;
const INPROC_OR_LOCAL: u32 = 0x5;
const REMOTE_SERVER: u32 = 0x10;
const E_UNEXPECTED: i32 = 0x8000_ffffu32 as i32;

#[derive(Clone, Copy, Debug)]
pub struct ActivationRequest {
    pub clsid: [u8; 16],
    pub iid: [u8; 16],
    pub class_context: u32,
    pub outer: u64,
    pub teb: u64,
    pub factory: bool,
}

pub enum ActivationResult {
    /// A failure HRESULT, not an invented successful interface.
    Failed(i32),
    /// A real guest-owned interface pointer, with one owned reference.
    /// The provider owns its full vtable, lifetime and apartment semantics.
    Interface(u64),
}

pub trait ComProvider: Send + Sync {
    fn activate(
        &self,
        request: ActivationRequest,
        memory: &mut GuestMemory,
    ) -> Result<ActivationResult, ExitReason>;

    /// Return views of one object, each with one owned reference. Providers
    /// that cannot guarantee shared IUnknown identity leave this unsupported.
    fn activate_multiple(
        &self,
        _request: ActivationRequest,
        _iids: &[[u8; 16]],
        _memory: &mut GuestMemory,
    ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
        Ok(None)
    }

    /// Retire apartment-owned guest views after the last apartment member
    /// uninitializes. Providers without such views keep the default behavior.
    fn retire_inactive(&self, _memory: &mut GuestMemory) -> Result<(), ExitReason> {
        Ok(())
    }
}

pub(super) fn retire_inactive(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let providers: Vec<_> = state
        .com_providers
        .lock()
        .expect("COM providers")
        .values()
        .map(|entry| Arc::clone(&entry.provider))
        .collect();
    // A provider may serve several independently registered classes. Retire
    // its apartment-owned objects once per sweep, not once per registration.
    // Preserve the first-seen order and retain the Arc snapshot outside the lock.
    let mut unique: Vec<Arc<dyn ComProvider>> = Vec::with_capacity(providers.len());
    for provider in providers {
        if !unique
            .iter()
            .any(|previous| Arc::ptr_eq(previous, &provider))
        {
            unique.push(provider);
        }
    }
    for provider in unique {
        provider.retire_inactive(memory)?;
    }
    Ok(())
}

pub(super) struct Entry {
    contexts: u32,
    provider: Arc<dyn ComProvider>,
    enabled: bool,
}

/// One explicit host-owned class provider registration. No discovery or
/// implicit provider is permitted; local-server providers own their IPC.
pub struct ProviderRegistration {
    pub clsid: [u8; 16],
    pub contexts: u32,
    pub provider: Arc<dyn ComProvider>,
}

impl ServicesState {
    /// Register before executing the guest. No discovery, global registration,
    /// authentication substitution, or default providers are performed.
    /// Context 4 is only for a provider which supplies its own real local proxy.
    pub fn install_com_provider(
        &self,
        clsid: [u8; 16],
        contexts: u32,
        provider: Arc<dyn ComProvider>,
    ) -> bool {
        self.install_com_providers(
            vec![ProviderRegistration {
                clsid,
                contexts,
                provider,
            }],
            false,
        )
    }

    /// Atomically install an explicitly supplied provider group. Suspended
    /// entries are invisible to both single and multi-interface activation.
    /// This is a host configuration API, not guest CoRegisterClassObject.
    pub fn install_com_providers(
        &self,
        registrations: Vec<ProviderRegistration>,
        suspended: bool,
    ) -> bool {
        if registrations.is_empty() || registrations.len() > MAX_CLASSES {
            return false;
        }
        let mut seen = std::collections::BTreeSet::new();
        if registrations.iter().any(|r| {
            r.clsid == [0; 16]
                || r.contexts == 0
                || r.contexts & !INPROC_OR_LOCAL != 0
                || !seen.insert(r.clsid)
        }) {
            return false;
        }
        let mut entries = self.com_providers.lock().expect("COM providers");
        if registrations.len() > MAX_CLASSES.saturating_sub(entries.len())
            || registrations.iter().any(|r| entries.contains_key(&r.clsid))
        {
            return false;
        }
        for r in registrations {
            entries.insert(
                r.clsid,
                Entry {
                    contexts: r.contexts,
                    provider: r.provider,
                    enabled: !suspended,
                },
            );
        }
        true
    }

    /// Change visibility of an explicit group atomically. Existing acquired
    /// interfaces retain their provider-defined ownership and lifetime.
    pub fn set_com_providers_enabled(&self, classes: &[[u8; 16]], enabled: bool) -> bool {
        if classes.is_empty() || classes.len() > MAX_CLASSES {
            return false;
        }
        let mut entries = self.com_providers.lock().expect("COM providers");
        if classes.iter().any(|id| !entries.contains_key(id)) {
            return false;
        }
        for id in classes {
            entries.get_mut(id).expect("validated provider").enabled = enabled;
        }
        true
    }

    /// Remove a registration from future dispatch. Drop the registry's Arc
    /// outside the registry lock; providers may have custom destructors.
    pub fn revoke_com_provider(&self, clsid: [u8; 16]) -> bool {
        let removed = {
            let mut entries = self.com_providers.lock().expect("COM providers");
            entries.remove(&clsid)
        };
        removed.is_some()
    }
}

// PHOENIX XIX public COM interface validation.
// Windows GUID memory order. Known public interfaces require their complete
// inherited vtable span. Unknown interfaces retain only the IUnknown check;
// the explicit provider is responsible for their complete ABI and ownership.
const IID_ICLASSFACTORY: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_ISEQUENTIALSTREAM: [u8; 16] = [
    0x30, 0x3a, 0x73, 0x0c, 0x2a, 0x9c, 0xce, 0x11, 0xad, 0xe5, 0, 0xaa, 0, 0x44, 0x77, 0x3d,
];
const IID_ISTREAM: [u8; 16] = [0x0c, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;

// PHOENIX LIII public Automation vtable coverage.
// Standard interface identities only; no class registration or activation override.
const IID_IDISPATCH: [u8; 16] = [0, 4, 2, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_IENUMVARIANT: [u8; 16] = [4, 4, 2, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];

fn required_interface_slots(iid: &[u8; 16]) -> u64 {
    match *iid {
        IID_ICLASSFACTORY | IID_ISEQUENTIALSTREAM => 5,
        IID_IDISPATCH | IID_IENUMVARIANT => 7,
        IID_ISTREAM => 14,
        _ => 3,
    }
}

fn validate_interface(memory: &GuestMemory, pointer: u64, iid: &[u8; 16]) -> bool {
    let slots = required_interface_slots(iid);
    pointer != 0
        && memory
            .read_u64(pointer)
            .ok()
            .filter(|table| *table != 0)
            .is_some_and(|table| {
                (0..slots).all(|i| {
                    table
                        .checked_add(i * 8)
                        .and_then(|at| memory.read_u64(at).ok())
                        .is_some_and(|method| {
                            method != 0 && memory.fetch_instruction_byte(method).is_ok()
                        })
                })
            })
}

fn fail_multi(
    memory: &mut GuestMemory,
    output: u64,
    count: usize,
    hr: i32,
) -> Result<Option<i32>, ExitReason> {
    // Caller preflights the complete array before invoking any provider.
    // Preserve pIID and padding; publish only pItf and hr.
    for i in 0..count {
        let at = output + i as u64 * 24;
        memory
            .write_u64(at + 8, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(at + 16, hr as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(Some(hr))
}

// Opt-in diagnostic distinguishes unavailable class, suspended class and
// incompatible context. It does not change activation or load a provider.
fn lookup_provider(
    state: &ServicesState,
    request: ActivationRequest,
) -> Option<Arc<dyn ComProvider>> {
    let entries = state.com_providers.lock().expect("COM providers");
    let (provider, reason) = match entries.get(&request.clsid) {
        None => (None, "not-registered"),
        Some(entry) if !entry.enabled => (None, "suspended"),
        Some(entry) if entry.contexts & request.class_context == 0 => (None, "context-mismatch"),
        Some(entry) => (Some(Arc::clone(&entry.provider)), "selected"),
    };
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!(
            "[com-provider] reason={reason} clsid-bytes={:02x?} iid-bytes={:02x?} context={:#x} factory={}",
            request.clsid, request.iid, request.class_context, request.factory
        );
    }
    provider
}

pub(super) fn activate(
    context: &mut ServiceContext<'_>,
    request: ActivationRequest,
    output: u64,
) -> Result<Option<i32>, ExitReason> {
    if request.class_context & REMOTE_SERVER != 0 {
        return Ok(None);
    }
    let Some(provider) = lookup_provider(context.state, request) else {
        return Ok(None);
    };
    context
        .memory
        .check_write(output, 8)
        .map_err(ExitReason::MemoryFault)?;
    context
        .memory
        .write_u64(output, 0)
        .map_err(ExitReason::MemoryFault)?;
    match provider.activate(request, context.memory)? {
        ActivationResult::Failed(hr) => {
            context
                .memory
                .write_u64(output, 0)
                .map_err(ExitReason::MemoryFault)?;
            Ok(Some(if hr < 0 { hr } else { E_UNEXPECTED }))
        }
        ActivationResult::Interface(pointer) => {
            // This bridge admits guest-backed interfaces only. Never return a
            // host pointer, NULL success or an unreadable/unexecutable vtable.
            let valid = validate_interface(context.memory, pointer, &request.iid);
            if !valid {
                if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                    eprintln!(
                        "[com-provider] reason=invalid-interface iid-bytes={:02x?} required-slots={}",
                        request.iid,
                        required_interface_slots(&request.iid)
                    );
                }
                context
                    .memory
                    .write_u64(output, 0)
                    .map_err(ExitReason::MemoryFault)?;
                return Ok(Some(E_UNEXPECTED));
            }
            context
                .memory
                .write_u64(output, pointer)
                .map_err(ExitReason::MemoryFault)?;
            Ok(Some(0))
        }
    }
}

pub(super) fn activate_multiple(
    context: &mut ServiceContext<'_>,
    request: ActivationRequest,
    iids: &[[u8; 16]],
    output: u64,
) -> Result<Option<i32>, ExitReason> {
    if request.class_context & REMOTE_SERVER != 0 {
        return Ok(None);
    }
    if iids.is_empty() || iids.len() > 64 || output == 0 {
        return Ok(Some(super::com::E_INVALIDARG));
    }
    context
        .memory
        .check_write(output, iids.len() * 24)
        .map_err(ExitReason::MemoryFault)?;
    let Some(provider) = lookup_provider(context.state, request) else {
        return Ok(None);
    };
    let Some(views) = provider.activate_multiple(request, iids, context.memory)? else {
        return fail_multi(context.memory, output, iids.len(), E_NOINTERFACE);
    };
    if views.len() != iids.len() {
        return fail_multi(context.memory, output, iids.len(), E_UNEXPECTED);
    }
    let mut successes = 0;
    for (index, view) in views.into_iter().enumerate() {
        let slot = output + index as u64 * 24;
        let (pointer, hr) = match view {
            ActivationResult::Failed(hr) if hr < 0 => (0, hr),
            ActivationResult::Failed(_) => (0, E_UNEXPECTED),
            ActivationResult::Interface(pointer) => {
                let valid = validate_interface(context.memory, pointer, &iids[index]);
                if valid {
                    successes += 1;
                    (pointer, 0)
                } else {
                    (0, E_UNEXPECTED)
                }
            }
        };
        context
            .memory
            .write_u64(slot + 8, pointer)
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_u32(slot + 16, hr as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(Some(if successes == iids.len() {
        0
    } else if successes == 0 {
        0x8000_4002u32 as i32
    } else {
        0x0008_0012
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CLASS: [u8; 16] = [0x91; 16];
    const IID: [u8; 16] = [0x92; 16];
    const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
    struct RefusingProvider(AtomicUsize);
    impl ComProvider for RefusingProvider {
        fn activate(
            &self,
            request: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            assert_eq!(request.clsid, CLASS);
            assert_eq!(request.iid, IID);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ActivationResult::Failed(E_NOINTERFACE))
        }
    }

    #[test]
    fn phoenix_xxx_provider_lookup_context_and_visibility() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let provider = Arc::new(RefusingProvider(AtomicUsize::new(0)));
        let mut request = ActivationRequest {
            clsid: CLASS,
            iid: IID,
            class_context: 4,
            outer: 0,
            teb: 0x30000,
            factory: false,
        };
        assert!(super::lookup_provider(&state, request).is_none());
        assert!(state.install_com_provider(CLASS, 4, provider.clone()));
        assert!(super::lookup_provider(&state, request).is_some());
        request.class_context = 5;
        assert!(super::lookup_provider(&state, request).is_some());
        request.class_context = 1;
        assert!(super::lookup_provider(&state, request).is_none());
        request.class_context = 4;
        assert!(state.set_com_providers_enabled(&[CLASS], false));
        assert!(super::lookup_provider(&state, request).is_none());
        assert!(state.set_com_providers_enabled(&[CLASS], true));
        assert!(super::lookup_provider(&state, request).is_some());
        assert!(state.revoke_com_provider(CLASS));
        assert!(super::lookup_provider(&state, request).is_none());
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn phoenix_provider_routes_only_explicit_class_and_context() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let provider = Arc::new(RefusingProvider(AtomicUsize::new(0)));
        assert!(state.install_com_provider(CLASS, 4, provider.clone()));
        assert!(!state.install_com_provider(CLASS, 4, provider.clone()));
        assert!(!state.install_com_provider([0; 16], 4, provider.clone()));
        assert!(!state.install_com_provider([3; 16], 16, provider.clone()));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut context = ServiceContext {
            state: &state,
            teb: 0x30000,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_initialize_ex(&mut context, 0, 0),
            Ok(0)
        );
        context.memory.write_bytes(0x10000, &CLASS).unwrap();
        context.memory.write_bytes(0x10020, &IID).unwrap();
        context.memory.write_u64(0x10040, 0xdead).unwrap();
        assert_eq!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 1, 0x10020, 0x10040),
            Ok(super::super::com::REGDB_E_CLASSNOTREG)
        );
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 4, 0x10020, 0x10040),
            Ok(E_NOINTERFACE)
        );
        assert_eq!(context.memory.read_u64(0x10040), Ok(0));
        assert_eq!(
            super::super::com::co_get_class_object(&mut context, 0x10000, 4, 0, 0x10020, 0x10040),
            Ok(E_NOINTERFACE)
        );
        assert_eq!(provider.0.load(Ordering::SeqCst), 2);
        context.memory.write_bytes(0x10000, &[0x93; 16]).unwrap();
        assert_eq!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 4, 0x10020, 0x10040),
            Ok(super::super::com::REGDB_E_CLASSNOTREG)
        );
        assert_eq!(provider.0.load(Ordering::SeqCst), 2);
    }

    struct InvalidProvider;
    impl ComProvider for InvalidProvider {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Interface(0))
        }
    }
    #[test]
    fn phoenix_provider_rejects_null_success() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.install_com_provider(CLASS, 1, Arc::new(InvalidProvider)));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut context = ServiceContext {
            state: &state,
            teb: 0x30000,
            memory: &mut memory,
        };
        let request = ActivationRequest {
            clsid: CLASS,
            iid: IID,
            class_context: 1,
            outer: 0,
            teb: context.teb,
            factory: false,
        };
        assert_eq!(
            activate(&mut context, request, 0x10000),
            Ok(Some(E_UNEXPECTED))
        );
        assert_eq!(context.memory.read_u64(0x10000), Ok(0));
    }

    struct MultiProvider;
    impl ComProvider for MultiProvider {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_NOINTERFACE))
        }
        fn activate_multiple(
            &self,
            request: ActivationRequest,
            iids: &[[u8; 16]],
            _: &mut GuestMemory,
        ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            assert_eq!(request.clsid, CLASS);
            assert_eq!(iids, &[IID, [0x94; 16]]);
            Ok(Some(vec![
                ActivationResult::Interface(0x10100),
                ActivationResult::Failed(E_NOINTERFACE),
            ]))
        }
    }

    #[test]
    fn provider_multi_interface_reports_partial_success_and_validates_guest_view() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.install_com_provider(CLASS, 1, Arc::new(MultiProvider)));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x20000, 1, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        memory.write_u64(0x10100, 0x10200).unwrap();
        for offset in [0, 8, 16] {
            memory.write_u64(0x10200 + offset, 0x20000).unwrap();
        }
        let mut context = ServiceContext {
            state: &state,
            teb: 0x30000,
            memory: &mut memory,
        };
        let request = ActivationRequest {
            clsid: CLASS,
            iid: IID,
            class_context: 1,
            outer: 0,
            teb: context.teb,
            factory: false,
        };
        assert_eq!(
            activate_multiple(&mut context, request, &[IID, [0x94; 16]], 0x10300),
            Ok(Some(0x0008_0012))
        );
        assert_eq!(context.memory.read_u64(0x10308), Ok(0x10100));
        assert_eq!(context.memory.read_u32(0x10310), Ok(0));
        assert_eq!(context.memory.read_u64(0x10320), Ok(0));
        assert_eq!(context.memory.read_u32(0x10328), Ok(E_NOINTERFACE as u32));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch02_com_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probe(AtomicUsize);
    impl ComProvider for Probe {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_UNEXPECTED))
        }
        fn activate_multiple(
            &self,
            _: ActivationRequest,
            _: &[[u8; 16]],
            _: &mut GuestMemory,
        ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(vec![ActivationResult::Interface(0)]))
        }
    }

    #[test]
    fn phoenix_xvii_batch02_com_multi_preflight_and_remote_refusal() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let probe = Arc::new(Probe(AtomicUsize::new(0)));
        assert!(state.install_com_provider([1; 16], 1, probe.clone()));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        let mut req = ActivationRequest {
            clsid: [1; 16],
            iid: [2; 16],
            class_context: 1 | REMOTE_SERVER,
            outer: 0,
            teb: 1,
            factory: false,
        };
        assert_eq!(
            activate_multiple(&mut ctx, req, &[[2; 16]], 0x10000),
            Ok(None)
        );
        req.class_context = 1;
        assert!(activate_multiple(&mut ctx, req, &[[2; 16]], 0x10ff8).is_err());
        assert_eq!(probe.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            activate_multiple(&mut ctx, req, &[[2; 16]], 0x10000),
            Ok(Some(0x8000_4002u32 as i32))
        );
        assert_eq!(ctx.memory.read_u64(0x10008), Ok(0));
        assert_eq!(ctx.memory.read_u32(0x10010), Ok(E_UNEXPECTED as u32));
        assert_eq!(probe.0.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod phoenix_xviii_lifecycle_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Original test-only class identifiers. No system class impersonation.
    const A: [u8; 16] = [0x71; 16];
    const B: [u8; 16] = [0x72; 16];
    const UNKNOWN: [u8; 16] = [0x73; 16];
    const IID: [u8; 16] = [0x74; 16];
    const REFUSED: i32 = 0x8000_4002u32 as i32;

    struct Probe(AtomicUsize);
    impl ComProvider for Probe {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ActivationResult::Failed(REFUSED))
        }
        fn activate_multiple(
            &self,
            _: ActivationRequest,
            iids: &[[u8; 16]],
            _: &mut GuestMemory,
        ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(
                iids.iter()
                    .map(|_| ActivationResult::Failed(REFUSED))
                    .collect(),
            ))
        }
    }
    fn setup() -> (Arc<ServicesState>, GuestMemory, Arc<Probe>) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        (state, memory, Arc::new(Probe(AtomicUsize::new(0))))
    }
    fn registration(id: [u8; 16], provider: &Arc<Probe>) -> ProviderRegistration {
        ProviderRegistration {
            clsid: id,
            contexts: 1,
            provider: provider.clone(),
        }
    }
    fn request(id: [u8; 16]) -> ActivationRequest {
        ActivationRequest {
            clsid: id,
            iid: IID,
            class_context: 1,
            outer: 0,
            teb: 1,
            factory: false,
        }
    }
    #[test]
    fn group_registration_is_atomic() {
        let (state, mut memory, provider) = setup();
        assert!(state.install_com_provider(A, 1, provider.clone()));
        assert!(!state.install_com_providers(
            vec![registration(B, &provider), registration(A, &provider)],
            false
        ));
        assert!(!state.install_com_providers(
            vec![registration(B, &provider), registration(B, &provider)],
            false
        ));
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(activate(&mut ctx, request(B), 0x10000), Ok(None));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn suspended_group_controls_both_activation_paths() {
        let (state, mut memory, provider) = setup();
        assert!(state.install_com_providers(
            vec![registration(A, &provider), registration(B, &provider)],
            true
        ));
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert_eq!(
            activate_multiple(&mut ctx, request(B), &[IID], 0x10020),
            Ok(None)
        );
        assert!(!state.set_com_providers_enabled(&[A, UNKNOWN], true));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
        assert!(state.set_com_providers_enabled(&[A, B], true));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(
            activate_multiple(&mut ctx, request(B), &[IID], 0x10020),
            Ok(Some(REFUSED))
        );
        assert!(state.set_com_providers_enabled(&[A], false));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert_eq!(activate(&mut ctx, request(B), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(provider.0.load(Ordering::SeqCst), 3);
    }
    #[test]
    fn revocation_preserves_external_owner_and_allows_reregistration() {
        let (state, mut memory, provider) = setup();
        assert!(state.install_com_provider(A, 1, provider.clone()));
        assert_eq!(Arc::strong_count(&provider), 2);
        assert!(state.revoke_com_provider(A));
        assert_eq!(Arc::strong_count(&provider), 1);
        assert!(!state.revoke_com_provider(A));
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert!(state.install_com_provider(A, 1, provider.clone()));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod phoenix_xix_validation_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn memory() -> GuestMemory {
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region_with_data(0x20000, 1, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        m.write_u64(0x10100, 0x10200).unwrap();
        m
    }
    fn slots(m: &mut GuestMemory, n: u64) {
        for i in 0..n {
            m.write_u64(0x10200 + i * 8, 0x20000).unwrap();
        }
    }
    #[test]
    fn phoenix_liii_automation_requires_complete_vtable() {
        for iid in [IID_IDISPATCH, IID_IENUMVARIANT] {
            let mut m = memory();
            slots(&mut m, 3);
            assert!(!validate_interface(&m, 0x10100, &iid));
            slots(&mut m, 6);
            assert!(!validate_interface(&m, 0x10100, &iid));
            slots(&mut m, 7);
            assert!(validate_interface(&m, 0x10100, &iid));
            for i in 0..7 {
                m.write_u64(0x10200 + i * 8, 0x10000).unwrap();
                assert!(!validate_interface(&m, 0x10100, &iid));
                m.write_u64(0x10200 + i * 8, 0x20000).unwrap();
            }
        }
    }

    struct AutomationTestProvider;
    impl ComProvider for AutomationTestProvider {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Interface(0x10100))
        }
    }

    #[test]
    fn phoenix_liii_activation_rejects_incomplete_automation_output() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.install_com_provider([0x76; 16], 1, Arc::new(AutomationTestProvider)));
        let mut m = memory();
        slots(&mut m, 6);
        m.write_u64(0x10300, 0xfeedface).unwrap();
        let req = ActivationRequest {
            clsid: [0x76; 16],
            iid: IID_IDISPATCH,
            class_context: 1,
            outer: 0,
            teb: 1,
            factory: false,
        };
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(activate(&mut ctx, req, 0x10300), Ok(Some(E_UNEXPECTED)));
        assert_eq!(ctx.memory.read_u64(0x10300), Ok(0));
        // Structural test only: executable placeholders are not an actual COM implementation.
        slots(ctx.memory, 7);
        assert_eq!(activate(&mut ctx, req, 0x10300), Ok(Some(0)));
        assert_eq!(ctx.memory.read_u64(0x10300), Ok(0x10100));
    }

    #[test]
    fn public_vtables_require_all_inherited_slots() {
        let mut m = memory();
        slots(&mut m, 3);
        assert!(validate_interface(&m, 0x10100, &[0x92; 16]));
        assert!(!validate_interface(&m, 0x10100, &IID_ICLASSFACTORY));
        assert!(!validate_interface(&m, 0x10100, &IID_ISEQUENTIALSTREAM));
        slots(&mut m, 5);
        assert!(validate_interface(&m, 0x10100, &IID_ICLASSFACTORY));
        assert!(validate_interface(&m, 0x10100, &IID_ISEQUENTIALSTREAM));
        assert!(!validate_interface(&m, 0x10100, &IID_ISTREAM));
        slots(&mut m, 14);
        assert!(validate_interface(&m, 0x10100, &IID_ISTREAM));
        m.write_u64(0x10200 + 13 * 8, 0x10000).unwrap();
        assert!(!validate_interface(&m, 0x10100, &IID_ISTREAM));
        assert!(!validate_interface(&m, 0, &IID_ICLASSFACTORY));
    }
    struct NoMulti;
    impl ComProvider for NoMulti {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_NOINTERFACE))
        }
    }
    struct BadCount;
    impl ComProvider for BadCount {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_NOINTERFACE))
        }
        fn activate_multiple(
            &self,
            _: ActivationRequest,
            _: &[[u8; 16]],
            _: &mut GuestMemory,
        ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            Ok(Some(vec![]))
        }
    }
    fn request() -> ActivationRequest {
        ActivationRequest {
            clsid: [0x75; 16],
            iid: IID_ICLASSFACTORY,
            class_context: 4,
            outer: 0,
            teb: 1,
            factory: true,
        }
    }
    #[test]
    fn multi_failure_publishes_each_hresult_and_preserves_iid() {
        for (provider, hr) in [
            (Arc::new(NoMulti) as Arc<dyn ComProvider>, E_NOINTERFACE),
            (Arc::new(BadCount) as Arc<dyn ComProvider>, E_UNEXPECTED),
        ] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            assert!(state.install_com_provider([0x75; 16], 4, provider));
            let mut m = memory();
            for i in 0..2u64 {
                let at = 0x10300 + i * 24;
                m.write_u64(at, 0x10000 + i * 16).unwrap();
                m.write_u64(at + 8, 0).unwrap();
                m.write_u32(at + 16, 0).unwrap();
                m.write_u32(at + 20, 0xfeedface).unwrap();
            }
            let mut ctx = ServiceContext {
                state: &state,
                teb: 1,
                memory: &mut m,
            };
            assert_eq!(
                activate_multiple(
                    &mut ctx,
                    request(),
                    &[IID_ICLASSFACTORY, IID_ISTREAM],
                    0x10300
                ),
                Ok(Some(hr))
            );
            for i in 0..2u64 {
                let at = 0x10300 + i * 24;
                assert_eq!(ctx.memory.read_u64(at), Ok(0x10000 + i * 16));
                assert_eq!(ctx.memory.read_u64(at + 8), Ok(0));
                assert_eq!(ctx.memory.read_u32(at + 16), Ok(hr as u32));
                assert_eq!(ctx.memory.read_u32(at + 20), Ok(0xfeedface));
            }
        }
    }
    struct IncompleteFactory;
    impl ComProvider for IncompleteFactory {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Interface(0x10100))
        }
        fn activate_multiple(
            &self,
            _: ActivationRequest,
            _: &[[u8; 16]],
            _: &mut GuestMemory,
        ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            Ok(Some(vec![ActivationResult::Interface(0x10100)]))
        }
    }
    #[test]
    fn malformed_factory_rejected_on_both_paths() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.install_com_provider([0x75; 16], 4, Arc::new(IncompleteFactory)));
        let mut m = memory();
        slots(&mut m, 3);
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(
            activate(&mut ctx, request(), 0x10300),
            Ok(Some(E_UNEXPECTED))
        );
        assert_eq!(ctx.memory.read_u64(0x10300), Ok(0));
        assert_eq!(
            activate_multiple(&mut ctx, request(), &[IID_ICLASSFACTORY], 0x10320),
            Ok(Some(E_NOINTERFACE))
        );
        assert_eq!(ctx.memory.read_u64(0x10328), Ok(0));
        assert_eq!(ctx.memory.read_u32(0x10330), Ok(E_UNEXPECTED as u32));
    }
}

// PHOENIX XX: explicitly configured in-process guest COM server activation.
// The embedding application must keep the actual initialized server image
// mapped for the entire session. No module discovery, SCM or local proxy.
#[derive(Clone, Copy, Debug)]
pub struct GuestInprocServer {
    pub clsid: [u8; 16],
    pub dll_get_class_object: u64,
}

use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, Win64Args};

/// Install callbacks once, after the standard service registry is populated.
/// Entries are explicit, session-local and limited to in-process activation.
/// The caller must supply executable exports from authorized, initialized
/// guest modules and retain their mappings. Ordinary registries are unchanged.
pub fn register_guest_inproc_servers(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    servers: &[GuestInprocServer],
) -> bool {
    if servers.is_empty()
        || servers.len() > MAX_CLASSES
        || !registry.can_attach_phoenix_callback("combase.dll", "CoCreateInstance")
        || !registry.can_attach_phoenix_callback("combase.dll", "CoGetClassObject")
    {
        return false;
    }
    let mut entries = std::collections::BTreeMap::new();
    for server in servers {
        if server.clsid == [0; 16]
            || server.dll_get_class_object == 0
            || entries
                .insert(server.clsid, server.dll_get_class_object)
                .is_some()
        {
            return false;
        }
    }
    let entries = Arc::new(entries);
    for (symbol, factory) in [("CoGetClassObject", true), ("CoCreateInstance", false)] {
        let entries = Arc::clone(&entries);
        let state = Arc::clone(state);
        registry.attach_phoenix_callback(
            "combase.dll",
            symbol,
            move |args, teb, memory, scratch| {
                begin_inproc(&state, &entries, factory, args, teb, memory, scratch)
            },
        );
    }
    true
}

/// Explicit class-to-logical-module mapping for a caller-owned, initialized
/// guest COM server. The server must already be loaded before activation.
/// This is an embedding API, not automatic discovery or SCM/RPC support.
#[derive(Clone, Debug)]
pub struct GuestInprocModule {
    pub clsid: [u8; 16],
    pub module: String,
}

pub fn register_guest_inproc_modules(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    servers: &[GuestInprocModule],
) -> bool {
    if servers.is_empty()
        || servers.len() > MAX_CLASSES
        || !registry.can_attach_phoenix_callback("combase.dll", "CoCreateInstance")
        || !registry.can_attach_phoenix_callback("combase.dll", "CoGetClassObject")
    {
        return false;
    }
    let mut entries = std::collections::BTreeMap::new();
    for server in servers {
        let name = server.module.to_ascii_lowercase();
        if server.clsid == [0; 16]
            || name.len() < 5
            || name.len() > 128
            || !name.ends_with(".dll")
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
            || entries.insert(server.clsid, name).is_some()
        {
            return false;
        }
    }
    let entries = Arc::new(entries);
    let catalog = registry.module_catalog.clone();
    for (symbol, factory) in [("CoGetClassObject", true), ("CoCreateInstance", false)] {
        let entries = Arc::clone(&entries);
        let state = Arc::clone(state);
        let catalog = catalog.clone();
        registry.attach_phoenix_callback(
            "combase.dll",
            symbol,
            move |args, teb, memory, scratch| {
                begin_inproc_resolved(&state, factory, args, teb, memory, scratch, |clsid, m| {
                    let name = entries.get(clsid)?;
                    if state.process_shutdown_started() {
                        return None;
                    }
                    catalog.get()?.pin_com_server_export(m, name)
                })
            },
        );
    }
    true
}

fn callback_hr(hr: i32) -> CallbackStart {
    CallbackStart::Return(hr as u32 as u64)
}
fn step_hr(hr: i32) -> CallbackStep {
    CallbackStep::Return(hr as u32 as u64)
}

fn begin_inproc(
    state: &Arc<ServicesState>,
    entries: &std::collections::BTreeMap<[u8; 16], u64>,
    factory: bool,
    args: &Win64Args,
    teb: u64,
    memory: &mut GuestMemory,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    begin_inproc_resolved(state, factory, args, teb, memory, scratch, |clsid, _| {
        entries.get(clsid).copied()
    })
}

fn begin_inproc_resolved(
    state: &Arc<ServicesState>,
    factory: bool,
    args: &Win64Args,
    teb: u64,
    memory: &mut GuestMemory,
    scratch: u64,
    resolve: impl FnOnce(&[u8; 16], &GuestMemory) -> Option<u64>,
) -> Result<CallbackStart, ExitReason> {
    let output = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
    let contexts = if factory {
        args.rdx as u32
    } else {
        args.r8 as u32
    };
    let fallback = |memory: &mut GuestMemory| {
        let mut ctx = ServiceContext { state, teb, memory };
        let hr = if factory {
            super::com::co_get_class_object(&mut ctx, args.rcx, contexts, args.r8, args.r9, output)?
        } else {
            super::com::co_create_instance(&mut ctx, args.rcx, args.rdx, contexts, args.r9, output)?
        };
        Ok(callback_hr(hr))
    };
    // Only in-process contexts, not remote/SCM, and preserve the ordinary
    // handlers for unconfigured identities and unsupported call shapes.
    if contexts & 1 == 0
        || contexts & !0x5 != 0
        || (factory && args.r8 != 0)
        || args.rcx == 0
        || args.r9 == 0
        || output == 0
        || state.com().identity(teb).is_none()
    {
        return fallback(memory);
    }
    let mut clsid = [0; 16];
    memory
        .read_bytes(args.rcx, &mut clsid)
        .map_err(ExitReason::MemoryFault)?;
    let mut iid = [0; 16];
    memory
        .read_bytes(args.r9, &mut iid)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .check_write(output, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(output, 0)
        .map_err(ExitReason::MemoryFault)?;
    let Some(entry) = resolve(&clsid, memory) else {
        if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
            eprintln!(
                "[com-inproc] mapped class unavailable or DLL not loaded clsid-bytes={:02x?} context={:#x}",
                clsid, contexts
            );
        }
        return fallback(memory);
    };
    // Explicitly reject aggregation in this bounded in-process subset.
    if !factory && args.rdx != 0 {
        return Ok(callback_hr(0x8004_0110u32 as i32));
    }
    if memory.fetch_instruction_byte(entry).is_err() {
        if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
            eprintln!(
                "[com-inproc] DllGetClassObject is not executable clsid-bytes={:02x?}",
                clsid
            );
        }
        return Ok(callback_hr(E_UNEXPECTED));
    }
    memory
        .write_bytes(scratch, if factory { &iid } else { &IID_ICLASSFACTORY })
        .map_err(ExitReason::MemoryFault)?;
    Ok(CallbackStart::Call {
        task: Box::new(InprocActivation {
            output,
            scratch,
            iid,
            factory_only: factory,
            phase: InprocPhase::GetFactory,
        }),
        entry,
        args: [args.rcx, scratch, output, 0],
    })
}

enum InprocPhase {
    GetFactory,
    Create { factory: u64, release: u64 },
    Release { object: u64, hr: i32 },
    Done,
}
struct InprocActivation {
    output: u64,
    scratch: u64,
    iid: [u8; 16],
    factory_only: bool,
    phase: InprocPhase,
}
impl CallbackTask for InprocActivation {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let hr = result as u32 as i32;
        match std::mem::replace(&mut self.phase, InprocPhase::Done) {
            InprocPhase::GetFactory => {
                let pointer = memory
                    .read_u64(self.output)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(self.output, 0)
                    .map_err(ExitReason::MemoryFault)?;
                if hr < 0 {
                    return Ok(step_hr(hr));
                }
                let required = if self.factory_only {
                    &self.iid
                } else {
                    &IID_ICLASSFACTORY
                };
                if !validate_interface(memory, pointer, required) {
                    return Ok(step_hr(E_UNEXPECTED));
                }
                if self.factory_only {
                    memory
                        .write_u64(self.output, pointer)
                        .map_err(ExitReason::MemoryFault)?;
                    return Ok(step_hr(hr));
                }
                let vtable = memory.read_u64(pointer).map_err(ExitReason::MemoryFault)?;
                let release = memory
                    .read_u64(vtable + 16)
                    .map_err(ExitReason::MemoryFault)?;
                let create = memory
                    .read_u64(vtable + 24)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_bytes(self.scratch, &self.iid)
                    .map_err(ExitReason::MemoryFault)?;
                self.phase = InprocPhase::Create {
                    factory: pointer,
                    release,
                };
                Ok(CallbackStep::Call {
                    entry: create,
                    args: [pointer, 0, self.scratch, self.output],
                })
            }
            InprocPhase::Create { factory, release } => {
                let pointer = memory
                    .read_u64(self.output)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(self.output, 0)
                    .map_err(ExitReason::MemoryFault)?;
                let (object, hr) = if hr < 0 {
                    (0, hr)
                } else if validate_interface(memory, pointer, &self.iid) {
                    (pointer, hr)
                } else {
                    (0, E_UNEXPECTED)
                };
                self.phase = InprocPhase::Release { object, hr };
                Ok(CallbackStep::Call {
                    entry: release,
                    args: [factory, 0, 0, 0],
                })
            }
            InprocPhase::Release { object, hr } => {
                // Release returns ULONG, not HRESULT. Publish only the retained
                // object's owned reference after the factory has been released.
                let (object, hr) = if hr >= 0 && !validate_interface(memory, object, &self.iid) {
                    (0, E_UNEXPECTED)
                } else {
                    (object, hr)
                };
                memory
                    .write_u64(self.output, object)
                    .map_err(ExitReason::MemoryFault)?;
                Ok(step_hr(hr))
            }
            InprocPhase::Done => Ok(step_hr(E_UNEXPECTED)),
        }
    }
}

#[cfg(test)]
mod phoenix_xx_inproc_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    const OUT: u64 = 0x10040;
    const SCRATCH: u64 = 0x10080;
    const FACTORY: u64 = 0x10100;
    const OBJECT: u64 = 0x10110;
    const ENTRY: u64 = 0x20000;
    fn setup() -> (
        Arc<ServicesState>,
        GuestMemory,
        Win64Args,
        std::collections::BTreeMap<[u8; 16], u64>,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region_with_data(ENTRY, 16, MemoryPermissions::READ_EXECUTE, &[0xc3; 16])
            .unwrap();
        m.write_bytes(0x10000, &[0x67; 16]).unwrap();
        m.write_bytes(0x10020, &[0x68; 16]).unwrap();
        m.write_u64(0x10400 + 40, OUT).unwrap();
        m.write_u64(FACTORY, 0x10200).unwrap();
        m.write_u64(OBJECT, 0x10300).unwrap();
        for i in 0..5 {
            m.write_u64(0x10200 + i * 8, ENTRY + i).unwrap();
        }
        for i in 0..3 {
            m.write_u64(0x10300 + i * 8, ENTRY + i).unwrap();
        }
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(super::super::com::co_initialize_ex(&mut ctx, 0, 2), Ok(0));
        let args = Win64Args {
            rcx: 0x10000,
            rdx: 0,
            r8: 1,
            r9: 0x10020,
            rsp: 0x10400,
        };
        (
            state,
            m,
            args,
            std::collections::BTreeMap::from([([0x67; 16], ENTRY)]),
        )
    }
    #[test]
    fn factory_create_release_preserves_owned_object() {
        let (state, mut m, args, entries) = setup();
        let CallbackStart::Call {
            mut task,
            entry,
            args: call,
        } = begin_inproc(&state, &entries, false, &args, 1, &mut m, SCRATCH).unwrap()
        else {
            panic!("expected DllGetClassObject")
        };
        assert_eq!((entry, call), (ENTRY, [0x10000, SCRATCH, OUT, 0]));
        let mut iid = [0; 16];
        m.read_bytes(SCRATCH, &mut iid).unwrap();
        assert_eq!(iid, IID_ICLASSFACTORY);
        m.write_u64(OUT, FACTORY).unwrap();
        assert!(
            matches!(task.resume(0,1,&mut m).unwrap(), CallbackStep::Call { entry, args } if entry == ENTRY+3 && args == [FACTORY,0,SCRATCH,OUT])
        );
        m.read_bytes(SCRATCH, &mut iid).unwrap();
        assert_eq!(iid, [0x68; 16]);
        m.write_u64(OUT, OBJECT).unwrap();
        assert!(
            matches!(task.resume(0,1,&mut m).unwrap(), CallbackStep::Call { entry, args } if entry == ENTRY+2 && args[0] == FACTORY)
        );
        assert_eq!(m.read_u64(OUT), Ok(0));
        assert!(matches!(
            task.resume(0, 1, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        assert_eq!(m.read_u64(OUT), Ok(OBJECT));
    }
    #[test]
    fn failed_creation_still_releases_factory() {
        let (state, mut m, args, entries) = setup();
        let CallbackStart::Call { mut task, .. } =
            begin_inproc(&state, &entries, false, &args, 1, &mut m, SCRATCH).unwrap()
        else {
            panic!()
        };
        m.write_u64(OUT, FACTORY).unwrap();
        assert!(matches!(
            task.resume(0, 1, &mut m).unwrap(),
            CallbackStep::Call { .. }
        ));
        assert!(
            matches!(task.resume(E_NOINTERFACE as u32 as u64,1,&mut m).unwrap(),CallbackStep::Call{entry,..} if entry==ENTRY+2)
        );
        assert!(
            matches!(task.resume(7,1,&mut m).unwrap(),CallbackStep::Return(hr) if hr==E_NOINTERFACE as u32 as u64)
        );
        assert_eq!(m.read_u64(OUT), Ok(0));
    }
    #[test]
    fn class_lookup_transfers_factory_and_unregistered_is_unchanged() {
        let (state, mut m, mut args, entries) = setup();
        args.rdx = 1;
        args.r8 = 0;
        m.write_bytes(args.r9, &IID_ICLASSFACTORY).unwrap();
        let CallbackStart::Call { mut task, .. } =
            begin_inproc(&state, &entries, true, &args, 1, &mut m, SCRATCH).unwrap()
        else {
            panic!()
        };
        m.write_u64(OUT, FACTORY).unwrap();
        assert!(matches!(
            task.resume(0, 1, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        assert_eq!(m.read_u64(OUT), Ok(FACTORY));
        m.write_bytes(args.rcx, &[0x69; 16]).unwrap();
        assert!(
            matches!(begin_inproc(&state,&entries,true,&args,1,&mut m,SCRATCH).unwrap(),CallbackStart::Return(hr) if hr==super::super::com::REGDB_E_CLASSNOTREG as u32 as u64)
        );
        assert_eq!(m.read_u64(OUT), Ok(0));
    }
}

#[cfg(test)]
mod phoenix_lxii_provider_lifecycle_tests {
    use super::*;
    use crate::services::MockClock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct RetirementProbe(AtomicUsize);
    impl ComProvider for RetirementProbe {
        fn activate(
            &self,
            _: ActivationRequest,
            _: &mut GuestMemory,
        ) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_NOINTERFACE))
        }
        fn retire_inactive(&self, _: &mut GuestMemory) -> Result<(), ExitReason> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn phoenix_lxii_shared_provider_retired_once_per_sweep() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let shared = Arc::new(RetirementProbe::default());
        let distinct = Arc::new(RetirementProbe::default());
        assert!(state.install_com_provider([0xa1; 16], 1, shared.clone()));
        assert!(state.install_com_provider([0xa2; 16], 4, shared.clone()));
        assert!(state.install_com_provider([0xa3; 16], 1, distinct.clone()));
        retire_inactive(&state, &mut memory).unwrap();
        assert_eq!(shared.0.load(Ordering::SeqCst), 1);
        assert_eq!(distinct.0.load(Ordering::SeqCst), 1);
        assert!(state.revoke_com_provider([0xa1; 16]));
        retire_inactive(&state, &mut memory).unwrap();
        assert_eq!(shared.0.load(Ordering::SeqCst), 2);
        assert_eq!(distinct.0.load(Ordering::SeqCst), 2);
        assert!(state.revoke_com_provider([0xa2; 16]));
        retire_inactive(&state, &mut memory).unwrap();
        assert_eq!(shared.0.load(Ordering::SeqCst), 2);
        assert_eq!(distinct.0.load(Ordering::SeqCst), 3);
    }
}
