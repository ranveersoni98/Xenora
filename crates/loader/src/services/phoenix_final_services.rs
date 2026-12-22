// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded desktop service implementations. All state stays in the guest model.
use super::{CURRENT_THREAD, GuestObject, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::sync::Arc;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}

pub(super) type DialogHandler = Arc<dyn Fn(&str, &str, u32) -> Option<u32> + Send + Sync>;
impl ServicesState {
    /// Host-provisioned guest-local state, not a view of the host's WNF.
    /// Only untyped data in the implicit scope is supported by the query API.
    pub fn publish_guest_wnf_state(&self, name: u64, stamp: u32, data: &[u8]) -> bool {
        if name == 0 || data.len() > 4096 {
            return false;
        }
        let mut states = self.phoenix_wnf.lock().expect("guest WNF");
        if !states.contains_key(&name) && states.len() >= 128 {
            return false;
        }
        // A change stamp identifies a publication. Reusing it for a different
        // payload would leave cooperative subscribers unaware of the change.
        if let Some((old_stamp, old_data)) = states.get(&name) {
            if *old_stamp == stamp {
                return old_data.as_slice() == data;
            }
        }
        states.insert(name, (stamp, data.to_vec()));
        true
    }
    /// Publish an authored, untyped guest-local state with an automatically
    /// advanced stamp. Publication and stamp selection share one lock.
    /// No host notification state, private COM class, or telemetry is exposed.
    pub fn publish_guest_wnf_next(&self, name: u64, data: &[u8]) -> Option<u32> {
        if name == 0 || data.len() > 4096 {
            return None;
        }
        let mut states = self.phoenix_wnf.lock().expect("guest WNF");
        let stamp = match states.get(&name) {
            Some((stamp, _)) => stamp.wrapping_add(1),
            None if states.len() < 128 => 1,
            None => return None,
        };
        states.insert(name, (stamp, data.to_vec()));
        Some(stamp)
    }

    /// The embedding host must explicitly supply an interactive dialog backend.
    /// No guest response is invented by a headless runtime.
    pub fn set_guest_dialog_handler(
        &self,
        handler: impl Fn(&str, &str, u32) -> Option<u32> + Send + Sync + 'static,
    ) {
        *self.phoenix_dialog.lock().expect("guest dialog") = Some(Arc::new(handler));
    }
}
fn wnf_query(
    s: &ServicesState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.rcx == 0 || a.r9 == 0 {
        return Ok(0xc000000d);
    }
    if a.rdx != 0 || a.r8 != 0 {
        return Ok(0xc00000bb);
    }
    let out = a.get(4, m).map_err(fault)?;
    let size = a.get(5, m).map_err(fault)?;
    if size == 0 {
        return Ok(0xc000000d);
    }
    let name = m.read_u64(a.rcx).map_err(fault)?;
    let cap = m.read_u32(size).map_err(fault)? as usize;
    let states = s.phoenix_wnf.lock().expect("guest WNF");
    let Some((stamp, data)) = states.get(&name) else {
        return Ok(0xc0000034);
    };
    m.check_write(size, 4).map_err(fault)?;
    m.check_write(a.r9, 4).map_err(fault)?;
    if cap >= data.len() && !data.is_empty() {
        if out == 0 {
            return Ok(0xc000000d);
        }
        m.check_write(out, data.len()).map_err(fault)?;
    }
    m.write_u32(size, data.len() as u32).map_err(fault)?;
    m.write_u32(a.r9, *stamp).map_err(fault)?;
    if cap < data.len() {
        return Ok(0xc0000023);
    }
    if !data.is_empty() {
        m.write_bytes(out, data).map_err(fault)?;
    }
    Ok(0)
}

// User APCs are queued per guest thread (the queue and alert state live in
// the thread table) and are delivered by alertable waits. Classic alerts
// (`NtAlertThread`) are not modeled; the alert-by-thread-id futex pair is
// separate and registered in `threads`.
const THREAD_SET_CONTEXT: u32 = 0x10;

