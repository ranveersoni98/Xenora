// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded desktop service implementations. All state stays in the guest model.
use super::{ServicesState, GuestObject, CURRENT_THREAD};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart,CallbackStep,CallbackTask,ImportRegistry,ServiceStatus};
use crate::memory::{GuestMemory,MemoryError};
use std::collections::VecDeque;
use std::sync::{Arc,Mutex};
const LIMIT:ExitReason=ExitReason::IllegalInstruction(0xfe);
fn fault(e:MemoryError)->ExitReason{ExitReason::MemoryFault(e)}

pub(super) type DialogHandler=Arc<dyn Fn(&str,&str,u32)->Option<u32>+Send+Sync>;
impl ServicesState {
    /// Host-provisioned guest-local state, not a view of the host's WNF.
    /// Only untyped data in the implicit scope is supported by the query API.
    pub fn publish_guest_wnf_state(&self,name:u64,stamp:u32,data:&[u8])->bool{
        if name==0 || data.len()>4096 {return false;}
        let mut states=self.phoenix_wnf.lock().expect("guest WNF");
        if !states.contains_key(&name)&&states.len()>=128{return false;}
        states.insert(name,(stamp,data.to_vec()));true
    }
    /// The embedding host must explicitly supply an interactive dialog backend.
    /// No guest response is invented by a headless runtime.
    pub fn set_guest_dialog_handler(&self,handler:impl Fn(&str,&str,u32)->Option<u32>+Send+Sync+'static){
        *self.phoenix_dialog.lock().expect("guest dialog")=Some(Arc::new(handler));
    }
}
fn wnf_query(s:&ServicesState,a:&crate::imports::Win64Args,m:&mut GuestMemory)->Result<u64,ExitReason>{
    if a.rcx==0||a.r9==0{return Ok(0xc000000d);}
    if a.rdx!=0||a.r8!=0{return Ok(0xc00000bb);}
    let out=a.get(4,m).map_err(fault)?;
    let size=a.get(5,m).map_err(fault)?;
    if size==0{return Ok(0xc000000d);}
    let name=m.read_u64(a.rcx).map_err(fault)?;
    let cap=m.read_u32(size).map_err(fault)? as usize;
    let states=s.phoenix_wnf.lock().expect("guest WNF");
    let Some((stamp,data))=states.get(&name) else{return Ok(0xc0000034);};
    m.check_write(size,4).map_err(fault)?;
    m.check_write(a.r9,4).map_err(fault)?;
    if cap>=data.len()&&!data.is_empty(){
        if out==0{return Ok(0xc000000d);}
        m.check_write(out,data.len()).map_err(fault)?;
    }
    m.write_u32(size,data.len() as u32).map_err(fault)?;
    m.write_u32(a.r9,*stamp).map_err(fault)?;
    if cap<data.len(){return Ok(0xc0000023);}
    if !data.is_empty(){m.write_bytes(out,data).map_err(fault)?;}
    Ok(0)
}

