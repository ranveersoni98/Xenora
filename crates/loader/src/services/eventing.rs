// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local ETW provider registration and activity identifiers.
//! No listener/session infrastructure exists yet: after full ABI validation,
//! writes are accepted into the process-local provider model and discarded.
//! Unsupported session delivery is explicit rather than represented as trace collection.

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
    eventing(context.state).providers.insert(token, guid);
    context.memory.write_u64(output, token).map_err(fault)?;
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
        let base = data + 16 * u64::from(index);
        let pointer = context.memory.read_u64(base).map_err(fault)?;
        let size = context.memory.read_u32(base + 8).map_err(fault)?;
        if size != 0 {
            let mut byte = [0u8; 1];
            context
                .memory
                .read_bytes(pointer, &mut byte)
                .map_err(fault)?;
            if size > 1 {
                context
                    .memory
                    .read_bytes(pointer + u64::from(size) - 1, &mut byte)
                    .map_err(fault)?;
            }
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
/// Events are not delivered because no ETW session model exists.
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
    validate_event_data(context, count, data)
}

/// EventWriteTransfer validates the event descriptor and every user payload descriptor.
/// Events are not delivered because no ETW session model exists.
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
    if activity != 0 {
        let mut ignore = [0; 16];
        context
            .memory
            .read_bytes(activity, &mut ignore)
            .map_err(fault)?;
    }
    if related != 0 {
        let mut ignore = [0; 16];
        context
            .memory
            .read_bytes(related, &mut ignore)
            .map_err(fault)?;
    }
    validate_event_data(context, count, data)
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
pub(super) fn register_batch199(r:&mut crate::imports::ImportRegistry,state:&std::sync::Arc<ServicesState>){
    use crate::imports::ServiceStatus;
    use std::sync::{Arc,Mutex};
    const C:&str="api-ms-win-eventing-classicprovider-l1-1-0.dll";
    let regs=Arc::new(Mutex::new(BTreeMap::<u64,Vec<u64>>::new()));
    macro_rules! bind{($m:expr,$n:expr,$f:expr)=>{if r.binding($m,$n).is_none(){r.register_with_status($m,$n,ServiceStatus::Partial,$f);}};}
    let t=Arc::clone(&regs);bind!(C,"RegisterTraceGuidsW",move |a,_,m|{
        let entries=a.get(4,m).map_err(fault)?;let mof=a.get(5,m).map_err(fault)?;let resource=a.get(6,m).map_err(fault)?;let out=a.get(7,m).map_err(fault)?;
        let n=a.r9 as u32 as usize;if n>64||a.r8==0||out==0||mof!=0||resource!=0||!m.can_read(a.r8,16)||!m.can_write(out,8)||(n!=0&&(entries==0||!m.can_read(entries,n*16)||!m.can_write(entries,n*16))){return Ok(87);}
        if a.rcx!=0&&m.fetch_instruction_byte(a.rcx).is_err(){return Ok(87);}
        // Controller enable callbacks are outside this passive-registration subset.
        let mut guid=[0;16];m.read_bytes(a.r8,&mut guid).map_err(fault)?;if guid==[0;16]{return Ok(87);}
        for i in 0..n{let p=m.read_u64(entries+16*i as u64).map_err(fault)?;if p==0||!m.can_read(p,16){return Ok(87);}}
        let mut t=t.lock().expect("classic ETW");if t.len()>=128{return Ok(8);}
        let id=NEXT_TOKEN.fetch_add(1,Ordering::Relaxed);let mut handles=Vec::new();
        for i in 0..n{let h=NEXT_TOKEN.fetch_add(1,Ordering::Relaxed);m.write_u64(entries+16*i as u64+8,h).map_err(fault)?;handles.push(h);}
        m.write_u64(out,id).map_err(fault)?;t.insert(id,handles);Ok(0)
    });
    let t=Arc::clone(&regs);bind!(C,"UnregisterTraceGuids",move |a,_,_|Ok(if t.lock().expect("classic ETW").remove(&a.rcx).is_some(){0}else{6}));
    let st=Arc::clone(state);bind!(C,"GetTraceLoggerHandle",move |a,c,m|{
        if a.rcx==0||!m.can_read(a.rcx,48)||m.read_u32(a.rcx).map_err(fault)?<48{return st.fail(c.gs_base,87,u64::MAX);}
        let h=m.read_u64(a.rcx+8).map_err(fault)?;if st.classic_trace_settings199(h).is_none(){return st.fail(c.gs_base,6,u64::MAX);}Ok(h)
    });
    let st=Arc::clone(state);bind!(C,"GetTraceEnableFlags",move |a,c,_|match st.classic_trace_settings199(a.rcx){Some((flags,_))=>{st.set_last_error(c.gs_base,0);Ok(flags as u64)},None=>st.fail(c.gs_base,6,0)});
    let st=Arc::clone(state);bind!(C,"GetTraceEnableLevel",move |a,c,_|match st.classic_trace_settings199(a.rcx){Some((_,level))=>{st.set_last_error(c.gs_base,0);Ok(level as u64)},None=>st.fail(c.gs_base,6,0)});
    let st=Arc::clone(state);bind!("api-ms-win-eventing-provider-l1-1-0.dll","EventWriteEx",move |a,_,m|{
        if !eventing(&st).providers.contains_key(&a.rcx){return Ok(6);}
        let flags=a.r9 as u32;let activity=a.get(4,m).map_err(fault)?;let related=a.get(5,m).map_err(fault)?;let n=a.get(6,m).map_err(fault)? as u32;let data=a.get(7,m).map_err(fault)?;
        if flags!=0{return Ok(50);}if a.rdx==0||!m.can_read(a.rdx,16)||n>128||(n!=0&&(data==0||!m.can_read(data,n as usize*16))){return Ok(87);}
        for p in [activity,related]{if p!=0&&!m.can_read(p,16){return Ok(87);}}
        let mut total=0usize;for i in 0..n as u64{let p=data+16*i;let ptr=m.read_u64(p).map_err(fault)?;let len=m.read_u32(p+8).map_err(fault)? as usize;total=total.saturating_add(len);if total>65536{return Ok(234);}if len!=0&&!m.can_read(ptr,len){return Ok(87);}}
        // Matches existing manifest ETW: no controller/listener delivery.
        Ok(0)
    });
}
