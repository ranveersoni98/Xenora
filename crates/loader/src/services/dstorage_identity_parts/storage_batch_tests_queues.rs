    use super::*;
    use crate::{cpu::CpuState, imports::Win64Args};
    #[test]
    fn phoenix_storage_batch_many_queues() {
        let mut reg = ImportRegistry::new();
        register_impl(
            &mut reg, true,
            Arc::new(super::super::ServicesState::new(
                Arc::new(super::super::MockClock::new(0))
            ))
        );

        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP,4096).unwrap();

        let invoke = |m: &mut GuestMemory,
                      dll: &str, name: &str,
                      rcx: u64, rdx: u64, r8: u64, r9: u64| {
            let b = reg.binding(dll,name).unwrap();
            (b.handler)(
                &Win64Args {
                    rcx,rdx,r8,r9,rsp:p+0x300
                },
                &mut CpuState::new(0,0),m
            )
        };

        m.write_bytes(p,&UNKNOWN).unwrap();

        assert_eq!(
            invoke(&mut m,DLL,"DStorageGetFactory",p,p+64,0,0),
            Ok(0)
        );

        let f = m.read_u64(p+64).unwrap();

        let mut desc = [0u8;32];
        desc[0..8].copy_from_slice(&1u64.to_le_bytes());
        desc[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        desc[10]=127;
        desc[24..32].copy_from_slice(&0x80u64.to_le_bytes());

        m.write_bytes(p+128,&desc).unwrap();

        let mut queues = Vec::new();

        for _ in 0..64 {
            assert_eq!(
                invoke(&mut m,PRIVATE,"FactorySlot10",f,p+128,p,p+80),
                Ok(0)
            );
            let handle = m.read_u64(p+80).unwrap();
            assert_ne!(handle,0);
            assert!(!queues.contains(&handle));
            queues.push(handle);
        }

        assert_eq!(
            invoke(&mut m,PRIVATE,"FactorySlot10",f,p+128,p,p+80),
            Ok(E_OUTOFMEMORY)
        );

        let info = p + 256;
        assert_eq!(invoke(&mut m,PRIVATE,"QueueQuery1",queues[0],info,0,0),Ok(0));
        assert_eq!(m.read_u16(info+8).unwrap(),8192);
        // Empty count is usable capacity-1 at depth 0.
        assert_eq!(m.read_u16(info+32).unwrap(),8191);
        assert_eq!(m.read_u16(info+10).unwrap(),2);
        assert_eq!(m.read_u64(info+24).unwrap(),0x80);
        assert_eq!(m.read_u16(info+34).unwrap(),8192);
        // Queues exist but nothing has submitted yet: resizing the
        // staging size (here the zero release) is still allowed.
        assert_eq!(invoke(&mut m,PRIVATE,"SetStagingBufferSize",f,0,0,0),Ok(0));
        for handle in queues {
            assert_eq!(
                invoke(&mut m,PRIVATE,"QueueRelease",handle,0,0,0),
                Ok(0)
            );
        }

        assert_eq!(
            invoke(&mut m,PRIVATE,"FactorySlot10",f,p+128,p,p+80),
            Ok(0)
        );

        let handle = m.read_u64(p+80).unwrap();

        assert_eq!(
            invoke(&mut m,PRIVATE,"QueueRelease",handle,0,0,0),
            Ok(0)
        );
    }


    #[test]
    fn guest_queue_query_checks_the_whole_output_and_legacy_file_descriptor() {
        use crate::memory::MemoryPermissions;

        let mut registry = ImportRegistry::new();
        let state = Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        )));
        register_impl(&mut registry, true, state);
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let invoke = |memory: &mut GuestMemory, module: &str, method: &str, [rcx, rdx, r8, r9]: [u64; 4]| {
            let handler = &registry.binding(module, method).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: base + 0x300,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };

        memory.write_bytes(base, &UNKNOWN).unwrap();
        assert_eq!(
            invoke(
                &mut memory,
                DLL,
                "DStorageGetFactory",
                [base, base + 32, 0, 0]
            ),
            Ok(0)
        );
        let factory = memory.read_u64(base + 32).unwrap();
        let descriptor = base + 64;
        memory.write_u16(descriptor + 8, 8).unwrap();
        memory.write_bytes(descriptor + 10, &[1]).unwrap();
        // This would disable auto-submit in a DESC1, but legacy creation does not read it.
        memory.write_u64(descriptor + 24, 1).unwrap();
        assert_eq!(
            invoke(
                &mut memory,
                PRIVATE,
                "FactorySlot3",
                [factory, descriptor, base, base + 40]
            ),
            Ok(0)
        );
        let queue = memory.read_u64(base + 40).unwrap();
        let vtable = memory.read_u64(queue).unwrap();
        assert_eq!(
            invoke(&mut memory, PRIVATE, "QueueQuery1", [queue, queue, 0, 0]),
            Err(LIMIT)
        );
        assert_eq!(memory.read_u64(queue).unwrap(), vtable);

        let guarded = 0x20000;
        memory
            .map_region_with_data(guarded, 16, MemoryPermissions::READ_WRITE, &[0x5a; 16])
            .unwrap();
        memory
            .map_region(guarded + 16, 24, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert!(matches!(
            invoke(&mut memory, PRIVATE, "QueueQuery1", [queue, guarded, 0, 0]),
            Err(ExitReason::MemoryFault(_))
        ));
        let mut prefix = [0; 16];
        memory.read_bytes(guarded, &mut prefix).unwrap();
        assert_eq!(prefix, [0x5a; 16]);

        let output = base + 128;
        assert_eq!(
            invoke(&mut memory, PRIVATE, "QueueQuery1", [queue, output, 0, 0]),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);
        assert_eq!(memory.read_u16(output + 8).unwrap(), 8);
        assert_eq!(memory.read_u64(output + 24).unwrap(), 0);
        assert_eq!(memory.read_u16(output + 32).unwrap(), 7);
        assert_eq!(memory.read_u16(output + 34).unwrap(), 8);
        assert_eq!(
            invoke(&mut memory, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
            Ok(0)
        );
    }