// APC delivery is intentionally limited to the main thread queuing work for
// itself. Cross-thread scheduling, pre-start callbacks, and other alertable
// wait APIs are not covered by this bounded implementation.
type Queue=Arc<Mutex<VecDeque<(u64,u64)>>>;
struct ApcTask{queue:Queue,remaining:usize}
impl CallbackTask for ApcTask{
    fn resume(&mut self,_:u64,_:u64,_:&mut GuestMemory)->Result<CallbackStep,ExitReason>{
        let mut queue=self.queue.lock().expect("guest APC queue");
        if queue.is_empty(){return Ok(CallbackStep::Return(0xc0));}
        if self.remaining==0{return Err(LIMIT);}
        self.remaining-=1;
        let (entry,data)=queue.pop_front().expect("checked queue");
        Ok(CallbackStep::Call{entry,args:[data,0,0,0]})
    }
}
fn register_apc(registry:&mut ImportRegistry,state:&Arc<ServicesState>){
    let queue:Queue=Arc::default();let q=Arc::clone(&queue);let st=Arc::clone(state);
    registry.register_with_status("kernel32.dll","QueueUserAPC",ServiceStatus::Partial,move |a,c,m|{
        let teb=c.gs_base;
        if st.thread_id_of(teb)!=st.thread_id||!st.main_thread_alive(){return st.fail(teb,50,0);}
        if a.rdx!=CURRENT_THREAD {
            let objects=st.objects.lock().expect("guest object state");
            match objects.handles.get(&a.rdx){
                Some(GuestObject::Thread(access)) if access&0x10!=0=>{},
                Some(GuestObject::Thread(_))=>return st.fail(teb,5,0),
                Some(GuestObject::Waitable{..})=>return st.fail(teb,50,0),
                _=>return st.fail(teb,6,0),
            }
        }
        if a.rcx==0||m.fetch_instruction_byte(a.rcx).is_err(){return st.fail(teb,87,0);}
        let mut queue=q.lock().expect("guest APC queue");
        if queue.len()>=1024{return st.fail(teb,1816,0);}
        queue.push_back((a.rcx,a.r8));Ok(1)
    });
    registry.alias("api-ms-win-core-processthreads-l1-1-0.dll","kernel32.dll","QueueUserAPC");
    let st=Arc::clone(state);
    registry.attach_phoenix_callback("kernel32.dll","SleepEx",move |a,teb,_,_|{
        if a.rdx!=0&&st.thread_id_of(teb)==st.thread_id{
            let first=queue.lock().expect("guest APC queue").pop_front();
            if let Some((entry,data))=first{
                return Ok(CallbackStart::Call{task:Box::new(ApcTask{queue:Arc::clone(&queue),remaining:4095}),entry,args:[data,0,0,0]});
            }
        }
        super::sysinfo::sleep_typed(&st,teb,a.rcx as u32).map(CallbackStart::Return)
    });
}
fn read_wide(m:&GuestMemory,p:u64)->Result<String,ExitReason>{
    if p==0{return Ok(String::new());}
    let mut units=Vec::new();
    for i in 0..8192u64{
        let at=p.checked_add(i*2).ok_or(MemoryError::Overflow).map_err(fault)?;
        let unit=m.read_u16(at).map_err(fault)?;
        if unit==0{return String::from_utf16(&units).map_err(|_|LIMIT);}
        units.push(unit);
    }
    Err(LIMIT)
}
fn choices(style:u32)->Option<&'static [u32]>{
    // Only button sets and the ordinary icon/default-button flags. Unsupported
    // owner windows, modalities, help callbacks, and service notification are
    // explicitly rejected, not silently treated as OK.
    if style & !0x37f !=0 || !matches!(style&0x70,0|0x10|0x20|0x30|0x40){return None;}
    let options:&[u32]=match style&0xf{0=>&[1],1=>&[1,2],2=>&[3,4,5],3=>&[6,7,2],4=>&[6,7],5=>&[4,2],6=>&[2,10,11],_=>return None};
    if ((style>>8)&3) as usize>=options.len(){return None;}
    Some(options)
}
pub(super) fn register(registry:&mut ImportRegistry,state:&Arc<ServicesState>){
    register_apc(registry,state);
    let s=Arc::clone(state);
    registry.register_with_status("ntdll.dll","NtQueryWnfStateData",ServiceStatus::Partial,move |a,_,m|wnf_query(&s,a,m));
    let s=Arc::clone(state);
    registry.register_with_status("user32.dll","MessageBoxW",ServiceStatus::Partial,move |a,c,m|{
        let teb=c.gs_base;
        if a.rcx!=0{return s.fail(teb,50,0);}
        let Some(options)=choices(a.r9 as u32) else{return s.fail(teb,50,0);};
        let caption=if a.r8==0{"Error".to_owned()}else{read_wide(m,a.r8)?};
        let text=read_wide(m,a.rdx)?;
        let handler=s.phoenix_dialog.lock().expect("guest dialog").clone();
        let Some(handler)=handler else{return s.fail(teb,50,0);};
        match handler(&caption,&text,a.r9 as u32){
            Some(id) if options.contains(&id)=>Ok(u64::from(id)),
            _=>s.fail(teb,50,0),
        }
    });
    // Xenora's current standalone PE desktop model has no package identity.
    // This is a documented query result, not a package identity provider.
    registry.register_with_status("kernel32.dll","GetCurrentPackageId",ServiceStatus::Partial,|a,_,m|{
        if a.rcx==0||m.read_u32(a.rcx).is_err(){return Ok(87);}
        Ok(15700) // APPMODEL_ERROR_NO_PACKAGE
    });
    registry.alias("api-ms-win-appmodel-runtime-l1-1-0.dll","kernel32.dll","GetCurrentPackageId");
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
