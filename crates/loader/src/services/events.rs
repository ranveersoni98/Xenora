// SPDX-License-Identifier: GPL-3.0-or-later

//! Event, semaphore and mutex objects and waits. A wait that cannot
//! resolve at once blocks the guest thread if a scheduler is attached, and is
//! unsupported otherwise.

use super::session_namespace::{NamedObject, read_name};
use super::threads::{Pending, PendingWait};
use super::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, ObjectState, ServicesState,
};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use std::sync::{Arc, Mutex};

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
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_TOO_MANY_POSTS: u32 = 298;

const MUTEX_ALL_ACCESS: u32 = 0x001f_0001;
const CREATE_MUTEX_INITIAL_OWNER: u32 = 1;
const ERROR_NOT_OWNER: u32 = 288;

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
    /// Owned by a process and guest TEB; the owner may acquire it recursively.
    Mutex {
        owner: Option<(u32, u64)>,
        recursion: u32,
        /// The owner ended without releasing it.
        abandoned: bool,
        name: Option<SemaphoreName>,
    },
    /// Signaled for good once the guest thread has ended.
    Thread {
        id: u32,
        exit_code: Option<u32>,
        /// The original guest entry address remains valid as metadata until
        /// the last handle closes, after the thread's stack and TEB retire.
        start_address: u64,
    },
}

impl Waitable {
    pub(super) fn is_ready(&self, teb: (u32, u64)) -> bool {
        match self {
            Self::Event { signaled, .. } => *signaled,
            Self::Semaphore { count, .. } => *count > 0,
            Self::Mutex { owner, .. } => owner.is_none_or(|owner| owner == teb),
            Self::Thread { exit_code, .. } => exit_code.is_some(),
        }
    }

    /// Take the signal; true if it was an abandoned mutex.
    pub(super) fn consume(&mut self, teb: (u32, u64)) -> bool {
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
            state: object,
            access,
        },
    );
    Ok(handle)
}

fn owner_key(state: &ServicesState, teb: u64) -> (u32, u64) {
    (state.process_id, teb)
}

fn insert_named_waitable(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    name: u64,
    wide: bool,
    object: Waitable,
    access: u32,
) -> Result<u64, ExitReason> {
    create_named_waitable(state, memory, teb, name, wide, object, access, true)
}

