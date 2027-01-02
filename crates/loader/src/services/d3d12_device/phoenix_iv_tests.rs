#[cfg(test)]
mod phoenix_iv_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;

    #[test]
    fn phoenix_cxxxi_five_observed_heap_descriptors() {
        // Literal trace vectors, authored independently of the descriptor parser.
        const EXPLICIT: u64 = 125_032_267_776;
        const LARGE_SPAN: u64 = 39_845_888;
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(EXPLICIT, LARGE_SPAN as usize, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        for (ty, count, flags, requested, span) in [
            (0u32, 1_245_184u32, 1u32, EXPLICIT, LARGE_SPAN),
            (1, 128, 1, 0, 4096),
            (1, 128, 0, 0, 4096),
            (2, 4096, 0, 0, 131_072),
            (3, 2048, 0, 0, 65_536),
        ] {
            let mut raw = [0u8; 32];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[4..8].copy_from_slice(&count.to_le_bytes());
            raw[8..12].copy_from_slice(&flags.to_le_bytes());
            raw[12..16].copy_from_slice(&1u32.to_le_bytes());
            raw[16..24].copy_from_slice(&requested.to_le_bytes());
            raw[24..32].copy_from_slice(&span.to_le_bytes());
            memory.write_bytes(args.rdx, &raw).unwrap();
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                0,
                "type {ty}"
            );
            let object = memory.read_u64(args.r9).unwrap();
            assert_ne!(object, 0);
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvCpuStart",
                    &mut memory,
                    [object, 0x10110, 0, 0]
                ),
                0x10110
            );
            let base = memory.read_u64(0x10110).unwrap();
            if requested != 0 {
                assert_eq!(base, requested);
            } else {
                assert_ne!(base, 0);
            }
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvIncrement",
                    &mut memory,
                    [device, ty as u64, 0, 0]
                ),
                32
            );
            let last = base + (count as u64 - 1) * 32;
            memory.write_u32(base, 0x1122_3344).unwrap();
            memory.write_u32(last, 0xaabb_ccdd).unwrap();
            assert_eq!(memory.read_u32(base).unwrap(), 0x1122_3344);
            assert_eq!(memory.read_u32(last).unwrap(), 0xaabb_ccdd);
            if ty <= 1 && flags == 1 {
                assert_eq!(
                    call(
                        &registry,
                        PRIVATE,
                        "HeapGpuStart",
                        &mut memory,
                        [object, 0x10118, 0, 0]
                    ),
                    0x10118
                );
                assert_ne!(memory.read_u64(0x10118).unwrap() & (1 << 63), 0);
            }
            let mut overlap = raw;
            overlap[16..24].copy_from_slice(&base.to_le_bytes());
            memory.write_bytes(args.rdx, &overlap).unwrap();
            let mut reason = "none";
            assert_eq!(
                new_rtv_heap_core(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32,
                    &mut reason
                )
                .unwrap(),
                INVALID
            );
            assert!(reason.contains("overlaps"), "{reason}");
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "Release",
                    &mut memory,
                    [object, 0, 0, 0]
                ),
                0
            );
            if requested == 0 {
                assert!(memory.check_write(base, span as usize).is_err());
            } else {
                assert!(memory.check_write(base, span as usize).is_ok());
            }
        }
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [device, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn phoenix_cxxx_extended_descriptor_layout() {
        let mut raw = [0u8; 32];
        for (offset, word) in [(0, 3u32), (4, 128), (8, 0), (12, 1)] {
            raw[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
        raw[16..24].copy_from_slice(&0x20_000u64.to_le_bytes());
        raw[24..32].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(
            parse_heap_descriptor(&raw, HeapLayout::Extended32),
            Some(HeapDescriptor {
                heap_type: 3,
                count: 128,
                flags: 0,
                node_mask: 1,
                requested_address: 0x20_000,
                byte_span: 4096,
            })
        );
        assert_eq!(
            parse_heap_descriptor(&raw[..16], HeapLayout::Standard16)
                .unwrap()
                .requested_address,
            0
        );
        assert_eq!(
            parse_heap_descriptor(&raw[..16], HeapLayout::Extended32),
            None
        );
    }

    /// Phoenix CLXXII: a caller that declares the standard 16-byte layout owns
    /// only those bytes. Unrelated nonzero memory after the descriptor must
    /// never widen validation, and the same bytes must still be rejected when
    /// a caller explicitly declares the extended layout.
    #[test]
    fn phoenix_clxxii_standard_layout_ignores_adjacent_words() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        // Standard words for a CBV/SRV/UAV heap of 64, followed by unrelated
        // nonzero words shaped like the sixth observed call's tail.
        let mut raw = [0u8; 32];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        raw[16..24].copy_from_slice(&11u64.to_le_bytes());
        raw[24..32].copy_from_slice(&1_444_807_681u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_ne!(heap, 0);
        {
            let o = objects.lock().unwrap();
            let object = o.0.get(&heap).unwrap();
            assert_eq!(object.kind, Kind::ViewHeap);
            assert_eq!(object.descriptor_backing, None);
            let base = state
                .graphics
                .lock()
                .unwrap()
                .cpu_descriptor_handle_for_heap_start(object.handle)
                .unwrap()
                .0;
            assert_ne!(base, 0);
        }
        // Lifetime: release drops the object.
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        assert!(!objects.lock().unwrap().0.contains_key(&heap));

        // The identical bytes are invalid when the caller declares the
        // extended layout: the adjacent words are a malformed span.
        let mut reason = "none";
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32,
                &mut reason
            )
            .unwrap(),
            INVALID
        );
        assert_eq!(
            reason,
            "byte span differs from descriptor count times increment"
        );
        assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
    }

    /// Phoenix CLXXII: the sixth locally observed descriptor is exactly the
    /// failure vector that started this work. Standard selection must accept
    /// it through its first 16 bytes; extended selection must reject it with
    /// the span reason and never fall back on its own.
    #[test]
    fn phoenix_clxxii_sixth_call_vector_per_layout() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let mut raw = [0u8; 32];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        raw[4..8].copy_from_slice(&3128u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        raw[16..24].copy_from_slice(&11u64.to_le_bytes());
        raw[24..32].copy_from_slice(&1_444_807_681u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        // Standard selection accepts the first 16 bytes.
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        // Extended selection rejects it, twice in a row, without ever
        // degrading to the standard reading.
        for _ in 0..2 {
            let mut reason = "none";
            assert_eq!(
                new_rtv_heap_core(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32,
                    &mut reason
                )
                .unwrap(),
                INVALID
            );
            assert_eq!(
                reason,
                "byte span differs from descriptor count times increment"
            );
            assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
        }
    }

    /// Phoenix CLXXII: layout and handle-return ABI are independent. A heap
    /// created from an extended descriptor is readable through the output-
    /// pointer ABI and a heap created from a standard descriptor through the
    /// register ABI; each heap holds exactly one handle form.
    #[test]
    fn phoenix_clxxii_layout_and_handle_abi_are_independent() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        // Extended, explicit address: 64 descriptors at 0x20000.
        let mut raw = [0u8; 32];
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        raw[16..24].copy_from_slice(&0x20000u64.to_le_bytes());
        raw[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            0
        );
        let extended_heap = memory.read_u64(args.r9).unwrap();
        // Output-pointer ABI still returns its handle.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "RtvCpuStart",
                &mut memory,
                [extended_heap, 0x10110, 0, 0]
            ),
            0x10110
        );
        assert_eq!(memory.read_u64(0x10110).unwrap(), 0x20000);
        // Register ABI returns the same handle in RAX.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "HeapCpuStartAbi",
                &mut memory,
                [extended_heap, 0, 0, 0]
            ),
            0x20000
        );
        // Standard: no backing, synthetic handle.
        let mut std_raw = [0u8; 16];
        std_raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        std_raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(args.rdx, &std_raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let standard_heap = memory.read_u64(args.r9).unwrap();
        let standard_base = {
            let o = objects.lock().unwrap();
            let object = o.0.get(&standard_heap).unwrap();
            assert_eq!(object.kind, Kind::ViewHeap);
            state
                .graphics
                .lock()
                .unwrap()
                .cpu_descriptor_handle_for_heap_start(object.handle)
                .unwrap()
                .0
        };
        assert_ne!(standard_base, 0);
        assert_ne!(standard_base, 0x20000);
        // Register ABI reads the standard heap too.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "HeapCpuStartAbi",
                &mut memory,
                [standard_heap, 0, 0, 0]
            ),
            standard_base
        );
        for heap in [extended_heap, standard_heap] {
            assert_eq!(
                call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
                0
            );
        }
        // The explicit extended range is writable again after release.
        assert!(memory.check_write(0x20000, 2048).is_ok());
    }

    /// Phoenix CLXXII: per-call-site layout selection is explicit, and a
    /// return address outside every list falls back to the configured
    /// default. The descriptor bytes never choose the layout.
    #[test]
    fn phoenix_clxxii_caller_policy_selection() {
        let standard_at = 0x1555_e8c0_0u64;
        let extended_at = 0x1519_f4f5_4u64;
        let standard_only = HeapLayoutPolicy {
            default: HeapLayout::Standard16,
            standard_callers: vec![standard_at],
            extended_callers: Vec::new(),
        };
        assert_eq!(
            standard_only.select(Some(standard_at)),
            HeapLayout::Standard16
        );
        assert_eq!(
            standard_only.select(Some(extended_at)),
            HeapLayout::Standard16,
            "unlisted return address uses the default, not byte inspection"
        );
        assert_eq!(standard_only.select(None), HeapLayout::Standard16);
        let mut extended_only = HeapLayoutPolicy {
            default: HeapLayout::Extended32,
            standard_callers: Vec::new(),
            extended_callers: vec![extended_at],
        };
        assert_eq!(
            extended_only.select(Some(extended_at)),
            HeapLayout::Extended32
        );
        assert_eq!(extended_only.select(None), HeapLayout::Extended32);
        // A listed standard caller overrides an extended session default.
        extended_only.standard_callers.push(standard_at);
        assert_eq!(
            extended_only.select(Some(standard_at)),
            HeapLayout::Standard16
        );
        // Address lists accept hexadecimal with the 0x prefix and decimal,
        // and reject anything else without partial results.
        assert_eq!(
            parse_caller_list("0x1555e8c00, 2684364801 ,2684364800").unwrap(),
            vec![0x1555_e8c0_0, 2_684_364_801, 2_684_364_800]
        );
        assert!(parse_caller_list("").unwrap().is_empty());
        assert!(parse_caller_list("   ").unwrap().is_empty());
        assert_eq!(
            parse_caller_list("nope")
                .unwrap_err()
                .contains("unrecognized guest address"),
            true
        );
        assert_eq!(
            parse_caller_list("0x1555e8c00,bogus")
                .unwrap_err()
                .contains("unrecognized guest address"),
            true
        );
    }

    /// Phoenix CLXXII: invalid standard descriptors fail exactly like invalid
    /// extended ones, and the trace identity helper prints the requested IID
    /// in GUID text order.
    #[test]
    fn phoenix_clxxii_standard_validation_and_trace_identity() {
        assert_eq!(guid_text(&RTV_HEAP), "8efb471d-616c-4f49-90f7-127bb763fa51");
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let base_words = [0u32, 64, 0, 1];
        for (words, expected, why) in [
            ([9, 64, 0, 1], UNSUPPORTED, "unsupported heap type"),
            (
                [0, 0, 0, 1],
                UNSUPPORTED,
                "descriptor count outside experimental capacity",
            ),
            (
                [0, MAX_COM_HEAP_DESCRIPTORS + 1, 0, 1],
                UNSUPPORTED,
                "descriptor count outside experimental capacity",
            ),
            ([0, 64, 0, 7], UNSUPPORTED, "unsupported node mask"),
            (
                [2, 64, 1, 1],
                UNSUPPORTED,
                "RTV or DSV heap cannot be shader visible",
            ),
            ([0, 64, 5, 1], UNSUPPORTED, "unsupported shader heap flags"),
        ] {
            let mut raw = [0u8; 16];
            for (index, word) in words.iter().enumerate() {
                raw[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            memory.write_bytes(args.rdx, &raw).unwrap();
            let mut reason = "none";
            assert_eq!(
                new_rtv_heap_core(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Standard16,
                    &mut reason
                )
                .unwrap(),
                expected,
                "{words:?}"
            );
            assert_eq!(reason, why, "{words:?}");
            assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
        }
        // The valid standard descriptor from the same slot still succeeds.
        let mut raw = [0u8; 16];
        for (index, word) in base_words.iter().enumerate() {
            raw[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [device, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn phoenix_cxxxii_null_srv_description_and_guest_heap_slot() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap();
        let device = memory.read_u64(0x10100).unwrap();
        let mut heap = [0u8; 32];
        heap[4..8].copy_from_slice(&64u32.to_le_bytes());
        heap[8..12].copy_from_slice(&1u32.to_le_bytes());
        heap[16..24].copy_from_slice(&0x20000u64.to_le_bytes());
        heap[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(0x10200, &heap).unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        new_rtv_heap_inner(
            &state,
            &objects,
            &[0; 11],
            &args,
            &mut memory,
            HeapLayout::Extended32,
        )
        .unwrap();
        let mut desc = [0u8; 32];
        desc[0..4].copy_from_slice(&28u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        desc[8..12].copy_from_slice(&5768u32.to_le_bytes());
        desc[20..24].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(0x10300, &desc).unwrap();
        let srv = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0x10300,
            r9: 0x20000 + 63 * 32,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method("CreateSrv", &state, &objects, &srv, &mut memory).unwrap(),
            0
        );
        let (handle, index) =
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, srv.r9).unwrap();
        assert_eq!(index, 63);
        assert_eq!(
            state
                .graphics
                .lock()
                .unwrap()
                .descriptor_heap_revision(handle)
                .unwrap(),
            1
        );
        // Phoenix CXXXIV: standard Win64 null Texture1D R32_UINT.
        let mut desc1d = [0u8; 40];
        desc1d[0..4].copy_from_slice(&42u32.to_le_bytes());
        desc1d[4..8].copy_from_slice(&2u32.to_le_bytes());
        desc1d[8..12].copy_from_slice(&5768u32.to_le_bytes());
        desc1d[20..24].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(0x10380, &desc1d).unwrap();

        let srv1d = Win64Args {
            r8: 0x10380,
            r9: 0x20000 + 60 * 32,
            ..srv
        };

        assert_eq!(
            rtv_method("CreateSrv", &state, &objects, &srv1d, &mut memory).unwrap(),
            0
        );

        memory.write_u32(0x10380 + 20, 0).unwrap();
        assert!(rtv_method("CreateSrv", &state, &objects, &srv1d, &mut memory).is_err());

        let mut uav_desc = [0u8; 40];
        uav_desc[4..8].copy_from_slice(&1u32.to_le_bytes()); // BUFFER
        uav_desc[16..20].copy_from_slice(&4u32.to_le_bytes()); // NumElements at +16
        uav_desc[20..24].copy_from_slice(&16u32.to_le_bytes()); // Stride at +20
        memory.write_bytes(0x10340, &uav_desc).unwrap();
        memory.write_u64(0x8000 + 40, 0x20000 + 62 * 32).unwrap();
        let uav = Win64Args {
            r8: 0,
            r9: 0x10340,
            ..srv
        };
        assert_eq!(
            rtv_method("CreateUav", &state, &objects, &uav, &mut memory).unwrap(),
            0
        );
        memory.write_u32(0x10340 + 28, 1).unwrap(); // upper half of CounterOffset
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err());
        let cbv = Win64Args {
            rdx: 0,
            r8: 0x20000 + 61 * 32,
            r9: 0,
            ..srv
        };
        assert_eq!(
            rtv_method("CreateCbv", &state, &objects, &cbv, &mut memory).unwrap(),
            0
        );
        let invalid = Win64Args {
            r9: 0x20000 + 64 * 32,
            ..srv
        };
        assert!(rtv_method("CreateSrv", &state, &objects, &invalid, &mut memory).is_err());
        memory.write_u32(0x10300 + 20, 0).unwrap();
        assert!(rtv_method("CreateSrv", &state, &objects, &srv, &mut memory).is_err());
    }

    #[test]
    fn phoenix_copy_descriptors_view_heap_preserves_slot_identity() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap();
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        // Two 4-slot DSV heaps via standard 16-byte descriptor.
        let mut heap_desc = [0u8; 16];
        heap_desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        heap_desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        heap_desc[12..16].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(0x10200, &heap_desc).unwrap();
        let heap_args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        new_rtv_heap_inner(
            &state,
            &objects,
            &[0; 11],
            &heap_args,
            &mut memory,
            HeapLayout::Standard16,
        )
        .unwrap();
        let src_heap = memory.read_u64(0x10108).unwrap();
        new_rtv_heap_inner(
            &state,
            &objects,
            &[0; 11],
            &heap_args,
            &mut memory,
            HeapLayout::Standard16,
        )
        .unwrap();
        let dst_heap = memory.read_u64(0x10108).unwrap();
        assert_ne!(src_heap, dst_heap);
        let (src_base, dst_base) = {
            let o = objects.lock().unwrap();
            (
                o.0.get(&src_heap).unwrap().rtv.as_ref().unwrap().base,
                o.0.get(&dst_heap).unwrap().rtv.as_ref().unwrap().base,
            )
        };
        // Distinct identities, plus DSV metadata on the second slot.
        let first = GraphicsHandle::from_u64(0x2_0000_0001);
        let second = GraphicsHandle::from_u64(0x2_0000_0002);
        {
            let mut o = objects.lock().unwrap();
            let r = o.0.get_mut(&src_heap).unwrap().rtv.as_mut().unwrap();
            r.slots[0] = Some((0xAAAA, first));
            r.slots[1] = Some((0xBBBB, second));
            r.dsv_views[1] = Some(DsvViewMeta {
                format: 40,
                flags: 2,
                mip_slice: 3,
            });
        }
        // One dst range of 2 at dst slot 1, one src range of 2 at src slot 0.
        memory.write_u64(0x10400, dst_base + 32).unwrap();
        memory.write_u32(0x10420, 2).unwrap();
        memory.write_u64(0x10440, src_base).unwrap();
        memory.write_u32(0x10460, 2).unwrap();
        memory.write_u64(0x8000 + 40, 1).unwrap();
        memory.write_u64(0x8000 + 48, 0x10440).unwrap();
        memory.write_u64(0x8000 + 56, 0x10460).unwrap();
        memory.write_u64(0x8000 + 64, 3).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 1,
            r8: 0x10400,
            r9: 0x10420,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method("CopyDescriptors", &state, &objects, &args, &mut memory).unwrap(),
            0
        );
        {
            let o = objects.lock().unwrap();
            let src = o.0.get(&src_heap).unwrap().rtv.as_ref().unwrap();
            let dst = o.0.get(&dst_heap).unwrap().rtv.as_ref().unwrap();
            assert_eq!(dst.slots[1], Some((0xAAAA, first)));
            assert_eq!(dst.slots[2], Some((0xBBBB, second)));
            assert_eq!(dst.dsv_views[2], src.dsv_views[1]);
            assert_eq!(dst.slots[0], None);
            assert_eq!(dst.slots[3], None);
        }
        // Kind separation: ty=2 (RTV) against DSV heaps faults, writes nothing.
        memory.write_u64(0x8000 + 64, 2).unwrap();
        assert!(rtv_method("CopyDescriptors", &state, &objects, &args, &mut memory).is_err());
        {
            let o = objects.lock().unwrap();
            let dst = o.0.get(&dst_heap).unwrap().rtv.as_ref().unwrap();
            assert_eq!(dst.slots[1], Some((0xAAAA, first)));
            assert_eq!(dst.slots[2], Some((0xBBBB, second)));
        }
        // Overlapping same-heap copy observes the pre-copy snapshot:
        // src[0..2] -> dst[1..3] yields [A, A, B, None], not a smeared [A, A, A, None].
        memory.write_u64(0x8000 + 64, 3).unwrap();
        memory.write_u64(0x10400, src_base + 32).unwrap();
        memory.write_u64(0x10440, src_base).unwrap();
        assert_eq!(
            rtv_method("CopyDescriptors", &state, &objects, &args, &mut memory).unwrap(),
            0
        );
        {
            let o = objects.lock().unwrap();
            let src = o.0.get(&src_heap).unwrap().rtv.as_ref().unwrap();
            assert_eq!(src.slots[0], Some((0xAAAA, first)));
            assert_eq!(src.slots[1], Some((0xAAAA, first)));
            assert_eq!(src.slots[2], Some((0xBBBB, second)));
            assert_eq!(src.slots[3], None);
        }
    }

    #[test]
    fn phoenix_cxxxvi_zero_mip_null_policy() {
        let zero = [0u32; 5];

        // Every texture/buffer SRV family is admitted only as a null view with
        // the observed R32_UINT format and the default component mapping.
        // Raytracing acceleration structures share the enum range but are not
        // a zero-filled texture union, so dimension 11 is never admitted here.
        for dimension in 1..=10 {
            assert!(
                experimental_zero_mip_null_srv(true, 42, dimension, 5768, &zero),
                "dimension {dimension}"
            );
        }
        assert!(experimental_zero_mip_null_srv(true, 42, 2, 5768, &zero));
        assert!(experimental_zero_mip_null_srv(true, 42, 4, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(false, 42, 2, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 28, 2, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 0, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 11, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 12, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 2, 0, &zero));
        // Every word the dimension defines must be zero, including the fifth
        // word (buffer flags, Texture2DArray plane slice, cube-array counts).
        assert!(!experimental_zero_mip_null_srv(
            true,
            42,
            2,
            5768,
            &[1, 0, 0, 0, 0]
        ));
        assert!(!experimental_zero_mip_null_srv(
            true,
            42,
            2,
            5768,
            &[0, 0, 0, 0, 1]
        ));
    }

    #[test]
    fn phoenix_cxliii_raw_srv_parser() {
        let mut raw = [0u8; 48];

        raw[0..4].copy_from_slice(&39u32.to_le_bytes());
        raw[4..8].copy_from_slice(&1u32.to_le_bytes());
        raw[8..12].copy_from_slice(&5768u32.to_le_bytes());
        raw[24..28].copy_from_slice(&256u32.to_le_bytes());
        raw[32..36].copy_from_slice(&1u32.to_le_bytes());
        raw[36..40].copy_from_slice(&0xffffu32.to_le_bytes());
        raw[40..48].copy_from_slice(&0x100000u64.to_le_bytes());

        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x100000, 0, 256)));
        raw[36..40].copy_from_slice(&0u32.to_le_bytes());
        raw[24..28].copy_from_slice(&38u32.to_le_bytes());
        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x100000, 0, 38)));
        raw[36..40].copy_from_slice(&7u32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());
        raw[36..40].copy_from_slice(&0xffffu32.to_le_bytes());

        raw[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());

        raw[32..36].copy_from_slice(&1u32.to_le_bytes());
        raw[24..28].copy_from_slice(&0u32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());

        // PHOENIX_V82: the boot flow was measured creating the same
        // 32-element R32 raw view at a second base with extension word
        // 0x3ff, which the earlier predicate refused. The word is not
        // interpreted, so it parses exactly like 0 and 0xffff; a value
        // outside the observed set still refuses.
        raw[24..28].copy_from_slice(&32u32.to_le_bytes());
        raw[36..40].copy_from_slice(&0x3ffu32.to_le_bytes());
        raw[40..48].copy_from_slice(&0x1d1d36de20u64.to_le_bytes());
        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x1d1d36de20, 0, 32)));
        raw[36..40].copy_from_slice(&0x3feu32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_cxl_uav_union_words_are_dimension_specific() {
        // Documented D3D12_*_UAV member sizes in 32-bit words. A Buffer is the
        // widest member; the array and 3D members differ from the SRV table.
        let cases = [
            (1, 7),
            (2, 1),
            (3, 3),
            (4, 2),
            (5, 4),
            (6, 1),
            (7, 2),
            (8, 3),
        ];
        for (dimension, words) in cases {
            assert_eq!(
                uav_union_words(dimension),
                Some(words),
                "dimension {dimension}"
            );
        }
        for dimension in [0, 9, 11, 12] {
            assert_eq!(uav_union_words(dimension), None, "dimension {dimension}");
        }

        // A Texture2D description at the very end of a mapped page has room for
        // the header and its two union words but not for the wider Buffer
        // member. The bounded reader must succeed for Texture2D and fault for
        // Buffer, proving the union size follows the active dimension.
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x21000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let tail = 0x21000 + 4096 - 16;
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&42u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        memory.write_bytes(tail, &desc).unwrap();
        let fields = read_uav_fields(&memory, tail, 4).unwrap();
        assert_eq!(fields[..4], [42, 4, 0, 0]);
        assert!(fields[4..].iter().all(|&word| word == 0));
        assert!(read_uav_fields(&memory, tail, 1).is_err());
    }

    #[test]
    fn phoenix_cxl_zero_filled_null_uav_policy() {
        let zero = [0u32; 9];
        // Every documented UAV dimension is admitted, including BUFFER (1).
        for dimension in 1..=8 {
            assert!(
                experimental_zero_filled_null_uav(true, 42, dimension, &zero),
                "dimension {dimension}"
            );
        }
        assert!(!experimental_zero_filled_null_uav(false, 42, 4, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 28, 4, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 42, 0, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 42, 9, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 42, 11, &zero));

        // A nonzero word the active member defines rejects the admission.
        let mut texture = [0u32; 9];
        texture[2] = 1; // MipSlice
        assert!(!experimental_zero_filled_null_uav(true, 42, 4, &texture));
        let mut buffer = [0u32; 9];
        buffer[8] = 1; // Flags, the seventh union word
        assert!(!experimental_zero_filled_null_uav(true, 42, 1, &buffer));

        // Words beyond the active member are undefined and ignored, so a
        // reused description buffer cannot reject a valid Texture2D null view.
        let mut stale = [0u32; 9];
        stale[4] = 0xdead_beef;
        assert!(experimental_zero_filled_null_uav(true, 42, 4, &stale));
    }

    #[test]
    fn phoenix_cxl_create_uav_null_descriptions_and_destination_checks() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000, 0x22000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap();
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();

        // One CBV/SRV/UAV heap and one sampler heap, both owned by the device.
        for (desc, ty, base) in [(0x10200u64, 0u32, 0x20000u64), (0x10240, 1, 0x22000)] {
            let mut heap = [0u8; 32];
            heap[0..4].copy_from_slice(&ty.to_le_bytes());
            heap[4..8].copy_from_slice(&64u32.to_le_bytes());
            heap[8..12].copy_from_slice(&1u32.to_le_bytes());
            heap[16..24].copy_from_slice(&base.to_le_bytes());
            heap[24..32].copy_from_slice(&2048u64.to_le_bytes());
            memory.write_bytes(desc, &heap).unwrap();
            let args = Win64Args {
                rcx: device,
                rdx: desc,
                r8: 0x10040,
                r9: 0x10108,
                rsp: 0x8000,
            };
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                0
            );
        }

        let uav = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0,
            r9: 0x10400,
            rsp: 0x8000,
        };
        // Null Texture2D: R8G8B8A8_UNORM, mip 0, plane 0.
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&28u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        memory.write_bytes(uav.r9, &desc).unwrap();
        memory.write_u64(0x8000 + 40, 0x20000 + 5 * 32).unwrap();
        assert_eq!(
            rtv_method("CreateUav", &state, &objects, &uav, &mut memory).unwrap(),
            0
        );

        // A nonzero mip on the null Texture2D description is rejected.
        desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(uav.r9, &desc).unwrap();
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err());

        // A null structured Buffer is accepted, but a counter offset without a
        // counter resource is rejected.
        let mut buffer = [0u8; 36];
        buffer[4..8].copy_from_slice(&1u32.to_le_bytes());
        buffer[16..20].copy_from_slice(&4u32.to_le_bytes());
        buffer[20..24].copy_from_slice(&16u32.to_le_bytes());
        memory.write_bytes(uav.r9, &buffer).unwrap();
        assert_eq!(
            rtv_method("CreateUav", &state, &objects, &uav, &mut memory).unwrap(),
            0
        );
        buffer[28..32].copy_from_slice(&4096u32.to_le_bytes());
        memory.write_bytes(uav.r9, &buffer).unwrap();
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err());

        // Destination must be an increment-aligned slot of a CBV/SRV/UAV heap
        // owned by this device.
        let mut valid_desc = desc;
        valid_desc[8..12].copy_from_slice(&0u32.to_le_bytes());
        memory.write_bytes(uav.r9, &valid_desc).unwrap();
        for dest in [
            0x20000 + 6 * 32 + 1, // misaligned
            0x20000 + 64 * 32,    // outside the heap
            0x22000,              // sampler heap
            0x21000,              // unmapped
        ] {
            memory.write_u64(0x8000 + 40, dest).unwrap();
            assert!(
                rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err(),
                "destination {dest:#x}"
            );
        }
    }

    #[test]
    fn stencil_srv_accepts_only_single_sample_typeless_2d_resource() {
        assert!(stencil_srv_resource_compatible(
            19,
            ResourceDimension::Texture2D,
            Some(1)
        ));
        assert!(!stencil_srv_resource_compatible(
            20,
            ResourceDimension::Texture2D,
            Some(1)
        ));
        assert!(!stencil_srv_resource_compatible(
            19,
            ResourceDimension::Buffer,
            Some(1)
        ));
        assert!(!stencil_srv_resource_compatible(
            19,
            ResourceDimension::Texture2D,
            Some(4)
        ));
        assert!(!stencil_srv_resource_compatible(
            19,
            ResourceDimension::Texture2D,
            None
        ));
    }

    #[test]
    fn v368_typeless_dsv_view_admits_documented_texture2d_variations() {
        // Combined depth/stencil view (DXGI 20), plain and read-only.
        assert!(v368_typeless_dsv_view_accepted(20, 3, 0, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(20, 3, 1, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(20, 3, 2, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(20, 3, 3, 0, 4));
        // Depth-only typed view (DXGI 40 D32_FLOAT), read-only depth,
        // mip slice 2 of 4.
        assert!(v368_typeless_dsv_view_accepted(40, 3, 0, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(40, 3, 1, 2, 4));
        // A DSV cannot use a typeless format (Microsoft Learn,
        // D3D12_DEPTH_STENCIL_VIEW_DESC remarks): 19 (resource typeless),
        // 21 and 22 (SRV-only typeless planes) all reject.
        assert!(!v368_typeless_dsv_view_accepted(19, 3, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(21, 3, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(22, 3, 0, 0, 1));
        // READ_ONLY_STENCIL on the stencil-less depth-only format rejects.
        assert!(!v368_typeless_dsv_view_accepted(40, 3, 2, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(40, 3, 3, 0, 1));
        // Outside the bounded case: other formats, dimensions, flag bits,
        // and mip slices at or past the resource's mip count.
        assert!(!v368_typeless_dsv_view_accepted(28, 3, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 4, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 3, 4, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 3, 0, 1, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 3, 0, 4, 4));
    }

    #[test]
    fn phoenix_cxxxix_srv_dimension_table_covers_the_documented_values() {
        let cases = [
            (1, SrvDimension::Buffer),
            (2, SrvDimension::Texture1D),
            (3, SrvDimension::Texture1DArray),
            (4, SrvDimension::Texture2D),
            (5, SrvDimension::Texture2DArray),
            (6, SrvDimension::Texture2DMs),
            (7, SrvDimension::Texture2DMsArray),
            (8, SrvDimension::Texture3D),
            (9, SrvDimension::TextureCube),
            (10, SrvDimension::TextureCubeArray),
            (11, SrvDimension::RaytracingAccelerationStructure),
        ];
        for (raw, expected) in cases {
            assert_eq!(srv_dimension_from_d3d12(raw), Some(expected));
        }
        assert_eq!(srv_dimension_from_d3d12(0), None);
        assert_eq!(srv_dimension_from_d3d12(12), None);
        // Only a 2D texture satisfies the executing 2D sample contract.
        assert!(SrvDimension::Texture2D.supports_texture2d_sample());
        for dimension in [
            SrvDimension::Buffer,
            SrvDimension::Texture1D,
            SrvDimension::Texture1DArray,
            SrvDimension::Texture2DArray,
            SrvDimension::Texture2DMs,
            SrvDimension::Texture2DMsArray,
            SrvDimension::Texture3D,
            SrvDimension::TextureCube,
            SrvDimension::TextureCubeArray,
            SrvDimension::RaytracingAccelerationStructure,
        ] {
            assert!(!dimension.supports_texture2d_sample(), "{dimension:?}");
        }
    }

    #[test]
    fn phoenix_cxxxix_srv_union_sizes_verify_every_defined_word() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Texture2DArray defines five words; a nonzero plane slice must remain
        // visible to the zero-filled null check instead of being truncated.
        let mut plane = [0u8; 40];
        plane[16..20].copy_from_slice(&7u32.to_le_bytes());
        plane[20..24].copy_from_slice(&1u32.to_le_bytes());
        plane[32..36].copy_from_slice(&9u32.to_le_bytes());
        memory.write_bytes(0x10000, &plane).unwrap();
        let words = read_srv_fields(&memory, 0x10000, 5, false).unwrap();
        assert_eq!(words, [7, 1, 0, 0, 9]);
        // Texture3D defines two words; the trailing words stay zero.
        let mut cube = [0u8; 32];
        cube[16..20].copy_from_slice(&9u32.to_le_bytes());
        cube[20..24].copy_from_slice(&2u32.to_le_bytes());
        cube[24..28].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        memory.write_bytes(0x10100, &cube).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10100, 8, false).unwrap(),
            [9, 2, 0, 0, 0]
        );
        // Raytracing acceleration structures carry an eight-byte GPU address.
        let mut accel = [0u8; 32];
        accel[16..24].copy_from_slice(&0x1234u64.to_le_bytes());
        memory.write_bytes(0x10200, &accel).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10200, 11, false).unwrap()[..2],
            [0x1234, 0]
        );
    }

    #[test]
    fn phoenix_cxxxix_shader_container_and_fingerprint_diagnostics() {
        assert_eq!(shader_container_kind(b"XR2S-payload"), "XR2S");
        assert_eq!(shader_container_kind(b"DXBC-payload"), "DXBC");
        assert_eq!(shader_container_kind(b"DXIL-payload"), "DXIL");
        assert_eq!(shader_container_kind(b"abcd-payload"), "unknown");
        assert_eq!(shader_fingerprint(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(shader_fingerprint(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(
            shader_fingerprint(b"x9-varying-vs"),
            shader_fingerprint(b"x9-varying-vs\0")
        );
    }

    #[test]
    fn phoenix_cxxxii_desktop_and_opt_in_packed_srv_offsets() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut desktop = [0u8; 40];
        desktop[12..16].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        desktop[16..20].copy_from_slice(&2u32.to_le_bytes());
        desktop[20..24].copy_from_slice(&3u32.to_le_bytes());
        memory.write_bytes(0x10000, &desktop).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10000, 4, false).unwrap()[..2],
            [2, 3]
        );
        assert!(read_srv_fields(&memory, 0x10000, 4, true).is_err());
        let mut packed = [0u8; 32];
        packed[12..16].copy_from_slice(&4u32.to_le_bytes());
        packed[16..20].copy_from_slice(&5u32.to_le_bytes());
        memory.write_bytes(0x10100, &packed).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10100, 3, true).unwrap()[..2],
            [4, 5]
        );
        // The expanded desktop table reads Texture1DArray at byte 16 as well;
        // dimension 3 remains the packed-layout Texture2D spelling.
        assert_eq!(
            read_srv_fields(&memory, 0x10100, 3, false).unwrap()[..2],
            [5, 0]
        );
        assert!(read_srv_fields(&memory, 0x10100, 12, false).is_err());
    }

    #[test]
    fn phoenix_cxxx_guest_rtv_dsv_ranges_and_desktop_heap() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000, 0x21000, 0x22000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let vt = [0u64; 11];
        for (ty, base) in [(2u32, 0x20000u64), (3, 0x21000)] {
            let mut raw = [0u8; 32];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[4..8].copy_from_slice(&64u32.to_le_bytes());
            raw[16..24].copy_from_slice(&base.to_le_bytes());
            raw[24..32].copy_from_slice(&2048u64.to_le_bytes());
            memory.write_bytes(args.rdx, &raw).unwrap();
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &vt,
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                0
            );
            let heap = memory.read_u64(args.r9).unwrap();
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvCpuStart",
                    &mut memory,
                    [heap, 0x10110, 0, 0]
                ),
                0x10110
            );
            assert_eq!(memory.read_u64(0x10110).unwrap(), base);
            assert_eq!(
                rtv_slot(&objects.lock().unwrap(), base + 63 * RTV_INCREMENT),
                Some((heap, 63))
            );
            assert_eq!(
                rtv_slot(&objects.lock().unwrap(), base + 64 * RTV_INCREMENT),
                None
            );
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvIncrement",
                    &mut memory,
                    [device, ty as u64, 0, 0]
                ),
                32
            );
            assert_eq!(
                call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
                0
            );
        }
        let mut shader_desc = [0u8; 32];
        shader_desc[4..8].copy_from_slice(&64u32.to_le_bytes());
        shader_desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        shader_desc[16..24].copy_from_slice(&0x22000u64.to_le_bytes());
        shader_desc[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(args.rdx, &shader_desc).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &vt,
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            0
        );
        let shader_heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "RtvCpuStart",
                &mut memory,
                [shader_heap, 0x10110, 0, 0]
            ),
            0x10110
        );
        assert_eq!(memory.read_u64(0x10110).unwrap(), 0x22000);
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "HeapGpuStart",
                &mut memory,
                [shader_heap, 0x10118, 0, 0]
            ),
            0x10118
        );
        assert_ne!(memory.read_u64(0x10118).unwrap() & (1 << 63), 0);
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, 0x22000 + 63 * 32)
                .unwrap()
                .1,
            63
        );
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [shader_heap, 0, 0, 0]
            ),
            0
        );
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&2u32.to_le_bytes());
        raw[4..8].copy_from_slice(&100_000u32.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &vt,
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&heap)
                .unwrap()
                .rtv
                .as_ref()
                .unwrap()
                .slots
                .len(),
            100_000
        );
        let first_base = objects
            .lock()
            .unwrap()
            .0
            .get(&heap)
            .unwrap()
            .rtv
            .as_ref()
            .unwrap()
            .base;
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &vt,
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let second = memory.read_u64(args.r9).unwrap();
        let second_base = objects
            .lock()
            .unwrap()
            .0
            .get(&second)
            .unwrap()
            .rtv
            .as_ref()
            .unwrap()
            .base;
        assert!(second_base >= first_base + 100_000 * RTV_INCREMENT);
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [second, 0, 0, 0]
            ),
            0
        );
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [device, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn phoenix_cxxx_invalid_ranges_and_overflow() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let args = Win64Args {
            rcx: memory.read_u64(0x10100).unwrap(),
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let mut raw = [0u8; 32];
        raw[0..4].copy_from_slice(&2u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[24..32].copy_from_slice(&2048u64.to_le_bytes());
        for base in [0x20000u64, u64::MAX - 31, 0x10001] {
            raw[16..24].copy_from_slice(&base.to_le_bytes());
            memory.write_bytes(args.rdx, &raw).unwrap();
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                INVALID
            );
            assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
        }
        raw[16..24].copy_from_slice(&0x10000u64.to_le_bytes());
        raw[24..32].copy_from_slice(&32u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            INVALID
        );
    }

    fn call(
        registry: &ImportRegistry,
        module: &str,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        let binding = registry.binding(module, name).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);

        (binding.handler)(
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

    fn setup() -> (ImportRegistry, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));

        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);

        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        memory.write_bytes(0x10000, &DEVICE).unwrap();
        memory.write_bytes(0x10020, &QUEUE).unwrap();
        memory.write_bytes(0x10040, &ALLOCATOR).unwrap();
        memory.write_bytes(0x10060, &UNKNOWN).unwrap();

        (registry, memory)
    }

    #[test]
    fn phoenix_cxvii_custom_heap_properties() {
        let (r, mut m) = setup();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let out = 0x10200;
        for (kind, cpu_page) in [(1u64, 1u32), (2, 3), (3, 3)] {
            for args in [[d, out, 1, kind], [out, d, 1, kind]] {
                m.write_bytes(out, &[0xa5; 24]).unwrap();
                assert_eq!(
                    call(&r, PRIVATE, "DeviceGetCustomHeapProperties", &mut m, args),
                    out
                );
                for (i, expected) in [4u32, cpu_page, 1, 1, 1].iter().enumerate() {
                    assert_eq!(m.read_u32(out + i as u64 * 4).unwrap(), *expected);
                }
                assert_eq!(m.read_u32(out + 20).unwrap(), 0xa5a5a5a5);
            }
        }
        let b = r.binding(PRIVATE, "DeviceGetCustomHeapProperties").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        for args in [
            [out, 0x123, 1, 1],
            [d, d, 1, 1],
            [out, d, 2, 1],
            [out, d, 1, 4],
            [d + 8, d, 1, 1],
        ] {
            m.write_bytes(out, &[0x5a; 24]).unwrap();
            assert!(
                (b.handler)(
                    &Win64Args {
                        rcx: args[0],
                        rdx: args[1],
                        r8: args[2],
                        r9: args[3],
                        rsp: 0x8000,
                    },
                    &mut cpu,
                    &mut m
                )
                .is_err()
            );
            assert_eq!(m.read_u32(out).unwrap(), 0x5a5a5a5a);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_unknown2_device_init_answers() {
        // Unknown #2 dispatch (+0xD0 = slot 26) is the device's
        // GetCustomHeapProperties; the init chain around it probes
        // CheckFeatureSupport and then feeds the returned CUSTOM
        // heap properties into CreateCommittedResource. Pin the
        // documented answers for that chain.
        let (r, mut m) = setup();
        m.map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let out = 0x10200u64;
        // OPTIONS is a 60-byte struct: size 60 answers S_OK and the
        // word past the struct is not written; legacy size 64 stays
        // accepted for older synthetic fixtures.
        m.write_bytes(out, &[0xa5; 80]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 0, out, 60]
            ),
            0
        );
        assert_eq!(m.read_u32(out + 36).unwrap(), 40); // MaxGPUVirtualAddressBitsPerResource
        assert_eq!(m.read_u32(out + 56).unwrap(), 1); // ResourceHeapTier
        assert_eq!(m.read_u32(out + 60).unwrap(), 0xa5a5a5a5);
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 0, out, 64]
            ),
            0
        );
        // FORMAT_INFO (5): plane count 1 for an admitted format.
        m.write_u32(out, 28).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 5, out, 8]
            ),
            0
        );
        assert_eq!(m.read_u8(out + 4).unwrap(), 1);
        // GPU_VIRTUAL_ADDRESS_SUPPORT (6): 40/40, matching OPTIONS.
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 6, out, 8]
            ),
            0
        );
        assert_eq!(m.read_u32(out).unwrap(), 40);
        assert_eq!(m.read_u32(out + 4).unwrap(), 40);
        // ROOT_SIGNATURE (12): in/out version clamped to supported 1.
        m.write_u32(out, 3).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 12, out, 4]
            ),
            0
        );
        assert_eq!(m.read_u32(out).unwrap(), 1);
        // OPTIONS2 (18): depth bounds supported, sample positions tier 0.
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 18, out, 8]
            ),
            0
        );
        assert_eq!(m.read_u32(out).unwrap(), 1);
        assert_eq!(m.read_u32(out + 4).unwrap(), 0);
        // OPTIONS3 (21): copy-queue timestamps supported, rest zero.
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 21, out, 20]
            ),
            0
        );
        assert_eq!(m.read_u32(out).unwrap(), 1);
        assert_eq!(m.read_u32(out + 4).unwrap(), 0);
        // EXISTING_HEAPS (22): S_OK with Supported = FALSE.
        m.write_u32(out, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "DeviceCheckFeatureSupport",
                &mut m,
                [d, 22, out, 4]
            ),
            0
        );
        assert_eq!(m.read_u32(out).unwrap(), 0);

        // The CUSTOM record slot 26 returns for an upload heap
        // (CUSTOM/WRITE_BACK/L0/masks 1,1) feeds CreateCommittedResource
        // directly and maps back to the upload abstract type.
        m.write_bytes(0x10080, &RESOURCE).unwrap();
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes()); // BUFFER
        desc[16..24].copy_from_slice(&16u64.to_le_bytes());
        desc[24..28].copy_from_slice(&1u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[44..48].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        for (word0, word1, init) in [
            (4u32, 3u32, u64::from(GENERIC_READ)), // CUSTOM+WRITE_BACK -> upload
            (4, 1, 0x400),                         // CUSTOM+NOT_AVAILABLE -> default
        ] {
            let mut heap = [0u8; 20];
            for (i, w) in [word0, word1, 1u32, 1, 1].iter().enumerate() {
                heap[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(0x10400, &heap).unwrap();
            m.write_u64(0x8028, init).unwrap();
            m.write_u64(0x8030, 0).unwrap();
            m.write_u64(0x8038, 0x10080).unwrap();
            m.write_u64(0x8040, 0x10120).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommittedResource",
                    &mut m,
                    [d, 0x10400, 0, 0x10300]
                ),
                0,
                "CUSTOM heap word0={word0} cpu_page={word1} must be admitted"
            );
            assert_ne!(m.read_u64(0x10120).unwrap(), 0);
        }
        // Two created resources still hold device references.
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 2);
    }

    #[test]
    fn phoenix_device_com_lifetime() {
        let (r, mut m) = setup();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();
        assert_ne!(device, 0);

        let vtable = m.read_u64(device).unwrap();
        assert_ne!(vtable, 0);

        for i in [0u64, 1, 2, 7, 8, 9] {
            assert_ne!(m.read_u64(vtable + i * 8).unwrap(), 0);
        }

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "QueryInterface",
                &mut m,
                [device, 0x10060, 0x10108, 0]
            ),
            0
        );

        assert_eq!(m.read_u64(0x10108).unwrap(), device);

        assert_eq!(call(&r, PRIVATE, "AddRef", &mut m, [device, 0, 0, 0]), 3);

        for expected in [2, 1, 0] {
            assert_eq!(
                call(&r, PRIVATE, "Release", &mut m, [device, 0, 0, 0]),
                expected
            );
        }
    }

    #[test]
    fn phoenix_cxviii_single_node_queue() {
        let (r, mut m) = setup();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        for ty in [0u32, 2, 3] {
            let desc = 0x10200;
            let mut raw = [0u8; 16];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[12..16].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(desc, &raw).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandQueue",
                    &mut m,
                    [d, desc, 0x10020, 0x10108]
                ),
                0
            );
            let q = m.read_u64(0x10108).unwrap();
            assert_ne!(q, 0);
            for args in [[q, 0x10300, 0, 0], [0x10300, q, 0, 0]] {
                m.write_bytes(0x10300, &[0xa5; 20]).unwrap();
                assert_eq!(call(&r, PRIVATE, "QueueGetDesc", &mut m, args), 0x10300);
                let mut observed = [0u8; 16];
                m.read_bytes(0x10300, &mut observed).unwrap();
                assert_eq!(observed, raw);
                assert_eq!(m.read_u32(0x10310).unwrap(), 0xa5a5a5a5);
            }
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [q, 0, 0, 0]), 0);
            for offset in [4u64, 8, 12] {
                m.write_bytes(desc, &raw).unwrap();
                m.write_u32(desc + offset, 2).unwrap();
                m.write_u64(0x10108, u64::MAX).unwrap();
                assert_eq!(
                    call(
                        &r,
                        PRIVATE,
                        "CreateCommandQueue",
                        &mut m,
                        [d, desc, 0x10020, 0x10108]
                    ),
                    UNSUPPORTED
                );
                assert_eq!(m.read_u64(0x10108).unwrap(), 0);
            }
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_queue_allocator_ownership() {
        let (r, mut m) = setup();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();

        m.write_bytes(0x10200, &[0; 16]).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [device, 0x10200, 0x10020, 0x10108]
            ),
            0
        );

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [device, 0, 0x10040, 0x10110]
            ),
            0
        );

        let queue = m.read_u64(0x10108).unwrap();
        let allocator = m.read_u64(0x10110).unwrap();

        assert_ne!(queue, 0);
        assert_ne!(allocator, 0);
        assert_ne!(queue, allocator);

        // Children retain the parent device.
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [device, 0, 0, 0]), 2);

        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [queue, 0, 0, 0]), 0);

        assert_eq!(
            call(&r, PRIVATE, "Release", &mut m, [allocator, 0, 0, 0]),
            0
        );

        assert_eq!(call(&r, PRIVATE, "AddRef", &mut m, [device, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_device_rejects_unknown_interface() {
        let (r, mut m) = setup();

        m.write_bytes(0x10080, &[0xff; 16]).unwrap();
        m.write_u64(0x10100, u64::MAX).unwrap();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10080, 0x10100]
            ),
            NO_INTERFACE
        );

        assert_eq!(m.read_u64(0x10100).unwrap(), 0);
    }

    #[test]
    fn phoenix_cxix_local_shared_fence() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10020, &QUEUE).unwrap();
        m.write_bytes(0x100c0, &FENCE).unwrap();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            11
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (6, "ObjectSetName"),
            (7, "ChildGetDevice"),
            (8, "FenceCompleted"),
            (9, "FenceSetEvent"),
            (10, "FenceSignal"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        m.write_u64(0x8028, 0x10120).unwrap();
        let mut a = Win64Args {
            rcx: d,
            rdx: 0,
            r8: 1,
            r9: 0x100c0,
            rsp: 0x8000,
        };
        m.write_u64(0x10120, u64::MAX).unwrap();
        assert_eq!(
            cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, false).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10120).unwrap(), 0);
        for flags in [2, 3, 4, 8] {
            a.r8 = flags;
            m.write_u64(0x10120, u64::MAX).unwrap();
            assert_eq!(
                cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                UNSUPPORTED
            );
            assert_eq!(m.read_u64(0x10120).unwrap(), 0);
        }
        a.r8 = 1;
        a.r9 = 0x10020;
        assert_eq!(
            cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            NO_INTERFACE
        );
        assert_eq!(m.read_u64(0x10120).unwrap(), 0);
        a.r9 = 0x100c0;
        assert_eq!(
            cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            0
        );
        let f = m.read_u64(0x10120).unwrap();
        assert_ne!(f, 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q, f, 7, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 7);
        // Slot 12: stable per-fence cell address holding the completed value.
        let cell = call(&r, PRIVATE, "FenceCompletedCell", &mut m, [f, 0, 0, 0]);
        assert_ne!(cell, 0);
        assert_eq!(m.read_u64(cell).unwrap(), 7);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompletedCell", &mut m, [f, 0, 0, 0]),
            cell
        );
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q, f, 9, 0]), 0);
        assert_eq!(m.read_u64(cell).unwrap(), 9);
        assert_eq!(call(&r, PRIVATE, "FenceSignal", &mut m, [f, 11, 0, 0]), 0);
        assert_eq!(m.read_u64(cell).unwrap(), 11);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]),
            11
        );
        assert_eq!(m.read_u64(cell).unwrap(), 11);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [f, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [q, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_cxxi_cache_order() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &CXX_LIST_X).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for ty in [0u32, 2] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, ty as u64, 0x10040, 0x10108]
                ),
                0
            );
            let alloc = m.read_u64(0x10108).unwrap();
            let mut desc = [0u8; 16];
            for (i, w) in [ty, 2, 1, 0].iter().enumerate() {
                desc[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(0x10200, &desc).unwrap();
            m.write_u64(0x8028, 0x10080).unwrap();
            m.write_u64(0x8030, 0x10110).unwrap();
            let args = Win64Args {
                rcx: d,
                rdx: 0x10200,
                r8: alloc,
                r9: 0,
                rsp: 0x8000,
            };
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &args, &mut m, true).unwrap(),
                0
            );
            let list = m.read_u64(0x10110).unwrap();
            m.write_u64(0x8028, 0xffffffffff00).unwrap();
            let (shader, gpu, ctrl) = if ty == 0 {
                (0x700000, 0xc3c0, 0x80020000)
            } else {
                (0x100000, 0xc380, 0x20000)
            };
            let a = Win64Args {
                rcx: list,
                rdx: shader,
                r8: 0,
                r9: 0,
                rsp: 0x8000,
            };
            assert!(cxxi_cache_order(&state, &objects, 132, &a, &m, false).is_err());
            assert!(cxxi_cache_order(&state, &objects, 131, &a, &m, true).is_err());
            assert_eq!(
                cxxi_cache_order(&state, &objects, 132, &a, &m, true).unwrap(),
                0
            );
            let b = Win64Args {
                rcx: list,
                rdx: gpu,
                r8: ctrl,
                r9: 0,
                rsp: 0x8000,
            };
            assert_eq!(
                cxxi_cache_order(&state, &objects, 131, &b, &m, true).unwrap(),
                0
            );
            assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
            assert!(cxxi_cache_order(&state, &objects, 132, &a, &m, true).is_err());
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_cxxiii_large_list_pool() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &LIST).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (9, "ListClose"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        // Two independently owned pools, using the six-argument Xbox ABI.
        // Close each list before recording another with the same allocator.
        let mut pools: Vec<(u64, Vec<u64>)> = Vec::new();
        for (kind, count) in [(0u32, 512usize), (2u32, 64usize)] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, kind as u64, 0x10040, 0x10108]
                ),
                0
            );
            let alloc = m.read_u64(0x10108).unwrap();
            let mut desc = [0u8; 16];
            for (i, w) in [kind, 6, 1, 0].iter().enumerate() {
                desc[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(0x10200, &desc).unwrap();
            m.write_u64(0x8028, 0x10080).unwrap();
            m.write_u64(0x8030, 0x10110).unwrap();
            let a = Win64Args {
                rcx: d,
                rdx: 0x10200,
                r8: alloc,
                r9: 0,
                rsp: 0x8000,
            };
            if kind == 2 {
                let wrong = Win64Args {
                    rcx: d,
                    rdx: 0x10200,
                    r8: pools[0].0,
                    r9: 0,
                    rsp: 0x8000,
                };
                assert_eq!(
                    cxx_new_command_list_x(&state, &objects, &vt, &wrong, &mut m, true).unwrap(),
                    INVALID
                );
                assert_eq!(m.read_u64(0x10110).unwrap(), 0);
            }
            let mut lists = Vec::with_capacity(count);
            for i in 0..count {
                assert_eq!(
                    cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                    0,
                    "pool allocation {i}"
                );
                let list = m.read_u64(0x10110).unwrap();
                assert_ne!(list, 0);
                assert_eq!(
                    objects.lock().unwrap().0.get(&list).unwrap().cxx_list_desc,
                    Some(desc)
                );
                assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
                lists.push(list);
            }
            pools.push((alloc, lists));
        }
        assert_eq!(objects.lock().unwrap().0.len(), 579);
        // Verify that all objects remain distinct and can be released normally.
        let unique: std::collections::BTreeSet<_> = pools
            .iter()
            .flat_map(|(_, lists)| lists.iter().copied())
            .collect();
        assert_eq!(unique.len(), 576);
        for (alloc, lists) in pools {
            for list in lists {
                assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
            }
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_cxxii_base_list_descriptor() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &LIST).unwrap();
        m.write_bytes(0x100a0, &CXX_LIST_X).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10108]
            ),
            0
        );
        let alloc = m.read_u64(0x10108).unwrap();
        let mut desc = [0u8; 16];
        for (i, w) in [0u32, 6, 1, 0].iter().enumerate() {
            desc[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        m.write_bytes(0x10200, &desc).unwrap();
        m.write_u64(0x8028, 0x10080).unwrap();
        m.write_u64(0x8030, 0x10110).unwrap();
        m.write_u64(0x8038, 0xf00).unwrap();
        let a = Win64Args {
            rcx: d,
            rdx: 0x10200,
            r8: alloc,
            r9: 0,
            rsp: 0x8000,
        };
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (9, "ListClose"),
            (131, "ListXFlushGpuCacheRange"),
            (132, "ListXFlushShaderCacheRange"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, false).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10110).unwrap(), 0);
        m.write_u64(0x8028, 0x100a0).unwrap();
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            UNSUPPORTED
        );
        m.write_u64(0x8028, 0x10080).unwrap();
        m.write_u32(0x10204, 2).unwrap();
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            NO_INTERFACE
        );
        m.write_bytes(0x10200, &desc).unwrap();
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            0
        );
        let list = m.read_u64(0x10110).unwrap();
        assert_ne!(list, 0);
        assert_eq!(
            objects.lock().unwrap().0.get(&list).unwrap().cxx_list_desc,
            Some(desc)
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "QueryInterface",
                &mut m,
                [list, 0x10080, 0x10118, 0]
            ),
            0
        );
        assert_eq!(m.read_u64(0x10118).unwrap(), list);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 1);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_v29_reset_x_reparent() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &CXX_LIST_X).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        for (ty, out) in [(0, 0x10108), (0, 0x10110), (2, 0x10118)] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, ty, 0x10040, out]
                ),
                0
            );
        }
        let old = m.read_u64(0x10108).unwrap();
        let next = m.read_u64(0x10110).unwrap();
        let wrong = m.read_u64(0x10118).unwrap();
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            160
        ];
        for (slot, name) in [(9, "ListClose"), (139, "ListResetX")] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        m.write_bytes(0x10200, &[0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        m.write_u64(0x8028, 0x10080).unwrap();
        m.write_u64(0x8030, 0x10120).unwrap();
        let a = Win64Args {
            rcx: d,
            rdx: 0x10200,
            r8: old,
            r9: 0,
            rsp: 0x8000,
        };
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            0
        );
        let l = m.read_u64(0x10120).unwrap();
        let lv = m.read_u64(l).unwrap();
        assert_eq!(m.read_u64(lv + 139 * 8).unwrap(), vt[139]);
        assert_eq!(
            call(&r, PRIVATE, "ListResetX", &mut m, [l, next, 0, 0]),
            INVALID
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l, 0, 0, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "ListResetX", &mut m, [l, wrong, 0, 0]),
            INVALID
        );
        assert_eq!(
            call(&r, PRIVATE, "ListResetX", &mut m, [l, next, 0, 1]),
            UNSUPPORTED
        );
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [old, 0, 0, 0]), 1);
        assert_eq!(call(&r, PRIVATE, "ListResetX", &mut m, [l, next, 0, 0]), 0);
        {
            let o = objects.lock().unwrap();
            assert!(!o.0.contains_key(&old));
            assert_eq!(o.0[&l].parent, Some(next));
            assert_eq!(o.0[&next].references, 2);
        }
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l, 0, 0, 0]), 0);
        for p in [l, next, wrong, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [p, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_cxx_xbox_list_descriptor() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &CXX_LIST_X).unwrap();
        m.write_bytes(0x100a0, &LIST).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let dvt = m.read_u64(d).unwrap();
        assert_ne!(
            m.read_u64(dvt + 12 * 8).unwrap(),
            m.read_u64(dvt + 73 * 8).unwrap()
        );
        assert_eq!(
            m.read_u64(dvt + 73 * 8).unwrap(),
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "CreateCommandListX").unwrap())
        );
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (9, "ListClose"),
            (10, "ListReset"),
            (131, "ListXFlushGpuCacheRange"),
            (132, "ListXFlushShaderCacheRange"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        for ty in [0u32, 2] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, ty as u64, 0x10040, 0x10108]
                ),
                0
            );
            let alloc = m.read_u64(0x10108).unwrap();
            let mut raw = [0u8; 16];
            for (i, word) in [ty, 2, 1, 0].iter().enumerate() {
                raw[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            m.write_bytes(0x10200, &raw).unwrap();
            m.write_u64(0x8028, 0x10080).unwrap();
            m.write_u64(0x8030, 0x10110).unwrap();
            // The seventh argument is deliberately unmapped and must not be read.
            m.write_u64(0x8038, 0xf00).unwrap();
            let a = Win64Args {
                rcx: d,
                rdx: 0x10200,
                r8: alloc,
                r9: 0,
                rsp: 0x8000,
            };
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, false).unwrap(),
                UNSUPPORTED
            );
            assert_eq!(m.read_u64(0x10110).unwrap(), 0);
            m.write_u32(0x10204, 99).unwrap();
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                UNSUPPORTED
            );
            m.write_bytes(0x10200, &raw).unwrap();
            m.write_u64(0x8028, 0x100a0).unwrap();
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                NO_INTERFACE
            );
            m.write_u64(0x8028, 0x10080).unwrap();
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                0
            );
            let list = m.read_u64(0x10110).unwrap();
            assert_ne!(list, 0);
            assert_eq!(
                objects.lock().unwrap().0.get(&list).unwrap().cxx_list_desc,
                Some(raw)
            );
            let lv = m.read_u64(list).unwrap();
            assert_eq!(m.read_u64(lv + 132 * 8).unwrap(), vt[132]);
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "QueryInterface",
                    &mut m,
                    [list, 0x10080, 0x10118, 0]
                ),
                0
            );
            assert_eq!(m.read_u64(0x10118).unwrap(), list);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 1);
            assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn placed_volume_checks_full_span_and_releases_the_borrow() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(0))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x8000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        m.wave48_configure_gpu_va(4).unwrap();
        let base = m.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        m.write_u64(base, 123).unwrap();
        assert_eq!(create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x8100).unwrap(), 0);
        let mut raw = [0; 64];
        for (offset, value) in [(0, 4u32), (16, 33), (24, 33), (28, 0x10021),
            (32, 10), (36, 1), (44, 0x105), (48, 0x300004)] {
            raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        m.write_bytes(0x8200, &raw).unwrap();
        m.write_bytes(0x8080, &RESOURCE).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x8080).unwrap();
        m.write_u64(0x8038, 0x8108).unwrap();
        let device = m.read_u64(0x8100).unwrap();
        m.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        m.write_u32(0x8304, 64).unwrap();
        m.write_u32(0x8308, 1).unwrap();
        m.write_u64(0x8310, 0x20000).unwrap();
        m.write_u64(0x8318, 2048).unwrap();
        m.write_bytes(0x8340, &RTV_HEAP).unwrap();
        let heap = Win64Args { rcx: device, rdx: 0x8300, r8: 0x8340, r9: 0x8360, rsp: 0x8000 };
        new_rtv_heap_inner(&state, &objects, &[0; 11], &heap, &mut m, HeapLayout::Extended32).unwrap();
        let place = |m: &mut GuestMemory, address, layout| {
            let a = Win64Args { rcx: device, rdx: address, r8: 0x8200, r9: layout, rsp: 0x8000 };
            cxxviii_create_placed_resource_x(&state, &objects, &a, m, true).unwrap()
        };
        assert_eq!(place(&mut m, base + 1, 3), INVALID);
        assert_eq!(place(&mut m, base + 2 * 1024 * 1024 - 4096, 3), INVALID);
        assert_eq!(place(&mut m, base, 6), UNSUPPORTED);
        assert_eq!(m.read_u64(0x8108), Ok(0));
        for _ in 0..2 {
            assert_eq!(place(&mut m, base, 3), 0);
            let ptr = m.read_u64(0x8108).unwrap();
            assert_ne!(ptr, 0);
            {
                let o = objects.lock().unwrap();
                let obj = &o.0[&ptr];
                assert_eq!(obj.cxxviii_placed_desc, Some(raw));
                let info = obj.resource.as_ref().unwrap();
                assert_eq!(info.bytes, 512000);
                assert_eq!(info.dimension, ResourceDimension::Texture3D);
                assert_eq!(info.upload, None);
            }
            assert_eq!(place(&mut m, base + 4096, 3), INVALID);
            assert_eq!(m.read_u64(0x8108), Ok(0));
            m.write_u32(0x8400, 10).unwrap();
            m.write_u32(0x8404, 8).unwrap();
            m.write_u32(0x8408, 5768).unwrap();
            m.write_u32(0x8410, 0).unwrap();
            m.write_u32(0x8414, 1).unwrap();
            let srv = Win64Args { rcx: device, rdx: ptr, r8: 0x8400, r9: 0x20000, rsp: 0x8000 };
            assert_eq!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m), Ok(0));
            m.write_u32(0x8414, 2).unwrap();
            assert!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m).is_err());
            m.write_u32(0x8408, 0).unwrap();
            m.write_u32(0x8410, 33).unwrap();
            m.write_u64(0x8028, 0x20020).unwrap();
            let uav = Win64Args { rcx: device, rdx: ptr, r8: 0, r9: 0x8400, rsp: 0x8000 };
            assert_eq!(rtv_method("CreateUav", &state, &objects, &uav, &mut m), Ok(0));
            m.write_u32(0x8410, 34).unwrap();
            assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut m).is_err());
            m.write_u64(0x8028, 0).unwrap();
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
            assert_eq!(m.read_u64(base), Ok(123));
        }
        for (format, alignment, width, height, depth, bytes) in [
            (42u32, 4096, 8, 8, 40, 20480),
            (57, 4096, 8, 8, 40, 12288),
            (62, 4096, 8, 8, 40, 12288),
            (26, 0, 32, 16, 64, 131072),
            (28, 0, 32, 16, 64, 131072),
        ] {
            let mut volume = raw;
            for (offset, value) in [(8, alignment), (16, width), (24, height),
                (28, 0x10000 | depth), (32, format)] {
                volume[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            assert_eq!(phoenix_v11_shape(volume[..56].try_into().unwrap()), Some((bytes as u64, 4096)));
            m.write_bytes(0x8200, &volume).unwrap();
            assert_eq!(place(&mut m, base, 3), 0);
            let ptr = m.read_u64(0x8108).unwrap();
            assert_eq!(objects.lock().unwrap().0[&ptr].resource.as_ref().unwrap().bytes, bytes);
            m.write_u64(0x8310, 0x20800).unwrap();
            let volume_heap = Win64Args { r9: 0x8370, ..heap };
            new_rtv_heap_inner(&state, &objects, &[0; 11], &volume_heap, &mut m, HeapLayout::Extended32).unwrap();
            m.write_u32(0x8400, format).unwrap();
            m.write_u32(0x8408, 5768).unwrap();
            m.write_u32(0x8410, 0).unwrap();
            m.write_u32(0x8414, 1).unwrap();
            let srv = Win64Args { rcx: device, rdx: ptr, r8: 0x8400, r9: 0x20820, rsp: 0x8000 };
            assert_eq!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m), Ok(0));
            m.write_u32(0x8408, 0).unwrap();
            m.write_u32(0x8410, depth).unwrap();
            m.write_u64(0x8028, 0x20800).unwrap();
            let uav = Win64Args { rcx: device, rdx: ptr, r8: 0, r9: 0x8400, rsp: 0x8000 };
            assert_eq!(rtv_method("CreateUav", &state, &objects, &uav, &mut m), Ok(0));
            m.write_u32(0x8410, depth + 1).unwrap();
            assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut m).is_err());
            m.write_u64(0x8028, 0).unwrap();
            let volume_heap_ptr = m.read_u64(0x8370).unwrap();
            let order = if format == 57 {
                [volume_heap_ptr, ptr]
            } else {
                [ptr, volume_heap_ptr]
            };
            for object in order {
                assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);
            }
            assert_eq!(m.read_u64(base), Ok(123));
        }
        m.write_u64(0x8310, 0x20000).unwrap();
        m.write_u32(0x8400, 10).unwrap();
        for (offset, value) in [(16, 64u32), (24, 64), (28, 0x10040)] {
            raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        m.write_bytes(0x8200, &raw).unwrap();
        assert_eq!(place(&mut m, base + 4096, 3), INVALID);
        assert_eq!(place(&mut m, base, 3), 0);
        let ptr = m.read_u64(0x8108).unwrap();
        assert_eq!(objects.lock().unwrap().0[&ptr].resource.as_ref().unwrap().bytes, 2_097_152);
        let uav = Win64Args { rcx: device, rdx: ptr, r8: 0, r9: 0x8400, rsp: 0x8000 };
        m.write_u64(0x8028, 0x20020).unwrap();
        m.write_u32(0x8410, 64).unwrap();
        assert_eq!(rtv_method("CreateUav", &state, &objects, &uav, &mut m), Ok(0));
        m.write_u32(0x8410, 65).unwrap();
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut m).is_err());
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        for (offset, value) in [(16, 30u32), (24, 17), (28, 0x10020), (32, 34)] {
            raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        m.write_bytes(0x8200, &raw).unwrap();
        let tail = base + 2 * 1024 * 1024 - 131072;
        assert_eq!(place(&mut m, tail + 4096, 3), INVALID);
        assert_eq!(place(&mut m, tail, 3), 0);
        let ptr = m.read_u64(0x8108).unwrap();
        {
            let o = objects.lock().unwrap();
            let info = o.0[&ptr].resource.as_ref().unwrap();
            assert_eq!((info.format, info.bytes), (34, 131072));
        }
        assert_eq!(place(&mut m, tail - 4096, 3), INVALID);
        assert_eq!(m.read_u64(0x8108), Ok(0));
        let srv = Win64Args { rcx: device, rdx: ptr, r8: 0x8400, r9: 0x20000, rsp: 0x8000 };
        m.write_u32(0x8408, 5768).unwrap();
        m.write_u32(0x8410, 0).unwrap();
        m.write_u32(0x8414, 1).unwrap();
        assert!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m).is_err());
        m.write_u32(0x8400, 34).unwrap();
        assert_eq!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m), Ok(0));
        let uav = Win64Args { rcx: device, rdx: ptr, r8: 0, r9: 0x8400, rsp: 0x8000 };
        m.write_u64(0x8028, 0x20020).unwrap();
        m.write_u32(0x8408, 0).unwrap();
        m.write_u32(0x840c, 31).unwrap();
        m.write_u32(0x8410, 2).unwrap();
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut m).is_err());
        m.write_u32(0x8410, 1).unwrap();
        assert_eq!(rtv_method("CreateUav", &state, &objects, &uav, &mut m), Ok(0));
        // Both views reference the same resource through one live heap.
        let handle = objects.lock().unwrap().0[&ptr].handle;
        assert_eq!(state.graphics.lock().unwrap().resource_references(handle).descriptors, 1);
        let heap_ptr = m.read_u64(0x8360).unwrap();
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [heap_ptr, 0, 0, 0]), 0);
        assert_eq!(state.graphics.lock().unwrap().resource_references(handle).descriptors, 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        for (offset, value) in [(0, 2u32), (16, 4096), (24, 1), (28, 0x10001),
            (32, 41), (44, 0x100)] {
            raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        m.write_bytes(0x8200, &raw).unwrap();
        // The preceding UAV destination occupies the placement clear-value slot.
        assert_eq!(place(&mut m, base, 3), UNSUPPORTED);
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(place(&mut m, base + 4096, 3), INVALID);
        assert_eq!(place(&mut m, base, 3), 0);
        let ptr = m.read_u64(0x8108).unwrap();
        {
            let o = objects.lock().unwrap();
            let info = o.0[&ptr].resource.as_ref().unwrap();
            assert_eq!(info.dimension, ResourceDimension::Texture1D);
        assert_eq!((info.format, info.bytes), (41, 65536));
        }
        assert_eq!(place(&mut m, base, 3), INVALID);
        new_rtv_heap_inner(&state, &objects, &[0; 11], &heap, &mut m, HeapLayout::Extended32).unwrap();
        let heap_ptr = m.read_u64(0x8360).unwrap();
        m.write_u32(0x8400, 41).unwrap();
        m.write_u32(0x8404, 2).unwrap();
        m.write_u32(0x8408, 5768).unwrap();
        m.write_u32(0x8410, 0).unwrap();
        m.write_u32(0x8414, 2).unwrap();
        let srv = Win64Args { rcx: device, rdx: ptr, r8: 0x8400, r9: 0x20000, rsp: 0x8000 };
        assert!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m).is_err());
        m.write_u32(0x8414, 1).unwrap();
        assert_eq!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m), Ok(0));
        m.write_u64(0x8028, 0x20020).unwrap();
        m.write_u32(0x8408, 0).unwrap();
        let uav = Win64Args { rcx: device, rdx: ptr, r8: 0, r9: 0x8400, rsp: 0x8000 };
        assert_eq!(rtv_method("CreateUav", &state, &objects, &uav, &mut m), Ok(0));
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [heap_ptr, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_cxxviii_placed_buffer_lifecycle() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.wave48_configure_gpu_va(4).unwrap();
        m.write_u64(0x10000, 3).unwrap();
        assert_eq!(m.cxiv_allocate_pages(0x280, 0x10000, 0x10020), Ok(3));
        let base = m.cxxvi_reserve_placeholder(3 * 65536).unwrap();
        m.cxxvi_split_placeholder(base, 65536).unwrap();
        m.cxxvi_replace_placeholder(base, 65536, 0x8404).unwrap();
        m.cxxvi_replace_placeholder(base + 65536, 2 * 65536, 0x2404)
            .unwrap();
        assert_eq!(m.cxxvii_map_physical_pages(base, 1, 0x10020), Ok(base));
        assert!(!m.cxxviii_is_physical_span(base, 3 * 65536));
        assert_eq!(
            m.cxxvii_map_physical_pages(base + 65536, 2, 0x10028),
            Ok(base + 65536)
        );
        assert!(m.cxxviii_is_physical_span(base, 3 * 65536));
        assert!(!m.cxxviii_is_physical_span(base, 4 * 65536));
        assert!(!m.cxxviii_is_physical_span(0x10000, 16));
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let dvt = m.read_u64(d).unwrap();
        let tr = |name| {
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap())
        };
        assert_eq!(
            m.read_u64(dvt + 133 * 8).unwrap(),
            tr("CreatePlacedResourceX")
        );
        assert_eq!(m.read_u64(dvt + 132 * 8).unwrap(), tr("Unsupported"));
        let mut raw = [0u8; 64];
        for (i, word) in [
            1u32,
            0,
            0,
            0,
            3 * 65536,
            0,
            1,
            0x10001,
            0,
            1,
            0,
            1,
            0x20004,
            0,
            0,
            0,
        ]
        .iter()
        .enumerate()
        {
            raw[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        m.write_bytes(0x10200, &raw).unwrap();
        m.write_bytes(0x10080, &RESOURCE).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x10080).unwrap();
        m.write_u64(0x8038, 0x10108).unwrap();
        let mut a = Win64Args {
            rcx: d,
            rdx: base,
            r8: 0x10200,
            r9: u32::MAX as u64,
            rsp: 0x8000,
        };
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, false).unwrap(),
            UNSUPPORTED
        );
        a.rdx = base + 65536;
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            INVALID
        );
        let tail = base + 3 * 65536 - 16;
        m.write_u32(0x10200 + 48, 4).unwrap();
        let align16 = std::env::var_os("XENORA_EXPERIMENTAL_UAV_ALIGN16")
            .is_some_and(|v| v == "1");
        for (address, width) in [(tail - 8, 16), (tail - 32, 32), (tail - 40, 48)] {
            a.rdx = address;
            m.write_u64(0x10200 + 16, width).unwrap();
            if align16 && address == tail - 32 {
                assert_eq!(
                    cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
                    Ok(0)
                );
                let ptr = m.read_u64(0x10108).unwrap();
                assert_ne!(ptr, 0);
                assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
                a.rdx += 8;
            }
            assert_eq!(
                cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
                Ok(UNSUPPORTED)
            );
            assert_eq!(m.read_u64(0x10108), Ok(0));
        }
        a.rdx = tail;
        m.write_u64(0x10200 + 16, 16).unwrap();
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
            Ok(0)
        );
        let small = m.read_u64(0x10108).unwrap();
        assert_ne!(small, 0);
        assert_eq!(call(&r, PRIVATE, "ResourceGpuVa", &mut m, [small, 0, 0, 0]), tail);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [small, 0, 0, 0]), 0);
        a.rdx = tail - 32;
        m.write_u64(0x10200 + 16, 48).unwrap();
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
            Ok(0)
        );
        let triple = m.read_u64(0x10108).unwrap();
        assert_ne!(triple, 0);
        assert_eq!(call(&r, PRIVATE, "ResourceGpuVa", &mut m, [triple, 0, 0, 0]), tail - 32);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [triple, 0, 0, 0]), 0);
        for (flags, offset, width, skew) in [
            (0, 0xa970, 32, 8),
            (0, 0x8ae0, 48, 8),
            (0, 0x8ae0, 544, 8),
            (0, 0x8000, 4100, 16),
            (0, 0x8020, 24576, 8),
            (4, 0xa970, 4, 4),
            (4, 0xa970, 8, 8),
            (4, 0xa970, 12, 4),
            (4, 0x8ae0, 3072, 16),
            (4, 0x8ae0, 96, 16),
            (4, 0xfc60, 32, 16),
            (4, 3 * 65536 - 32, 32, -16i64),
            (4, 0xef60, 1024, 16),
            (0x20004, 0xfbf0, 128, 8),
            (0x20004, 0xfbd0, 256, 8),
            (0x20004, 0xfbd0, 1920, 8),
            (0x20004, 0x1c20, 80, 8),
            (0x20004, 0xffd0, 20, 8),
            (0x20004, 0xffe0, 32, 8),
            (0x20004, 0xfe60, 52, 16),
        ] {
            m.write_u32(0x10200 + 48, flags).unwrap();
            m.write_u64(0x10200 + 16, width).unwrap();
            a.rdx = (base + offset).checked_add_signed(skew).unwrap();
            if align16 && skew.abs() == 16 && matches!(flags, 4 | 0x20004) {
                assert_eq!(
                    cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
                    Ok(0)
                );
                let ptr = m.read_u64(0x10108).unwrap();
                assert_ne!(ptr, 0);
                assert_eq!(call(&r, PRIVATE, "ResourceGpuVa", &mut m, [ptr, 0, 0, 0]), a.rdx);
                assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
                a.rdx += 8;
            }
            assert_eq!(
                cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
                Ok(UNSUPPORTED)
            );
            assert_eq!(m.read_u64(0x10108), Ok(0));
            a.rdx = base + offset;
            assert_eq!(
                cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true),
                Ok(0)
            );
            let ptr = m.read_u64(0x10108).unwrap();
            assert_ne!(ptr, 0);
            assert_eq!(call(&r, PRIVATE, "ResourceGpuVa", &mut m, [ptr, 0, 0, 0]), a.rdx);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        a.rdx = base + 0x8ae0;
        m.write_u32(0x10200 + 48, 4).unwrap();
        m.write_u64(0x10200 + 16, 0x177000).unwrap();
        // Alignment is accepted, but the full span exceeds this allocation.
        assert_eq!(cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true), Ok(INVALID));
        assert_eq!(m.read_u64(0x10108), Ok(0));
        m.write_bytes(0x10200, &raw).unwrap();
        a.rdx = base;
        // CXXIX: verify a nonzero substantive field still rejects before
        // resource creation, then admit unspecified ABI padding.
        m.write_u32(0x10200 + 48, 0x20008).unwrap();
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);
        m.write_u32(0x10200 + 48, 0x20004).unwrap();
        m.write_u32(0x10200 + 4, 0xa5a5a5a5).unwrap();
        m.write_u32(0x10200 + 52, 0x5a5a5a5a).unwrap();
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            0
        );
        let res = m.read_u64(0x10108).unwrap();
        assert_ne!(res, 0);
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&res)
                .unwrap()
                .cxxviii_placed_desc,
            Some(raw)
        );
        assert_eq!(
            call(&r, PRIVATE, "ResourceGpuVa", &mut m, [res, 0, 0, 0]),
            base
        );
        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [res, 0, 0, 0x10110]),
            0
        );
        assert_eq!(m.read_u64(0x10110).unwrap(), base);
        m.write_u64(base + 65536 - 4, 0x123456789abcdef0).unwrap();
        assert_eq!(m.read_u64(base + 65536 - 4).unwrap(), 0x123456789abcdef0);
        assert_eq!(
            call(&r, PRIVATE, "ResourceUnmap", &mut m, [res, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(&r, PRIVATE, "ResourceGetDesc", &mut m, [res, 0x10300, 0, 0]),
            0x10300
        );
        let mut got = [0u8; 56];
        m.read_bytes(0x10300, &mut got).unwrap();
        assert_eq!(&got[..], &raw[..56]);
        m.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        m.write_u32(0x10404, 64).unwrap();
        m.write_u32(0x10408, 1).unwrap();
        m.write_u64(0x10410, 0x20000).unwrap();
        m.write_u64(0x10418, 2048).unwrap();
        m.write_bytes(0x10440, &RTV_HEAP).unwrap();
        let heap = Win64Args { rcx: d, rdx: 0x10400, r8: 0x10440, r9: 0x10460, rsp: 0x8000 };
        new_rtv_heap_inner(&state, &objects, &[0; 11], &heap, &mut m, HeapLayout::Extended32).unwrap();
        let srv = Win64Args { rcx: d, rdx: res, r8: 0x10500, r9: 0x20000, rsp: 0x8000 };
        for (first, count, flags, valid) in [
            (0, 49152, 1, true), (4, 49148, 1, true), (4, 49149, 1, false),
            (1, 1, 1, false), (u64::MAX, 1, 1, false), (0, 1, 0, false), (0, 1, 3, false),
        ] {
            m.write_u32(0x10500, 39).unwrap();
            m.write_u32(0x10504, 1).unwrap();
            m.write_u32(0x10508, 5768).unwrap();
            m.write_u64(0x10510, first).unwrap();
            m.write_u32(0x10518, count).unwrap();
            m.write_u32(0x10520, flags).unwrap();
            assert_eq!(rtv_method("CreateSrv", &state, &objects, &srv, &mut m).is_ok(), valid);
        }
        let heap_ptr = m.read_u64(0x10460).unwrap();
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [heap_ptr, 0, 0, 0]), 0);
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            INVALID
        );
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [res, 0, 0, 0]), 0);
        assert_eq!(m.read_u64(base + 65536 - 4).unwrap(), 0x123456789abcdef0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_v28_allocator_callback_slot() {
        let (r, mut m) = setup();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let a = m.read_u64(0x10110).unwrap();
        let vt = m.read_u64(a).unwrap();
        assert_ne!(m.read_u64(vt + 8 * 8).unwrap(), 0);
        assert_ne!(m.read_u64(vt + 9 * 8).unwrap(), 0);
        assert_ne!(
            m.read_u64(vt + 8 * 8).unwrap(),
            m.read_u64(vt + 9 * 8).unwrap()
        );
        m.map_region(0x20000, 4096, MemoryPermissions::READ_EXECUTE)
            .unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0x20000, 0x10080, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0x10000, 0, 0]
            ),
            INVALID
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [d, 0x20000, 0, 0]
            ),
            INVALID
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0, 0, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "AllocatorReset", &mut m, [a, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [a, 0, 0, 0]), 0);
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0x20000, 0, 0]
            ),
            INVALID
        );
    }

    #[test]
    fn phoenix_command_list_fence_lifecycle() {
        let (r, mut m) = setup();
        m.map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x100a0, &LIST).unwrap();
        m.write_bytes(0x100c0, &FENCE).unwrap();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        // Additional Win64 arguments follow return address and 32-byte shadow space.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        assert_ne!(list, 0);
        assert_ne!(
            call(&r, PRIVATE, "AllocatorReset", &mut m, [alloc, 0, 0, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "AllocatorReset", &mut m, [alloc, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(&r, PRIVATE, "ListReset", &mut m, [list, alloc, 0, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        m.write_u64(0x8028, 0x10120).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateFence", &mut m, [d, 3, 0, 0x100c0]),
            0
        );
        let f = m.read_u64(0x10120).unwrap();
        assert_ne!(f, 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 3);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q, f, 7, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 7);
        // Releasing parent and allocator first must not invalidate the list.
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 3);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 1);
        for ptr in [list, f, q] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "AddRef", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_resource_copy_bytes() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        // Both resources are 16-byte buffers, with no special flags.
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&16u64.to_le_bytes());
        desc[24..28].copy_from_slice(&1u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[44..48].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        for (heap, init, out) in [(2, GENERIC_READ, 0x10120), (1, 0x400, 0x10128)] {
            m.write_bytes(0x10400, &[0; 20]).unwrap();
            m.write_u32(0x10400, heap).unwrap();
            m.write_u32(0x1040c, 1).unwrap();
            m.write_u32(0x10410, 1).unwrap();
            m.write_u64(0x8028, u64::from(init)).unwrap();
            m.write_u64(0x8030, 0).unwrap();
            m.write_u64(0x8038, 0x100e0).unwrap();
            m.write_u64(0x8040, out).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommittedResource",
                    &mut m,
                    [d, 0x10400, 0, 0x10300]
                ),
                0
            );
        }
        let src = m.read_u64(0x10120).unwrap();
        let dst = m.read_u64(0x10128).unwrap();
        assert_ne!(src, dst);
        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [dst, 0, 0, 0x10130]),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10130).unwrap(), 0);
        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [src, 0, 0, 0x10130]),
            0
        );
        let backing = m.read_u64(0x10130).unwrap();
        let payload = *b"Phoenix-copy-123";
        m.write_bytes(backing, &payload).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ResourceUnmap", &mut m, [src, 0, 0, 0]),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 16).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListCopyBuffer", &mut m, [list, dst, 0, src]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        m.write_u64(0x10500, list).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecute", &mut m, [q, 1, 0x10500, 0]),
            0
        );
        let h = objects.lock().unwrap().0.get(&dst).unwrap().handle;
        assert_eq!(
            state.graphics.lock().unwrap().resource_bytes(h).unwrap(),
            &payload
        );
        for ptr in [list, src, dst, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert_eq!(m.heap_allocation_size(PROCESS_HEAP, backing), None);
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_rtv_clear_pixels() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
            (0x100f0, RTV_HEAP),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&3u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 4).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let target = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let base = m.read_u64(0x10130).unwrap();
        let inc = call(&r, PRIVATE, "RtvIncrement", &mut m, [d, 2, 0, 0]);
        assert_eq!(inc, 32);
        assert_eq!(
            call(&r, PRIVATE, "CreateRtv", &mut m, [d, target, 0, base + inc]),
            0
        );
        for (i, f) in [1.0f32, 0.0, 0.5, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListClearRtv",
                &mut m,
                [list, base + inc, 0x10600, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        m.write_u64(0x10580, list).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecute", &mut m, [q, 1, 0x10580, 0]),
            0
        );
        let h = objects.lock().unwrap().0.get(&target).unwrap().handle;
        assert_eq!(
            state.graphics.lock().unwrap().resource_bytes(h).unwrap(),
            [255u8, 0, 128, 255].repeat(12).as_slice()
        );
        for ptr in [list, heap, target, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    /// larp F16/#4810: binding an RTV whose source resource COM object has
    /// been destroyed faults at `OMSetRenderTargets` instead of recording
    /// the stale target; the same bind succeeds while the resource lives.
    #[test]
    fn descriptor_lifetime_stale_rtv_rejected_at_om() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
            (0x100f0, RTV_HEAP),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&3u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 4).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let target = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let base = m.read_u64(0x10130).unwrap();
        let inc = call(&r, PRIVATE, "RtvIncrement", &mut m, [d, 2, 0, 0]);
        assert_eq!(inc, 32);
        assert_eq!(
            call(&r, PRIVATE, "CreateRtv", &mut m, [d, target, 0, base + inc]),
            0
        );
        // Positive control: the bind succeeds while the resource lives.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x10600, base + inc).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListDxilTarget", &mut m, [list, 1, 0x10600, 0]),
            0
        );
        // Destroy the source resource object; the RTV slot is now stale.
        // `call` unwraps, so the faulting bind is invoked directly.
        assert!(objects.lock().unwrap().0.remove(&target).is_some());
        let binding = r.binding(PRIVATE, "ListDxilTarget").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let result = (binding.handler)(
            &Win64Args {
                rcx: list,
                rdx: 1,
                r8: 0x10600,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        assert_eq!(result, Err(FAULT));
    }

    // The provider invokes real native Metal work, and no earlier probe image
    // is used as the render output. The probe images are comparison data only.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires explicitly provisioned authored DXIL and native Metal helper"]
    fn phoenix_provisioned_dxil_pixels() {
        use crate::graphics::{GraphicsBackendId, GraphicsError};
        let dir = std::path::PathBuf::from(
            std::env::var_os("XENORA_PHOENIX_DXIL_DIR").expect("shader artifact directory"),
        );
        let helper = std::path::PathBuf::from(
            std::env::var_os("XENORA_PHOENIX_DXIL_HELPER").expect("native test helper"),
        );
        let io = std::path::PathBuf::from(
            std::env::var_os("XENORA_PHOENIX_DXIL_IO").expect("native test IO directory"),
        );
        let vs = std::fs::read(dir.join("vertex.dxil")).unwrap();
        let red = std::fs::read(dir.join("red.dxil")).unwrap();
        let green = std::fs::read(dir.join("green.dxil")).unwrap();
        let render_dir = dir.clone();
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        state
            .graphics
            .lock()
            .unwrap()
            .set_provisioned_dxil_renderer(
                vec![(vs.clone(), red.clone()), (vs.clone(), green.clone())],
                move |id, (w, h), background| {
                    let err = |e: std::io::Error| GraphicsError::BackendError(e.to_string());
                    let input = io.join("input.rgba");
                    let output = io.join("output.rgba");
                    std::fs::write(&input, background).map_err(err)?;
                    if output.exists() {
                        std::fs::remove_file(&output).map_err(err)?;
                    }
                    let library = match id {
                        0 => "red.metallib",
                        1 => "green.metallib",
                        _ => return Err(GraphicsError::Unsupported("shader id")),
                    };
                    let result = std::process::Command::new(&helper)
                        .arg(render_dir.join("vertex.metallib"))
                        .arg(render_dir.join(library))
                        .arg(w.to_string())
                        .arg(h.to_string())
                        .arg(&input)
                        .arg(&output)
                        .output()
                        .map_err(err)?;
                    if !result.status.success() {
                        return Err(GraphicsError::BackendError(
                            String::from_utf8_lossy(&result.stderr).into_owned(),
                        ));
                    }
                    eprintln!("{}", String::from_utf8_lossy(&result.stdout));
                    std::fs::read(&output).map_err(err)
                },
            )
            .unwrap();
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for (at, len) in [
            (0x8000, 4096),
            (0x10000, 8192),
            (0x20000, 65536),
            (0x30000, 65536),
            (0x40000, 65536),
        ] {
            m.map_region(at, len, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
            (0x100f0, RTV_HEAP),
            (0x10180, EMPTY_ROOT),
            (0x10190, DXIL_PIPELINE),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        let root =
            super::super::d3d_root_blob::container(&crate::root_signature_codec::RootSignature {
                static_samplers: vec![],
                version: 1,
                flags: 0,
                parameters: vec![],
            })
            .unwrap();
        m.write_bytes(0x10700, &root).unwrap();
        m.write_u64(0x8028, 0x10180).unwrap();
        m.write_u64(0x8030, 0x10138).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [d, 0, 0x10700, root.len() as u64]
            ),
            0
        );
        let rs = m.read_u64(0x10138).unwrap();
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(0x30000, &red).unwrap();
        m.write_bytes(0x40000, &green).unwrap();
        let mut psos = Vec::new();
        for (shader, bytes) in [(0x30000, red.as_slice()), (0x40000, green.as_slice())] {
            let mut desc = [0u8; 656];
            for (off, val) in [
                (0, rs),
                (8, 0x20000),
                (16, vs.len() as u64),
                (24, shader),
                (32, bytes.len() as u64),
            ] {
                desc[off..off + 8].copy_from_slice(&val.to_le_bytes());
            }
            for (off, val) in [
                (136, 2u32),
                (140, 1),
                (144, 1),
                (148, 2),
                (152, 1),
                (156, 1),
                (160, 5),
                (448, u32::MAX),
                (452, 3),
                (456, 1),
                (476, 1),
                (500, 1),
                (504, 8),
                (572, 3),
                (576, 1),
                (580, 28),
                (616, 1),
            ] {
                desc[off..off + 4].copy_from_slice(&val.to_le_bytes());
            }
            desc[164] = 15;
            m.write_bytes(0x10800, &desc).unwrap();
            // A mutation in the DXIL cannot select the trusted provisioned shader.
            m.write_bytes(shader, &[0]).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateDxilGraphicsPipeline",
                    &mut m,
                    [d, 0x10800, 0x10190, 0x10140]
                ),
                UNSUPPORTED
            );
            assert_eq!(m.read_u64(0x10140).unwrap(), 0);
            m.write_bytes(shader, bytes).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateDxilGraphicsPipeline",
                    &mut m,
                    [d, 0x10800, 0x10190, 0x10140]
                ),
                0
            );
            psos.push(m.read_u64(0x10140).unwrap());
        }
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&64u64.to_le_bytes());
        desc[24..28].copy_from_slice(&64u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 4).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let target = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let base = m.read_u64(0x10130).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateRtv", &mut m, [d, target, 0, base]),
            0
        );
        for (i, f) in [0.0f32, 0.0, 1.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }
        for (i, f) in [0.0f32, 0.0, 64.0, 64.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10640 + i as u64 * 4, f.to_bits()).unwrap();
        }
        for (i, pso) in psos.iter().copied().enumerate() {
            if i > 0 {
                assert_eq!(
                    call(&r, PRIVATE, "AllocatorReset", &mut m, [alloc, 0, 0, 0]),
                    0
                );
                assert_eq!(
                    call(&r, PRIVATE, "ListReset", &mut m, [list, alloc, 0, 0]),
                    0
                );
            }
            assert_eq!(
                call(&r, PRIVATE, "ListDxilRoot", &mut m, [list, rs, 0, 0]),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListDxilPipeline", &mut m, [list, pso, 0, 0]),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListDxilTopology", &mut m, [list, 4, 0, 0]),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListViewport", &mut m, [list, 1, 0x10640, 0]),
                0
            );
            m.write_u64(0x8028, 0).unwrap();
            assert_eq!(
                call(&r, PRIVATE, "ListDxilTarget", &mut m, [list, 1, 0x10130, 0]),
                0
            );
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "ListClearRtv",
                    &mut m,
                    [list, base, 0x10600, 0]
                ),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListDxilDraw", &mut m, [list, 3, 1, 0]),
                0
            );
            assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
            m.write_u64(0x10580, list).unwrap();
            assert_eq!(
                call(&r, PRIVATE, "QueueExecute", &mut m, [q, 1, 0x10580, 0]),
                0
            );
            let h = objects.lock().unwrap().0.get(&target).unwrap().handle;
            let expected =
                std::fs::read(dir.join(if i == 0 { "red.rgba" } else { "green.rgba" })).unwrap();
            let g = state.graphics.lock().unwrap();
            assert_eq!(g.resource_bytes(h).unwrap(), expected.as_slice());
            assert_eq!(g.current_backend_id(), GraphicsBackendId::MetalNative);
            let frame = g.last_presentation.lock().unwrap();
            assert_eq!(frame.draw_count, 1);
            assert_eq!(frame.backend, Some(GraphicsBackendId::MetalNative));
            assert_eq!(frame.pixels, expected);
        }
        for ptr in [list, psos[0], psos[1], rs, heap, target, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    fn setup_with_state() -> (
        Arc<Mutex<Objects>>,
        Arc<ServicesState>,
        ImportRegistry,
        GuestMemory,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &DEVICE).unwrap();
        memory.write_bytes(0x10020, &QUEUE).unwrap();
        memory.write_bytes(0x10040, &ALLOCATOR).unwrap();
        memory.write_bytes(0x100a0, &LIST).unwrap();
        memory.write_bytes(0x100c0, &FENCE).unwrap();
        memory.write_bytes(0x100e0, &RESOURCE).unwrap();
        memory.write_bytes(0x100f0, &RTV_HEAP).unwrap();
        (objects, state, registry, memory)
    }

    #[test]
    fn phoenix_v11_allocation2_desc1_stride_and_msaa() {
        let (_, _, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        let mut b = [0u8; 144];
        for (o, v) in [(0, 1u32), (16, 70000), (24, 1), (28, 0x10001), (36, 1)] {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (o, v) in [
            (0, 3u32),
            (16, 1),
            (24, 1),
            (28, 0x10001),
            (32, 28),
            (36, 4),
            (48, 1),
        ] {
            b[72 + o..76 + o].copy_from_slice(&v.to_le_bytes());
        }
        m.write_bytes(0x10400, &b).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10500).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 2]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10500).unwrap(), 0);
        assert_eq!(m.read_u64(0x10508).unwrap(), 65536);
        assert_eq!(m.read_u64(0x10510).unwrap(), 131072);
        assert_eq!(m.read_u64(0x10518).unwrap(), 4194304);
        assert_eq!(m.read_u64(0x10520).unwrap(), 4194304);
        assert_eq!(m.read_u64(0x10528).unwrap(), 4194304);
        assert_eq!(m.read_u64(0x10600).unwrap(), 8388608);
        assert_eq!(m.read_u64(0x10608).unwrap(), 4194304);
        // Ordinary MSAA does not consume the opaque final extension word.
        m.write_bytes(0x10400 + 72 + 64, &0x13060770u32.to_le_bytes())
            .unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 2]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), 8388608);
        // Invalid descriptor is not admitted as a guessed allocation.
        m.write_bytes(0x10400 + 72 + 56, &1u32.to_le_bytes())
            .unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [dev, 0x10600, 1, 2]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), u64::MAX);
        // PHOENIX_V70_ALLOC2_EXT: an ordinary TEXTURE2D desc whose only
        // nonzero extension byte is at offset 63 (word 60) is sized by the
        // standard model instead of returning the failure sentinel the
        // guest asserts on.
        let mut e = [0u8; 72];
        for (o, v) in [
            (0, 3u32),
            (16, 256),
            (24, 256),
            (28, 0x10001),
            (32, 10),
            (36, 1),
        ] {
            e[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        e[63] = 1;
        m.write_bytes(0x10400, &e).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 1]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), 524288);
        assert_eq!(m.read_u64(0x10608).unwrap(), 65536);
        // The observed guest desc: 2560x1440, fmt10, words 60/64 set.
        let mut g = e;
        g[16..20].copy_from_slice(&2560u32.to_le_bytes());
        g[24..28].copy_from_slice(&1440u32.to_le_bytes());
        g[64..68].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10400, &g).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 1]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), 2560u64 * 1440 * 8);
        assert_eq!(m.read_u64(0x10608).unwrap(), 65536);
    }

    #[test]
    fn phoenix_cxcv_root_srv_creation() {
        use crate::root_signature_codec::{Binding, Parameter, RootSignature};

        let (_, _, r, mut m) = setup_with_state();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();

        let root = RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![Parameter {
                visibility: 0,
                binding: Binding::Descriptor {
                    kind: 3,
                    register: 0,
                    space: 3,
                    flags: 0,
                },
            }],
        };

        let blob = super::super::d3d_root_blob::container(&root).unwrap();

        m.write_bytes(0x10300, &blob).unwrap();
        m.write_bytes(0x10400, &EMPTY_ROOT).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [device, 1, 0x10300, blob.len() as u64]
            ),
            0
        );

        let object = m.read_u64(0x10108).unwrap();
        assert_ne!(object, 0);

        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_v10_large_serialized_root_creation() {
        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let (_, _, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        m.map_region(0x40000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let ranges = (0..261u32)
            .map(|i| Range {
                kind: 0,
                count: 1,
                register: i,
                space: 1,
                flags: 1,
                offset: i,
            })
            .collect();
        let root = RootSignature {
            version: 2,
            flags: 0x401,
            parameters: vec![Parameter {
                visibility: 0,
                binding: Binding::Table(ranges),
            }],
            static_samplers: vec![[0, 1, 1, 1, 0, 1, 1, 0, 0, 0x41400000, 0, 2, 0]],
        };
        let blob = super::super::d3d_root_blob::container(&root).unwrap();
        assert!(blob.len() > 4096);
        m.write_bytes(0x40000, &blob).unwrap();
        m.write_bytes(0x10400, &EMPTY_ROOT).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [dev, 1, 0x40000, blob.len() as u64]
            ),
            0
        );
        let handle = m.read_u64(0x10108).unwrap();
        assert_ne!(handle, 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [handle, 0, 0, 0]), 0);
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [dev, 1, 0x40000, 65581]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);
    }

    #[test]
    fn phoenix_cxcvii_mixed_root_signature_creation() {
        use crate::root_signature_codec::{Binding, Parameter, RootSignature};

        let (_, _, r, mut m) = setup_with_state();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();

        // The mixed signature the runtime observed: a root SRV descriptor
        // at t0 space 3, two root constants at b500 space 0, and both
        // documented SM 6.6 direct heap-indexing flags enabled.
        let root = RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: crate::graphics::ADMITTED_ROOT_SIGNATURE_FLAGS,
            parameters: vec![
                Parameter {
                    visibility: 0,
                    binding: Binding::Descriptor {
                        kind: 3,
                        register: 0,
                        space: 3,
                        flags: 0,
                    },
                },
                Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 500,
                        space: 0,
                        count: 2,
                    },
                },
            ],
        };

        let blob = super::super::d3d_root_blob::container(&root).unwrap();
        m.write_bytes(0x10300, &blob).unwrap();
        m.write_bytes(0x10400, &EMPTY_ROOT).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [device, 1, 0x10300, blob.len() as u64]
            ),
            0
        );
        let object = m.read_u64(0x10108).unwrap();
        assert_ne!(object, 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);

        // V4: the runtime now supplies both IA-only and IA+sampler flags.
        for flags in [0x1, 0x801] {
            let mut admitted = root.clone();
            admitted.flags = flags;
            let blob = super::super::d3d_root_blob::container(&admitted).unwrap();
            m.write_bytes(0x10300, &blob).unwrap();
            m.write_u64(0x8030, 0x10108).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateEmptyRootSignature",
                    &mut m,
                    [device, 1, 0x10300, blob.len() as u64]
                ),
                0
            );
            let object = m.read_u64(0x10108).unwrap();
            assert_ne!(object, 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);
        }

        // A documented flag bit without a runtime observation stays
        // rejected instead of being silently accepted.
        let mut denied = root;
        denied.flags = 0x2; // Unobserved DENY_VERTEX_SHADER_ROOT_ACCESS.
        let blob = super::super::d3d_root_blob::container(&denied).unwrap();
        m.write_bytes(0x10300, &blob).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [device, 1, 0x10300, blob.len() as u64]
            ),
            UNSUPPORTED
        );
    }

    #[test]
    fn phoenix_cxcv_readback_creation_mapping_release() {
        let (objects, _, r, mut m) = setup_with_state();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();

        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 3).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();

        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&19680u64.to_le_bytes());
        desc[24..28].copy_from_slice(&1u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[44..48].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();

        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10108).unwrap();

        // READBACK in COMMON state must fail.
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);

        // READBACK in COPY_DEST state must succeed.
        m.write_u64(0x8028, 0x400).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            0
        );

        let object = m.read_u64(0x10108).unwrap();
        assert_ne!(object, 0);

        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [object, 0, 0, 0x10110]),
            0
        );

        let backing = m.read_u64(0x10110).unwrap();
        assert_ne!(backing, 0);

        let mut bytes = vec![0xff; 19680];
        m.read_bytes(backing, &mut bytes).unwrap();
        assert!(bytes.iter().all(|b| *b == 0));

        call(&r, PRIVATE, "ResourceUnmap", &mut m, [object, 0, 0, 0]);

        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);

        assert!(!objects.lock().unwrap().0.contains_key(&object));
        assert!(m.read_u8(backing).is_err());
    }

    #[test]
    fn phoenix_readback_observed_xbox_uma_pool_and_display_budget_isolation() {
        let (objects, _, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();

        // Observed Xbox READBACK creation: abstract READBACK (3),
        // CPU-page UNKNOWN (0), UMA pool L0 (1), node masks 1/1.
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 3).unwrap();
        m.write_u32(0x10408, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();

        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&19680u64.to_le_bytes());
        desc[24..28].copy_from_slice(&1u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[44..48].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();

        m.write_u64(0x8028, 0x400).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10108).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            0
        );
        let first = m.read_u64(0x10108).unwrap();
        assert_ne!(first, 0);

        // A large display surface has its own CXLIX budget and must not
        // count against the generic committed-resource budget.
        let display = {
            let mut o = objects.lock().unwrap();
            allocate(
                &mut m,
                &mut o,
                Kind::Resource,
                GraphicsHandle::NULL,
                Some(device),
                &[],
            )
            .unwrap()
            .unwrap()
        };
        {
            let mut o = objects.lock().unwrap();
            let obj = o.0.get_mut(&display).unwrap();
            obj.resource = Some(ResourceInfo {
                bytes: MAX_TOTAL_RESOURCE_BYTES + 1,
                upload: None,
                dimension: ResourceDimension::Texture2D,
                width: 3840,
                height: 2160,
                mip_levels: 1,
                format: 28,
                initial_state: 8,
                flags: 0x00c0_0005,
                device_ptr: device,
                maps: 0,
            });
            assert!(!obj.generic_resource_budgeted);
        }
        m.write_u64(0x10108, 0).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            0
        );
        let second = m.read_u64(0x10108).unwrap();
        assert_ne!(second, 0);

        // Malformed/unobserved combinations stay refused.
        m.write_u32(0x10408, 2).unwrap();
        m.write_u64(0x10108, 0).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);
        m.write_u32(0x10408, 1).unwrap();
        m.write_u32(0x10404, 3).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);
    }

    #[test]
    fn phoenix_batch1_queue_wait_signal_and_event_completion() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10110]
            ),
            0
        );
        let q1 = m.read_u64(0x10108).unwrap();
        let q2 = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0x10120).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateFence", &mut m, [d, 1, 0, 0x100c0]),
            0
        );
        let f1 = m.read_u64(0x10120).unwrap();
        m.write_u64(0x8028, 0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateFence", &mut m, [d, 0, 0, 0x100c0]),
            0
        );
        let f2 = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f1, 0, 0, 0]),
            1
        );

        let ev_already = super::super::events::create_event_typed(&state, 0, 0, 1, 0, 0).unwrap();
        let ev_pending = super::super::events::create_event_typed(&state, 0, 0, 1, 0, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 1, ev_already, 0]),
            0
        );
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut m, 0, ev_already, 0, 0, false)
                .unwrap(),
            0
        );
        assert_eq!(
            call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 3, ev_pending, 0]),
            0
        );
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut m, 0, ev_pending, 0, 0, false)
                .unwrap(),
            258
        );
        // Invalid event handle and null output must fail cleanly.
        assert_ne!(
            call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 3, 0xdead, 0]),
            0
        );

        // Cross-queue wait on q2 for f1==2 before signaling q1: q2's signal is
        // held in order behind the unmet wait (legal queueing, not an error)
        // and drains once q1 signals 2; then f1==3 wakes ev_pending.
        assert_eq!(call(&r, PRIVATE, "QueueWait", &mut m, [q2, f1, 2, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q2, f2, 5, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f2, 0, 0, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q1, f1, 2, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f2, 0, 0, 0]),
            5
        );
        assert_eq!(call(&r, PRIVATE, "FenceSignal", &mut m, [f1, 3, 0, 0]), 0);
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut m, 0, ev_pending, 0, 0, false)
                .unwrap(),
            0
        );
        assert_eq!(call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 3, 0, 0]), 0);
        for ptr in [f2, f1, q2, q1, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_batch1_multi_list_execution_and_barriers() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut b2 = [0u8; 64];
        b2[0..4].copy_from_slice(&2u32.to_le_bytes()); // UAV barrier (null = global)
        b2[32..36].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b2[40..48].copy_from_slice(&tex.to_le_bytes());
        b2[52..56].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        b2[56..60].copy_from_slice(&0u32.to_le_bytes()); // PRESENT
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 2, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecute", &mut m, [q, 2, 0x10800, 0]),
            0
        );
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecute").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        assert!(err.is_err());
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_v36_1_execute_x_multilist() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut b2 = [0u8; 64];
        b2[0..4].copy_from_slice(&2u32.to_le_bytes()); // UAV barrier (null = global)
        b2[32..36].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b2[40..48].copy_from_slice(&tex.to_le_bytes());
        b2[52..56].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        b2[56..60].copy_from_slice(&0u32.to_le_bytes()); // PRESENT
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 2, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecuteX", &mut m, [q, 2, 0x10800, 1]),
            0
        );
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecuteX").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        // QueueExecuteX answers a refused submit with E_FAIL (a guest
        // HRESULT it handles), not a host-side fault; QueueExecute
        // above keeps the fault path.
        assert_eq!(err, Ok(0x8000_4005));
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        // A submission counter can equal an unrelated auto-reset event.
        // Submit the empty list and verify the waiter still times out.
        use super::super::events;
        let event = events::create_event_typed(&state, 0, 0, 0, 0, 0).unwrap();
        assert_ne!(event, 0);
        let args = Win64Args {
            rcx: q,
            rdx: 1,
            r8: 0x10800,
            r9: event,
            rsp: 0x8000,
        };
        assert_eq!(
            phoenix_v36_3_execute_x(&state, &objects, &args, &mut m, 3, true),
            Ok(0)
        );
        assert_eq!(
            events::wait_for_single(&state, &mut m, 0, event, 0, 0, false),
            Ok(events::WAIT_TIMEOUT as u32)
        );
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_v36_2_barrier_multilist() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut observed = [0u8; 32];
        observed[0] = 1;
        observed[4] = 1;
        observed[8..16].copy_from_slice(&0x10600u64.to_le_bytes());
        m.write_bytes(0x10740, &observed).unwrap();
        let args = Win64Args {
            rcx: l2,
            rdx: 1,
            r8: 0x10740,
            r9: 0,
            rsp: 0x8000,
        };
        assert!(phoenix_v36_2_barrier146(&state, &objects, &args, &m, false).is_err());
        assert_eq!(
            phoenix_v36_2_barrier146(&state, &objects, &args, &m, true).unwrap(),
            0
        );
        let mut b2 = [0u8; 32];
        b2[8..16].copy_from_slice(&tex.to_le_bytes());
        b2[20..24].copy_from_slice(&4u32.to_le_bytes());
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 1, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecuteX", &mut m, [q, 2, 0x10800, 1]),
            0
        );
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecuteX").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        // QueueExecuteX answers a refused submit with E_FAIL (a guest
        // HRESULT it handles), not a host-side fault; QueueExecute
        // above keeps the fault path.
        assert_eq!(err, Ok(0x8000_4005));
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_v36_3_execute_witness() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut observed = [0u8; 32];
        observed[0] = 1;
        observed[4] = 1;
        observed[8..16].copy_from_slice(&0x10600u64.to_le_bytes());
        m.write_bytes(0x10740, &observed).unwrap();
        let args = Win64Args {
            rcx: l2,
            rdx: 1,
            r8: 0x10740,
            r9: 0,
            rsp: 0x8000,
        };
        assert!(phoenix_v36_2_barrier146(&state, &objects, &args, &m, false).is_err());
        assert_eq!(
            phoenix_v36_2_barrier146(&state, &objects, &args, &m, true).unwrap(),
            0
        );
        let mut b2 = [0u8; 32];
        b2[8..16].copy_from_slice(&tex.to_le_bytes());
        b2[20..24].copy_from_slice(&4u32.to_le_bytes());
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 1, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        let first = Win64Args {
            rcx: q,
            rdx: 1,
            r8: 0x10800,
            r9: 1,
            rsp: 0x8000,
        };
        let second = Win64Args {
            rcx: q,
            rdx: 1,
            r8: 0x10808,
            r9: 1,
            rsp: 0x8000,
        };
        assert!(phoenix_v36_3_execute_x(&state, &objects, &first, &mut m, 3, false).is_err());
        assert!(phoenix_v36_3_execute_x(&state, &objects, &first, &mut m, 7, true).is_err());
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            assert_eq!(
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .queue_completion_stats(qh)
                    .unwrap()
                    .submitted,
                0
            );
        }
        assert_eq!(
            phoenix_v36_3_execute_x(&state, &objects, &first, &mut m, 3, true).unwrap(),
            0
        );
        assert_eq!(
            phoenix_v36_3_execute_x(&state, &objects, &second, &mut m, 3, true).unwrap(),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecuteX").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        // QueueExecuteX answers a refused submit with E_FAIL (a guest
        // HRESULT it handles), not a host-side fault; QueueExecute
        // above keeps the fault path.
        assert_eq!(err, Ok(0x8000_4005));
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    fn call_slot(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        obj_ptr: u64,
        slot: usize,
        args: &[u64],
    ) -> Result<u64, ExitReason> {
        let vt_ptr = memory.read_u64(obj_ptr).unwrap();
        let tr = memory.read_u64(vt_ptr + slot as u64 * 8).unwrap();
        let entry = registry.descriptor_at_trampoline(tr).unwrap();
        for (i, val) in args.iter().skip(3).enumerate() {
            memory.write_u64(0x8028 + i as u64 * 8, *val).unwrap();
        }
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (entry.handler)(
            &Win64Args {
                rcx: obj_ptr,
                rdx: args.first().copied().unwrap_or(0),
                r8: args.get(1).copied().unwrap_or(0),
                r9: args.get(2).copied().unwrap_or(0),
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
    }

    #[test]
    fn phoenix_cbv_registers_only_live_guest_backed_gpu_ranges() {
        let (objects, state, registry, mut memory) = setup_with_state();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut memory,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_u32(0x10300, 0).unwrap();
        memory.write_u32(0x10304, 2).unwrap();
        memory.write_u32(0x10308, 0).unwrap();
        memory.write_u32(0x1030c, 0).unwrap();
        assert_eq!(
            call_slot(
                &registry,
                &mut memory,
                device,
                14,
                &[0x10300, 0x100f0, 0x10120]
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(0x10120).unwrap();
        call_slot(&registry, &mut memory, heap, 9, &[0x10400]).unwrap();
        let destination = memory.read_u64(0x10400).unwrap();
        memory.wave48_configure_gpu_va(4).unwrap();
        let allocation = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        let va = allocation + 0x100;
        memory.write_u64(0x10420, va).unwrap();
        memory.write_u32(0x10428, 256).unwrap();
        memory.write_u32(0x1042c, 0).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10420,
            r8: destination,
            r9: 0,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method("CreateCbv", &state, &objects, &args, &mut memory).unwrap(),
            0
        );
        let device_handle = objects.lock().unwrap().0[&device].handle;
        let (resource, offset) = state
            .graphics
            .lock()
            .unwrap()
            .translate_gpu_address(device_handle, va, 256)
            .unwrap();
        assert_eq!(offset, 0);
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .resource_reference_count(resource)
                >= 1
        );
        let repeat = Win64Args {
            r8: destination + 32,
            ..args
        };
        assert_eq!(
            rtv_method("CreateCbv", &state, &objects, &repeat, &mut memory).unwrap(),
            0
        );
        assert_eq!(
            state
                .graphics
                .lock()
                .unwrap()
                .translate_gpu_address(device_handle, va, 256)
                .unwrap()
                .0,
            resource
        );
        memory.write_u64(0x10420, va + 128).unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        memory
            .write_u64(0x10420, allocation + 2 * 1024 * 1024)
            .unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        assert!(memory.wave49_release_gpu_va(allocation));
        memory.write_u64(0x10420, va).unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
    }

    #[test]
    fn phoenix_experimental_console_cbv_keeps_128_byte_range() {
        let (objects, state, registry, mut memory) = setup_with_state();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut memory,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_u32(0x10300, 0).unwrap();
        memory.write_u32(0x10304, 2).unwrap();
        memory.write_u32(0x10308, 0).unwrap();
        memory.write_u32(0x1030c, 0).unwrap();
        assert_eq!(
            call_slot(
                &registry,
                &mut memory,
                device,
                14,
                &[0x10300, 0x100f0, 0x10120]
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(0x10120).unwrap();
        call_slot(&registry, &mut memory, heap, 9, &[0x10400]).unwrap();
        let destination = memory.read_u64(0x10400).unwrap();
        memory.wave48_configure_gpu_va(4).unwrap();
        let allocation = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        let va = allocation + 0x100;
        memory.write_u64(0x10420, va).unwrap();
        memory.write_u32(0x10428, 128).unwrap();
        memory.write_u32(0x1042c, 0).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10420,
            r8: destination,
            r9: 0,
            rsp: 0x8000,
        };
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        unsafe {
            std::env::set_var("XENORA_EXPERIMENTAL_CONSOLE_CBV128", "1");
        }
        let result = rtv_method("CreateCbv", &state, &objects, &args, &mut memory);
        assert_eq!(result.unwrap(), 0);
        let device_handle = objects.lock().unwrap().0[&device].handle;
        let (resource, offset) = state
            .graphics
            .lock()
            .unwrap()
            .translate_gpu_address(device_handle, va, 128)
            .unwrap();
        assert_eq!(offset, 0);
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .resource_reference_count(resource)
                >= 2
        );
        let other_device = state.graphics.lock().unwrap().create_device().unwrap();
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .translate_gpu_address(other_device, va, 128)
                .is_err()
        );
        memory
            .write_u64(0x10420, allocation + 2 * 1024 * 1024)
            .unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        memory.write_u64(0x10420, va).unwrap();
        assert!(memory.wave49_release_gpu_va(allocation));
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        unsafe {
            std::env::remove_var("XENORA_EXPERIMENTAL_CONSOLE_CBV128");
        }
    }

    #[test]
    fn phoenix_batch3_cbv_srv_uav_sampler_root_tables_and_constants() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 8, &[0x10200, 0x10020, 0x10108]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 9, &[0, 0x10040, 0x10110]).unwrap(),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 12, &[0, 0, alloc, 0, 0x100a0, 0x10118]).unwrap(),
            0
        );
        let list = m.read_u64(0x10118).unwrap();

        // Create staging CBV_SRV_UAV (cpu-only), shader-visible CBV_SRV_UAV, SAMPLER, RTV, DSV heaps.
        let write_heap_desc =
            |mem: &mut GuestMemory, addr: u64, ty: u32, count: u32, flags: u32| {
                mem.write_u32(addr, ty).unwrap();
                mem.write_u32(addr + 4, count).unwrap();
                mem.write_u32(addr + 8, flags).unwrap();
                mem.write_u32(addr + 12, 0).unwrap();
            };
        write_heap_desc(&mut m, 0x10300, 0, 4, 0); // staging CBV_SRV_UAV
        write_heap_desc(&mut m, 0x10320, 0, 4, 1); // shader-visible CBV_SRV_UAV
        write_heap_desc(&mut m, 0x10340, 1, 2, 1); // shader-visible SAMPLER
        write_heap_desc(&mut m, 0x10360, 2, 2, 0); // RTV
        write_heap_desc(&mut m, 0x10380, 3, 2, 0); // DSV
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10300, 0x100f0, 0x10120]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10320, 0x100f0, 0x10128]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10340, 0x100f0, 0x10130]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10360, 0x100f0, 0x10138]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10380, 0x100f0, 0x10140]).unwrap(),
            0
        );
        let stage_heap = m.read_u64(0x10120).unwrap();
        let gpu_heap = m.read_u64(0x10128).unwrap();
        let samp_heap = m.read_u64(0x10130).unwrap();
        let rtv_heap = m.read_u64(0x10138).unwrap();
        let dsv_heap = m.read_u64(0x10140).unwrap();

        for ty in 0..=3 {
            assert_eq!(call_slot(&r, &mut m, d, 15, &[ty]).unwrap(), 32);
        }
        assert_eq!(
            call_slot(&r, &mut m, stage_heap, 8, &[0x103a0]).unwrap(),
            0x103a0
        );
        assert_eq!(m.read_u32(0x103a0).unwrap(), 0);
        assert_eq!(m.read_u32(0x103a8).unwrap(), 0); // Flags == 0 (CPU-only)
        assert!(call_slot(&r, &mut m, stage_heap, 10, &[0x103c0]).is_err());

        call_slot(&r, &mut m, stage_heap, 9, &[0x10400]).unwrap();
        call_slot(&r, &mut m, gpu_heap, 9, &[0x10408]).unwrap();
        call_slot(&r, &mut m, gpu_heap, 10, &[0x10410]).unwrap();
        call_slot(&r, &mut m, samp_heap, 9, &[0x10418]).unwrap();
        call_slot(&r, &mut m, rtv_heap, 9, &[0x10420]).unwrap();
        call_slot(&r, &mut m, dsv_heap, 9, &[0x10428]).unwrap();
        let stage_cpu = m.read_u64(0x10400).unwrap();
        let gpu_cpu = m.read_u64(0x10408).unwrap();
        let gpu_gpu = m.read_u64(0x10410).unwrap();
        let samp_cpu = m.read_u64(0x10418).unwrap();
        let rtv_cpu = m.read_u64(0x10420).unwrap();
        let dsv_cpu = m.read_u64(0x10428).unwrap();

        // Create Upload VB/CBV buffer, DEFAULT UAV buffer, RTV target, DSV texture.
        let write_upload_buf = |mem: &mut GuestMemory, hp_addr: u64, desc_addr: u64, size: u64| {
            mem.write_bytes(hp_addr, &[0; 20]).unwrap();
            mem.write_u32(hp_addr, 2).unwrap();
            mem.write_bytes(desc_addr, &[0; 56]).unwrap();
            mem.write_u32(desc_addr, 1).unwrap();
            mem.write_u64(desc_addr + 8, 65536).unwrap();
            mem.write_u64(desc_addr + 16, size).unwrap();
            mem.write_u32(desc_addr + 24, 1).unwrap();
            mem.write_u16(desc_addr + 28, 1).unwrap();
            mem.write_u16(desc_addr + 30, 1).unwrap();
            mem.write_u32(desc_addr + 36, 1).unwrap();
            mem.write_u32(desc_addr + 44, 1).unwrap();
        };
        write_upload_buf(&mut m, 0x10480, 0x104a0, 512);
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[
                    0x10480,
                    0,
                    0x104a0,
                    u64::from(GENERIC_READ),
                    0,
                    0x100e0,
                    0x10148
                ]
            )
            .unwrap(),
            0
        );
        let up_buf = m.read_u64(0x10148).unwrap();
        call_slot(&r, &mut m, up_buf, 8, &[0, 0, 0x10500]).unwrap();
        let up_va = m.read_u64(0x10500).unwrap();
        let verts: [[f32; 4]; 3] = [
            [-1.0, 1.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ];
        let vb_bytes: Vec<u8> = verts
            .into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect();
        m.write_bytes(up_va, &vb_bytes).unwrap();
        call_slot(&r, &mut m, up_buf, 9, &[0, 0]).unwrap();
        let cbv_gpu = call_slot(&r, &mut m, up_buf, 11, &[]).unwrap();

        // Create CBV at staging slot 0, UAV at staging slot 1, then CopyDescriptorsSimple to gpu_heap!
        m.write_u64(0x10520, cbv_gpu + 256).unwrap();
        m.write_u32(0x10528, 256).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 17, &[0x10520, stage_cpu]).unwrap(),
            0
        );

        m.write_bytes(0x10480, &[0; 20]).unwrap();
        m.write_u32(0x10480, 1).unwrap(); // DEFAULT heap
        m.write_u32(0x104a0 + 48, 4).unwrap(); // ALLOW_UNORDERED_ACCESS
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x104a0, 8, 0, 0x100e0, 0x10150]
            )
            .unwrap(),
            0
        );
        let uav_buf = m.read_u64(0x10150).unwrap();
        m.write_bytes(0x10540, &[0; 28]).unwrap();
        m.write_u32(0x10540 + 4, 1).unwrap(); // BUFFER
        m.write_u32(0x10540 + 16, 4).unwrap(); // NumElements = 4
        m.write_u32(0x10540 + 20, 16).unwrap(); // Stride = 16
        assert_eq!(
            call_slot(&r, &mut m, d, 19, &[uav_buf, 0, 0x10540, stage_cpu + 32]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 24, &[2, gpu_cpu, stage_cpu, 0]).unwrap(),
            0
        );

        // Create Sampler at samp_heap slot 0.
        m.write_bytes(0x10560, &[0; 52]).unwrap();
        m.write_u32(0x10560 + 4, 3).unwrap();
        m.write_u32(0x10560 + 8, 3).unwrap();
        m.write_u32(0x10560 + 12, 3).unwrap();
        m.write_u32(0x10560 + 48, 100.0f32.to_bits()).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 22, &[0x10560, samp_cpu]).unwrap(),
            0
        );

        // Create RTV (format 28, flags 1) + DSV (format 40, flags 2).
        let mut tdesc = [0u8; 56];
        tdesc[0..4].copy_from_slice(&3u32.to_le_bytes());
        tdesc[16..24].copy_from_slice(&4u64.to_le_bytes());
        tdesc[24..28].copy_from_slice(&4u32.to_le_bytes());
        tdesc[28..30].copy_from_slice(&1u16.to_le_bytes());
        tdesc[30..32].copy_from_slice(&1u16.to_le_bytes());
        tdesc[32..36].copy_from_slice(&28u32.to_le_bytes());
        tdesc[36..40].copy_from_slice(&1u32.to_le_bytes());
        tdesc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x105a0, &tdesc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x105a0, 4, 0, 0x100e0, 0x10158]
            )
            .unwrap(),
            0
        );
        let rtv_tex = m.read_u64(0x10158).unwrap();
        tdesc[32..36].copy_from_slice(&40u32.to_le_bytes()); // D32_FLOAT
        tdesc[48..52].copy_from_slice(&2u32.to_le_bytes()); // ALLOW_DEPTH_STENCIL
        m.write_bytes(0x105e0, &tdesc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x105e0, 0x10, 0, 0x100e0, 0x10160]
            )
            .unwrap(),
            0
        );
        let dsv_tex = m.read_u64(0x10160).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 20, &[rtv_tex, 0, rtv_cpu]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 21, &[dsv_tex, 0, dsv_cpu]).unwrap(),
            0
        );

        // Build root signature with CBV/UAV table (param 0) + 4x 32-bit root constants (param 1).
        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let rs_blob = super::super::d3d_root_blob::container(&RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![
                Parameter {
                    visibility: 0,
                    binding: Binding::Table(vec![
                        Range {
                            kind: 2, // CBV
                            count: 1,
                            register: 0,
                            space: 0,
                            flags: 0,
                            offset: 0,
                        },
                        Range {
                            kind: 1, // UAV
                            count: 1,
                            register: 0,
                            space: 0,
                            flags: 0,
                            offset: 1,
                        },
                    ]),
                },
                Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 0,
                        space: 0,
                        count: 4,
                    },
                },
            ],
        })
        .unwrap();
        m.write_bytes(0x10700, &rs_blob).unwrap();
        m.write_bytes(0x100b0, &EMPTY_ROOT).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                16,
                &[0, 0x10700, rs_blob.len() as u64, 0x100b0, 0x10168]
            )
            .unwrap(),
            0
        );
        let rs = m.read_u64(0x10168).unwrap();

        // Record command list: heaps, root signature, table, root constants [0, 1, 0, 1] -> green!
        m.write_u64(0x10640, gpu_heap).unwrap();
        m.write_u64(0x10648, samp_heap).unwrap();
        call_slot(&r, &mut m, list, 28, &[2, 0x10640]).unwrap();
        call_slot(&r, &mut m, list, 30, &[rs]).unwrap();
        call_slot(&r, &mut m, list, 32, &[0, gpu_gpu]).unwrap();
        for (i, f) in [0.0f32, 1.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10660 + i as u64 * 4, f.to_bits()).unwrap();
        }
        call_slot(&r, &mut m, list, 36, &[1, 4, 0x10660, 0]).unwrap();
        for (i, f) in [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10680 + i as u64 * 4, f.to_bits()).unwrap();
        }
        call_slot(&r, &mut m, list, 21, &[1, 0x10680]).unwrap();
        m.write_u64(0x106a0, rtv_cpu).unwrap();
        m.write_u64(0x106a8, dsv_cpu).unwrap();
        call_slot(&r, &mut m, list, 46, &[1, 0x106a0, 0, 0x106a8]).unwrap();
        call_slot(
            &r,
            &mut m,
            list,
            47,
            &[dsv_cpu, 1, u64::from(1.0f32.to_bits()), 0, 0],
        )
        .unwrap();
        m.write_u64(0x106b0, cbv_gpu).unwrap();
        m.write_u32(0x106b8, 512).unwrap();
        m.write_u32(0x106bc, 16).unwrap();
        call_slot(&r, &mut m, list, 44, &[0, 1, 0x106b0]).unwrap();
        call_slot(&r, &mut m, list, 12, &[3, 3, 0, 0]).unwrap(); // 3 instances!
        assert_eq!(call_slot(&r, &mut m, list, 9, &[]).unwrap(), 0);
        m.write_u64(0x106c0, list).unwrap();
        assert_eq!(call_slot(&r, &mut m, q, 10, &[1, 0x106c0]).unwrap(), 0);

        let target_h = objects.lock().unwrap().0.get(&rtv_tex).unwrap().handle;
        let uav_h = objects.lock().unwrap().0.get(&uav_buf).unwrap().handle;
        {
            let g = state.graphics.lock().unwrap();
            assert_eq!(
                g.resource_bytes(target_h).unwrap(),
                [0u8, 255, 0, 255].repeat(16).as_slice()
            );
            // Both staging and shader-visible heaps hold UAV refs blocking premature release!
            assert_eq!(g.resource_references(uav_h).descriptors, 2);
        }

        for ptr in [
            list, alloc, rs, samp_heap, gpu_heap, stage_heap, rtv_heap, dsv_heap, uav_buf, up_buf,
            rtv_tex, dsv_tex, q, d,
        ] {
            assert_eq!(call_slot(&r, &mut m, ptr, 2, &[]).unwrap(), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_batch3_indexed_instanced_and_mipmaps() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 8, &[0x10200, 0x10020, 0x10108]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 9, &[0, 0x10040, 0x10110]).unwrap(),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 12, &[0, 0, alloc, 0, 0x100a0, 0x10118]).unwrap(),
            0
        );
        let list = m.read_u64(0x10118).unwrap();

        // Create SRV + Sampler heaps + RTV heap + target 4x4 + 4x4 mipmapped texture (3 mips!).
        for (idx, (addr, ty, count, flags)) in [
            (0x10300, 0u32, 1u32, 1u32),
            (0x10320, 1, 1, 1),
            (0x10340, 2, 1, 0),
        ]
        .into_iter()
        .enumerate()
        {
            m.write_u32(addr, ty).unwrap();
            m.write_u32(addr + 4, count).unwrap();
            m.write_u32(addr + 8, flags).unwrap();
            m.write_u32(addr + 12, 0).unwrap();
            assert_eq!(
                call_slot(
                    &r,
                    &mut m,
                    d,
                    14,
                    &[addr, 0x100f0, 0x10120 + idx as u64 * 8]
                )
                .unwrap(),
                0
            );
        }
        let srv_heap = m.read_u64(0x10120).unwrap();
        let samp_heap = m.read_u64(0x10128).unwrap();
        let rtv_heap = m.read_u64(0x10130).unwrap();
        call_slot(&r, &mut m, srv_heap, 9, &[0x10380]).unwrap();
        call_slot(&r, &mut m, srv_heap, 10, &[0x10388]).unwrap();
        call_slot(&r, &mut m, samp_heap, 9, &[0x10390]).unwrap();
        call_slot(&r, &mut m, samp_heap, 10, &[0x10398]).unwrap();
        call_slot(&r, &mut m, rtv_heap, 9, &[0x103a0]).unwrap();
        let srv_cpu = m.read_u64(0x10380).unwrap();
        let srv_gpu = m.read_u64(0x10388).unwrap();
        let samp_cpu = m.read_u64(0x10390).unwrap();
        let samp_gpu = m.read_u64(0x10398).unwrap();
        let rtv_cpu = m.read_u64(0x103a0).unwrap();

        // Upload buffer for VB (4 textured verts * 32 = 128), IB (3 * u16 = 6, aligned 16 -> 128..144),
        // and mip1 2x2 green texture (with 256-byte RowPitch starting at offset 256, 512 bytes)!
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 2).unwrap(); // UPLOAD
        m.write_bytes(0x10420, &[0; 56]).unwrap();
        m.write_u32(0x10420, 1).unwrap(); // BUFFER
        m.write_u64(0x10420 + 8, 65536).unwrap();
        m.write_u64(0x10420 + 16, 1024).unwrap();
        m.write_u32(0x10420 + 24, 1).unwrap();
        m.write_u16(0x10420 + 28, 1).unwrap();
        m.write_u16(0x10420 + 30, 1).unwrap();
        m.write_u32(0x10420 + 36, 1).unwrap();
        m.write_u32(0x10420 + 44, 1).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[
                    0x10400,
                    0,
                    0x10420,
                    u64::from(GENERIC_READ),
                    0,
                    0x100e0,
                    0x10140
                ]
            )
            .unwrap(),
            0
        );
        let up = m.read_u64(0x10140).unwrap();
        call_slot(&r, &mut m, up, 8, &[0, 0, 0x10460]).unwrap();
        let up_cpu = m.read_u64(0x10460).unwrap();
        let verts: [[f32; 8]; 4] = [
            [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0], // skipped via BaseVertexLocation = 1!
            [-1.0, 1.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
            [3.0, 1.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
            [-1.0, -3.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
        ];
        m.write_bytes(
            up_cpu,
            &verts
                .into_iter()
                .flatten()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for (i, idx) in [0u16, 1, 2].into_iter().enumerate() {
            m.write_u16(up_cpu + 128 + i as u64 * 2, idx).unwrap();
        }
        // Write mip1 (2x2 green) at offset 256 with RowPitch 256!
        for row in 0..2u64 {
            for col in 0..2u64 {
                m.write_bytes(up_cpu + 256 + row * 256 + col * 4, &[0, 255, 128, 255])
                    .unwrap();
            }
        }
        call_slot(&r, &mut m, up, 9, &[0, 0]).unwrap();
        let up_gpu = call_slot(&r, &mut m, up, 11, &[]).unwrap();

        // Create 4x4 3-mip texture (COPY_DEST = 0x400, flags = 0) and 4x4 target (RENDER_TARGET = 4, flags = 1).
        m.write_bytes(0x10480, &[0; 20]).unwrap();
        m.write_u32(0x10480, 1).unwrap();
        let mut mip_desc = [0u8; 56];
        mip_desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        mip_desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        mip_desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        mip_desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        mip_desc[30..32].copy_from_slice(&3u16.to_le_bytes()); // 3 mips!
        mip_desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        mip_desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x104a0, &mip_desc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x104a0, 0x400, 0, 0x100e0, 0x10148]
            )
            .unwrap(),
            0
        );
        let mip_tex = m.read_u64(0x10148).unwrap();

        mip_desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        mip_desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x104e0, &mip_desc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x104e0, 4, 0, 0x100e0, 0x10150]
            )
            .unwrap(),
            0
        );
        let target = m.read_u64(0x10150).unwrap();
        call_slot(&r, &mut m, d, 20, &[target, 0, rtv_cpu]).unwrap();

        // SRV reading MostDetailedMip = 1, MipLevels = 2!
        let mut srv_desc = [0u8; 32];
        srv_desc[0..4].copy_from_slice(&28u32.to_le_bytes());
        srv_desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        srv_desc[16..20].copy_from_slice(&1u32.to_le_bytes());
        srv_desc[20..24].copy_from_slice(&2u32.to_le_bytes());
        m.write_bytes(0x10520, &srv_desc).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 18, &[mip_tex, 0x10520, srv_cpu]).unwrap(),
            0
        );
        m.write_bytes(0x10540, &[0; 52]).unwrap();
        m.write_u32(0x10540 + 4, 3).unwrap();
        m.write_u32(0x10540 + 8, 3).unwrap();
        m.write_u32(0x10540 + 12, 3).unwrap();
        m.write_u32(0x10540 + 48, 100.0f32.to_bits()).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 22, &[0x10540, samp_cpu]).unwrap(),
            0
        );

        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let rs_blob = super::super::d3d_root_blob::container(&RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Range {
                        kind: 0,
                        count: 1,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: 0,
                    }]),
                },
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Range {
                        kind: 3,
                        count: 1,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: 0,
                    }]),
                },
            ],
        })
        .unwrap();
        m.write_bytes(0x10600, &rs_blob).unwrap();
        m.write_bytes(0x100b0, &EMPTY_ROOT).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                16,
                &[0, 0x10600, rs_blob.len() as u64, 0x100b0, 0x10158]
            )
            .unwrap(),
            0
        );
        let rs = m.read_u64(0x10158).unwrap();

        // CopyTextureRegion mip 1 from upload -> barrier COPY_DEST -> PIXEL_SHADER_RESOURCE -> indexed draw!
        let mut dst_loc = [0u8; 48];
        dst_loc[0..8].copy_from_slice(&mip_tex.to_le_bytes());
        dst_loc[16..20].copy_from_slice(&1u32.to_le_bytes()); // Mip 1
        let mut src_loc = [0u8; 48];
        src_loc[0..8].copy_from_slice(&up.to_le_bytes());
        src_loc[8..12].copy_from_slice(&1u32.to_le_bytes()); // PlacedFootprint
        src_loc[16..24].copy_from_slice(&256u64.to_le_bytes());
        src_loc[24..28].copy_from_slice(&28u32.to_le_bytes());
        src_loc[28..32].copy_from_slice(&2u32.to_le_bytes());
        src_loc[32..36].copy_from_slice(&2u32.to_le_bytes());
        src_loc[36..40].copy_from_slice(&1u32.to_le_bytes());
        src_loc[40..44].copy_from_slice(&256u32.to_le_bytes());
        m.write_bytes(0x10700, &dst_loc).unwrap();
        m.write_bytes(0x10730, &src_loc).unwrap();
        call_slot(&r, &mut m, list, 16, &[0x10700, 0, 0, 0, 0x10730, 0]).unwrap();

        let mut bar = [0u8; 32];
        bar[8..16].copy_from_slice(&mip_tex.to_le_bytes());
        bar[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        bar[20..24].copy_from_slice(&0x400u32.to_le_bytes());
        bar[24..28].copy_from_slice(&0x80u32.to_le_bytes());
        m.write_bytes(0x10760, &bar).unwrap();
        call_slot(&r, &mut m, list, 26, &[1, 0x10760]).unwrap();

        m.write_u64(0x10780, srv_heap).unwrap();
        m.write_u64(0x10788, samp_heap).unwrap();
        call_slot(&r, &mut m, list, 28, &[2, 0x10780]).unwrap();
        call_slot(&r, &mut m, list, 30, &[rs]).unwrap();
        call_slot(&r, &mut m, list, 32, &[0, srv_gpu]).unwrap();
        call_slot(&r, &mut m, list, 32, &[1, samp_gpu]).unwrap();
        for (i, f) in [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x107a0 + i as u64 * 4, f.to_bits()).unwrap();
        }
        call_slot(&r, &mut m, list, 21, &[1, 0x107a0]).unwrap();
        m.write_u64(0x107c0, rtv_cpu).unwrap();
        call_slot(&r, &mut m, list, 46, &[1, 0x107c0, 0, 0]).unwrap();
        m.write_u64(0x107d0, up_gpu).unwrap();
        m.write_u32(0x107d8, 128).unwrap();
        m.write_u32(0x107dc, 32).unwrap();
        call_slot(&r, &mut m, list, 44, &[0, 1, 0x107d0]).unwrap();
        m.write_u64(0x107e0, up_gpu + 128).unwrap();
        m.write_u32(0x107e8, 6).unwrap();
        m.write_u32(0x107ec, 57).unwrap(); // R16_UINT
        call_slot(&r, &mut m, list, 43, &[0x107e0]).unwrap();
        call_slot(&r, &mut m, list, 13, &[3, 1, 0, 1, 0]).unwrap(); // BaseVertexLocation = 1!
        assert_eq!(call_slot(&r, &mut m, list, 9, &[]).unwrap(), 0);
        m.write_u64(0x10800, list).unwrap();
        assert_eq!(call_slot(&r, &mut m, q, 10, &[1, 0x10800]).unwrap(), 0);

        let target_h = objects.lock().unwrap().0.get(&target).unwrap().handle;
        assert_eq!(
            state
                .graphics
                .lock()
                .unwrap()
                .resource_bytes(target_h)
                .unwrap(),
            [0u8, 255, 128, 255].repeat(16).as_slice()
        );

        for ptr in [
            list, alloc, rs, samp_heap, srv_heap, rtv_heap, mip_tex, target, up, q, d,
        ] {
            assert_eq!(call_slot(&r, &mut m, ptr, 2, &[]).unwrap(), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }
}
