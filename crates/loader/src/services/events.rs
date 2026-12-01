// SPDX-License-Identifier: GPL-3.0-or-later

//! Event, semaphore and mutex objects and waits. A wait that cannot
//! resolve at once blocks the guest thread if a scheduler is attached, and is
//! unsupported otherwise.

use super::threads::{Pending, PendingWait};
use super::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, KERNEL32, ObjectState,
    ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::sync::{Arc, Mutex, Weak};

const SYNCH_API: &str = "api-ms-win-core-synch-l1-1-0.dll";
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
    fn is_ready(&self, teb: u64) -> bool {
        match self {
            Self::Event { signaled, .. } => *signaled,
            Self::Semaphore { count, .. } => *count > 0,
            Self::Mutex { owner, .. } => owner.is_none_or(|owner| owner == teb),
            Self::Thread { exit_code, .. } => exit_code.is_some(),
        }
    }

    /// Take the signal; true if it was an abandoned mutex.
    fn consume(&mut self, teb: u64) -> bool {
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

fn read_semaphore_name(memory: &GuestMemory, address: u64, wide: bool) -> Result<String, u32> {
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
        if name.contains('\\') {
            return Err(ERROR_NOT_SUPPORTED);
        }
        return Ok(name);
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

fn insert_mutex(
    state: &ServicesState,
    teb: u64,
    initial_owner: bool,
    access: u32,
) -> Result<u64, ExitReason> {
    let object = Waitable::Mutex {
        owner: initial_owner.then_some(teb),
        recursion: u32::from(initial_owner),
        abandoned: false,
    };
    insert_waitable(state, teb, object, access)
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for symbol in ["CreateEventA", "CreateEventW"] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let attributes = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let manual_reset = args.get(1, mem).map_err(ExitReason::MemoryFault)? as u32 != 0;
            let signaled = args.get(2, mem).map_err(ExitReason::MemoryFault)? as u32 != 0;
            let name = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
            if attributes != 0 || name != 0 {
                return state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            insert_waitable(
                &state,
                cpu.gs_base,
                Waitable::Event {
                    manual_reset,
                    signaled,
                },
                EVENT_ALL_ACCESS,
            )
        });
    }

    for symbol in ["CreateEventExA", "CreateEventExW"] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let attributes = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let name = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
            let flags = args.get(2, mem).map_err(ExitReason::MemoryFault)? as u32;
            let access = args.get(3, mem).map_err(ExitReason::MemoryFault)? as u32;
            if attributes != 0 || name != 0 || access & !EVENT_ALL_ACCESS != 0 {
                return state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            if flags & !(CREATE_EVENT_MANUAL_RESET | CREATE_EVENT_INITIAL_SET) != 0 {
                return state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            insert_waitable(
                &state,
                cpu.gs_base,
                Waitable::Event {
                    manual_reset: flags & CREATE_EVENT_MANUAL_RESET != 0,
                    signaled: flags & CREATE_EVENT_INITIAL_SET != 0,
                },
                access,
            )
        });
    }

    for (symbol, signaled) in [("SetEvent", true), ("ResetEvent", false)] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let handle = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let objects = state.objects.lock().expect("guest object state");
            let Some(GuestObject::Waitable {
                state: event,
                access,
            }) = objects.handles.get(&handle)
            else {
                return state.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
            };
            let mut event = event.lock().expect("guest waitable state");
            let Waitable::Event {
                signaled: current, ..
            } = &mut *event
            else {
                return state.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
            };
            if access & EVENT_MODIFY_STATE == 0 {
                return state.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0);
            }
            *current = signaled;
            if signaled {
                state.hooks.signal();
            }
            Ok(1)
        });
    }

    for (symbol, wide, extended) in [
        ("CreateSemaphoreA", false, false),
        ("CreateSemaphoreW", true, false),
        ("CreateSemaphoreExA", false, true),
        ("CreateSemaphoreExW", true, true),
    ] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let attributes = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let count = args.get(1, mem).map_err(ExitReason::MemoryFault)? as i32;
            let maximum = args.get(2, mem).map_err(ExitReason::MemoryFault)? as i32;
            let name = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
            let access = if extended {
                let flags = args.get(4, mem).map_err(ExitReason::MemoryFault)? as u32;
                let access = args.get(5, mem).map_err(ExitReason::MemoryFault)? as u32;
                if flags != 0 {
                    return state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                }
                access
            } else {
                SEMAPHORE_ALL_ACCESS
            };
            let teb = cpu.gs_base;
            if attributes != 0 || access & !SEMAPHORE_ALL_ACCESS != 0 {
                return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
            }
            let name = match name {
                0 => None,
                address => match read_semaphore_name(mem, address, wide) {
                    Ok(text) => Some(text),
                    Err(error) => return state.fail(teb, error, 0),
                },
            };
            let mut objects = state.objects.lock().expect("guest object state");
            if let Some(text) = &name
                && let Some(object) = find_semaphore(&objects, &state, text)
            {
                let handle = insert_waitable_handle(&mut objects, &state, teb, object, access)?;
                if handle != 0 {
                    state.set_last_error(teb, ERROR_ALREADY_EXISTS);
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
                    owner: Arc::downgrade(&state),
                    text,
                }),
            }));
            let handle = insert_waitable_handle(&mut objects, &state, teb, object, access)?;
            if named && handle != 0 {
                state.set_last_error(teb, 0);
            }
            Ok(handle)
        });
    }

    for (symbol, wide) in [("OpenSemaphoreA", false), ("OpenSemaphoreW", true)] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let access = args.get(0, mem).map_err(ExitReason::MemoryFault)? as u32;
            let inherit = args.get(1, mem).map_err(ExitReason::MemoryFault)? as u32 != 0;
            let name = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
            let teb = cpu.gs_base;
            if inherit || access & !SEMAPHORE_ALL_ACCESS != 0 {
                return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
            }
            if name == 0 {
                return state.fail(teb, ERROR_INVALID_NAME, 0);
            }
            let text = match read_semaphore_name(mem, name, wide) {
                Ok(name) => name,
                Err(error) => return state.fail(teb, error, 0),
            };
            let mut objects = state.objects.lock().expect("guest object state");
            let Some(object) = find_semaphore(&objects, &state, &text) else {
                return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
            };
            insert_waitable_handle(&mut objects, &state, teb, object, access)
        });
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }

    let release = Arc::clone(state);
    registry.register(KERNEL32, "ReleaseSemaphore", move |args, cpu, mem| {
        let handle = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        let amount = args.get(1, mem).map_err(ExitReason::MemoryFault)? as i32;
        let output = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
        if amount <= 0 {
            return release.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
        }
        let objects = release.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable { state, access }) = objects.handles.get(&handle) else {
            return release.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        };
        let mut state = state.lock().expect("guest waitable state");
        let Waitable::Semaphore { count, maximum, .. } = &mut *state else {
            return release.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        };
        if access & SEMAPHORE_MODIFY_STATE == 0 {
            return release.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0);
        }
        if amount > *maximum - *count {
            return release.fail(cpu.gs_base, ERROR_TOO_MANY_POSTS, 0);
        }
        if output != 0 && mem.write_u32(output, *count as u32).is_err() {
            return release.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        *count += amount;
        release.hooks.signal();
        Ok(1)
    });

    for symbol in ["CreateMutexA", "CreateMutexW"] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let attributes = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let initial_owner = args.get(1, mem).map_err(ExitReason::MemoryFault)? as u32 != 0;
            let name = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
            if attributes != 0 || name != 0 {
                return state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            insert_mutex(&state, cpu.gs_base, initial_owner, MUTEX_ALL_ACCESS)
        });
    }

    for symbol in ["CreateMutexExA", "CreateMutexExW"] {
        let state = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let attributes = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let name = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
            let flags = args.get(2, mem).map_err(ExitReason::MemoryFault)? as u32;
            let access = args.get(3, mem).map_err(ExitReason::MemoryFault)? as u32;
            if attributes != 0 || name != 0 || access & !MUTEX_ALL_ACCESS != 0 {
                return state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            if flags & !CREATE_MUTEX_INITIAL_OWNER != 0 {
                return state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let initial_owner = flags & CREATE_MUTEX_INITIAL_OWNER != 0;
            insert_mutex(&state, cpu.gs_base, initial_owner, access)
        });
    }

    let release = Arc::clone(state);
    registry.register(KERNEL32, "ReleaseMutex", move |args, cpu, mem| {
        let handle = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        let objects = release.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable { state, .. }) = objects.handles.get(&handle) else {
            return release.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        };
        let mut state = state.lock().expect("guest waitable state");
        let Waitable::Mutex {
            owner, recursion, ..
        } = &mut *state
        else {
            return release.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        };
        if *owner != Some(cpu.gs_base) {
            return release.fail(cpu.gs_base, ERROR_NOT_OWNER, 0);
        }
        *recursion -= 1;
        if *recursion == 0 {
            *owner = None;
            release.hooks.signal();
        }
        Ok(1)
    });

    for symbol in [
        "CreateEventA",
        "CreateEventW",
        "CreateEventExA",
        "CreateEventExW",
        "SetEvent",
        "ResetEvent",
        "CreateSemaphoreA",
        "CreateSemaphoreW",
        "ReleaseSemaphore",
        "CreateMutexA",
        "CreateMutexW",
        "CreateMutexExA",
        "CreateMutexExW",
        "ReleaseMutex",
    ] {
        registry.alias(SYNCH_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
    for module in [
        "api-ms-win-core-synch-l1-2-0.dll",
        "api-ms-win-core-synch-l1-2-1.dll",
    ] {
        for symbol in ["CreateEventExA", "CreateEventExW"] {
            registry.alias(module, KERNEL32, symbol);
        }
    }
    // Microsoft’s API-set catalog lists the ANSI entry separately and the
    // wide entry in three revisions of the core synchronization API set.
    for (module, symbol) in [
        (
            "api-ms-win-core-synch-ansi-l1-1-0.dll",
            "CreateSemaphoreExA",
        ),
        (SYNCH_API, "CreateSemaphoreExW"),
        ("api-ms-win-core-synch-l1-2-0.dll", "CreateSemaphoreExW"),
        ("api-ms-win-core-synch-l1-2-1.dll", "CreateSemaphoreExW"),
        ("api-ms-win-core-synch-l1-2-1.dll", "CreateSemaphoreW"),
    ] {
        registry.alias(module, KERNEL32, symbol);
    }
    registry.set_status(KERNEL32, "CreateSemaphoreExA", ServiceStatus::Partial);
    registry.set_status(KERNEL32, "CreateSemaphoreExW", ServiceStatus::Partial);
}

fn waitable_for_handle(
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
        try_satisfy(&objects, pending.all, teb)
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
            } = &mut *object.lock().expect("guest waitable state")
                && *owner == Some(teb)
            {
                (*owner, *recursion, *abandoned) = (None, 0, true);
            }
        }
    }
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
}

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
        attributes,
        count,
        maximum,
        name,
        wide,
        SEMAPHORE_ALL_ACCESS,
    )
}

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
    if flags != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    create_semaphore_inner(
        state,
        memory,
        teb,
        attributes,
        count,
        maximum,
        name,
        wide,
        access as u32,
    )
}

