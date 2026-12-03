// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local certificate records and cooperative WNF notification delivery.
//! Certificate validation is delegated only to an explicitly installed host
//! validator, never inferred from a successful allocation or hash comparison.
//! WNF's documented subscription ABI is bounded to untyped implicit scope;
//! delivery is via an explicit cooperative guest pump, not a host WNF service.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use sha1::Digest;
use std::collections::{BTreeMap,BTreeSet};
use std::sync::Arc;
const LIMIT:ExitReason=ExitReason::IllegalInstruction(0xfe);
const BAD:u64=0xc000000d;
const UNSUPPORTED:u64=0xc00000bb;
const NOT_FOUND:u64=0xc0000034;
const NO_MEMORY:u64=0xc0000017;
const MAX_CERT:usize=65536;
fn fault(e:MemoryError)->ExitReason{ExitReason::MemoryFault(e)}
fn at(p:u64,n:u64)->Result<u64,ExitReason>{p.checked_add(n).ok_or_else(||fault(MemoryError::Overflow))}
fn p32(b:&mut [u8],o:usize,v:u32){b[o..o+4].copy_from_slice(&v.to_le_bytes());}
fn p64(b:&mut [u8],o:usize,v:u64){b[o..o+8].copy_from_slice(&v.to_le_bytes());}

