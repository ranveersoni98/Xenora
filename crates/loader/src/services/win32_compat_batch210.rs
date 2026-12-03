// SPDX-License-Identifier: GPL-3.0-or-later
//! COM security helpers for guest-owned IUnknown implementations.
//! This dispatches real guest methods; it does not implement DCOM, authenticate
//! remote clients, confer host rights, or treat a call context as a token.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, Win64Args};
use crate::memory::GuestMemory;
use std::sync::Arc;

const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const E_INVALIDARG: u64 = 0x80070057;
const E_NOINTERFACE: u64 = 0x80004002;
const E_UNEXPECTED: u64 = 0x8000ffff;
const E_OUTOFMEMORY: u64 = 0x8007000e;
const CO_E_NOTINITIALIZED: u64 = 0x800401f0;
const IID_CLIENT: [u8;16] = [0x3d,1,0,0,0,0,0,0,0xc0,0,0,0,0,0,0,0x46];
const IID_SERVER: [u8;16] = [0x3e,1,0,0,0,0,0,0,0xc0,0,0,0,0,0,0,0x46];

fn method(m: &GuestMemory, object: u64, index: u64) -> Option<u64> {
    if object == 0 { return None; }
    let table = m.read_u64(object).ok()?;
    if table == 0 { return None; }
    let entry = m.read_u64(table.checked_add(index.checked_mul(8)?)?).ok()?;
    if entry == 0 { return None; }
    // Guest executable bytes only. Synthetic service objects have a separate
    // typed path; arbitrary host pointers and fabricated trampolines are refused.
    m.fetch_instruction_byte(entry).ok()?;
    Some(entry)
}
pub(super) fn guest_unknown(m: &GuestMemory, object: u64) -> bool {
    (0..3).all(|i| method(m,object,i).is_some())
}
fn hr(value:u64)->u64 { value as u32 as u64 }
fn fault(e:crate::memory::MemoryError)->ExitReason { ExitReason::MemoryFault(e) }

#[derive(Clone, Copy)]
enum Operation {
    GetContext { out: u64 },
    Server { slot: u64 },
    Client { proxy: u64, authn: u64, authz: u64, stack: [u64;5] },
}
enum Stage { Query, Method { object: u64 }, Release { result: u64 } }
struct Task { scratch: u64, op: Operation, stage: Stage }
impl Task {
    fn release(&mut self, m:&GuestMemory, object:u64, result:u64)->Result<CallbackStep,ExitReason> {
        let Some(entry)=method(m,object,2) else { return Ok(CallbackStep::Return(E_UNEXPECTED)); };
        self.stage=Stage::Release{result};
        Ok(CallbackStep::Call{entry,args:[object,0,0,0]})
    }
}
impl CallbackTask for Task {
    fn resume(&mut self,result:u64,_teb:u64,m:&mut GuestMemory)->Result<CallbackStep,ExitReason> {
        match self.stage {
            Stage::Query => {
                let result=hr(result);
                let out=match self.op { Operation::GetContext{out}=>out,_=>self.scratch+16 };
                if result!=0 {
                    m.write_u64(out,0).map_err(fault)?;
                    return Ok(CallbackStep::Return(if result & 0x80000000 !=0 {result} else {E_UNEXPECTED}));
                }
                let object=m.read_u64(out).map_err(fault)?;
                if !guest_unknown(m,object) {
                    m.write_u64(out,0).map_err(fault)?;
                    return Ok(CallbackStep::Return(E_UNEXPECTED));
                }
                if matches!(self.op,Operation::GetContext{..}) {
                    // The caller owns the successful QueryInterface reference.
                    return Ok(CallbackStep::Return(0));
                }
                let (entry,args)=match self.op {
                    Operation::Server{slot} => (method(m,object,slot),[object,0,0,0]),
                    Operation::Client{proxy,authn,authz,stack} => {
                        let entry=method(m,object,4);
                        if entry.is_some() {
                            // The extended task frame reserves five Win64 stack
                            // argument slots directly before the private scratch.
                            let start=self.scratch.checked_sub(40).ok_or(ExitReason::ServiceAbiViolation)?;
                            m.check_write(start,40).map_err(fault)?;
                            for (i,v) in stack.into_iter().enumerate() {
                                m.write_u64(start+8*i as u64,v).map_err(fault)?;
                            }
                        }
                        (entry,[object,proxy,authn,authz])
                    }
                    Operation::GetContext{..} => unreachable!(),
                };
                let Some(entry)=entry else { return self.release(m,object,E_NOINTERFACE); };
                self.stage=Stage::Method{object};
                Ok(CallbackStep::Call{entry,args})
            }
            Stage::Method{object} => self.release(m,object,hr(result)),
            Stage::Release{result} => Ok(CallbackStep::Return(result)),
        }
    }
}
fn begin(m:&mut GuestMemory,scratch:u64,object:u64,iid:u64,out:u64,op:Operation)->Result<CallbackStart,ExitReason> {
    if !guest_unknown(m,object) {return Ok(CallbackStart::Return(E_NOINTERFACE));}
    let Some(entry)=method(m,object,0) else {return Ok(CallbackStart::Return(E_NOINTERFACE));};
    m.write_u64(out,0).map_err(fault)?;
    Ok(CallbackStart::Call{task:Box::new(Task{scratch,op,stage:Stage::Query}),entry,args:[object,iid,out,0]})
}
fn begin_security(
    s: &ServicesState,
    m: &mut GuestMemory,
    scratch: u64,
    object: u64,
    iid: [u8; 16],
    op: Operation,
) -> Result<CallbackStart, ExitReason> {
    if object == 0 || super::com_ext::object_data(s, object).is_some() || !guest_unknown(m, object)
    {
        return Ok(CallbackStart::Return(E_NOINTERFACE));
    }
    m.write_bytes(scratch, &iid).map_err(fault)?;
    begin(m, scratch, object, scratch, scratch + 16, op)
}

