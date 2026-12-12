// SPDX-License-Identifier: GPL-3.0-or-later

//! Private `xgameruntime.dll` export surface.
//!
//! `xgameruntime.lib`'s static `XGameRuntimeInitialize` loads
//! `xgameruntime.dll` and resolves `InitializeApiImpl`, `InitializeApiImplEx`,
//! `InitializeApiImplEx2`, `QueryApiImpl`, `UninitializeApiImpl` and
//! `XErrorReport` with `GetProcAddress`. It refuses to initialize when any of
//! them is missing. None of the six has a public callable signature in the
//! Windows SDK, so the ABI here is the one an independently written compatible
//! implementation and the measured retail call sequence establish (Palmetto,
//! GPL-3.0: facts only, no code copied):
//!
//! - Legacy authored callers use two checked 32-bit words.
//! - The experimental mode-2 decoder preserves two 64-bit words; each
//!   has a low and high 32-bit component. Evidence: user-observed argument
//!   normalization in a signed Windows reference, not a complete ABI.
//! - Modes other than the legacy default and mode 2, and non-null Ex2
//!   options, are not supported by this synthetic provider.
//! - `QueryApiImpl(const GUID* class_id, REFIID iid, void** out)`
//! - `UninitializeApiImpl()`
//! - `XErrorReport(HRESULT, const char*)`
//!
//! `QueryApiImpl` is a class factory. `xgameruntime.lib`'s thunks pass the
//! class id as the interface id too, then call one vtable slot with the
//! function's own arguments after `this`. This module serves two classes:
//! `XThreadingImpl`, because Xenora already implements the documented
//! `XAsync` and `XTaskQueue` functions that class declares, and the user
//! class, whose implemented slots alias the named `XUser*` exports Xenora
//! already registers. A title that can add no user through the thunk path
//! waits indefinitely for a sign-in that never arrives, so the user class
//! matters even though only part of it is implemented: slots without a named
//! export answer `E_NOTIMPL` (error-complete) except the pure compare,
//! change-event registration, and a state-validated `XUserGetState`, which
//! are answered locally from Xenora's own user state. Every other class is
//! refused with `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`, which is what the
//! measured compatible implementation answers, and no interface version,
//! platform identity, account or entitlement is invented.
//!
//! Nothing here is registered by default. A session opts in with
//! `--private-runtime-exports` next to `--gdk-runtime synthetic`.

use super::ServicesState;
use super::authored_dll_contract::EXPORTS;
use crate::cpu::ExitReason;
use crate::import_table::ImportName;
use crate::imports::{ImportRegistry, MethodGuard, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

const DLL: &str = "xgameruntime.dll";
/// Registration key for interface-slot services. It is never a loadable guest
/// module: no `LoadLibrary` or `GetProcAddress` path names it.
const SLOTS: &str = "xenora-gdk-interface-slots.dll";
/// Registration key for the user class's interface slots; same rule as `SLOTS`.
const USER_SLOTS: &str = "xenora-gdk-user-interface-slots.dll";

const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_HANDLE: u64 = 0x8007_0006;
const E_UNEXPECTED: u64 = 0x8000_FFFF;
const E_INVALIDARG: u64 = 0x8007_0057;
/// `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`, the measured answer for a class
/// the compatible implementation does not provide.
const ERROR_NOT_SUPPORTED: u64 = 0x8007_0032;

/// Guest object layout: vtable pointer, reference count, serial. The reference
/// count is authoritative so the guest's own `AddRef`/`Release` calls and
/// Xenora's bookkeeping observe the same value.
const OBJECT_HEADER: usize = 16;
const OBJECT_LIMIT: usize = 64;
const MAX_MESSAGE: usize = 1024;
const MAX_REPORTS: usize = 64;
const THREADING_VTABLE_SLOTS: usize = 31;
const USER_VTABLE_SLOTS: usize = 35;

/// The user provider's class id and its main interface id. The thunks pass
/// the class id as the interface id too (as with `XThreadingImpl`); the main
/// interface id is the one current titles ask for alongside it. Both
/// references (xcl-mac, larp) serve the same class and slot layout; the
/// identities are facts from the public GDK thunk table, not copied code.
const USER_CLASS: [u8; 16] = [
    0x77, 0xd1, 0xac, 0x01, 0xf9, 0x91, 0x63, 0x47, 0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0,
];
const USER_IID: [u8; 16] = [
    0x48, 0xf9, 0x9b, 0xeb, 0xdc, 0x18, 0x82, 0x4d, 0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0,
];

/// `XThreadingImpl`'s class id and `IXThreadingImpl`'s interface id. The two
/// are the same 16 bytes; the class id is what the thunks pass to
/// `QueryApiImpl`. Windows GUID layout: `Data1`/`Data2`/`Data3` little-endian,
/// then eight literal bytes.
const THREADING_CLASS: [u8; 16] = [
    0xcb, 0x7d, 0x3b, 0x07, 0xcf, 0x1f, 0x30, 0x40, 0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28,
];
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];

