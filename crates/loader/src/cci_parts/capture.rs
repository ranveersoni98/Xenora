fn phoenix_v161_capture_code(code:&[u8],stage:&str,kind:&str){
    use std::sync::atomic::{AtomicUsize,Ordering};
    use std::io::Write;
    static COUNT:AtomicUsize=AtomicUsize::new(0);
    let Some(dir)=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR") else{return;};
    if code.is_empty()||code.len()>1024*1024{return;}
    let n=COUNT.fetch_add(1,Ordering::Relaxed);if n>=128{return;}
    // Stage and kind are fixed labels supplied by the native ingestion path.
    let path=std::path::PathBuf::from(dir).join(format!("phoenix-{}-{n:03}-{stage}-{kind}.rdna",std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&path){
        Ok(mut f)=>if let Err(e)=f.write_all(code){drop(f);let _=std::fs::remove_file(&path);eprintln!("[PHOENIX-V161-CAPTURE] write error: {e}");}else{eprintln!("[PHOENIX-V161-CAPTURE] {} bytes={}",path.display(),code.len());},
        Err(e)=>eprintln!("[PHOENIX-V161-CAPTURE] open error: {e}"),
    }
}
// PHOENIX_V70_SLOT86_CAPTURE: the V42 numeric admission path bypasses the
// V8 probe, so the graphics shaders that actually reach Slot86 pipeline
// creation were never captured. Record each distinct numeric program (code
// bytes plus its record census) at admission time, behind the same opt-in
// capture directory. Local diagnostic only; never committed to Git.
pub fn phoenix_v70_capture_slot86(code:&[u8],stage:&str,record:&NativeRecordCensus){
    use std::sync::atomic::{AtomicUsize,Ordering};
    use std::io::Write;
    let Some(dir)=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR") else{return;};
    if code.is_empty()||code.len()>1024*1024{return;}
    static COUNT:AtomicUsize=AtomicUsize::new(0);
    static SEEN:std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>>=std::sync::OnceLock::new();
    use std::hash::{Hash,Hasher};
    let mut h=std::hash::DefaultHasher::new();stage.hash(&mut h);code.hash(&mut h);let key=h.finish();
    let Ok(mut seen)=SEEN.get_or_init(||std::sync::Mutex::new(std::collections::HashSet::new())).lock() else{return;};
    if seen.contains(&key){return;}
    let max=std::env::var_os("XENORA_PHOENIX_CAPTURE_MAX").and_then(|v|v.to_str().and_then(|s|s.parse::<usize>().ok())).unwrap_or(512);
    let n=COUNT.fetch_add(1,Ordering::Relaxed);if n>=max{return;}
    seen.insert(key);
    drop(seen);
    let base=std::path::PathBuf::from(dir).join(format!("phoenix-{}-{n:03}-{stage}-slot86",std::process::id()));
    let mut bin=base.clone();bin.set_extension("rdna");
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&bin){
        Ok(mut f)=>if let Err(e)=f.write_all(code){drop(f);let _=std::fs::remove_file(&bin);eprintln!("[PHOENIX-V70-CAPTURE] write error: {e}");},
        Err(e)=>{eprintln!("[PHOENIX-V70-CAPTURE] open error: {e}");return;}
    }
    let mut txt=base.clone();txt.set_extension("txt");
    if let Ok(mut f)=std::fs::OpenOptions::new().write(true).create_new(true).open(&txt){
        let _=writeln!(f,"stage={stage} hash={key:#x} bytes={} wave32={} vgprs={} roots={:?} used={:?}",code.len(),record.wave32,record.vgprs,record.roots,record.used);
    }
    eprintln!("[PHOENIX-V70-CAPTURE] {} bytes={} hash={key:#x}",bin.display(),code.len());
}

#[cfg(test)]
#[test]
#[ignore="explicit local shader corpus required"]
fn phoenix_v161_replay_shader_corpus(){
    let dir=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR").expect("set XENORA_PHOENIX_CAPTURE_DIR");
    let mut paths=Vec::new();
    for entry in std::fs::read_dir(dir).expect("read capture dir"){
        let e=entry.expect("capture entry");if e.file_type().expect("entry type").is_file()&&e.path().extension().is_some_and(|x|x=="rdna"){
            assert!(paths.len()<128,"too many corpus files; use a fresh directory per run");paths.push(e.path());
        }
    }
    paths.sort();assert!(!paths.is_empty(),"empty corpus");
    let mut passed=0;let mut failed=0;
    for path in &paths {
        let size=std::fs::metadata(path).expect("shader metadata").len();assert!((1..=1024*1024).contains(&size));
        let code=std::fs::read(path).expect("shader read");
        match xenora_shader::phoenix_v8_native_decode_census(&code){
            Ok((n,b))=>{passed+=1;println!("PASS {} instructions={n} branches={b}",path.display());},
            Err(e)=>{failed+=1;println!("FAIL {} {e:?}",path.display());if let xenora_shader::CompileError::Decode(ref d)=e{
                let end=d.offset.saturating_add(16).min(code.len());if let Some(window)=code.get(d.offset..end){let words:Vec<_>=window.chunks_exact(4).map(|b|u32::from_le_bytes(b.try_into().unwrap())).collect();println!("[PHOENIX-V161-OPCODE] offset={} words={words:08x?}",d.offset);}
            }},
        }
    }
    println!("CORPUS decoded={passed} failed={failed} total={}",paths.len());
    if let Ok(expected)=std::env::var("XENORA_PHOENIX_EXPECT_SHADERS"){assert_eq!(paths.len(),expected.parse::<usize>().expect("expected count"));}
    assert_eq!(failed,0,"native corpus has unresolved forms");
}
