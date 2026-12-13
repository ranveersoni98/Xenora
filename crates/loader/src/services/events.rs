// SPDX-License-Identifier: GPL-3.0-or-later

//! Event, semaphore and mutex objects and waits. A wait that cannot
//! resolve at once blocks the guest thread if a scheduler is attached, and is
//! unsupported otherwise.

use super::threads::{Pending, PendingWait};
use super::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, ObjectState, ServicesState,
};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

const CREATE_EVENT_MANUAL_RESET: u32 = 0x0001;
const CREATE_EVENT_INITIAL_SET: u32 = 0x0002;
pub(super) const EVENT_MODIFY_STATE: u32 = 0x0002;
pub(super) const SYNCHRONIZE: u32 = 0x0010_0000;
pub(super) const EVENT_ALL_ACCESS: u32 = 0x001f_0003;
const WAIT_OBJECT_0: u64 = 0;
pub(super) const INFINITE: u32 = u32::MAX;
pub(super) const TICKS_PER_MILLI: u64 = 10_000;
pub(super) const WAIT_TIMEOUT: u64 = 258;
pub(super) const WAIT_FAILED: u64 = u32::MAX as u64;
const WAIT_ABANDONED_0: u64 = 0x80;

const SEMAPHORE_ALL_ACCESS: u32 = 0x001f_0003;
const SEMAPHORE_MODIFY_STATE: u32 = 2;
const MAX_SEMAPHORE_NAME_UNITS: usize = 260;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_NAME: u32 = 123;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_TOO_MANY_POSTS: u32 = 298;

const MUTEX_ALL_ACCESS: u32 = 0x001f_0001;
const CREATE_MUTEX_INITIAL_OWNER: u32 = 1;
const ERROR_NOT_OWNER: u32 = 288;

/// Size of a guest `SECURITY_ATTRIBUTES` on the 64-bit guest ABI:
/// `nLength`, `lpSecurityDescriptor` and `bInheritHandle`, with padding.
const SECURITY_ATTRIBUTES_SIZE: usize = 24;

/// Validate a guest `SECURITY_ATTRIBUTES` pointer for the create calls.
/// A null pointer needs nothing; a non-null one must be readable for the
/// whole record, faulting like the sibling services that dereference guest
/// pointers. The contents are then ignored: Xenora has no ACL model, so the
/// security descriptor and inherit flag do not change the object created.
fn validate_security_attributes(memory: &GuestMemory, attributes: u64) -> Result<(), ExitReason> {
    if attributes == 0 {
        return Ok(());
    }
    memory
        .validate_access(attributes, SECURITY_ATTRIBUTES_SIZE, "read")
        .map_err(ExitReason::MemoryFault)
}

pub(super) enum Waitable {
    Event {
        manual_reset: bool,
        signaled: bool,
    },
    Semaphore {
        count: i32,
        maximum: i32,
        name: Option<SemaphoreName>,
    },
    /// Owned by a guest TEB; the owner may acquire it recursively.
    Mutex {
        owner: Option<u64>,
        recursion: u32,
        /// The owner ended without releasing it.
        abandoned: bool,
        name: Option<SemaphoreName>,
    },
    /// Signaled for good once the guest thread has ended.
    Thread {
        id: u32,
        exit_code: Option<u32>,
    },
}

pub(super) struct SemaphoreName {
    // Spawned guests share the backing object table. Their namespaces are
    // distinct, and a weak reference does not keep an ended guest alive.
    owner: Weak<ServicesState>,
    text: String,
}

impl Waitable {
    pub(super) fn is_ready(&self, teb: u64) -> bool {
        match self {
            Self::Event { signaled, .. } => *signaled,
            Self::Semaphore { count, .. } => *count > 0,
            Self::Mutex { owner, .. } => owner.is_none_or(|owner| owner == teb),
            Self::Thread { exit_code, .. } => exit_code.is_some(),
        }
    }

    /// Take the signal; true if it was an abandoned mutex.
    pub(super) fn consume(&mut self, teb: u64) -> bool {
        match self {
            Self::Event {
                manual_reset,
                signaled,
            } => *signaled = *manual_reset,
            Self::Semaphore { count, .. } => *count -= 1,
            Self::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } => {
                *owner = Some(teb);
                *recursion += 1;
                return std::mem::take(abandoned);
            }
            Self::Thread { .. } => {}
        }
        false
    }

    fn at_recursion_limit(&self) -> bool {
        matches!(self, Self::Mutex { recursion, .. } if *recursion >= i32::MAX as u32)
    }
}

/// Cached `XENORA_EVENT_TRACE=1` gate, so event paths pay one OnceLock
/// load instead of an environment lookup per call.
fn event_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1"))
}

/// `[event-trace]` site tags for [`event_trace_sampled`].
const EVENT_TRACE_INSERT: u8 = 0;
const EVENT_TRACE_PARK: u8 = 1;
const EVENT_TRACE_RELEASE_SEMAPHORE: u8 = 2;
const EVENT_TRACE_SET_OR_RESET: u8 = 3;
const EVENT_TRACE_SIGNAL_HANDLE: u8 = 4;

/// Sampled `[event-trace]` decision: first 200 events per `(kind, key)`
/// pair, then every 10,000th. Counters are only touched when tracing is
/// on, keeping the tracing-off path allocation-free apart from the gate.
fn event_trace_sampled(kind: u8, key: u64) -> bool {
    if !event_trace_enabled() {
        return false;
    }
    static COUNTS: OnceLock<Mutex<BTreeMap<(u8, u64), u64>>> = OnceLock::new();
    let counts = COUNTS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut counts = counts.lock().expect("event trace counters");
    let count = counts.entry((kind, key)).or_default();
    *count = count.saturating_add(1);
    *count <= 200 || *count % 10_000 == 0
}

fn insert_waitable(
    state: &ServicesState,
    teb: u64,
    object: Waitable,
    access: u32,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    insert_waitable_handle(
        &mut objects,
        state,
        teb,
        Arc::new(Mutex::new(object)),
        access,
    )
}