/// `IXThreadingImpl`'s slots after `IUnknown`, in declaration order.
const THREADING_SLOTS: [&str; 28] = [
    "XAsyncGetStatus",
    "XAsyncGetResultSize",
    "XAsyncCancel",
    "XAsyncRun",
    "XAsyncBegin",
    "XAsyncBeginAlloc",
    "XAsyncSchedule",
    "XAsyncComplete",
    "XAsyncGetResult",
    "XTaskQueueCreate",
    "XTaskQueueCreateComposite",
    "XTaskQueueGetPort",
    "XTaskQueueDuplicateHandle",
    "XTaskQueueDispatch",
    "XTaskQueueCloseHandle",
    "XTaskQueueSubmitCallback",
    "XTaskQueueSubmitDelayedCallback",
    "XTaskQueueRegisterWaiter",
    "XTaskQueueUnregisterWaiter",
    "XTaskQueueTerminate",
    "XTaskQueueRegisterMonitor",
    "XTaskQueueUnregisterMonitor",
    "XTaskQueueGetCurrentProcessTaskQueue",
    "XTaskQueueSetCurrentProcessTaskQueue",
    "XThreadSetTimeSensitive",
    "XTaskQueueIsEmpty",
    "XThreadAssertNotTimeSensitive",
    "XThreadIsTimeSensitive",
];

/// Slots forwarded to the named export of the same name, with the number of
/// arguments that export consumes after `this`. The count comes from the
/// handler Xenora already registers, so the slot and the export agree.
const ALIAS_ARITY: [(&str, u8); 27] = [
    ("XAsyncGetStatus", 2),
    ("XAsyncGetResultSize", 2),
    ("XAsyncCancel", 1),
    ("XAsyncRun", 2),
    ("XAsyncBegin", 5),
    ("XAsyncSchedule", 2),
    ("XAsyncComplete", 3),
    ("XAsyncGetResult", 5),
    ("XTaskQueueCreate", 3),
    ("XTaskQueueCreateComposite", 3),
    ("XTaskQueueGetPort", 3),
    ("XTaskQueueDuplicateHandle", 2),
    ("XTaskQueueDispatch", 3),
    ("XTaskQueueCloseHandle", 1),
    ("XTaskQueueSubmitCallback", 4),
    ("XTaskQueueSubmitDelayedCallback", 5),
    ("XTaskQueueRegisterWaiter", 6),
    ("XTaskQueueUnregisterWaiter", 2),
    ("XTaskQueueTerminate", 4),
    ("XTaskQueueRegisterMonitor", 4),
    ("XTaskQueueUnregisterMonitor", 2),
    ("XTaskQueueGetCurrentProcessTaskQueue", 1),
    ("XTaskQueueSetCurrentProcessTaskQueue", 1),
    ("XThreadSetTimeSensitive", 1),
    ("XTaskQueueIsEmpty", 2),
    ("XThreadAssertNotTimeSensitive", 0),
    ("XThreadIsTimeSensitive", 0),
];

/// The user class's slots (after `QueryInterface`/`AddRef`/`Release`) that
/// alias a same-named export, with the arguments that export consumes after
/// `this`. Slot order is the public GDK thunk table's; a slot whose export
/// is absent at bind time falls back to a local handler instead.
const USER_SLOTS_NAMES: [&str; 32] = [
    "XUserDuplicateHandle",
    "XUserCloseHandle",
    "XUserCompare",
    "XUserGetMaxUsers",
    "XUserAddAsync",
    "XUserAddResult",
    "XUserGetLocalId",
    "XUserFindUserByLocalId",
    "XUserGetId",
    "XUserFindUserById",
    "XUserGetIsGuest",
    "XUserGetState",
    "XUserGetGamertag",
    "XUserGetGamerPictureAsync",
    "XUserGetGamerPictureResultSize",
    "XUserGetGamerPictureResult",
    "XUserGetAgeGroup",
    "XUserCheckPrivilege",
    "XUserResolvePrivilegeWithUiAsync",
    "XUserResolvePrivilegeWithUiResult",
    "XUserGetTokenAndSignatureAsync",
    "XUserGetTokenAndSignatureResultSize",
    "XUserGetTokenAndSignatureResult",
    "XUserGetTokenAndSignatureUtf16Async",
    "XUserGetTokenAndSignatureUtf16ResultSize",
    "XUserGetTokenAndSignatureUtf16Result",
    "XUserResolveIssueWithUiAsync",
    "XUserResolveIssueWithUiResult",
    "XUserResolveIssueWithUiUtf16Async",
    "XUserResolveIssueWithUiUtf16Result",
    "XUserRegisterForChangeEvent",
    "XUserUnregisterForChangeEvent",
];

/// User slots with a same-named export Xenora registers today. The remaining
/// slots alias only if a later session registration provides the export;
/// otherwise they use the local fallbacks in `bind_user_slots`.
const USER_ALIASES: [(&str, u8); 7] = [
    ("XUserDuplicateHandle", 2),
    ("XUserCloseHandle", 1),
    ("XUserAddAsync", 2),
    ("XUserAddResult", 2),
    ("XUserGetLocalId", 2),
    ("XUserGetId", 2),
    ("XUserGetGamertag", 5),
];

