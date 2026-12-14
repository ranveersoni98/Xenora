// PHOENIX CVII: synthetic file adapter. No access to host paths.
const CVII_FILE: [u8;16] = [0x9f,0x4f,0x70,0x43,0xc6,0x27,0x9f,0x4a,0x88,0x15,0xd1,0x65,0x27,0x89,0x4d,0xf4];
const CVII_HANDLE: u64 = u64::MAX;
const CVII_FILE_SPAN: usize = 48;
struct CviiFile {
    refs: u32,
    handle: Option<u64>,
    path: Vec<u8>,
    // PHOENIX_STREAM_BATCH_V2: one backing owner per open file object.
    pinned: Option<Arc<super::files::PhoenixReadSource>>,
}
fn cvii_path(m: &GuestMemory, p: u64) -> Result<Option<Vec<u8>>, ExitReason> {
    if p == 0 { return Ok(None); }
    let mut units = Vec::new();
    for i in 0..260u64 {
        let address = p.checked_add(i*2).ok_or(LIMIT)?;
        let u = m.read_u16(address).map_err(ExitReason::MemoryFault)?;
        if u == 0 {
            let Ok(s) = String::from_utf16(&units) else { return Ok(None); };
            // This first slice serves existing ordinary root snapshots only.
            // No devices, arbitrary host paths, parent traversal or creation.
            // Anchoring mirrors the kernel32/CRT entrances
            // (`files_parts/paths.rs`): the `platform:`/`xg:` device
            // schemes and any single-letter drive root at the volume
            // root, a leading separator roots, and trailing separators
            // trim - so every spelling the title's other file paths
            // accept (`\movies\intro.bik`, `platform:/movies/intro.bik`,
            // `xg:/movies/intro.bik`, `G:\movies.rpf`) opens here too
            // instead of failing name validation on the scheme colon or
            // the root anchor. A drive-relative `g:movies\intro.bik`
            // resolves at the root: DirectStorage paths are
            // package-relative and this adapter has no working
            // directory. Segment validation below is unchanged, so
            // dot segments, empty (doubled-separator) segments and
            // characters outside the synthetic charset still refuse.
            let lower = s.replace('/', "\\").to_ascii_lowercase();
            let key_owned = match lower
                .strip_prefix("platform:")
                .or_else(|| lower.strip_prefix("xg:"))
            {
                Some(rest) => rest
                    .trim_start_matches('\\')
                    .trim_end_matches('\\')
                    .to_owned(),
                None => {
                    let body = if lower.len() >= 2
                        && lower.as_bytes()[1] == b':'
                        && lower.as_bytes()[0].is_ascii_alphabetic()
                    {
                        &lower[2..]
                    } else {
                        &lower
                    };
                    body.strip_prefix('\\')
                        .unwrap_or(body)
                        .trim_end_matches('\\')
                        .to_owned()
                }
            };
            let key = key_owned.as_str();
            // Subdirectory packs (e.g. pack\core_licenses\...) must
            // open: validate per segment, reject empty/dot segments
            // and any character outside the synthetic-FS charset.
            let valid = !key.is_empty() && key.split('\\').all(|seg| {
                !seg.is_empty() && seg != "." && seg != ".." &&
                seg.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            });
            if !valid { return Ok(None); }
            return Ok(Some(format!("c:\\{key}").encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()));
        }
        units.push(u);
    }
    Ok(None)
}
fn cvii_open(state: &super::ServicesState, teb:u64, m:&mut GuestMemory, path:&[u8]) -> Result<u64,ExitReason> {
    let scratch = m.map_heap_allocation(PROCESS_HEAP,path.len()).map_err(|_| LIMIT)?;
    let result = (|| {
        m.write_bytes(scratch,path).map_err(ExitReason::MemoryFault)?;
        super::files::create_file_typed(state,teb,m,scratch,0x80000000,1,0,3,0x80,0,false)
    })();
    m.release_heap_allocation(PROCESS_HEAP,scratch);
    result
}
fn cvii_close(state:&super::ServicesState, handle:u64) {
    let mut objects=state.objects.lock().expect("guest object state");
    if let Some(super::GuestObject::File(file))=objects.handles.remove(&handle) {
        if let Some(ranges)=objects.locks.get_mut(&file.path) {
            ranges.retain(|&(owner,..)|owner!=handle);
            if ranges.is_empty() { objects.locks.remove(&file.path); }
        }
    }
}
fn cvii_output(m:&GuestMemory,f:&Factory,out:u64)->Result<(),ExitReason>{
    output(m,out,f)?;
    if f.files.keys().any(|&p|out<p.saturating_add(CVII_FILE_SPAN as u64) && out.saturating_add(8)>p) {return Err(LIMIT);}
    Ok(())
}
fn cvii_register(registry:&mut ImportRegistry, factory:&Arc<Mutex<Factory>>, state:&Arc<super::ServicesState>) -> [u64;5] {
    let shared=Arc::clone(factory);
    registry.register_with_status(PRIVATE,"FileQueryInterface",ServiceStatus::Partial,move |a,_,m|{
        let mut f=shared.lock().expect("storage factory");
        if !f.files.contains_key(&a.rcx) {return Err(LIMIT);}
        if a.r8==0 {return Ok(E_POINTER);}
        let requested=if a.rdx==0 {None} else {Some(iid(m,a.rdx)?)};
        cvii_output(m,&f,a.r8)?;
        m.write_u64(a.r8,0).map_err(ExitReason::MemoryFault)?;
        if requested.is_none(){return Ok(E_POINTER);}
        if requested!=Some(UNKNOWN) && requested!=Some(CVII_FILE){return Ok(E_NOINTERFACE);}
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.refs=file.refs.checked_add(1).ok_or(LIMIT)?;
        m.write_u64(a.r8,a.rcx).map_err(ExitReason::MemoryFault)?;
        Ok(0)
    });
    let shared=Arc::clone(factory);
    registry.register_with_status(PRIVATE,"FileAddRef",ServiceStatus::Partial,move |a,_,_|{
        let mut f=shared.lock().expect("storage factory");
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.refs=file.refs.checked_add(1).ok_or(LIMIT)?;
        Ok(u64::from(file.refs))
    });
    let shared=Arc::clone(factory); let service=Arc::clone(state);
    registry.register_with_status(PRIVATE,"FileRelease",ServiceStatus::Partial,move |a,_,m|{
        let mut f=shared.lock().expect("storage factory");
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.refs=file.refs.checked_sub(1).ok_or(LIMIT)?;
        let refs=file.refs;
        if refs==0 {
            let file=f.files.remove(&a.rcx).ok_or(LIMIT)?;
            if let Some(h)=file.handle {cvii_close(&service,h);}
            m.release_heap_allocation(PROCESS_HEAP,a.rcx);
        }
        Ok(u64::from(refs))
    });
    let shared=Arc::clone(factory); let service=Arc::clone(state);
    registry.register_with_status(PRIVATE,"FileClose",ServiceStatus::Partial,move |a,_,_|{
        let mut f=shared.lock().expect("storage factory");
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.pinned = None;
        if let Some(h)=file.handle.take(){cvii_close(&service,h);}
        eprintln!("[phoenix-cvii] FileClose object={:#x}",a.rcx);
        Ok(0)
    });
    let shared=Arc::clone(factory); let service=Arc::clone(state);
    registry.register_with_status(PRIVATE,"FileGetHandle",ServiceStatus::Partial,move |a,cpu,m|{
        let f=shared.lock().expect("storage factory");
        let file=f.files.get(&a.rcx).ok_or(LIMIT)?;
        if file.handle.is_none(){return Ok(CVII_HANDLE);}
        let handle=cvii_open(&service,cpu.gs_base,m,&file.path)?;
        eprintln!("[phoenix-cvii] FileGetHandle object={:#x} handle={:#x}",a.rcx,handle);
        Ok(handle)
    });
    ["FileQueryInterface","FileAddRef","FileRelease","FileClose","FileGetHandle"].map(|name|registry.dynamic_trampolines().expose(registry.service_index(PRIVATE,name).expect("file method")))
}
