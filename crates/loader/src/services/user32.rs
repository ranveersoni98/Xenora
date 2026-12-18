// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic USER32 windows and posted messages within a guest process.

use super::{ERROR_INVALID_PARAMETER, ERROR_NOACCESS, ERROR_NOT_SUPPORTED, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

mod phoenix_hooks;
mod windows;

pub(super) use windows::WindowState;

const MODULE: &str = "user32.dll";
const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;
const ERROR_INVALID_THREAD_ID: u32 = 1444;
const ERROR_NOT_ENOUGH_QUOTA: u32 = 1816;
const MAX_POSTED_MESSAGES: usize = 10_000;
const MSG_SIZE: usize = 48;
const WM_CLOSE: u32 = 0x0010;
const WM_USER: u32 = 0x0400;
const WM_APP_LAST: u32 = 0xbfff;
const WM_QUIT: u32 = 0x0012;
const PM_REMOVE: u32 = 0x0001;
const PM_NOYIELD: u32 = 0x0002;
// WinUser.h defines the category selectors as QS flags in the high word.
const QS_POSTMESSAGE: u32 = 0x0008;
const QS_TIMER: u32 = 0x0010;
const QS_HOTKEY: u32 = 0x0080;
const PM_QS_POSTMESSAGE: u32 = (QS_POSTMESSAGE | QS_TIMER | QS_HOTKEY) << 16;
const PM_QS_INPUT: u32 = 0x1c07_0000;
const PM_QS_PAINT: u32 = 0x0020_0000;
const PM_QS_SENDMESSAGE: u32 = 0x0040_0000;
const PM_QUEUE_CATEGORIES: u32 = PM_QS_POSTMESSAGE | PM_QS_INPUT | PM_QS_PAINT | PM_QS_SENDMESSAGE;
// Documented QS_* wake-mask bits (WinUser.h) for MsgWaitForMultipleObjects:
// QS_POSTMESSAGE/QS_TIMER/QS_HOTKEY above are the same low-word values.
const QS_KEY: u32 = 0x0001;
const QS_MOUSEMOVE: u32 = 0x0002;
const QS_MOUSEBUTTON: u32 = 0x0004;
const QS_PAINT: u32 = 0x0020;
const QS_SENDMESSAGE: u32 = 0x0040;
const QS_ALLPOSTMESSAGE: u32 = 0x0100;
const QS_RAWINPUT: u32 = 0x0400;
const QS_TOUCH: u32 = 0x0800;
const QS_POINTER: u32 = 0x1000;
const QS_VALID_MASK: u32 = QS_KEY
    | QS_MOUSEMOVE
    | QS_MOUSEBUTTON
    | QS_POSTMESSAGE
    | QS_TIMER
    | QS_PAINT
    | QS_SENDMESSAGE
    | QS_HOTKEY
    | QS_ALLPOSTMESSAGE
    | QS_RAWINPUT
    | QS_TOUCH
    | QS_POINTER;
// Categories MsgWait wakes for when the synthetic posted queue is non-empty.
// QS_TIMER/QS_PAINT/QS_HOTKEY have no producers in this model (no timers,
// paint generation or hotkeys are synthesized), so they never wake it.
// QS_SENDMESSAGE is included for lack of sent-message tracking anywhere in
// the services: there is no SendMessage queue to test, so a pending post is
// the only wake source and QS_SENDMESSAGE wakes on that alone.
const QS_WAKE_ON_POSTS: u32 = QS_KEY
    | QS_MOUSEMOVE
    | QS_MOUSEBUTTON
    | QS_POSTMESSAGE
    | QS_SENDMESSAGE
    | QS_ALLPOSTMESSAGE
    | QS_RAWINPUT
    | QS_TOUCH
    | QS_POINTER;
// MsgWaitForMultipleObjectsEx dwFlags.
const MWMO_WAITALL: u32 = 1;
const MWMO_ALERTABLE: u32 = 2;
const MWMO_INPUTAVAILABLE: u32 = 4;
const MWMO_ALL_FLAGS: u32 = MWMO_WAITALL | MWMO_ALERTABLE | MWMO_INPUTAVAILABLE;

struct PostedMessage {
    hwnd: u64,
    message: u32,
    wparam: u64,
    lparam: u64,
    time: u32,
}

impl PostedMessage {
    fn encode(&self) -> [u8; MSG_SIZE] {
        // The x64 MSG has an eight-byte HWND, alignment padding after the
        // message, two pointer-sized parameters, a timestamp and a POINT.
        // Thread messages have a zero HWND. There is no host cursor.
        let mut bytes = [0; MSG_SIZE];
        bytes[..8].copy_from_slice(&self.hwnd.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.message.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.wparam.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.lparam.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.time.to_le_bytes());
        bytes
    }

    fn matches(&self, window_filter: u64, minimum: u32, maximum: u32) -> bool {
        let matches_window = match window_filter {
            0 => true,
            u64::MAX => self.hwnd == 0,
            hwnd => self.hwnd == hwnd,
        };
        matches_window
            && (self.message == WM_QUIT
                || (minimum == 0 && maximum == 0)
                || (minimum..=maximum).contains(&self.message))
    }
}

type MessageQueues = BTreeMap<u32, VecDeque<PostedMessage>>;

fn discard_window_messages(queues: &mut MessageQueues, hwnd: u64) {
    for queue in queues.values_mut() {
        queue.retain(|message| message.hwnd != hwnd);
    }
}

fn prune_message_queues(state: &ServicesState, queues: &mut MessageQueues) {
    let threads = state.threads.lock().expect("guest thread table");
    if state.hooks.is_attached() {
        queues.retain(|id, _| threads.threads.contains_key(id));
    } else {
        queues.retain(|id, _| *id == state.thread_id);
    }
}

fn phoenix_peek_message(
    state: &ServicesState,
    windows: &Arc<Mutex<windows::WindowState>>,
    queues: &Arc<Mutex<MessageQueues>>,
    args: &crate::imports::Win64Args,
    teb: u64,
    memory: &mut crate::memory::GuestMemory,
) -> Result<u64, ExitReason> {
    let id = state.thread_id_of(teb);
    if !matches!(args.rdx, 0 | u64::MAX)
        && windows
            .lock()
            .expect("guest window state")
            .owner_of(args.rdx)
            != Some(id)
    {
        return Ok(0);
    }
    let minimum = args.r8 as u32;
    let maximum = args.r9 as u32;
    let flags = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
    if minimum > u16::MAX as u32
        || maximum > u16::MAX as u32
        || flags & !(PM_REMOVE | PM_NOYIELD | PM_QUEUE_CATEGORIES) != 0
    {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }

    let mut queues = queues.lock().expect("guest message queues");
    // Pruning can never remove a live caller's queue (never-reused thread
    // IDs), and the lookup below only reads that queue, so the peek skips the
    // thread-table lock; the post paths keep pruning.
    let queue = queues.entry(id).or_default();
    // The synthetic queue contains only posts. An empty peek still
    // establishes the queue for a later PostThreadMessage call.
    let categories = flags >> 16;
    if categories != 0 && categories & QS_POSTMESSAGE == 0 {
        return Ok(0);
    }
    let Some(index) = queue
        .iter()
        .position(|message| message.matches(args.rdx, minimum, maximum))
    else {
        return Ok(0);
    };
    let output = args.rcx;
    if output == 0
        || !memory.can_write(output, MSG_SIZE)
        || memory.write_bytes(output, &queue[index].encode()).is_err()
    {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    if flags & PM_REMOVE != 0 {
        queue.remove(index);
    }
    Ok(1)
}

fn register_message_queues(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    windows: &Arc<Mutex<windows::WindowState>>,
    queues: &Arc<Mutex<MessageQueues>>,
    hooks: &phoenix_hooks::Shared,
) {
    for symbol in ["PeekMessageA", "PeekMessageW"] {
        let direct_windows = Arc::clone(windows);
        let direct_queues = Arc::clone(queues);
        let direct_state = Arc::clone(state);
        let direct_hooks = Arc::clone(hooks);
        let windows = Arc::clone(windows);
        let queues = Arc::clone(queues);
        let state = Arc::clone(state);
        let hooks = Arc::clone(hooks);
        registry.register_callback_task_with_handler(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                if direct_hooks
                    .lock()
                    .expect("guest hooks")
                    .has_hooks(direct_state.thread_id_of(cpu.gs_base))
                {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                phoenix_peek_message(
                    &direct_state,
                    &direct_windows,
                    &direct_queues,
                    args,
                    cpu.gs_base,
                    memory,
                )
            },
            move |args, teb, memory, _| {
                let flags = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
                let found = phoenix_peek_message(&state, &windows, &queues, args, teb, memory)?;
                if found == 0 {
                    return Ok(crate::imports::CallbackStart::Return(0));
                }
                phoenix_hooks::begin(
                    &hooks,
                    teb,
                    state.thread_id_of(teb),
                    u64::from(flags & PM_REMOVE),
                    args.rcx,
                )
            },
        );
    }

    for symbol in ["PostThreadMessageA", "PostThreadMessageW"] {
        let queues = Arc::clone(queues);
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, _| {
                let mut queues = queues.lock().expect("guest message queues");
                prune_message_queues(&state, &mut queues);
                let Some(queue) = queues.get_mut(&(args.rcx as u32)) else {
                    return state.fail(cpu.gs_base, ERROR_INVALID_THREAD_ID, 0);
                };
                if queue.len() >= MAX_POSTED_MESSAGES {
                    return state.fail(cpu.gs_base, ERROR_NOT_ENOUGH_QUOTA, 0);
                }
                queue.push_back(PostedMessage {
                    hwnd: 0,
                    message: args.rdx as u32,
                    wparam: args.r8,
                    lparam: args.r9,
                    time: state.uptime_millis() as u32,
                });
                drop(queues);
                // Let a thread parked in MsgWaitForMultipleObjects retry:
                // its resume path re-checks this queue against its wake mask.
                state.hooks.signal();
                Ok(1)
            },
        );
    }

    let windows = Arc::clone(windows);
    let queues = Arc::clone(queues);
    let state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "PostMessageA",
        ServiceStatus::Partial,
        move |args, cpu, _| {
            // A flat synthetic window can receive WM_CLOSE and application-
            // defined messages. There is no broadcasting or host input.
            let message = args.rdx as u32;
            if matches!(args.rcx, 0 | 0xffff) {
                return state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            if message != WM_CLOSE && !(WM_USER..=WM_APP_LAST).contains(&message) {
                return state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            // Keep ownership validation and insertion ordered with destruction.
            let windows = windows.lock().expect("guest window state");
            let Some(owner) = windows.owner_of(args.rcx) else {
                return state.fail(cpu.gs_base, ERROR_INVALID_WINDOW_HANDLE, 0);
            };
            let mut queues = queues.lock().expect("guest message queues");
            prune_message_queues(&state, &mut queues);
            let owner_alive = if owner == state.thread_id {
                state.main_thread_alive()
            } else {
                state.worker_object(owner).is_some()
            };
            if !owner_alive {
                return state.fail(cpu.gs_base, ERROR_INVALID_WINDOW_HANDLE, 0);
            }
            let queue = queues.entry(owner).or_default();
            if queue.len() >= MAX_POSTED_MESSAGES {
                return state.fail(cpu.gs_base, ERROR_NOT_ENOUGH_QUOTA, 0);
            }
            queue.push_back(PostedMessage {
                hwnd: args.rcx,
                message,
                wparam: args.r8,
                lparam: args.r9,
                time: state.uptime_millis() as u32,
            });
            drop(queues);
            // As in PostThreadMessage: a parked MsgWait must retry so it
            // can wake on the message its wake mask asked about.
            state.hooks.signal();
            Ok(1)
        },
    );
}

struct DecodedMsgWait {
    wait_all: bool,
    timeout: u32,
    wake_mask: u32,
}

enum MsgWaitDecodeError {
    InvalidParameter,
    Fault(ExitReason),
}

/// Decode the two MsgWait layouts.
///
/// `MsgWaitForMultipleObjectsEx` is `(count, handles, timeout, wakeMask,
/// dwFlags)`. The non-Ex form is documented as `(count, handles, bWaitAll,
/// timeout, wakeMask)`, but this service originally decoded the non-Ex form
/// with the Ex layout (timeout in R8, wake mask in R9, flags on the stack),
/// and existing guests/tests were written against that shape. Accept both:
/// the stack argument decides when it can only be one thing (a wake mask
/// with bits outside the MWMO flags, or flags with bits outside the QS
/// mask); when it could be either, a large R9 reads as a timeout (the
/// documented layout) and a small one as a wake mask (the original layout).
///
/// MWMO_ALERTABLE is accepted but APCs are not delivered: Xenora's only APC
/// queue is the private main-thread SleepEx queue in
/// `phoenix_final_services`, unreachable from here and not per-thread, so
/// there is no WAIT_IO_COMPLETION (0xC0) return. Alertable waits take the
/// ordinary object/message path, as in `events::wait_for_single`.
fn decode_msg_wait(
    args: &crate::imports::Win64Args,
    memory: &crate::memory::GuestMemory,
    extended: bool,
) -> Result<DecodedMsgWait, MsgWaitDecodeError> {
    let stack_arg = args
        .get(4, memory)
        .map_err(ExitReason::MemoryFault)
        .map_err(MsgWaitDecodeError::Fault)? as u32;
    let r8 = args.r8 as u32;
    let r9 = args.r9 as u32;
    if extended {
        if stack_arg & !MWMO_ALL_FLAGS != 0 || r9 & !QS_VALID_MASK != 0 {
            return Err(MsgWaitDecodeError::InvalidParameter);
        }
        return Ok(DecodedMsgWait {
            wait_all: stack_arg & MWMO_WAITALL != 0,
            timeout: r8,
            wake_mask: r9,
        });
    }
    let real_layout = r8 <= 1 && stack_arg & !QS_VALID_MASK == 0;
    let legacy_layout = stack_arg & !MWMO_ALL_FLAGS == 0;
    let use_real_layout = match (real_layout, legacy_layout) {
        (true, false) => true,
        (false, true) => false,
        (true, true) => r9 > QS_VALID_MASK,
        (false, false) => return Err(MsgWaitDecodeError::InvalidParameter),
    };
    if use_real_layout {
        Ok(DecodedMsgWait {
            wait_all: r8 != 0,
            timeout: r9,
            wake_mask: stack_arg,
        })
    } else {
        if r9 & !QS_VALID_MASK != 0 {
            return Err(MsgWaitDecodeError::InvalidParameter);
        }
        Ok(DecodedMsgWait {
            wait_all: stack_arg & MWMO_WAITALL != 0,
            timeout: r8,
            wake_mask: r9,
        })
    }
}

/// Whether the calling thread's posted queue holds a message the wake mask
/// asks to be woken for. The queue holds only posts (see `phoenix_peek_message`),
/// so any entry counts for the QS_WAKE_ON_POSTS categories.
fn message_wake_pending(
    state: &ServicesState,
    queues: &Arc<Mutex<MessageQueues>>,
    teb: u64,
    wake_mask: u32,
) -> bool {
    if wake_mask & QS_WAKE_ON_POSTS == 0 {
        return false;
    }
    let id = state.thread_id_of(teb);
    // Only the caller's queue is consulted; a stale queue for a dead thread
    // cannot change this answer, so no prune is needed on the wait path.
    let queues = queues.lock().expect("guest message queues");
    queues.get(&id).is_some_and(|queue| !queue.is_empty())
}

/// Reject unknown, duplicated or access-denied handles before the message
/// check, so a pending post cannot mask a WAIT_FAILED the object wait would
/// have reported. Mirrors the validation in `events::wait_for_objects`.
fn validate_msg_wait_handles(
    state: &ServicesState,
    handles: &[u64],
    wait_all: bool,
) -> Result<(), u32> {
    use super::events::waitable_for_handle;
    let objects = state.objects.lock().expect("guest object state");
    // The caller bounds the handle array to 64 entries, so the duplicate
    // check needs no per-wait heap allocation.
    let mut seen = [0usize; 64];
    let mut seen_len = 0;
    for (index, handle) in handles.iter().enumerate() {
        // Duplicate handles are only an error for wait-all (mirrors
        // events::wait_for_objects); wait-any resolves to the lowest index.
        if wait_all && handles[..index].contains(handle) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let object = waitable_for_handle(objects.handles.get(handle), *handle)?;
        if wait_all {
            let pointer = Arc::as_ptr(object) as usize;
            if seen[..seen_len].contains(&pointer) {
                return Err(ERROR_INVALID_PARAMETER);
            }
            seen[seen_len] = pointer;
            seen_len += 1;
        }
    }
    Ok(())
}

fn msg_wait_for_multiple_objects(
    state: &ServicesState,
    queues: &Arc<Mutex<MessageQueues>>,
    args: &crate::imports::Win64Args,
    teb: u64,
    memory: &mut crate::memory::GuestMemory,
    extended: bool,
) -> Result<u64, ExitReason> {
    use super::events::{WAIT_FAILED, resume_wait, wait_for_objects};
    let count = args.rcx as u32;
    if let Some(result) = resume_wait(state, teb) {
        return match result {
            Ok(value) => Ok(value),
            Err(ExitReason::GuestBlocked) => {
                // Parked on the objects alone; a post that arrived since
                // (the post services signal a retry) wakes the wait when
                // the wake mask covers it. Clear the parked wait so the
                // next call starts fresh.
                if (1..=64).contains(&count)
                    && let Ok(decoded) = decode_msg_wait(args, memory, extended)
                    && message_wake_pending(state, queues, teb, decoded.wake_mask)
                {
                    state
                        .threads
                        .lock()
                        .expect("guest thread table")
                        .waits
                        .remove(&teb);
                    return Ok(u64::from(count));
                }
                Err(ExitReason::GuestBlocked)
            }
            Err(error) => Err(error),
        };
    }
    let decoded = match decode_msg_wait(args, memory, extended) {
        Ok(decoded) => decoded,
        Err(MsgWaitDecodeError::InvalidParameter) => {
            return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED);
        }
        Err(MsgWaitDecodeError::Fault(error)) => return Err(error),
    };
    if !(1..=64).contains(&count) || args.rdx == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED);
    }
    let mut handles = [0; 64];
    let handles = &mut handles[..count as usize];
    for (index, handle) in handles.iter_mut().enumerate() {
        let slot = args
            .rdx
            .checked_add(index as u64 * 8)
            .ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?;
        *handle = memory.read_u64(slot).map_err(ExitReason::MemoryFault)?;
    }
    if let Err(error) = validate_msg_wait_handles(state, handles, decoded.wait_all) {
        return state.fail(teb, error, WAIT_FAILED);
    }
    // Message wake: WAIT_OBJECT_0 + count signals "a message is available"
    // without consuming any object, so a signaled auto-reset object stays
    // signaled for the next wait and the message stays queued for PeekMessage.
    if message_wake_pending(state, queues, teb, decoded.wake_mask) {
        return Ok(u64::from(count));
    }
    wait_for_objects(state, teb, handles, decoded.wait_all, decoded.timeout)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let windows = Arc::clone(&state.windows);
    let queues = Arc::new(Mutex::new(MessageQueues::new()));
    let hooks = phoenix_hooks::register(registry, state);
    register_message_queues(registry, state, &windows, &queues, &hooks);
    windows::register(registry, state, &windows, &queues);

    // Ordinary messages do not produce characters. The headless model has
    // no keyboard layout with which to translate virtual-key messages.
    let translate_state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "TranslateMessage",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let mut message = [0; MSG_SIZE];
            if args.rcx == 0 || memory.read_bytes(args.rcx, &mut message).is_err() {
                return translate_state.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            let id = u32::from_le_bytes(message[8..12].try_into().unwrap());
            if matches!(id, 0x0100 | 0x0101 | 0x0104 | 0x0105) {
                return translate_state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            Ok(0)
        },
    );

    // MsgWaitForMultipleObjects[/Ex]: wait on kernel objects and, when the
    // wake mask covers posted/input categories, on the calling thread's
    // posted-message queue (WAIT_OBJECT_0 + count). See decode_msg_wait for
    // the two argument layouts and the alertable/APC limitation.
    for (symbol, extended) in [
        ("MsgWaitForMultipleObjects", false),
        ("MsgWaitForMultipleObjectsEx", true),
    ] {
        let wait_state = Arc::clone(state);
        let wait_queues = Arc::clone(&queues);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                msg_wait_for_multiple_objects(
                    &wait_state,
                    &wait_queues,
                    args,
                    cpu.gs_base,
                    memory,
                    extended,
                )
            },
        );
    }

    for (module, symbols) in [
        (
            "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0.dll",
            &["RegisterClassExA", "CreateWindowExA", "DefWindowProcA"][..],
        ),
        (
            "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll",
            &["ShowWindow"],
        ),
        (
            "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0.dll",
            &["DispatchMessageA", "PeekMessageA"],
        ),
        (
            "ext-ms-win-rtcore-ntuser-message-l1-1-0.dll",
            &["TranslateMessage"],
        ),
    ] {
        for symbol in symbols {
            registry.alias(module, MODULE, symbol);
        }
    }
}

