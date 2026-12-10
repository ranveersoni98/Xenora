

// Bounded delay resolution for already resident modules. This does not
// implicitly load a new image or bypass any normal admission/attach checks.
fn phoenix_image_span(modules:&Modules, memory:&GuestMemory, base:u64, at:u64, len:u64)->bool {
    len != 0 && modules.image_containing(memory,at)==Some(base)
        && at.checked_add(len-1).is_some_and(|end|modules.image_containing(memory,end)==Some(base))
}
fn phoenix_delay_reject(reason:&str,base:u64,desc:u64,thunk:u64)->Result<Option<u64>,ExitReason>{
    if std::env::var_os("XENORA_MODULE_TRACE").is_some(){
        eprintln!("[delay-load] rejected={reason} parent={base:#x} descriptor={desc:#x} thunk={thunk:#x}");
    }
    Ok(None)
}
fn phoenix_delay_resolve(
    modules:&Modules, trampolines:&DynamicTrampolines, memory:&mut GuestMemory,
    base:u64, desc:u64, thunk:u64,
)->Result<Option<u64>,ExitReason>{
    let fault=ExitReason::MemoryFault;
    let span=|m:&GuestMemory,p:u64,n:u64|phoenix_image_span(modules,m,base,p,n);
    if !span(memory,desc,32)||!span(memory,thunk,8)||thunk%8!=0 {return phoenix_delay_reject("descriptor/thunk outside parent or unaligned",base,desc,thunk);}
    let mut bytes=[0u8;32];memory.read_bytes(desc,&mut bytes).map_err(fault)?;
    let word=|off:usize|u32::from_le_bytes(bytes[off..off+4].try_into().expect("descriptor word"));
    if word(0)!=1 || [4,8,12,16].into_iter().any(|off|word(off)==0) {return phoenix_delay_reject("unsupported descriptor attributes or zero field",base,desc,thunk);}
    // Only RVA-based descriptors, with an actual name/ordinal table.
    let rva=|off:usize|base.checked_add(u64::from(word(off))).ok_or(ExitReason::MemoryFault(MemoryError::Overflow));
    let name=rva(4)?;let hmod=rva(8)?;let iat=rva(12)?;let names=rva(16)?;
    if hmod%8!=0||iat%8!=0||names%8!=0||!span(memory,hmod,8)||!span(memory,iat,8)||!span(memory,names,8){return phoenix_delay_reject("invalid descriptor cell addresses",base,desc,thunk);}
    let Some(delta)=thunk.checked_sub(iat) else{return phoenix_delay_reject("thunk precedes IAT",base,desc,thunk);};
    if delta%8!=0||delta/8>=65536{return phoenix_delay_reject("invalid thunk index",base,desc,thunk);}
    // Walk the lookup table through this index to reject an index beyond its terminator.
    let mut raw=0;
    for off in (0..=delta).step_by(8){
        let p=names.checked_add(off).ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        if !span(memory,p,8){return phoenix_delay_reject("lookup slot outside image",base,desc,thunk);}
        raw=memory.read_u64(p).map_err(fault)?;if raw==0{return phoenix_delay_reject("lookup terminator reached",base,desc,thunk);}
    }
    let Some(dll)=read_name(memory,name,false).map_err(fault)? else{return phoenix_delay_reject("unreadable DLL name",base,desc,thunk);};
    if dll.is_empty()||!span(memory,name,dll.len() as u64+1){return phoenix_delay_reject("invalid DLL name span",base,desc,thunk);}
    let export=if raw>>63!=0 {
        if raw&0x7fff_ffff_ffff_0000!=0{return phoenix_delay_reject("invalid ordinal encoding",base,desc,thunk);}
        ImportName::Ordinal(raw as u16)
    } else {
        if raw>u32::MAX as u64{return phoenix_delay_reject("invalid name RVA",base,desc,thunk);}
        let p=base.checked_add(raw).and_then(|p|p.checked_add(2)).ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        if !span(memory,p-2,3){return phoenix_delay_reject("invalid name hint span",base,desc,thunk);}
        let Some(symbol)=read_name(memory,p,false).map_err(fault)? else{return phoenix_delay_reject("unreadable export name",base,desc,thunk);};
        if symbol.is_empty()||!span(memory,p,symbol.len() as u64+1){return phoenix_delay_reject("invalid export name span",base,desc,thunk);}
        ImportName::Name(symbol)
    };
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[delay-load] dll={dll:?} export={export:?} parent={base:#x} descriptor={desc:#x} thunk={thunk:#x} named={:?}",modules.named(memory,name,false));
    }
    // Cold resolution is restricted to the registered shell provider.
    // Do not implicitly load guest images or accept unregistered exports.
    // The existing reference-count increment happens only after the IAT
    // preflight and actual export lookup have succeeded.
    let loaded=modules.loaded(memory,name,false).map_err(fault)?;
    let cold=if loaded.is_none() && dll.eq_ignore_ascii_case("shell32.dll") {
        modules.named(memory,name,false).map_err(fault)?
            .filter(|&h| h==PHOENIX_SHELL32_HANDLE && modules.exports.get(&h)
                .is_some_and(|exports|exports.contains_key(&export)))
    } else {None};
    let Some(handle)=loaded.or(cold) else{return phoenix_delay_reject("provider not resident or unknown",base,desc,thunk);};
    if cold.is_some() && memory.read_u64(hmod).map_err(fault)?!=0 {
        return phoenix_delay_reject("cold provider with stale cached handle",base,desc,thunk);
    }
    let existing=memory.read_u64(hmod).map_err(fault)?;
    if existing!=0&&existing!=handle{return phoenix_delay_reject("cached module handle mismatch",base,desc,thunk);}
    // Preflight both writes. Reject overlapping cells and descriptor mutation.
    let overlap=|a:u64,n:u64,b:u64,k:u64|a<b.saturating_add(k)&&b<a.saturating_add(n);
    if overlap(hmod,8,thunk,8)||overlap(hmod,8,desc,32)||overlap(thunk,8,desc,32)
        ||overlap(hmod,8,names,delta+8)||overlap(thunk,8,names,delta+8){return phoenix_delay_reject("overlapping descriptor or cells",base,desc,thunk);}
    memory.check_write(thunk,8).map_err(fault)?;
    memory.check_write(hmod,8).map_err(fault)?;
    if modules.is_dynamic_module(handle)&&!modules.can_acquire_dynamic_reference(handle){return phoenix_delay_reject("dynamic provider not ready",base,desc,thunk);}
    let Some(target)=modules.procedure_address(memory,handle,&export,trampolines) else{return phoenix_delay_reject("export absent from provider catalog",base,desc,thunk);};
    if existing==0&&!modules.increment_count(handle){return phoenix_delay_reject("reference count overflow",base,desc,thunk);}
    memory.write_u64(hmod,handle).map_err(fault)?;
    memory.write_u64(thunk,target).map_err(fault)?;
    Ok(Some(target))
}
fn register_phoenix_delay(registry:&mut ImportRegistry,state:&Arc<ServicesState>,catalog:&ModuleCatalog){
    let cat=catalog.clone();let trampolines=registry.dynamic_trampolines();let st=Arc::clone(state);
    registry.register_with_status(KERNEL32,"ResolveDelayLoadedAPI",ServiceStatus::Partial,move |a,c,m|{
        let thunk=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        let flags=a.get(5,m).map_err(ExitReason::MemoryFault)?;
        if std::env::var_os("XENORA_MODULE_TRACE").is_some(){
            eprintln!("[delay-load] parent={:#x} descriptor={:#x} dll_hook={:#x} system_hook={:#x} thunk={thunk:#x} flags={flags:#x}",a.rcx,a.rdx,a.r8,a.r9);
        }
        if flags!=0{return st.fail(c.gs_base,87,0);}
        let modules=cat.get().expect("module catalog");
        match phoenix_delay_resolve(modules,&trampolines,m,a.rcx,a.rdx,thunk)?{
            Some(target)=>Ok(target),
            // Full DLL failure callbacks and new-image loading are explicit
            // boundaries, never a fake target or null pointer success.
            None=>Err(ExitReason::IllegalInstruction(0xfe)),
        }
    });
    registry.alias("api-ms-win-core-delayload-l1-1-1.dll",KERNEL32,"ResolveDelayLoadedAPI");
    let st=Arc::clone(state);
    registry.register_with_status(KERNEL32,"DelayLoadFailureHook",ServiceStatus::Partial,move |a,_,m|{
        let Some(dll)=read_name(m,a.rcx,false).map_err(ExitReason::MemoryFault)? else{return Err(ExitReason::IllegalInstruction(0xfe));};
        let proc=if a.rdx<=u16::MAX as u64 {format!("#{}",a.rdx)}else{
            let Some(p)=read_name(m,a.rdx,false).map_err(ExitReason::MemoryFault)? else{return Err(ExitReason::IllegalInstruction(0xfe));};p
        };
        let Some(entry)=st.phoenix_delay_hook(&dll,&proc) else{return Err(ExitReason::IllegalInstruction(0xfe));};
        m.fetch_instruction_byte(entry).map_err(ExitReason::MemoryFault)?;
        Ok(entry)
    });
    registry.alias("api-ms-win-core-delayload-l1-1-0.dll",KERNEL32,"DelayLoadFailureHook");
}