#[allow(clippy::too_many_arguments)]
fn create_named_waitable(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    name: u64,
    wide: bool,
    object: Waitable,
    access: u32,
    valid: bool,
) -> Result<u64, ExitReason> {
    if name == 0 {
        if !valid {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        return insert_waitable(state, teb, object, access);
    }
    // The witness namespace contract: the unprefixed namespace is Local,
    // its explicit prefix aliases it, and Global or nested separators are
    // outside the modeled namespace — read_waitable_name carries exactly
    // that surface, unlike the session map reader which admits a global key.
    let name = match read_waitable_name(memory, name, wide, true) {
        Ok(name) => name,
        Err(error) => return state.fail(teb, error, 0),
    };
    let mut named = state.session.named.lock().expect("session namespace");
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(existing) = named.get(&name) {
        let NamedObject::Waitable(existing) = existing else {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        };
        if let Some(existing) = existing.upgrade() {
            if std::mem::discriminant(&*existing.lock().expect("guest waitable state"))
                != std::mem::discriminant(&object)
            {
                return state.fail(teb, ERROR_INVALID_HANDLE, 0);
            }
            let handle = insert_waitable_handle(&mut objects, state, teb, existing, access)?;
            if handle != 0 {
                state.set_last_error(teb, ERROR_ALREADY_EXISTS);
            }
            return Ok(handle);
        }
    }
    // Paging-file mappings created through the batch203 surface live in the
    // object-state table rather than the session namespace, but the guest
    // namespace is one: a waitable may not take a live mapping's name.
    if super::file_mapping::named_mapping203(&objects, state, &name).is_some() {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if !valid {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let tag = Some(SemaphoreName {
        owner: state.process_id,
        text: name.clone(),
    });
    let object = match object {
        Waitable::Mutex {
            owner,
            recursion,
            abandoned,
            ..
        } => Waitable::Mutex {
            owner,
            recursion,
            abandoned,
            name: tag.clone(),
        },
        Waitable::Semaphore { count, maximum, .. } => Waitable::Semaphore {
            count,
            maximum,
            name: tag,
        },
        other => other,
    };
    let object = Arc::new(Mutex::new(object));
    if let Err(error) = named.insert(name, NamedObject::Waitable(Arc::downgrade(&object))) {
        return state.fail(teb, error, 0);
    }
    let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
    if handle != 0 {
        state.set_last_error(teb, 0);
    }
    Ok(handle)
}

#[derive(Clone, Copy)]
enum WaitableType {
    Event,
    Mutex,
    Semaphore,
}

#[allow(clippy::too_many_arguments)]
fn open_named_waitable(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
    kind: WaitableType,
) -> Result<u64, ExitReason> {
    let access = access as u32;
    let allowed = match kind {
        WaitableType::Event => EVENT_ALL_ACCESS,
        WaitableType::Mutex => MUTEX_ALL_ACCESS,
        WaitableType::Semaphore => SEMAPHORE_ALL_ACCESS,
    };
    if inherit != 0 || access & !allowed != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if name == 0 {
        return state.fail(teb, ERROR_INVALID_NAME, 0);
    }
    // The witness namespace contract: the unprefixed namespace is Local,
    // its explicit prefix aliases it, and Global or nested separators are
    // outside the modeled namespace — read_waitable_name carries exactly
    // that surface, unlike the session map reader which admits a global key.
    let name = match read_waitable_name(memory, name, wide, true) {
        Ok(name) => name,
        Err(error) => return state.fail(teb, error, 0),
    };
    let mut named = state.session.named.lock().expect("session namespace");
    let Some(existing) = named.get(&name) else {
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    let NamedObject::Waitable(existing) = existing else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let Some(existing) = existing.upgrade() else {
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    let correct_type = matches!(
        (kind, &*existing.lock().expect("guest waitable state")),
        (WaitableType::Event, Waitable::Event { .. })
            | (WaitableType::Mutex, Waitable::Mutex { .. })
            | (WaitableType::Semaphore, Waitable::Semaphore { .. })
    );
    if !correct_type {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    insert_waitable_handle(&mut objects, state, teb, existing, access)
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
    if extended && alertable != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
    }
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
    if alertable != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
    }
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
    if extended && alertable != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
    }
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
        }) = objects.owned_handle(signal_handle, state.process_id)
        else {
            return state.fail(teb, ERROR_INVALID_HANDLE, WAIT_FAILED);
        };
        let wait = match waitable_for_handle(
            objects.owned_handle(wait_handle, state.process_id),
            wait_handle,
        ) {
            Ok(wait) => wait,
            Err(error) => return state.fail(teb, error, WAIT_FAILED),
        };
        (Arc::clone(signal), *access, Arc::clone(wait))
    };
    let wake = match signal_waitable(
        &mut signal.lock().expect("guest waitable state"),
        access,
        owner_key(state, teb),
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

fn signal_waitable(object: &mut Waitable, access: u32, teb: (u32, u64)) -> Result<bool, u32> {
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
            match objects.owned_handle(*handle, state.process_id) {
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
        let event =
            match waitable_for_handle(objects.owned_handle(*handle, state.process_id), *handle) {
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
    if let Some(result) = try_satisfy(waitables, all, owner_key(state, teb)) {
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
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .insert(teb, pending);
    Err(ExitReason::GuestBlocked)
}

/// Continue the wait this thread is blocked in, if any. Waiters are retried
/// directly after a signal, so an object found signaled once the deadline has
/// passed was signaled too late and is left alone.
pub(super) fn resume_wait(state: &ServicesState, teb: u64) -> Option<Result<u64, ExitReason>> {
    poll_graphics_fence_events(state);
    let mut table = state.threads.lock().expect("guest thread table");
    let Some(Pending::Objects(pending)) = table.waits.get(&teb) else {
        return None;
    };
    let expired = pending
        .deadline
        .is_some_and(|deadline| state.clock.performance_count() >= deadline);
    let result = if expired {
        Some(Ok(WAIT_TIMEOUT))
    } else {
        let objects: Vec<&Arc<Mutex<Waitable>>> = pending.objects.iter().collect();
        try_satisfy(&objects, pending.all, owner_key(state, teb))
    };
    if result.is_some() {
        table.waits.remove(&teb);
    }
    Some(result.unwrap_or(Err(ExitReason::GuestBlocked)))
}

/// Consume the objects if the wait is satisfied now.
fn try_satisfy(
    waitables: &[&Arc<Mutex<Waitable>>],
    all: bool,
    teb: (u32, u64),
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
        self.abandon_owned_mutexes(Some(teb));
    }

    pub(super) fn abandon_process_mutexes(&self) {
        self.abandon_owned_mutexes(None);
    }

    fn abandon_owned_mutexes(&self, teb: Option<u64>) {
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
                && owner.is_some_and(|(process, thread)| {
                    process == self.process_id && teb.is_none_or(|teb| thread == teb)
                })
            {
                (*owner, *recursion, *abandoned) = (None, 0, true);
                self.hooks.signal();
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
    if attributes != 0 || access & !SEMAPHORE_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    create_named_waitable(
        state,
        memory,
        teb,
        name,
        wide,
        Waitable::Semaphore {
            count,
            maximum,
            name: None,
        },
        access,
        maximum > 0 && count >= 0 && count <= maximum,
    )
}

pub(super) fn open_semaphore_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    open_named_waitable(
        state,
        memory,
        teb,
        access,
        inherit,
        name,
        wide,
        WaitableType::Semaphore,
    )
}

pub(super) fn open_event_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    open_named_waitable(
        state,
        memory,
        teb,
        access,
        inherit,
        name,
        wide,
        WaitableType::Event,
    )
}

pub(super) fn open_mutex_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    open_named_waitable(
        state,
        memory,
        teb,
        access,
        inherit,
        name,
        wide,
        WaitableType::Mutex,
    )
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
    }) = objects.owned_handle(handle, state.process_id)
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
    state.hooks.signal();
    Ok(1)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_event_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    manual_reset: u64,
    signaled: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if attributes != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    insert_named_waitable(
        state,
        memory,
        teb,
        name,
        wide,
        Waitable::Event {
            manual_reset: manual_reset as u32 != 0,
            signaled: signaled as u32 != 0,
        },
        EVENT_ALL_ACCESS,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_event_ex_typed(
    state: &ServicesState,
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
    if attributes != 0 || access & !EVENT_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !(CREATE_EVENT_MANUAL_RESET | CREATE_EVENT_INITIAL_SET) != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    insert_named_waitable(
        state,
        memory,
        teb,
        name,
        wide,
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
    }) = objects.owned_handle(handle, state.process_id)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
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
    if signaled {
        state.hooks.signal();
    }
    Ok(1)
}

/// A resolved guest event object. The queue keeps the object alive through the
/// `Arc`, so closing the handle after `EnqueueSetEvent` does not cancel the
/// completion signal, matching the documented object lifetime.
pub(super) struct GuestEvent {
    object: Arc<Mutex<Waitable>>,
    access: u32,
}

impl GuestEvent {
    pub(super) const fn can_modify(&self) -> bool {
        self.access & EVENT_MODIFY_STATE != 0
    }

    /// Set the event. The caller checked [`Self::can_modify`] when the command
    /// was enqueued; rights cannot widen afterwards.
    pub(super) fn signal(&self, hooks: &super::threads::SchedulerHooks) -> bool {
        if !self.can_modify() {
            return false;
        }
        let mut event = self.object.lock().expect("guest waitable state");
        let Waitable::Event { signaled, .. } = &mut *event else {
            return false;
        };
        if !*signaled {
            *signaled = true;
            hooks.signal();
        }
        true
    }

    /// Clear a manual-reset runtime event after `RetrieveErrorRecord`.
    pub(super) fn reset(&self) -> bool {
        if !self.can_modify() {
            return false;
        }
        let mut event = self.object.lock().expect("guest waitable state");
        let Waitable::Event { signaled, .. } = &mut *event else {
            return false;
        };
        *signaled = false;
        true
    }
}

/// Create a manual-reset event owned by the runtime for a queue error event.
pub(super) fn create_runtime_event(state: &ServicesState, teb: u64) -> Result<u64, ExitReason> {
    insert_waitable(
        state,
        teb,
        Waitable::Event {
            manual_reset: true,
            signaled: false,
        },
        EVENT_ALL_ACCESS,
    )
}

/// Resolve one live event handle for `EnqueueSetEvent`/`GetErrorEvent`.
pub(super) fn resolve_event_handle(state: &ServicesState, handle: u64) -> Result<GuestEvent, u32> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: object,
        access,
    }) = objects.owned_handle(handle, state.process_id)
    else {
        return Err(ERROR_INVALID_HANDLE);
    };
    if !matches!(
        &*object.lock().expect("guest waitable state"),
        Waitable::Event { .. }
    ) {
        return Err(ERROR_INVALID_HANDLE);
    }
    Ok(GuestEvent {
        object: Arc::clone(object),
        access: *access,
    })
}