#[cfg(test)]
#[test]
fn a_new_thread_message_queue_is_empty() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    for (symbol, expected) in [
        ("PeekMessageW", 0),
        ("TranslateMessage", 0),
        ("IsWindowVisible", 0),
        ("IsIconic", 0),
    ] {
        let mut cpu = CpuState::default();
        if matches!(symbol, "PeekMessageW" | "TranslateMessage") {
            cpu.set(Register::Rcx, 0x1300);
        }
        if symbol == "PeekMessageW" {
            cpu.set(Register::Rsp, 0x2000);
            memory.write_u64(0x2028, u64::from(PM_QS_INPUT)).unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        assert_eq!(
            (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory).unwrap(),
            expected,
            "{symbol} answers honestly for a windowless machine"
        );
    }

    // An empty category selection still created the current thread's queue.
    let mut cpu = CpuState::default();
    cpu.set(Register::Rcx, u64::from(state.thread_id));
    cpu.set(Register::Rdx, u64::from(WM_USER));
    let post = registry
        .resolve(MODULE, &ImportName::Name("PostThreadMessageA".to_owned()))
        .unwrap();
    assert_eq!(
        (post.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory).unwrap(),
        1
    );

    // MsgWaitForMultipleObjects: invalid counts and handles fail honestly,
    // and the wait machinery serves the object half of the contract.
    {
        let wait = registry
            .resolve(
                MODULE,
                &ImportName::Name("MsgWaitForMultipleObjects".to_owned()),
            )
            .unwrap();
        let call_wait = |memory: &mut GuestMemory, args: &[u64]| {
            let mut cpu = CpuState::default();
            for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
                .into_iter()
                .zip(args)
            {
                cpu.set(reg, value);
            }
            cpu.set(Register::Rsp, 0x2000);
            for (index, &value) in args.iter().enumerate().skip(4) {
                memory
                    .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                    .unwrap();
            }
            (wait.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
        };
        memory.write_u64(0x1300, 0xDEAD).unwrap();
        // A count of zero or beyond 64 is invalid, whatever the handles say.
        assert_eq!(
            call_wait(&mut memory, &[0, 0x1300, 0, 0, 0]),
            u32::MAX as u64
        );
        assert_eq!(
            call_wait(&mut memory, &[65, 0x1300, 0, 0, 0]),
            u32::MAX as u64
        );
        // A handle the kernel does not know is WAIT_FAILED.
        assert_eq!(
            call_wait(&mut memory, &[1, 0x1300, 0, 0, 0]),
            u32::MAX as u64
        );
        // Unknown flags are invalid. The alertable flag is accepted now
        // (APCs are not delivered; see decode_msg_wait), but this handle is
        // still unknown, so the wait fails before any message check.
        assert_eq!(
            call_wait(&mut memory, &[1, 0x1300, 0, 0, 8]),
            u32::MAX as u64
        );
        assert_eq!(
            call_wait(&mut memory, &[1, 0x1300, 0, 0, 2]),
            u32::MAX as u64
        );
    }
}

#[cfg(test)]
#[test]
fn msg_wait_wakes_on_posted_message_only_when_mask_allows() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();

    // A real, unsignaled event handle so handle validation passes; the
    // second slot holds an unknown handle.
    let event = crate::services::events::create_event_typed(&state, 0, 0, 0, 0, 0).unwrap();
    assert_ne!(event, 0);
    memory.write_u64(0x1300, event).unwrap();
    memory.write_u64(0x1308, 0xDEAD).unwrap();

    // An empty PeekMessage creates the thread queue, then post one message.
    {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0x1400);
        cpu.set(Register::Rsp, 0x2000);
        memory.write_u64(0x2028, u64::from(PM_QS_INPUT)).unwrap();
        let peek = registry
            .resolve(MODULE, &ImportName::Name("PeekMessageW".to_owned()))
            .unwrap();
        assert_eq!(
            (peek.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory).unwrap(),
            0
        );
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, u64::from(state.thread_id));
        cpu.set(Register::Rdx, u64::from(WM_USER));
        let post = registry
            .resolve(MODULE, &ImportName::Name("PostThreadMessageA".to_owned()))
            .unwrap();
        assert_eq!(
            (post.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory).unwrap(),
            1
        );
    }

    let call_wait = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    const WAIT_TIMEOUT: u64 = 258;
    // WAIT_OBJECT_0 + count (1) is the documented "message available" result.
    // mask = 0: the pending post does not wake the wait; the unsignaled
    // event times out the zero-length poll instead.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjects",
            &[1, 0x1300, 0, 0, 0]
        ),
        WAIT_TIMEOUT
    );
    // QS_POSTMESSAGE in the wake mask wakes on the posted message.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjects",
            &[1, 0x1300, 0, u64::from(QS_POSTMESSAGE), 0],
        ),
        1
    );
    // Input categories wake on the same queue presence.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjects",
            &[
                1,
                0x1300,
                0,
                u64::from(QS_KEY | QS_MOUSEMOVE | QS_POSTMESSAGE),
                0,
            ],
        ),
        1
    );
    // QS_TIMER has no producer in the synthetic model, so it does not wake.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjects",
            &[1, 0x1300, 0, u64::from(QS_TIMER), 0],
        ),
        WAIT_TIMEOUT
    );
    // The documented non-Ex layout: bWaitAll in R8, timeout in R9, wake
    // mask on the stack.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjects",
            &[1, 0x1300, 0, 0, u64::from(QS_POSTMESSAGE)],
        ),
        1
    );
    // The Ex form wakes the same way, and MWMO_ALERTABLE is accepted
    // (APC delivery is not modeled; see decode_msg_wait).
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjectsEx",
            &[1, 0x1300, 0, u64::from(QS_POSTMESSAGE), 0],
        ),
        1
    );
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjectsEx",
            &[
                1,
                0x1300,
                0,
                u64::from(QS_POSTMESSAGE),
                u64::from(MWMO_ALERTABLE)
            ],
        ),
        1
    );
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjectsEx",
            &[1, 0x1300, 0, 0, u64::from(MWMO_ALERTABLE)],
        ),
        WAIT_TIMEOUT
    );
    // Unknown Ex flags are invalid.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjectsEx",
            &[1, 0x1300, 0, 0, 8]
        ),
        u32::MAX as u64
    );
    // An unknown handle fails even when a message would wake the wait.
    assert_eq!(
        call_wait(
            &mut memory,
            "MsgWaitForMultipleObjects",
            &[1, 0x1308, 0, u64::from(QS_POSTMESSAGE), 0],
        ),
        u32::MAX as u64
    );
}