fn insert_waitable_handle(
    objects: &mut ObjectState,
    state: &ServicesState,
    teb: u64,
    object: Arc<Mutex<Waitable>>,
    access: u32,
) -> Result<u64, ExitReason> {
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(
        handle,
        GuestObject::Waitable {
            state: Arc::clone(&object),
            access,
        },
    );
    if event_trace_enabled() {
        // Sampled insert trace: first 200 inserts per waitable kind, then
        // every 10,000th; the kind string is only formatted when sampled.
        let variant = match &*object.lock().expect("guest waitable state") {
            Waitable::Event { .. } => 0,
            Waitable::Semaphore { .. } => 1,
            Waitable::Mutex { .. } => 2,
            Waitable::Thread { .. } => 3,
        };
        if event_trace_sampled(EVENT_TRACE_INSERT, variant) {
            let kind = match &*object.lock().expect("guest waitable state") {
                Waitable::Event {
                    manual_reset,
                    signaled,
                } => format!("Event(manual={manual_reset},signaled={signaled})"),
                Waitable::Semaphore { count, maximum, .. } => {
                    format!("Semaphore(count={count},max={maximum})")
                }
                Waitable::Mutex { .. } => "Mutex".to_string(),
                Waitable::Thread { id, .. } => format!("Thread(id={id})"),
            };
            eprintln!(
                "[event-trace] insert_waitable handle={handle:#x} ptr={object:p} kind={kind} teb={teb:#x}"
            );
        }
    }
    Ok(handle)
}

fn read_semaphore_name(memory: &GuestMemory, address: u64, wide: bool) -> Result<String, u32> {
    read_waitable_name(memory, address, wide, true)
}

pub(super) fn read_waitable_name(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
    allow_local: bool,
) -> Result<String, u32> {
    // A narrow guest string uses the console's UTF-8 code page. Three bytes
    // per UTF-16 unit cover every valid UTF-8 name within the wide limit.
    let (limit, unit_size) = if wide {
        (MAX_SEMAPHORE_NAME_UNITS, 2)
    } else {
        (MAX_SEMAPHORE_NAME_UNITS * 3, 1)
    };
    let mut units = Vec::new();
    for index in 0..=limit {
        let at = address
            .checked_add(index as u64 * unit_size)
            .ok_or(ERROR_NOACCESS)?;
        let unit = if wide {
            memory.read_u16(at)
        } else {
            memory.read_u8(at).map(u16::from)
        }
        .map_err(|_| ERROR_NOACCESS)?;
        if unit != 0 {
            units.push(unit);
            continue;
        }
        let name = if wide {
            String::from_utf16(&units).map_err(|_| ERROR_INVALID_NAME)?
        } else {
            let bytes = units.into_iter().map(|unit| unit as u8).collect();
            String::from_utf8(bytes).map_err(|_| ERROR_INVALID_NAME)?
        };
        if name.is_empty() || name.encode_utf16().count() > MAX_SEMAPHORE_NAME_UNITS {
            return Err(ERROR_INVALID_NAME);
        }
        // The modeled namespace is private to the current guest. Its
        // explicit Local prefix and unqualified spelling are equivalent.
        let name = if allow_local {
            name.strip_prefix("Local\\").unwrap_or(&name)
        } else {
            &name
        };
        if name.is_empty() {
            return Err(ERROR_INVALID_NAME);
        }
        if name.contains('\\') {
            return Err(ERROR_NOT_SUPPORTED);
        }
        return Ok(name.to_owned());
    }
    Err(ERROR_INVALID_NAME)
}

fn find_semaphore(
    objects: &ObjectState,
    owner: &ServicesState,
    name: &str,
) -> Option<Arc<Mutex<Waitable>>> {
    // Search only the bounded handle table. A blocked wait can retain the
    // object after its last handle closes, but cannot keep its name available.
    objects.handles.values().find_map(|object| {
        let GuestObject::Waitable { state, .. } = object else {
            return None;
        };
        let waitable = state.lock().expect("guest waitable state");
        match &*waitable {
            Waitable::Semaphore {
                name: Some(existing),
                ..
            } if std::ptr::eq(existing.owner.as_ptr(), owner) && existing.text == name => {
                Some(Arc::clone(state))
            }
            _ => None,
        }
    })
}

