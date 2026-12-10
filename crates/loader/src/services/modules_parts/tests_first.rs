
    #[test]
    fn phoenix_public_rtl_disown_is_nonmutating_and_discoverable() {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_bytes(0x10000, b"ntdll.dll\0").unwrap();
        memory.write_bytes(0x10100, b"RtlDisownModuleHeapAllocation\0").unwrap();
        memory.write_u64(0x10200, 0x1122334455667788).unwrap();
        let handle = call_service(&registry, &mut memory, "GetModuleHandleA", 0x10000, 0, 0);
        assert_ne!(handle, 0, "existing ntdll identity must be discoverable");
        let address = call_service(&registry, &mut memory, "GetProcAddress", handle, 0x10100, 0);
        assert_ne!(address, 0, "documented API must resolve dynamically");
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0);
        cpu.set(Register::Rdx, 0x10200);
        let service = registry.resolve("ntdll.dll", &ImportName::Name("RtlDisownModuleHeapAllocation".to_owned())).unwrap();
        assert_eq!((service.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(0x10200), Ok(0x1122334455667788));
    }

    #[test]
    fn runtime_tls_templates_enter_and_leave_the_replication_list() {
        let state = crate::services::ServicesState::new(Arc::new(MockClock::new(0)));
        let package_template = crate::module_tls::StaticTlsTemplate {
            tls_index: 0,
            template_start: 0x1800,
            template_len: 4,
            total_size: 8,
            owner_base: 0,
        };
        state.set_static_tls_templates(vec![package_template]);
        let runtime_template = crate::module_tls::StaticTlsTemplate {
            tls_index: 1,
            template_start: 0x2800,
            template_len: 4,
            total_size: 8,
            owner_base: 0x180_0000_0000,
        };
        state.append_static_tls_templates(vec![runtime_template]);
        // Both templates replicate: a worker created now initializes the
        // runtime module's static TLS as well as the package's.
        let templates = state.static_tls_templates();
        assert_eq!(templates.len(), 2);
        assert!(templates.iter().any(|t| t.owner_base == 0x180_0000_0000));
        // Unloading the module withdraws exactly its own templates; the
        // initial package template (owner zero) is process-permanent.
        state.remove_static_tls_templates_for(0x180_0000_0000);
        let templates = state.static_tls_templates();
        assert_eq!(templates.len(), 1);
        assert!(templates.iter().all(|t| t.owner_base == 0));
        // Removing a zero owner is a no-op by construction.
        state.remove_static_tls_templates_for(0);
        assert_eq!(state.static_tls_templates().len(), 1);
    }

    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::module_graph::{ModuleGraph, PackageModule};
    use crate::services::{MockClock, register_standard_services};

    const OPTIONAL: usize = 0x98;
    const CODE_RVA: u32 = 0x1000;
    const DATA_RVA: u32 = 0x2000;
    const DATA_RAW: usize = 0x400;
    const DATA_LEN: usize = 0x4000;
    const EXPORT_RVA: u32 = DATA_RVA;
    const EXPORT_LEN: u32 = 0x1000;
    const EXPORT_END: u32 = EXPORT_RVA + EXPORT_LEN;
    const EAT_RVA: u32 = EXPORT_RVA + 0x100;
    const NPT_RVA: u32 = EXPORT_RVA + 0x200;
    const EOT_RVA: u32 = EXPORT_RVA + 0x280;
    const EXPORT_STRINGS: u32 = EXPORT_RVA + 0x300;

    enum Target {
        Export,
        Forward(&'static str),
    }

    struct ExportSlot {
        target: Target,
        names: &'static [&'static str],
    }

    struct ExportSpec<'a> {
        module_name: &'static str,
        slots: &'a [ExportSlot],
    }

    const fn slot(target: Target, names: &'static [&'static str]) -> ExportSlot {
        ExportSlot { target, names }
    }

    fn put(pe: &mut [u8], at: usize, bytes: &[u8]) {
        pe[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn put16(pe: &mut [u8], at: usize, value: u16) {
        put(pe, at, &value.to_le_bytes());
    }

    fn put32(pe: &mut [u8], at: usize, value: u32) {
        put(pe, at, &value.to_le_bytes());
    }

    fn data_offset(rva: u32) -> usize {
        DATA_RAW + (rva - DATA_RVA) as usize
    }

    fn put32_rva(pe: &mut [u8], rva: u32, value: u32) {
        put32(pe, data_offset(rva), value);
    }

    fn allocate(cursor: &mut u32, len: usize) -> u32 {
        let start = *cursor;
        let next = start + u32::try_from(len).unwrap();
        *cursor = next.next_multiple_of(8);
        assert!(*cursor <= EXPORT_END);
        start
    }

    fn write_string(pe: &mut [u8], cursor: &mut u32, text: &str) -> u32 {
        let rva = allocate(cursor, text.len() + 1);
        put(pe, data_offset(rva), text.as_bytes());
        rva
    }

    fn write_exports(pe: &mut [u8], exports: &ExportSpec<'_>) {
        put32(pe, OPTIONAL + 112, EXPORT_RVA);
        put32(pe, OPTIONAL + 116, EXPORT_LEN);
        let mut cursor = EXPORT_STRINGS;
        let module = write_string(pe, &mut cursor, exports.module_name);
        let mut named = Vec::new();
        for (index, export_slot) in exports.slots.iter().enumerate() {
            for name in export_slot.names {
                named.push((*name, index));
            }
        }
        named.sort();
        for (position, (name, index)) in named.iter().enumerate() {
            let name_rva = write_string(pe, &mut cursor, name);
            put32_rva(pe, NPT_RVA + 4 * position as u32, name_rva);
            put16(
                pe,
                data_offset(EOT_RVA) + 2 * position,
                u16::try_from(*index).unwrap(),
            );
        }
        for (index, export_slot) in exports.slots.iter().enumerate() {
            let value = match export_slot.target {
                Target::Export => CODE_RVA + 4 * index as u32,
                Target::Forward(text) => write_string(pe, &mut cursor, text),
            };
            put32_rva(pe, EAT_RVA + 4 * index as u32, value);
        }
        let name_count = named.len() as u32;
        put32_rva(pe, EXPORT_RVA + 12, module);
        put32_rva(pe, EXPORT_RVA + 16, 1);
        put32_rva(pe, EXPORT_RVA + 20, exports.slots.len() as u32);
        put32_rva(pe, EXPORT_RVA + 24, name_count);
        put32_rva(pe, EXPORT_RVA + 28, EAT_RVA);
        put32_rva(pe, EXPORT_RVA + 32, NPT_RVA);
        put32_rva(pe, EXPORT_RVA + 36, EOT_RVA);
    }

    /// Build an original byte-built synthetic PE32+ DLL fixture. It is only
    /// export inventory input for this test; no fixture code is executed.
    fn build_exports_image(exports: &ExportSpec<'_>) -> Vec<u8> {
        let mut pe = vec![0; DATA_RAW + DATA_LEN];
        put(&mut pe, 0, b"MZ");
        put32(&mut pe, 0x3c, 0x80);
        put(&mut pe, 0x80, b"PE\0\0");
        put16(&mut pe, 0x84, 0x8664);
        put16(&mut pe, 0x86, 2);
        put16(&mut pe, 0x94, 240);
        put16(&mut pe, 0x96, 0x2000);
        put16(&mut pe, OPTIONAL, 0x20b);
        put32(&mut pe, OPTIONAL + 32, 0x1000);
        put32(&mut pe, OPTIONAL + 36, 0x200);
        put32(&mut pe, OPTIONAL + 56, DATA_RVA + DATA_LEN as u32);
        put32(&mut pe, OPTIONAL + 60, 0x200);
        put32(&mut pe, OPTIONAL + 108, 16);
        for (index, (name, rva, raw, len, flags)) in [
            (b".text", CODE_RVA, 0x200usize, 0x200usize, 0x6000_0020u32),
            (b".data", DATA_RVA, DATA_RAW, DATA_LEN, 0xc000_0040u32),
        ]
        .into_iter()
        .enumerate()
        {
            let section = OPTIONAL + 240 + 40 * index;
            put(&mut pe, section, name);
            put32(&mut pe, section + 8, len as u32);
            put32(&mut pe, section + 12, rva);
            put32(&mut pe, section + 16, len as u32);
            put32(&mut pe, section + 20, raw as u32);
            put32(&mut pe, section + 36, flags);
        }
        write_exports(&mut pe, exports);
        pe
    }

    fn parsed_exports(file_name: &str, bytes: &[u8]) -> ExportTable {
        let package = [PackageModule { file_name, bytes }];
        let graph = ModuleGraph::build(&package).unwrap();
        assert!(graph.inspection_is_complete());
        graph.modules()[0].exports.clone().unwrap()
    }

    fn call_service(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        symbol: &str,
        rcx: u64,
        rdx: u64,
        r8: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, rcx);
        cpu.set(Register::Rdx, rdx);
        cpu.set(Register::R8, r8);
        let service = registry
            .resolve(LOADER_API, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    // `FreeLibrary` is a callback task now: its start closure answers every
    // path these tests exercise immediately, because none of them unloads a
    // module that registered detach initializers.
    fn free_library_service(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        handle: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, handle);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name("FreeLibrary".to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10F00,
            )
            .unwrap()
        {
            crate::imports::CallbackStart::Return(value) => value,
            crate::imports::CallbackStart::Call { .. } => {
                panic!("test modules never register detach initializers")
            }
        }
    }

    fn call_rtl_service(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        symbol: &str,
        rcx: u64,
        rdx: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, rcx);
        cpu.set(Register::Rdx, rdx);
        let service = registry
            .resolve(RTL_SUPPORT_APIS[0], &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }


    #[test]
    fn phoenix214_dynamic_load_binds_late_service() {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        let module = "api-ms-win-core-com-l1-1-0.dll";
        let symbol = "CoGetCallContext";
        let index = registry.service_index(module, symbol).expect("late standard service");
        let mut bytes = build_exports_image(&ExportSpec {
            module_name: "phoenix214_fixture.dll",
            slots: &[slot(Target::Export, &["Example"])],
        });
        let preferred = crate::module_runtime::RUNTIME_MODULE_ARENA.base;
        put(&mut bytes, OPTIONAL + 24, &preferred.to_le_bytes());
        // Original PE32+ import descriptor and one named 64-bit thunk.
        // Keep them outside the export directory; no initializer is needed.
        const DESC: u32 = 0x3200;
        const DLL: u32 = 0x3240;
        const LOOKUP: u32 = 0x3280;
        const IAT: u32 = 0x32a0;
        const NAME: u32 = 0x32c0;
        put32(&mut bytes, OPTIONAL + 120, DESC);
        put32(&mut bytes, OPTIONAL + 124, 40);
        put32_rva(&mut bytes, DESC, LOOKUP);
        put32_rva(&mut bytes, DESC + 12, DLL);
        put32_rva(&mut bytes, DESC + 16, IAT);
        put(&mut bytes, data_offset(DLL), module.as_bytes());
        put(&mut bytes, data_offset(NAME) + 2, symbol.as_bytes());
        put(&mut bytes, data_offset(LOOKUP), &u64::from(NAME).to_le_bytes());
        put(&mut bytes, data_offset(IAT), &u64::from(NAME).to_le_bytes());
        let mut store = crate::module_store::ProvisionedModuleStore::new();
        store.insert("phoenix214_fixture.dll", bytes, &registry).unwrap();
        state.set_provisioned_modules(store);
        let mut memory = GuestMemory::new();
        memory.map_region(0, 0x1000, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x10000, 0x3000, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_u64(crate::startup::TEB_TLS_POINTER, 0x12000).unwrap();
        memory.write_bytes(0x10000, b"phoenix214_fixture.dll\0").unwrap();
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0x10000);
        let result = registry.start_callback_task(
            LOADER_API,
            &ImportName::Name("LoadLibraryExA".to_owned()),
            &Win64Args::new(&cpu),
            cpu.gs_base,
            &mut memory,
            0x10f00,
        ).unwrap();
        let CallbackStart::Return(base) = result else {
            panic!("fixture has no initializer");
        };
        assert_ne!(base, 0, "dynamic load failed: {}", state.last_error(0));
        let bound = memory.read_u64(base + u64::from(IAT)).unwrap();
        assert_eq!(bound, registry.dynamic_trampolines().expose(index));
        assert_eq!(registry.module_catalog.get().unwrap()
            .handle_for_normalized("phoenix214_fixture.dll"), Some(base));
    }

    #[test]
    fn repeated_registration_keeps_catalogs_and_trampolines_independent() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut first = ImportRegistry::new();
        let mut second = ImportRegistry::new();
        // Different registration order must yield different service indices.
        second.register("synthetic.dll", "Extra", |_, _, _| Ok(0));
        register_standard_services(&mut first, Arc::clone(&state));
        register_standard_services(&mut second, state);
        let module_base = 0x1_8000_0000;
        register_dynamic_module(
            &first,
            DynamicModuleRegistration {
                name: "OnlyFirst.dll".into(),
                base: module_base,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x30000, b"OnlyFirst.dll\0").unwrap();
        memory.write_bytes(0x30020, b"kernel32.dll\0").unwrap();
        memory.write_bytes(0x30040, b"GetLastError\0").unwrap();
        assert_eq!(
            call_service(&first, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            module_base
        );
        assert_eq!(
            call_service(&second, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            0
        );
        let first_module = call_service(&first, &mut memory, "GetModuleHandleA", 0x30020, 0, 0);
        let second_module = call_service(&second, &mut memory, "GetModuleHandleA", 0x30020, 0, 0);
        assert_eq!(first_module, MODULE_BASE);
        assert_eq!(second_module, MODULE_BASE);
        let first_proc = call_service(
            &first,
            &mut memory,
            "GetProcAddress",
            first_module,
            0x30040,
            0,
        );
        let second_proc = call_service(
            &second,
            &mut memory,
            "GetProcAddress",
            second_module,
            0x30040,
            0,
        );
        assert_ne!(first_proc, second_proc);
        assert!(first.is_service_trampoline(first_proc));
        assert!(second.is_service_trampoline(second_proc));
        assert!(!first.is_service_trampoline(second_proc));
        assert!(!second.is_service_trampoline(first_proc));
    }


    #[test]
    fn phoenix_xxi_loaded_com_server_executes_guest_callbacks() {
        use crate::cpu::Interpreter;
        use crate::services::com_provider::{GuestInprocModule, register_guest_inproc_modules};
        const BASE: u64 = 0x1_8000_0000;
        const CODE: u64 = BASE + CODE_RVA as u64;
        const CLSID: [u8;16] = [0x71;16];
        const FACTORY: u64 = 0x10200;
        const OBJECT: u64 = 0x10210;
        const OUT: u64 = 0x10100;
        const RELEASED: u64 = 0x10400;
        const SP: u64 = 0x10f08;
        const END: u64 = 0xdead;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state.clone());
        let spec = [GuestInprocModule { clsid: CLSID, module: "AuthoredServer.dll".into() }];
        assert!(register_guest_inproc_modules(&mut registry, &state, &spec));
        assert!(!register_guest_inproc_modules(&mut registry, &state, &spec));
        let mut m = GuestMemory::new();
        m.map_region(0x10000,4096,MemoryPermissions::READ_WRITE).unwrap();
        // Original Win64 callbacks: DllGetClassObject and CreateInstance write
        // their output pointer, while Release records its actual this pointer.
        let mut code = vec![0xcc; 256];
        let put_result = |buf: &mut [u8], value: u64, destination: u8| {
            let mut bytes = vec![0x48,0xb8]; // mov rax, imm64
            bytes.extend(value.to_le_bytes());
            bytes.extend([0x49,0x89,destination,0x31,0xc0,0xc3]);
            buf[..bytes.len()].copy_from_slice(&bytes);
        };
        put_result(&mut code[0..], FACTORY, 0x00); // [r8]
        put_result(&mut code[0x40..], OBJECT, 0x01); // [r9]
        let mut release = vec![0x48,0xb8];
        release.extend(RELEASED.to_le_bytes());
        release.extend([0x48,0x89,0x08,0x31,0xc0,0xc3]); // [rax] = rcx; return 0
        code[0x80..0x80+release.len()].copy_from_slice(&release);
        m.map_region_with_data(CODE,code.len(),MemoryPermissions::READ_EXECUTE,&code).unwrap();
        m.write_bytes(0x10000,&CLSID).unwrap();
        m.write_bytes(0x10020,&[0x72;16]).unwrap();
        m.write_u64(FACTORY,0x10300).unwrap();
        m.write_u64(OBJECT,0x10340).unwrap();
        for i in 0..5u64 { m.write_u64(0x10300+i*8, if i==3 { CODE+0x40 } else { CODE+0x80 }).unwrap(); }
        for i in 0..3u64 { m.write_u64(0x10340+i*8,CODE+0x80).unwrap(); }
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut m };
        assert_eq!(super::super::com::co_initialize_ex(&mut ctx,0,2),Ok(0));
        let slots = [slot(Target::Export,&["DllGetClassObject"])];
        let spec = ExportSpec { module_name: "AuthoredServer.dll", slots: &slots };
        let image = build_exports_image(&spec);
        let exports = parsed_exports("AuthoredServer.dll",&image);
        registry.module_catalog.register_dynamic_module(DynamicModuleRegistration {
            name: "AuthoredServer.dll".into(),base: BASE,size: 0x6000,
            exports: Some(exports),detach: None,batch_members: Vec::new(),
        }).unwrap();
        let trampoline = registry.bind_slot("combase.dll",&ImportName::Name("CoCreateInstance".into()),0x10500,&mut m).unwrap().address();
        let run = |m: &mut GuestMemory| {
            m.write_u64(SP,END).unwrap();
            m.write_u64(SP+40,OUT).unwrap();
            let mut cpu = CpuState::new(trampoline,SP);
            cpu.gs_base=1;
            cpu.set(Register::Rcx,0x10000); cpu.set(Register::Rdx,0);
            cpu.set(Register::R8,1); cpu.set(Register::R9,0x10020);
            let mut vm = Interpreter::new(cpu,m,128);
            for _ in 0..128 {
                let rip=vm.cpu.rip;
                if rip==END { return vm.cpu.get(Register::Rax); }
                if registry.is_service_trampoline(rip) {
                    registry.dispatch(rip,&mut vm.cpu,vm.memory).unwrap();
                } else { assert_eq!(vm.step().unwrap(),None); }
            }
            panic!("COM callback execution exceeded instruction budget");
        };
        let modules=registry.module_catalog.get().unwrap();
        modules.set_dynamic_phase(BASE,ModulePhase::Initializing);
        assert_eq!(run(&mut m),super::super::com::REGDB_E_CLASSNOTREG as u32 as u64);
        assert_eq!(m.read_u64(OUT),Ok(0));
        assert!(!modules.references.lock().unwrap().pinned.contains(&BASE));
        modules.set_dynamic_phase(BASE,ModulePhase::Ready);
        assert_eq!(run(&mut m),0);
        assert_eq!(m.read_u64(OUT),Ok(OBJECT));
        assert_eq!(m.read_u64(RELEASED),Ok(FACTORY));
        assert!(modules.references.lock().unwrap().pinned.contains(&BASE));
    }

    #[test]
    fn registered_guest_modules_use_image_handles_and_exports() {
        const PROVIDER_BASE: u64 = 0x1_8000_0000;
        const FORWARDER_BASE: u64 = 0x1_8001_0000;
        const IMAGE_SIZE: u32 = 0x6000;

        let provider_slots = [slot(Target::Export, &["Value"]), slot(Target::Export, &[])];
        let provider_spec = ExportSpec {
            module_name: "Provider.dll",
            slots: &provider_slots,
        };
        let provider_image = build_exports_image(&provider_spec);
        let provider_exports = parsed_exports("Provider.dll", &provider_image);

        let forwarder_slots = [
            slot(Target::Forward("provider.Value"), &["ForwardedValue"]),
            slot(
                Target::Forward("kernel32.GetLastError"),
                &["ForwardedService"],
            ),
            slot(
                Target::Forward("forwarder.ForwardedValue"),
                &["ChainedValue"],
            ),
            slot(Target::Forward("provider.#2"), &["ForwardedOrdinal"]),
        ];
        let forwarder_spec = ExportSpec {
            module_name: "Forwarder.dll",
            slots: &forwarder_slots,
        };
        let forwarder_image = build_exports_image(&forwarder_spec);
        let forwarder_exports = parsed_exports("Forwarder.dll", &forwarder_image);

        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        assert_eq!(
            register_dynamic_module(
                &registry,
                DynamicModuleRegistration {
                    name: "Provider.dll".to_owned(),
                    base: PROVIDER_BASE,
                    size: IMAGE_SIZE,
                    exports: Some(provider_exports),

                    detach: None,

                    batch_members: Vec::new(),
                },
            )
            .unwrap(),
            PROVIDER_BASE
        );
        assert_eq!(
            register_dynamic_module(
                &registry,
                DynamicModuleRegistration {
                    name: "Forwarder.dll".to_owned(),
                    base: FORWARDER_BASE,
                    size: IMAGE_SIZE,
                    exports: Some(forwarder_exports),

                    detach: None,

                    batch_members: Vec::new(),
                },
            )
            .unwrap(),
            FORWARDER_BASE
        );

        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x30000, b"pRoViDeR\0").unwrap();
        memory.write_bytes(0x30040, b"Value\0").unwrap();
        memory.write_bytes(0x30080, b"ForwardedValue\0").unwrap();
        memory.write_bytes(0x300c0, b"ForwardedService\0").unwrap();
        memory.write_bytes(0x30100, b"ChainedValue\0").unwrap();
        memory.write_bytes(0x30120, b"ForwardedOrdinal\0").unwrap();
        memory.write_bytes(0x30140, b"kernel32\0").unwrap();
        memory.write_bytes(0x30180, b"GetLastError\0").unwrap();
        memory.write_bytes(0x30200, b"Provider.\0").unwrap();
        memory.write_bytes(0x30240, b"value\0").unwrap();

        let provider = call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0);
        assert_eq!(provider, PROVIDER_BASE);
        // A trailing dot means exactly that extensionless name; it does not
        // become another spelling of Provider.dll.
        assert_eq!(
            call_service(&registry, &mut memory, "GetModuleHandleA", 0x30200, 0, 0),
            0
        );
        let forwarder = FORWARDER_BASE;

        // FROM_ADDRESS uses the registered image range, not just the base.
        let output = 0x30800;
        assert_eq!(
            call_service(
                &registry,
                &mut memory,
                "GetModuleHandleExA",
                u64::from(FROM_ADDRESS | UNCHANGED_REFCOUNT),
                PROVIDER_BASE + 0x1000,
                output,
            ),
            1
        );
        assert_eq!(memory.read_u64(output).unwrap(), PROVIDER_BASE);
        assert_eq!(
            call_service(
                &registry,
                &mut memory,
                "GetModuleHandleExA",
                u64::from(FROM_ADDRESS | UNCHANGED_REFCOUNT),
                PROVIDER_BASE + u64::from(IMAGE_SIZE),
                output,
            ),
            0
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);

        // RtlPcToFileHeader searches image ranges, not built-in identities.
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                PROVIDER_BASE + 0x1000,
                output,
            ),
            PROVIDER_BASE
        );
        assert_eq!(memory.read_u64(output).unwrap(), PROVIDER_BASE);
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                FORWARDER_BASE + u64::from(IMAGE_SIZE) - 1,
                output,
            ),
            FORWARDER_BASE
        );
        assert_eq!(memory.read_u64(output).unwrap(), FORWARDER_BASE);
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                PROVIDER_BASE + u64::from(IMAGE_SIZE),
                output,
            ),
            0
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                MODULE_BASE,
                output,
            ),
            0
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);

        // Direct guest exports return image addresses, never service trampolines.
        let direct = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            provider,
            0x30040,
            0,
        );
        assert_eq!(direct, PROVIDER_BASE + u64::from(CODE_RVA));
        assert!(!registry.is_service_trampoline(direct));
        assert_eq!(
            call_service(
                &registry,
                &mut memory,
                "GetProcAddress",
                provider,
                0x30240,
                0
            ),
            0
        );
        let ordinal = call_service(&registry, &mut memory, "GetProcAddress", provider, 2, 0);
        assert_eq!(ordinal, PROVIDER_BASE + u64::from(CODE_RVA + 4));
        assert!(!registry.is_service_trampoline(ordinal));

        // Forwarders may terminate in another guest module, including through
        // a bounded guest-to-guest chain.
        let forwarded = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x30080,
            0,
        );
        assert_eq!(forwarded, direct);
        let chained = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x30100,
            0,
        );
        assert_eq!(chained, direct);
        let forwarded_ordinal = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x30120,
            0,
        );
        assert_eq!(forwarded_ordinal, ordinal);

        // A forwarder that terminates in kernel32 uses the captured built-in
        // export map and exposes the service trampoline instead.
        let service = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x300c0,
            0,
        );
        assert!(registry.is_service_trampoline(service));
        let kernel32 = call_service(&registry, &mut memory, "GetModuleHandleA", 0x30140, 0, 0);
        let direct_service = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            kernel32,
            0x30180,
            0,
        );
        assert_eq!(service, direct_service);

        // A dynamic application module reports a synthetic absolute path,
        // never its host path. The original ASCII casing is preserved.
        let length = call_service(
            &registry,
            &mut memory,
            "GetModuleFileNameA",
            provider,
            0x30900,
            64,
        );
        let expected = b"c:\\Provider.dll\0";
        assert_eq!(length, (expected.len() - 1) as u64);
        let mut name = [0; 16];
        memory.read_bytes(0x30900, &mut name).unwrap();
        assert_eq!(&name[..expected.len()], expected);

        // Dynamic batch modules are no longer pinned: the registration count
        // is the batch's own reference, so freeing it reaches zero and the
        // module unloads — GetModuleHandle then fails, and a second free is
        // an invalid handle.
        assert_eq!(free_library_service(&registry, &mut memory, provider), 1);
        assert_eq!(
            call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            0
        );
        assert_eq!(free_library_service(&registry, &mut memory, provider), 0);
    }

