    fn setup() -> (
        Arc<ServicesState>,
        ImportRegistry,
        PrivateRuntimeApi,
        GuestMemory,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let private = register_private_runtime_exports(&mut registry, &state).unwrap();
        super::super::select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &crate::module_store::ProvisionedModuleStore::new(),
            super::super::RuntimeBackend::Synthetic,
        )
        .unwrap();
        register_standard_services(&mut registry, Arc::clone(&state));
        private.bind_interface_slots(&mut registry).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        (state, registry, private, memory)
    }

    fn call(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        name: &str,
        args: [u64; 4],
    ) -> u64 {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (registry.binding(DLL, name).unwrap().handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn acquire(registry: &ImportRegistry, memory: &mut GuestMemory) -> u64 {
        assert_eq!(
            call(
                registry,
                memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &THREADING_CLASS).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                registry,
                memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        object
    }

    /// Acquire an object for an exact class/IID byte pair, mirroring the
    /// speech test's probed-pair shape.
    fn acquire_pair(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        class: &[u8; 16],
        iid: &[u8; 16],
    ) -> u64 {
        assert_eq!(
            call(
                registry,
                memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, class).unwrap();
        memory.write_bytes(0x10010, iid).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                registry,
                memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        object
    }

    fn assert_vtable_complete(memory: &GuestMemory, object: u64, slots: usize) {
        let vtable = memory.read_u64(object).unwrap();
        assert_ne!(vtable, 0);
        for slot in 0..slots {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }
    }

    /// Dispatch one vtable slot with `this` in rcx and the given rdx/r8/r9
    /// plus first stack argument; returns rax.
    fn dispatch_slot(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        object: u64,
        slot: usize,
        rdx: u64,
        r8: u64,
        r9: u64,
        stack0: u64,
    ) -> u64 {
        dispatch_slot_stack(registry, memory, object, slot, rdx, r8, r9, &[stack0])
    }

    /// Dispatch one vtable slot with every stack argument after the shadow
    /// space (the first lands at `rsp + 40`), for methods that take more
    /// than one stack argument such as the player picker.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_slot_stack(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        object: u64,
        slot: usize,
        rdx: u64,
        r8: u64,
        r9: u64,
        stack: &[u64],
    ) -> u64 {
        let vtable = memory.read_u64(object).unwrap();
        let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();
        for (index, value) in stack.iter().enumerate() {
            memory
                .write_u64(0x10100 + 40 + index as u64 * 8, *value)
                .unwrap();
        }
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, rdx);
        cpu.set(Register::R8, r8);
        cpu.set(Register::R9, r9);
        registry.dispatch(method, &mut cpu, memory).unwrap();
        assert_eq!(cpu.rip, RETURN);
        cpu.get(Register::Rax)
    }

    /// Invoke a named `xgameruntime.dll` export handler directly with
    /// register arguments only (all named GameSave handlers used here
    /// consume at most r9). Used to seed the shared store through the
    /// named surface, as a dual-surface title would.
    fn call_named(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        name: &str,
        args: [u64; 4],
    ) -> u64 {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (registry.binding(DLL, name).expect("named export").handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn read_guest_cstr(memory: &GuestMemory, at: u64) -> String {
        let mut bytes = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            memory
                .read_bytes(at + bytes.len() as u64, &mut byte)
                .unwrap();
            if byte[0] == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        String::from_utf8(bytes).unwrap()
    }