fn find_named_mutex(
    objects: &ObjectState,
    owner: &ServicesState,
    name: &str,
) -> Option<Arc<Mutex<Waitable>>> {
    objects.handles.values().find_map(|object| {
        let GuestObject::Waitable { state, .. } = object else {
            return None;
        };
        let waitable = state.lock().expect("guest waitable state");
        match &*waitable {
            Waitable::Mutex {
                name: Some(existing),
                ..
            } if std::ptr::eq(existing.owner.as_ptr(), owner) && existing.text == name => {
                Some(Arc::clone(state))
            }
            _ => None,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn insert_mutex(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    initial_owner: bool,
    access: u32,
    address: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let name = if address == 0 {
        None
    } else {
        match read_waitable_name(memory, address, wide, true) {
            Ok(name) => Some(name),
            Err(error) => return state.fail(teb, error, 0),
        }
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(text) = &name {
        if find_semaphore(&objects, state, text).is_some()
            || find_named_event200(&objects, state, text).is_some()
            || super::file_mapping::named_mapping203(&objects, state, text).is_some()
        {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        }
        if let Some(object) = find_named_mutex(&objects, state, text) {
            let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
            if handle != 0 {
                state.set_last_error(teb, ERROR_ALREADY_EXISTS);
            }
            return Ok(handle);
        }
    }
    let named = name.is_some();
    let object = Arc::new(Mutex::new(Waitable::Mutex {
        owner: initial_owner.then_some(teb),
        recursion: u32::from(initial_owner),
        abandoned: false,
        name: name.map(|text| SemaphoreName {
            owner: Arc::downgrade(state),
            text,
        }),
    }));
    let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
    if named && handle != 0 {
        state.set_last_error(teb, 0);
    }
    Ok(handle)
}

/// `WaitForSingleObject`/`WaitForSingleObjectEx`: park the caller until the
/// object signals or the timeout elapses, the alertable form bounded out as
/// the surface documents. A blocked import restarts here through the resume
/// machinery.
pub(super) fn wait_for_single(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    timeout: u32,
    alertable: u32,
    extended: bool,
) -> Result<u32, ExitReason> {
    if let Some(result) = resume_wait(state, teb) {
        return result.map(|value| value as u32);
    }
    // Alertable waits use the ordinary object-wait path (queued APCs are
    // not delivered by them yet; refusing outright would fail the guest
    // call instead of blocking until signal/timeout).
    let _ = (extended, alertable);
    run_pending_children_for_wait(state, &[handle], memory);
    if timeout != 0 {
        if let Err(error) = state
            .graphics
            .lock()
            .expect("guest graphics state")
            .wait_for_native_fence_event(
                handle,
                std::time::Duration::from_millis(u64::from(timeout.min(1_000))),
            )
        {
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                eprintln!("[graphics-fence-wait] {error:?}");
            }
            return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
        }
    }
    wait_for_objects(state, teb, &[handle], false, timeout).map(|value| value as u32)
}

/// `SignalObjectAndWait`: signal one object and park on another atomically.
/// A blocked import restarts here with only the wait pending, exactly as the
/// handwritten service resumed it.
pub(super) fn signal_object_and_wait(
    state: &Arc<ServicesState>,
    teb: u64,
    signal: u64,
    wait: u64,
    timeout: u32,
    alertable: u32,
) -> Result<u32, ExitReason> {
    if let Some(result) = resume_wait(state, teb) {
        return result.map(|value| value as u32);
    }
    let _ = alertable;
    signal_and_wait(state, teb, signal, wait, timeout).map(|value| value as u32)
}

/// `WaitForMultipleObjects`/`WaitForMultipleObjectsEx`: park on up to 64
/// objects, any or all, the alertable form bounded out.
// Keep the ABI arguments and entry-point selector explicit in the service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn wait_for_multiple(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    count: u32,
    address: u64,
    all: u32,
    timeout: u32,
    alertable: u32,
    extended: bool,
) -> Result<u32, ExitReason> {
    if let Some(result) = resume_wait(state, teb) {
        return result.map(|value| value as u32);
    }
    let _ = (extended, alertable);
    if !(1..=64).contains(&count) || address == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED as u32);
    }
    let mut handles = [0; 64];
    let handles = &mut handles[..count as usize];
    for (index, handle) in handles.iter_mut().enumerate() {
        let slot = address
            .checked_add(index as u64 * 8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        *handle = memory.read_u64(slot).map_err(ExitReason::MemoryFault)?;
    }
    run_pending_children_for_wait(state, handles, memory);
    wait_for_objects(state, teb, handles, all != 0, timeout).map(|value| value as u32)
}

pub(super) fn waitable_for_handle(
    object: Option<&GuestObject>,
    handle: u64,
) -> Result<&Arc<Mutex<Waitable>>, u32> {
    match object {
        Some(GuestObject::Waitable { state, access }) => {
            if access & SYNCHRONIZE == 0 {
                return Err(ERROR_ACCESS_DENIED);
            }
            Ok(state)
        }
        Some(GuestObject::ChildProcess(process)) => Ok(&process.signal),
        Some(_) => Err(ERROR_NOT_SUPPORTED),
        None if matches!(handle, super::CURRENT_THREAD | super::CURRENT_PROCESS) => {
            Err(ERROR_NOT_SUPPORTED)
        }
        None => Err(ERROR_INVALID_HANDLE),
    }
}

fn signal_and_wait(
    state: &ServicesState,
    teb: u64,
    signal_handle: u64,
    wait_handle: u64,
    timeout: u32,
) -> Result<u64, ExitReason> {
    let (signal, access, wait) = {
        let objects = state.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable {
            state: signal,
            access,
        }) = objects.handles.get(&signal_handle)
        else {
            return state.fail(teb, ERROR_INVALID_HANDLE, WAIT_FAILED);
        };
        let wait = match waitable_for_handle(objects.handles.get(&wait_handle), wait_handle) {
            Ok(wait) => wait,
            Err(error) => return state.fail(teb, error, WAIT_FAILED),
        };
        (Arc::clone(signal), *access, Arc::clone(wait))
    };
    let wake = match signal_waitable(
        &mut signal.lock().expect("guest waitable state"),
        access,
        teb,
    ) {
        Ok(wake) => wake,
        Err(error) => return state.fail(teb, error, WAIT_FAILED),
    };
    if wake {
        state.hooks.signal();
    }
    // The scheduler only switches after the service returns. Drop the signal
    // lock before waiting, including when the two handles name one object.
    wait_for_resolved_objects(state, teb, &[&wait], false, timeout)
}

fn signal_waitable(object: &mut Waitable, access: u32, teb: u64) -> Result<bool, u32> {
    match object {
        Waitable::Event { signaled, .. } => {
            if access & EVENT_MODIFY_STATE == 0 {
                return Err(ERROR_ACCESS_DENIED);
            }
            *signaled = true;
            Ok(true)
        }
        Waitable::Semaphore { count, maximum, .. } => {
            if access & SEMAPHORE_MODIFY_STATE == 0 {
                return Err(ERROR_ACCESS_DENIED);
            }
            if *count == *maximum {
                return Err(ERROR_TOO_MANY_POSTS);
            }
            *count += 1;
            Ok(true)
        }
        Waitable::Mutex {
            owner, recursion, ..
        } => {
            if *owner != Some(teb) {
                return Err(ERROR_NOT_OWNER);
            }
            *recursion -= 1;
            if *recursion == 0 {
                *owner = None;
                return Ok(true);
            }
            Ok(false)
        }
        Waitable::Thread { .. } => Err(ERROR_INVALID_HANDLE),
    }
}

/// Run any deferred `CreateProcess` children the wait names before the wait
/// resolves: the machine has no concurrent processes, so the child executes
/// exactly here, where the synchronous world can no longer proceed without
/// it. A parent waiting on several children runs them in handle order, as
/// close to simultaneous as the one-processor machine comes.
pub(super) fn run_pending_children_for_wait(
    state: &Arc<ServicesState>,
    handles: &[u64],
    memory: &mut crate::memory::GuestMemory,
) {
    for handle in handles {
        let process_id = {
            let objects = state.objects.lock().expect("guest object state");
            match objects.handles.get(handle) {
                Some(GuestObject::ChildProcess(process)) => Some(process.id),
                _ => None,
            }
        };
        if let Some(process_id) = process_id {
            super::crt::run_pending_child(state, process_id, memory);
        }
    }
}

pub(super) fn wait_for_objects(
    state: &ServicesState,
    teb: u64,
    handles: &[u64],
    all: bool,
    timeout: u32,
) -> Result<u64, ExitReason> {
    poll_graphics_fence_events(state);
    // The object table remains locked through validation and consumption.
    let objects = state.objects.lock().expect("guest object state");
    let mut waitables: Vec<&Arc<Mutex<Waitable>>> = Vec::with_capacity(handles.len());
    for (index, handle) in handles.iter().enumerate() {
        if handles[..index].contains(handle) {
            return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED);
        }
        let event = match waitable_for_handle(objects.handles.get(handle), *handle) {
            Ok(event) => event,
            Err(error) => return state.fail(teb, error, WAIT_FAILED),
        };
        if all
            && waitables
                .iter()
                .any(|existing| Arc::ptr_eq(existing, event))
        {
            return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED);
        }
        waitables.push(event);
    }
    wait_for_resolved_objects(state, teb, &waitables, all, timeout)
}

