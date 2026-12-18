// SPDX-License-Identifier: GPL-3.0-or-later

//! The COM base surface: the apartment a guest thread initializes, the GUID
//! constructors and parsers, the task allocator and the `PROPVARIANT` clear.
//!
//! Sources: Microsoft Learn and the public headers `combaseapi.h` and
//! `objbase.h` (`CoInitializeEx`, `CoUninitialize`, `CoCreateGuid`,
//! `StringFromGUID2`, `CLSIDFromString`, `CoCreateInstance`, `CoTaskMemAlloc`,
//! `CoTaskMemFree`, `CoTaskMemRealloc`, `CoRegisterPSClsid` and
//! `CoGetPSClsid`), the `COINIT` enumeration, and `propidl.h` for the
//! `PROPVARIANT` layout and `PropVariantClear`.
//!
//! The runtime exposes a limited WASAPI activation route. An explicitly enabled synthetic
//! fixture supplies one class for local host-vtable tests. `PropVariantClear`
//! serves value types and task-allocated strings, GUIDs and binary blobs.
//! Interface and BSTR ownership need separate release paths.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::{OutPtr, ServiceContext};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// `S_OK`.
pub(crate) const S_OK: i32 = 0;
/// `S_FALSE`: the apartment was already initialized on this thread.
pub(crate) const S_FALSE: i32 = 1;
/// `E_INVALIDARG`.
pub(crate) const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
/// `E_POINTER`.
pub(crate) const E_POINTER: i32 = 0x8000_4003u32 as i32;
/// `E_UNEXPECTED`: the host had no entropy for a new GUID.
pub(crate) const E_UNEXPECTED: i32 = 0x8000_FFFFu32 as i32;
/// `E_OUTOFMEMORY`.
pub(crate) const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
/// `REGDB_E_IIDNOTREG`: no proxy/stub CLSID is registered for the interface.
pub(crate) const REGDB_E_IIDNOTREG: i32 = 0x8004_0155u32 as i32;
/// `RPC_E_CHANGED_MODE`: the thread already chose the other apartment model.
pub(crate) const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
/// `CO_E_CLASSSTRING`: the text is not a CLSID string.
pub(crate) const CO_E_CLASSSTRING: i32 = 0x8004_01F3u32 as i32;
/// `REGDB_E_CLASSNOTREG`: no class is registered under the CLSID.
pub(crate) const REGDB_E_CLASSNOTREG: i32 = 0x8004_0154u32 as i32;
/// COM has not been initialized on the calling thread.
pub(crate) const CO_E_NOTINITIALIZED: i32 = 0x8004_01f0u32 as i32;

const COINIT_APARTMENTTHREADED: u32 = 0x2;
const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
const COINIT_SPEED_OVER_MEMORY: u32 = 0x8;
/// The `COINIT` bits `CoInitializeEx` accepts. `COINIT_MULTITHREADED` is zero,
/// so the apartment bit alone selects the model.
const COINIT_ACCEPTED: u32 =
    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE | COINIT_SPEED_OVER_MEMORY;

/// `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}` is 38 units; with the terminator
/// it is 39, the documented minimum for `StringFromGUID2`.
const GUID_TEXT_UNITS: i32 = 39;
const GUID_TEXT_BYTES: usize = GUID_TEXT_UNITS as usize * 2;
/// A CLSID string is never longer than its braced form; anything longer is not
/// one, and bounding the scan keeps a missing terminator from running away.
const MAX_GUID_TEXT_UNITS: usize = 64;
/// Bound on process-local IID-to-proxy/stub-CLSID registrations. The public
/// contract has no revocation entry point for this table, so the in-memory
/// mapping cannot grow without limit.
const MAX_PROXY_STUB_REGISTRATIONS: usize = 1024;

/// `PROPVARIANT` on x64: the type word, three reserved words, then a 16-byte
/// union.
const PROPVARIANT_BYTES: usize = 24;
const VT_EMPTY: u16 = 0;
const VT_NULL: u16 = 1;
const VT_I2: u16 = 2;
const VT_I4: u16 = 3;
const VT_R4: u16 = 4;
const VT_R8: u16 = 5;
const VT_CY: u16 = 6;
const VT_DATE: u16 = 7;
const VT_ERROR: u16 = 10;
const VT_BOOL: u16 = 11;
const VT_I1: u16 = 16;
const VT_UI1: u16 = 17;
const VT_UI2: u16 = 18;
const VT_UI4: u16 = 19;
const VT_I8: u16 = 20;
const VT_UI8: u16 = 21;
const VT_INT: u16 = 22;
const VT_UINT: u16 = 23;
const VT_LPSTR: u16 = 30;
const VT_LPWSTR: u16 = 31;
const VT_FILETIME: u16 = 64;
const VT_BLOB: u16 = 65;
const VT_CLSID: u16 = 72;
const VT_TYPEMASK: u16 = 0x0fff;

/// The exit for a request the runtime does not model.
const NOT_MODELLED: ExitReason = ExitReason::IllegalInstruction(0xFE);

type Outcome<T> = Result<T, ExitReason>;

