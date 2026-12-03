// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-only allocator, CRT callback and diagnostic services. No host identity or trust grants.
use super::ServicesState;
use crate::{cpu::ExitReason,imports::{ImportRegistry,ServiceStatus,CallbackStart,CallbackStep,CallbackTask},memory::{GuestMemory,MemoryError}};
use std::sync::{Arc,Mutex};
const CRT:&str="api-ms-win-crt-heap-l1-1-0.dll";
fn fault(e:MemoryError)->ExitReason{ExitReason::MemoryFault(e)}
fn at(p:u64,n:u64)->Result<u64,ExitReason>{p.checked_add(n).ok_or_else(||fault(MemoryError::Overflow))}
struct NewResult;
impl CallbackTask for NewResult{fn resume(&mut self,v:u64,_:u64,_:&mut GuestMemory)->Result<CallbackStep,ExitReason>{Ok(CallbackStep::Return(u64::from(v as u32!=0)))}}
struct Source<'a>{m:&'a GuestMemory,args:&'a crate::imports::Win64Args,index:usize}
impl super::crt_format::Source for Source<'_>{
    fn argument(&mut self)->Result<u64,MemoryError>{if self.index>=64{return Err(MemoryError::Overflow);}let v=self.args.get(self.index,self.m)?;self.index+=1;Ok(v)}
    fn string(&mut self,address:u64,limit:usize)->Result<Vec<u8>,MemoryError>{let mut b=Vec::new();for i in 0..limit.min(65536){let p=address.checked_add(i as u64).ok_or(MemoryError::Overflow)?;let x=self.m.read_u8(p)?;if x==0{break;}b.push(x);}Ok(b)}
}
pub(super) fn register(r:&mut ImportRegistry,_s:&Arc<ServicesState>){
    macro_rules! bind{($m:expr,$n:expr,$f:expr)=>{if r.binding($m,$n).is_none(){r.register_with_status($m,$n,ServiceStatus::Partial,$f);}};}
    // Public CRT handler is independent of the private CRT instance.
    let handler=Arc::new(Mutex::new(0u64));
    let h=handler.clone();bind!("ucrtbase.dll","_set_new_handler",move |a,_,m|{if a.rcx!=0&&m.fetch_instruction_byte(a.rcx).is_err(){return Err(ExitReason::IllegalInstruction(0xfe));}Ok(std::mem::replace(&mut *h.lock().expect("new handler"),a.rcx))});
    let h=handler.clone();bind!("ucrtbase.dll","_query_new_handler",move |_,_,_|Ok(*h.lock().expect("new handler")));
    if r.binding(CRT,"_callnewh").is_none(){r.register_callback_task(CRT,"_callnewh",ServiceStatus::Partial,move |a,_,m,_|{let entry=*handler.lock().expect("new handler");if entry==0{return Ok(CallbackStart::Return(0));}if m.fetch_instruction_byte(entry).is_err(){return Err(ExitReason::IllegalInstruction(0xfe));}Ok(CallbackStart::Call{task:Box::new(NewResult),entry,args:[a.rcx,0,0,0]})});}
    // Match the existing synthetic desktop profile (GetVersionEx: 10.0.19041).
    bind!("ntdll.dll","RtlGetDeviceFamilyInfoEnum",|a,_,m|{for (p,n) in [(a.rcx,8),(a.rdx,4),(a.r8,4)]{if p!=0{m.check_write(p,n).map_err(fault)?;}}if a.rcx!=0{m.write_u64(a.rcx,(10u64<<48)|(19041u64<<16)).map_err(fault)?;}if a.rdx!=0{m.write_u32(a.rdx,3).map_err(fault)?;}if a.r8!=0{m.write_u32(a.r8,0).map_err(fault)?;}Ok(0)});
    // Format guest data through the existing bounded formatter, never as a host format string.
    bind!("ntdll.dll","DbgPrintEx",|a,_,m|{if a.r8==0{return Ok(0xc000000d);}let mut fmt=Vec::new();let mut ended=false;for i in 0..4096{let b=m.read_u8(at(a.r8,i)?).map_err(fault)?;if b==0{ended=true;break;}fmt.push(b);}if !ended{return Ok(0xc000000d);}let mut source=Source{m,args:a,index:3};let result=super::crt_format::format(&fmt,&mut source,super::crt_format::Floats{three_digit_exponents:false,standard_rounding:true});match result{Ok(b)=>{if std::env::var_os("XENORA_GUEST_DEBUG_PRINT").is_some(){eprintln!("[guest-debug {}:{}] {:?}",a.rcx as u32,a.rdx as u32,String::from_utf8_lossy(&b[..b.len().min(512)]));}Ok(0)},Err(super::crt_format::FormatError::Fault(e))=>Err(fault(e)),Err(_)=>Ok(0xc000000d)}});
}