fn wait_for_resolved_objects(
    state: &ServicesState,
    teb: u64,
    waitables: &[&Arc<Mutex<Waitable>>],
    all: bool,
    timeout: u32,
) -> Result<u64, ExitReason> {
    if let Some(result) = try_satisfy(waitables, all, teb) {
        return result;
    }
    if timeout == 0 {
        return Ok(WAIT_TIMEOUT);
    }
    if !state.hooks.is_attached() {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED);
    }
    // Keep the objects themselves: closing a handle or changing the guest's
    // handle array does not change a wait already in progress.
    let pending = Pending::Objects(PendingWait {
        objects: waitables.iter().copied().map(Arc::clone).collect(),
        all,
        deadline: state.deadline(timeout),
    });
    // Sampled park trace: first 200 parks per TEB, then every 10,000th;
    // the pointer list is only formatted when sampled.
    if event_trace_sampled(EVENT_TRACE_PARK, teb) {
        let ptrs: Vec<String> = waitables.iter().map(|w| format!("{:p}", Arc::as_ptr(w))).collect();
        eprintln!("[event-trace] park teb={teb:#x} ptrs={ptrs:?} all={all} timeout={timeout}");
    }
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .insert(teb, pending);
    Err(ExitReason::GuestBlocked)
}

/// Continue the wait this thread is blocked in, if any. A signaled object
/// is consumed even when this retry runs after the deadline (it arrived
/// in time; the retry was merely scheduled late); the timeout is only
/// reported when nothing is ready.
pub(super) fn resume_wait(state: &ServicesState, teb: u64) -> Option<Result<u64, ExitReason>> {
    poll_graphics_fence_events(state);
    let mut table = state.threads.lock().expect("guest thread table");
    let Some(Pending::Objects(pending)) = table.waits.get(&teb) else {
        return None;
    };
    let expired = pending
        .deadline
        .is_some_and(|deadline| state.clock.performance_count() >= deadline);
    // A signal that arrived before the deadline counts even when this
    // retry runs after it: consume a satisfied wait first, and only
    // report the timeout when nothing is ready.
    let objects: Vec<&Arc<Mutex<Waitable>>> = pending.objects.iter().collect();
    let satisfied = try_satisfy(&objects, pending.all, teb);
    let result = satisfied.or_else(|| expired.then_some(Ok(WAIT_TIMEOUT)));
    if result.is_some() {
        table.waits.remove(&teb);
    }
    Some(result.unwrap_or(Err(ExitReason::GuestBlocked)))
}

/// Consume the objects if the wait is satisfied now.
fn try_satisfy(
    waitables: &[&Arc<Mutex<Waitable>>],
    all: bool,
    teb: u64,
) -> Option<Result<u64, ExitReason>> {
    let mut ready = Vec::with_capacity(waitables.len());
    for (index, object) in waitables.iter().enumerate() {
        if object.lock().expect("guest waitable state").is_ready(teb) {
            ready.push((index, object));
            if !all {
                break;
            }
        }
    }
    if ready.is_empty() || (all && ready.len() != waitables.len()) {
        return None;
    }
    if ready.iter().any(|(_, object)| {
        object
            .lock()
            .expect("guest waitable state")
            .at_recursion_limit()
    }) {
        // Windows raises STATUS_MUTANT_LIMIT_EXCEEDED; exceptions are unsupported.
        return Some(Err(ExitReason::IllegalInstruction(0xFE)));
    }
    let first = ready[0].0 as u64;
    let mut abandoned = None;
    for (index, object) in ready {
        if object.lock().expect("guest waitable state").consume(teb) {
            abandoned.get_or_insert(index as u64);
        }
    }
    Some(Ok(match abandoned {
        Some(index) => WAIT_ABANDONED_0 + index,
        None => WAIT_OBJECT_0 + first,
    }))
}

impl ServicesState {
    /// Release every mutex owned by a guest thread that has ended.
    pub(super) fn abandon_mutexes(&self, teb: u64) {
        let objects = self.objects.lock().expect("guest object state");
        let table = self.threads.lock().expect("guest thread table");
        let handles = objects.handles.values().filter_map(|object| match object {
            GuestObject::Waitable { state, .. } => Some(state),
            _ => None,
        });
        // A waiter keeps an object alive after its last handle is closed.
        let waiting = table.waits.values().flat_map(|pending| match pending {
            Pending::Objects(wait) => wait.objects.as_slice(),
            _ => &[],
        });
        for object in handles.chain(waiting) {
            if let Waitable::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } = &mut *object.lock().expect("guest waitable state")
                && *owner == Some(teb)
            {
                (*owner, *recursion, *abandoned) = (None, 0, true);
            }
        }
    }
}