/// A swapchain-owned counting semaphore. Guest handles carry wait access
/// only, so consuming or closing a handle cannot let the guest mint credits.
pub(super) struct DxgiLatencySignal {
    handle: u64,
    object: Arc<Mutex<Waitable>>,
}

pub(super) fn create_dxgi_latency_signal(
    state: &ServicesState,
    teb: u64,
    maximum: u32,
) -> Result<DxgiLatencySignal, u64> {
    if !(1..=3).contains(&maximum) {
        return Err(0x8007_0057);
    }
    let object = Arc::new(Mutex::new(Waitable::Semaphore {
        count: maximum as i32,
        maximum: maximum as i32,
        name: None,
    }));
    let mut objects = state.objects.lock().expect("guest object state");
    let handle = insert_waitable_handle(&mut objects, state, teb, Arc::clone(&object), SYNCHRONIZE)
        .map_err(|_| 0x8007_000e_u64)?;
    if handle == 0 {
        return Err(0x8007_000e);
    }
    Ok(DxgiLatencySignal { handle, object })
}

impl DxgiLatencySignal {
    pub(super) fn handle(&self) -> u64 {
        self.handle
    }

    pub(super) fn set_maximum(&self, state: &ServicesState, new_maximum: u32) {
        let mut waitable = self.object.lock().expect("guest waitable state");
        if let Waitable::Semaphore { count, maximum, .. } = &mut *waitable {
            let occupied = *maximum - *count;
            let old_count = *count;
            *maximum = new_maximum as i32;
            *count = (*maximum - occupied).max(0);
            if *count > old_count {
                state.hooks.signal();
            }
        }
    }