// Each element: certificate context, Windows trust error mask, information mask.
// The trusted embedding layer must actually validate the chain, including time
// and issuer signatures, using the provided DER snapshots. Returning None
// means validation is unavailable. This API is not accessible from guest code.
type Validator=Arc<dyn Fn(u64,Option<u64>,&[(u64,Vec<u8>)])->Option<Vec<(u64,u32,u32)>>+Send+Sync>;
struct Cert{der:Vec<u8>,info:u64,refs:u32,chain_refs:u32}
struct Chain{members:Vec<u64>}
#[derive(Default)]
pub(super) struct Certificates{certs:BTreeMap<u64,Cert>,chains:BTreeMap<u64,Chain>,validator:Option<Validator>}
impl ServicesState{
    /// Admit an externally decoded certificate to the guest context table.
    /// `info` is the provider-owned decoded x64 CERT_INFO and must remain
    /// valid for the entire context lifetime, including chain references.
    /// DER is copied into a guest-owned context allocation. This operation
    /// does not verify trust, install roots or grant any identity.
    pub fn provision_guest_certificate(&self,m:&mut GuestMemory,der:&[u8],info:u64)->Result<u64,ExitReason>{
        if der.is_empty()||der.len()>MAX_CERT||info==0{return Err(LIMIT);}
        m.read_u8(info).map_err(fault)?;
        let mut t=self.phoenix_certificates.lock().expect("guest certificates");
        if t.certs.len()>=128{return Err(LIMIT);}
        let size=40+der.len();
        let p=m.map_heap_allocation(PROCESS_HEAP,size).map_err(fault)?;
        let mut data=vec![0;size];p32(&mut data,0,1);p64(&mut data,8,p+40);p32(&mut data,16,der.len() as u32);p64(&mut data,24,info);data[40..].copy_from_slice(der);
        if let Err(e)=m.write_bytes(p,&data){m.release_heap_allocation(PROCESS_HEAP,p);return Err(fault(e));}
        t.certs.insert(p,Cert{der:der.to_vec(),info,refs:1,chain_refs:0});Ok(p)
    }
    pub fn set_guest_certificate_validator(&self,validator:impl Fn(u64,Option<u64>,&[(u64,Vec<u8>)])->Option<Vec<(u64,u32,u32)>>+Send+Sync+'static){
        self.phoenix_certificates.lock().expect("guest certificates").validator=Some(Arc::new(validator));
    }
}
fn intact(m:&GuestMemory,p:u64,c:&Cert)->bool{
    if m.heap_allocation_size(PROCESS_HEAP,p)!=Some(40+c.der.len())||m.read_u32(p).ok()!=Some(1)||m.read_u64(p+8).ok()!=Some(p+40)||m.read_u32(p+16).ok()!=Some(c.der.len() as u32)||m.read_u64(p+24).ok()!=Some(c.info)||m.read_u64(p+32).ok()!=Some(0){return false;}
    let mut bytes=vec![0;c.der.len()];m.read_bytes(p+40,&mut bytes).is_ok()&&bytes==c.der
}
fn release_if_unused(t:&mut Certificates,m:&mut GuestMemory,p:u64)->Result<(),ExitReason>{
    if t.certs.get(&p).is_some_and(|c|c.refs==0&&c.chain_refs==0){
        if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT);}
        t.certs.remove(&p);
    }
    Ok(())
}
fn property(s:&ServicesState,a:&Win64Args,teb:u64,m:&mut GuestMemory)->Result<u64,ExitReason>{
    if a.r9==0{return s.fail(teb,87,0);}
    let bytes={let t=s.phoenix_certificates.lock().expect("guest certificates");
        let Some(c)=t.certs.get(&a.rcx) else{return s.fail(teb,87,0);};
        if !intact(m,a.rcx,c){return s.fail(teb,87,0);}
        match a.rdx as u32{3=>sha1::Sha1::digest(&c.der).to_vec(),4=>md5::Md5::digest(&c.der).to_vec(),_=>return s.fail(teb,0x80092004,0)}
    };
    m.check_write(a.r9,4).map_err(fault)?;
    if a.r8==0{m.write_u32(a.r9,bytes.len() as u32).map_err(fault)?;return Ok(1);}
    let cap=m.read_u32(a.r9).map_err(fault)? as usize;
    if cap<bytes.len(){m.write_u32(a.r9,bytes.len() as u32).map_err(fault)?;return s.fail(teb,234,0);}
    m.check_write(a.r8,bytes.len()).map_err(fault)?;
    // Reject overlapping output and length storage; do not corrupt either.
    if a.r8<at(a.r9,4)?&&a.r9<at(a.r8,bytes.len() as u64)?{return s.fail(teb,87,0);}
    m.write_bytes(a.r8,&bytes).map_err(fault)?;m.write_u32(a.r9,bytes.len() as u32).map_err(fault)?;Ok(1)
}
fn build_chain(s:&ServicesState,a:&Win64Args,teb:u64,m:&mut GuestMemory)->Result<u64,ExitReason>{
    let para=a.get(4,m).map_err(fault)?;let flags=a.get(5,m).map_err(fault)? as u32;
    let reserved=a.get(6,m).map_err(fault)?;let out=a.get(7,m).map_err(fault)?;
    if para==0||out==0||reserved!=0{return s.fail(teb,87,0);}
    m.check_write(out,8).map_err(fault)?;
    // Only the default chain engine, no additional store, no requested usage,
    // no revocation flags, no extended policy parameters. Unsupported policy
    // requests are not silently relaxed to a weaker trust check.
    if a.rcx!=0||a.r9!=0||flags!=0{return s.fail(teb,50,0);}
    let size=m.read_u32(para).map_err(fault)? as usize;
    if !matches!(size,32|96){return s.fail(teb,50,0);}
    let mut parameters=vec![0;size];m.read_bytes(para,&mut parameters).map_err(fault)?;
    if parameters[4..].iter().any(|b|*b!=0){return s.fail(teb,50,0);}
    let time=if a.r8==0{None}else{Some(m.read_u64(a.r8).map_err(fault)?)};
    let (validator,certs)={let t=s.phoenix_certificates.lock().expect("guest certificates");
        if !t.certs.get(&a.rdx).is_some_and(|c|intact(m,a.rdx,c)){return s.fail(teb,87,0);}
        let Some(validator)=t.validator.clone() else{return s.fail(teb,50,0);};
        (validator,t.certs.iter().filter(|(p,c)|intact(m,**p,c)).map(|(&p,c)|(p,c.der.clone())).collect::<Vec<_>>())
    };
    let Some(elements)=validator(a.rdx,time,&certs) else{return s.fail(teb,50,0);};
    if elements.is_empty()||elements.len()>16||elements[0].0!=a.rdx{return s.fail(teb,87,0);}
    let mut t=s.phoenix_certificates.lock().expect("guest certificates");
    let mut seen=BTreeSet::new();
    if t.chains.len()>=128{return s.fail(teb,8,0);}
    for &(p,_,_) in &elements{
        if !seen.insert(p)||!t.certs.get(&p).is_some_and(|c|c.chain_refs<u32::MAX&&intact(m,p,c)&&certs.iter().any(|(id,der)|*id==p&&der.as_slice()==c.der.as_slice())){return s.fail(teb,87,0);}
    }
    // x64 CERT_CHAIN_CONTEXT (72), pointer array (8), CERT_SIMPLE_CHAIN (40),
    // element pointer array, and 56-byte CERT_CHAIN_ELEMENT records.
    let n=elements.len();let elem_start=120+8*n;let len=elem_start+56*n;
    let p=match m.map_heap_allocation(PROCESS_HEAP,len){Ok(p)=>p,Err(_)=>return s.fail(teb,8,0)};
    let mut data=vec![0;len];let errors=elements.iter().fold(0,|v,e|v|e.1);
    p32(&mut data,0,72);p32(&mut data,4,errors);p32(&mut data,12,1);p64(&mut data,16,p+72);p64(&mut data,72,p+80);
    p32(&mut data,80,40);p32(&mut data,84,errors);p32(&mut data,92,n as u32);p64(&mut data,96,p+120);
    for (i,&(cert,err,info)) in elements.iter().enumerate(){let o=elem_start+i*56;
        p64(&mut data,120+8*i,p+o as u64);p32(&mut data,o,56);p64(&mut data,o+8,cert);p32(&mut data,o+16,err);p32(&mut data,o+20,info);
    }
    if let Err(e)=m.write_bytes(p,&data).and_then(|_|m.write_u64(out,p)){m.release_heap_allocation(PROCESS_HEAP,p);return Err(fault(e));}
    let members=elements.iter().map(|e|e.0).collect::<Vec<_>>();
    for id in &members{t.certs.get_mut(id).expect("validated context").chain_refs+=1;}
    t.chains.insert(p,Chain{members});Ok(1)
}
fn free_context(s:&ServicesState,teb:u64,m:&mut GuestMemory,p:u64)->Result<u64,ExitReason>{
    if p==0{return Ok(1);}
    let mut t=s.phoenix_certificates.lock().expect("guest certificates");
    let Some(c)=t.certs.get_mut(&p) else{return s.fail(teb,87,0);};
    if c.refs==0||!intact(m,p,c){return s.fail(teb,87,0);}
    c.refs-=1;release_if_unused(&mut t,m,p)?;Ok(1)
}
fn free_chain(s:&ServicesState,m:&mut GuestMemory,p:u64)->Result<u64,ExitReason>{
    if p==0{return Ok(0);}
    let mut t=s.phoenix_certificates.lock().expect("guest certificates");
    let chain=t.chains.get(&p).ok_or(LIMIT)?;
    if m.heap_allocation_size(PROCESS_HEAP,p).is_none()||chain.members.iter().any(|id|!t.certs.get(id).is_some_and(|c|c.chain_refs>0&&intact(m,*id,c))){return Err(LIMIT);}
    if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT);}
    let chain=t.chains.remove(&p).expect("validated chain");
    for id in chain.members{t.certs.get_mut(&id).expect("validated context").chain_refs-=1;release_if_unused(&mut t,m,id)?;}
    Ok(0)
}