// Keep the ABI arguments and entry-point selector explicit in the service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_semaphore_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    create_semaphore_inner(
        state,
        memory,
        teb,
        SemaphoreRequest {
            attributes,
            count,
            maximum,
            name,
            wide,
            access: SEMAPHORE_ALL_ACCESS,
        },
    )
}

// Keep the ABI arguments and entry-point selector explicit in the service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_semaphore_ex_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!(
            "[semaphore-ex] attributes={:#x} count={} maximum={} name={:#x} flags_raw={:#x} flags32={:#x} access={:#x}",
            attributes, count, maximum, name, flags, flags as u32, access
        );
    }
    // Windows reserve `flags` for future use and require it to be zero.
    if (flags as u32) != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    create_semaphore_inner(
        state,
        memory,
        teb,
        SemaphoreRequest {
            attributes,
            count,
            maximum,
            name,
            wide,
            access: access as u32,
        },
    )
}

struct SemaphoreRequest {
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
    access: u32,
}

fn create_semaphore_inner(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    request: SemaphoreRequest,
) -> Result<u64, ExitReason> {
    let SemaphoreRequest {
        attributes,
        count,
        maximum,
        name,
        wide,
        access,
    } = request;
    validate_security_attributes(memory, attributes)?;
    if access & !SEMAPHORE_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let name = match name {
        0 => None,
        address => match read_semaphore_name(memory, address, wide) {
            Ok(text) => Some(text),
            Err(error) => return state.fail(teb, error, 0),
        },
    };
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!("[semaphore-create] normalized={name:?} count={count} maximum={maximum}");
    }
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(text) = &name
        && (find_named_mutex(&objects, state, text).is_some()
            || find_named_event200(&objects, state, text).is_some()
            || super::file_mapping::named_mapping203(&objects, state, text).is_some())
    {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if let Some(text) = &name
        && let Some(object) = find_semaphore(&objects, state, text)
    {
        let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
        if handle != 0 {
            state.set_last_error(teb, ERROR_ALREADY_EXISTS);
            if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
                eprintln!(
                    "[semaphore-create] reused handle={handle:#x} last-error={ERROR_ALREADY_EXISTS}"
                );
            }
        }
        return Ok(handle);
    }
    if maximum <= 0 || count < 0 || count > maximum {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let named = name.is_some();
    let object = Arc::new(Mutex::new(Waitable::Semaphore {
        count,
        maximum,
        name: name.map(|text| SemaphoreName {
            owner: Arc::downgrade(state),
            text,
        }),
    }));
    let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
    if named && handle != 0 {
        state.set_last_error(teb, 0);
        if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
            eprintln!("[semaphore-create] new handle={handle:#x}");
        }
    }
    Ok(handle)
}

pub(super) fn open_semaphore_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let access = access as u32;
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!(
            "[semaphore-open] access={access:#x} inherit={inherit:#x} name={name:#x} wide={wide}"
        );
    }
    if inherit != 0 || access & !SEMAPHORE_ALL_ACCESS != 0 {
        if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
            eprintln!("[semaphore-open] rejected=inheritance-or-access");
        }
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if name == 0 {
        return state.fail(teb, ERROR_INVALID_NAME, 0);
    }
    let text = match read_semaphore_name(memory, name, wide) {
        Ok(name) => name,
        Err(error) => {
            if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
                eprintln!("[semaphore-open] rejected=name error={error}");
            }
            return state.fail(teb, error, 0);
        }
    };
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!("[semaphore-open] normalized={text:?}");
    }
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(object) = find_semaphore(&objects, state, &text) else {
        if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
            eprintln!("[semaphore-open] rejected=not-found");
        }
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    insert_waitable_handle(&mut objects, state, teb, object, access)
}

pub(super) fn release_semaphore_typed(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    amount: i32,
    output: u64,
) -> Result<u64, ExitReason> {
    if amount <= 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: waitable,
        access,
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let mut waitable = waitable.lock().expect("guest waitable state");
    let Waitable::Semaphore { count, maximum, .. } = &mut *waitable else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if access & SEMAPHORE_MODIFY_STATE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if amount > *maximum - *count {
        return state.fail(teb, ERROR_TOO_MANY_POSTS, 0);
    }
    if output != 0 && memory.write_u32(output, *count as u32).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    *count += amount;
    // Sampled release trace: first 200 per kind, then every 10,000th.
    if event_trace_sampled(EVENT_TRACE_RELEASE_SEMAPHORE, 0) {
        eprintln!(
            "[event-trace] ReleaseSemaphore handle={handle:#x} teb={teb:#x} amount={amount} count_now={count}"
        );
    }
    state.hooks.signal();
    Ok(1)
}

pub(super) fn create_event_typed(
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    manual_reset: u64,
    signaled: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    // This entry receives no guest memory, so a non-null
    // `SECURITY_ATTRIBUTES` cannot be readability-checked here the way the
    // memory-carrying create paths check it; it is accepted and its
    // contents ignored (Xenora has no ACL model).
    let _ = attributes;
    if name != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    insert_waitable(
        state,
        teb,
        Waitable::Event {
            manual_reset: manual_reset as u32 != 0,
            signaled: signaled as u32 != 0,
        },
        EVENT_ALL_ACCESS,
    )
}

pub(super) fn create_event_ex_typed(
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    // Legacy entry with no guest memory (see `create_event_typed`): a
    // non-null `SECURITY_ATTRIBUTES` is accepted unchecked here; the
    // memory-carrying named-event path validates it before creating.
    create_event_ex_inner(state, None, teb, attributes, name, flags, access)
}

#[allow(clippy::too_many_arguments)]
fn create_event_ex_inner(
    state: &ServicesState,
    memory: Option<&GuestMemory>,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    if let Some(memory) = memory {
        validate_security_attributes(memory, attributes)?;
    }
    let flags = flags as u32;
    let access = access as u32;
    if name != 0 || access & !EVENT_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !(CREATE_EVENT_MANUAL_RESET | CREATE_EVENT_INITIAL_SET) != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    insert_waitable(
        state,
        teb,
        Waitable::Event {
            manual_reset: flags & CREATE_EVENT_MANUAL_RESET != 0,
            signaled: flags & CREATE_EVENT_INITIAL_SET != 0,
        },
        access,
    )
}

