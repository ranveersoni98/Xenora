// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local ETW provider registration and activity identifiers.
//! No ETW controller/session infrastructure exists. Writes normally discard
//! validated data; explicit host opt-in can capture bounded local diagnostics.
//! Local capture is not a Windows ETW session.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::MemoryError;
use crate::runtime::ServiceContext;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const ERROR_SUCCESS: u32 = 0;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_ARITHMETIC_OVERFLOW: u32 = 534;
const MAX_EVENT_STRING_UNITS: usize = 32_768;
const MAX_EVENT_DATA: u32 = 128;
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0x4554_0000);

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
type Outcome<T> = Result<T, ExitReason>;

#[derive(Default)]
pub(crate) struct Eventing {
    providers: BTreeMap<u64, [u8; 16]>,
    activities: BTreeMap<u64, [u8; 16]>,
    local_capture: BTreeMap<[u8; 16], std::collections::VecDeque<LocalEventRecord>>,
}

fn eventing(state: &ServicesState) -> std::sync::MutexGuard<'_, Eventing> {
    state.eventing.lock().expect("eventing state")
}

fn uuid() -> [u8; 16] {
    let mut out = [0u8; 16];
    if super::com::host_entropy(&mut out) {
        out[6] = (out[6] & 0x0f) | 0x40;
        out[8] = (out[8] & 0x3f) | 0x80;
        return out;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    out = [0u8; 16];
    out[..8].copy_from_slice(&(now as u64).to_le_bytes());
    out[8..].copy_from_slice(&counter.to_le_bytes());
    for (index, byte) in out.iter_mut().enumerate() {
        *byte ^= ((now >> ((index % 8) * 8)) as u8).wrapping_add((counter as u8).wrapping_mul(31));
    }
    out[6] = (out[6] & 0x0f) | 0x40;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

/// EventRegister validates and registers a provider GUID; callbacks are recorded
/// as absent because Xenora does not yet expose ETW controller sessions.
pub(crate) fn event_register(
    context: &mut ServiceContext<'_>,
    provider_id: u64,
    _callback: u64,
    _context_value: u64,
    output: u64,
) -> Outcome<u32> {
    if provider_id == 0 || output == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let mut guid = [0; 16];
    context
        .memory
        .read_bytes(provider_id, &mut guid)
        .map_err(fault)?;
    if guid == [0; 16] {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    context.memory.write_u64(output, token).map_err(fault)?;
    eventing(context.state).providers.insert(token, guid);
    Ok(ERROR_SUCCESS)
}

/// EventUnregister removes a registered provider exactly once.
pub(crate) fn event_unregister(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u32> {
    if eventing(context.state).providers.remove(&handle).is_some() {
        Ok(ERROR_SUCCESS)
    } else {
        Ok(ERROR_INVALID_HANDLE)
    }
}

fn validate_event_data(context: &mut ServiceContext<'_>, count: u32, data: u64) -> Outcome<u32> {
    if count > MAX_EVENT_DATA || (count != 0 && data == 0) {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    for index in 0..count {
        let base = data
            .checked_add(16 * u64::from(index))
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        let pointer = context.memory.read_u64(base).map_err(fault)?;
        let size_at = base
            .checked_add(8)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        let size = context.memory.read_u32(size_at).map_err(fault)?;
        if size != 0 {
            context
                .memory
                .validate_access(pointer, size as usize, "read")
                .map_err(fault)?;
        }
    }
    Ok(ERROR_SUCCESS)
}

/// EventEnabled reports whether a session has enabled one event descriptor.
/// Xenora has no ETW sessions, so every well-formed query is honestly disabled.
pub(crate) fn event_enabled(
    context: &mut ServiceContext<'_>,
    handle: u64,
    descriptor: u64,
) -> Outcome<u32> {
    if descriptor == 0 || !eventing(context.state).providers.contains_key(&handle) {
        return Ok(0);
    }
    let mut bytes = [0; 16];
    if context.memory.read_bytes(descriptor, &mut bytes).is_err() {
        return Ok(0);
    }
    Ok(0)
}

/// EventProviderEnabled reports whether any session enables level/keyword.
/// With no ETW session model the correct controlled result is false.
pub(crate) fn event_provider_enabled(
    context: &mut ServiceContext<'_>,
    handle: u64,
    _level: u32,
    _keyword: u64,
) -> Outcome<u32> {
    if !eventing(context.state).providers.contains_key(&handle) {
        return Ok(0);
    }
    Ok(0)
}

/// EventWriteString validates one NUL-terminated UTF-16 event string.
/// The event is then discarded because Xenora has no ETW session model.
pub(crate) fn event_write_string(
    context: &mut ServiceContext<'_>,
    handle: u64,
    _level: u32,
    _keyword: u64,
    string: u64,
) -> Outcome<u32> {
    if !eventing(context.state).providers.contains_key(&handle) {
        return Ok(ERROR_INVALID_HANDLE);
    }
    if string == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    for index in 0..MAX_EVENT_STRING_UNITS {
        let unit = context
            .memory
            .read_u16(string + 2 * index as u64)
            .map_err(fault)?;
        if unit == 0 {
            return Ok(ERROR_SUCCESS);
        }
    }
    Ok(ERROR_ARITHMETIC_OVERFLOW)
}

/// EventWrite validates the event descriptor and every user payload descriptor.
/// Optional local diagnostic capture is not ETW session delivery.
pub(crate) fn event_write(
    context: &mut ServiceContext<'_>,
    handle: u64,
    descriptor: u64,
    count: u32,
    data: u64,
) -> Outcome<u32> {
    if !eventing(context.state).providers.contains_key(&handle) {
        return Ok(ERROR_INVALID_HANDLE);
    }
    if descriptor == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let mut fixed = [0u8; 16];
    context
        .memory
        .read_bytes(descriptor, &mut fixed)
        .map_err(fault)?;
    let status = validate_event_data(context, count, data)?;
    if status != ERROR_SUCCESS {
        return Ok(status);
    }
    capture_local_event(context, handle, fixed, None, None, count, data)
}

/// EventWriteTransfer validates the event descriptor and every user payload descriptor.
/// Optional local diagnostic capture is not ETW session delivery.
pub(crate) fn event_write_transfer(
    context: &mut ServiceContext<'_>,
    handle: u64,
    descriptor: u64,
    activity: u64,
    related: u64,
    count: u32,
    data: u64,
) -> Outcome<u32> {
    if !eventing(context.state).providers.contains_key(&handle) {
        return Ok(ERROR_INVALID_HANDLE);
    }
    if descriptor == 0 || count > MAX_EVENT_DATA || (count != 0 && data == 0) {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let mut fixed = [0u8; 16];
    context
        .memory
        .read_bytes(descriptor, &mut fixed)
        .map_err(fault)?;
    let mut activity_id = None;
    let mut related_id = None;
    for (ptr, out) in [(activity, &mut activity_id), (related, &mut related_id)] {
        if ptr != 0 {
            let mut value = [0; 16];
            context.memory.read_bytes(ptr, &mut value).map_err(fault)?;
            *out = Some(value);
        }
    }
    let status = validate_event_data(context, count, data)?;
    if status != ERROR_SUCCESS {
        return Ok(status);
    }
    capture_local_event(context, handle, fixed, activity_id, related_id, count, data)
}

/// EventActivityIdControl implements documented get/set/create control codes.
pub(crate) fn event_activity_id_control(
    context: &mut ServiceContext<'_>,
    control: u32,
    activity: u64,
) -> Outcome<u32> {
    if activity == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    match control {
        1 => {
            let current = eventing(context.state)
                .activities
                .get(&context.teb)
                .copied()
                .unwrap_or([0; 16]);
            context
                .memory
                .write_bytes(activity, &current)
                .map_err(fault)?;
        }
        2 => {
            let mut id = [0; 16];
            context
                .memory
                .read_bytes(activity, &mut id)
                .map_err(fault)?;
            eventing(context.state).activities.insert(context.teb, id);
        }
        3 => {
            let id = uuid();
            context.memory.write_bytes(activity, &id).map_err(fault)?;
        }
        4 => {
            context.memory.check_write(activity, 16).map_err(fault)?;
            let mut input = [0; 16];
            context
                .memory
                .read_bytes(activity, &mut input)
                .map_err(fault)?;
            let current = eventing(context.state)
                .activities
                .get(&context.teb)
                .copied()
                .unwrap_or([0; 16]);
            eventing(context.state)
                .activities
                .insert(context.teb, input);
            context
                .memory
                .write_bytes(activity, &current)
                .map_err(fault)?;
        }
        5 => {
            context.memory.check_write(activity, 16).map_err(fault)?;
            let id = uuid();
            let current = eventing(context.state)
                .activities
                .get(&context.teb)
                .copied()
                .unwrap_or([0; 16]);
            eventing(context.state).activities.insert(context.teb, id);
            context
                .memory
                .write_bytes(activity, &current)
                .map_err(fault)?;
        }
        _ => return Ok(ERROR_INVALID_PARAMETER),
    }
    Ok(ERROR_SUCCESS)
}

/// EventSetInformation validates ownership, then reports unsupported information classes honestly.
pub(crate) fn event_set_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    information_class: u32,
    _information: u64,
    _length: u32,
) -> Outcome<u32> {
    if !eventing(context.state).providers.contains_key(&handle) {
        return Ok(ERROR_INVALID_HANDLE);
    }
    if information_class > 2 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    Ok(ERROR_NOT_SUPPORTED)
}

/// UuidCreate writes a locally unique RFC-compatible UUID and returns RPC_S_OK.
pub(crate) fn uuid_create(context: &mut ServiceContext<'_>, output: u64) -> Outcome<u32> {
    if output == 0 {
        return Err(fault(MemoryError::UnmappedAddress(output)));
    }
    context.memory.write_bytes(output, &uuid()).map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

// PHOENIX 199: classic registration lifetime and validated write-ex path.
pub(super) fn register_batch199(
    r: &mut crate::imports::ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
) {
    use crate::imports::ServiceStatus;
    use std::sync::{Arc, Mutex};
    const C: &str = "api-ms-win-eventing-classicprovider-l1-1-0.dll";
    let regs = Arc::new(Mutex::new(BTreeMap::<u64, Vec<u64>>::new()));
    macro_rules! bind {
        ($m:expr,$n:expr,$f:expr) => {
            if r.binding($m, $n).is_none() {
                r.register_with_status($m, $n, ServiceStatus::Partial, $f);
            }
        };
    }
    let t = Arc::clone(&regs);
    bind!(C, "RegisterTraceGuidsW", move |a, _, m| {
        let entries = a.get(4, m).map_err(fault)?;
        let mof = a.get(5, m).map_err(fault)?;
        let resource = a.get(6, m).map_err(fault)?;
        let out = a.get(7, m).map_err(fault)?;
        let n = a.r9 as u32 as usize;
        if n > 64
            || a.r8 == 0
            || out == 0
            || mof != 0
            || resource != 0
            || !m.can_read(a.r8, 16)
            || !m.can_write(out, 8)
            || (n != 0
                && (entries == 0 || !m.can_read(entries, n * 16) || !m.can_write(entries, n * 16)))
        {
            return Ok(87);
        }
        if a.rcx != 0 && m.fetch_instruction_byte(a.rcx).is_err() {
            return Ok(87);
        }
        // Controller enable callbacks are outside this passive-registration subset.
        let mut guid = [0; 16];
        m.read_bytes(a.r8, &mut guid).map_err(fault)?;
        if guid == [0; 16] {
            return Ok(87);
        }
        for i in 0..n {
            let p = m.read_u64(entries + 16 * i as u64).map_err(fault)?;
            if p == 0 || !m.can_read(p, 16) {
                return Ok(87);
            }
        }
        let mut t = t.lock().expect("classic ETW");
        if t.len() >= 128 {
            return Ok(8);
        }
        let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let mut handles = Vec::new();
        for i in 0..n {
            let h = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
            m.write_u64(entries + 16 * i as u64 + 8, h).map_err(fault)?;
            handles.push(h);
        }
        m.write_u64(out, id).map_err(fault)?;
        t.insert(id, handles);
        Ok(0)
    });
    let t = Arc::clone(&regs);
    bind!(C, "UnregisterTraceGuids", move |a, _, _| Ok(
        if t.lock().expect("classic ETW").remove(&a.rcx).is_some() {
            0
        } else {
            6
        }
    ));
    let st = Arc::clone(state);
    bind!(C, "GetTraceLoggerHandle", move |a, c, m| {
        if a.rcx == 0 || !m.can_read(a.rcx, 48) || m.read_u32(a.rcx).map_err(fault)? < 48 {
            return st.fail(c.gs_base, 87, u64::MAX);
        }
        let h = m.read_u64(a.rcx + 8).map_err(fault)?;
        if st.classic_trace_settings199(h).is_none() {
            return st.fail(c.gs_base, 6, u64::MAX);
        }
        Ok(h)
    });
    let st = Arc::clone(state);
    bind!(
        C,
        "GetTraceEnableFlags",
        move |a, c, _| match st.classic_trace_settings199(a.rcx) {
            Some((flags, _)) => {
                st.set_last_error(c.gs_base, 0);
                Ok(flags as u64)
            }
            None => st.fail(c.gs_base, 6, 0),
        }
    );
    let st = Arc::clone(state);
    bind!(
        C,
        "GetTraceEnableLevel",
        move |a, c, _| match st.classic_trace_settings199(a.rcx) {
            Some((_, level)) => {
                st.set_last_error(c.gs_base, 0);
                Ok(level as u64)
            }
            None => st.fail(c.gs_base, 6, 0),
        }
    );
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "EventWriteEx",
        move |a, _, m| {
            if !eventing(&st).providers.contains_key(&a.rcx) {
                return Ok(6);
            }
            let flags = a.r9 as u32;
            let activity = a.get(4, m).map_err(fault)?;
            let related = a.get(5, m).map_err(fault)?;
            let n = a.get(6, m).map_err(fault)? as u32;
            let data = a.get(7, m).map_err(fault)?;
            if flags != 0 {
                return Ok(50);
            }
            if a.rdx == 0
                || !m.can_read(a.rdx, 16)
                || n > 128
                || (n != 0 && (data == 0 || !m.can_read(data, n as usize * 16)))
            {
                return Ok(87);
            }
            for p in [activity, related] {
                if p != 0 && !m.can_read(p, 16) {
                    return Ok(87);
                }
            }
            let mut total = 0usize;
            for i in 0..n as u64 {
                let p = data + 16 * i;
                let ptr = m.read_u64(p).map_err(fault)?;
                let len = m.read_u32(p + 8).map_err(fault)? as usize;
                total = total.saturating_add(len);
                if total > 65536 {
                    return Ok(234);
                }
                if len != 0 && !m.can_read(ptr, len) {
                    return Ok(87);
                }
            }
            // Matches existing manifest ETW: no controller/listener delivery.
            Ok(0)
        }
    );
}

// PHOENIX XI: local capture. This is opt-in diagnostic instrumentation,
// not an ETW controller session or a Gaming Services wire interface.
const LOCAL_CAPTURE_MAX_BYTES: usize = 65_536;
const LOCAL_CAPTURE_MAX_RECORDS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub struct LocalEventRecord {
    pub provider: [u8; 16],
    pub descriptor: [u8; 16],
    pub activity: Option<[u8; 16]>,
    pub related: Option<[u8; 16]>,
    pub payloads: Vec<Vec<u8>>,
}

impl ServicesState {
    /// Explicit per-session diagnostics for an authored provider GUID only.
    /// No events are uploaded or forwarded to the host OS.
    pub fn enable_local_event_capture(&self, provider: [u8; 16]) -> bool {
        if provider == [0; 16] {
            return false;
        }
        let mut state = eventing(self);
        if state.local_capture.contains_key(&provider) || state.local_capture.len() >= 8 {
            return false;
        }
        state.local_capture.insert(provider, Default::default());
        true
    }

    pub fn drain_local_event_capture(&self, provider: [u8; 16]) -> Vec<LocalEventRecord> {
        eventing(self)
            .local_capture
            .get_mut(&provider)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn disable_local_event_capture(&self, provider: [u8; 16]) -> bool {
        eventing(self).local_capture.remove(&provider).is_some()
    }
}

fn capture_local_event(
    context: &mut ServiceContext<'_>,
    handle: u64,
    descriptor: [u8; 16],
    activity: Option<[u8; 16]>,
    related: Option<[u8; 16]>,
    count: u32,
    data: u64,
) -> Outcome<u32> {
    let provider = {
        let state = eventing(context.state);
        let Some(&guid) = state.providers.get(&handle) else {
            return Ok(ERROR_INVALID_HANDLE);
        };
        if !state.local_capture.contains_key(&guid) {
            return Ok(ERROR_SUCCESS);
        }
        guid
    };
    let mut payloads = Vec::with_capacity(count as usize);
    let mut total = 0usize;
    for index in 0..count {
        let at = data
            .checked_add(16 * u64::from(index))
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        let ptr = context.memory.read_u64(at).map_err(fault)?;
        let size_at = at
            .checked_add(8)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        let len = context.memory.read_u32(size_at).map_err(fault)? as usize;
        total = total
            .checked_add(len)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        if total > LOCAL_CAPTURE_MAX_BYTES {
            return Ok(234);
        }
        let mut bytes = vec![0; len];
        if len != 0 {
            context.memory.read_bytes(ptr, &mut bytes).map_err(fault)?;
        }
        payloads.push(bytes);
    }
    let mut state = eventing(context.state);
    if state.providers.get(&handle) != Some(&provider) {
        return Ok(ERROR_INVALID_HANDLE);
    }
    if let Some(queue) = state.local_capture.get_mut(&provider) {
        if queue.len() >= LOCAL_CAPTURE_MAX_RECORDS {
            queue.pop_front();
        }
        queue.push_back(LocalEventRecord {
            provider,
            descriptor,
            activity,
            related,
            payloads,
        });
    }
    Ok(ERROR_SUCCESS)
}

#[cfg(test)]
mod phoenix_xi_tests {
    use super::*;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;
    use std::sync::Arc;

    #[test]
    fn phoenix_xi_capture_is_opt_in_and_copies_payload() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let guid = [0x47; 16];
        memory.write_bytes(0x10000, &guid).unwrap();
        memory.write_bytes(0x10100, &[0x12; 16]).unwrap();
        memory.write_u64(0x10200, 0x10300).unwrap();
        memory.write_u32(0x10208, 3).unwrap();
        memory.write_bytes(0x10300, b"abc").unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(event_register(&mut ctx, 0x10000, 0, 0, 0x10020).unwrap(), 0);
        let handle = ctx.memory.read_u64(0x10020).unwrap();
        assert_eq!(
            event_write(&mut ctx, handle, 0x10100, 1, 0x10200).unwrap(),
            0
        );
        assert!(state.drain_local_event_capture(guid).is_empty());
        assert!(state.enable_local_event_capture(guid));
        assert!(!state.enable_local_event_capture(guid));
        assert_eq!(
            event_write(&mut ctx, handle, 0x10100, 1, 0x10200).unwrap(),
            0
        );
        ctx.memory.write_bytes(0x10300, b"xyz").unwrap();
        let records = state.drain_local_event_capture(guid);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].payloads, vec![b"abc".to_vec()]);
        assert_eq!(records[0].descriptor, [0x12; 16]);
        assert!(state.disable_local_event_capture(guid));
        assert_eq!(event_unregister(&mut ctx, handle).unwrap(), 0);
        assert_eq!(
            event_write(&mut ctx, handle, 0x10100, 1, 0x10200).unwrap(),
            6
        );
    }

    #[test]
    fn phoenix_xi_failed_registration_does_not_leak_provider() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &[0x47; 16]).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert!(event_register(&mut ctx, 0x10000, 0, 0, 0x20000).is_err());
        assert!(eventing(&state).providers.is_empty());
    }
}

#[cfg(test)]
mod phoenix_xvii_batch02_event_tests {
    use super::*;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;
    use std::sync::Arc;

    #[test]
    fn phoenix_xvii_batch02_event_payload_rejects_unmapped_interior() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x20000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x22000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(0x10000, 0x20fff).unwrap();
        memory.write_u32(0x10008, 4098).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert!(validate_event_data(&mut ctx, 1, 0x10000).is_err());
        ctx.memory
            .map_region(0x21000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(validate_event_data(&mut ctx, 1, 0x10000), Ok(ERROR_SUCCESS));
    }

    #[test]
    fn phoenix_xvii_batch02_event_activity_failure_preserves_thread_state() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x10000, 16, MemoryPermissions::READ_EXECUTE, &[0x77; 16])
            .unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        eventing(&state).activities.insert(1, [0x11; 16]);
        assert!(event_activity_id_control(&mut ctx, 4, 0x10000).is_err());
        assert_eq!(eventing(&state).activities.get(&1), Some(&[0x11; 16]));
        assert!(event_activity_id_control(&mut ctx, 5, 0x10000).is_err());
        assert_eq!(eventing(&state).activities.get(&1), Some(&[0x11; 16]));
    }
}
