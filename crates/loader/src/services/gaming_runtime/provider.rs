// SPDX-License-Identifier: GPL-3.0-or-later

//! Session-local synthetic runtime interface provider.
//!
//! This is Xenora's own fixture contract, not a Microsoft wire ABI. A guest
//! acquires one of these objects through the authored `QueryApiImpl` export.
//! The object is a guest-backed COM view: its vtable contains Xenora service
//! trampolines, its reference count lives in guest memory, and its storage is
//! a private guest heap allocation released by `Release`.
//!
//! The interface identities below are original to Xenora. They exist so an
//! independently authored fixture can exercise interface acquisition, identity,
//! reference counting and destruction without inventing a private GDK GUID.

use super::ServicesState;
use super::authored_dll_contract::{AuthoredDllProvider, InitRequest};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Weak};

/// Original synthetic class identity: "XENORARTDIAG".
pub const DIAGNOSTICS_CLASS: [u8; 16] = *b"XENORARTDIAG\0\0\0\x01";
/// Original synthetic diagnostics interface identity: "XENORARTIDENT".
pub const DIAGNOSTICS_IID: [u8; 16] = *b"XENORARTIDENT\0\0\x02";

/// The stable identity of Xenora's synthetic runtime module. This is not a
/// console module handle; it only names this fixture module inside the guest.
pub const SYNTHETIC_MODULE_IDENTITY: u64 = 0x5845_4e4f_5252_5446;

const MODULE: &str = "xenora_runtime_fixture.dll";
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_INVALIDARG: u64 = 0x8007_0057;
const LIMIT: usize = 64;
const MAX_INTERFACES: usize = 16;

const METHODS: [&str; 6] = [
    "QueryInterface",
    "AddRef",
    "Release",
    "GetActiveResources",
    "GetLifecycleState",
    "GetModuleIdentity",
];

/// Guest object layout: vtable pointer, reference count, serial, then the
/// immutable vtable. The reference count is the single source of truth so a
/// guest calling `AddRef`/`Release` through the vtable observes the same value
/// as Xenora's bookkeeping.
const OBJECT_HEADER: usize = 16;

struct Inner {
    methods: Vec<u64>,
    interfaces: BTreeSet<([u8; 16], [u8; 16])>,
    iids: BTreeSet<[u8; 16]>,
    objects: BTreeSet<u64>,
    heap: Option<u64>,
    next_serial: u32,
}

impl Inner {
    fn supports(&self, class: &[u8; 16], iid: &[u8; 16]) -> bool {
        self.interfaces.contains(&(*class, *iid))
    }

    fn heap(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(heap) = self.heap.filter(|heap| memory.has_heap(*heap)) {
            return Some(heap);
        }
        let heap = memory.create_private_heap(0)?;
        self.heap = Some(heap);
        Some(heap)
    }

    fn allocate(&mut self, memory: &mut GuestMemory) -> Result<Option<u64>, ExitReason> {
        // A full table, no heap, or a failed heap map is a refusal
        // (`None`, answered `UNSUPPORTED` by the authored contract), not
        // a guest trap: `acquire` already refuses unknown identities
        // this way, and the reference objects never fail allocation.
        if self.objects.len() >= LIMIT {
            return Ok(None);
        }
        let Some(heap) = self.heap(memory) else {
            return Ok(None);
        };
        let size = OBJECT_HEADER + self.methods.len() * 8;
        let Ok(address) = memory.map_heap_allocation(heap, size) else {
            return Ok(None);
        };
        let mut data = vec![0_u8; size];
        data[..8].copy_from_slice(&(address + OBJECT_HEADER as u64).to_le_bytes());
        data[8..12].copy_from_slice(&1_u32.to_le_bytes());
        data[12..16].copy_from_slice(&self.next_serial.to_le_bytes());
        for (index, method) in self.methods.iter().enumerate() {
            let at = OBJECT_HEADER + index * 8;
            data[at..at + 8].copy_from_slice(&method.to_le_bytes());
        }
        if let Err(error) = memory.write_bytes(address, &data) {
            memory.release_heap_allocation(heap, address);
            return Err(ExitReason::MemoryFault(error));
        }
        self.next_serial = self.next_serial.wrapping_add(1);
        self.objects.insert(address);
        Ok(Some(address))
    }
}