// Cooperative WNF subscriptions; completion cancellation is bounded below.
#[derive(Clone,Copy)]
struct Sub{name:u64,stamp:u32,entry:u64,context:u64,owner:u64,active:bool}
#[derive(Default)]
pub(super) struct Subscriptions{next:u64,subs:BTreeMap<u64,Sub>,retired:Vec<u64>}
struct Delivery{state:Arc<ServicesState>,id:u64,stamp:u32,data:u64,done:bool}
impl Drop for Delivery{fn drop(&mut self){if self.done{return;}let mut t=self.state.phoenix_wnf_subscriptions.lock().expect("guest WNF subscriptions");if let Some(sub)=t.subs.get_mut(&self.id){sub.active=false;}if self.data!=0{t.retired.push(self.data);}}}
impl CallbackTask for Delivery{
    fn resume(&mut self,result:u64,_:u64,m:&mut GuestMemory)->Result<CallbackStep,ExitReason>{
        if self.data!=0&&!m.release_heap_allocation(PROCESS_HEAP,self.data){return Err(LIMIT);}
        let mut t=self.state.phoenix_wnf_subscriptions.lock().expect("guest WNF subscriptions");
        let sub=t.subs.get_mut(&self.id).ok_or(LIMIT)?;sub.active=false;
        if result as u32==0{sub.stamp=self.stamp;}
        self.done=true;Ok(CallbackStep::Return(result&0xffff_ffff))
    }
}
fn subscribe(s:&ServicesState,a:&Win64Args,teb:u64,m:&mut GuestMemory)->Result<u64,ExitReason>{
    let context=a.get(4,m).map_err(fault)?;let type_id=a.get(5,m).map_err(fault)?;
    let group=a.get(6,m).map_err(fault)? as u32;let flags=a.get(7,m).map_err(fault)? as u32;
    if a.rcx==0||a.rdx==0||a.r9==0||m.fetch_instruction_byte(a.r9).is_err(){return Ok(BAD);}
    if type_id!=0||group!=0||flags!=0{return Ok(UNSUPPORTED);}
    if !s.phoenix_wnf.lock().expect("guest WNF").contains_key(&a.rdx){return Ok(NOT_FOUND);}
    m.check_write(a.rcx,8).map_err(fault)?;
    let mut t=s.phoenix_wnf_subscriptions.lock().expect("guest WNF subscriptions");
    if t.subs.len()>=128||t.next>=u32::MAX as u64{return Ok(NO_MEMORY);}
    let id=0x0000_7fe1_0000_0000+t.next+1;
    m.write_u64(a.rcx,id).map_err(fault)?;t.next+=1;
    t.subs.insert(id,Sub{name:a.rdx,stamp:a.r8 as u32,entry:a.r9,context,owner:teb,active:false});Ok(0)
}
fn pump(s:&Arc<ServicesState>,a:&Win64Args,teb:u64,m:&mut GuestMemory,scratch:u64)->Result<CallbackStart,ExitReason>{
    let mut t=s.phoenix_wnf_subscriptions.lock().expect("guest WNF subscriptions");
    for p in std::mem::take(&mut t.retired){if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT);}}
    let Some(sub)=t.subs.get(&a.rcx).copied() else{return Ok(CallbackStart::Return(BAD));};
    if sub.owner!=teb||sub.active{return Ok(CallbackStart::Return(UNSUPPORTED));}
    let snapshot=s.phoenix_wnf.lock().expect("guest WNF").get(&sub.name).cloned();
    let Some((stamp,bytes))=snapshot else{return Ok(CallbackStart::Return(NOT_FOUND));};
    if sub.stamp==stamp{return Ok(CallbackStart::Return(0));}
    m.fetch_instruction_byte(sub.entry).map_err(fault)?;m.check_write(scratch,16).map_err(fault)?;
    let data=if bytes.is_empty(){0}else{m.map_heap_allocation(PROCESS_HEAP,bytes.len()).map_err(fault)?};
    if data!=0{if let Err(e)=m.write_bytes(data,&bytes){m.release_heap_allocation(PROCESS_HEAP,data);return Err(fault(e));}}
    let stack_result=m.write_u64(scratch,data).and_then(|_|m.write_u64(scratch+8,bytes.len() as u64));
    if let Err(e)=stack_result{if data!=0{m.release_heap_allocation(PROCESS_HEAP,data);}return Err(fault(e));}
    t.subs.get_mut(&a.rcx).expect("validated subscription").active=true;
    // CallbackTask scratch at RSP+40 and RSP+48 carries args 5 and 6.
    Ok(CallbackStart::Call{task:Box::new(Delivery{state:Arc::clone(s),id:a.rcx,stamp,data,done:false}),entry:sub.entry,args:[sub.name,u64::from(stamp),0,sub.context]})
}

