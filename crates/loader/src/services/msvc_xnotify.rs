// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft STL condition notifications at guest thread exit, following the
//! pinned `xnotify.cpp` implementation. `_Cnd_register_at_thread_exit`
//! records the calling thread, the mutex and the condition in a
//! process-local list; `_Cnd_unregister_at_thread_exit` drops every
//! registration naming the mutex, across all threads;
//! `_Cnd_do_broadcast_at_thread_exit` drains the registrations of the
//! calling thread in insertion order: the result slot is set to one, the
//! condition is broadcast and the mutex released one level. The same drain
//! runs automatically when a guest thread exits, which is how the C runtime
//! delivers the notifications on Windows.

use super::msvc_condition::CND_CV;
use super::msvc_mutex::{self, MTX_SRW_LOCK, UNOWNED};
use super::threads::SrwMode;
use super::{ServicesState, synch};
use crate::cpu::ExitReason;
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

/// One condition-variable slot: the registering thread, the mutex released
/// one level at exit, the broadcast condition and the result slot, zero when
/// the caller passed a null pointer.
pub(crate) struct ExitNotification {
    pub(crate) thread_id: u32,
    pub(crate) mtx: u64,
    pub(crate) cnd: u64,
    pub(crate) res: u64,
}

/// A fixed guest offset added to a registration pointer must never wrap.
fn checked_field_address(base: u64, offset: u64) -> Option<u64> {
    base.checked_add(offset)
}

/// Drain the registrations of one thread in insertion order, exactly the
/// exported broadcast sequence. Best effort at thread exit: a faulting
/// result slot or mutex is the guest's own bug and cannot be reported
/// meaningfully once the thread is gone.
pub(crate) fn drain_thread_exit(
    state: &ServicesState,
    memory: &mut GuestMemory,
    thread_id: u32,
    teb: u64,
) {
    loop {
        let entry = {
            let mut registrations = state
                .exit_notifications
                .lock()
                .expect("exit notification list");
            let index = registrations
                .iter()
                .position(|entry| entry.thread_id == thread_id);
            index.map(|index| registrations.remove(index))
        };
        let Some(entry) = entry else { return };
        if entry.res != 0 {
            let _ = memory.write_u32(entry.res, 1);
        }
        // A corrupt registration must not turn a best-effort exit drain into
        // host arithmetic overflow. Both offsets are fixed guest offsets and
        // are checked before they are used.
        let Some(cv) = checked_field_address(entry.cnd, CND_CV) else {
            continue;
        };
        state.wake_condition(cv, true);
        let count = msvc_mutex::read_count(memory, entry.mtx)
            .map(|count| count.wrapping_sub(1))
            .unwrap_or(0);
        if msvc_mutex::write_count(memory, entry.mtx, count).is_err() {
            continue;
        }
        if count == 0 {
            let Some(srw) = checked_field_address(entry.mtx, MTX_SRW_LOCK) else {
                continue;
            };
            let _ = msvc_mutex::write_thread_id(memory, entry.mtx, UNOWNED);
            let _ = synch::release_srw(state, memory, srw, teb, SrwMode::Exclusive);
        }
    }
}

pub(super) fn register(_registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {
    // Every service in this module lives in the typed runtime-service
    // catalog: the thread-exit notification registration pair and the
    // broadcast drain.
}

// ---- typed implementations, one per catalog handler ----

/// `_Cnd_register_at_thread_exit`: record the condition, mutex and result
/// triple the exiting thread will broadcast through.
pub(super) fn cnd_register_at_thread_exit_typed(
    state: &ServicesState,
    teb: u64,
    cnd: u64,
    mtx: u64,
    res: u64,
) -> Result<u64, ExitReason> {
    let mut registrations = state
        .exit_notifications
        .lock()
        .expect("exit notification list");
    registrations.push(ExitNotification {
        thread_id: state.thread_id_of(teb),
        cnd,
        mtx,
        res,
    });
    Ok(0)
}

/// `_Cnd_unregister_at_thread_exit`: drop every registration for the mutex
/// the caller passes.
pub(super) fn cnd_unregister_at_thread_exit_typed(
    state: &ServicesState,
    mtx: u64,
) -> Result<u64, ExitReason> {
    let mut registrations = state
        .exit_notifications
        .lock()
        .expect("exit notification list");
    registrations.retain(|entry| entry.mtx != mtx);
    Ok(0)
}

/// `_Cnd_do_broadcast_at_thread_exit`: drain the calling thread's
/// registrations, releasing each mutex and broadcasting each condition.
pub(super) fn cnd_do_broadcast_at_thread_exit_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    let thread_id = state.thread_id_of(teb);
    drain_thread_exit(state, memory, thread_id, teb);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x5_0000;

    #[test]
    fn exit_notification_offsets_refuse_to_wrap() {
        assert_eq!(checked_field_address(u64::MAX, CND_CV), None);
        assert_eq!(checked_field_address(u64::MAX, MTX_SRW_LOCK), None);
        assert_eq!(
            checked_field_address(BASE, MTX_SRW_LOCK),
            Some(BASE + MTX_SRW_LOCK)
        );
    }
}