/// One explicit provider registration. The same implementation serves every
/// registered (class, interface) pair; the pair only controls admission.
pub struct RuntimeDiagnosticsProvider {
    inner: Arc<Mutex<Inner>>,
}

impl RuntimeDiagnosticsProvider {
    /// Add one admitted identity. Duplicate or zero identities are refused.
    pub fn register_interface(&self, class: [u8; 16], iid: [u8; 16]) -> bool {
        if class == [0; 16] || iid == [0; 16] || class == iid {
            return false;
        }
        let mut inner = self.inner.lock().expect("runtime provider");
        if inner.interfaces.len() >= MAX_INTERFACES || inner.interfaces.contains(&(class, iid)) {
            return false;
        }
        inner.interfaces.insert((class, iid));
        inner.iids.insert(iid);
        true
    }

    /// Interfaces admitted for this session.
    pub fn interfaces(&self) -> Vec<([u8; 16], [u8; 16])> {
        self.inner
            .lock()
            .expect("runtime provider")
            .interfaces
            .iter()
            .copied()
            .collect()
    }

    /// Objects currently owned by the guest. A nonzero value keeps the
    /// authored runtime contract from unloading.
    pub fn live_objects(&self) -> usize {
        self.inner.lock().expect("runtime provider").objects.len()
    }
}

impl AuthoredDllProvider for RuntimeDiagnosticsProvider {
    fn accepts(&self, _init: &InitRequest) -> bool {
        // The fixture provider does not claim any Microsoft version. It admits
        // the request and lets the authored contract enforce consistency.
        true
    }

