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
    let queue_method =
        |m: &mut GuestMemory, name: &str, queue, arg| invoke(m, PRIVATE, name, [queue, arg, 0, 0]);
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
            pulse_epoch: 0,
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
            Ok(CIV_INVALIDARG)
        );
    }
    assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
    assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
    assert!(signaled(&original));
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
    assert!(!signaled(&replacement));
    assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
    assert!(signaled(&replacement));
    assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
}

#[test]
fn phoenix_storage_batch_copy_and_status() {
    let mut reg = ImportRegistry::new();
    register_impl(
        &mut reg,
        true,
        Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        ))),
    );
    let mut m = GuestMemory::new();
    let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let invoke =
        |m: &mut GuestMemory, dll: &str, name: &str, rcx: u64, rdx: u64, r8: u64, r9: u64| {
            let b = reg.binding(dll, name).unwrap();
            (b.handler)(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: p + 0x300,
                },
                &mut CpuState::new(0, 0),
                m,
            )
        };
    m.write_bytes(p, &UNKNOWN).unwrap();
    assert_eq!(
        invoke(&mut m, DLL, "DStorageGetFactory", p, p + 0x40, 0, 0),
        Ok(0)
    );
    let f = m.read_u64(p + 0x40).unwrap();
    m.write_u64(p + 0x300 + 40, p + 0x48).unwrap();
    assert_eq!(invoke(&mut m, PRIVATE, "FactorySlot5", f, 1, 0, p), Ok(0));
    let a = m.read_u64(p + 0x48).unwrap();
    let mut desc = [0u8; 32];
    desc[..8].copy_from_slice(&1u64.to_le_bytes());
    desc[8..10].copy_from_slice(&4u16.to_le_bytes());
    desc[24..].copy_from_slice(&1u64.to_le_bytes());
    m.write_bytes(p + 0x80, &desc).unwrap();
    assert_eq!(
        invoke(&mut m, PRIVATE, "FactorySlot10", f, p + 0x80, p, p + 0x50),
        Ok(0)
    );
    let q = m.read_u64(p + 0x50).unwrap();
    m.write_bytes(p + 0x200, b"test").unwrap();
    let mut req = [0u8; 72];
    for (at, v) in [(0, 1u64 << 22), (8, p + 0x210), (32, p + 0x200)] {
        req[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    req[24..28].copy_from_slice(&4u32.to_le_bytes());
    req[48..52].copy_from_slice(&4u32.to_le_bytes());
    m.write_bytes(p + 0x100, &req).unwrap();
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueRequest", q, p + 0x100, 0, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
        Ok(0)
    );
    // Poll-triggered late release: polling the marker executes the
    // held batch through it without a submit.
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusIsComplete", a, 0, 0, 0),
        Ok(1)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
        Ok(0)
    );
    assert_eq!(m.read_u32(p + 0x210).unwrap(), u32::from_le_bytes(*b"test"));
    assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
    assert_eq!(m.read_u32(p + 0x210).unwrap(), u32::from_le_bytes(*b"test"));
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusIsComplete", a, 0, 0, 0),
        Ok(1)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
        Ok(0)
    );
    for method in ["QueueErrorEvent", "QueueErrorRecord"] {
        assert_eq!(invoke(&mut m, PRIVATE, method, q, 0, 0, 0), Ok(0x80004001));
    }
    // Distinguish unsupported page layouts from invalid lengths.
    // A BCPack request now enqueues and fails at execute when its
    // data is not a BCPack stream (here: 4 output bytes is not a
    // whole BC1 block), so it reports INVALID_DATA
    // (HRESULT_FROM_WIN32(ERROR_INVALID_DATA), the upstream shape),
    // not NOT_IMPL and not generic FAIL. A plain
    // copy shorter than its destination succeeds, writing only the
    // source bytes, and a stray intermediate_size on a single-stage
    // request is ignored.
    for (at, value, expected) in [
        (0, (1 << 22) | 2, 0x8007000d),
        (0, (1 << 22) | (1 << 21), 0x80004001),
        (52, 4, 0),
        (24, 5, 0),
        (48, 0x1000001, CIV_INVALIDARG),
        (40, 1, CIV_INVALIDARG),
    ] {
        m.write_bytes(p + 0x100, &req).unwrap();
        m.write_u32(p + 0x100 + at, value).unwrap();
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueRequest", q, p + 0x100, 0, 0),
            Ok(0)
        );
        assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
            Ok(0)
        );
        assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
            Ok(expected)
        );
    }
    m.write_bytes(p + 0x100, &req).unwrap();
    // Two references to one pending index must both be released. The second
    // marker consumes the failure following the first marker.
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueRequest", q, 0, 0, 0),
        Ok(0)
    );
    assert_eq!(invoke(&mut m, PRIVATE, "QueueSignal", q, 42, 1, 0), Ok(0));
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
        Ok(0)
    );
    assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
        Ok(CIV_INVALIDARG)
    );
    // A canceled copy must not write bytes or poison the next marker.
    m.write_u64(p + 0x100 + 56, 9).unwrap();
    m.write_u32(p + 0x210, 0).unwrap();
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueRequest", q, p + 0x100, 0, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueCancel", q, u64::MAX, 9, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
        Ok(0)
    );
    assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
    assert_eq!(m.read_u32(p + 0x210).unwrap(), 0);
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
        Ok(0)
    );
    // Closing with a pending marker publishes cancellation, not success.
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
        Ok(0)
    );
    assert_eq!(invoke(&mut m, PRIVATE, "QueueClose", q, 0, 0, 0), Ok(0));
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
        Ok(0x80004004)
    );
    assert_eq!(invoke(&mut m, PRIVATE, "QueueRelease", q, 0, 0, 0), Ok(0));
    assert_eq!(invoke(&mut m, PRIVATE, "StatusRelease", a, 0, 0, 0), Ok(0));
}