    pub(super) fn release_credit(&self, state: &ServicesState) {
        let mut waitable = self.object.lock().expect("guest waitable state");
        if let Waitable::Semaphore { count, maximum, .. } = &mut *waitable
            && *count < *maximum
        {
            *count += 1;
            state.hooks.signal();
        }
    }

    pub(super) fn close(&self, state: &ServicesState) {
        remove_runtime_handle(state, self.handle);
    }
}

/// Remove one runtime-owned handle. Used when a queue releases its error
/// event; an already closed guest handle is not an error.
pub(super) fn remove_runtime_handle(state: &ServicesState, handle: u64) {
    let mut objects = state.objects.lock().expect("guest object state");
    if objects.owned_handle(handle, state.process_id).is_some() {
        objects.handles.remove(&handle);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_mutex_ex_typed(
    state: &ServicesState,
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
    if attributes != 0 || access & !MUTEX_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !CREATE_MUTEX_INITIAL_OWNER != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let owned = flags & CREATE_MUTEX_INITIAL_OWNER != 0;
    insert_named_waitable(
        state,
        memory,
        teb,
        name,
        wide,
        Waitable::Mutex {
            owner: owned.then_some(owner_key(state, teb)),
            recursion: u32::from(owned),
            abandoned: false,
            name: None,
        },
        access,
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
    }) = objects.owned_handle(handle, state.process_id)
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
    if *owner != Some(owner_key(state, teb)) {
        return state.fail(teb, ERROR_NOT_OWNER, 0);
    }
    *recursion -= 1;
    if *recursion == 0 {
        *owner = None;
        state.hooks.signal();
    }
    Ok(1)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_mutex_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    initial_owner: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if attributes != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let owned = initial_owner as u32 != 0;
    insert_named_waitable(
        state,
        memory,
        teb,
        name,
        wide,
        Waitable::Mutex {
            owner: owned.then_some(owner_key(state, teb)),
            recursion: u32::from(owned),
            abandoned: false,
            name: None,
        },
        MUTEX_ALL_ACCESS,
    )
}

/// Signal a guest event object by handle, for subsystems (D3D12 fences)
/// that complete waits outside the syscall layer. Unknown handles are
/// ignored, matching a fence that outlives its event.
pub(super) fn set_event(state: &ServicesState, handle: u64) {
    let objects = state.objects.lock().expect("guest object state");
    if let Some(GuestObject::Waitable { state: event, .. }) =
        objects.owned_handle(handle, state.process_id)
        && let Ok(mut waitable) = event.lock()
        && let Waitable::Event { signaled, .. } = &mut *waitable
    {
        *signaled = true;
        drop(waitable);
        state.hooks.signal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::MockClock;

    #[test]
    fn named_semaphore_follows_session_and_live_objects() {
        let parent = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let child = parent.child_for_spawn();
        assert!(Arc::ptr_eq(&parent.session, &child.session));
        let object = Arc::new(Mutex::new(Waitable::Semaphore {
            count: 1,
            maximum: 2,
            name: None,
        }));
        let mut names = parent.session.named.lock().unwrap();
        names
            .insert(
                "SharedTable".into(),
                NamedObject::Waitable(Arc::downgrade(&object)),
            )
            .unwrap();
        assert!(names.get("SharedTable").is_some());
        assert!(object.lock().unwrap().is_ready(owner_key(&parent, 0)));
        drop(object);
        assert!(names.get("SharedTable").is_none());
        assert_ne!(owner_key(&child, 0), owner_key(&parent, 0));
    }
    #[test]
    fn child_opens_shared_waitables_and_mutex_ownership_is_process_specific() {
        let parent = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let child = parent.child_for_spawn();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x1000, b"Local\\Event\0").unwrap();
        memory.write_bytes(0x1100, b"Event\0").unwrap();
        memory.write_bytes(0x1200, b"Mutex\0").unwrap();
        parent.activate_process();
        let event = create_event_typed(&parent, &memory, 0, 0, 1, 0, 0x1000, false).unwrap();
        assert_ne!(event, 0);
        assert_eq!(
            wait_for_objects(&child, 0, &[event], false, 0).unwrap(),
            WAIT_FAILED
        );
        assert_eq!(child.last_error(0), ERROR_INVALID_HANDLE);
        assert_eq!(set_or_reset_event_typed(&child, 0, event, true).unwrap(), 0);
        assert_eq!(child.last_error(0), ERROR_INVALID_HANDLE);
        child.activate_process();
        let opened =
            open_event_typed(&child, &memory, 0, SYNCHRONIZE as u64, 0, 0x1100, false).unwrap();
        assert_ne!(opened, 0);
        assert_eq!(
            set_or_reset_event_typed(&child, 0, opened, true).unwrap(),
            0
        );
        assert_eq!(child.last_error(0), ERROR_ACCESS_DENIED);
        let duplicate = create_event_typed(&child, &memory, 0, 0, 0, 1, 0x1100, false).unwrap();
        assert_ne!(duplicate, 0);
        assert_eq!(child.last_error(0), ERROR_ALREADY_EXISTS);
        assert_eq!(
            wait_for_objects(&child, 0, &[opened], false, 0).unwrap(),
            WAIT_TIMEOUT
        );
        assert_eq!(
            set_or_reset_event_typed(&parent, 0, event, true).unwrap(),
            1
        );
        assert_eq!(
            wait_for_objects(&child, 0, &[opened], false, 0).unwrap(),
            WAIT_OBJECT_0
        );
        assert_eq!(
            create_mutex_typed(&child, &memory, 0, 0, 0, 0x1100, false).unwrap(),
            0
        );
        assert_eq!(child.last_error(0), ERROR_INVALID_HANDLE);
        parent.activate_process();
        let mutex = create_mutex_typed(&parent, &memory, 0, 0, 1, 0x1200, false).unwrap();
        assert_ne!(mutex, 0);
        child.activate_process();
        let opened_mutex = open_mutex_typed(
            &child,
            &memory,
            0,
            MUTEX_ALL_ACCESS as u64,
            0,
            0x1200,
            false,
        )
        .unwrap();
        assert_ne!(opened_mutex, 0);
        assert_eq!(
            wait_for_objects(&child, 0, &[opened_mutex], false, 0).unwrap(),
            WAIT_TIMEOUT
        );
        assert_eq!(release_mutex_typed(&child, 0, opened_mutex).unwrap(), 0);
        assert_eq!(child.last_error(0), ERROR_NOT_OWNER);
        parent.abandon_process_mutexes();
        assert_eq!(
            wait_for_objects(&child, 0, &[opened_mutex], false, 0).unwrap(),
            WAIT_ABANDONED_0
        );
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
        return create_event_ex_typed(s, m, teb, attrs, name, flags as u64, access as u64, true);
    }
    if attrs != 0 || access & !EVENT_ALL_ACCESS != 0 {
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

const ERROR_INVALID_NAME: u32 = 123;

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
        // A Global prefix names the machine-wide namespace the original
        // guest semaphore fixture exercises: since Xenora models one
        // session, it is a distinct canonical key in the same map rather
        // than a separate structure, and it can never collide with a Local
        // spelling because those never carry a separator.
        if let Some(rest) = name.strip_prefix("Global\\") {
            if rest.is_empty() || rest.contains('\\') {
                return Err(ERROR_NOT_SUPPORTED);
            }
            return Ok(format!("Global\\{rest}"));
        }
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

pub(super) fn find_named_mutex(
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
            } if existing.owner == owner.process_id && existing.text == name => {
                Some(Arc::clone(state))
            }
            _ => None,
        }
    })
}

pub(super) fn find_semaphore(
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
            } if existing.owner == owner.process_id && existing.text == name => {
                Some(Arc::clone(state))
            }
            _ => None,
        }
    })
}

pub(super) fn poll_graphics_fence_events(state: &ServicesState) {
    let ready = {
        let mut graphics = state.graphics.lock().expect("guest graphics state");
        graphics.poll_ready_fence_events().unwrap_or_default()
    };
    for handle in ready {
        signal_event_handle(state, handle);
    }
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
    let mut event = event.lock().expect("guest waitable state");
    let Waitable::Event {
        signaled: current, ..
    } = &mut *event
    else {
        return false;
    };
    *current = true;
    state.hooks.signal();
    true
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

pub(crate) const MAX_SEMAPHORE_NAME_UNITS: usize = 260;

#[derive(Clone)]
pub(super) struct SemaphoreName {
    owner: u32,
    text: String,
}