pub(super) fn set_or_reset_event_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
    signaled: bool,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: event,
        access,
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let event_ptr = Arc::as_ptr(event);
    let mut event = event.lock().expect("guest waitable state");
    let Waitable::Event {
        signaled: current, ..
    } = &mut *event
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    *current = signaled;
    // Sampled set/reset trace: first 200 per kind (set vs reset), then
    // every 10,000th.
    if event_trace_sampled(EVENT_TRACE_SET_OR_RESET, u64::from(signaled)) {
        eprintln!(
            "[event-trace] set_or_reset handle={handle:#x} ptr={event_ptr:p} signaled={signaled} teb={teb:#x}"
        );
    }
    if signaled {
        state.hooks.signal();
    }
    Ok(1)
}

pub(super) fn validate_event_handle(state: &ServicesState, handle: u64) -> bool {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: event,
        access,
    }) = objects.handles.get(&handle)
    else {
        return false;
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return false;
    }
    matches!(
        &*event.lock().expect("guest waitable state"),
        Waitable::Event { .. }
    )
}

pub(super) fn signal_event_handle(state: &ServicesState, handle: u64) -> bool {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: event,
        access,
    }) = objects.handles.get(&handle)
    else {
        return false;
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return false;
    }
    let event_ptr = Arc::as_ptr(event);
    let mut event = event.lock().expect("guest waitable state");
    let Waitable::Event {
        signaled: current, ..
    } = &mut *event
    else {
        return false;
    };
    *current = true;
    // Sampled signal trace: first 200 per kind, then every 10,000th.
    if event_trace_sampled(EVENT_TRACE_SIGNAL_HANDLE, 0) {
        eprintln!("[event-trace] signal_handle handle={handle:#x} ptr={event_ptr:p}");
    }
    state.hooks.signal();
    true
}

// Bounded fence-poll watchdog diagnostics. Diagnostics only: the helpers
// never fail, signal, or otherwise change what the guest observes, and they
// skip counting if a static lock is contended or poisoned. At the wait sites
// in this module `poll_ready_fence_events` exposes only ready Win32 event
// handles, not the pending fence, so the stall key there is site-scoped; the
// D3D12 command-method sites pass their queue/fence handles explicitly.
const FENCE_POLL_DIAG_CAP: usize = 64;
const FENCE_STALL_POLL_THRESHOLD: u64 = 1_000_000;
const FENCE_STALL_ELAPSED: std::time::Duration = std::time::Duration::from_secs(30);

struct FenceStallState {
    first_not_ready: std::time::Instant,
    polls: u64,
    reported: bool,
}

static FENCE_POLL_ERROR_SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
static FENCE_STALLS: Mutex<Vec<(String, FenceStallState)>> = Mutex::new(Vec::new());

fn fence_stall_observe(key: &str, ready_any: bool) {
    let report = {
        let Some(mut stalls) = FENCE_STALLS.try_lock().ok() else {
            return;
        };
        if ready_any {
            stalls.retain(|(existing, _)| existing.as_str() != key);
            None
        } else {
            let now = std::time::Instant::now();
            let index = match stalls
                .iter()
                .position(|(existing, _)| existing.as_str() == key)
            {
                Some(index) => index,
                None => {
                    if stalls.len() >= FENCE_POLL_DIAG_CAP {
                        return;
                    }
                    stalls.push((
                        key.to_owned(),
                        FenceStallState {
                            first_not_ready: now,
                            polls: 0,
                            reported: false,
                        },
                    ));
                    stalls.len() - 1
                }
            };
            let entry = &mut stalls[index].1;
            entry.polls = entry.polls.saturating_add(1);
            let elapsed = entry.first_not_ready.elapsed();
            if !entry.reported
                && (entry.polls > FENCE_STALL_POLL_THRESHOLD || elapsed > FENCE_STALL_ELAPSED)
            {
                entry.reported = true;
                Some((entry.polls, elapsed.as_secs()))
            } else {
                None
            }
        }
    };
    if let Some((polls, elapsed_secs)) = report {
        eprintln!("[fence-stall] {key} polls={polls} elapsed_secs={elapsed_secs}");
    }
}

/// Record one fence poll that drained at least one ready event (`ready_any`)
/// or none. A none streak emits one `[fence-stall]` line per streak once it
/// exceeds the poll or elapsed threshold above.
pub(super) fn note_fence_poll_outcome(key: &str, ready_any: bool) {
    fence_stall_observe(key, ready_any);
}

/// Report a failed `poll_ready_fence_events` once per distinct key and error
/// kind (up to the cap), and count the poll as not-ready for stall purposes.
/// The caller keeps its previous behaviour of treating the poll as empty.
pub(super) fn note_fence_poll_error(key: &str, error: &crate::graphics::GraphicsError) {
    let dedupe = format!("{key}|{error:?}");
    let fresh = match FENCE_POLL_ERROR_SEEN.try_lock() {
        Ok(mut seen) if seen.len() < FENCE_POLL_DIAG_CAP && !seen.contains(&dedupe) => {
            seen.push(dedupe);
            true
        }
        _ => false,
    };
    if fresh {
        eprintln!("[fence-poll-error] {key} error={error:?}");
    }
    fence_stall_observe(key, false);
}

