// SPDX-License-Identifier: GPL-3.0-or-later
//! COM security helpers for guest-owned IUnknown implementations.
//! This dispatches real guest methods; it does not implement DCOM, authenticate
//! remote clients, confer host rights, or treat a call context as a token.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
use std::sync::Arc;

const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const E_INVALIDARG: u64 = 0x80070057;
const E_NOINTERFACE: u64 = 0x80004002;
const E_UNEXPECTED: u64 = 0x8000ffff;
const E_OUTOFMEMORY: u64 = 0x8007000e;
const CO_E_NOTINITIALIZED: u64 = 0x800401f0;
const IID_CLIENT: [u8; 16] = [0x3d, 1, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_SERVER: [u8; 16] = [0x3e, 1, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];

fn method(m: &GuestMemory, object: u64, index: u64) -> Option<u64> {
    if object == 0 {
        return None;
    }
    let table = m.read_u64(object).ok()?;
    if table == 0 {
        return None;
    }
    let entry = m.read_u64(table.checked_add(index.checked_mul(8)?)?).ok()?;
    if entry == 0 {
        return None;
    }
    // Guest executable bytes only. Synthetic service objects have a separate
    // typed path; arbitrary host pointers and fabricated trampolines are refused.
    m.fetch_instruction_byte(entry).ok()?;
    Some(entry)
}
pub(super) fn guest_unknown(m: &GuestMemory, object: u64) -> bool {
    (0..3).all(|i| method(m, object, i).is_some())
}
fn hr(value: u64) -> u64 {
    value as u32 as u64
}
fn fault(e: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}

#[derive(Clone, Copy)]
enum Operation {
    GetContext {
        out: u64,
    },
    Server {
        slot: u64,
    },
    Client {
        proxy: u64,
        authn: u64,
        authz: u64,
        stack: [u64; 5],
    },
}
enum Stage {
    Query,
    Method { object: u64 },
    Release { result: u64 },
}
struct Task {
    scratch: u64,
    op: Operation,
    stage: Stage,
}
impl Task {
    fn release(
        &mut self,
        m: &GuestMemory,
        object: u64,
        result: u64,
    ) -> Result<CallbackStep, ExitReason> {
        let Some(entry) = method(m, object, 2) else {
            return Ok(CallbackStep::Return(E_UNEXPECTED));
        };
        self.stage = Stage::Release { result };
        Ok(CallbackStep::Call {
            entry,
            args: [object, 0, 0, 0],
        })
    }
}
impl CallbackTask for Task {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        m: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.stage {
            Stage::Query => {
                let result = hr(result);
                let out = match self.op {
                    Operation::GetContext { out } => out,
                    _ => self.scratch + 16,
                };
                if result != 0 {
                    m.write_u64(out, 0).map_err(fault)?;
                    return Ok(CallbackStep::Return(if result & 0x80000000 != 0 {
                        result
                    } else {
                        E_UNEXPECTED
                    }));
                }
                let object = m.read_u64(out).map_err(fault)?;
                if !guest_unknown(m, object) {
                    m.write_u64(out, 0).map_err(fault)?;
                    return Ok(CallbackStep::Return(E_UNEXPECTED));
                }
                if matches!(self.op, Operation::GetContext { .. }) {
                    // The caller owns the successful QueryInterface reference.
                    return Ok(CallbackStep::Return(0));
                }
                let (entry, args) = match self.op {
                    Operation::Server { slot } => (method(m, object, slot), [object, 0, 0, 0]),
                    Operation::Client {
                        proxy,
                        authn,
                        authz,
                        stack,
                    } => {
                        let entry = method(m, object, 4);
                        if entry.is_some() {
                            // The extended task frame reserves five Win64 stack
                            // argument slots directly before the private scratch.
                            let start = self
                                .scratch
                                .checked_sub(40)
                                .ok_or(ExitReason::ServiceAbiViolation)?;
                            m.check_write(start, 40).map_err(fault)?;
                            for (i, v) in stack.into_iter().enumerate() {
                                m.write_u64(start + 8 * i as u64, v).map_err(fault)?;
                            }
                        }
                        (entry, [object, proxy, authn, authz])
                    }
                    Operation::GetContext { .. } => unreachable!(),
                };
                let Some(entry) = entry else {
                    return self.release(m, object, E_NOINTERFACE);
                };
                self.stage = Stage::Method { object };
                Ok(CallbackStep::Call { entry, args })
            }
            Stage::Method { object } => self.release(m, object, hr(result)),
            Stage::Release { result } => Ok(CallbackStep::Return(result)),
        }
    }
}
fn begin(
    m: &mut GuestMemory,
    scratch: u64,
    object: u64,
    iid: u64,
    out: u64,
    op: Operation,
) -> Result<CallbackStart, ExitReason> {
    if !guest_unknown(m, object) {
        return Ok(CallbackStart::Return(E_NOINTERFACE));
    }
    let Some(entry) = method(m, object, 0) else {
        return Ok(CallbackStart::Return(E_NOINTERFACE));
    };
    m.write_u64(out, 0).map_err(fault)?;
    Ok(CallbackStart::Call {
        task: Box::new(Task {
            scratch,
            op,
            stage: Stage::Query,
        }),
        entry,
        args: [object, iid, out, 0],
    })
}
fn security(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
    scratch: u64,
    slot: Option<u64>,
) -> Result<CallbackStart, ExitReason> {
    let current = s.com().call_context206(teb);
    if current.is_none() {
        return Ok(CallbackStart::Return(CO_E_NOTINITIALIZED));
    }
    let (object, iid, op) = if let Some(slot) = slot {
        (current.unwrap_or(0), IID_SERVER, Operation::Server { slot })
    } else {
        if a.rcx == 0 {
            return Ok(CallbackStart::Return(E_INVALIDARG));
        }
        let mut extra = [0u64; 4];
        for (i, x) in extra.iter_mut().enumerate() {
            match a.get(i + 4, m) {
                Ok(v) => *x = v,
                Err(_) => return Ok(CallbackStart::Return(E_INVALIDARG)),
            }
        }
        // Forward opaque guest arguments to the real interface; neither parse
        // credentials nor claim that an authentication provider exists.
        let stack = [
            a.r9,
            extra[0] as u32 as u64,
            extra[1] as u32 as u64,
            extra[2],
            extra[3] as u32 as u64,
        ];
        (
            a.rcx,
            IID_CLIENT,
            Operation::Client {
                proxy: a.rcx,
                authn: a.rdx as u32 as u64,
                authz: a.r8 as u32 as u64,
                stack,
            },
        )
    };
    if object == 0 || super::com_ext::object_data(s, object).is_some() || !guest_unknown(m, object)
    {
        return Ok(CallbackStart::Return(E_NOINTERFACE));
    }
    m.write_bytes(scratch, &iid).map_err(fault)?;
    begin(m, scratch, object, scratch, scratch + 16, op)
}
/// `CoSwitchCallContext`: replace the borrowed context for this apartment
/// membership. COM does not add a reference to the new object; the custom
/// marshaler remains responsible for its lifetime. Xenora validates either a
/// typed host object or executable guest `IUnknown` methods as a safety
/// policy instead of trusting an arbitrary pointer.
pub(crate) fn co_switch_call_context(
    context: &mut ServiceContext<'_>,
    new_context: u64,
    old_context: u64,
) -> Result<i32, ExitReason> {
    if old_context == 0 || !context.memory.can_write(old_context, 8) {
        return Ok(E_INVALIDARG as i32);
    }
    let teb = context.teb;
    if context.state.com().call_context206(teb).is_none() {
        return Ok(CO_E_NOTINITIALIZED as i32);
    }
    if new_context != 0
        && super::com_ext::object_data(context.state, new_context).is_none()
        && !guest_unknown(context.memory, new_context)
    {
        return Ok(E_NOINTERFACE as i32);
    }
    let mut com = context.state.com();
    let Some(old) = com.call_context206(teb) else {
        return Ok(CO_E_NOTINITIALIZED as i32);
    };
    context.memory.write_u64(old_context, old).map_err(fault)?;
    com.switch_context206(teb, new_context)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    Ok(0)
}