fn create_semaphore_inner(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
    access: u32,
) -> Result<u64, ExitReason> {
    if attributes != 0 || access & !SEMAPHORE_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let name = match name {
        0 => None,
        address => match read_semaphore_name(memory, address, wide) {
            Ok(text) => Some(text),
            Err(error) => return state.fail(teb, error, 0),
        },
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(text) = &name
        && let Some(object) = find_semaphore(&objects, state, text)
    {
        let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
        if handle != 0 {
            state.set_last_error(teb, ERROR_ALREADY_EXISTS);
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
    if inherit != 0 || access & !SEMAPHORE_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if name == 0 {
        return state.fail(teb, ERROR_INVALID_NAME, 0);
    }
    let text = match read_semaphore_name(memory, name, wide) {
        Ok(name) => name,
        Err(error) => return state.fail(teb, error, 0),
    };
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(object) = find_semaphore(&objects, state, &text) else {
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
    let Some(GuestObject::Waitable { state: waitable, access }) = objects.handles.get(&handle) else {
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

pub(super) fn create_event_typed(
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    manual_reset: u64,
    signaled: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    if attributes != 0 || name != 0 {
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
    let flags = flags as u32;
    let access = access as u32;
    if attributes != 0 || name != 0 || access & !EVENT_ALL_ACCESS != 0 {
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

pub(super) fn create_mutex_ex_typed(
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    let access = access as u32;
    if attributes != 0 || name != 0 || access & !MUTEX_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !CREATE_MUTEX_INITIAL_OWNER != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    insert_mutex(state, teb, flags & CREATE_MUTEX_INITIAL_OWNER != 0, access)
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
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    initial_owner: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    if attributes != 0 || name != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    insert_mutex(state, teb, initial_owner as u32 != 0, MUTEX_ALL_ACCESS)
}