#[cfg(test)]
#[test]
fn parked_msg_wait_wakes_on_thread_post_after_signal() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let main = CpuState::default();
    state.attach_scheduler(&main, &memory).unwrap();

    let event = crate::services::events::create_event_typed(&state, 0, 0, 0, 0, 0).unwrap();
    assert_ne!(event, 0);
    memory.write_u64(0x1300, event).unwrap();

    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| -> Result<u64, ExitReason> {
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
    };

    // An empty PeekMessage creates this thread's queue.
    assert_eq!(
        call(
            &mut memory,
            "PeekMessageW",
            &[0x1400, 0, 0, 0, u64::from(PM_QS_INPUT)]
        )
        .unwrap(),
        0
    );

    // Park in MsgWaitForMultipleObjectsEx: unsignaled event, empty queue,
    // infinite timeout, QS_POSTMESSAGE wake mask.
    let wait_args = [1, 0x1300, u64::from(u32::MAX), u64::from(QS_POSTMESSAGE), 0];
    assert!(matches!(
        call(&mut memory, "MsgWaitForMultipleObjectsEx", &wait_args),
        Err(ExitReason::GuestBlocked)
    ));

    let generation = state.hooks.wake_generation();
    assert_eq!(
        call(
            &mut memory,
            "PostThreadMessageA",
            &[u64::from(state.thread_id), u64::from(WM_USER)]
        )
        .unwrap(),
        1
    );
    assert!(
        state.hooks.wake_generation() > generation,
        "PostThreadMessage must signal (loss-free) so the parked MsgWait retries"
    );
    // Next turn: the resume sees the posted message under the wake mask and
    // returns WAIT_OBJECT_0 + count without consuming the event.
    assert_eq!(
        call(&mut memory, "MsgWaitForMultipleObjectsEx", &wait_args).unwrap(),
        1
    );
    state.detach_scheduler(&mut memory, None);
}

#[cfg(test)]
#[test]
fn synthetic_window_filters_and_destruction_preserve_thread_messages() {
    let posted = |hwnd, message| PostedMessage {
        hwnd,
        message,
        wparam: 0,
        lparam: 0,
        time: 0,
    };
    let window = 0x1234;
    let record = posted(window, WM_USER);
    assert!(record.matches(0, WM_USER, WM_USER));
    assert!(record.matches(window, WM_USER, WM_USER));
    assert!(!record.matches(u64::MAX, 0, 0));
    assert!(!record.matches(window + 1, 0, 0));
    assert!(!record.matches(window, WM_CLOSE, WM_CLOSE));

    let quit = posted(0, WM_QUIT);
    assert!(quit.matches(0, WM_USER, WM_USER));
    assert!(quit.matches(u64::MAX, WM_USER, WM_USER));
    assert!(!quit.matches(window, 0, 0));

    let mut queues = MessageQueues::from([(1, VecDeque::from([record, quit]))]);
    discard_window_messages(&mut queues, window);
    assert_eq!(queues[&1].len(), 1);
    assert_eq!(queues[&1][0].message, WM_QUIT);
}