/// User slots that alias a same-named export only when a session registration
/// provides one (their state belongs to the user services); absent the
/// export they are error-complete stubs.
const USER_OPTIONAL_ALIASES: [(&str, u8); 7] = [
    ("XUserGetMaxUsers", 1),
    ("XUserFindUserByLocalId", 2),
    ("XUserFindUserById", 2),
    ("XUserGetIsGuest", 2),
    ("XUserGetState", 2),
    ("XUserGetAgeGroup", 2),
    ("XUserCheckPrivilege", 5),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InitRequest {
    generation: u8,
    // Keep both halves: mode 2 carries additional version words.
    gdk: u64,
    services: u64,
    mode: Option<u8>,
    options: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ErrorRecord {
    status: u32,
    message: Vec<u8>,
}

#[derive(Default)]
struct VtableState {
    vtable: Vec<u64>,
    address: Option<u64>,
}

#[derive(Default)]
struct Inner {
    refs: u32,
    request: Option<InitRequest>,
    objects: BTreeSet<u64>,
    user_objects: BTreeSet<u64>,
    heap: Option<u64>,
    next_serial: u32,
    threading: VtableState,
    user: VtableState,
    reports: VecDeque<ErrorRecord>,
    // Weak so a state-validated user slot (XUserGetState) can read the live
    // user table without a strong cycle back into this provider.
    state: std::sync::Weak<ServicesState>,
    next_token: u64,
}

impl Inner {
    fn heap(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(heap) = self.heap.filter(|heap| memory.has_heap(*heap)) {
            return Some(heap);
        }
        let heap = memory.create_private_heap(0)?;
        self.heap = Some(heap);
        Some(heap)
    }

    /// Allocate one interface object of the requested class. `None` means the
    /// object table is full or that class's vtable has not been bound yet;
    /// the caller answers with a refusal.
    fn allocate(
        &mut self,
        memory: &mut GuestMemory,
        user_class: bool,
    ) -> Result<Option<u64>, ExitReason> {
        let live = if user_class {
            self.user_objects.len()
        } else {
            self.objects.len()
        };
        let bound = if user_class {
            self.user.vtable.len() == USER_VTABLE_SLOTS
        } else {
            self.threading.vtable.len() == THREADING_VTABLE_SLOTS
        };
        if live >= OBJECT_LIMIT || !bound {
            return Ok(None);
        }
        let Some(heap) = self.heap(memory) else {
            return Ok(None);
        };
        let state = if user_class {
            &mut self.user
        } else {
            &mut self.threading
        };
        if state.address.is_none() {
            let size = state.vtable.len() * 8;
            let address = memory
                .map_heap_allocation(heap, size)
                .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            let mut data = Vec::with_capacity(size);
            for method in &state.vtable {
                data.extend_from_slice(&method.to_le_bytes());
            }
            if let Err(error) = memory.write_bytes(address, &data) {
                memory.release_heap_allocation(heap, address);
                return Err(ExitReason::MemoryFault(error));
            }
            state.address = Some(address);
        }
        let Some(vtable) = state.address else {
            return Ok(None);
        };
        let address = memory
            .map_heap_allocation(heap, OBJECT_HEADER)
            .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
        let mut data = vec![0_u8; OBJECT_HEADER];
        data[..8].copy_from_slice(&vtable.to_le_bytes());
        data[8..12].copy_from_slice(&1_u32.to_le_bytes());
        data[12..16].copy_from_slice(&self.next_serial.to_le_bytes());
        if let Err(error) = memory.write_bytes(address, &data) {
            memory.release_heap_allocation(heap, address);
            return Err(ExitReason::MemoryFault(error));
        }
        self.next_serial = self.next_serial.wrapping_add(1);
        if user_class {
            self.user_objects.insert(address);
        } else {
            self.objects.insert(address);
        }
        Ok(Some(address))
    }
}

/// One session's private runtime export surface.
pub struct PrivateRuntimeApi {
    inner: Arc<Mutex<Inner>>,
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn trace(message: impl std::fmt::Display) {
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[runtime-private] {message}");
    }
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

fn owned(inner: &Arc<Mutex<Inner>>, object: u64) -> bool {
    let inner = inner.lock().expect("private runtime objects");
    inner.objects.contains(&object) || inner.user_objects.contains(&object)
}

fn is_user_object(inner: &Arc<Mutex<Inner>>, object: u64) -> bool {
    inner
        .lock()
        .expect("private runtime objects")
        .user_objects
        .contains(&object)
}

/// Validate the interface object before a shared named-export handler runs.
fn object_guard(inner: &Arc<Mutex<Inner>>) -> MethodGuard {
    let inner = Arc::clone(inner);
    Arc::new(move |object: u64, _memory: &GuestMemory| {
        if owned(&inner, object) {
            Ok(())
        } else {
            Err(E_INVALIDARG)
        }
    })
}

// These are representation operations only. Do not interpret a version
// as proof of platform support, identity, authorization or entitlement.
fn split_version_words(raw: u64) -> (u32, u32) {
    (raw as u32, (raw >> 32) as u32)
}

fn decode_init_request(generation: u8, args: &Win64Args) -> Result<InitRequest, u64> {
    if generation > 2 {
        return Err(E_INVALIDARG);
    }
    // The no-mode wrapper supplies zero flags. The reference rejects flag
    // bits outside the low nibble; only 0 and 2 have fixture coverage here.
    let flags = if generation == 0 { 0 } else { args.r8 };
    if flags & !0xf != 0 {
        return Err(E_INVALIDARG);
    }
    if flags != 0 && flags != 2 {
        return Err(ERROR_NOT_SUPPORTED);
    }
    if generation == 2 && args.r9 != 0 {
        // The options payload is not implemented. Never ignore an unknown
        // requested behavior or dereference an unvalidated guest pointer.
        return Err(ERROR_NOT_SUPPORTED);
    }
    if flags == 0 && (args.rcx > u64::from(u32::MAX) || args.rdx > u64::from(u32::MAX)) {
        return Err(E_INVALIDARG);
    }
    Ok(InitRequest {
        generation,
        gdk: args.rcx,
        services: args.rdx,
        mode: (generation != 0).then_some(flags as u8),
        options: false,
    })
}

fn initialize(
    inner: &Arc<Mutex<Inner>>,
    generation: u8,
    name: &'static str,
    args: &Win64Args,
) -> u64 {
    trace(format_args!(
        "api={name} raw-args rcx={:#018x} rdx={:#018x} r8={:#018x} r9={:#018x}",
        args.rcx, args.rdx, args.r8, args.r9
    ));
    let request = match decode_init_request(generation, args) {
        Ok(request) => request,
        Err(hr) => {
            trace(format_args!(
                "api={name} result=invalid-arguments hresult={hr:#x}"
            ));
            return hr;
        }
    };
    if request.mode == Some(2) {
        let (gdk_low, gdk_high) = split_version_words(request.gdk);
        let (services_low, services_high) = split_version_words(request.services);
        trace(format_args!(
            "api={name} encoding=split32 gdk_low={gdk_low} gdk_high={gdk_high} services_low={services_low} services_high={services_high}"
        ));
    }
    let mut inner = inner.lock().expect("private runtime state");
    let Some(refs) = inner.refs.checked_add(1) else {
        return E_UNEXPECTED;
    };
    inner.refs = refs;
    let changed = inner.request.is_some_and(|previous| previous != request);
    if inner.request.is_none() {
        inner.request = Some(request);
    }
    trace(format_args!(
        "api={name} generation={} gdk={} services={} mode={} options={} refs={} result=initialized",
        request.generation,
        request.gdk,
        request.services,
        request
            .mode
            .map_or_else(|| "none".to_owned(), |mode| mode.to_string()),
        if request.options { "present" } else { "none" },
        refs
    ));
    if changed {
        // The compatible implementation does not gate a later call on the
        // first version pair; the change is recorded, not invented into an
        // error the real runtime does not return.
        trace(format_args!(
            "api={name} result=version-pair-changed gdk={} services={}",
            request.gdk, request.services
        ));
    }
    S_OK
}

fn uninitialize(inner: &Arc<Mutex<Inner>>) -> u64 {
    let mut inner = inner.lock().expect("private runtime state");
    if inner.refs > 0 {
        inner.refs -= 1;
    }
    trace(format_args!(
        "api=UninitializeApiImpl active-objects={} refs={} result=uninitialized",
        inner.objects.len(),
        inner.refs
    ));
    S_OK
}

fn dll_can_unload(inner: &Arc<Mutex<Inner>>) -> u64 {
    let inner = inner.lock().expect("private runtime state");
    if inner.refs == 0 && inner.objects.is_empty() {
        S_OK
    } else {
        S_FALSE
    }
}

fn bounded_message(memory: &GuestMemory, at: u64) -> Option<Vec<u8>> {
    if at == 0 {
        return Some(Vec::new());
    }
    let mut result = Vec::new();
    for index in 0..MAX_MESSAGE {
        let mut byte = [0];
        memory
            .read_bytes(at.checked_add(index as u64)?, &mut byte)
            .ok()?;
        if byte[0] == 0 {
            return Some(result);
        }
        result.push(byte[0]);
    }
    None
}

fn error_report(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<u64, ExitReason> {
    // A non-null message must be readable and bounded. Nothing is substituted
    // for a message this call cannot read.
    let Some(message) = bounded_message(memory, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    let mut inner = inner.lock().expect("private runtime state");
    if inner.reports.len() == MAX_REPORTS {
        inner.reports.pop_front();
    }
    inner.reports.push_back(ErrorRecord {
        status: args.rcx as u32,
        message,
    });
    // Local capture only: no telemetry leaves the process.
    Ok(S_OK)
}

fn query_api_impl(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let output = args.r8;
    if output == 0 {
        trace("api=QueryApiImpl result=no-output");
        return Ok(ERROR_NOT_SUPPORTED);
    }
    memory.check_write(output, 8).map_err(fault)?;
    if args.rcx == 0 {
        memory.write_u64(output, 0).map_err(fault)?;
        trace("api=QueryApiImpl result=no-class");
        return Ok(ERROR_NOT_SUPPORTED);
    }
    // Capture both identities before the output is written, so an output
    // pointer that aliases either input cannot change the request.
    let class = read_guid(memory, args.rcx)?;
    let iid = if args.rdx == 0 {
        [0; 16]
    } else {
        read_guid(memory, args.rdx)?
    };
    memory.write_u64(output, 0).map_err(fault)?;
    let (user_class, served_name) = if class == THREADING_CLASS {
        (false, "XThreadingImpl")
    } else if class == USER_CLASS {
        (true, "XUserImpl")
    } else {
        trace(format_args!(
            "api=QueryApiImpl class={class:02x?} iid={iid:02x?} result=not-supported"
        ));
        return Ok(ERROR_NOT_SUPPORTED);
    };
    let known_iid = if user_class {
        iid == USER_CLASS || iid == USER_IID || iid == IID_UNKNOWN
    } else {
        iid == THREADING_CLASS || iid == IID_UNKNOWN
    };
    if !known_iid {
        trace(format_args!(
            "api=QueryApiImpl class={served_name} result=no-interface"
        ));
        return Ok(E_NOINTERFACE);
    }
    let mut inner = inner.lock().expect("private runtime state");
    match inner.allocate(memory, user_class)? {
        Some(object) => {
            memory.write_u64(output, object).map_err(fault)?;
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=served object={object:#x}"
            ));
            Ok(S_OK)
        }
        None => {
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=vtable-unbound"
            ));
            Ok(ERROR_NOT_SUPPORTED)
        }
    }
}

fn query_interface(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.r8;
    if output == 0 || args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let iid = read_guid(memory, args.rdx)?;
    memory.write_u64(output, 0).map_err(fault)?;
    if !owned(inner, object) {
        return Ok(E_INVALIDARG);
    }
    let known_iid = if is_user_object(inner, object) {
        iid == USER_CLASS || iid == USER_IID || iid == IID_UNKNOWN
    } else {
        iid == THREADING_CLASS || iid == IID_UNKNOWN
    };
    if !known_iid {
        return Ok(E_NOINTERFACE);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

fn add_ref(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    if !owned(inner, object) {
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
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let mut inner = inner.lock().expect("private runtime objects");
    if !inner.objects.contains(&object) && !inner.user_objects.contains(&object) {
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
        inner.user_objects.remove(&object);
        if let Some(heap) = inner.heap.filter(|heap| memory.has_heap(*heap)) {
            memory.release_heap_allocation(heap, object);
        }
    }
    Ok(u64::from(remaining))
}

fn not_implemented(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    E_NOTIMPL
}

/// `XUserCompare(user_a, user_b)`: -1/0/1 handle ordering, as the public API
/// returns. Pure ordering of the two handle values; no user state is read.
fn user_compare(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    match args.rdx.cmp(&args.r8) {
        std::cmp::Ordering::Less => u64::MAX,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// `XUserRegisterForChangeEvent(queue, context, callback, &token)`: hands
/// back a token. Xenora never changes its local user set underneath a title,
/// so the callback is never invoked, matching the references' offline rule.
fn register_change_event(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let token = {
        let mut inner = inner.lock().expect("private runtime state");
        let token = inner.next_token;
        inner.next_token = token.wrapping_add(1).max(1);
        token
    };
    memory.write_u64(output, token).map_err(fault)?;
    Ok(S_OK)
}

/// `XUserGetState(user, &state)`: 0 (signed in) only for a handle Xenora's
/// user table currently holds. The handle check goes through Xenora's own
/// `XUsers` state; an unknown handle answers the same handle error the named
/// user services return, and no profile fact beyond presence is claimed.
fn user_get_state(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.r8;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 4).map_err(fault)?;
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    let valid = state
        .xusers
        .lock()
        .expect("XUser state")
        .user(args.rdx)
        .is_ok();
    if !valid {
        return Ok(E_HANDLE);
    }
    memory.write_u32(output, 0).map_err(fault)?;
    Ok(S_OK)
}

fn expose(registry: &ImportRegistry, module: &str, symbol: &str) -> Result<u64, &'static str> {
    let index = registry
        .service_index(module, symbol)
        .ok_or("interface slot registration missing")?;
    Ok(registry.dynamic_trampolines().expose(index))
}

/// Register the six private exports and `DllCanUnloadNow` under
/// `xgameruntime.dll`.
///
/// Call before the standard services, so the synthetic runtime module's export
/// table captures the names and `GetProcAddress` resolves them. Interface
/// slots are bound later with [`PrivateRuntimeApi::bind_interface_slots`],
/// after the named exports they forward to exist.
pub fn register_private_runtime_exports(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Result<PrivateRuntimeApi, &'static str> {
    if registry.is_image_provider(DLL)
        || EXPORTS.iter().any(|(name, ordinal)| {
            registry.has_binding(DLL, name)
                || registry.has_binding_key(DLL, &ImportName::Ordinal(*ordinal))
        })
    {
        return Err("runtime export ownership conflict");
    }
    let inner = Arc::new(Mutex::new(Inner {
        state: Arc::downgrade(state),
        next_token: 1,
        ..Inner::default()
    }));

    for (generation, name) in [
        "InitializeApiImpl",
        "InitializeApiImplEx",
        "InitializeApiImplEx2",
    ]
    .into_iter()
    .enumerate()
    {
        let shared = Arc::clone(&inner);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, _| {
            Ok(initialize(&shared, generation as u8, name, args))
        });
    }
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "QueryApiImpl",
        ServiceStatus::Partial,
        move |args, _, memory| query_api_impl(&shared, args, memory),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "UninitializeApiImpl",
        ServiceStatus::Partial,
        move |_, _, _| Ok(uninitialize(&shared)),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "XErrorReport",
        ServiceStatus::Partial,
        move |args, _, memory| error_report(&shared, args, memory),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "DllCanUnloadNow",
        ServiceStatus::Partial,
        move |_, _, _| Ok(dll_can_unload(&shared)),
    );

    for (name, ordinal) in EXPORTS {
        registry
            .try_ordinal_alias(DLL, name, ordinal)
            .map_err(|_| "runtime export ordinal conflict")?;
    }
    Ok(PrivateRuntimeApi { inner })
}

impl PrivateRuntimeApi {
    /// Bind the 31 `IXThreadingImpl` slots, the 35 user-class slots, and
    /// expose their trampolines.
    ///
    /// Call after the standard services registered the named exports this
    /// forwards to, and before guest execution starts.
    pub fn bind_interface_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .threading
            .vtable
            .is_empty()
        {
            self.bind_threading_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user
            .vtable
            .is_empty()
        {
            self.bind_user_slots(registry)?;
        }
        Ok(())
    }

    fn bind_threading_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if registry.is_image_provider(SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(THREADING_SLOTS)
        {
            if registry.has_binding(SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }

        let mut vtable = Vec::with_capacity(THREADING_VTABLE_SLOTS);
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "QueryInterface",
                ServiceStatus::Partial,
                move |args, _, memory| query_interface(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "QueryInterface")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "AddRef",
                ServiceStatus::Partial,
                move |args, _, memory| add_ref(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "AddRef")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "Release",
                ServiceStatus::Partial,
                move |args, _, memory| release(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "Release")?);
        }

        let guard = object_guard(&self.inner);
        for name in THREADING_SLOTS {
            let index = if let Some(arity) = alias_arity(name) {
                registry
                    .register_method_alias(SLOTS, name, DLL, name, arity, Arc::clone(&guard))
                    .map_err(|_| "interface slot registration conflict")?
            } else {
                self.register_local_slot(registry, name)?;
                registry
                    .service_index(SLOTS, name)
                    .ok_or("interface slot registration missing")?
            };
            vtable.push(registry.dynamic_trampolines().expose(index));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.threading.vtable = vtable;
        Ok(())
    }

    /// Bind the user class's 35 slots. Implemented slots alias the same-named
    /// `xgameruntime.dll` exports when those exist; the pure compare and
    /// change-event registration are local; `XUserGetState` aliases when a
    /// named export provides it and otherwise answers signed-in (0) for a
    /// handle the live user table holds. Remaining slots are error-complete
    /// `E_NOTIMPL` stubs, so a title probing them fails instead of waiting.
    fn bind_user_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if registry.is_image_provider(USER_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(USER_SLOTS_NAMES)
        {
            if registry.has_binding(USER_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }

        let mut vtable = Vec::with_capacity(USER_VTABLE_SLOTS);
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "QueryInterface",
                ServiceStatus::Partial,
                move |args, _, memory| query_interface(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "QueryInterface")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "AddRef",
                ServiceStatus::Partial,
                move |args, _, memory| add_ref(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "AddRef")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "Release",
                ServiceStatus::Partial,
                move |args, _, memory| release(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "Release")?);
        }

        let guard = object_guard(&self.inner);
        for name in USER_SLOTS_NAMES {
            let index = match name {
                "XUserCompare" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(user_compare(&shared, args)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserRegisterForChangeEvent" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_change_event(&shared, args, memory),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserUnregisterForChangeEvent" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(if owned(&shared, args.rcx) { 1 } else { 0 }),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserGetState" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = shared
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| user_get_state(&shared, &state_ref, args, memory),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                _ if user_alias_arity(name).is_some()
                    && registry.service_index(DLL, name).is_some() =>
                {
                    registry
                        .register_method_alias(
                            USER_SLOTS,
                            name,
                            DLL,
                            name,
                            user_alias_arity(name).expect("checked above"),
                            Arc::clone(&guard),
                        )
                        .map_err(|_| "interface slot registration conflict")?
                }
                _ => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Stub,
                        move |args, _, _| Ok(not_implemented(&shared, args)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
            };
            vtable.push(registry.dynamic_trampolines().expose(index));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.user.vtable = vtable;
        Ok(())
    }

    fn register_local_slot(
        &self,
        registry: &mut ImportRegistry,
        name: &'static str,
    ) -> Result<(), &'static str> {
        let shared = Arc::clone(&self.inner);
        match name {
            "XAsyncBeginAlloc" => {
                registry.register_with_status(
                    SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                );
            }
            _ => return Err("unknown interface slot"),
        }
        Ok(())
    }
}

fn alias_arity(name: &str) -> Option<u8> {
    ALIAS_ARITY
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, arity)| *arity)
}

fn user_alias_arity(name: &str) -> Option<u8> {
    USER_ALIASES
        .iter()
        .chain(USER_OPTIONAL_ALIASES.iter())
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, arity)| *arity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    const RETURN: u64 = 0x1234;

    fn setup() -> (
        Arc<ServicesState>,
        ImportRegistry,
        PrivateRuntimeApi,
        GuestMemory,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let private = register_private_runtime_exports(&mut registry, &state).unwrap();
        super::super::select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &crate::module_store::ProvisionedModuleStore::new(),
            super::super::RuntimeBackend::Synthetic,
        )
        .unwrap();
        register_standard_services(&mut registry, Arc::clone(&state));
        private.bind_interface_slots(&mut registry).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        (state, registry, private, memory)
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

    fn acquire(registry: &ImportRegistry, memory: &mut GuestMemory) -> u64 {
        assert_eq!(
            call(
                registry,
                memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &THREADING_CLASS).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                registry,
                memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        object
    }

    #[test]
    fn lxxxiii_mode2_records_both_version_words_without_truncation() {
        let (_state, registry, private, mut memory) = setup();
        // Arbitrary authored values; no title-specific version constants.
        let gdk = 0x1234_5678_0000_0009u64;
        let services = 0xabcd_ef01_0000_000au64;
        assert_eq!(split_version_words(gdk), (9, 0x1234_5678));
        assert_eq!(split_version_words(services), (10, 0xabcd_ef01));
        for (name, flags, options, expected) in [
            ("InitializeApiImpl", 0, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0x12, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0x1_0000_0002, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 3, 0, ERROR_NOT_SUPPORTED),
            ("InitializeApiImplEx2", 2, 0xdead_0000, ERROR_NOT_SUPPORTED),
        ] {
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    name,
                    [gdk, services, flags, options]
                ),
                expected
            );
            assert_eq!(private.inner.lock().unwrap().refs, 0);
            assert!(private.inner.lock().unwrap().request.is_none());
        }
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [gdk, services, 2, 0]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 1);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 2,
                    gdk,
                    services,
                    mode: Some(2),
                    options: false,
                })
            );
        }
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 0);
    }

    #[test]
    fn initialization_is_refcounted_and_records_the_measured_pair() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [10002, 7901, 0, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 3);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 0,
                    gdk: 10002,
                    services: 7901,
                    mode: None,
                    options: false,
                })
            );
        }
        // A version wider than the measured 32-bit word is refused, not
        // truncated.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [u64::from(u32::MAX) + 1, 7901, 0, 0]
            ),
            E_INVALIDARG
        );
        assert_eq!(private.inner.lock().unwrap().refs, 3);
        for expected in [2, 1, 0] {
            assert_eq!(
                call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
                S_OK
            );
            assert_eq!(private.inner.lock().unwrap().refs, expected);
        }
        // The measured ABI answers S_OK even when nothing was initialized.
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
    }

    #[test]
    fn query_api_impl_refuses_null_and_unknown_identity() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(
            call(&registry, &mut memory, "QueryApiImpl", [0, 0, 0x10020, 0]),
            ERROR_NOT_SUPPORTED
        );
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(&registry, &mut memory, "QueryApiImpl", [0, 0, 0x10020, 0]),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);

        // An unreadable output pointer faults; it is never silently dropped.
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let handler = registry
            .binding(DLL, "QueryApiImpl")
            .unwrap()
            .handler
            .clone();
        let error = handler(
            &Win64Args {
                rcx: 0x10000,
                rdx: 0x10010,
                r8: 0x9000_0000,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut memory,
        )
        .unwrap_err();
        assert!(matches!(error, ExitReason::MemoryFault(_)));

        // An uninitialized session has no interface to hand out.
        assert_eq!(private.inner.lock().unwrap().refs, 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);

        // Unknown class, then the served class with a foreign interface id.
        memory.write_bytes(0x10000, &[0x5a; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &[0x5a; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
    }

    #[test]
    fn threading_object_has_the_declared_vtable_and_refcounts() {
        let (_state, registry, private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..THREADING_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }
        assert_eq!(memory.read_u32(object + 8).unwrap(), 1);
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        // QueryInterface for the class id and for IUnknown returns the same
        // object; a foreign interface id is refused.
        memory.write_bytes(0x10030, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10040, &IID_UNKNOWN).unwrap();
        memory.write_u64(0x10050, 0).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let query = registry
            .binding(SLOTS, "QueryInterface")
            .unwrap()
            .handler
            .clone();
        for iid in [0x10030, 0x10040] {
            assert_eq!(
                query(
                    &Win64Args {
                        rcx: object,
                        rdx: iid,
                        r8: 0x10050,
                        r9: 0,
                        rsp: 0x8000
                    },
                    &mut cpu,
                    &mut memory
                )
                .unwrap(),
                S_OK
            );
            assert_eq!(memory.read_u64(0x10050).unwrap(), object);
        }
        assert_eq!(memory.read_u32(object + 8).unwrap(), 3);
        memory.write_bytes(0x10030, &[0x11; 16]).unwrap();
        assert_eq!(
            query(
                &Win64Args {
                    rcx: object,
                    rdx: 0x10030,
                    r8: 0x10050,
                    r9: 0,
                    rsp: 0x8000
                },
                &mut cpu,
                &mut memory
            )
            .unwrap(),
            E_NOINTERFACE
        );
        let release = registry.binding(SLOTS, "Release").unwrap().handler.clone();
        for expected in [2, 1, 0] {
            assert_eq!(
                release(
                    &Win64Args {
                        rcx: object,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x8000
                    },
                    &mut cpu,
                    &mut memory
                )
                .unwrap(),
                expected
            );
        }
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
        // One initialization is still held, so the module is not unloadable.
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_OK
        );
    }

    #[test]
    fn interface_slot_rejects_an_object_it_does_not_own() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        let create = memory.read_u64(vtable + 12 * 8).unwrap();

        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();
        cpu.set(Register::Rcx, object + 0x100);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x10080);
        registry.dispatch(create, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), E_INVALIDARG);
        assert_eq!(cpu.rip, RETURN);
        assert_eq!(memory.read_u64(0x10080).unwrap(), 0);
    }

    #[test]
    fn short_argument_list_faults_instead_of_zero_filling() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        // Slot 18 (XTaskQueueSubmitCallback) takes four arguments after
        // `this`, so its callback pointer arrives on the stack. Put the
        // return address in the last mapped slot so that stack argument is
        // unmapped.
        let submit = memory.read_u64(vtable + 18 * 8).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x11FF8);
        memory.write_u64(0x11FE0, RETURN).unwrap();
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        let error = registry
            .dispatch(submit, &mut cpu, &mut memory)
            .unwrap_err();
        assert!(
            matches!(error, ExitReason::MemoryFault(_)),
            "expected a fault, got {error:?}"
        );
    }

    #[test]
    fn task_queue_is_empty_reads_live_queue_state() {
        let (_state, registry, _private, mut memory) = setup();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(0x1000, &[0xc3]).unwrap();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();

        // XTaskQueueCreate(MANUAL, MANUAL, &queue).
        let create = memory.read_u64(vtable + 12 * 8).unwrap();
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x10080);
        registry.dispatch(create, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), S_OK);
        let queue = memory.read_u64(0x10080).unwrap();
        assert_ne!(queue, 0);

        let is_empty = memory.read_u64(vtable + 28 * 8).unwrap();
        let empty = |cpu: &mut CpuState, memory: &mut GuestMemory| {
            cpu.set(Register::Rsp, 0x10100);
            cpu.set(Register::Rcx, object);
            cpu.set(Register::Rdx, queue);
            cpu.set(Register::R8, 0);
            cpu.set(Register::R9, 0);
            registry.dispatch(is_empty, cpu, memory).unwrap();
            cpu.get(Register::Rax)
        };
        assert_eq!(empty(&mut cpu, &mut memory), 1);

        // XTaskQueueSubmitCallback(queue, MANUAL, 0, stub) makes it non-empty.
        let submit = memory.read_u64(vtable + 18 * 8).unwrap();
        cpu.set(Register::Rsp, 0x10100);
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, queue);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        memory.write_u64(0x10128, 0x1000).unwrap();
        registry.dispatch(submit, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), S_OK);
        assert_eq!(empty(&mut cpu, &mut memory), 0);

        // XTaskQueueDispatch(queue, MANUAL, 0) starts the guest stub.
        let dispatch = memory.read_u64(vtable + 16 * 8).unwrap();
        cpu.set(Register::Rsp, 0x10100);
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, queue);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        registry.dispatch(dispatch, &mut cpu, &mut memory).unwrap();
        // Dispatch hands control to the guest callback; the task frame
        // resumes the original caller when the callback returns. The PE
        // fixture below checks the callback actually ran and that the queue
        // became empty again.
        assert_eq!(cpu.rip, 0x1000);
    }

    #[test]
    fn unreadable_error_message_is_refused_not_replaced() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0, 0, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0x9000_0000, 0, 0]
            ),
            E_INVALIDARG
        );
        memory.write_bytes(0x10000, b"private error\0").unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0x10000, 0, 0]
            ),
            S_OK
        );
        let reports = private.inner.lock().unwrap().reports.clone();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].message, b"private error".to_vec());
    }

    #[test]
    fn authored_pe_initializes_queries_and_runs_a_queue_callback() {
        use crate::startup::{StartupLayout, run_synthetic_startup};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/runtime-private-fixture");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/build-xbox-launch.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let image = std::fs::read(out.join("authored-runtime-private.exe")).unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let private = register_private_runtime_exports(&mut registry, &state).unwrap();
        super::super::select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &crate::module_store::ProvisionedModuleStore::new(),
            super::super::RuntimeBackend::Synthetic,
        )
        .unwrap();
        register_standard_services(&mut registry, Arc::clone(&state));
        private.bind_interface_slots(&mut registry).unwrap();

        let result = run_synthetic_startup(
            &image,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            1_000_000,
        )
        .unwrap();
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(private.inner.lock().unwrap().refs, 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
    }

    #[test]
    fn user_class_adds_a_user_and_reports_signed_in_through_its_vtable() {
        let (_state, registry, private, mut memory) = setup();
        // The standard user services carry the deterministic default fixture
        // user (no host profile selection in the test environment).

        // Foreign interface on the served user class is refused; the class
        // itself and its main interface id are served.
        memory.write_bytes(0x10000, &USER_CLASS).unwrap();
        memory.write_bytes(0x10010, &[0x5a; 16]).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);

        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10010, &USER_CLASS).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..USER_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }

        let mut cpu = CpuState::new(0x1000, 0x8000);
        let slot_call = |cpu: &mut CpuState, memory: &mut GuestMemory, slot: usize| {
            let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
            cpu.set(Register::Rsp, 0x10100);
            memory.write_u64(0x10100, RETURN).unwrap();
            registry.dispatch(method, cpu, memory).unwrap();
            assert_eq!(cpu.rip, RETURN);
            cpu.get(Register::Rax)
        };

        // Slot 7 XUserAddAsync(options=1, block): completes offline.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 1);
        cpu.set(Register::R8, 0x10080);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 7), S_OK);

        // Slot 8 XUserAddResult(block, &handle).
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10080);
        cpu.set(Register::R8, 0x10090);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 8), S_OK);
        let handle = memory.read_u64(0x10090).unwrap();
        assert_ne!(handle, 0);

        // Slot 14 XUserGetState(handle, &state): signed in (0), via the named
        // export when one is registered, else the state-validated local slot.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, 0x10098);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 14), S_OK);
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);

        // Slot 9 XUserGetLocalId(handle, &local_id).
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, 0x100a0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 9), S_OK);
        assert_ne!(memory.read_u64(0x100a0).unwrap(), 0);

        // Slot 5 XUserCompare(handle, handle) is the pure ordering: equal.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, handle);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 5), 0);

        // Slot 2 Release frees the user object.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 2), 0);
        assert_eq!(private.inner.lock().unwrap().user_objects.len(), 0);
    }
}