// Queue slot 5 SignalFence (ScarlettMac check 46 shape): copy, status,
// SignalFence(fence, value), Submit — the fence must reach `value`
// only after the copy has run, a decreasing value must not poison
// the status entry, and the queued signal retains the fence across
// a guest release between enqueue and submit.
#[test]
fn phoenix_storage_batch_signal_fence_after_copy_and_retains_until_drain() {
    use super::super::d3d12_device::register_objects;
    use super::super::events::{EVENT_MODIFY_STATE, Waitable};
    use super::super::{GuestObject, MockClock, ServicesState};
    // ID3D12Device and ID3D12Fence IIDs (little-endian), as in the
    // d3d12_device tests.
    const DEVICE_IID: [u8; 16] = [
        0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85,
        0xf7,
    ];
    const FENCE_IID: [u8; 16] = [
        0xcf, 0x3d, 0x75, 0x0a, 0xd8, 0xc4, 0x91, 0x4b, 0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a,
        0x76,
    ];
    const D3D_PRIVATE: &str = "xenora_d3d12_com.dll";

    let service = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut reg = ImportRegistry::new();
    // d3d12 registers first (the production order); dstorage then
    // captures its FenceSignal/AddRef/Release handlers.
    let _objects = register_objects(&mut reg, &service);
    register_impl(&mut reg, true, Arc::clone(&service));
    let mut m = GuestMemory::new();
    let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let g = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let invoke = |reg: &ImportRegistry,
                  m: &mut GuestMemory,
                  dll: &str,
                  name: &str,
                  rcx: u64,
                  rdx: u64,
                  r8: u64,
                  r9: u64,
                  rsp: u64| {
        let b = reg.binding(dll, name).unwrap();
        (b.handler)(
            &Win64Args {
                rcx,
                rdx,
                r8,
                r9,
                rsp,
            },
            &mut CpuState::new(0, 0),
            m,
        )
    };
    let ds = |reg: &ImportRegistry, m: &mut GuestMemory, name: &str, a: [u64; 4]| {
        invoke(reg, m, PRIVATE, name, a[0], a[1], a[2], a[3], p + 0x300)
    };

    // A real tracked fence at completed value 3.
    m.write_bytes(g, &DEVICE_IID).unwrap();
    m.write_bytes(g + 0x20, &FENCE_IID).unwrap();
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            "d3d12.dll",
            "D3D12CreateDevice",
            0,
            0xb000,
            g,
            g + 0x100,
            g + 0x300
        ),
        Ok(0)
    );
    let device = m.read_u64(g + 0x100).unwrap();
    assert_ne!(device, 0);
    m.write_u64(g + 0x328, g + 0x120).unwrap();
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "CreateFence",
            device,
            3,
            0,
            g + 0x20,
            g + 0x300
        ),
        Ok(0)
    );
    let fence = m.read_u64(g + 0x120).unwrap();
    assert_ne!(fence, 0);
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceCompleted",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Ok(3)
    );

    let event = Arc::new(Mutex::new(Waitable::Event {
        manual_reset: true,
        signaled: false,
        pulse_epoch: 0,
    }));
    service.objects.lock().unwrap().handles.insert(
        0xfffc,
        GuestObject::Waitable {
            state: Arc::clone(&event),
            access: EVENT_MODIFY_STATE,
        },
    );
    let event_signaled = |event: &Mutex<Waitable>| {
        matches!(
            &*event.lock().unwrap(),
            Waitable::Event { signaled: true, .. }
        )
    };

    m.write_bytes(p, &UNKNOWN).unwrap();
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            DLL,
            "DStorageGetFactory",
            p,
            p + 0x40,
            0,
            0,
            p + 0x300
        ),
        Ok(0)
    );
    let factory = m.read_u64(p + 0x40).unwrap();
    m.write_u64(p + 0x300 + 40, p + 0x48).unwrap();
    assert_eq!(ds(&reg, &mut m, "FactorySlot5", [factory, 1, 0, p]), Ok(0));
    let status = m.read_u64(p + 0x48).unwrap();
    let mut desc = [0u8; 32];
    desc[..8].copy_from_slice(&1u64.to_le_bytes());
    desc[8..10].copy_from_slice(&8u16.to_le_bytes());
    desc[24..].copy_from_slice(&1u64.to_le_bytes());
    m.write_bytes(p + 0x80, &desc).unwrap();
    assert_eq!(
        ds(
            &reg,
            &mut m,
            "FactorySlot10",
            [factory, p + 0x80, p, p + 0x50]
        ),
        Ok(0)
    );
    let queue = m.read_u64(p + 0x50).unwrap();
    m.write_bytes(p + 0x200, b"test").unwrap();

    // Batch 1: in-order signal. Before submit the fence must not move.
    let mut req = [0u8; 72];
    for (at, v) in [(0, 1u64 << 22), (8, p + 0x210), (32, p + 0x200)] {
        req[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    req[24..28].copy_from_slice(&4u32.to_le_bytes());
    req[48..52].copy_from_slice(&4u32.to_le_bytes());
    m.write_bytes(p + 0x100, &req).unwrap();
    assert_eq!(
        ds(
            &reg,
            &mut m,
            "QueueEnqueueRequest",
            [queue, p + 0x100, 0, 0]
        ),
        Ok(0)
    );
    assert_eq!(
        ds(&reg, &mut m, "QueueEnqueueStatus", [queue, status, 0, 0]),
        Ok(0)
    );
    // Poll-triggered late release executes the copy at the poll;
    // the fence signals queued afterwards still wait for submit.
    assert_eq!(
        ds(&reg, &mut m, "StatusIsComplete", [status, 0, 0, 0]),
        Ok(1)
    );
    // Unavailable signals take no reference and retain queue order.
    assert_eq!(ds(&reg, &mut m, "QueueSignal", [queue, 0, 7, 0]), Ok(0));
    assert_eq!(
        ds(&reg, &mut m, "QueueSignal", [queue, fence, u64::MAX, 0]),
        Ok(0)
    );
    assert_eq!(
        ds(&reg, &mut m, "QueueSignal", [queue, 0xdead_0000, 7, 0]),
        Ok(0)
    );
    assert_eq!(ds(&reg, &mut m, "QueueSignal", [queue, fence, 7, 0]), Ok(0));
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceCompleted",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Ok(3)
    );
    // The copy already ran at the poll above; only the fence signal
    // (queued after the marker) waits for the submit.
    assert_eq!(m.read_u32(p + 0x210).unwrap(), u32::from_le_bytes(*b"test"));
    assert_eq!(ds(&reg, &mut m, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
    assert_eq!(m.read_u32(p + 0x210).unwrap(), u32::from_le_bytes(*b"test"));
    assert_eq!(
        ds(&reg, &mut m, "StatusIsComplete", [status, 0, 0, 0]),
        Ok(1)
    );
    assert_eq!(
        ds(&reg, &mut m, "StatusGetHResult", [status, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceCompleted",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Ok(7)
    );

    // Batch 2: a decreasing fence value is rejected by the graphics
    // layer at drain; the copy still runs and the status stays clean.
    m.write_u32(p + 0x210, 0).unwrap();
    assert_eq!(
        ds(
            &reg,
            &mut m,
            "QueueEnqueueRequest",
            [queue, p + 0x100, 0, 0]
        ),
        Ok(0)
    );
    assert_eq!(
        ds(&reg, &mut m, "QueueEnqueueStatus", [queue, status, 0, 0]),
        Ok(0)
    );
    assert_eq!(ds(&reg, &mut m, "QueueSignal", [queue, fence, 5, 0]), Ok(0));
    assert_eq!(ds(&reg, &mut m, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
    assert_eq!(m.read_u32(p + 0x210).unwrap(), u32::from_le_bytes(*b"test"));
    assert_eq!(
        ds(&reg, &mut m, "StatusGetHResult", [status, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceCompleted",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Ok(7)
    );

    // Batch 3: retention. The guest drops its own reference after
    // enqueueing the signal; the fence stays alive at 7 until the
    // drain signals 9 (observed via the completion event), then the
    // retained reference is dropped and the fence is destroyed.
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceSetEvent",
            fence,
            9,
            0xfffc,
            0,
            g + 0x300
        ),
        Ok(0)
    );
    m.write_u32(p + 0x210, 0).unwrap();
    assert_eq!(
        ds(
            &reg,
            &mut m,
            "QueueEnqueueRequest",
            [queue, p + 0x100, 0, 0]
        ),
        Ok(0)
    );
    assert_eq!(
        ds(&reg, &mut m, "QueueEnqueueStatus", [queue, status, 0, 0]),
        Ok(0)
    );
    assert_eq!(ds(&reg, &mut m, "QueueSignal", [queue, fence, 9, 0]), Ok(0));
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "Release",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Ok(1)
    );
    assert_eq!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceCompleted",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Ok(7)
    );
    assert!(!event_signaled(&event));
    assert_eq!(ds(&reg, &mut m, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
    assert!(event_signaled(&event));
    assert_eq!(
        ds(&reg, &mut m, "StatusGetHResult", [status, 0, 0, 0]),
        Ok(0)
    );
    assert!(matches!(
        invoke(
            &reg,
            &mut m,
            D3D_PRIVATE,
            "FenceCompleted",
            fence,
            0,
            0,
            0,
            g + 0x300
        ),
        Err(_)
    ));
    assert_eq!(ds(&reg, &mut m, "QueueRelease", [queue, 0, 0, 0]), Ok(0));
    assert_eq!(ds(&reg, &mut m, "StatusRelease", [status, 0, 0, 0]), Ok(0));
}

// CancelRequestsByTag masks the value too: bits below the mask in
// the guest's value must not keep a tagged request alive.
#[test]
fn phoenix_storage_batch_cancel_masks_tag_value() {
    let mut reg = ImportRegistry::new();
    register_impl(
        &mut reg,
        true,
        Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        ))),
    );
    let mut m = GuestMemory::new();
    let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let invoke =
        |m: &mut GuestMemory, dll: &str, name: &str, rcx: u64, rdx: u64, r8: u64, r9: u64| {
            let b = reg.binding(dll, name).unwrap();
            (b.handler)(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: p + 0x300,
                },
                &mut CpuState::new(0, 0),
                m,
            )
        };
    m.write_bytes(p, &UNKNOWN).unwrap();
    assert_eq!(
        invoke(&mut m, DLL, "DStorageGetFactory", p, p + 0x40, 0, 0),
        Ok(0)
    );
    let factory = m.read_u64(p + 0x40).unwrap();
    m.write_u64(p + 0x300 + 40, p + 0x48).unwrap();
    assert_eq!(
        invoke(&mut m, PRIVATE, "FactorySlot5", factory, 1, 0, p),
        Ok(0)
    );
    let status = m.read_u64(p + 0x48).unwrap();
    let mut desc = [0u8; 32];
    desc[..8].copy_from_slice(&1u64.to_le_bytes());
    desc[8..10].copy_from_slice(&4u16.to_le_bytes());
    desc[24..].copy_from_slice(&1u64.to_le_bytes());
    m.write_bytes(p + 0x80, &desc).unwrap();
    assert_eq!(
        invoke(
            &mut m,
            PRIVATE,
            "FactorySlot10",
            factory,
            p + 0x80,
            p,
            p + 0x50
        ),
        Ok(0)
    );
    let queue = m.read_u64(p + 0x50).unwrap();
    m.write_bytes(p + 0x200, b"test").unwrap();
    let mut req = [0u8; 72];
    for (at, v) in [
        (0, 1u64 << 22),
        (8, p + 0x210),
        (32, p + 0x200),
        (56, 0xCAFE_0001),
    ] {
        req[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    req[24..28].copy_from_slice(&4u32.to_le_bytes());
    req[48..52].copy_from_slice(&4u32.to_le_bytes());
    m.write_bytes(p + 0x100, &req).unwrap();
    assert_eq!(
        invoke(
            &mut m,
            PRIVATE,
            "QueueEnqueueRequest",
            queue,
            p + 0x100,
            0,
            0
        ),
        Ok(0)
    );
    // Value bits below the mask are set on purpose: masked, it still
    // matches tag 0xCAFE_0001 under mask 0xFFFF_0000.
    assert_eq!(
        invoke(
            &mut m,
            PRIVATE,
            "QueueCancel",
            queue,
            0xFFFF_0000,
            0xCAFE_FFFF,
            0
        ),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueEnqueueStatus", queue, status, 0, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueSubmit", queue, 0, 0, 0),
        Ok(0)
    );
    assert_eq!(m.read_u32(p + 0x210).unwrap(), 0);
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusGetHResult", status, 0, 0, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "QueueRelease", queue, 0, 0, 0),
        Ok(0)
    );
    assert_eq!(
        invoke(&mut m, PRIVATE, "StatusRelease", status, 0, 0, 0),
        Ok(0)
    );
}