/// Opt-in diagnostic, resolved once instead of on every COM call.
pub(super) fn module_trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("XENORA_MODULE_TRACE").is_some())
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// Stable identity of an active STA or the process-wide MTA. A newly
/// created apartment receives a new generation, even when a TEB is reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ApartmentIdentity(u64);

/// One guest thread's membership in a COM apartment.
#[derive(Clone, Copy)]
struct Apartment {
    /// True for a single-threaded apartment (`COINIT_APARTMENTTHREADED`).
    single_threaded: bool,
    identity: ApartmentIdentity,
    /// Unique to this thread's admission, including a rejoin of a live MTA.
    membership: u64,
    // Borrowed context; discarded with the apartment.
    call_context206: u64,
    /// Outstanding successful initializations on the thread.
    references: u32,
}

/// The COM state the services share.
#[derive(Default)]
pub(crate) struct Com {
    /// The apartment of each initialized guest thread, keyed by TEB.
    apartments: BTreeMap<u64, Apartment>,
    next_membership: u64,
    // A usage cookie holds the process MTA independently of explicit members.
    held_mta216: Option<ApartmentIdentity>,
    mta_cookies216: BTreeSet<u64>,
    mta_serial216: u64,
    /// The private heap the task allocator hands blocks out of. It is separate
    /// from the process heap so that a block freed with the wrong free cannot
    /// appear to succeed.
    task_heap: Option<u64>,
    /// Process-local proxy/stub CLSIDs registered by interface ID.
    proxy_stub_clsids: BTreeMap<[u8; 16], [u8; 16]>,
}

impl Com {
    pub(super) fn retire_thread(&mut self, teb: u64) {
        self.apartments.remove(&teb);
    }

    // A thread without explicit COM initialization belongs to the implicit
    // MTA only while a process MTA actually exists. This does not create
    // explicit membership or a security/call context for that thread.
    fn implicit_mta(&self) -> Option<ApartmentIdentity> {
        self.held_mta216.or_else(|| {
            self.apartments
                .values()
                .find(|apartment| !apartment.single_threaded)
                .map(|apartment| apartment.identity)
        })
    }

    /// Public COM apartment type number: 0 for STA, 1 for MTA.
    pub(super) fn apartment_type(&self, teb: u64) -> Option<u8> {
        self.apartments
            .get(&teb)
            .map(|apartment| u8::from(!apartment.single_threaded))
            .or_else(|| self.implicit_mta().map(|_| 1))
    }

    pub(super) fn identity(&self, teb: u64) -> Option<ApartmentIdentity> {
        self.apartments
            .get(&teb)
            .map(|apartment| apartment.identity)
            .or_else(|| self.implicit_mta())
    }

    // Membership-specific call context remains explicit-only; the cookie
    // does not create an authenticated client or impersonation context.
    pub(super) fn membership(&self, teb: u64) -> Option<(ApartmentIdentity, u64)> {
        self.apartments
            .get(&teb)
            .map(|apartment| (apartment.identity, apartment.membership))
    }

    // PHOENIX 206: borrowed call context, scoped to apartment membership.
    pub(super) fn call_context206(&self, teb: u64) -> Option<u64> {
        self.apartments.get(&teb).map(|a| a.call_context206)
    }
    pub(super) fn switch_context206(&mut self, teb: u64, new: u64) -> Option<u64> {
        let a = self.apartments.get_mut(&teb)?;
        Some(std::mem::replace(&mut a.call_context206, new))
    }

    pub(super) fn active_identities(&self) -> BTreeSet<ApartmentIdentity> {
        self.apartments
            .values()
            .map(|apartment| apartment.identity)
            .chain(self.held_mta216)
            .collect()
    }

    pub(super) fn increment_mta216(
        &mut self,
        memory: &mut GuestMemory,
        output: u64,
    ) -> Outcome<i32> {
        memory.check_write(output, 8).map_err(fault)?;
        memory.write_u64(output, 0).map_err(fault)?;
        if self.mta_cookies216.len() >= 65536 {
            return Ok(0x8007_000eu32 as i32);
        }
        let serial = self.mta_serial216.checked_add(4).ok_or(NOT_MODELLED)?;
        let cookie = 0xC0A0_0000_0000_0000u64
            .checked_add(serial)
            .ok_or(NOT_MODELLED)?;
        let existing = self.held_mta216.or_else(|| {
            self.apartments
                .values()
                .find(|a| !a.single_threaded)
                .map(|a| a.identity)
        });
        let (identity, generation) = match existing {
            Some(identity) => (identity, self.next_membership),
            None => {
                let generation = self.next_membership.checked_add(1).ok_or(NOT_MODELLED)?;
                (ApartmentIdentity(generation), generation)
            }
        };
        memory.write_u64(output, cookie).map_err(fault)?;
        self.mta_serial216 = serial;
        self.next_membership = generation;
        self.held_mta216 = Some(identity);
        self.mta_cookies216.insert(cookie);
        Ok(S_OK)
    }

    pub(super) fn decrement_mta216(&mut self, cookie: u64) -> bool {
        if !self.mta_cookies216.remove(&cookie) {
            return false;
        }
        if self.mta_cookies216.is_empty() {
            self.held_mta216 = None;
        }
        true
    }

