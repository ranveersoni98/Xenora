// SPDX-License-Identifier: GPL-3.0-or-later
//! Process-local, thread-local WH_GETMESSAGE hooks over synthetic posted messages.
//! No host hooks, global hooks, input monitoring or cross-thread injection.
use super::{MODULE, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const WH_GETMESSAGE: u32 = 3;
const MAX_HOOKS: usize = 128;
const MAX_NESTED: usize = 32;
#[derive(Clone, Copy)]
struct Hook {
    owner: u32,
    entry: u64,
}
#[derive(Clone)]
struct Frame {
    token: u64,
    chain: Arc<Vec<u64>>,
    index: usize,
}
#[derive(Default)]
pub(super) struct Hooks {
    next: u64,
    next_frame: u64,
    live: BTreeMap<u64, Hook>,
    active: BTreeMap<u64, Vec<Frame>>,
}
pub(super) type Shared = Arc<Mutex<Hooks>>;
impl Hooks {
    pub(super) fn has_hooks(&self, owner: u32) -> bool {
        self.live.values().any(|h| h.owner == owner)
    }
}
struct Task {
    state: Shared,
    teb: u64,
    token: u64,
    peek: bool,
}
impl Drop for Task {
    fn drop(&mut self) {
        let mut s = self.state.lock().expect("guest hooks");
        if let Some(frames) = s.active.get_mut(&self.teb) {
            frames.retain(|f| f.token != self.token);
            if frames.is_empty() {
                s.active.remove(&self.teb);
            }
        }
    }
}
impl CallbackTask for Task {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        _: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(if self.peek { 1 } else { result }))
    }
}
fn invoke(
    state: &Shared,
    teb: u64,
    chain: Arc<Vec<u64>>,
    start: usize,
    args: [u64; 4],
    peek: bool,
) -> Result<CallbackStart, ExitReason> {
    let mut s = state.lock().expect("guest hooks");
    let next = chain
        .iter()
        .enumerate()
        .skip(start)
        .find_map(|(index, h)| s.live.get(h).map(|v| (index, v.entry)));
    let Some((index, entry)) = next else {
        return Ok(CallbackStart::Return(u64::from(peek)));
    };
    if s.active.get(&teb).map_or(0, Vec::len) >= MAX_NESTED {
        return Err(LIMIT);
    }
    s.next_frame = s.next_frame.checked_add(1).ok_or(LIMIT)?;
    let token = s.next_frame;
    s.active.entry(teb).or_default().push(Frame {
        token,
        chain,
        index,
    });
    drop(s);
    Ok(CallbackStart::Call {
        task: Box::new(Task {
            state: Arc::clone(state),
            teb,
            token,
            peek,
        }),
        entry,
        args,
    })
}
pub(super) fn begin(
    state: &Shared,
    teb: u64,
    owner: u32,
    remove: u64,
    msg: u64,
) -> Result<CallbackStart, ExitReason> {
    let chain = state
        .lock()
        .expect("guest hooks")
        .live
        .iter()
        .rev()
        .filter_map(|(&h, v)| (v.owner == owner).then_some(h))
        .collect();
    invoke(state, teb, Arc::new(chain), 0, [0, remove, msg, 0], true)
}
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) -> Shared {
    let hooks: Shared = Arc::new(Mutex::new(Hooks::default()));
    let h = Arc::clone(&hooks);
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "SetWindowsHookW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            let owner = st.thread_id_of(teb);
            // Legacy SetWindowsHookW uses the current guest thread; two arguments.
            if a.rcx as u32 != WH_GETMESSAGE {
                return st.fail(teb, 50, 0);
            }
            if a.rdx == 0 || m.fetch_instruction_byte(a.rdx).is_err() {
                return st.fail(teb, 87, 0);
            }
            let mut hooks = h.lock().expect("guest hooks");
            hooks.live.retain(|_, v| {
                if v.owner == st.thread_id {
                    st.main_thread_alive()
                } else {
                    st.worker_object(v.owner).is_some()
                }
            });
            if hooks.live.len() >= MAX_HOOKS {
                return st.fail(teb, 1816, 0);
            }
            let Some(next) = hooks.next.checked_add(1) else {
                return st.fail(teb, 8, 0);
            };
            let Some(handle) = 0x5048_0000_0000u64.checked_add(next) else {
                return st.fail(teb, 8, 0);
            };
            hooks.next = next;
            hooks.live.insert(
                handle,
                Hook {
                    owner,
                    entry: a.rdx,
                },
            );
            Ok(handle)
        },
    );
    let h = Arc::clone(&hooks);
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "UnhookWindowsHook",
        ServiceStatus::Partial,
        move |a, c, _| {
            let mut hooks = h.lock().expect("guest hooks");
            // Legacy UnhookWindowsHook takes the hook type and callback address,
            // not an HHOOK (the latter is UnhookWindowsHookEx).
            if a.rcx as u32 != WH_GETMESSAGE {
                return st.fail(c.gs_base, 1428, 0);
            }
            let owner = st.thread_id_of(c.gs_base);
            let handle = hooks
                .live
                .iter()
                .rev()
                .find_map(|(&k, v)| (v.owner == owner && v.entry == a.rdx).then_some(k));
            match handle {
                Some(k) => {
                    hooks.live.remove(&k);
                    Ok(1)
                }
                None => st.fail(c.gs_base, 1404, 0),
            }
        },
    );

    // Phoenix 205: reuse the existing synthetic WH_GETMESSAGE chain.
    // Only the calling guest thread is supported; no host or global hooks.
    let h = Arc::clone(&hooks);
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "SetWindowsHookExW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            let owner = st.thread_id_of(teb);
            if a.rcx as u32 != WH_GETMESSAGE || a.r8 != 0 || a.r9 as u32 == 0 {
                return st.fail(teb, 50, 0);
            }
            if a.r9 as u32 != owner {
                return st.fail(teb, 1444, 0);
            }
            if a.rdx == 0 || m.fetch_instruction_byte(a.rdx).is_err() {
                return st.fail(teb, 87, 0);
            }
            let mut table = h.lock().expect("guest hooks");
            table.live.retain(|_, v| {
                if v.owner == st.thread_id {
                    st.main_thread_alive()
                } else {
                    st.worker_object(v.owner).is_some()
                }
            });
            if table.live.len() >= MAX_HOOKS {
                return st.fail(teb, 1816, 0);
            }
            let Some(next) = table.next.checked_add(1) else {
                return st.fail(teb, 8, 0);
            };
            let Some(handle) = 0x5048_0000_0000u64.checked_add(next) else {
                return st.fail(teb, 8, 0);
            };
            table.next = next;
            table.live.insert(
                handle,
                Hook {
                    owner,
                    entry: a.rdx,
                },
            );
            Ok(handle)
        },
    );
    let h = Arc::clone(&hooks);
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "UnhookWindowsHookEx",
        ServiceStatus::Partial,
        move |a, c, _| {
            let mut table = h.lock().expect("guest hooks");
            if table.live.remove(&a.rcx).is_some() {
                Ok(1)
            } else {
                st.fail(c.gs_base, 1404, 0)
            }
        },
    );

    let h = Arc::clone(&hooks);
    registry.register_callback_task(
        MODULE,
        "CallNextHookEx",
        ServiceStatus::Partial,
        move |a, teb, _, _| {
            let frame = h
                .lock()
                .expect("guest hooks")
                .active
                .get(&teb)
                .and_then(|v| v.last())
                .cloned();
            let Some(frame) = frame else {
                return Ok(CallbackStart::Return(0));
            };
            invoke(
                &h,
                teb,
                frame.chain,
                frame.index + 1,
                [a.rdx, a.r8, a.r9, 0],
                false,
            )
        },
    );
    hooks
}
