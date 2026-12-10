pub(super) fn register_phoenix_search(registry:&mut crate::imports::ImportRegistry,state:&std::sync::Arc<ServicesState>){
    use crate::imports::ServiceStatus;
    let st=std::sync::Arc::clone(state);
    registry.register_with_status("api-ms-win-core-processenvironment-l1-1-0.dll","SearchPathW",ServiceStatus::Partial,move |a,c,m|{
        let buffer=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        let part=a.get(5,m).map_err(ExitReason::MemoryFault)?;
        let Some(mut name)=read_guest_path(m,a.rdx).map_err(ExitReason::MemoryFault)? else{return st.fail(c.gs_base,87,0);};
        if !name.rsplit('\\').next().unwrap_or("").contains('.') && a.r8!=0 {
            let Some(ext)=read_guest_path(m,a.r8).map_err(ExitReason::MemoryFault)? else{return st.fail(c.gs_base,87,0);};
            if !ext.starts_with('.')||ext.contains('\\'){return st.fail(c.gs_base,87,0);}
            name.push_str(&ext);
        }
        let candidates=if name.contains('\\')||name.contains(':'){vec![name]}else{
            if a.rcx==0 {return Err(ExitReason::IllegalInstruction(0xfe));}
            let Some(dirs)=read_guest_path(m,a.rcx).map_err(ExitReason::MemoryFault)? else{return st.fail(c.gs_base,87,0);};
            dirs.split(';').map(|d|if d.is_empty(){name.clone()}else{format!("{}\\{}",d.trim_end_matches('\\'),name)}).collect()
        };
        let mut found=None;
        for p in candidates {
            if let Some(key)=resolve_bare_path(&st,&p){
                let objects=st.objects.lock().expect("guest object state");
                if let Some(resolved)=objects.drive_follow(&key,true){
                    if matches!(objects.drive_entry(&resolved),DriveEntry::File){found=Some(key);break;}
                }
            }
        }
        let Some(key)=found else{return st.fail(c.gs_base,2,0);};
        let path=format!("c:\\{key}");
        let units:Vec<u16>=path.encode_utf16().collect();
        let size=units.len() as u64;
        if a.r9<=size {return Ok(size+1);}
        if buffer==0{return st.fail(c.gs_base,87,0);}
        let mut bytes=Vec::with_capacity((units.len()+1)*2);
        for v in units.iter().copied().chain([0]){bytes.extend(v.to_le_bytes());}
        m.validate_access(buffer,bytes.len(),"write").map_err(ExitReason::MemoryFault)?;
        if part!=0{m.validate_access(part,8,"write").map_err(ExitReason::MemoryFault)?;}
        m.write_bytes(buffer,&bytes).map_err(ExitReason::MemoryFault)?;
        if part!=0{
            let index=units.iter().rposition(|u|*u==92).map_or(0,|i|i+1);
            m.write_u64(part,buffer+2*index as u64).map_err(ExitReason::MemoryFault)?;
        }
        Ok(size)
    });
}


#[cfg(test)]
mod phoenix_cviii_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;

    #[test]
    fn cviii_aligned_reads_and_rejections() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE).unwrap();
        let bytes: Vec<u8> = (0..8880).map(|i| (i % 251) as u8).collect();
        state.provision_fixture_data("authored.txt", &bytes).unwrap();
        let name: Vec<u8> = "C:\\authored.txt\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        mem.write_bytes(0x1000, &name).unwrap();
        let ordinary = create_file_typed(&state, 0, &mut mem, 0x1000, READ, 1, 0, 3, 0, 0, false).unwrap();
        assert_ne!(ordinary, INVALID_HANDLE);
        let h = create_file_typed(&state, 0, &mut mem, 0x1000, READ, 1, 0, 3, CVIII_NO_BUFFERING, 0, false).unwrap();
        assert_ne!(h, INVALID_HANDLE);
        assert_ne!(h, ordinary);
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2001, 4096, 0x1100, 0, false), Ok(0));
        assert_eq!(state.last_error(0), ERROR_INVALID_PARAMETER);
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4095, 0x1100, 0, false), Ok(0));
        assert_eq!(set_file_pointer_ex_typed(&state, &mut mem, 0, h, 1, 0, 0), Ok(0));
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, 0, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 4096);
        let mut actual = vec![0; 4096];
        mem.read_bytes(0x2000, &mut actual).unwrap();
        assert_eq!(&actual[..], &bytes[..4096]);
        assert_eq!(set_file_pointer_ex_typed(&state, &mut mem, 0, h, 8192, 0, 0), Ok(1));
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, 0, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 688);
        assert_eq!(create_file_typed(&state, 0, &mut mem, 0x1000, WRITE, 1, 0, 3, CVIII_NO_BUFFERING, 0, false), Ok(INVALID_HANDLE));
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, ordinary, 0x2001, 7, 0x1100, 0, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 7);
    }
}