pub(super) fn poll_graphics_fence_events(state: &ServicesState) {
    let polled = {
        let mut graphics = state.graphics.lock().expect("guest graphics state");
        graphics.poll_ready_fence_events()
    };
    let ready = match polled {
        Ok(ready) => {
            note_fence_poll_outcome("events-poll", !ready.is_empty());
            ready
        }
        Err(error) => {
            note_fence_poll_error("events-poll", &error);
            Vec::new()
        }
    };
    for handle in ready {
        signal_event_handle(state, handle);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_mutex_ex_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    let access = access as u32;
    if std::env::var_os("XENORA_MUTEX_TRACE").is_some() {
        eprintln!(
            "[mutex-ex] attributes={attributes:#x} name={name:#x} flags={flags:#x} access={access:#x} wide={wide}"
        );
    }
    validate_security_attributes(memory, attributes)?;
    if access & !MUTEX_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !CREATE_MUTEX_INITIAL_OWNER != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    insert_mutex(
        state,
        memory,
        teb,
        flags & CREATE_MUTEX_INITIAL_OWNER != 0,
        access,
        name,
        wide,
    )
}

pub(super) fn release_mutex_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: waitable, ..
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let mut waitable = waitable.lock().expect("guest waitable state");
    let Waitable::Mutex {
        owner, recursion, ..
    } = &mut *waitable
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if *owner != Some(teb) {
        return state.fail(teb, ERROR_NOT_OWNER, 0);
    }
    *recursion -= 1;
    if *recursion == 0 {
        *owner = None;
        state.hooks.signal();
    }
    Ok(1)
}

pub(super) fn create_mutex_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    initial_owner: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    validate_security_attributes(memory, attributes)?;
    insert_mutex(
        state,
        memory,
        teb,
        initial_owner as u32 != 0,
        MUTEX_ALL_ACCESS,
        name,
        wide,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::MockClock;

    #[test]
    fn semaphore_names_follow_process_and_live_handles() {
        let parent = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let child = parent.child_for_spawn();
        assert!(Arc::ptr_eq(&parent.objects, &child.objects));
        let name = "SharedTable";
        let object = Arc::new(Mutex::new(Waitable::Semaphore {
            count: 1,
            maximum: 1,
            name: Some(SemaphoreName {
                owner: Arc::downgrade(&parent),
                text: name.into(),
            }),
        }));
        let mut objects = parent.objects.lock().unwrap();
        let handle =
            insert_waitable_handle(&mut objects, &parent, 0, object.clone(), SYNCHRONIZE).unwrap();
        assert!(find_semaphore(&objects, &parent, name).is_some());
        assert!(find_semaphore(&objects, &child, name).is_none());
        objects.handles.remove(&handle).unwrap();
        assert!(find_semaphore(&objects, &parent, name).is_none());
        // A retained pending wait can still see the old object.
        assert!(object.lock().unwrap().is_ready(0));
    }

    const TEST_TEB: u64 = 0xE000;
    const TEST_BASE: u64 = 0x1_0000;
    const TEST_ATTRS: u64 = 0x1_0100;
    const TEST_OUT: u64 = 0x1_0200;
    const TEST_NAME: u64 = 0x1_0300;
    const TEST_UNMAPPED: u64 = 0xDEAD_0000;

    fn test_state() -> (Arc<ServicesState>, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                TEST_BASE,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        // Any readable record is accepted; its contents are ignored.
        memory.write_bytes(TEST_ATTRS, &[0xFF; 24]).unwrap();
        (state, memory)
    }

    fn poll(state: &Arc<ServicesState>, memory: &mut GuestMemory, handle: u64) -> u64 {
        u64::from(wait_for_single(state, memory, TEST_TEB, handle, 0, 0, false).unwrap())
    }

    #[test]
    fn security_attributes_accepted_when_readable_and_fault_when_not() {
        let (state, mut memory) = test_state();

        // A readable (even nonsensical) record is accepted everywhere a
        // `SECURITY_ATTRIBUTES` pointer is taken, and null still works.
        assert_ne!(
            create_semaphore_typed(&state, &memory, TEST_TEB, TEST_ATTRS, 0, 1, 0, true).unwrap(),
            0
        );
        assert_ne!(
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap(),
            0
        );
        assert_ne!(
            create_semaphore_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                1,
                0,
                true,
                0,
                SEMAPHORE_ALL_ACCESS as u64,
            )
            .unwrap(),
            0
        );
        // `CreateSemaphoreEx` reserves its flags: nonzero is invalid.
        assert_eq!(
            create_semaphore_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                1,
                0,
                true,
                1,
                SEMAPHORE_ALL_ACCESS as u64,
            )
            .unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_INVALID_PARAMETER);
        assert_ne!(
            create_mutex_typed(&state, &memory, TEST_TEB, TEST_ATTRS, 0, 0, true).unwrap(),
            0
        );
        assert_ne!(
            create_mutex_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                0,
                MUTEX_ALL_ACCESS as u64,
                true,
            )
            .unwrap(),
            0
        );
        assert_ne!(
            create_named_event200(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                2,
                EVENT_ALL_ACCESS
            )
            .unwrap(),
            0
        );
        let wide: Vec<u8> = "AttrsEvent"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        memory.write_bytes(TEST_NAME, &wide).unwrap();
        assert_ne!(
            create_named_event200(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                TEST_NAME,
                2,
                EVENT_ALL_ACCESS,
            )
            .unwrap(),
            0
        );

        // An unreadable record faults instead of creating the object, on
        // each memory-carrying create path, including a record that only
        // partly fits in the mapping.
        for result in [
            create_semaphore_typed(&state, &memory, TEST_TEB, TEST_UNMAPPED, 0, 1, 0, true),
            create_mutex_typed(&state, &memory, TEST_TEB, TEST_UNMAPPED, 0, 0, true),
            create_mutex_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_UNMAPPED,
                0,
                0,
                MUTEX_ALL_ACCESS as u64,
                true,
            ),
            create_named_event200(
                &state,
                &memory,
                TEST_TEB,
                TEST_UNMAPPED,
                0,
                2,
                EVENT_ALL_ACCESS,
            ),
            create_semaphore_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_BASE + 0x1000 - 8,
                0,
                1,
                0,
                true,
            ),
        ] {
            assert!(
                matches!(result, Err(ExitReason::MemoryFault(_))),
                "{result:?}"
            );
        }
    }

    #[test]
    fn release_semaphore_fails_whole_beyond_the_maximum() {
        let (state, mut memory) = test_state();
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 1, 2, 0, true).unwrap();
        assert_ne!(semaphore, 0);
        memory.write_u32(TEST_OUT, 0xDEAD_BEEF).unwrap();

        // Posting more than the remaining headroom fails whole: the count
        // and the previous-count output are both left untouched.
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 2, TEST_OUT).unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_TOO_MANY_POSTS);
        assert_eq!(memory.read_u32(TEST_OUT).unwrap(), 0xDEAD_BEEF);

        // A fitting release writes the previous count (still the original
        // one, proving the failed post changed nothing) before incrementing.
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, TEST_OUT).unwrap(),
            1
        );
        assert_eq!(memory.read_u32(TEST_OUT).unwrap(), 1);
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, TEST_OUT).unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_TOO_MANY_POSTS);
        assert_eq!(memory.read_u32(TEST_OUT).unwrap(), 1);

        // The count reached the maximum exactly twice.
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_TIMEOUT);
    }

    #[test]
    fn signal_object_and_wait_fails_whole_at_the_semaphore_maximum() {
        let (state, mut memory) = test_state();
        let signal = create_semaphore_typed(&state, &memory, TEST_TEB, 0, 1, 1, 0, true).unwrap();
        let wait = create_event_typed(&state, TEST_TEB, 0, 0, 1, 0).unwrap();
        assert_ne!(signal, 0);
        assert_ne!(wait, 0);

        // Signaling a full semaphore posts nothing and does not wait: the
        // wait object stays signaled for a later poll.
        assert_eq!(
            signal_object_and_wait(&state, TEST_TEB, signal, wait, 0, 0).unwrap(),
            WAIT_FAILED as u32
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_TOO_MANY_POSTS);
        assert_eq!(poll(&state, &mut memory, signal), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, signal), WAIT_TIMEOUT);
        assert_eq!(poll(&state, &mut memory, wait), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, wait), WAIT_TIMEOUT);
    }
}