/// `CoGetCallContext`: query the current borrowed context. Host-backed objects
/// use Xenora's typed interface path; guest-owned objects enter the real guest
/// `QueryInterface` implementation through the callback task machinery.
pub(crate) fn co_get_call_context(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
    iid_address: u64,
    output: u64,
) -> Result<CallbackStart, ExitReason> {
    if iid_address == 0
        || output == 0
        || !memory.can_read(iid_address, 16)
        || !memory.can_write(output, 8)
    {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let mut iid = [0u8; 16];
    memory.read_bytes(iid_address, &mut iid).map_err(fault)?;
    memory.write_u64(output, 0).map_err(fault)?;
    let current = state.com().call_context206(teb).unwrap_or(0);
    if current == 0 {
        return Ok(CallbackStart::Return(E_NOINTERFACE));
    }
    if super::com_ext::object_data(state, current).is_some() {
        let result = match super::com_ext::interface_pointer(state, memory, current, &iid)? {
            None => E_NOINTERFACE,
            Some(0) => E_OUTOFMEMORY,
            Some(pointer) => {
                if super::com_ext::addref_object(state, pointer)? {
                    memory.write_u64(output, pointer).map_err(fault)?;
                    0
                } else {
                    E_NOINTERFACE
                }
            }
        };
        return Ok(CallbackStart::Return(result));
    }
    // Preserve the IID even if the caller supplied overlapping input/output.
    memory.write_bytes(scratch, &iid).map_err(fault)?;
    begin(
        memory,
        scratch,
        current,
        scratch,
        output,
        Operation::GetContext { out: output },
    )
}

pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    for (name, slot) in [
        ("CoImpersonateClient", Some(4)),
        ("CoRevertToSelf", Some(5)),
        ("CoSetProxyBlanket", None),
    ] {
        let st = s.clone();
        r.register_callback_task(COM, name, ServiceStatus::Partial, move |a, t, m, x| {
            security(&st, a, t, m, x, slot)
        });
        for module in ["ole32.dll", "combase.dll"] {
            if r.binding(module, name).is_none() {
                r.try_alias(module, COM, name).expect("COM security alias");
            }
        }
    }
}