/// Target thread id for an APC service, resolving the pseudo handle, a real
/// thread handle, or the main-thread object `OpenThread` can name. Returns a
/// Win32 error to report in the caller's last error.
fn apc_target(state: &ServicesState, teb: u64, handle: u64) -> Result<u32, u32> {
    if handle == CURRENT_THREAD {
        return Ok(state.thread_id_of(teb));
    }
    let objects = state.objects.lock().expect("guest object state");
    match objects.handles.get(&handle) {
        Some(GuestObject::Waitable {
            state: object,
            access,
        }) => {
            if access & THREAD_SET_CONTEXT == 0 {
                return Err(5);
            }
            match &*object.lock().expect("guest waitable state") {
                super::events::Waitable::Thread { id, .. } => Ok(*id),
                _ => Err(50),
            }
        }
        Some(GuestObject::Thread(access)) if access & THREAD_SET_CONTEXT != 0 => {
            Ok(state.thread_id)
        }
        Some(GuestObject::Thread(_)) => Err(5),
        _ => Err(6),
    }
}

fn queue_apc(
    state: &ServicesState,
    teb: u64,
    handle: u64,
    routine: u64,
    args: [u64; 4],
    memory: &GuestMemory,
) -> Result<u32, u32> {
    let id = apc_target(state, teb, handle)?;
    if routine == 0 || memory.fetch_instruction_byte(routine).is_err() {
        return Err(87);
    }
    if state.push_apc(id, super::threads::ApcEntry { routine, args }) {
        Ok(id)
    } else {
        Err(1816)
    }
}

fn register_apc(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let st = Arc::clone(state);
    registry.register_with_status(
        "kernel32.dll",
        "QueueUserAPC",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            match queue_apc(&st, teb, a.rdx, a.rcx, [a.r8, 0, 0, 0], m) {
                Ok(_) => Ok(1),
                Err(error) => st.fail(teb, error, 0),
            }
        },
    );
    registry.alias(
        "api-ms-win-core-processthreads-l1-1-0.dll",
        "kernel32.dll",
        "QueueUserAPC",
    );
    let st = Arc::clone(state);
    registry.register_with_status(
        "ntdll.dll",
        "NtQueueApcThread",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            const STATUS_SUCCESS: u32 = 0;
            const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
            const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;
            const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;
            const STATUS_INSUFFICIENT_RESOURCES: u32 = 0xc000_009a;
            match queue_apc(
                &st,
                teb,
                a.rcx,
                a.rdx,
                [a.r8, a.r9, a.get(4, m).map_err(fault)?, 0],
                m,
            ) {
                Ok(_) => Ok(u64::from(STATUS_SUCCESS)),
                Err(5) => Ok(u64::from(STATUS_ACCESS_DENIED)),
                Err(6) => Ok(u64::from(STATUS_INVALID_HANDLE)),
                Err(87) => Ok(u64::from(STATUS_INVALID_PARAMETER)),
                Err(1816) => Ok(u64::from(STATUS_INSUFFICIENT_RESOURCES)),
                Err(error) => Ok(u64::from(0xc000_0000 | error)),
            }
        },
    );
    let st = Arc::clone(state);
    registry.attach_phoenix_callback("kernel32.dll", "SleepEx", move |a, teb, _, _| {
        if a.rdx != 0
            && let Some(start) = super::threads::begin_apc(&st, teb)
        {
            return Ok(start);
        }
        super::sysinfo::sleep_typed(&st, teb, a.rcx as u32).map(CallbackStart::Return)
    });
}

