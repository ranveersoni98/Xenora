    #[test]
    fn phoenix_storage_batch_set_event_retains_object_and_obeys_queue_lifetime() {
        use super::super::events::{EVENT_MODIFY_STATE, Waitable};
        use super::super::{GuestObject, MockClock, ServicesState};

        let service = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_impl(&mut registry, true, Arc::clone(&service));
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let invoke = |m: &mut GuestMemory, dll: &str, name: &str, [rcx, rdx, r8, r9]: [u64; 4]| {
            let handler = &registry.binding(dll, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: base + 0x300,
                },
                &mut CpuState::new(0, 0),
                m,
            )
        };
        let queue_method = |m: &mut GuestMemory, name: &str, queue, arg| {
            invoke(m, PRIVATE, name, [queue, arg, 0, 0])
        };
        memory.write_bytes(base, &UNKNOWN).unwrap();
        assert_eq!(
            invoke(
                &mut memory,
                DLL,
                "DStorageGetFactory",
                [base, base + 0x40, 0, 0]
            ),
            Ok(0)
        );
        let factory = memory.read_u64(base + 0x40).unwrap();
        let make_queue = |m: &mut GuestMemory, capacity: u16, options: u64| {
            let mut desc = [0; 32];
            desc[..8].copy_from_slice(&1u64.to_le_bytes());
            desc[8..10].copy_from_slice(&capacity.to_le_bytes());
            desc[24..].copy_from_slice(&options.to_le_bytes());
            m.write_bytes(base + 0x80, &desc).unwrap();
            assert_eq!(
                invoke(
                    m,
                    PRIVATE,
                    "FactorySlot10",
                    [factory, base + 0x80, base, base + 0x50]
                ),
                Ok(0)
            );
            m.read_u64(base + 0x50).unwrap()
        };
        let insert = |handle, state, access| {
            service
                .objects
                .lock()
                .unwrap()
                .handles
                .insert(handle, GuestObject::Waitable { state, access });
        };
        let new_event = || {
            Arc::new(Mutex::new(Waitable::Event {
                manual_reset: false,
                signaled: false,
            }))
        };
        let signaled = |state: &Mutex<Waitable>| {
            matches!(
                &*state.lock().unwrap(),
                Waitable::Event { signaled: true, .. }
            )
        };

        let queue = make_queue(&mut memory, 1, 1);
        let original = new_event();
        let replacement = new_event();
        let rightless = new_event();
        insert(40, Arc::clone(&original), EVENT_MODIFY_STATE);
        insert(44, Arc::clone(&rightless), 0);
        insert(
            48,
            Arc::new(Mutex::new(Waitable::Thread {
                id: 7,
                exit_code: None,
            })),
            EVENT_MODIFY_STATE,
        );
        for invalid in [0, 44, 48, 52] {
            assert_eq!(
                queue_method(&mut memory, "QueueSetEvent", queue, invalid),
                Err(LIMIT)
            );
        }
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert_eq!(
            queue_method(&mut memory, "QueueSetEvent", queue, 40),
            Err(LIMIT)
        );
        assert!(!signaled(&original));
        service.objects.lock().unwrap().handles.remove(&40);
        insert(40, Arc::clone(&replacement), EVENT_MODIFY_STATE);
        assert_eq!(queue_method(&mut memory, "QueueCancel", queue, 0), Ok(0));
        assert_eq!(queue_method(&mut memory, "QueueSubmit", queue, 0), Ok(0));
        assert!(signaled(&original));
        assert!(!signaled(&replacement));
        assert!(!signaled(&rightless));
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert_eq!(queue_method(&mut memory, "QueueClose", queue, 0), Ok(0));
        assert_eq!(
            queue_method(&mut memory, "QueueSetEvent", queue, 40),
            Err(LIMIT)
        );
        assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
        assert!(!signaled(&replacement));

        let queue = make_queue(&mut memory, 1, 1);
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
        assert!(!signaled(&replacement));

        let queue = make_queue(&mut memory, 2, 0);
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert!(signaled(&replacement));
        assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
    }

    #[test]
    fn phoenix_storage_batch_copy_and_status() {
        let mut reg=ImportRegistry::new();
        register_impl(&mut reg,true,Arc::new(super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)))));
        let mut m=GuestMemory::new();let p=m.map_heap_allocation(PROCESS_HEAP,4096).unwrap();
        let invoke=|m:&mut GuestMemory,dll:&str,name:&str,rcx:u64,rdx:u64,r8:u64,r9:u64|{
            let b=reg.binding(dll,name).unwrap();(b.handler)(&Win64Args{rcx,rdx,r8,r9,rsp:p+0x300},&mut CpuState::new(0,0),m)
        };
        m.write_bytes(p,&UNKNOWN).unwrap();
        assert_eq!(invoke(&mut m,DLL,"DStorageGetFactory",p,p+0x40,0,0),Ok(0));let f=m.read_u64(p+0x40).unwrap();
        m.write_u64(p+0x300+40,p+0x48).unwrap();
        assert_eq!(invoke(&mut m,PRIVATE,"FactorySlot5",f,1,0,p),Ok(0));let a=m.read_u64(p+0x48).unwrap();
        let mut desc=[0u8;32];desc[..8].copy_from_slice(&1u64.to_le_bytes());desc[8..10].copy_from_slice(&4u16.to_le_bytes());desc[24..].copy_from_slice(&1u64.to_le_bytes());m.write_bytes(p+0x80,&desc).unwrap();
        assert_eq!(invoke(&mut m,PRIVATE,"FactorySlot10",f,p+0x80,p,p+0x50),Ok(0));let q=m.read_u64(p+0x50).unwrap();
        m.write_bytes(p+0x200,b"test").unwrap();let mut req=[0u8;72];
        for (at,v) in [(0,1u64<<22),(8,p+0x210),(32,p+0x200)] {req[at..at+8].copy_from_slice(&v.to_le_bytes());}
        req[24..28].copy_from_slice(&4u32.to_le_bytes());req[48..52].copy_from_slice(&4u32.to_le_bytes());m.write_bytes(p+0x100,&req).unwrap();
        assert_eq!(invoke(&mut m,PRIVATE,"QueueEnqueueRequest",q,p+0x100,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"QueueEnqueueStatus",q,a,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"StatusIsComplete",a,0,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"StatusGetHResult",a,0,0,0),Ok(0x8000000a));
        assert_eq!(m.read_u32(p+0x210).unwrap(),0);
        assert_eq!(invoke(&mut m,PRIVATE,"QueueSubmit",q,0,0,0),Ok(0));
        assert_eq!(m.read_u32(p+0x210).unwrap(),u32::from_le_bytes(*b"test"));
        assert_eq!(invoke(&mut m,PRIVATE,"StatusIsComplete",a,0,0,0),Ok(1));
        assert_eq!(invoke(&mut m,PRIVATE,"StatusGetHResult",a,0,0,0),Ok(0));
        // A canceled copy must not write bytes or poison the next marker.
        m.write_u64(p+0x100+56,9).unwrap();
        m.write_u32(p+0x210,0).unwrap();
        assert_eq!(invoke(&mut m,PRIVATE,"QueueEnqueueRequest",q,p+0x100,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"QueueCancel",q,u64::MAX,9,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"QueueEnqueueStatus",q,a,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"QueueSubmit",q,0,0,0),Ok(0));
        assert_eq!(m.read_u32(p+0x210).unwrap(),0);
        assert_eq!(invoke(&mut m,PRIVATE,"StatusGetHResult",a,0,0,0),Ok(0));
        // Closing with a pending marker publishes cancellation, not success.
        assert_eq!(invoke(&mut m,PRIVATE,"QueueEnqueueStatus",q,a,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"QueueClose",q,0,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"StatusGetHResult",a,0,0,0),Ok(0x80004004));
        assert_eq!(invoke(&mut m,PRIVATE,"QueueRelease",q,0,0,0),Ok(0));
        assert_eq!(invoke(&mut m,PRIVATE,"StatusRelease",a,0,0,0),Ok(0));
    }