fn server_security(
    s: &ServicesState,
    m: &mut GuestMemory,
    teb: u64,
    scratch: u64,
    slot: u64,
) -> Result<CallbackStart, ExitReason> {
    let current = s.com().call_context206(teb);
    if current.is_none() {
        return Ok(CallbackStart::Return(CO_E_NOTINITIALIZED));
    }
    begin_security(
        s,
        m,
        scratch,
        current.unwrap_or(0),
        IID_SERVER,
        Operation::Server { slot },
    )
}

/// `CoImpersonateClient`: delegate to the current context's real guest
/// `IServerSecurity::ImpersonateClient` implementation. Xenora does not
/// fabricate or attach a security token.
pub(crate) fn co_impersonate_client(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    server_security(state, memory, teb, scratch, 4)
}

/// `CoRevertToSelf`: delegate to the current context's real guest
/// `IServerSecurity::RevertToSelf` implementation and release that interface
/// after the method returns.
pub(crate) fn co_revert_to_self(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    server_security(state, memory, teb, scratch, 5)
}

/// `CoSetProxyBlanket`: forward opaque arguments to the proxy's real guest
/// `IClientSecurity::SetBlanket` implementation. Xenora neither parses the
/// credentials nor claims that an authentication provider exists.
#[allow(clippy::too_many_arguments)] // Callback adapter preserves the guest ABI.
pub(crate) fn co_set_proxy_blanket(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
    proxy: u64,
    authn_service: u32,
    authz_service: u32,
    server_princ_name: u64,
    authn_level: u32,
    impersonation_level: u32,
    client_identity: u64,
    capabilities: u32,
) -> Result<CallbackStart, ExitReason> {
    let current = state.com().call_context206(teb);
    if current.is_none() {
        return Ok(CallbackStart::Return(CO_E_NOTINITIALIZED));
    }
    if proxy == 0 {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let stack = [
        server_princ_name,
        u64::from(authn_level),
        u64::from(impersonation_level),
        client_identity,
        u64::from(capabilities),
    ];
    begin_security(
        state,
        memory,
        scratch,
        proxy,
        IID_CLIENT,
        Operation::Client {
            proxy,
            authn: u64::from(authn_service),
            authz: u64::from(authz_service),
            stack,
        },
    )
}
fn get_context(s:&ServicesState,a:&Win64Args,teb:u64,m:&mut GuestMemory,scratch:u64)->Result<CallbackStart,ExitReason>{
    if a.rcx==0||a.rdx==0||!m.can_read(a.rcx,16)||!m.can_write(a.rdx,8){return Ok(CallbackStart::Return(E_INVALIDARG));}
    let mut iid=[0u8;16];m.read_bytes(a.rcx,&mut iid).map_err(fault)?;
    m.write_u64(a.rdx,0).map_err(fault)?;
    let current=s.com().call_context206(teb).unwrap_or(0);
    if current==0{return Ok(CallbackStart::Return(E_NOINTERFACE));}
    if super::com_ext::object_data(s,current).is_some() {
        let result=match super::com_ext::interface_pointer(s,m,current,&iid)? {
            None=>E_NOINTERFACE,Some(0)=>E_OUTOFMEMORY,Some(ptr)=>{
                if super::com_ext::addref_object(s,ptr)?{m.write_u64(a.rdx,ptr).map_err(fault)?;0}else{E_NOINTERFACE}
            }
        };
        return Ok(CallbackStart::Return(result));
    }
    // Preserve the IID even if the caller supplied overlapping input/output.
    m.write_bytes(scratch,&iid).map_err(fault)?;
    begin(m,scratch,current,scratch,a.rdx,Operation::GetContext{out:a.rdx})
}
pub(super) fn register(r:&mut ImportRegistry,s:&Arc<ServicesState>){
    let st=s.clone();
    r.attach_phoenix_callback(COM,"CoGetCallContext",move |a,t,m,x|get_context(&st,a,t,m,x));
}