    fn acquire(
        &self,
        class: [u8; 16],
        iid: [u8; 16],
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<Option<u64>, ExitReason> {
        let mut inner = self.inner.lock().expect("runtime provider");
        if !inner.supports(&class, &iid) {
            return Ok(None);
        }
        inner.allocate(memory)
    }

    fn active_objects(&self) -> usize {
        self.live_objects()
    }
}

fn fault(error: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn read_guid(memory: &GuestMemory, at: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory.read_bytes(at, &mut guid).map_err(fault)?;
    Ok(guid)
}

fn reference_count(memory: &GuestMemory, object: u64) -> Result<u32, ExitReason> {
    memory.read_u32(object + 8).map_err(fault)
}

fn write_reference_count(
    memory: &mut GuestMemory,
    object: u64,
    refs: u32,
) -> Result<(), ExitReason> {
    memory.write_u32(object + 8, refs).map_err(fault)
}

fn query_interface(
    inner: &Arc<Mutex<Inner>>,
    args: crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.r8;
    if output == 0 {
        return Ok(0x8000_4003);
    }
    memory.check_write(output, 8).map_err(fault)?;
    memory.write_u64(output, 0).map_err(fault)?;
    let inner = inner.lock().expect("runtime provider");
    if !inner.objects.contains(&object) {
        return Ok(E_INVALIDARG);
    }
    let iid = read_guid(memory, args.rdx)?;
    if iid != IID_UNKNOWN && !inner.iids.contains(&iid) {
        return Ok(E_NOINTERFACE);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    memory.write_u64(output, object).map_err(fault)?;
    Ok(0)
}

fn add_ref(
    inner: &Arc<Mutex<Inner>>,
    args: crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let inner = inner.lock().expect("runtime provider");
    if !inner.objects.contains(&object) {
        return Ok(E_INVALIDARG);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    Ok(u64::from(next))
}

fn release(
    inner: &Arc<Mutex<Inner>>,
    args: crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let mut inner = inner.lock().expect("runtime provider");
    if !inner.objects.contains(&object) {
        return Ok(E_INVALIDARG);
    }
    let refs = reference_count(memory, object)?;
    if refs == 0 {
        return Ok(E_INVALIDARG);
    }
    let remaining = refs - 1;
    write_reference_count(memory, object, remaining)?;
    if remaining == 0 {
        inner.objects.remove(&object);
        if let Some(heap) = inner.heap.filter(|heap| memory.has_heap(*heap)) {
            memory.release_heap_allocation(heap, object);
        }
    }
    Ok(u64::from(remaining))
}

fn get_active_resources(
    state: &Weak<ServicesState>,
    inner: &Arc<Mutex<Inner>>,
    args: crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.rdx;
    if output == 0 {
        return Ok(0x8000_4003);
    }
    memory.check_write(output, 4).map_err(fault)?;
    if !inner
        .lock()
        .expect("runtime provider")
        .objects
        .contains(&object)
    {
        return Ok(E_INVALIDARG);
    }
    let Some(state) = state.upgrade() else {
        memory.write_u32(output, 0).map_err(fault)?;
        return Ok(0);
    };
    let queues = state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table")
        .active_runtime_resources();
    let async_ops = state
        .xasync_ops
        .lock()
        .expect("XAsync operation table")
        .active_runtime_resources();
    let active = queues.saturating_add(async_ops);
    memory
        .write_u32(output, u32::try_from(active).unwrap_or(u32::MAX))
        .map_err(fault)?;
    Ok(0)
}

fn get_lifecycle_state(
    inner: &Arc<Mutex<Inner>>,
    args: crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.rdx;
    if output == 0 {
        return Ok(0x8000_4003);
    }
    memory.check_write(output, 4).map_err(fault)?;
    let inner = inner.lock().expect("runtime provider");
    if !inner.objects.contains(&object) {
        return Ok(E_INVALIDARG);
    }
    let live = u32::try_from(inner.objects.len()).unwrap_or(u32::MAX);
    memory.write_u32(output, live).map_err(fault)?;
    Ok(0)
}

fn get_module_identity(
    inner: &Arc<Mutex<Inner>>,
    args: crate::imports::Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.rdx;
    if output == 0 {
        return Ok(0x8000_4003);
    }
    memory.check_write(output, 8).map_err(fault)?;
    if !inner
        .lock()
        .expect("runtime provider")
        .objects
        .contains(&object)
    {
        return Ok(E_INVALIDARG);
    }
    memory
        .write_u64(output, SYNTHETIC_MODULE_IDENTITY)
        .map_err(fault)?;
    Ok(0)
}

/// Install the fixture provider into one session before backend selection.
/// The guest reaches it only through the authored `QueryApiImpl` export.
pub fn install_runtime_diagnostics_provider(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Result<Arc<RuntimeDiagnosticsProvider>, &'static str> {
    if !state.runtime_dll_provider_available() {
        return Err("runtime provider already configured or backend selected");
    }
    if METHODS
        .iter()
        .any(|method| registry.has_binding(MODULE, method))
    {
        return Err("runtime provider method ownership conflict");
    }

    let inner = Arc::new(Mutex::new(Inner {
        methods: Vec::with_capacity(METHODS.len()),
        interfaces: BTreeSet::new(),
        iids: BTreeSet::new(),
        objects: BTreeSet::new(),
        heap: None,
        next_serial: 1,
    }));

    let methods = {
        type MethodHandler = Box<
            dyn Fn(
                    &crate::imports::Win64Args,
                    &mut crate::cpu::CpuState,
                    &mut GuestMemory,
                ) -> Result<u64, ExitReason>
                + Send
                + Sync,
        >;
        let mut bindings = Vec::with_capacity(METHODS.len());
        for name in METHODS {
            let inner = Arc::clone(&inner);
            let weak = Arc::downgrade(state);
            let handler: MethodHandler = match name {
                "QueryInterface" => {
                    Box::new(move |args, _, memory| query_interface(&inner, *args, memory))
                }
                "AddRef" => Box::new(move |args, _, memory| add_ref(&inner, *args, memory)),
                "Release" => Box::new(move |args, _, memory| release(&inner, *args, memory)),
                "GetActiveResources" => Box::new(move |args, _, memory| {
                    get_active_resources(&weak, &inner, *args, memory)
                }),
                "GetLifecycleState" => {
                    Box::new(move |args, _, memory| get_lifecycle_state(&inner, *args, memory))
                }
                "GetModuleIdentity" => {
                    Box::new(move |args, _, memory| get_module_identity(&inner, *args, memory))
                }
                _ => unreachable!("runtime provider method table"),
            };
            registry.register_with_status(MODULE, name, ServiceStatus::Partial, handler);
            bindings.push(
                registry
                    .service_index(MODULE, name)
                    .ok_or("runtime provider method registration failed")?,
            );
        }
        let trampolines = registry.dynamic_trampolines();
        bindings
            .into_iter()
            .map(|index| trampolines.expose(index))
            .collect::<Vec<_>>()
    };
    inner.lock().expect("runtime provider").methods = methods;

    let provider = Arc::new(RuntimeDiagnosticsProvider { inner });
    provider.register_interface(DIAGNOSTICS_CLASS, DIAGNOSTICS_IID);
    state.install_runtime_dll_provider(provider.clone())?;
    Ok(provider)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn setup() -> (
        Arc<ServicesState>,
        ImportRegistry,
        GuestMemory,
        Arc<RuntimeDiagnosticsProvider>,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let provider = install_runtime_diagnostics_provider(&mut registry, &state).unwrap();
        (state, registry, memory, provider)
    }

    fn acquire(
        provider: &RuntimeDiagnosticsProvider,
        memory: &mut GuestMemory,
        iid: [u8; 16],
    ) -> Option<u64> {
        provider.acquire(DIAGNOSTICS_CLASS, iid, 0, memory).unwrap()
    }

    fn method(
        registry: &ImportRegistry,
        name: &str,
        object: u64,
        a: u64,
        b: u64,
        memory: &mut GuestMemory,
    ) -> u64 {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (registry.binding(MODULE, name).unwrap().handler)(
            &Win64Args {
                rcx: object,
                rdx: a,
                r8: b,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    #[test]
    fn provider_registration_is_session_local_and_refuses_duplicates() {
        let (_state, _registry, _memory, provider) = setup();
        assert_eq!(
            provider.interfaces(),
            vec![(DIAGNOSTICS_CLASS, DIAGNOSTICS_IID)]
        );
        assert!(!provider.register_interface(DIAGNOSTICS_CLASS, DIAGNOSTICS_IID));
        assert!(!provider.register_interface([0; 16], DIAGNOSTICS_IID));
        assert!(provider.register_interface([0x41; 16], [0x42; 16]));
    }

    #[test]
    fn acquire_is_exact_and_unknown_identities_are_refused() {
        let (_state, _registry, mut memory, provider) = setup();
        assert_eq!(acquire(&provider, &mut memory, [0xff; 16]), None);
        assert!(acquire(&provider, &mut memory, DIAGNOSTICS_IID).is_some());
        assert_eq!(provider.live_objects(), 1);
    }

    #[test]
    fn acquire_at_the_object_limit_refuses_instead_of_trapping() {
        let (_state, _registry, mut memory, provider) = setup();
        for _ in 0..LIMIT {
            assert!(acquire(&provider, &mut memory, DIAGNOSTICS_IID).is_some());
        }
        assert_eq!(provider.live_objects(), LIMIT);
        // The next acquire is a plain refusal (`None`), never a guest
        // trap: the authored contract answers it `UNSUPPORTED`.
        assert_eq!(acquire(&provider, &mut memory, DIAGNOSTICS_IID), None);
        assert_eq!(provider.live_objects(), LIMIT);
    }

    #[test]
    fn guest_vtable_dispatches_identity_refcounts_and_release() {
        let (_state, registry, mut memory, provider) = setup();
        let object = acquire(&provider, &mut memory, DIAGNOSTICS_IID).unwrap();
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..METHODS.len() {
            assert_ne!(memory.read_u64(vtable + slot as u64 * 8).unwrap(), 0);
        }
        assert_eq!(
            method(
                &registry,
                "GetActiveResources",
                object,
                0x10040,
                0,
                &mut memory
            ),
            0
        );
        assert_eq!(memory.read_u32(0x10040).unwrap(), 0);
        assert_eq!(
            method(
                &registry,
                "GetLifecycleState",
                object,
                0x10040,
                0,
                &mut memory
            ),
            0
        );
        assert_eq!(memory.read_u32(0x10040).unwrap(), 1);
        assert_eq!(
            method(
                &registry,
                "GetModuleIdentity",
                object,
                0x10040,
                0,
                &mut memory
            ),
            0
        );
        assert_eq!(memory.read_u64(0x10040).unwrap(), SYNTHETIC_MODULE_IDENTITY);
        assert_eq!(method(&registry, "AddRef", object, 0, 0, &mut memory), 2);
        assert_eq!(method(&registry, "Release", object, 0, 0, &mut memory), 1);
        assert_eq!(method(&registry, "Release", object, 0, 0, &mut memory), 0);
        assert_eq!(provider.live_objects(), 0);
        assert_eq!(
            method(&registry, "Release", object, 0, 0, &mut memory),
            E_INVALIDARG
        );
    }

    #[test]
    fn query_interface_uses_registered_identity_and_refuses_others() {
        let (_state, registry, mut memory, provider) = setup();
        let object = acquire(&provider, &mut memory, DIAGNOSTICS_IID).unwrap();
        memory.write_bytes(0x10000, &IID_UNKNOWN).unwrap();
        memory.write_u64(0x10020, 0).unwrap();
        assert_eq!(
            method(
                &registry,
                "QueryInterface",
                object,
                0x10000,
                0x10020,
                &mut memory
            ),
            0
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), object);
        assert_eq!(method(&registry, "AddRef", object, 0, 0, &mut memory), 3);
        memory.write_bytes(0x10000, &[0xee; 16]).unwrap();
        assert_eq!(
            method(
                &registry,
                "QueryInterface",
                object,
                0x10000,
                0x10020,
                &mut memory
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
    }

    #[test]
    fn authored_pe_exercises_provider_identity_refcounts_and_teardown() {
        use super::super::{RuntimeBackend, select_runtime_backend};
        use crate::module_store::ProvisionedModuleStore;
        use crate::services::register_standard_services;
        use crate::startup::{StartupLayout, run_synthetic_startup};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/runtime-diagnostics-fixture");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/build-xbox-launch.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let image = std::fs::read(out.join("authored-runtime-diagnostics.exe")).unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let provider = install_runtime_diagnostics_provider(&mut registry, &state).unwrap();
        select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &ProvisionedModuleStore::new(),
            RuntimeBackend::Synthetic,
        )
        .unwrap();
        let contract = state.runtime_dll_contract().unwrap();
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
        assert_eq!(
            result.execution.exit_reason,
            crate::cpu::ExitReason::ProcessExit(0)
        );
        assert_eq!(contract.references(), 0);
        assert_eq!(provider.live_objects(), 0);
    }

    #[test]
    fn install_refuses_a_second_provider_and_method_collision() {
        let (state, mut registry, _memory, _provider) = setup();
        assert!(install_runtime_diagnostics_provider(&mut registry, &state).is_err());
        let fresh = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut other = ImportRegistry::new();
        other.register_with_status(MODULE, "AddRef", ServiceStatus::Partial, |_, _, _| Ok(0));
        assert!(install_runtime_diagnostics_provider(&mut other, &fresh).is_err());
    }
}
