#[cfg(test)]
mod phoenix_delay_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    #[test]
    fn resident_delay_thunk_resolves_without_rewriting_lookup_table() {
        let mut registry=ImportRegistry::new();
        let state=Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        super::super::register_standard_services(&mut registry,state);
        let base=0x150000000;
        let mut m=GuestMemory::new();
        m.map_region(base,4096,MemoryPermissions::READ_WRITE).unwrap();
        m.main_image=Some(MainImage{base,size:4096,entry_point:base});
        let desc=base+0x100;
        for (i,word) in [1u32,0x200,0x300,0x320,0x340,0,0,0].into_iter().enumerate(){
            m.write_u32(desc+i as u64*4,word).unwrap();
        }
        m.write_bytes(base+0x200,b"kernel32.dll\0").unwrap();
        m.write_bytes(base+0x382,b"GetCurrentProcessId\0").unwrap();
        m.write_u64(base+0x340,0x380).unwrap();
        let catalog=registry.module_catalog.get().unwrap();
        let trampolines=registry.dynamic_trampolines();
        let target=phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap().unwrap();
        assert_ne!(target,0);
        assert_eq!(m.read_u64(base+0x300).unwrap(),MODULE_BASE);
        assert_eq!(m.read_u64(base+0x320).unwrap(),target);
        assert_eq!(m.read_u64(base+0x340).unwrap(),0x380);
        assert_eq!(phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x328).unwrap(),None);
    }
}


#[cfg(test)]
mod phoenix_shell_delay_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn cold_shell_export_binds_and_missing_export_does_not_publish() {
        let mut registry=ImportRegistry::new();
        let state=Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        super::super::register_standard_services(&mut registry,state);
        let base=0x150000000;
        let mut m=GuestMemory::new();
        m.map_region(base,4096,MemoryPermissions::READ_WRITE).unwrap();
        m.main_image=Some(MainImage{base,size:4096,entry_point:base});
        let desc=base+0x100;
        for (i,word) in [1u32,0x200,0x300,0x320,0x340,0,0,0].into_iter().enumerate(){
            m.write_u32(desc+i as u64*4,word).unwrap();
        }
        m.write_bytes(base+0x200,b"SHELL32.dll\0").unwrap();
        m.write_bytes(base+0x382,b"NonexistentExport\0").unwrap();
        m.write_u64(base+0x340,0x380).unwrap();
        m.write_u64(base+0x320,0x1234).unwrap();
        let catalog=registry.module_catalog.get().unwrap();
        let trampolines=registry.dynamic_trampolines();
        assert_eq!(catalog.loaded(&m,base+0x200,false).unwrap(),None);
        assert_eq!(phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap(),None);
        assert_eq!(m.read_u64(base+0x300).unwrap(),0);
        assert_eq!(m.read_u64(base+0x320).unwrap(),0x1234);
        assert_eq!(catalog.loaded(&m,base+0x200,false).unwrap(),None);
        m.write_bytes(base+0x382,b"ShellExecuteW\0").unwrap();
        let target=phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap().unwrap();
        assert_eq!(catalog.loaded(&m,base+0x200,false).unwrap(),Some(PHOENIX_SHELL32_HANDLE));
        assert_eq!(m.read_u64(base+0x300).unwrap(),PHOENIX_SHELL32_HANDLE);
        assert_eq!(m.read_u64(base+0x320).unwrap(),target);
        assert_eq!(m.read_u64(base+0x340).unwrap(),0x380);
        assert_eq!(phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap(),Some(target));
        assert_eq!(catalog.references.lock().unwrap().counts.get(&PHOENIX_SHELL32_HANDLE),Some(&1));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch02_module_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn phoenix_xvii_batch02_module_name_fault_does_not_write_prefix() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.set_program_arguments(&["c:\\probe.exe"]).unwrap();
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, state.clone());
        let modules = ModuleServiceContext::new(&registry);
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_bytes(0x10ffc, &[0x5a; 4]).unwrap();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(module_file_name(&mut ctx, &modules, 0, 0x10ffc, 64, false), Ok(0));
        let mut bytes = [0; 4];
        ctx.memory.read_bytes(0x10ffc, &mut bytes).unwrap();
        assert_eq!(bytes, [0x5a; 4]);
    }
}


#[cfg(test)]
mod phoenix_xvii_batch06_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn setup() -> (Arc<ServicesState>, ImportRegistry, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, state.clone());
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        registry.module_catalog.register_dynamic_module(DynamicModuleRegistration {
            name: "metadata-probe.dll".to_owned(), base: 0x20000, size: 4096,
            exports: None, detach: None, batch_members: Vec::new(),
        }).unwrap();
        memory.write_u16(0x20000, 0x5a4d).unwrap();
        memory.write_u32(0x2003c, 0x80).unwrap();
        memory.write_u32(0x20080, 0x0000_4550).unwrap();
        memory.write_u16(0x20084, 0x8664).unwrap();
        memory.write_u16(0x20094, 0xf0).unwrap();
        memory.write_u16(0x20098, 0x20b).unwrap();
        memory.write_u32(0x200a8, 0x300).unwrap();
        memory.write_u32(0x200d0, 4096).unwrap();
        (state, registry, memory)
    }

    #[test]
    fn phoenix_xvii_batch06_dynamic_module_metadata() {
        let (state, registry, mut memory) = setup();
        let modules = ModuleServiceContext::new(&registry);
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(true));
        assert_eq!(ctx.memory.read_u64(0x10000), Ok(0x20000));
        assert_eq!(ctx.memory.read_u32(0x10008), Ok(4096));
        assert_eq!(ctx.memory.read_u64(0x10010), Ok(0x20300));
        ctx.memory.write_u32(0x200a8, 0).unwrap();
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(true));
        assert_eq!(ctx.memory.read_u64(0x10010), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch06_rejects_invalid_metadata_without_output() {
        let (state, registry, mut memory) = setup();
        let modules = ModuleServiceContext::new(&registry);
        memory.write_bytes(0x10000, &[0x5a;24]).unwrap();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x21000, 0x10000, 24), Ok(false));
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 23), Ok(false));
        ctx.memory.write_u32(0x200a8, 4096).unwrap();
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(false));
        ctx.memory.write_u32(0x200a8, 0x300).unwrap();
        ctx.memory.write_u32(0x200d0, 8192).unwrap();
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(false));
        let mut bytes = [0;24];
        ctx.memory.read_bytes(0x10000, &mut bytes).unwrap();
        assert_eq!(bytes, [0x5a;24]);
    }
}