// Public x86 MinGW import definition: ...WaitForCompletion@4. This
// establishes one 32-bit stack word, consistent with a subscription pointer.
// The Win64 handle and NTSTATUS convention remain inferred from the related
// WNF APIs. The cooperative model can certify completion only when inactive.
// Never return success for a callback that is still running, and never
// block a callback on itself. Cross-thread waiting is outside this subset.
fn unsubscribe_completed(s:&ServicesState, id:u64, teb:u64) -> Result<u64,ExitReason> {
    let mut t=s.phoenix_wnf_subscriptions.lock().expect("guest WNF subscriptions");
    let Some(sub)=t.subs.get(&id) else {return Ok(BAD);};
    if sub.owner!=teb || sub.active {return Ok(UNSUPPORTED);}
    t.subs.remove(&id);
    Ok(0)
}

#[cfg(test)]
mod phoenix_wnf_completion_tests {
    use super::*;
    #[test]
    fn active_and_foreign_subscriptions_are_not_destroyed() {
        let s=ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let id=123;
        s.phoenix_wnf_subscriptions.lock().unwrap().subs.insert(id, Sub {
            name:1, stamp:0, entry:0, context:0, owner:7, active:true,
        });
        assert_eq!(unsubscribe_completed(&s,id,7).unwrap(),UNSUPPORTED);
        assert!(s.phoenix_wnf_subscriptions.lock().unwrap().subs.contains_key(&id));
        s.phoenix_wnf_subscriptions.lock().unwrap().subs.get_mut(&id).unwrap().active=false;
        assert_eq!(unsubscribe_completed(&s,id,8).unwrap(),UNSUPPORTED);
        assert_eq!(unsubscribe_completed(&s,id,7).unwrap(),0);
        assert_eq!(unsubscribe_completed(&s,id,7).unwrap(),BAD);
    }
}