fn read_wide(m: &GuestMemory, p: u64) -> Result<String, ExitReason> {
    if p == 0 {
        return Ok(String::new());
    }
    let mut units = Vec::new();
    for i in 0..8192u64 {
        let at = p
            .checked_add(i * 2)
            .ok_or(MemoryError::Overflow)
            .map_err(fault)?;
        let unit = m.read_u16(at).map_err(fault)?;
        if unit == 0 {
            return String::from_utf16(&units).map_err(|_| LIMIT);
        }
        units.push(unit);
    }
    Err(LIMIT)
}
fn choices(style: u32) -> Option<&'static [u32]> {
    // Only button sets and the ordinary icon/default-button flags. Unsupported
    // owner windows, modalities, help callbacks, and service notification are
    // explicitly rejected, not silently treated as OK.
    if style & !0x37f != 0 || !matches!(style & 0x70, 0 | 0x10 | 0x20 | 0x30 | 0x40) {
        return None;
    }
    let options: &[u32] = match style & 0xf {
        0 => &[1],
        1 => &[1, 2],
        2 => &[3, 4, 5],
        3 => &[6, 7, 2],
        4 => &[6, 7],
        5 => &[4, 2],
        6 => &[2, 10, 11],
        _ => return None,
    };
    if ((style >> 8) & 3) as usize >= options.len() {
        return None;
    }
    Some(options)
}
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    register_apc(registry, state);
    let s = Arc::clone(state);
    registry.register_with_status(
        "ntdll.dll",
        "NtQueryWnfStateData",
        ServiceStatus::Partial,
        move |a, _, m| wnf_query(&s, a, m),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        "user32.dll",
        "MessageBoxW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            if a.rcx != 0 {
                return s.fail(teb, 50, 0);
            }
            let Some(options) = choices(a.r9 as u32) else {
                return s.fail(teb, 50, 0);
            };
            let caption = if a.r8 == 0 {
                "Error".to_owned()
            } else {
                read_wide(m, a.r8)?
            };
            let text = read_wide(m, a.rdx)?;
            let handler = s.phoenix_dialog.lock().expect("guest dialog").clone();
            let Some(handler) = handler else {
                return s.fail(teb, 50, 0);
            };
            match handler(&caption, &text, a.r9 as u32) {
                Some(id) if options.contains(&id) => Ok(u64::from(id)),
                _ => s.fail(teb, 50, 0),
            }
        },
    );
    // Xenora's current standalone PE desktop model has no package identity.
    // This is a documented query result, not a package identity provider.
    registry.register_with_status(
        "kernel32.dll",
        "GetCurrentPackageId",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx == 0 || m.read_u32(a.rcx).is_err() {
                return Ok(87);
            }
            Ok(15700) // APPMODEL_ERROR_NO_PACKAGE
        },
    );
    registry.alias(
        "api-ms-win-appmodel-runtime-l1-1-0.dll",
        "kernel32.dll",
        "GetCurrentPackageId",
    );
    // PHOENIX 182: caller evidence establishes an RCX object pointer and
    // a signed EAX status check, but not the C++ object's complete layout.
    // Xenora's standalone process model has no installed package identity.
    // Return the Win32 no-package error converted to HRESULT as a bounded
    // compatibility policy. The private Windows helper's exact error code
    // is not independently confirmed. Do not fabricate configuration,
    // write an unknown object, allocate ownership-bearing members, or grant
    // a package identity. Real packaged success is outside this subset.
    registry.register_with_status(
        "gameconfighelper.dll",
        "GetCurrentPackageGameConfig",
        ServiceStatus::Partial,
        |_, _, _| Ok(0x8007_3d54),
    );
}

#[cfg(test)]
mod phoenix_lxiii_wnf_publication_tests {
    use super::super::MockClock;
    use super::*;

    #[test]
    fn same_stamp_is_idempotent_but_cannot_replace_payload() {
        let s = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(s.publish_guest_wnf_state(1, 7, b"one"));
        assert!(s.publish_guest_wnf_state(1, 7, b"one"));
        assert!(!s.publish_guest_wnf_state(1, 7, b"two"));
        assert_eq!(
            s.phoenix_wnf.lock().unwrap().get(&1).cloned(),
            Some((7, b"one".to_vec()))
        );
        assert!(s.publish_guest_wnf_state(1, 8, b"two"));
        assert_eq!(
            s.phoenix_wnf.lock().unwrap().get(&1).cloned(),
            Some((8, b"two".to_vec()))
        );
    }

    #[test]
    fn automatic_stamps_are_atomic_and_wrap() {
        let s = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(s.publish_guest_wnf_state(9, u32::MAX, b"old"));
        assert_eq!(s.publish_guest_wnf_next(9, b"new"), Some(0));
        let mut workers = Vec::new();
        for i in 0..8u8 {
            let s = Arc::clone(&s);
            workers.push(std::thread::spawn(move || {
                s.publish_guest_wnf_next(9, &[i]).unwrap()
            }));
        }
        let mut stamps: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
        stamps.sort_unstable();
        assert_eq!(stamps, (1u32..=8).collect::<Vec<_>>());
        assert_eq!(s.phoenix_wnf.lock().unwrap().get(&9).unwrap().0, 8);
    }

    #[test]
    fn budgets_and_session_isolation() {
        let a = ServicesState::new(Arc::new(MockClock::new(0)));
        let b = ServicesState::new(Arc::new(MockClock::new(0)));
        assert_eq!(a.publish_guest_wnf_next(0, b"x"), None);
        assert_eq!(a.publish_guest_wnf_next(1, &vec![0; 4097]), None);
        for n in 1..=128 {
            assert_eq!(a.publish_guest_wnf_next(n, b"x"), Some(1));
        }
        assert_eq!(a.publish_guest_wnf_next(129, b"x"), None);
        assert_eq!(a.publish_guest_wnf_next(1, b"y"), Some(2));
        assert_eq!(b.publish_guest_wnf_next(1, b"z"), Some(1));
    }
}