    fn initialize(&mut self, teb: u64, single_threaded: bool) -> Outcome<i32> {
        if let Some(apartment) = self.apartments.get_mut(&teb) {
            if apartment.single_threaded != single_threaded {
                return Ok(RPC_E_CHANGED_MODE);
            }
            apartment.references = apartment.references.checked_add(1).ok_or(NOT_MODELLED)?;
            return Ok(S_FALSE);
        }
        let membership = self.next_membership.checked_add(1).ok_or(NOT_MODELLED)?;
        let identity = if single_threaded {
            ApartmentIdentity(membership)
        } else {
            self.held_mta216
                .or_else(|| {
                    self.apartments
                        .values()
                        .find(|apartment| !apartment.single_threaded)
                        .map(|apartment| apartment.identity)
                })
                .unwrap_or(ApartmentIdentity(membership))
        };
        self.next_membership = membership;
        self.apartments.insert(
            teb,
            Apartment {
                single_threaded,
                identity,
                membership,
                references: 1,
                call_context206: 0,
            },
        );
        Ok(S_OK)
    }

    /// Returns true when the thread has left its apartment.
    fn uninitialize(&mut self, teb: u64) -> bool {
        let Some(apartment) = self.apartments.get_mut(&teb) else {
            return false;
        };
        apartment.references -= 1;
        if apartment.references != 0 {
            return false;
        }
        self.apartments.remove(&teb);
        true
    }

    fn task_heap(&self, memory: &GuestMemory) -> Option<u64> {
        self.task_heap.filter(|heap| memory.has_heap(*heap))
    }

    pub(super) fn register_proxy_stub_clsid(&mut self, iid: [u8; 16], clsid: [u8; 16]) -> bool {
        if self.proxy_stub_clsids.len() >= MAX_PROXY_STUB_REGISTRATIONS
            && !self.proxy_stub_clsids.contains_key(&iid)
        {
            return false;
        }
        // Microsoft does not specify the result of registering one IID again.
        // Xenora keeps one deterministic mapping per IID, as the registry's
        // single ProxyStubClsid32 value does.
        self.proxy_stub_clsids.insert(iid, clsid);
        true
    }

    pub(super) fn proxy_stub_clsid(&self, iid: &[u8; 16]) -> Option<[u8; 16]> {
        self.proxy_stub_clsids.get(iid).copied()
    }
}

/// `CoInitializeEx`: record the apartment for the calling thread.
pub(crate) fn co_initialize_ex(
    context: &mut ServiceContext<'_>,
    reserved: u64,
    model: u32,
) -> Outcome<i32> {
    // The documented contract: `pvReserved` must be NULL.
    if reserved != 0 || model & !COINIT_ACCEPTED != 0 {
        return Ok(E_INVALIDARG);
    }
    let single_threaded = model & COINIT_APARTMENTTHREADED != 0;
    context.state.com().initialize(context.teb, single_threaded)
}

pub(crate) fn co_initialize(context: &mut ServiceContext<'_>, reserved: u64) -> Outcome<i32> {
    co_initialize_ex(context, reserved, COINIT_APARTMENTTHREADED)
}

/// `CoUninitialize`: release one initialization of the calling thread.
pub(crate) fn co_uninitialize(context: &mut ServiceContext<'_>) -> Outcome<()> {
    let retired = context.state.com().uninitialize(context.teb);
    if retired {
        // The fixture must release abandoned allocations only when the last
        // member leaves their owning apartment. Do not hold the COM lock
        // while visiting the separately locked fixture and guest heap.
        super::com_fixture::retire_inactive(context.state, context.memory)?;
        super::com_provider::retire_inactive(context.state, context.memory)?;
    }
    Ok(())
}

/// `CoGetCurrentProcess`: a stable identifier unique to the calling thread.
///
/// Xenora never reuses guest thread IDs, so the existing thread identity is
/// already stronger than the reusable Windows thread ID this API compensates
/// for. No RPCSS sequence service is modelled.
pub(crate) fn co_get_current_process(context: &mut ServiceContext<'_>) -> Outcome<u32> {
    Ok(context.state.thread_id_of(context.teb))
}