pub(super) fn register(r:&mut ImportRegistry,s:&Arc<ServicesState>){
    let st=Arc::clone(s);
    r.register_with_status("ntdll.dll","RtlUnsubscribeWnfNotificationWaitForCompletion",ServiceStatus::Partial,
        move |a,c,_|unsubscribe_completed(&st,a.rcx,c.gs_base));
    let st=Arc::clone(s);r.register_with_status("crypt32.dll","CertGetCertificateContextProperty",ServiceStatus::Partial,move |a,c,m|property(&st,a,c.gs_base,m));
    let st=Arc::clone(s);r.register_with_status("crypt32.dll","CertGetCertificateChain",ServiceStatus::Partial,move |a,c,m|build_chain(&st,a,c.gs_base,m));
    let st=Arc::clone(s);r.register_with_status("crypt32.dll","CertFreeCertificateContext",ServiceStatus::Partial,move |a,c,m|free_context(&st,c.gs_base,m,a.rcx));
    let st=Arc::clone(s);r.register_with_status("crypt32.dll","CertFreeCertificateChain",ServiceStatus::Partial,move |a,_,m|free_chain(&st,m,a.rcx));
    let st=Arc::clone(s);r.register_with_status("ntdll.dll","RtlSubscribeWnfStateChangeNotification",ServiceStatus::Partial,move |a,c,m|subscribe(&st,a,c.gs_base,m));
    let st=Arc::clone(s);r.register_with_status("ntdll.dll","RtlUnsubscribeWnfStateChangeNotification",ServiceStatus::Partial,move |a,c,_|{
        let mut t=st.phoenix_wnf_subscriptions.lock().expect("guest WNF subscriptions");
        let Some(sub)=t.subs.get(&a.rcx) else{return Ok(BAD);};if sub.owner!=c.gs_base||sub.active{return Ok(UNSUPPORTED);}t.subs.remove(&a.rcx);Ok(0)
    });
    let st=Arc::clone(s);r.register_callback_task("xenora_wnf.dll","XenoraDispatchWnfNotification",ServiceStatus::Partial,move |a,teb,m,scratch|pump(&st,a,teb,m,scratch));
}
