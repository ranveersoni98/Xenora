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
            vec![ProviderRegistration { clsid, contexts, provider }], false,
        )
    }

    /// Atomically install an explicitly supplied provider group. Suspended
    /// entries are invisible to both single and multi-interface activation.
    /// This is a host configuration API, not guest CoRegisterClassObject.
    pub fn install_com_providers(
        &self, registrations: Vec<ProviderRegistration>, suspended: bool,
    ) -> bool {
        if registrations.is_empty() || registrations.len() > MAX_CLASSES {
            return false;
        }
        let mut seen = std::collections::BTreeSet::new();
        if registrations.iter().any(|r| r.clsid == [0; 16]
            || r.contexts == 0 || r.contexts & !INPROC_OR_LOCAL != 0
            || !seen.insert(r.clsid)) {
            return false;
        }
        let mut entries = self.com_providers.lock().expect("COM providers");
        if registrations.len() > MAX_CLASSES.saturating_sub(entries.len())
            || registrations.iter().any(|r| entries.contains_key(&r.clsid)) {
            return false;
        }
        for r in registrations {
            entries.insert(r.clsid, Entry { contexts: r.contexts,
                provider: r.provider, enabled: !suspended });
        }
        true
    }

    /// Change visibility of an explicit group atomically. Existing acquired
    /// interfaces retain their provider-defined ownership and lifetime.
    pub fn set_com_providers_enabled(&self, classes: &[[u8; 16]], enabled: bool) -> bool {
        if classes.is_empty() || classes.len() > MAX_CLASSES { return false; }
        let mut entries = self.com_providers.lock().expect("COM providers");
        if classes.iter().any(|id| !entries.contains_key(id)) { return false; }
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

pub(super) fn activate(
    context: &mut ServiceContext<'_>,
    request: ActivationRequest,
    output: u64,
) -> Result<Option<i32>, ExitReason> {
    if request.class_context & REMOTE_SERVER != 0 {
        return Ok(None);
    }
    let provider = {
        let entries = context.state.com_providers.lock().expect("COM providers");
        let Some(entry) = entries.get(&request.clsid) else {
            return Ok(None);
        };
        if !entry.enabled || entry.contexts & request.class_context == 0 {
            return Ok(None);
        }
        Arc::clone(&entry.provider)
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
            let valid = (|| -> Option<()> {
                if pointer == 0 {
                    return None;
                }
                let table = context.memory.read_u64(pointer).ok()?;
                if table == 0 {
                    return None;
                }
                for offset in [0u64, 8, 16] {
                    let method = context.memory.read_u64(table.checked_add(offset)?).ok()?;
                    if method == 0 {
                        return None;
                    }
                    context.memory.fetch_instruction_byte(method).ok()?;
                }
                Some(())
            })()
            .is_some();
            if !valid {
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
    context.memory.check_write(output, iids.len() * 24).map_err(ExitReason::MemoryFault)?;
    let provider = {
        let entries = context.state.com_providers.lock().expect("COM providers");
        let Some(entry) = entries.get(&request.clsid) else { return Ok(None) };
        if !entry.enabled || entry.contexts & request.class_context == 0 { return Ok(None) }
        Arc::clone(&entry.provider)
    };
    let Some(views) = provider.activate_multiple(request, iids, context.memory)? else {
        return Ok(Some(0x8000_4002u32 as i32));
    };
    if views.len() != iids.len() { return Ok(Some(E_UNEXPECTED)); }
    let mut successes = 0;
    for (index, view) in views.into_iter().enumerate() {
        let slot = output + index as u64 * 24;
        let (pointer, hr) = match view {
            ActivationResult::Failed(hr) if hr < 0 => (0, hr),
            ActivationResult::Failed(_) => (0, E_UNEXPECTED),
            ActivationResult::Interface(pointer) => {
                let valid = pointer != 0 && context.memory.read_u64(pointer).ok().filter(|table| *table != 0)
                    .is_some_and(|table| (0..3).all(|i| {
                        table.checked_add(i * 8).and_then(|at| context.memory.read_u64(at).ok()).is_some_and(|method| {
                            method != 0 && context.memory.fetch_instruction_byte(method).is_ok()
                        })
                    }));
                if valid { successes += 1; (pointer, 0) } else { (0, E_UNEXPECTED) }
            }
        };
        context.memory.write_u64(slot + 8, pointer).map_err(ExitReason::MemoryFault)?;
        context.memory.write_u32(slot + 16, hr as u32).map_err(ExitReason::MemoryFault)?;
    }
    Ok(Some(if successes == iids.len() { 0 } else if successes == 0 {
        0x8000_4002u32 as i32
    } else { 0x0008_0012 }))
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
        fn activate(&self, _: ActivationRequest, _: &mut GuestMemory) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_NOINTERFACE))
        }
        fn activate_multiple(&self, request: ActivationRequest, iids: &[[u8; 16]], _: &mut GuestMemory)
            -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            assert_eq!(request.clsid, CLASS);
            assert_eq!(iids, &[IID, [0x94; 16]]);
            Ok(Some(vec![ActivationResult::Interface(0x10100), ActivationResult::Failed(E_NOINTERFACE)]))
        }
    }

    #[test]
    fn provider_multi_interface_reports_partial_success_and_validates_guest_view() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.install_com_provider(CLASS, 1, Arc::new(MultiProvider)));
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region_with_data(0x20000, 1, MemoryPermissions::READ_EXECUTE, &[0xc3]).unwrap();
        memory.write_u64(0x10100, 0x10200).unwrap();
        for offset in [0, 8, 16] { memory.write_u64(0x10200 + offset, 0x20000).unwrap(); }
        let mut context = ServiceContext { state: &state, teb: 0x30000, memory: &mut memory };
        let request = ActivationRequest { clsid: CLASS, iid: IID, class_context: 1, outer: 0,
            teb: context.teb, factory: false };
        assert_eq!(activate_multiple(&mut context, request, &[IID, [0x94; 16]], 0x10300), Ok(Some(0x0008_0012)));
        assert_eq!(context.memory.read_u64(0x10308), Ok(0x10100));
        assert_eq!(context.memory.read_u32(0x10310), Ok(0));
        assert_eq!(context.memory.read_u64(0x10320), Ok(0));
        assert_eq!(context.memory.read_u32(0x10328), Ok(E_NOINTERFACE as u32));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch02_com_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probe(AtomicUsize);
    impl ComProvider for Probe {
        fn activate(&self, _: ActivationRequest, _: &mut GuestMemory) -> Result<ActivationResult, ExitReason> {
            Ok(ActivationResult::Failed(E_UNEXPECTED))
        }
        fn activate_multiple(&self, _: ActivationRequest, _: &[[u8; 16]], _: &mut GuestMemory)
            -> Result<Option<Vec<ActivationResult>>, ExitReason> {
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
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        let mut req = ActivationRequest { clsid: [1; 16], iid: [2; 16], class_context: 1 | REMOTE_SERVER,
            outer: 0, teb: 1, factory: false };
        assert_eq!(activate_multiple(&mut ctx, req, &[[2;16]], 0x10000), Ok(None));
        req.class_context = 1;
        assert!(activate_multiple(&mut ctx, req, &[[2;16]], 0x10ff8).is_err());
        assert_eq!(probe.0.load(Ordering::SeqCst), 0);
        assert_eq!(activate_multiple(&mut ctx, req, &[[2;16]], 0x10000), Ok(Some(0x8000_4002u32 as i32)));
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
        fn activate(&self, _: ActivationRequest, _: &mut GuestMemory)
            -> Result<ActivationResult, ExitReason> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ActivationResult::Failed(REFUSED))
        }
        fn activate_multiple(&self, _: ActivationRequest, iids: &[[u8; 16]],
            _: &mut GuestMemory) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(iids.iter().map(|_| ActivationResult::Failed(REFUSED)).collect()))
        }
    }
    fn setup() -> (Arc<ServicesState>, GuestMemory, Arc<Probe>) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        (state, memory, Arc::new(Probe(AtomicUsize::new(0))))
    }
    fn registration(id: [u8;16], provider: &Arc<Probe>) -> ProviderRegistration {
        ProviderRegistration { clsid: id, contexts: 1, provider: provider.clone() }
    }
    fn request(id: [u8;16]) -> ActivationRequest {
        ActivationRequest { clsid: id, iid: IID, class_context: 1, outer: 0,
            teb: 1, factory: false }
    }
    #[test]
    fn group_registration_is_atomic() {
        let (state, mut memory, provider) = setup();
        assert!(state.install_com_provider(A, 1, provider.clone()));
        assert!(!state.install_com_providers(vec![registration(B, &provider),
            registration(A, &provider)], false));
        assert!(!state.install_com_providers(vec![registration(B, &provider),
            registration(B, &provider)], false));
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(activate(&mut ctx, request(B), 0x10000), Ok(None));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn suspended_group_controls_both_activation_paths() {
        let (state, mut memory, provider) = setup();
        assert!(state.install_com_providers(vec![registration(A, &provider),
            registration(B, &provider)], true));
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert_eq!(activate_multiple(&mut ctx, request(B), &[IID], 0x10020), Ok(None));
        assert!(!state.set_com_providers_enabled(&[A, UNKNOWN], true));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
        assert!(state.set_com_providers_enabled(&[A, B], true));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(activate_multiple(&mut ctx, request(B), &[IID], 0x10020), Ok(Some(REFUSED)));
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
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(None));
        assert!(state.install_com_provider(A, 1, provider.clone()));
        assert_eq!(activate(&mut ctx, request(A), 0x10000), Ok(Some(REFUSED)));
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    }
}