#[cfg(test)]
mod phoenix_cxi_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;

    #[test]
    fn cxi_synchronous_offset_reads_and_eof() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE).unwrap();
        let bytes: Vec<u8> = (0..8880).map(|i| (i % 251) as u8).collect();
        state.provision_fixture_data("authored.txt", &bytes).unwrap();
        let name: Vec<u8> = "C:\\authored.txt\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        mem.write_bytes(0x1000, &name).unwrap();
        let h = create_file_typed(&state, 0, &mut mem, 0x1000, READ, 1, 0, 3, CVIII_NO_BUFFERING, 0, false).unwrap();
        assert_ne!(h, INVALID_HANDLE);
        let ov = 0x1200;
        mem.write_bytes(ov, &[0;32]).unwrap();
        mem.write_u64(ov + 16, 4096).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 4096);
        assert_eq!(mem.read_u64(ov+8).unwrap(), 4096);
        assert_eq!(mem.read_u64(ov+16).unwrap(), 8192);
        let mut actual = vec![0;4096];
        mem.read_bytes(0x2000, &mut actual).unwrap();
        assert_eq!(&actual[..], &bytes[4096..8192]);
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 688);
        assert_eq!(mem.read_u64(ov+16).unwrap(), 8880);
        mem.write_u64(ov+16, 12288).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(0));
        assert_eq!(state.last_error(0), 38);
        assert_eq!(mem.read_u32(0x1100).unwrap(), 0);
        mem.write_u64(ov+16, 1).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(0));
        assert_eq!(state.last_error(0), ERROR_INVALID_PARAMETER);
        // Eventful operations remain outside the immediate contract.
        mem.write_u64(ov+16, 0).unwrap();
        mem.write_u64(ov+24, 1).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(0));
        assert_eq!(state.last_error(0), ERROR_NOT_SUPPORTED);
    }
}


#[cfg(test)]
mod phoenix_cxiii_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn cxiii_sparse_host_archive_reads_above_4gib() {
        let path = std::env::temp_dir().join(format!("xenora-cxiii-{}-{}.rpf", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }
        let mut host = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
        let _cleanup = Cleanup(path.clone());
        let offset = 0x1_0000_0000u64;
        host.write_all(&[0x5a;4096]).unwrap();
        host.seek(SeekFrom::Start(offset)).unwrap();
        host.write_all(&[0xa7;4096]).unwrap();
        host.write_all(&[0x36;37]).unwrap();
        drop(host);
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.provision_asset_stream("Large.rpf", std::fs::File::open(&path).unwrap()).unwrap();
        assert!(state.provision_asset_stream("LARGE.RPF", std::fs::File::open(&path).unwrap()).is_err());
        assert!(state.provision_asset_stream("../bad.rpf", std::fs::File::open(&path).unwrap()).is_err());
        {
            let mut objects = state.objects.lock().unwrap();
            assert_eq!(objects.drive_file_len("large.rpf"), Some(offset+4096+37));
            assert_eq!(objects.drive_used_bytes(), 0);
            assert!(objects.drive_file_arc("large.rpf").is_none());
            assert!(!objects.drive_chmod("large.rpf", false));
            assert_eq!(objects.drive_write("large.rpf", 0, b"bad"), Some(false));
            assert!(!objects.drive_remove("large.rpf"));
            assert!(!objects.drive_truncate("large.rpf"));
        }
        let mut mem=GuestMemory::new();
        mem.map_region(0x1000,0x4000,MemoryPermissions::READ_WRITE).unwrap();
        let name: Vec<u8> = "C:\\large.rpf\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        mem.write_bytes(0x1000,&name).unwrap();
        assert_eq!(create_file_typed(&state,0,&mut mem,0x1000,WRITE,1,0,3,0,0,false),Ok(INVALID_HANDLE));
        let h=create_file_typed(&state,0,&mut mem,0x1000,READ,1,0,3,CVIII_NO_BUFFERING,0,false).unwrap();
        assert_ne!(h,INVALID_HANDLE);
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,0,false),Ok(1));
        assert_eq!(mem.read_u8(0x2000).unwrap(),0x5a);
        let ov=0x1200;
        mem.write_bytes(ov,&[0;32]).unwrap();
        mem.write_u64(ov+16,offset).unwrap();
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,ov,false),Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(),4096);
        assert_eq!(mem.read_u8(0x2000).unwrap(),0xa7);
        assert_eq!(mem.read_u8(0x2fff).unwrap(),0xa7);
        assert_eq!(mem.read_u64(ov+16).unwrap(),offset+4096);
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,ov,false),Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(),37);
        assert_eq!(mem.read_u8(0x2000).unwrap(),0x36);
        assert_eq!(std::fs::metadata(&path).unwrap().len(),offset+4096+37);
        // A host read failure is never reported as a zero-filled success.
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
        mem.write_u64(ov+16,offset).unwrap();
        mem.write_u8(0x2000,0x99).unwrap();
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,ov,false),Ok(0));
        assert_eq!(state.last_error(0),30);
        assert_eq!(mem.read_u32(0x1100).unwrap(),0);
        assert_eq!(mem.read_u8(0x2000).unwrap(),0x99);
    }
}