/// `CoCreateGuid`: a version 4 (random) GUID.
///
/// Xenora chooses the version-4 layout and obtains randomness from the host.
pub(crate) fn co_create_guid(context: &mut ServiceContext<'_>, guid: OutPtr<16>) -> Outcome<i32> {
    let mut bytes = [0u8; 16];
    if !host_entropy(&mut bytes) {
        return Ok(E_UNEXPECTED);
    }
    bytes[7] = (bytes[7] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    guid.store(context.memory, bytes).map_err(fault)?;
    Ok(S_OK)
}

/// Fill `bytes` from the host's cryptographic entropy source.
pub(super) fn host_entropy(bytes: &mut [u8]) -> bool {
    #[cfg(unix)]
    {
        // `getentropy` accepts at most 256 bytes; every caller here asks for
        // sixteen.
        debug_assert!(bytes.len() <= 256);
        // SAFETY: `bytes` is a live, writable slice of the length passed, and
        // the buffer does not outlive the call.
        unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = bytes;
        false
    }
}

fn read_guid_bytes(memory: &GuestMemory, address: u64) -> Outcome<[u8; 16]> {
    let mut bytes = [0u8; 16];
    memory.read_bytes(address, &mut bytes).map_err(fault)?;
    Ok(bytes)
}

/// `CoRegisterPSClsid`: register one process-local IID-to-proxy/stub-CLSID
/// mapping. No COM apartment initialization is required by the documented
/// contract, and Xenora does not impose one.
pub(crate) fn co_register_ps_clsid(
    context: &mut ServiceContext<'_>,
    iid_address: u64,
    clsid_address: u64,
) -> Outcome<i32> {
    if iid_address == 0 || clsid_address == 0 {
        return Ok(E_INVALIDARG);
    }
    let iid = read_guid_bytes(context.memory, iid_address)?;
    let clsid = read_guid_bytes(context.memory, clsid_address)?;
    let registered = context.state.com().register_proxy_stub_clsid(iid, clsid);
    Ok(if registered { S_OK } else { E_OUTOFMEMORY })
}

/// `CoGetPSClsid`: query Xenora's process-local proxy/stub CLSID mappings.
/// Host registry discovery and type-library marshaler lookup remain outside
/// this bounded implementation.
pub(crate) fn co_get_ps_clsid(
    context: &mut ServiceContext<'_>,
    iid_address: u64,
    output: OutPtr<16>,
) -> Outcome<i32> {
    if iid_address == 0 || output.0 == 0 {
        return Ok(E_INVALIDARG);
    }
    let iid = read_guid_bytes(context.memory, iid_address)?;
    output.check_write(context.memory).map_err(fault)?;
    let result = context.state.com().proxy_stub_clsid(&iid);
    let bytes = result.unwrap_or([0; 16]);
    output.store(context.memory, bytes).map_err(fault)?;
    Ok(if result.is_some() {
        S_OK
    } else {
        REGDB_E_IIDNOTREG
    })
}

/// `StringFromGUID2`: render a GUID as `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`.
pub(crate) fn string_from_guid2(
    context: &mut ServiceContext<'_>,
    guid: u64,
    text: u64,
    capacity: i32,
) -> Outcome<i32> {
    // The documented answer when the buffer cannot hold the text and its
    // terminator: nothing is written and zero is returned.
    if capacity < GUID_TEXT_UNITS {
        return Ok(0);
    }
    let mut bytes = [0u8; 16];
    context.memory.read_bytes(guid, &mut bytes).map_err(fault)?;
    let mut units = [0u16; GUID_TEXT_UNITS as usize];
    write_guid_units(&bytes, &mut units);
    let mut encoded = [0u8; GUID_TEXT_BYTES];
    for (chunk, unit) in encoded.chunks_exact_mut(2).zip(units) {
        chunk.copy_from_slice(&unit.to_le_bytes());
    }
    context.memory.write_bytes(text, &encoded).map_err(fault)?;
    Ok(GUID_TEXT_UNITS)
}

/// `CLSIDFromString`: parse the braced or bare CLSID text form.
pub(crate) fn clsid_from_string(
    context: &mut ServiceContext<'_>,
    text: u64,
    clsid: OutPtr<16>,
) -> Outcome<i32> {
    if text == 0 {
        clsid.store(context.memory, [0; 16]).map_err(fault)?;
        return Ok(S_OK);
    }
    let mut units = [0u16; MAX_GUID_TEXT_UNITS];
    let mut len = 0;
    let mut at = text;
    loop {
        let unit = context.memory.read_u16(at).map_err(fault)?;
        if unit == 0 {
            break;
        }
        if len >= MAX_GUID_TEXT_UNITS {
            return Ok(CO_E_CLASSSTRING);
        }
        units[len] = unit;
        len += 1;
        at = at
            .checked_add(2)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
    }
    match parse_guid(&units[..len]) {
        Some(bytes) => {
            clsid.store(context.memory, bytes).map_err(fault)?;
            Ok(S_OK)
        }
        // The documented answer for text that is not a CLSID string; the
        // output is left alone.
        None => Ok(CO_E_CLASSSTRING),
    }
}

/// Parse IID text using the same bounded GUID decoder; malformed text returns
/// E_INVALIDARG as a Xenora policy pending independent Windows comparison.
pub(crate) fn iid_from_string(
    context: &mut ServiceContext<'_>,
    text: u64,
    iid: OutPtr<16>,
) -> Outcome<i32> {
    let result = clsid_from_string(context, text, iid)?;
    Ok(if result == CO_E_CLASSSTRING {
        E_INVALIDARG
    } else {
        result
    })
}

/// `CoTaskMemAlloc`: a block from the task allocator.
pub(crate) fn co_task_mem_alloc(context: &mut ServiceContext<'_>, size: u64) -> Outcome<u64> {
    let Some(heap) = task_heap(context.state, context.memory) else {
        return Ok(0);
    };
    Ok(context
        .memory
        .map_heap_allocation(heap, size.max(1) as usize)
        .unwrap_or(0))
}

/// `CoTaskMemFree`: release a block the task allocator handed out.
///
/// Freeing the null pointer is the documented no-op. A block the task
/// allocator does not own ends the guest as a Xenora policy; behavior for a
/// mismatched free is not claimed to match Windows.
pub(crate) fn co_task_mem_free(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
    if address == 0 {
        return Ok(());
    }
    let Some(heap) = context.state.com().task_heap(context.memory) else {
        return Err(fault(MemoryError::UnmappedAddress(address)));
    };
    if !context.memory.release_heap_allocation(heap, address) {
        return Err(fault(MemoryError::UnmappedAddress(address)));
    }
    Ok(())
}

/// `CoTaskMemRealloc`: resize a task block, keeping its contents.
pub(crate) fn co_task_mem_realloc(
    context: &mut ServiceContext<'_>,
    address: u64,
    size: u64,
) -> Outcome<u64> {
    if address == 0 {
        return co_task_mem_alloc(context, size);
    }
    let Some(heap) = context.state.com().task_heap(context.memory) else {
        return Err(fault(MemoryError::UnmappedAddress(address)));
    };
    // The documented answer for a zero size: the block is freed and NULL is
    // returned.
    if size == 0 {
        if !context.memory.release_heap_allocation(heap, address) {
            return Err(fault(MemoryError::UnmappedAddress(address)));
        }
        return Ok(0);
    }
    match context
        .memory
        .resize_heap_allocation(heap, address, size as usize, false)
    {
        Ok(base) => Ok(base),
        Err(MemoryError::UnmappedAddress(_)) => Err(fault(MemoryError::UnmappedAddress(address))),
        // A failed grow leaves the original block in place and answers NULL.
        Err(_) => Ok(0),
    }
}

/// `CoCreateInstance`: activate one of the supported local classes.
pub(crate) fn co_create_instance(
    context: &mut ServiceContext<'_>,
    clsid: u64,
    outer: u64,
    class_context: u32,
    iid: u64,
    object: u64,
) -> Outcome<i32> {
    if object == 0 {
        return Ok(E_POINTER);
    }
    // The documented contract: `*ppv` is NULL whenever the call fails.
    context.memory.write_u64(object, 0).map_err(fault)?;
    if clsid == 0 || iid == 0 {
        return Ok(E_INVALIDARG);
    }
    let Some(apartment) = context.state.com().identity(context.teb) else {
        return Ok(CO_E_NOTINITIALIZED);
    };
    let mut class = [0u8; 16];
    let mut interface = [0u8; 16];
    context
        .memory
        .read_bytes(clsid, &mut class)
        .map_err(fault)?;
    context
        .memory
        .read_bytes(iid, &mut interface)
        .map_err(fault)?;
    if module_trace() {
        eprintln!(
            "[com-activate] clsid={} iid={} context={class_context:#x} outer={outer:#x} teb={:#x}",
            format_guid(&class),
            format_guid(&interface),
            context.teb
        );
    }

    if let Some(result) = super::wasapi::activate(
        context.state,
        context.memory,
        &class,
        &interface,
        outer,
        class_context,
        object,
    ) {
        return Ok(result as i32);
    }
    if let Some(result) = super::com_fixture::activate(
        context.state,
        context.memory,
        super::com_fixture::Activation {
            apartment,
            clsid: &class,
            iid: &interface,
            outer,
            output: object,
            factory: false,
            class_context,
        },
    )? {
        return Ok(result);
    }
    let request = super::com_provider::ActivationRequest {
        clsid: class,
        iid: interface,
        class_context,
        outer: outer,
        teb: context.teb,
        factory: false,
    };
    if let Some(result) = super::com_provider::activate(context, request, object)? {
        return Ok(result);
    }
    // An outer object is refused only after a class is found.
    if module_trace() {
        eprintln!(
            "[com-activate] class-not-registered clsid={} iid={}",
            format_guid(&class),
            format_guid(&interface)
        );
    }
    Ok(REGDB_E_CLASSNOTREG)
}

/// Class lookup has the same local class-registry boundary as activation.
pub(crate) fn co_get_class_object(
    context: &mut ServiceContext<'_>,
    clsid: u64,
    class_context: u32,
    server_info: u64,
    iid: u64,
    object: u64,
) -> Outcome<i32> {
    if server_info != 0 {
        return Err(NOT_MODELLED);
    }
    if object == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(object, 0).map_err(fault)?;
    if clsid == 0 || iid == 0 {
        return Ok(E_INVALIDARG);
    }
    let Some(apartment) = context.state.com().identity(context.teb) else {
        return Ok(CO_E_NOTINITIALIZED);
    };
    let mut class = [0u8; 16];
    let mut interface = [0u8; 16];
    context
        .memory
        .read_bytes(clsid, &mut class)
        .map_err(fault)?;
    context
        .memory
        .read_bytes(iid, &mut interface)
        .map_err(fault)?;
    if let Some(result) = super::com_fixture::activate(
        context.state,
        context.memory,
        super::com_fixture::Activation {
            apartment,
            clsid: &class,
            iid: &interface,
            outer: 0,
            output: object,
            factory: true,
            class_context,
        },
    )? {
        return Ok(result);
    }
    let request = super::com_provider::ActivationRequest {
        clsid: class,
        iid: interface,
        class_context,
        outer: 0,
        teb: context.teb,
        factory: true,
    };
    if let Some(result) = super::com_provider::activate(context, request, object)? {
        return Ok(result);
    }
    Ok(REGDB_E_CLASSNOTREG)
}

/// Local activation is limited to the opt-in fixture class. Remote activation
/// and requests larger than the bounded guest interface array are unsupported.
pub(crate) fn co_create_instance_ex(
    context: &mut ServiceContext<'_>,
    clsid: u64,
    outer: u64,
    class_context: u32,
    server_info: u64,
    count: u32,
    results: u64,
) -> Outcome<i32> {
    if clsid == 0 || count == 0 || results == 0 {
        return Ok(E_INVALIDARG);
    }
    if server_info != 0 || count > 64 {
        return Err(NOT_MODELLED);
    }
    let Some(apartment) = context.state.com().identity(context.teb) else {
        return Ok(CO_E_NOTINITIALIZED);
    };
    let mut class = [0u8; 16];
    context
        .memory
        .read_bytes(clsid, &mut class)
        .map_err(fault)?;
    let length = count as usize * 24;
    context.memory.check_write(results, length).map_err(fault)?;
    let mut records = vec![0; length];
    context
        .memory
        .read_bytes(results, &mut records)
        .map_err(fault)?;
    let mut iids = Vec::with_capacity(count as usize);
    for index in 0..count {
        let entry = results
            .checked_add(u64::from(index) * 24)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        let iid = context.memory.read_u64(entry).map_err(fault)?;
        let interface = context.memory.read_u64(entry + 8).map_err(fault)?;
        let result = context.memory.read_u32(entry + 16).map_err(fault)?;
        if iid == 0 || interface != 0 || result != 0 {
            return Ok(E_INVALIDARG);
        }
        let mut guid = [0u8; 16];
        context.memory.read_bytes(iid, &mut guid).map_err(fault)?;
        iids.push(guid);
    }
    if let Some(result) = super::com_fixture::activate_multiple(
        context.state,
        context.memory,
        super::com_fixture::MultiActivation {
            apartment,
            clsid: &class,
            outer,
            class_context,
            output: results,
            records,
            iids: iids.clone(),
        },
    )? {
        return Ok(result);
    }
    let request = super::com_provider::ActivationRequest {
        clsid: class,
        iid: iids[0],
        class_context,
        outer,
        teb: context.teb,
        factory: false,
    };
    if let Some(result) = super::com_provider::activate_multiple(context, request, &iids, results)?
    {
        return Ok(result);
    }
    // No QueryInterface occurs when class lookup fails. The exact Windows
    // output-array behavior for this failure has not been established.
    Ok(REGDB_E_CLASSNOTREG)
}

/// `PropVariantClear`: release what the variant owns and clear it to
/// `VT_EMPTY`.
pub(crate) fn prop_variant_clear(context: &mut ServiceContext<'_>, variant: u64) -> Outcome<i32> {
    if variant == 0 {
        // This guest subset requires an explicit descriptor.
        return Err(NOT_MODELLED);
    }
    let vt = context.memory.read_u16(variant).map_err(fault)?;
    // Arrays, vectors and by-reference forms own storage this runtime does not
    // model; refuse rather than leak or free something else's memory.
    if vt & !VT_TYPEMASK != 0 {
        return Err(NOT_MODELLED);
    }
    // Do not release owned storage if the result cannot be written back.
    context
        .memory
        .check_write(variant, PROPVARIANT_BYTES)
        .map_err(fault)?;
    let pointer_offset = match vt {
        VT_LPSTR | VT_LPWSTR | VT_CLSID => Some(8),
        // A Win64 BLOB contains a DWORD count and an aligned pointer.
        VT_BLOB => Some(16),
        // Value types carry no owned storage.
        VT_EMPTY | VT_NULL | VT_I1 | VT_UI1 | VT_I2 | VT_UI2 | VT_I4 | VT_UI4 | VT_I8 | VT_UI8
        | VT_INT | VT_UINT | VT_R4 | VT_R8 | VT_BOOL | VT_ERROR | VT_CY | VT_DATE | VT_FILETIME => {
            None
        }
        // `VT_BSTR` needs `SysFreeString`, and `VT_UNKNOWN`/`VT_DISPATCH` need
        // `Release`; neither exists here, so the variant is left untouched.
        _ => return Err(NOT_MODELLED),
    };
    if let Some(offset) = pointer_offset {
        // The full descriptor span was checked above, including this pointer.
        let pointer = context.memory.read_u64(variant + offset).map_err(fault)?;
        if pointer != 0 {
            let bad_pointer = || fault(MemoryError::UnmappedAddress(pointer));
            let heap = context
                .state
                .com()
                .task_heap(context.memory)
                .ok_or_else(bad_pointer)?;
            let size = context
                .memory
                .heap_allocation_size(heap, pointer)
                .ok_or_else(bad_pointer)?;
            let payload_end = pointer
                .checked_add(size as u64)
                .ok_or_else(|| fault(MemoryError::Overflow))?;
            // Clearing a descriptor stored inside its payload would first
            // unmap the memory where the cleared result needs to be written.
            if variant < payload_end && pointer < variant + PROPVARIANT_BYTES as u64 {
                return Ok(E_INVALIDARG);
            }
            if !context.memory.release_heap_allocation(heap, pointer) {
                return Err(bad_pointer());
            }
        }
    }
    context
        .memory
        .write_bytes(variant, &[0u8; PROPVARIANT_BYTES])
        .map_err(fault)?;
    Ok(S_OK)
}

/// The task allocator's heap, created on first use.
pub(super) fn task_heap(state: &ServicesState, memory: &mut GuestMemory) -> Option<u64> {
    let stored = state.com().task_heap;
    if let Some(heap) = stored
        && memory.has_heap(heap)
    {
        return Some(heap);
    }
    let heap = memory.create_private_heap(0)?;
    state.com().task_heap = Some(heap);
    Some(heap)
}

/// `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`, uppercase as Windows renders it.
fn format_guid(bytes: &[u8; 16]) -> String {
    let data1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let data2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let data3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let mut text = format!("{{{data1:08X}-{data2:04X}-{data3:04X}-");
    push_hex(&mut text, &bytes[8..10]);
    text.push('-');
    push_hex(&mut text, &bytes[10..16]);
    text.push('}');
    text
}

/// Write one byte as two uppercase hex UTF-16 units.
fn write_hex(units: &mut [u16], at: &mut usize, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in bytes {
        units[*at] = u16::from(HEX[(byte >> 4) as usize]);
        units[*at + 1] = u16::from(HEX[(byte & 0x0f) as usize]);
        *at += 2;
    }
}

/// Render a GUID into fixed UTF-16 storage, including the terminator, without
/// a heap allocation on the StringFromGUID2 path.
fn write_guid_units(bytes: &[u8; 16], units: &mut [u16; GUID_TEXT_UNITS as usize]) {
    let mut at = 0;
    units[at] = u16::from(b'{');
    at += 1;
    write_hex(units, &mut at, &[bytes[3], bytes[2], bytes[1], bytes[0]]);
    units[at] = u16::from(b'-');
    at += 1;
    write_hex(units, &mut at, &[bytes[5], bytes[4]]);
    units[at] = u16::from(b'-');
    at += 1;
    write_hex(units, &mut at, &[bytes[7], bytes[6]]);
    units[at] = u16::from(b'-');
    at += 1;
    write_hex(units, &mut at, &[bytes[8], bytes[9]]);
    units[at] = u16::from(b'-');
    at += 1;
    write_hex(units, &mut at, &bytes[10..16]);
    units[at] = u16::from(b'}');
    at += 1;
    debug_assert_eq!(at, GUID_TEXT_UNITS as usize - 1);
    units[at] = 0;
}

fn push_hex(text: &mut String, bytes: &[u8]) {
    for byte in bytes {
        let _ = write!(text, "{byte:02X}");
    }
}

fn hex_digit(unit: u16) -> Option<u8> {
    match unit {
        0x30..=0x39 => Some((unit - 0x30) as u8),
        0x41..=0x46 => Some((unit - 0x41 + 10) as u8),
        0x61..=0x66 => Some((unit - 0x61 + 10) as u8),
        _ => None,
    }
}

/// Parse `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}` or the bare form. The first
/// three fields are little-endian in memory, as the GUID layout documents.
fn parse_guid(units: &[u16]) -> Option<[u8; 16]> {
    let inner = match units {
        [open, rest @ .., close] if *open == u16::from(b'{') && *close == u16::from(b'}') => rest,
        _ => units,
    };
    if inner.len() != 36 {
        return None;
    }
    let mut digits = [0u8; 32];
    let mut count = 0;
    for (index, unit) in inner.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *unit != u16::from(b'-') {
                return None;
            }
            continue;
        }
        digits[count] = hex_digit(*unit)?;
        count += 1;
    }
    if count != 32 {
        return None;
    }
    let mut fields = [0u8; 16];
    for (index, pair) in digits.as_chunks::<2>().0.iter().enumerate() {
        fields[index] = (pair[0] << 4) | pair[1];
    }
    let mut guid = [0u8; 16];
    guid[0] = fields[3];
    guid[1] = fields[2];
    guid[2] = fields[1];
    guid[3] = fields[0];
    guid[4] = fields[5];
    guid[5] = fields[4];
    guid[6] = fields[7];
    guid[7] = fields[6];
    guid[8..].copy_from_slice(&fields[8..]);
    Some(guid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phoenix_xxxviii_implicit_mta_requires_live_process_mta() {
        let mut com = Com::default();
        assert_eq!(com.identity(9), None);
        assert_eq!(com.apartment_type(9), None);
        assert_eq!(com.initialize(1, true), Ok(S_OK));
        assert_eq!(com.identity(9), None);
        assert_eq!(com.initialize(2, false), Ok(S_OK));
        let mta = com.identity(2).unwrap();
        assert_eq!(com.identity(9), Some(mta));
        assert_eq!(com.apartment_type(9), Some(1));
        assert_eq!(com.membership(9), None);
        assert_eq!(com.call_context206(9), None);
        assert_eq!(com.apartment_type(1), Some(0));
        assert_ne!(com.identity(1), Some(mta));
        assert_eq!(com.initialize(9, true), Ok(S_OK));
        assert_eq!(com.apartment_type(9), Some(0));
        assert_ne!(com.identity(9), Some(mta));
        assert!(com.uninitialize(9));
        assert_eq!(com.identity(9), Some(mta));
        assert!(com.uninitialize(2));
        assert_eq!(com.identity(9), None);
        assert_eq!(com.apartment_type(9), None);
        assert!(!com.active_identities().contains(&mta));
    }

    #[test]
    fn phoenix_xxxviii_implicit_mta_does_not_outlive_last_explicit_owner() {
        let mut com = Com::default();
        assert_eq!(com.initialize(1, false), Ok(S_OK));
        assert_eq!(com.initialize(2, false), Ok(S_OK));
        let mta = com.identity(3).unwrap();
        com.retire_thread(1);
        assert_eq!(com.identity(3), Some(mta));
        com.retire_thread(2);
        assert_eq!(com.identity(3), None);
        assert_eq!(com.initialize(4, false), Ok(S_OK));
        assert_ne!(com.identity(3), Some(mta));
    }

    #[test]
    fn mta_members_share_an_apartment_until_the_last_member_leaves() {
        let mut com = Com::default();
        assert_eq!(com.initialize(1, false), Ok(S_OK));
        let (mta, first_membership) = com.membership(1).unwrap();
        assert_eq!(com.initialize(2, false), Ok(S_OK));
        let (same_mta, second_membership) = com.membership(2).unwrap();
        assert_eq!(mta, same_mta);
        assert_ne!(first_membership, second_membership);
        assert_eq!(com.initialize(3, true), Ok(S_OK));
        let sta = com.identity(3).unwrap();
        assert_ne!(sta, mta);
        assert!(com.uninitialize(1));
        assert!(com.active_identities().contains(&mta));
        assert_eq!(com.initialize(1, false), Ok(S_OK));
        assert_eq!(com.identity(1), Some(mta));
        assert_ne!(com.membership(1).unwrap().1, first_membership);
        com.retire_thread(1);
        com.retire_thread(2);
        assert!(!com.active_identities().contains(&mta));
        assert_eq!(com.initialize(1, false), Ok(S_OK));
        assert_ne!(com.identity(1), Some(mta));
        assert_eq!(com.identity(3), Some(sta));
    }

    #[test]
    fn sta_membership_survives_nested_initialization_and_is_not_reused() {
        let mut com = Com::default();
        assert_eq!(com.initialize(1, true), Ok(S_OK));
        let membership = com.membership(1).unwrap();
        assert_eq!(com.initialize(1, true), Ok(S_FALSE));
        assert_eq!(com.initialize(1, false), Ok(RPC_E_CHANGED_MODE));
        assert_eq!(com.membership(1), Some(membership));
        assert!(!com.uninitialize(1));
        assert_eq!(com.membership(1), Some(membership));
        assert!(com.uninitialize(1));
        assert_eq!(com.membership(1), None);
        assert!(!com.uninitialize(1));
        assert_eq!(com.initialize(1, true), Ok(S_OK));
        assert_ne!(com.membership(1), Some(membership));
    }

    #[test]
    fn proxy_stub_registration_is_bounded_and_replaces_deterministically() {
        let mut com = Com::default();
        let key = |index: usize| {
            let mut bytes = [0xA5; 16];
            bytes[..8].copy_from_slice(&(index as u64).to_le_bytes());
            bytes
        };
        for index in 0..MAX_PROXY_STUB_REGISTRATIONS {
            assert!(com.register_proxy_stub_clsid(key(index), [index as u8; 16]));
        }
        assert!(!com.register_proxy_stub_clsid(key(MAX_PROXY_STUB_REGISTRATIONS), [0xEE; 16]));

        assert!(com.register_proxy_stub_clsid(key(7), [0x42; 16]));
        assert_eq!(com.proxy_stub_clsid(&key(7)), Some([0x42; 16]));
        assert_eq!(com.proxy_stub_clsid(&key(8)), Some([8; 16]));
        assert_eq!(
            com.proxy_stub_clsid(&key(MAX_PROXY_STUB_REGISTRATIONS)),
            None
        );
    }

    #[test]
    fn guid_text_round_trips_through_the_memory_layout() {
        let bytes: [u8; 16] = [
            0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        assert_eq!(
            format_guid(&bytes),
            "{00112233-4455-6677-8899-AABBCCDDEEFF}"
        );
        let units: Vec<u16> = format_guid(&bytes).encode_utf16().collect();
        assert_eq!(parse_guid(&units), Some(bytes));
        let bare: Vec<u16> = "00112233-4455-6677-8899-aabbccddeeff"
            .encode_utf16()
            .collect();
        assert_eq!(parse_guid(&bare), Some(bytes));
    }

    #[test]
    fn malformed_guid_text_is_refused() {
        for text in [
            "",
            "{00112233-4455-6677-8899-aabbccddeef}",
            "{00112233-4455-6677-8899-aabbccddeefff}",
            "00112233445566778899aabbccddeeff",
            "{0011223g-4455-6677-8899-aabbccddeeff}",
            "{00112233-4455-6677-8899-aabbccddeefg}",
        ] {
            let units: Vec<u16> = text.encode_utf16().collect();
            assert_eq!(parse_guid(&units), None, "{text}");
        }
    }
}