pub(super) fn open_mutex_batch198(
    state: &Arc<ServicesState>,
    m: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    let access = access as u32;
    if inherit != 0 || access & !MUTEX_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if name == 0 {
        return state.fail(teb, ERROR_INVALID_NAME, 0);
    }
    let text = match read_waitable_name(m, name, true, true) {
        Ok(v) => v,
        Err(e) => return state.fail(teb, e, 0),
    };
    let mut o = state.objects.lock().expect("guest object state");
    let Some(obj) = find_named_mutex(&o, state, &text) else {
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    insert_waitable_handle(&mut o, state, teb, obj, access)
}

// PHOENIX 200: named events use the same waitable object and access checks.
fn find_named_event200(
    o: &ObjectState,
    s: &ServicesState,
    name: &str,
) -> Option<Arc<Mutex<Waitable>>> {
    let object = o
        .named_events200
        .get(&(s.process_id, name.to_owned()))?
        .upgrade()?;
    o.handles
        .values()
        .any(|v| matches!(v,GuestObject::Waitable{state,..} if Arc::ptr_eq(state,&object)))
        .then_some(object)
}
pub(super) fn create_named_event200(
    s: &ServicesState,
    m: &GuestMemory,
    teb: u64,
    attrs: u64,
    name: u64,
    flags: u32,
    access: u32,
) -> Result<u64, ExitReason> {
    if name == 0 {
        return create_event_ex_inner(s, Some(m), teb, attrs, name, flags as u64, access as u64);
    }
    validate_security_attributes(m, attrs)?;
    if access & !EVENT_ALL_ACCESS != 0 {
        return s.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !3 != 0 {
        return s.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if !m.can_read(name, 2) {
        return s.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let name = match read_waitable_name(m, name, true, true) {
        Ok(v) => v,
        Err(e) => return s.fail(teb, e, 0),
    };
    let mut o = s.objects.lock().expect("guest object state");
    if find_named_mutex(&o, s, &name).is_some()
        || find_semaphore(&o, s, &name).is_some()
        || super::file_mapping::named_mapping203(&o, s, &name).is_some()
    {
        return s.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if let Some(object) = find_named_event200(&o, s, &name) {
        let h = insert_waitable_handle(&mut o, s, teb, object, access)?;
        if h != 0 {
            s.set_last_error(teb, ERROR_ALREADY_EXISTS);
        }
        return Ok(h);
    }
    o.named_events200.retain(|_, w| w.strong_count() != 0);
    if o.named_events200.len() >= 128 {
        return s.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    let object = Arc::new(Mutex::new(Waitable::Event {
        manual_reset: flags & 1 != 0,
        signaled: flags & 2 != 0,
    }));
    let h = insert_waitable_handle(&mut o, s, teb, Arc::clone(&object), access)?;
    if h != 0 {
        o.named_events200
            .insert((s.process_id, name), Arc::downgrade(&object));
        s.set_last_error(teb, 0);
    }
    Ok(h)
}
pub(super) fn register_named_event200(
    r: &mut crate::imports::ImportRegistry,
    state: &Arc<ServicesState>,
) {
    let module = "api-ms-win-core-synch-l1-1-0.dll";
    if r.binding(module, "OpenEventW").is_some() {
        return;
    }
    let s = Arc::clone(state);
    r.register_with_status(
        module,
        "OpenEventW",
        crate::imports::ServiceStatus::Partial,
        move |a, c, m| {
            let access = a.rcx as u32;
            if a.rdx != 0 || access & !EVENT_ALL_ACCESS != 0 {
                return s.fail(c.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            if a.r8 == 0 {
                return s.fail(c.gs_base, ERROR_INVALID_NAME, 0);
            }
            let name = match read_waitable_name(m, a.r8, true, true) {
                Ok(v) => v,
                Err(e) => return s.fail(c.gs_base, e, 0),
            };
            let mut o = s.objects.lock().expect("guest object state");
            let Some(object) = find_named_event200(&o, &s, &name) else {
                return s.fail(c.gs_base, ERROR_FILE_NOT_FOUND, 0);
            };
            insert_waitable_handle(&mut o, &s, c.gs_base, object, access)
        },
    );
}

// Named kernel-object namespace collision check for paging-file mappings.
pub(super) fn named_waitable_exists203(o: &ObjectState, s: &ServicesState, name: &str) -> bool {
    find_named_mutex(o, s, name).is_some()
        || find_semaphore(o, s, name).is_some()
        || find_named_event200(o, s, name).is_some()
}
