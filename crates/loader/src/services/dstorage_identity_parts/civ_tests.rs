    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    fn call(reg: &ImportRegistry, m: &mut GuestMemory, dll: &str, symbol: &str,
        rcx: u64, rdx: u64, r8: u64) -> Result<u64, ExitReason> {
        let binding = reg.binding(dll, symbol).expect("registered");
        (binding.handler)(&Win64Args {rcx,rdx,r8,r9:0,rsp:0}, &mut CpuState::new(0,0), m)
    }
    #[test]
    fn cvii_open_file_lifetime() {
        let state=Arc::new(super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0))));
        state.provision_asset_snapshot("sample.rpf",b"authored test bytes").unwrap();
        let mut reg=ImportRegistry::new();
        register_impl(&mut reg,true,Arc::clone(&state));
        let mut m=GuestMemory::new();
        let scratch=m.map_heap_allocation(PROCESS_HEAP,256).unwrap();
        let out=scratch+32;
        m.write_bytes(scratch,&CIV_FACTORY).unwrap();
        assert_eq!(call(&reg,&mut m,DLL,"DStorageGetFactory",scratch,out,0),Ok(0));
        let factory=m.read_u64(out).unwrap();
        m.write_bytes(scratch,&CVII_FILE).unwrap();
        let path:Vec<u8>="G:/sample.rpf\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write_bytes(scratch+64,&path).unwrap();
        let open=reg.binding(PRIVATE,"FactorySlot4").unwrap();
        let args=Win64Args{rcx:factory,rdx:scratch+64,r8:scratch,r9:out,rsp:0};
        assert_eq!((open.handler)(&args,&mut CpuState::new(0,0),&mut m),Ok(0));
        let file=m.read_u64(out).unwrap();
        assert_ne!(file,0);
        let h=call(&reg,&mut m,PRIVATE,"FileGetHandle",file,0,0).unwrap();
        assert_ne!(h,CVII_HANDLE);
        assert!(state.objects.lock().unwrap().handles.contains_key(&h));
        cvii_close(&state,h);
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileAddRef",file,0,0),Ok(2));
        // A file is open but nothing has submitted yet: the staging
        // size (here the zero release) is still resizeable.
        assert_eq!(call(&reg,&mut m,PRIVATE,"SetStagingBufferSize",factory,0,0),Ok(0));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileClose",file,0,0),Ok(0));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileGetHandle",file,0,0),Ok(CVII_HANDLE));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileRelease",file,0,0),Ok(1));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileRelease",file,0,0),Ok(0));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileAddRef",file,0,0),Err(LIMIT));
        m.write_bytes(scratch,&[0xff;16]).unwrap();
        assert_eq!((open.handler)(&args,&mut CpuState::new(0,0),&mut m),Ok(E_NOINTERFACE));
        assert_eq!(m.read_u64(out).unwrap(),0);
    }
    /// DirectStorage file paths anchor like the kernel32/CRT entrances:
    /// rooted, drive-prefixed, relative, `platform:` and `xg:` spellings
    /// of one movie all name the same volume-relative key, while an
    /// unknown scheme, dot segments and doubled separators still refuse.
    #[test]
    fn cvii_path_anchors_movie_spellings_at_the_volume_root() {
        let mut m=GuestMemory::new();
        let scratch=m.map_heap_allocation(PROCESS_HEAP,512).unwrap();
        let write_wide=|m:&mut GuestMemory,text:&str|{
            let units:Vec<u8>=text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
            m.write_bytes(scratch,&units).unwrap();
            scratch
        };
        let decode=|bytes:&[u8]|{
            String::from_utf16(&bytes.chunks_exact(2).map(|c|u16::from_le_bytes([c[0],c[1]])).take_while(|&u|u!=0).collect::<Vec<_>>()).unwrap()
        };
        for (text,key) in [
            ("movies\\intro.bik","movies\\intro.bik"),
            ("\\movies\\intro.bik","movies\\intro.bik"),
            ("G:\\movies\\intro.bik","movies\\intro.bik"),
            ("g:/movies/intro.bik","movies\\intro.bik"),
            ("platform:/movies/intro.bik","movies\\intro.bik"),
            ("PLATFORM:\\MOVIES\\INTRO.BIK","movies\\intro.bik"),
            ("xg:/movies/intro.bik","movies\\intro.bik"),
            ("c:movies\\intro.bik","movies\\intro.bik"),
            ("movies.rpf","movies.rpf"),
            ("G:/sample.rpf","sample.rpf"),
        ] {
            let at=write_wide(&mut m,text);
            let got=cvii_path(&m,at).unwrap().unwrap_or_else(||panic!("{text} refused"));
            assert_eq!(decode(&got),format!("c:\\{key}"),"{text}");
        }
        for text in ["platformx:/movies/intro.bik","movies\\..\\intro.bik","\\\\movies\\intro.bik","","movies\\\\intro.bik"] {
            let at=write_wide(&mut m,text);
            assert_eq!(cvii_path(&m,at).unwrap(),None,"{text}");
        }
    }
    #[test]
    fn civ_staging_clamps_nonzero_sizes() {
        let mut f = Factory::default();
        assert_eq!(civ_staging(&mut f, CIV_DEFAULT as u32),0);
        assert_eq!(f.staging_size,CIV_DEFAULT);
        assert_eq!(civ_staging(&mut f, 1), 0);
        assert_eq!(f.staging_size,16*CIV_MIB);
        assert_eq!(civ_staging(&mut f, (17*CIV_MIB+3) as u32),0);
        assert_eq!(f.staging_size,17*CIV_MIB+3);
        assert_eq!(civ_staging(&mut f, (16*CIV_MIB) as u32),0);
        assert_eq!(f.staging_size,16*CIV_MIB);
        assert_eq!(civ_staging(&mut f,0),0);
        assert_eq!(f.staging_size,0);
    }
    #[test]
    fn civ_staging_allowed_with_open_file_until_first_submit_latches() {
        let mut f = Factory::default();
        // An open file alone must not lock the staging size: the
        // guest prologue opens files before sizing staging.
        f.files.insert(0x1000, CviiFile { refs: 1, handle: None, path: Vec::new(), pinned: None });
        assert!(!f.storage_batch.has_submitted());
        assert_eq!(civ_staging(&mut f, (32 * CIV_MIB) as u32), 0);
        assert_eq!(f.staging_size, 32 * CIV_MIB);
        assert_eq!(f.storage_batch.staging_budget(), 32 * CIV_MIB as u64);
        // The first submit latches the size: every later resize is
        // refused and leaves size and budget untouched.
        f.storage_batch.note_guest_submit();
        assert!(f.storage_batch.has_submitted());
        assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), CIV_INVALIDARG);
        assert_eq!(civ_staging(&mut f, 0), CIV_INVALIDARG);
        assert_eq!(f.staging_size, 32 * CIV_MIB);
        assert_eq!(f.storage_batch.staging_budget(), 32 * CIV_MIB as u64);
    }
    #[test]
    fn civ_factory_identity_and_vtable() {
        for enabled in [false,true] {
            let mut reg = ImportRegistry::new();
            register_impl(&mut reg,enabled,Arc::new(super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)))));
            let mut m = GuestMemory::new();
            let scratch = m.map_heap_allocation(PROCESS_HEAP,64).unwrap();
            m.write_bytes(scratch,&CIV_FACTORY).unwrap();
            let out=scratch+32;
            let hr=call(&reg,&mut m,DLL,"DStorageGetFactory",scratch,out,0).unwrap();
            if !enabled { assert_eq!(hr,E_NOINTERFACE); assert_eq!(m.read_u64(out).unwrap(),0); continue; }
            assert_eq!(hr,0);
            let object=m.read_u64(out).unwrap();
            let table=m.read_u64(object).unwrap();
            for slot in 0..9 { assert_ne!(m.read_u64(table+slot*8).unwrap(),0); }
            assert_eq!(call(&reg,&mut m,PRIVATE,"SetStagingBufferSize",object,CIV_DEFAULT as u64,0),Ok(0));
            assert_eq!(call(&reg,&mut m,PRIVATE,"FactorySlot3",object,0,0),Err(LIMIT));
            assert_eq!(call(&reg,&mut m,PRIVATE,"StorageQueryInterface",object,scratch,out),Ok(0));
            assert_eq!(m.read_u64(out).unwrap(),object);
            m.write_bytes(scratch,&[0xff;16]).unwrap();
            assert_eq!(call(&reg,&mut m,DLL,"DStorageGetFactory",scratch,out,0),Ok(E_NOINTERFACE));
            assert_eq!(m.read_u64(out).unwrap(),0);
            assert_eq!(call(&reg,&mut m,PRIVATE,"StorageRelease",object,0,0),Ok(1));
            assert_eq!(call(&reg,&mut m,PRIVATE,"StorageRelease",object,0,0),Ok(0));
            assert_eq!(call(&reg,&mut m,PRIVATE,"SetStagingBufferSize",object,0,0),Err(LIMIT));
        }
    }
