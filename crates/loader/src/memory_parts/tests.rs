#[cfg(test)]
mod tests {
    #[test]
    fn empty_write_preserves_mapping_boundaries_and_fault_address() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, 1, MemoryPermissions::READ_EXECUTE, &[0x90])
            .unwrap();
        assert_eq!(memory.write_bytes(0x1000, &[]), Ok(()));
        assert_eq!(memory.write_bytes(0x1001, &[]), Ok(()));
        assert_eq!(
            memory.write_bytes(0x1002, &[]),
            Err(MemoryError::UnmappedAddress(0x1002))
        );
        assert_eq!(memory.write_fault, Some(0x1002));
        assert_eq!(memory.fetch_instruction_byte(0x1000), Ok(0x90));
    }

    #[test]
    fn image_verification_reuses_mapping_across_pages_and_rechecks_after_insert() {
        let mut memory = GuestMemory::new();
        let base = 0x10000;
        memory
            .map_region_with_data(base, 0x20000, MemoryPermissions::READ_EXECUTE, &vec![0x90; 0x20000])
            .unwrap();
        assert_eq!(memory.contiguous_code_matches::<4>(base, &[0x90; 4]), Some(true));
        FIRST_ENDING_AFTER_CALLS.with(|calls| calls.set(0));
        for page in 0..32 {
            assert_eq!(memory.hot_image_code_matches(base + page * 4096, &[0x90; 4]), Some(true));
        }
        FIRST_ENDING_AFTER_CALLS.with(|calls| assert_eq!(calls.get(), 1));
        memory.map_region(0x1000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        assert_eq!(memory.hot_image_code_matches(base, &[0xcc; 4]), Some(false));
        assert_eq!(memory.hot_image_code_matches(base + 0x1ffff, &[0x90; 4]), None);
    }

    #[test]
    fn code_comparison_follows_replaced_storage_and_writable_windows() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x4000, 4, MemoryPermissions::READ_EXECUTE, &[1; 4])
            .unwrap();
        let matches = |m: &GuestMemory, byte| {
            m.contiguous_code_matches::<4>(0x4000, &[byte; 4]) == Some(true)
        };
        assert_eq!(memory.hot_image_code_matches(0x4000, &[1; 4]), None);
        assert!(matches(&memory, 1));
        assert_eq!(memory.hot_image_code_matches(0x4000, &[1; 4]), Some(true));
        assert_eq!(memory.hot_image_code_matches(0x4000, &[2; 4]), Some(false));
        assert_eq!(memory.hot_image_code_matches(0x4001, &[1; 4]), None);
        let probe = |m: &GuestMemory, expected: u8, cached: bool| {
            let mut dst = [0; 2];
            let span = SharedMemory::new(m)
                .read_with_image_span::<true>(0x4002, &mut dst)
                .unwrap();
            assert_eq!(dst, [expected; 2]);
            assert_eq!(span.is_some(), cached);
        };
        probe(&memory, 1, true);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert!(matches(&memory, 1));
                    assert!(!matches(&memory, 2));
                });
            }
        });
        memory.regions[0].permissions.write = true;
        assert_eq!(memory.hot_image_code_matches(0x4000, &[1; 4]), None);
        memory
            .with_dense_exclusive(0x4000, |v| *v = vec![2; 4])
            .unwrap();
        assert!(matches(&memory, 2));
        probe(&memory, 2, false);
        memory.regions[0].permissions.write = false;
        assert_eq!(memory.hot_image_code_matches(0x4000, &[1; 4]), None);
        assert!(matches(&memory, 2));
        assert_eq!(memory.hot_image_code_matches(0x4000, &[2; 4]), Some(true));
        let RegionData::Dense(bytes) = &mut memory.regions[0].data else {
            panic!("expected dense code");
        };
        *bytes.get_mut() = vec![3; 4];
        assert!(!matches(&memory, 2));
        assert!(matches(&memory, 3));
        probe(&memory, 3, true);
    }

    #[test]
    fn uncommitted_gpu_span_requires_one_reservation_and_grants_no_access() {
        use crate::memory::GuestMemory;
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(3).unwrap();
        let base = memory.wave48_reserve_gpu_va(0, 65536).unwrap();
        memory.wave48_reserve_gpu_va(base + 65536, 65536).unwrap();
        assert!(memory.uncommitted_gpu_span(base + 4096, 39304));
        assert!(!memory.uncommitted_gpu_span(base + 65535, 2));
        assert!(!memory.uncommitted_gpu_span(base, 0));
        assert!(!memory.uncommitted_gpu_span(u64::MAX, 2));
        assert!(memory.read_u8(base + 4096).is_err());
    }

    #[test]
    fn volume_allocation_requires_live_bounded_storage() {
        use crate::memory::{GuestMemory, MemoryPermissions};
        let mut memory = GuestMemory::new();
        let base = memory.map_xmem_allocation(0, 65536, MemoryPermissions::READ_WRITE).unwrap();
        assert!(memory.volume_allocation(base + 4096, 39304));
        assert!(!memory.volume_allocation(base + 65535, 2));
        assert!(!memory.volume_allocation(u64::MAX, 2));
        assert!(memory.release_xmem_allocation(base));
        assert!(!memory.volume_allocation(base, 39304));
    }

    /// CPU proof for the dense-region UMA view: it aliases the region's own
    /// host bytes (no copy), and its keeper keeps those bytes alive after
    /// the whole `GuestMemory` is dropped.
    #[test]
    fn dense_region_uma_alias_shares_host_bytes_and_pins_backing() {
        use crate::memory::{GuestMemory, MemoryPermissions, RegionData};

        let page = xenora_metal::APPLE_VM_PAGE_SIZE;
        let len = page * 4;
        let pattern: Vec<u8> = (0..len).map(|index| (index * 7 + 3) as u8).collect();
        let (view, offset, base) = {
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(0x4000, len, MemoryPermissions::READ_WRITE, &pattern)
                .unwrap();
            let (_, region) = memory.first_ending_after(0x4000).unwrap();
            let RegionData::Dense(bytes) = &region.data else {
                panic!("mapped region is dense");
            };
            let base = bytes.as_ptr();
            // No wrapper yet: the region is the sole owner of its bytes.
            assert_eq!(bytes.keeper_strong_count(), 1);
            let (view, offset) = bytes.shared_region().expect("page-aligned interior");
            // The keeper is a second owner until the view drops.
            assert_eq!(bytes.keeper_strong_count(), 2);
            assert_eq!(view.as_bytes().as_ptr(), base.wrapping_add(offset));
            assert_eq!(
                view.as_bytes(),
                &pattern[offset..offset + view.len()],
                "wrapper must expose the region's exact bytes"
            );
            (view, offset, base)
        };
        // `memory` is gone, so the region's own handle is dropped; only the
        // UMA keeper remains and the bytes are still readable and unchanged.
        assert_eq!(
            view.as_bytes(),
            &pattern[offset..offset + view.len()],
            "keeper must pin the bytes after the region is dropped"
        );
        assert!(!base.is_null());
        drop(view);
    }

    #[test]
    fn free_span_revisits_paused_streams_and_keeps_first_fit() {
        let mut memory = GuestMemory::new();
        for base in [16, 48, 96] {
            memory
                .map_region(base, 8, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.module_reservations = vec![(8, 16), (40, 48)];
        memory.wave48_sparse = vec![(32, 40)];
        memory.virtual_reservations.push(super::VirtualReservation {
            base: 24,
            end: 32,
            allocation_protect: 0,
        });
        let occupied = memory.occupied_intervals();
        for alignment in [1, 3, 8, 16] {
            for size in [1, 8, 40, 41] {
                for lower in 0..=96 {
                    let expected = (lower..=104 - size)
                        .find(|&b| {
                            b % alignment == 0
                                && occupied.iter().all(|&(s, e)| b + size <= s || b >= e)
                        })
                        .ok_or(MemoryError::AllocationFailed);
                    assert_eq!(memory.find_free_span(size, lower, 104, alignment), expected);
                }
            }
        }
    }

    #[test]
    fn occupied_intervals_coalesce_committed_regions_inside_reservations() {
        use crate::memory::MemoryPermissions;
        let mut memory = crate::memory::GuestMemory::new();
        // Committed headers and sections inside the retained module span, as
        // batch mapping leaves them.
        memory
            .map_region(0x180_0000_0000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x180_0000_1000, 4096, MemoryPermissions::READ_EXECUTE)
            .unwrap();
        memory
            .reserve_module_image_span(0x180_0000_0000, 0x180_0000_8000)
            .unwrap();
        // An adjacent unrelated allocation and a disjoint one.
        memory
            .map_region(0x180_0000_8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let intervals = memory.occupied_intervals();
        // No two emitted intervals overlap, and the union is exact: the small
        // disjoint region stays its own interval, while everything inside or
        // adjacent to the reservation merges into one span.
        assert!(intervals.contains(&(0x10000, 0x11000)));
        assert!(intervals.contains(&(0x180_0000_0000, 0x180_0000_9000)));
        for pair in intervals.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "overlapping emission: {pair:?}");
        }
    }

    #[test]
    fn release_module_image_reclaims_the_span_and_keeps_unrelated_regions() {
        use crate::memory::MemoryPermissions;
        let mut memory = crate::memory::GuestMemory::new();
        // An unrelated virtual allocation before and after the module span.
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x180_0001_0000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Committed headers and one section inside the retained module span.
        memory
            .map_region(0x180_0000_0000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x180_0000_1000, 4096, MemoryPermissions::READ_EXECUTE)
            .unwrap();
        memory
            .reserve_module_image_span(0x180_0000_0000, 0x180_0000_8000)
            .unwrap();
        assert!(memory.release_module_image(0x180_0000_0000));
        // The reservation and its committed regions are gone.
        assert!(memory.read_u64(0x180_0000_0000).is_err());
        assert!(memory.read_u64(0x180_0000_1000).is_err());
        // Unrelated allocations survive.
        assert!(memory.read_u64(0x10000).is_ok());
        assert!(memory.read_u64(0x180_0001_0000).is_ok());
        // The holes are allocatable again, including inside the old span.
        assert!(
            memory
                .map_region(0x180_0000_4000, 4096, MemoryPermissions::READ_WRITE)
                .is_ok()
        );
        // A second release of the same base reports absence.
        assert!(!memory.release_module_image(0x180_0000_0000));
    }

    use super::*;

    #[test]
    fn runtime_tls_storage_releases_with_either_owner() {
        let mut memory = GuestMemory::new();
        let module = 0x180_0000_0000;
        memory
            .reserve_module_image_span(module, module + 0x10000)
            .unwrap();
        let first_array = memory
            .map_thread_region(0x30000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let second_array = memory
            .map_thread_region(0x40000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let first_storage = memory
            .map_thread_region(0x50000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        let second_storage = memory
            .map_thread_region(0x60000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        let unrelated = memory
            .map_thread_region(0x70000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(first_array + 8, first_storage).unwrap();
        memory.write_u64(second_array + 8, second_storage).unwrap();
        memory.record_runtime_tls_slot(module, first_array, 1, Some(first_storage));
        memory.record_runtime_tls_slot(module, second_array, 1, Some(second_storage));
        memory.write_u64(second_array + 16, 1).unwrap();
        memory.record_runtime_tls_slot(module, second_array, 2, None);
        assert!(memory.release_thread_region(first_array));
        assert!(memory.read_u64(first_storage).is_err());
        assert!(memory.runtime_tls_index_in_use(1));
        // Changing a guest pointer must never change the storage owner.
        memory.write_u64(second_array + 8, unrelated).unwrap();
        assert!(memory.release_module_image(module));
        assert_eq!(memory.read_u64(second_array + 8), Ok(0));
        assert_eq!(memory.read_u64(second_array + 16), Ok(0));
        assert!(memory.read_u64(second_storage).is_err());
        assert_eq!(memory.read_u64(unrelated), Ok(0));
        assert!(!memory.runtime_tls_index_in_use(1));
        assert!(!memory.runtime_tls_index_in_use(2));
    }

    #[test]
    fn private_heap_destruction_reclaims_only_owned_regions() {
        let mut memory = GuestMemory::new();
        let private = memory.create_private_heap(0).unwrap();
        let peer = memory.create_private_heap(0).unwrap();
        let address = memory.map_heap_allocation(private, 16).unwrap();
        let retained = memory.map_heap_allocation(peer, 16).unwrap();
        assert!(!memory.release_heap_allocation(peer, address));
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, address), None);
        // A release attempt on the wrong heap must not erase the owner's
        // exact-size record. LocalFree's fixed-handle fallback relies on this
        // when a guest passes the backing address of a movable allocation.
        assert_eq!(memory.heap_allocation_size(private, address), Some(16));
        assert!(!memory.destroy_private_heap(PROCESS_HEAP));
        assert!(memory.destroy_private_heap(private));
        assert!(!memory.destroy_private_heap(private));
        assert!(memory.map_heap_allocation(private, 16).is_err());
        assert!(memory.read_u8(address).is_err());
        assert_eq!(memory.read_u8(retained), Ok(0));
        assert_ne!(memory.create_private_heap(0).unwrap(), private);
    }

    #[test]
    fn protection_rejects_unsupported_allocation_ownership() {
        let mut memory = GuestMemory::new();
        let heap = memory.map_heap_allocation(PROCESS_HEAP, 0x1000).unwrap();
        let xmem = memory
            .map_xmem_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        for base in [heap, xmem] {
            assert_eq!(
                memory.validate_committed_protection_range(base, base + 0x1000),
                Err(ProtectionError::UnsupportedAllocation)
            );
            memory.write_u8(base, 0x5a).unwrap();
        }
    }

    #[test]
    fn xmem_allocations_have_a_distinct_owner_and_share_the_virtual_budget() {
        let mut memory = GuestMemory::new();
        let before = memory.usage().1;
        let virtual_base = memory
            .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let xmem_base = memory
            .map_xmem_allocation(0, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_ne!(virtual_base, xmem_base);
        assert_eq!(memory.usage().1, before + 0x3000);

        assert!(!memory.release_virtual_allocation(xmem_base));
        assert!(!memory.release_xmem_allocation(virtual_base));
        assert_eq!(memory.read_u8(xmem_base), Ok(0));
        assert_eq!(memory.read_u8(virtual_base), Ok(0));

        assert!(memory.release_xmem_allocation(xmem_base));
        assert!(memory.release_virtual_allocation(virtual_base));
        assert_eq!(memory.usage().1, before);
    }

    #[test]
    fn heap_allocations_commit_page_slack_but_report_exact_sizes() {
        // The Windows CRT heap carves blocks out of page-committed arenas, so
        // the bytes just past a small allocation are committed zeroes rather
        // than a fault (#1421). The heap APIs keep reporting the exact
        // requested size regardless.
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 8).unwrap();
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(8));
        for at in [base, base + 8, base + 4095] {
            assert_eq!(memory.read_u8(at), Ok(0));
            assert_eq!(memory.write_u8(at, 0xaa), Ok(()));
        }
        assert_eq!(
            memory.read_u8(base + 4096),
            Err(MemoryError::UnmappedAddress(base + 4096))
        );
        // A zero-length request stays a zero-length marker: no byte of it is
        // committed, and it can share its base with other empty markers.
        // It must never alias a live *nonzero* same-heap block, whose exact
        // size record it would otherwise overwrite.
        let empty = memory.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, empty), Some(0));
        assert_ne!(empty, base);
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(8));
        // Growth inside the committed page is a pure in-place size change:
        // the base cannot move, even when a move is allowed.
        let grown = memory
            .resize_heap_allocation(PROCESS_HEAP, base, 4000, false)
            .unwrap();
        assert_eq!(grown, base);
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(4000));
        assert_eq!(memory.read_u8(base), Ok(0xaa));
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, base, 0, true),
            Ok(base)
        );
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(0));
    }

    #[test]
    fn heap_resize_moves_only_when_allowed_and_preserves_bytes() {
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 19).unwrap();
        let neighbor = memory.map_heap_allocation(PROCESS_HEAP, 1).unwrap();
        memory.write_u8(base, 0xab).unwrap();
        memory.write_u8(neighbor, 0xcd).unwrap();
        let growth = (neighbor - base) as usize + 1;
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, base, growth, true),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(19));
        let moved = memory
            .resize_heap_allocation(PROCESS_HEAP, base, growth, false)
            .unwrap();
        assert_ne!(moved, base);
        assert_eq!(memory.read_u8(moved), Ok(0xab));
        assert_eq!(memory.read_u8(neighbor), Ok(0xcd));
        assert_eq!(memory.read_u8(moved + growth as u64 - 1), Ok(0));
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), None);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, moved, 1, true),
            Ok(moved)
        );
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, moved), Some(1));
    }

    #[test]
    fn page_data_check_covers_group_edges_and_unaligned_tails() {
        let mut storage = [0u8; 323];
        for len in [0, 1, 31, 32, 33, 159, 160, 161, 288, 322] {
            let bytes = &mut storage[1..1 + len];
            assert!(!page_has_data(bytes));
            for i in 0..len {
                bytes[i] = 1;
                assert!(page_has_data(bytes), "len={len} i={i}");
                bytes[i] = 0;
            }
        }
    }

    #[test]
    fn wave49_demand_backing_zero_cross_page_clone_release() {
        let mut m = GuestMemory::new();
        let large = 0x4940_0000u64;
        assert!(m.wave49_commit_gpu_va(large).is_err());
        m.wave48_configure_gpu_va(4).unwrap();
        let a = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let b = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let c = m.wave49_commit_gpu_va(large).unwrap();
        assert_eq!(c, b + (24u64 << 30));
        assert_eq!(c % W49_ALIGN, 0);
        assert!(m.read_u8(a).is_err());
        assert_eq!(m.read_u64(c), Ok(0));
        assert_eq!(m.read_u64(c + large - 8), Ok(0));
        assert!(m.fetch_instruction_byte(c).is_err());
        let at = c + W49_PAGE as u64 - 3;
        m.write_u64(at, 0x1234_5678_9abc_def0).unwrap();
        assert_eq!(m.read_u64(at), Ok(0x1234_5678_9abc_def0));
        assert_eq!(m.read_u8(at + 2), Ok(0xbc));
        assert_eq!(m.read_u16(at + 1), Ok(0xbcde));
        assert_eq!(m.read_u32(at + 3), Ok(0x3456_789a));
        assert_eq!(m.read_u64(at + 3), Ok(0x12_3456_789a));
        let r = m.regions.iter().find(|r| r.base == c).unwrap();
        match &r.data {
            RegionData::Wave49 { pages, .. } => assert_eq!(pages.len(), 2),
            _ => panic!("expected demand-backed region"),
        }
        let mut clone = m.clone();
        clone.write_u64(at, 42).unwrap();
        assert_eq!(m.read_u64(at), Ok(0x1234_5678_9abc_def0));
        assert_eq!(clone.read_u64(at), Ok(42));
        assert!(m.write_u64(c + large - 4, 1).is_err());
        assert_eq!(m.read_u64(c + large - 8), Ok(0));
        assert!(!m.wave49_release_gpu_va(c + W49_ALIGN));
        assert!(!m.wave48_release_gpu_va(c));
        assert!(m.wave49_release_gpu_va(c));
        assert!(m.read_u8(c).is_err());
        assert_eq!(m.wave49_commit_gpu_va(large), Ok(c));
        assert_eq!(m.read_u64(at), Ok(0));
    }

    #[test]
    fn wave101_promotion_budget_failure_preserves_reservation() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: 2 * W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let a = m.wave48_reserve_gpu_va(0, W49_ALIGN).unwrap();
        let b = m.wave48_reserve_gpu_va(0, W49_ALIGN).unwrap();
        assert_eq!(m.wave101_commit_reserved_gpu_va(a), Ok(a));
        assert_eq!(
            m.wave101_commit_reserved_gpu_va(a),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(
            m.wave101_commit_reserved_gpu_va(b),
            Err(MemoryError::AllocationFailed)
        );
        assert!(m.read_u8(b).is_err());
        assert!(m.wave48_reserve_gpu_va(b, W49_ALIGN).is_err());
        assert_eq!(m.wave50_xmem_usage(), (W49_ALIGN, 0));
        assert!(m.wave49_release_gpu_va(a));
        assert_eq!(m.wave101_commit_reserved_gpu_va(b), Ok(b));
        assert_eq!(m.read_u64(b), Ok(0));
        assert!(m.fetch_instruction_byte(b).is_err());
        m.write_u64(b + W49_PAGE as u64 - 4, 0x123456789abcdef0)
            .unwrap();
        assert_eq!(m.wave50_xmem_usage(), (W49_ALIGN, 2 * W49_PAGE as u64));
        assert_eq!(m.read_u64(b + W49_PAGE as u64 - 4), Ok(0x123456789abcdef0));
        assert!(m.wave49_release_gpu_va(b));
        assert_eq!(m.wave50_xmem_usage(), (0, 0));
    }

    #[test]
    fn wave101_promotion_rejects_interior_and_misaligned_bases() {
        let mut m = GuestMemory::new();
        let (lo, _) = m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave48_reserve_gpu_va(lo + 65536, 65536).unwrap();
        assert!(m.wave101_commit_reserved_gpu_va(p).is_err());
        assert!(m.wave101_commit_reserved_gpu_va(p + 1).is_err());
        assert!(m.wave48_release_gpu_va(p));
        let p = m.wave48_reserve_gpu_va(lo, W49_ALIGN).unwrap();
        assert!(m.wave101_commit_reserved_gpu_va(p + 65536).is_err());
        assert!(m.wave48_release_gpu_va(p));
    }

    #[test]
    fn shared_sparse_atomic_updates_serialize_and_preserve_snapshots() {
        let mut live = GuestMemory::new();
        live.wave48_configure_gpu_va(4).unwrap();
        let base = live.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        live.write_u64(base, 1).unwrap();
        let snapshot = live.clone();
        let before = live.wave50_xmem_usage();
        let shared = crate::memory::SharedMemory::new(&live);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(move || {
                    for _ in 0..1024 {
                        shared.atomic_rmw(base, 8, |bytes| {
                            let old = u64::from_le_bytes(bytes.try_into().unwrap());
                            bytes.copy_from_slice(&(old + 1).to_le_bytes());
                            ((), true)
                        }).unwrap();
                    }
                });
            }
        });
        assert_eq!(live.read_u64(base), Ok(4097));
        assert_eq!(snapshot.read_u64(base), Ok(1));
        for offset in [W49_PAGE - 1, W49_PAGE] {
            assert!(shared.atomic_rmw::<()>(base + offset as u64, 8, |_| unreachable!()).is_err());
        }
        shared.atomic_rmw(base, 8, |bytes| {
            bytes.fill(0);
            ((), true)
        }).unwrap();
        assert_eq!(live.read_u64(base), Ok(0));
        assert_eq!(live.wave50_xmem_usage(), before);
    }

    #[test]
    fn shared_sparse_writers_detach_from_snapshot_without_changing_residency() {
        let mut live = GuestMemory::new();
        live.wave48_configure_gpu_va(4).unwrap();
        let base = live.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        live.write_u64(base, u64::MAX).unwrap();
        let snapshot = live.clone();
        let before = live.wave50_xmem_usage();
        let shared = crate::memory::SharedMemory::new(&live);
        std::thread::scope(|scope| {
            for i in 0..8u8 {
                scope.spawn(move || shared.write_bytes(base + u64::from(i), &[i]).unwrap());
            }
        });
        assert_eq!(live.read_u64(base), Ok(0x0706_0504_0302_0100));
        assert_eq!(snapshot.read_u64(base), Ok(u64::MAX));
        assert!(shared.write_bytes(base, &[0; W49_PAGE]).is_err());
        assert!(shared.write_bytes(base + W49_PAGE as u64, &[1]).is_err());
        assert_eq!(live.wave50_xmem_usage(), before);
    }

    #[test]
    fn sparse_snapshots_isolate_writes_fills_and_resident_charges() {
        let mut live = GuestMemory::new();
        live.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: 2 * W49_PAGE as u64,
        });
        live.wave48_configure_gpu_va(4).unwrap();
        let p = live.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        let second = p + W49_PAGE as u64;
        live.write_u64(second - 4, u64::MAX).unwrap();
        let mut snapshot = live.clone();
        live.write_bytes(second - 4, &[0]).unwrap();
        live.write_bytes(second, &[7]).unwrap();
        assert_eq!(snapshot.read_u64(second - 4), Ok(u64::MAX));
        let original = snapshot.clone();
        snapshot.wave51_fill_bytes(second - 4, 4, 0).unwrap();
        snapshot.wave51_fill_bytes(second, 4, 9).unwrap();
        assert_eq!(original.read_u64(second - 4), Ok(u64::MAX));
        assert_eq!(live.read_u64(second - 4), Ok(0xffff_ff07_ffff_ff00));
        assert_eq!(snapshot.read_u64(second - 4), Ok(0x0909_0909_0000_0000));
        assert_eq!(snapshot.wave50_xmem_usage().1, W49_PAGE as u64);
        assert_eq!(original.wave50_xmem_usage().1, 2 * W49_PAGE as u64);
    }

    #[test]
    fn wave103_decommit_preserves_address_and_reclaims_payload() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: 2 * W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        m.write_u64(p + W49_PAGE as u64 - 4, u64::MAX).unwrap();
        assert_eq!(m.wave50_xmem_usage(), (W49_ALIGN, 2 * W49_PAGE as u64));
        assert!(!m.wave103_decommit_to_reservation(p + 1));
        assert_eq!(m.read_u64(p + W49_PAGE as u64 - 4), Ok(u64::MAX));
        assert!(m.wave103_decommit_to_reservation(p));
        assert_eq!(m.wave50_xmem_usage(), (0, 0));
        assert!(m.read_u8(p).is_err());
        assert!(m.wave48_reserve_gpu_va(p, W49_ALIGN).is_err());
        assert!(!m.wave103_decommit_to_reservation(p));
        assert_eq!(m.wave101_commit_reserved_gpu_va(p), Ok(p));
        assert_eq!(m.read_u64(p + W49_PAGE as u64 - 4), Ok(0));
        assert!(m.wave49_release_gpu_va(p));
    }

    #[test]
    fn wave103_decommit_capacity_failure_preserves_bytes() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        m.write_u8(p, 0x5a).unwrap();
        let reservations: Vec<_> = (0..32)
            .map(|_| m.wave48_reserve_gpu_va(0, 65536).unwrap())
            .collect();
        assert!(!m.wave103_decommit_to_reservation(p));
        assert_eq!(m.read_u8(p), Ok(0x5a));
        assert!(m.wave48_release_gpu_va(reservations[0]));
        assert!(m.wave103_decommit_to_reservation(p));
        assert!(m.read_u8(p).is_err());
        assert!(m.wave48_release_gpu_va(p));
    }

    #[test]
    fn wave49_alignment_budget_and_zero_reclaim() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_MAX_COMMITTED,
            resident: W49_PAGE as u64,
        });
        let (lo, _) = m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(lo, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(m.wave49_commit_gpu_va(1).is_err());
        assert!(m.wave49_commit_gpu_va(0).is_err());
        let c = m.wave49_commit_gpu_va(W49_MAX_COMMITTED).unwrap();
        assert_eq!(c, lo + W49_ALIGN);
        assert!(m.wave49_commit_gpu_va(W49_ALIGN).is_err());
        m.write_u8(c, 7).unwrap();
        m.write_bytes(c, &[0; W49_PAGE]).unwrap();
        match &m.regions.iter().find(|r| r.base == c).unwrap().data {
            RegionData::Wave49 { pages, .. } => assert!(pages.is_empty()),
            _ => panic!("expected demand-backed region"),
        }
        assert_eq!(m.read_u8(c), Ok(0));
        assert!(
            m.map_region(c + W49_ALIGN, 4096, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        assert!(m.wave49_release_gpu_va(c));
        assert_eq!(m.wave49_commit_gpu_va(W49_ALIGN), Ok(c));
    }

    #[test]
    fn wave51_large_zero_fill_reclaims_pages_and_preserves_edges() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 4u64 << 30,
            resident: 4 * W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let size = 2u64 << 30;
        let p = m.wave49_commit_gpu_va(size).unwrap();
        m.write_u8(p, 1).unwrap();
        m.write_u8(p + 10, 2).unwrap();
        m.write_u8(p + 65536, 3).unwrap();
        m.write_u8(p + size - 1, 4).unwrap();
        m.wave51_fill_bytes(p + 1, size - 2, 0).unwrap();
        assert_eq!(m.read_u8(p), Ok(1));
        assert_eq!(m.read_u8(p + 10), Ok(0));
        assert_eq!(m.read_u8(p + 65536), Ok(0));
        assert_eq!(m.read_u8(p + size - 1), Ok(4));
        assert_eq!(m.wave50_xmem_usage(), (size, 2 * W49_PAGE as u64));
        m.wave51_fill_bytes(p, size, 0).unwrap();
        assert_eq!(m.wave50_xmem_usage(), (size, 0));
    }

    #[test]
    fn wave51_fill_preflights_permissions_and_resident_budget() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 2 * W49_ALIGN,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        m.wave51_fill_bytes(p + 3, 10, 0xab).unwrap();
        assert_eq!(m.read_u8(p + 2), Ok(0));
        assert_eq!(m.read_u8(p + 3), Ok(0xab));
        assert_eq!(m.read_u8(p + 12), Ok(0xab));
        assert_eq!(m.read_u8(p + 13), Ok(0));
        assert_eq!(
            m.wave51_fill_bytes(p, 2 * W49_PAGE as u64, 0xcd),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(m.read_u8(p + 3), Ok(0xab));
        assert_eq!(m.read_u8(p + W49_PAGE as u64), Ok(0));
        assert!(m.wave51_fill_bytes(p, W49_ALIGN + 1, 0).is_err());
        assert_eq!(m.read_u8(p + 3), Ok(0xab));
        assert!(m.wave51_fill_bytes(u64::MAX, 2, 0).is_err());
        assert_eq!(m.wave51_fill_bytes(0, 0, 0xff), Ok(()));
        m.map_region(0x10000, 16, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region(0x10010, 16, MemoryPermissions::READ_ONLY)
            .unwrap();
        m.write_u8(0x10000, 9).unwrap();
        assert!(m.wave51_fill_bytes(0x10000, 32, 1).is_err());
        assert_eq!(m.read_u8(0x10000), Ok(9));
        m.wave51_fill_bytes(0x10000, 16, 5).unwrap();
        assert_eq!(m.read_u8(0x1000f), Ok(5));
    }

    #[test]
    fn wave50_large_commits_and_resident_budget() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 16u64 << 30,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let a = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let b = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let c = m.wave49_commit_gpu_va(0x4940_0000).unwrap();
        let d = m.wave49_commit_gpu_va(0x8970_0000).unwrap();
        assert_eq!(a + (24u64 << 30), b);
        assert_eq!(b + (24u64 << 30), c);
        assert_eq!(d, c + 0x4940_0000);
        assert_eq!(d % W49_ALIGN, 0);
        assert_eq!(m.wave50_xmem_usage(), (0xd2b0_0000, 0));
        assert_eq!(m.read_u64(d + 0x8970_0000 - 8), Ok(0));
        m.write_u8(c, 7).unwrap();
        assert_eq!(m.wave50_xmem_usage().1, W49_PAGE as u64);
        assert_eq!(m.write_u8(d, 1), Err(MemoryError::AllocationFailed));
        assert_eq!(m.read_u8(d), Ok(0));
        // A failing cross-page write may not modify its already-backed prefix.
        assert_eq!(
            m.write_u64(c + W49_PAGE as u64 - 4, u64::MAX),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(m.read_u64(c + W49_PAGE as u64 - 4), Ok(0));
        m.write_bytes(c, &[0; W49_PAGE]).unwrap();
        m.write_u8(d, 9).unwrap();
        assert_eq!(m.read_u8(d), Ok(9));
        assert!(m.wave49_release_gpu_va(d));
        assert_eq!(m.wave50_xmem_usage(), (0x4940_0000, 0));
    }

    #[test]
    fn wave50_configured_logical_budget_and_length_granularity() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 4 * W49_ALIGN,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        assert!(m.wave49_commit_gpu_va(65535).is_err());
        let p = m.wave49_commit_gpu_va(65536).unwrap();
        let q = m.wave49_commit_gpu_va(3 * W49_ALIGN).unwrap();
        assert_eq!(q, p + W49_ALIGN);
        assert!(m.wave49_commit_gpu_va(W49_ALIGN).is_err());
        assert!(m.wave49_release_gpu_va(q));
        assert_eq!(m.wave49_commit_gpu_va(3 * W49_ALIGN), Ok(q));
    }

    #[test]
    fn phoenix_cxxvi_placeholder_lifecycle() {
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        let ordinary = m.wave48_reserve_gpu_va(0, 0x20000).unwrap();
        assert!(m.cxxvi_split_placeholder(ordinary, 0x10000).is_err());
        let before = m.wave50_xmem_usage();
        let base = m.cxxvi_reserve_placeholder(0xb900000).unwrap();
        let sizes = [0x1000000u64, 0x2000000, 0x3000000, 0x4000000, 0x1900000];
        assert_eq!(sizes.iter().sum::<u64>(), 0xb900000);
        assert!(m.cxxvi_split_placeholder(base, 1).is_err());
        assert!(m.cxxvi_split_placeholder(base, 0xb910000).is_err());
        assert!(m.cxxvi_split_placeholder(base, 0xb900000).is_err());
        assert!(m.cxxvi_replace_placeholder(base, sizes[0], 0x1004).is_err());
        let mut cursor = base;
        for size in &sizes[..4] {
            m.cxxvi_split_placeholder(cursor, *size).unwrap();
            cursor += size;
        }
        cursor = base;
        for (size, protect) in sizes
            .into_iter()
            .zip([0x1004, 0x1404, 0x8404, 0x2404, 0x2004])
        {
            assert!(m.cxxvi_replace_placeholder(cursor, size, 4).is_err());
            assert_eq!(
                m.cxxvi_replace_placeholder(cursor, size, protect).unwrap(),
                cursor
            );
            assert!(m.cxxvi_replace_placeholder(cursor, size, protect).is_err());
            assert!(m.cxxvi_split_placeholder(cursor, 0x10000).is_err());
            assert!(m.wave101_commit_reserved_gpu_va(cursor).is_err());
            assert!(!m.can_read(cursor, 1));
            assert!(!m.can_write(cursor + size - 1, 1));
            assert!(m.wave48_reserve_gpu_va(cursor, 0x10000).is_err());
            assert_eq!(
                m.cxxvi_placeholders.get(&cursor),
                Some(&(cursor + size, Some(protect)))
            );
            cursor += size;
        }
        assert_eq!(m.wave50_xmem_usage(), before);
        cursor = base;
        for size in sizes {
            assert!(m.wave48_release_gpu_va(cursor));
            assert!(!m.cxxvi_placeholders.contains_key(&cursor));
            cursor += size;
        }
        assert_eq!(m.wave50_xmem_usage(), before);
    }

    #[test]
    fn phoenix_cxxvii_exclusive_physical_mapping() {
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(0x100000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let count_ptr = 0x100000;
        let array = 0x100100;
        m.write_u64(count_ptr, 2960).unwrap();
        assert_eq!(m.cxiv_allocate_pages(0x280, count_ptr, array), Ok(2960));
        let base = m.cxxvi_reserve_placeholder(0xb900000).unwrap();
        let sizes = [0xa00000u64, 0x100000, 0x1b00000, 0x2f00000, 0x6400000];
        let mut bases = [0u64; 5];
        let mut cursor = base;
        for (i, size) in sizes.iter().enumerate() {
            bases[i] = cursor;
            if i < 4 {
                m.cxxvi_split_placeholder(cursor, *size).unwrap();
            }
            cursor += size;
        }
        assert_eq!(cursor, base + 0xb900000);
        assert_eq!(
            m.cxxvii_map_physical_pages(bases[0], sizes[0] / 65536, array),
            Err(487)
        );
        for (i, p) in [0x1004, 0x1404, 0x8404, 0x2404, 0x2004]
            .into_iter()
            .enumerate()
        {
            m.cxxvi_replace_placeholder(bases[i], sizes[i], p).unwrap();
        }
        // The destination reservation installs exactly once; tokens may
        // be aliased by later windows (pager_window_alias_tests), so the
        // bases below each take their own pfns slice exactly once.
        let before = m.wave50_xmem_usage();
        assert_eq!(m.cxxvii_map_physical_pages(bases[3], 1, array), Err(487));
        let token = m.read_u64(array).unwrap();
        let second = m.read_u64(array + 8).unwrap();
        m.write_u64(array + 8, token).unwrap();
        assert_eq!(
            m.cxxvii_map_physical_pages(bases[3], sizes[3] / 65536, array),
            Err(87)
        );
        assert!(!m.can_read(bases[3], 1));
        assert_eq!(m.wave50_xmem_usage(), before);
        m.write_u64(array + 8, second).unwrap();
        let mut pfns = array;
        for i in [3usize, 4, 0, 1, 2] {
            let pages = sizes[i] / 65536;
            assert_eq!(
                m.cxxvii_map_physical_pages(bases[i], pages, pfns),
                Ok(bases[i])
            );
            assert_eq!(m.read_u8(bases[i]).unwrap(), 0);
            assert!(m.can_write(bases[i] + sizes[i] - 1, 1));
            assert!(m.fetch_instruction_byte(bases[i]).is_err());
            assert!(m.cxxvii_map_physical_pages(bases[i], pages, pfns).is_err());
            assert!(!m.wave49_release_gpu_va(bases[i]));
            assert!(!m.wave103_decommit_to_reservation(bases[i]));
            pfns += pages * 8;
        }
        assert_eq!(pfns, array + 2960 * 8);
        assert_eq!(m.cxxvii_mapped_tokens.len(), 2960);
        assert_eq!(m.cxxvii_mapped_ranges.len(), 5);
        assert_eq!(m.wave50_xmem_usage(), (before.0 + 0xb900000, before.1));
        m.write_u64(bases[3] + 65536 - 4, 0x123456789abcdef0)
            .unwrap();
        assert_eq!(
            m.read_u64(bases[3] + 65536 - 4).unwrap(),
            0x123456789abcdef0
        );
        // Lenient free (reference model): freeing a still-mapped token is
        // tolerated and keeps both the descriptor and the views alive.
        assert_eq!(m.cxiv_free_pages(1, array), Ok(()));
        assert_eq!(m.cxiv_physical_pages.len(), 2960);
    }

    #[test]
    fn wave48_sparse_reservations_are_uncommitted_and_exclusive() {
        let mut m = GuestMemory::new();
        let size = 24u64 << 30;
        assert!(m.wave48_reserve_gpu_va(0, size).is_err());
        let (low, high) = m.wave48_configure_gpu_va(4).unwrap();
        let before = m.usage();
        let a = m.wave48_reserve_gpu_va(0, size).unwrap();
        let b = m.wave48_reserve_gpu_va(0, size).unwrap();
        assert_eq!(a, low);
        assert_eq!(b, a + size);
        assert!(b + size - 1 <= high);
        assert_eq!(m.usage(), before);
        assert!(m.read_u8(a).is_err());
        assert!(
            m.map_region(a, 65536, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        assert!(m.reserve_module_image_span(a, a + 65536).is_err());
        assert!(m.wave48_reserve_gpu_va(a, 65536).is_err());
        assert!(m.wave48_reserve_gpu_va(0, size).is_err());
        assert!(m.wave48_configure_gpu_va(3).is_err());
        assert!(!m.wave48_release_gpu_va(a + 65536));
        assert!(m.wave48_release_gpu_va(a));
        assert!(!m.wave48_release_gpu_va(a));
        assert_eq!(m.wave48_reserve_gpu_va(0, size), Ok(a));
        assert_eq!(m.usage(), before);
    }
    #[test]
    fn wave48_sparse_validation_and_static_collision() {
        let mut m = GuestMemory::new();
        assert!(m.wave48_configure_gpu_va(2).is_err());
        let (low, _) = m.wave48_configure_gpu_va(3).unwrap();
        m.map_region(low, 65536, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(m.wave48_reserve_gpu_va(0, 0).is_err());
        assert!(m.wave48_reserve_gpu_va(0, 1).is_err());
        assert!(m.wave48_reserve_gpu_va(0, 24u64 << 30).is_err());
        assert!(m.wave48_reserve_gpu_va(low, 65536).is_err());
        assert_eq!(m.wave48_reserve_gpu_va(0, 65536), Ok(low + 65536));
        assert_eq!(m.wave48_configure_gpu_va(3).unwrap().0, low);
        assert!(m.wave48_reserve_gpu_va(u64::MAX - 65535, 65536).is_err());
    }

    #[test]
    fn module_reservations_reject_reused_holes_and_guide_dynamic_bases() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        let mut memory = GuestMemory::new();
        memory
            .reserve_module_image_span(BASE + 0x1000, BASE + 0x20000)
            .unwrap();

        for (base, size) in [
            (BASE + 0x1800, 0x100),
            (BASE + 0x2800, 0x1000),
            (BASE + 0x1800, 0),
        ] {
            assert_eq!(
                memory.map_region(base, size, MemoryPermissions::READ_WRITE),
                Err(MemoryError::OverlappingRegion {
                    base,
                    size: size as u64,
                })
            );
            assert_eq!(
                memory.map_virtual_allocation(base, size, MemoryPermissions::READ_WRITE),
                Err(MemoryError::OverlappingRegion {
                    base,
                    size: size as u64,
                })
            );
        }

        let allocated = memory
            .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(allocated, BASE);
        let after = memory
            .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(after, BASE + 0x20000);
    }

    #[test]
    fn module_reservations_bound_heap_growth_and_adjacency() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        let mut memory = GuestMemory::new();
        memory
            .reserve_module_image_span(BASE + 0x1000, BASE + 0x20000)
            .unwrap();
        memory
            .reserve_module_image_span(BASE + 0x20000, BASE + 0x30000)
            .unwrap();
        assert_eq!(
            memory.reserve_module_image_span(BASE + 0x1800, BASE + 0x28000),
            Err(MemoryError::OverlappingRegion {
                base: BASE + 0x1800,
                size: 0x26800,
            })
        );

        let heap = memory.map_heap_allocation(PROCESS_HEAP, 1).unwrap();
        assert_eq!(heap, BASE);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, heap, 0x1000, true),
            Ok(heap)
        );
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, heap, 0x1001, true),
            Err(MemoryError::AllocationFailed)
        );
        let moved = memory
            .resize_heap_allocation(PROCESS_HEAP, heap, 0x1001, false)
            .unwrap();
        assert_eq!(moved, BASE + 0x30000);
    }
}

#[cfg(test)]
mod instruction_fetch_tests {
    use super::{MemoryPermissions as P, *};

    fn denied(address: u64) -> Result<u8, MemoryError> {
        Err(MemoryError::PermissionViolation {
            address,
            required: "execute",
        })
    }
    fn missing(address: u64) -> Result<u8, MemoryError> {
        Err(MemoryError::UnmappedAddress(address))
    }

    #[test]
    fn fetch_reports_overflow_before_lookup() {
        let m = GuestMemory::new();
        for at in [0, 1, 0x1000, u64::MAX - 1] {
            assert_eq!(m.fetch_instruction_byte(at), missing(at));
        }
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX),
            Err(MemoryError::Overflow)
        );
        let mut m = GuestMemory::new();
        m.map_region(u64::MAX, 0, P::NO_ACCESS).unwrap();
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX),
            Err(MemoryError::Overflow)
        );
    }

    #[test]
    fn fetch_checks_execute_permission_for_every_byte_value() {
        let bytes: Vec<u8> = (0..=255).collect();
        for flags in 0..8 {
            let permission = P {
                read: flags & 1 != 0,
                write: flags & 2 != 0,
                execute: flags & 4 != 0,
            };
            let mut m = GuestMemory::new();
            m.map_region_with_data(0x1000, bytes.len(), permission, &bytes)
                .unwrap();
            for (offset, byte) in bytes.iter().enumerate() {
                let at = 0x1000 + offset as u64;
                assert_eq!(
                    m.fetch_instruction_byte(at),
                    if flags & 4 != 0 {
                        Ok(*byte)
                    } else {
                        denied(at)
                    },
                    "flags={flags}, at={at:x}"
                );
            }
        }
    }

    #[test]
    fn fetch_handles_sparse_and_out_of_order_mappings() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x3000, 2, P::READ_EXECUTE, &[0xc1, 0xc2])
            .unwrap();
        m.map_region_with_data(0, 2, P::READ_EXECUTE, &[0x01, 0x02])
            .unwrap();
        m.map_region_with_data(0x2000, 1, P::READ_ONLY, &[0xb1])
            .unwrap();
        m.map_region_with_data(0x1000, 2, P::READ_EXECUTE, &[0xa1, 0xa2])
            .unwrap();
        for (at, byte) in [
            (0, 1),
            (1, 2),
            (0x1000, 0xa1),
            (0x1001, 0xa2),
            (0x3000, 0xc1),
            (0x3001, 0xc2),
        ] {
            assert_eq!(m.fetch_instruction_byte(at), Ok(byte));
        }
        assert_eq!(m.fetch_instruction_byte(0x2000), denied(0x2000));
        for at in [2, 0xfff, 0x1002, 0x2001, 0x2fff, 0x3002] {
            assert_eq!(m.fetch_instruction_byte(at), missing(at));
        }
    }

    #[test]
    fn fetch_ignores_empty_mappings_at_shared_boundaries() {
        for zero_first in [false, true] {
            for execute in [false, true] {
                let mut m = GuestMemory::new();
                let permission = P {
                    read: false,
                    write: false,
                    execute,
                };
                if zero_first {
                    for _ in 0..7 {
                        m.map_region(0x1000, 0, P::READ_WRITE_EXECUTE).unwrap();
                    }
                }
                m.map_region_with_data(0x1000, 2, permission, &[0x34, 0x56])
                    .unwrap();
                for _ in 0..7 {
                    m.map_region(0x1000, 0, P::NO_ACCESS).unwrap();
                }
                for _ in 0..7 {
                    m.map_region(0x1002, 0, P::READ_WRITE_EXECUTE).unwrap();
                }
                for (at, byte) in [(0x1000, 0x34), (0x1001, 0x56)] {
                    assert_eq!(
                        m.fetch_instruction_byte(at),
                        if execute { Ok(byte) } else { denied(at) }
                    );
                }
                assert_eq!(m.fetch_instruction_byte(0x1002), missing(0x1002));
            }
        }
        let mut m = GuestMemory::new();
        for at in [1, 1, 2, 0x1000] {
            m.map_region(at, 0, P::READ_WRITE_EXECUTE).unwrap();
        }
        for at in [0, 1, 2, 3, 0x1000] {
            assert_eq!(m.fetch_instruction_byte(at), missing(at));
        }
    }

    #[test]
    fn fetch_checks_adjacent_mapping_permissions() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x1000, 1, P::READ_EXECUTE, &[0xa5])
            .unwrap();
        m.map_region_with_data(0x1001, 1, P::READ_WRITE, &[0x5a])
            .unwrap();
        m.map_region(0x1001, 0, P::READ_EXECUTE).unwrap();
        m.map_region_with_data(0x1002, 1, P::READ_EXECUTE, &[0xc3])
            .unwrap();
        assert_eq!(m.fetch_instruction_byte(0x1000), Ok(0xa5));
        assert_eq!(m.fetch_instruction_byte(0x1001), denied(0x1001));
        assert_eq!(m.fetch_instruction_byte(0x1002), Ok(0xc3));
        assert_eq!(m.fetch_instruction_byte(0x1003), missing(0x1003));
    }

    #[test]
    fn fetch_handles_the_highest_region_end() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(u64::MAX - 2, 2, P::READ_EXECUTE, &[0x12, 0x34])
            .unwrap();
        m.map_region(u64::MAX, 0, P::READ_EXECUTE).unwrap();
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX - 3),
            missing(u64::MAX - 3)
        );
        assert_eq!(m.fetch_instruction_byte(u64::MAX - 2), Ok(0x12));
        assert_eq!(m.fetch_instruction_byte(u64::MAX - 1), Ok(0x34));
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX),
            Err(MemoryError::Overflow)
        );
    }

    #[test]
    fn fetch_observes_writes_clones_and_mapping_changes() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x1000, 1, P::READ_WRITE_EXECUTE, &[0x11])
            .unwrap();
        let mut clone = m.clone();
        m.write_u8(0x1000, 0x22).unwrap();
        clone.write_u8(0x1000, 0x33).unwrap();
        assert_eq!(m.fetch_instruction_byte(0x1000), Ok(0x22));
        assert_eq!(clone.fetch_instruction_byte(0x1000), Ok(0x33));
        let base = m
            .map_virtual_allocation(0x4000, 1, P::READ_WRITE_EXECUTE)
            .unwrap();
        m.write_u8(base, 0x44).unwrap();
        assert_eq!(m.fetch_instruction_byte(base), Ok(0x44));
        assert!(m.release_virtual_allocation(base));
        assert_eq!(m.fetch_instruction_byte(base), missing(base));
        m.map_region_with_data(base, 1, P::READ_ONLY, &[0x55])
            .unwrap();
        assert_eq!(m.fetch_instruction_byte(base), denied(base));
        assert_eq!(clone.fetch_instruction_byte(base), missing(base));
    }

    #[test]
    fn fetch_keeps_first_mapping_priority_after_empty_heap_growth() {
        // Existing private allocation methods can grow a zero allocation onto an
        // earlier mapping at its base. The fetch-only patch must preserve the
        // original mapping's priority even for this already-representable state.
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x1000, 1, P::READ_EXECUTE, &[0x90])
            .unwrap();
        const BASE: u64 = 0x0000_0003_0000_0000;
        m.map_region_with_data(BASE, 4, P::READ_EXECUTE, &[0x11, 0x22, 0x33, 0x44])
            .unwrap();
        let empty = m.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(empty, BASE);
        assert_eq!(
            m.resize_heap_allocation(PROCESS_HEAP, empty, 2, true),
            Ok(BASE)
        );
        assert_eq!(m.fetch_instruction_byte(BASE), Ok(0x11));
        assert_eq!(m.fetch_instruction_byte(BASE + 1), Ok(0x22));
        assert_eq!(m.fetch_instruction_byte(BASE + 3), Ok(0x44));
    }
}

#[cfg(test)]
mod data_access_contract_tests {
    use super::{MemoryPermissions as P, *};
    const A: u64 = 0x10_0000;

    #[test]
    fn data_permissions_are_independent_and_failed_reads_leave_output_untouched() {
        for bits in 0..8 {
            let p = P {
                read: bits & 1 != 0,
                write: bits & 2 != 0,
                execute: bits & 4 != 0,
            };
            let mut m = GuestMemory::new();
            m.map_region_with_data(A, 4, p, &[1, 2, 3, 4]).unwrap();
            let mut out = [0xee; 2];
            let read = m.read_bytes(A + 1, &mut out);
            assert_eq!(
                read,
                if p.read {
                    Ok(())
                } else {
                    Err(MemoryError::PermissionViolation {
                        address: A + 1,
                        required: "read",
                    })
                }
            );
            assert_eq!(out, if p.read { [2, 3] } else { [0xee; 2] });
            let write = m.write_bytes(A + 1, &[0x55, 0x66]);
            assert_eq!(
                write,
                if p.write {
                    Ok(())
                } else {
                    Err(MemoryError::PermissionViolation {
                        address: A + 1,
                        required: "write",
                    })
                }
            );
            let mut stored = [0; 4];
            m.read_checked(A, &mut stored, None).unwrap();
            assert_eq!(
                stored,
                if p.write {
                    [1, 0x55, 0x66, 4]
                } else {
                    [1, 2, 3, 4]
                }
            );
        }
    }

    #[test]
    fn empty_data_spans_keep_inclusive_ends_and_ignore_permissions() {
        let mut m = GuestMemory::new();
        m.map_region(A, 0, P::NO_ACCESS).unwrap();
        m.map_region(A + 16, 3, P::NO_ACCESS).unwrap();
        m.map_region(u64::MAX, 0, P::NO_ACCESS).unwrap();
        for at in [A, A + 16, A + 17, A + 19, u64::MAX] {
            assert_eq!(m.read_bytes(at, &mut []), Ok(()));
            assert_eq!(m.write_bytes(at, &[]), Ok(()));
        }
        for at in [A - 1, A + 1, A + 15, A + 20] {
            assert_eq!(
                m.read_bytes(at, &mut []),
                Err(MemoryError::UnmappedAddress(at))
            );
            assert_eq!(
                m.write_bytes(at, &[]),
                Err(MemoryError::UnmappedAddress(at))
            );
        }
    }

    #[test]
    fn data_address_overflow_precedes_permissions_and_preserves_output() {
        let mut m = GuestMemory::new();
        m.map_region(u64::MAX - 3, 3, P::NO_ACCESS).unwrap();
        let mut out = [0xee; 2];
        assert_eq!(
            m.read_bytes(u64::MAX - 1, &mut out),
            Err(MemoryError::Overflow)
        );
        assert_eq!(out, [0xee; 2]);
        assert_eq!(
            m.write_bytes(u64::MAX - 1, &[1, 2]),
            Err(MemoryError::Overflow)
        );
        assert_eq!(
            m.read_bytes(u64::MAX, &mut out[..1]),
            Err(MemoryError::Overflow)
        );
        assert_eq!(m.write_bytes(u64::MAX, &[1]), Err(MemoryError::Overflow));
        assert_eq!(m.read_u16(u64::MAX - 1), Err(MemoryError::Overflow));
    }

    #[test]
    fn split_data_accesses_keep_exact_fallback_errors_and_atomicity() {
        for (gap, right) in [
            (0, P::READ_WRITE),
            (0, P::READ_ONLY),
            (0, P::NO_ACCESS),
            (
                0,
                P {
                    read: false,
                    write: true,
                    execute: false,
                },
            ),
            (1, P::READ_WRITE),
        ] {
            let mut m = GuestMemory::new();
            m.map_region_with_data(A, 8, P::READ_WRITE, &[0, 1, 2, 3, 4, 5, 6, 7])
                .unwrap();
            let b = A + 8 + gap;
            m.map_region_with_data(b, 8, right, &[8, 9, 10, 11, 12, 13, 14, 15])
                .unwrap();
            let mut expected = m.clone();
            let mut actual_out = [0xee; 4];
            let mut expected_out = [0xee; 4];
            assert_eq!(
                m.read_bytes(A + 6, &mut actual_out),
                expected.read_checked(A + 6, &mut expected_out, Some("read"))
            );
            assert_eq!(actual_out, expected_out);
            assert_eq!(
                actual_out,
                if gap == 0 && right.read {
                    [6, 7, 8, 9]
                } else {
                    [0xee; 4]
                }
            );
            let bytes = [0xa0, 0xa1, 0xa2, 0xa3];
            assert_eq!(
                m.write_bytes(A + 6, &bytes),
                expected.write_checked(A + 6, &bytes, Some("write"))
            );
            let written = gap == 0 && right.write;
            assert_eq!(
                m.read_u64_bypass(A).unwrap().to_le_bytes(),
                if written {
                    [0, 1, 2, 3, 4, 5, 0xa0, 0xa1]
                } else {
                    [0, 1, 2, 3, 4, 5, 6, 7]
                }
            );
            assert_eq!(
                m.read_u64_bypass(b).unwrap().to_le_bytes(),
                if written {
                    [0xa2, 0xa3, 10, 11, 12, 13, 14, 15]
                } else {
                    [8, 9, 10, 11, 12, 13, 14, 15]
                }
            );
        }
    }

    #[test]
    fn data_accesses_keep_first_mapping_priority_for_partial_overlaps() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        for first in [P::READ_WRITE, P::READ_ONLY] {
            let mut m = GuestMemory::new();
            m.map_region(0x1000, 1, P::NO_ACCESS).unwrap();
            m.map_region_with_data(BASE, 4, first, &[1, 2, 3, 4])
                .unwrap();
            let empty = m.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
            assert_eq!(empty, BASE);
            assert_eq!(
                m.resize_heap_allocation(PROCESS_HEAP, empty, 8, true),
                Ok(BASE)
            );
            let mut out = [0xee; 8];
            assert_eq!(m.read_bytes(BASE, &mut out), Ok(()));
            assert_eq!(out, [1, 2, 3, 4, 0, 0, 0, 0]);
            assert_eq!(m.read_u16(BASE), Ok(0x0201));
            let bytes = [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7];
            let mut expected = m.clone();
            assert_eq!(
                m.write_bytes(BASE, &bytes),
                expected.write_checked(BASE, &bytes, Some("write"))
            );
            m.read_bytes(BASE, &mut out).unwrap();
            assert_eq!(
                out,
                if first.write {
                    bytes
                } else {
                    [1, 2, 3, 4, 0, 0, 0, 0]
                }
            );
        }
    }

    #[test]
    fn data_accesses_observe_writes_clones_release_and_remap() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(A, 8, P::READ_WRITE, &[1; 8])
            .unwrap();
        let mut clone = m.clone();
        m.write_u64(A, 0x1122_3344_5566_7788).unwrap();
        clone.write_u32(A, 0xaabb_ccdd).unwrap();
        assert_eq!(m.read_u64(A), Ok(0x1122_3344_5566_7788));
        assert_eq!(clone.read_u64(A), Ok(0x0101_0101_aabb_ccdd));
        let b = m.map_virtual_allocation(0x4000, 2, P::READ_WRITE).unwrap();
        m.write_u16(b, 0x1234).unwrap();
        assert_eq!(m.read_u16(b), Ok(0x1234));
        assert!(m.release_virtual_allocation(b));
        assert_eq!(m.read_u16(b), Err(MemoryError::UnmappedAddress(b)));
        m.map_region_with_data(b, 2, P::READ_ONLY, &[0x56, 0x78])
            .unwrap();
        assert_eq!(m.read_u16(b), Ok(0x7856));
        assert_eq!(
            m.write_u8(b, 0),
            Err(MemoryError::PermissionViolation {
                address: b,
                required: "write"
            })
        );
        assert_eq!(clone.read_u16(b), Err(MemoryError::UnmappedAddress(b)));
    }
}

#[cfg(test)]
mod data_memory_bench {
    use super::{MemoryPermissions as P, *};
    use crate::{CpuState, DbtEngine, ExitReason, Register};
    use std::{hint::black_box, time::Instant};

    const CODE: u64 = 0x1000;
    const VALUE: u64 = 0xffff_ff00;
    #[derive(Clone, Copy)]
    enum Kind {
        Registers,
        Counter,
        Sequential,
        Split,
    }

    fn setting(name: &str, default: usize, maximum: usize) -> usize {
        let value = std::env::var(name).map_or(default, |s| s.parse().expect(name));
        assert!((1..=maximum).contains(&value), "invalid {name}");
        value
    }
    fn quantile(sorted: &[f64], fraction: f64) -> f64 {
        let rank = (sorted.len() - 1) as f64 * fraction;
        let lo = rank.floor() as usize;
        sorted[lo] + (sorted[rank.ceil() as usize] - sorted[lo]) * rank.fract()
    }
    fn guest(kind: Kind, iterations: usize, data: u64) -> (Vec<u8>, usize) {
        // MOV RCX, iterations; MOV RDX, VALUE (control) or RSI, data; XOR EAX,EAX.
        let registers = matches!(kind, Kind::Registers);
        let sequential = matches!(kind, Kind::Sequential);
        let mut code = vec![0x48, 0xb9];
        code.extend_from_slice(&(iterations as u64).to_le_bytes());
        code.extend_from_slice(&[0x48, if registers { 0xba } else { 0xbe }]);
        let target = if registers { VALUE } else { data };
        code.extend_from_slice(&target.to_le_bytes());
        code.extend_from_slice(&[0x31, 0xc0]);
        let per_iteration = if registers {
            // ADD RAX,RDX; ADD RDX,1; DEC RCX; JNZ -12.
            code.extend_from_slice(&[
                0x48, 0x01, 0xd0, 0x48, 0x83, 0xc2, 0x01, 0x48, 0xff, 0xc9, 0x75, 0xf4,
            ]);
            4
        } else {
            // MOV RDX,[RSI]; ADD RAX,RDX; ADD RDX,1; MOV [RSI],RDX.
            code.extend_from_slice(&[
                0x48, 0x8b, 0x16, 0x48, 0x01, 0xd0, 0x48, 0x83, 0xc2, 0x01, 0x48, 0x89, 0x16,
            ]);
            if sequential {
                code.extend_from_slice(&[0x48, 0x83, 0xc6, 0x08]); // ADD RSI,8.
            }
            // DEC RCX; JNZ -22 (sequential) or -18 (counter).
            let back = if sequential { 0xea } else { 0xee };
            code.extend_from_slice(&[0x48, 0xff, 0xc9, 0x75, back]);
            6 + usize::from(sequential)
        };
        code.push(0xf4); // HLT; three setup instructions and one halt.
        (code, iterations * per_iteration + 4)
    }

    // Run identical source on the baseline and candidate with the same release profile.
    // Allocation counting is deliberately separate: instrumentation distorts these timings.
    #[test]
    #[ignore = "manual, correctness-gated warm DBT data-memory timing"]
    fn warm_data_memory_benchmark() {
        let samples = setting("XENORA_DATA_BENCH_SAMPLES", 31, 1001);
        let counter = setting("XENORA_DATA_BENCH_ITERS", 32768, 65536);
        let sequential = setting("XENORA_DATA_BENCH_STREAM_ITERS", 16384, 65536);
        for (label, kind, regions, last) in [
            ("register-control", Kind::Registers, 4, false),
            ("counter-front", Kind::Counter, 4, false),
            ("counter-front-many", Kind::Counter, 64, false),
            ("counter-first", Kind::Counter, 4, false),
            ("counter-first-many", Kind::Counter, 64, false),
            ("counter-third-many", Kind::Counter, 64, false),
            ("counter-middle", Kind::Counter, 64, false),
            ("counter-last", Kind::Counter, 64, true),
            ("sequential-front", Kind::Sequential, 4, false),
            ("sequential-front-many", Kind::Sequential, 64, false),
            ("sequential-first", Kind::Sequential, 4, false),
            ("sequential-first-many", Kind::Sequential, 64, false),
            ("sequential-last", Kind::Sequential, 64, true),
            ("split-counter-control", Kind::Split, 4, false),
        ] {
            let iterations = if matches!(kind, Kind::Sequential) {
                sequential
            } else {
                counter
            };
            let code_address = if label.contains("-first") {
                0x8000_0000
            } else {
                CODE
            };
            let data = if last {
                0x4000_0000
            } else if label.contains("-third") {
                0x20_1000
            } else if label.contains("-middle") {
                0x23_f000
            } else {
                0x1_0000
            };
            let (code, expected_instructions) = guest(kind, iterations, data);
            let words = if matches!(kind, Kind::Sequential) {
                iterations
            } else {
                1
            };
            let initial: Vec<u8> = (0..words)
                .flat_map(|i| (VALUE + i as u64).to_le_bytes())
                .collect();
            let increment = match kind {
                Kind::Registers => 0,
                Kind::Sequential => 1,
                _ => iterations as u64,
            };
            let expected: Vec<u8> = (0..words)
                .flat_map(|i| (VALUE + i as u64 + increment).to_le_bytes())
                .collect();
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(code_address, 4096, P::READ_EXECUTE, &code)
                .unwrap();
            let pieces = if matches!(kind, Kind::Split) {
                memory
                    .map_region_with_data(data, 4, P::READ_WRITE, &initial[..4])
                    .unwrap();
                memory
                    .map_region_with_data(data + 4, 4, P::READ_WRITE, &initial[4..])
                    .unwrap();
                2
            } else {
                memory
                    .map_region_with_data(data, initial.len(), P::READ_WRITE, &initial)
                    .unwrap();
                1
            };
            for i in 0..regions - pieces - 1 {
                memory
                    .map_region(0x20_0000 + i as u64 * 8192, 4096, P::READ_ONLY)
                    .unwrap();
            }
            let initial_cpu = CpuState::new(code_address, 0x8000_0000); // No stack instructions.
            let mut dbt = DbtEngine::new(1024 * 1024).unwrap();
            let mut readback = vec![0; initial.len()];
            let n = iterations as u64;
            let sum = n * VALUE + n * (n - 1) / 2;
            let mut timings = Vec::with_capacity(samples);
            let warmups = 5;
            for sample in 0..samples + warmups {
                memory.write_bytes(data, &initial).unwrap();
                let mut cpu = initial_cpu.clone();
                let before = dbt.metrics;
                let started = Instant::now();
                let result = black_box(dbt.run(&mut cpu, &mut memory, expected_instructions + 16));
                let elapsed = started.elapsed();
                assert_eq!(result.exit_reason, ExitReason::Halt, "{label}");
                assert_eq!(
                    result.instructions_executed, expected_instructions,
                    "{label}"
                );
                let state = (
                    cpu.get(Register::Rax),
                    cpu.get(Register::Rdx),
                    cpu.get(Register::Rcx),
                );
                assert_eq!(state, (sum, VALUE + n, 0), "{label}");
                memory.read_bytes(data, &mut readback).unwrap();
                assert_eq!(readback, expected, "{label}");
                assert_eq!(dbt.metrics.interpreter_fallbacks, 0, "{label}");
                if sample > 0 {
                    let compiled = |m: crate::DbtMetrics| {
                        (m.blocks_compiled, m.native_bytes_emitted, m.cache_misses)
                    };
                    assert_eq!(compiled(dbt.metrics), compiled(before), "{label}");
                    if sample >= warmups {
                        timings.push(elapsed.as_nanos() as f64 / n as f64);
                    }
                } else {
                    assert!(dbt.metrics.blocks_compiled > 0, "{label}");
                }
            }
            timings.sort_by(f64::total_cmp);
            println!(
                "warm-data label={label} regions={regions} iterations={iterations} samples={samples} warmups={warmups} instructions={expected_instructions} median_ns_per_iteration={:.3} p10={:.3} p90={:.3}",
                quantile(&timings, 0.5),
                quantile(&timings, 0.1),
                quantile(&timings, 0.9)
            );
        }
    }
}

#[cfg(test)]
mod mapping_group_contract_tests {
    use super::*;

    #[test]
    fn aliases_preserve_bytes_across_resize_relocation_and_release() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE - 16, 8, MemoryPermissions::READ_ONLY)
            .unwrap();
        memory
            .map_region_with_data(BASE, 4, MemoryPermissions::READ_ONLY, &[1, 2, 3, 4])
            .unwrap();
        memory
            .map_region(BASE + 0x2000, 8, MemoryPermissions::READ_ONLY)
            .unwrap();
        let heap = memory.create_private_heap(0).unwrap();
        assert_eq!(memory.map_heap_allocation(PROCESS_HEAP, 0), Ok(BASE));
        assert_eq!(memory.map_heap_allocation(heap, 0), Ok(BASE));
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, BASE, 8, true),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(memory.resize_heap_allocation(heap, BASE, 8, true), Ok(BASE));
        memory.write_bytes(BASE + 4, &[5, 6, 7, 8]).unwrap();
        assert_eq!(memory.read_u64(BASE), Ok(0x0807_0605_0403_0201));
        // Heap commits are page granular: a growth inside the committed
        // page always stays in place, so the no-room-in-place and move cases
        // exercise with sizes that cross the page boundary.
        assert_eq!(
            memory.resize_heap_allocation(heap, BASE, 0x2001, true),
            Err(MemoryError::AllocationFailed)
        );
        let moved = memory
            .resize_heap_allocation(heap, BASE, 0x2001, false)
            .unwrap();
        assert_ne!(moved, BASE);
        let mut bytes = [0xff; 32];
        memory.read_bytes(moved, &mut bytes).unwrap();
        let mut expected = [0; 32];
        expected[4..8].copy_from_slice(&[5, 6, 7, 8]);
        assert_eq!(bytes, expected);
        let mut failed = [0xff; 8];
        assert_eq!(
            memory.read_bytes(BASE, &mut failed),
            Err(MemoryError::UnmappedAddress(BASE + 4))
        );
        assert_eq!(failed, [0xff; 8]);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, BASE, 8, true),
            Ok(BASE)
        );
        assert_eq!(memory.read_u64(BASE), Ok(0x0403_0201));
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, BASE, 2, true),
            Ok(BASE)
        );
        assert_eq!(memory.read_u16(BASE + 2), Ok(0x0403));
        assert!(memory.release_heap_allocation(PROCESS_HEAP, BASE));
        assert_eq!(memory.read_u32(BASE), Ok(0x0403_0201));
        assert_eq!(memory.read_u64(BASE - 16), Ok(0));
        assert_eq!(memory.read_u64(BASE + 0x2000), Ok(0));
    }
}

#[cfg(test)]
mod bounds_access_contract_tests {
    use super::*;

    #[test]
    fn permitted_empty_spans_and_high_addresses_keep_exact_bounds() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                u64::MAX - 8,
                8,
                MemoryPermissions::READ_WRITE,
                &[1, 2, 3, 4, 5, 6, 7, 8],
            )
            .unwrap();
        for at in [u64::MAX - 8, u64::MAX - 4, u64::MAX - 1, u64::MAX] {
            assert_eq!(memory.read_bytes(at, &mut []), Ok(()));
            assert_eq!(memory.write_bytes(at, &[]), Ok(()));
        }
        assert_eq!(memory.read_u64(u64::MAX - 8), Ok(0x0807_0605_0403_0201));
        assert_eq!(memory.read_u8(u64::MAX - 1), Ok(8));
        let mut failed = [0xee; 2];
        assert_eq!(
            memory.read_bytes(u64::MAX - 1, &mut failed),
            Err(MemoryError::Overflow)
        );
        assert_eq!(failed, [0xee; 2]);
        assert_eq!(
            memory.write_u16(u64::MAX - 1, 0xffff),
            Err(MemoryError::Overflow)
        );
        assert_eq!(memory.read_u64(u64::MAX - 7), Err(MemoryError::Overflow));
        assert_eq!(
            memory.write_u64(u64::MAX - 7, u64::MAX),
            Err(MemoryError::Overflow)
        );
        memory.write_u8(u64::MAX - 1, 0x99).unwrap();
        let mut actual = [0; 8];
        memory.read_bytes(u64::MAX - 8, &mut actual).unwrap();
        assert_eq!(actual, [1, 2, 3, 4, 5, 6, 7, 0x99]);
    }
}

#[cfg(test)]
mod mapping_search_contract_tests {
    use super::*;

    #[test]
    fn every_mapping_and_gap_keeps_its_bytes_across_table_sizes() {
        const BASE: u64 = 0x40_0000;
        for count in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33] {
            let mut memory = GuestMemory::new();
            for index in (0..count).rev() {
                memory
                    .map_region_with_data(
                        BASE + index as u64 * 0x100,
                        8,
                        MemoryPermissions::READ_WRITE,
                        &[(index + 1) as u8; 8],
                    )
                    .unwrap();
            }
            assert_eq!(
                memory.read_u8(BASE - 1),
                Err(MemoryError::UnmappedAddress(BASE - 1))
            );
            if count == 0 {
                assert_eq!(
                    memory.read_u8(BASE),
                    Err(MemoryError::UnmappedAddress(BASE))
                );
                assert_eq!(
                    memory.write_u8(BASE, 1),
                    Err(MemoryError::UnmappedAddress(BASE))
                );
                assert_eq!(
                    memory.read_bytes(BASE, &mut []),
                    Err(MemoryError::UnmappedAddress(BASE))
                );
            }
            for index in 0..count {
                let address = BASE + index as u64 * 0x100;
                let mut actual = [0; 8];
                memory.read_bytes(address, &mut actual).unwrap();
                assert_eq!(actual, [(index + 1) as u8; 8]);
                let replacement = [0x80 + index as u8; 8];
                memory.write_bytes(address, &replacement).unwrap();
                memory.read_bytes(address, &mut actual).unwrap();
                assert_eq!(actual, replacement);
                assert_eq!(memory.read_bytes(address + 8, &mut []), Ok(()));
                assert_eq!(
                    memory.read_u8(address + 8),
                    Err(MemoryError::UnmappedAddress(address + 8))
                );
                let mut failed = [0xee; 2];
                assert_eq!(
                    memory.read_bytes(address + 7, &mut failed),
                    Err(MemoryError::UnmappedAddress(address + 8))
                );
                assert_eq!(failed, [0xee; 2]);
            }
        }
    }
}

/// An opt-in timing run for region insertion and removal (#106). Run in a
/// release build on an otherwise idle host:
///
/// ```text
/// cargo test --release -p xenora-loader --lib region_maintenance_timing -- --ignored --nocapture
/// ```
///
/// The run uses the public heap mapping surface and the internal exact-base
/// release path. Every returned allocation is removed once and the empty final
/// table is checked.
#[cfg(test)]
mod region_maintenance_timing {
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "manual region maintenance timing run; release build on an otherwise idle host"]
    fn region_maintenance_timing() {
        for blocks in [1usize, 16, 256, 4096] {
            let started = Instant::now();
            let mut memory = GuestMemory::new();
            let mut bases = Vec::with_capacity(blocks);
            for _ in 0..blocks {
                bases.push(memory.map_heap_allocation(PROCESS_HEAP, 64).unwrap());
            }
            let inserted = started.elapsed();

            let started = Instant::now();
            for &base in bases.iter().rev() {
                assert!(
                    memory.release_dynamic_allocation(base, AllocationKind::Heap(PROCESS_HEAP))
                );
            }
            let removed = started.elapsed();
            assert!(memory.regions.is_empty());
            println!(
                "blocks={blocks} insert={inserted:?} remove={removed:?} insert_per_op={:.1?} remove_per_op={:.1?}",
                inserted / blocks as u32,
                removed / blocks as u32,
            );
        }
    }
}

/// An opt-in timing run for the region lookup (#102). It times data reads,
/// data writes and instruction fetches in tables of 1 to 4096 heap blocks,
/// with code mapped below and above the heap. Run the same source on the
/// baseline and the candidate, in a release build, on an otherwise idle host:
///
/// ```text
/// cargo test --release -p xenora-loader --lib region_lookup_timing -- --ignored --nocapture
/// ```
///
/// Every sample is checked: each block holds its own index, so a lookup that
/// finds the wrong block, or a fetch from the wrong code, fails the run.
#[cfg(test)]
mod region_lookup_timing {
    use super::{MemoryPermissions as P, *};
    use std::hint::black_box;
    use std::time::Instant;

    /// Below the heap, where a program's image is.
    const LOW_CODE: u64 = 0x1_4000_0000;
    /// Above every heap block: the region a front-to-back scan reaches last.
    const HIGH_CODE: u64 = 0x7000_0000_0000;

    fn setting(name: &str, default: usize, maximum: usize) -> usize {
        let value = std::env::var(name).map_or(default, |s| s.parse().expect(name));
        assert!((1..=maximum).contains(&value), "invalid {name}");
        value
    }

    fn quantile(sorted: &[f64], fraction: f64) -> f64 {
        let rank = (sorted.len() - 1) as f64 * fraction;
        let lo = rank.floor() as usize;
        sorted[lo] + (sorted[rank.ceil() as usize] - sorted[lo]) * rank.fract()
    }

    /// The order in which the blocks are visited: xorshift64 from a fixed
    /// seed, so every run and both builds visit the same blocks.
    fn order(blocks: usize, accesses: usize) -> Vec<usize> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        (0..accesses)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % blocks as u64) as usize
            })
            .collect()
    }

    #[test]
    #[ignore = "manual region lookup timing run; release build on an otherwise idle host"]
    fn region_lookup_timing() {
        let samples = setting("XENORA_LOOKUP_SAMPLES", 31, 1001);
        let accesses = setting("XENORA_LOOKUP_ACCESSES", 65_536, 1 << 22);
        let warmups = 3;
        for blocks in [1usize, 16, 256, 4096] {
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(LOW_CODE, 4096, P::READ_EXECUTE, &[0x90; 4096])
                .unwrap();
            let bases: Vec<u64> = (0..blocks)
                .map(|_| memory.map_heap_allocation(PROCESS_HEAP, 64).unwrap())
                .collect();
            assert!(bases.iter().all(|&base| base < HIGH_CODE));
            memory
                .map_region_with_data(HIGH_CODE, 4096, P::READ_EXECUTE, &[0xc3; 4096])
                .unwrap();
            for (index, &base) in bases.iter().enumerate() {
                memory.write_u32(base, index as u32).unwrap();
            }
            let order = order(blocks, accesses);
            let expected_sum: u64 = order.iter().map(|&index| index as u64).sum();
            for label in ["read", "write", "fetch-low", "fetch-high"] {
                let mut timings = Vec::with_capacity(samples);
                for sample in 0..samples + warmups {
                    let started = Instant::now();
                    let checked = match label {
                        "read" => {
                            let mut sum = 0u64;
                            for &index in &order {
                                sum += u64::from(memory.read_u32(black_box(bases[index])).unwrap());
                            }
                            sum
                        }
                        "write" => {
                            for (step, &index) in order.iter().enumerate() {
                                memory
                                    .write_u32(black_box(bases[index] + 4), step as u32)
                                    .unwrap();
                            }
                            0
                        }
                        _ => {
                            let code = if label == "fetch-low" {
                                LOW_CODE
                            } else {
                                HIGH_CODE
                            };
                            let mut sum = 0u64;
                            for step in 0..accesses as u64 {
                                let address = black_box(code + (step & 0xfff));
                                sum += u64::from(memory.fetch_instruction_byte(address).unwrap());
                            }
                            sum
                        }
                    };
                    let elapsed = started.elapsed();
                    let expected = match label {
                        "read" => expected_sum,
                        "write" => 0,
                        "fetch-low" => 0x90 * accesses as u64,
                        _ => 0xc3 * accesses as u64,
                    };
                    assert_eq!(black_box(checked), expected, "{label} blocks={blocks}");
                    if label == "write" {
                        // The last write to each block holds the step it was made at.
                        let mut last = vec![None; blocks];
                        for (step, &index) in order.iter().enumerate() {
                            last[index] = Some(step as u32);
                        }
                        for (index, step) in last.into_iter().enumerate() {
                            if let Some(step) = step {
                                assert_eq!(memory.read_u32(bases[index] + 4), Ok(step));
                            }
                        }
                    }
                    if sample >= warmups {
                        timings.push(elapsed.as_nanos() as f64 / accesses as f64);
                    }
                }
                timings.sort_by(f64::total_cmp);
                println!(
                    "region-lookup op={label} blocks={blocks} regions={} accesses={accesses} samples={samples} warmups={warmups} median_ns_per_access={:.3} p10={:.3} p90={:.3}",
                    blocks + 2,
                    quantile(&timings, 0.5),
                    quantile(&timings, 0.1),
                    quantile(&timings, 0.9)
                );
            }
        }
    }
}

/// What a lookup finds in large tables (#102). Expected values follow from
/// the layouts built here and the contract the other tests pin: the earliest
/// mapping that covers a byte supplies it, an access may continue into the
/// next mapping, and a failure reports the lowest address it may not touch.
#[cfg(test)]
mod region_lookup_contract_tests {
    use super::{MemoryPermissions as P, *};

    /// Where a zero-size dynamic allocation is placed when a mapping starts
    /// there: the first candidate base.
    const SHARED: u64 = 0x0000_0003_0000_0000;
    const LOW: u64 = 0x10_0000;
    const HIGH: u64 = 0x5_0000_0000;
    const STRIDE: u64 = 0x100;
    const SIZE: usize = 0x40;

    fn byte_of(index: usize) -> u8 {
        (index % 251) as u8 + 1
    }

    fn permissions_of(index: usize) -> P {
        if index % 3 == 2 {
            P::READ_ONLY
        } else {
            P::READ_WRITE_EXECUTE
        }
    }

    /// `count` mappings from `start`, each `SIZE` bytes of one value, with
    /// empty mappings at the base and the end of every fifth one.
    fn map_run(memory: &mut GuestMemory, start: u64, first: usize, count: usize) {
        for index in first..first + count {
            let base = start + (index - first) as u64 * STRIDE;
            if index % 5 == 0 {
                memory.map_region(base, 0, P::NO_ACCESS).unwrap();
            }
            memory
                .map_region_with_data(base, SIZE, permissions_of(index), &[byte_of(index); SIZE])
                .unwrap();
            if index % 5 == 0 {
                memory.map_region(base, 0, P::NO_ACCESS).unwrap();
                memory
                    .map_region(base + SIZE as u64, 0, P::READ_WRITE_EXECUTE)
                    .unwrap();
            }
        }
    }

    #[test]
    fn region_hint_rechecks_indices_after_a_lower_mapping_is_inserted() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, HIGH, 0, 16);
        let address = HIGH + 14 * STRIDE;
        assert_eq!(memory.read_u8(address), Ok(byte_of(14)));
        assert_eq!(memory.read_u8(address + 1), Ok(byte_of(14)));
        memory.map_region(LOW, SIZE, P::NO_ACCESS).unwrap();
        assert_eq!(memory.read_u8(address), Ok(byte_of(14)));
        assert_eq!(memory.read_u8(address - STRIDE), Ok(byte_of(13)));
        assert_eq!(
            memory.read_u8(address + SIZE as u64),
            Err(MemoryError::UnmappedAddress(address + SIZE as u64))
        );
    }

    /// Eight mappings below everything else, so the regions under test sit
    /// past the front scan and go through `search_ending_after`.
    fn pad_front(memory: &mut GuestMemory, count: usize) {
        for index in 0..count {
            memory
                .map_region_with_data(
                    0x1_0000 + index as u64 * 0x1000,
                    0x40,
                    P::READ_WRITE_EXECUTE,
                    &[0xee; 0x40],
                )
                .unwrap();
        }
    }

    fn direct_region(base: u64, data: &[u8], permissions: P) -> MappedRegion {
        MappedRegion {
            base,
            data: RegionData::Dense(DenseRegion::new(data.to_vec())),
            permissions,
            guard: false,
            allocation: AllocationKind::ImageOrStatic,
            allocation_base: base,
            allocation_protect: 0,
        }
    }

    /// Insert keeping the table sorted by base, without `insert_region`'s
    /// overlap refusal: the overlay and guard-split layouts below cannot
    /// be built through the mapping APIs.
    fn insert_direct(memory: &mut GuestMemory, region: MappedRegion) {
        let position = memory
            .regions
            .partition_point(|existing| existing.base <= region.base);
        memory.regions.insert(position, region);
    }

    #[test]
    fn dense_vector_stores_preserve_unaligned_neighbors() {
        for width in [16, 32] {
            let bytes = DenseRegion::new(vec![0xaa; width + 2]);
            let src: Vec<_> = (0..width as u8).collect();
            bytes.write(1..width + 1, &src);
            let mut dst = vec![0; width];
            bytes.read(1..width + 1, &mut dst);
            assert_eq!(dst, src);
            let guard = bytes.guard();
            assert_eq!((guard[0], guard[width + 1]), (0xaa, 0xaa));
        }
    }

    #[test]
    fn dense_unaligned_scalar_reads_observe_shared_writes_at_region_end() {
        let bytes = DenseRegion::new(vec![0; 17]);
        for width in [1, 2, 4, 8, 3, 16] {
            let start = 17 - width;
            let mut dst = [0xee; 17];
            let src = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
            bytes.write(start..17, &src[..width]);
            bytes.read(start..17, &mut dst[..width]);
            assert_eq!(dst[..width], src[..width]);
            assert_eq!(dst[width], 0xee);
        }
    }

    #[test]
    fn streaming_window_refill_rechecks_live_mapping() {
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        let base = 0x20_0000;
        memory.map_region(base, 0x20_0000, P::READ_WRITE).unwrap();
        EXACT_SEARCH_CALLS.set(0);
        for window in 0..32 {
            let address = base + window * 0x10000 + 13;
            assert_eq!(memory.refill_region_hit(address), Some(8));
            assert_eq!(memory.region_hit(address), Some(8));
        }
        assert_eq!(EXACT_SEARCH_CALLS.get(), 1);
        // Shift the cached index, then cross into a protected successor.
        memory.map_region(0x80_000, 1, P::NO_ACCESS).unwrap();
        assert_eq!(memory.refill_region_hit(base + 0x1f_0000), Some(9));
        let end = base + 0x20_0000;
        memory.map_region(end, 1, P::NO_ACCESS).unwrap();
        assert_eq!(memory.refill_region_hit(end), Some(10));
        assert_eq!(
            memory.read_u8(end),
            Err(MemoryError::PermissionViolation {
                address: end,
                required: "read",
            })
        );
    }

    #[test]
    fn window_hint_promotes_adjacent_pages_and_rechecks_overlays() {
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        let base = 0x20_0000;
        insert_direct(
            &mut memory,
            direct_region(base, &[1; 0x4000], P::READ_WRITE),
        );
        assert_eq!(memory.refill_region_hit(base), Some(8));
        assert_eq!(memory.region_hit(base + 0x1000), None);
        assert_eq!(memory.refill_region_hit(base + 0x1000), Some(8));
        assert_eq!(memory.region_hit(base + 0x1000), Some(8));
        let overlay = base + 0x2000;
        insert_direct(&mut memory, direct_region(overlay, &[2], P::READ_WRITE));
        assert_eq!(memory.refill_region_hit(overlay), Some(9));
        assert_eq!(memory.read_u8(overlay), Ok(2));
    }

    #[test]
    fn shared_page_hit_rechecks_earlier_peers_across_an_empty_mapping() {
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        insert_direct(&mut memory, direct_region(LOW, &[1; 4], P::READ_ONLY));
        insert_direct(&mut memory, direct_region(LOW, &[], P::READ_WRITE));
        insert_direct(&mut memory, direct_region(LOW, &[2; 16], P::READ_WRITE));
        let shared = SharedMemory::new(&memory);
        shared.write_bytes(LOW + 4, &[7]).unwrap();
        assert_eq!(memory.checked_region_hit(LOW + 4, 10), Some(10));
        assert_eq!(memory.checked_region_hit(LOW + 3, 10), None);
        assert_eq!(
            shared.write_bytes(LOW + 3, &[9]),
            Err(MemoryError::PermissionViolation {
                address: LOW + 3,
                required: "write",
            })
        );
        let mut byte = [0];
        shared.read_bytes(LOW + 3, &mut byte).unwrap();
        assert_eq!(byte, [1]);
        shared.read_bytes(LOW + 4, &mut byte).unwrap();
        assert_eq!(byte, [7]);
    }

    #[test]
    fn shared_page_hit_checks_for_guards_beyond_equal_base_successors() {
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        insert_direct(&mut memory, direct_region(LOW, &[1; 32], P::READ_WRITE));
        insert_direct(&mut memory, direct_region(LOW, &[2; 16], P::READ_WRITE));
        let mut guard = direct_region(LOW + 8, &[3; 4], P::READ_WRITE);
        guard.guard = true;
        insert_direct(&mut memory, guard);
        let shared = SharedMemory::new(&memory);
        shared.write_bytes(LOW + 7, &[5]).unwrap();
        assert_eq!(memory.checked_region_hit(LOW + 7, 8), Some(8));
        assert_eq!(memory.checked_region_hit(LOW + 8, 8), None);
        assert_eq!(memory.checked_region_hit(LOW + 12, 8), None);
        let fault = Err(MemoryError::PermissionViolation {
            address: LOW + 8,
            required: "guard",
        });
        let mut byte = [0xee];
        assert_eq!(shared.read_bytes(LOW + 8, &mut byte), fault);
        assert_eq!(byte, [0xee]);
        assert_eq!(shared.write_bytes(LOW + 8, &[9]), fault);
    }

    #[test]
    fn region_hint_survives_unrelated_growth_but_yields_to_new_overlay() {
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        let base = 0x20_0000;
        let address = base + 8;
        insert_direct(&mut memory, direct_region(base, &[1; 16], P::READ_WRITE));
        memory.store_region_hit(address, 8);
        insert_direct(&mut memory, direct_region(base + 32, &[2], P::READ_WRITE));
        assert_eq!(memory.region_hit(address), Some(8));
        insert_direct(&mut memory, direct_region(address, &[3], P::READ_WRITE));
        assert_eq!(memory.region_hit(address), None);
        assert_eq!(memory.read_u8(address), Ok(3));
    }

    #[test]
    fn region_hit_returns_highest_base_overlay_not_enclosing_region() {
        const ENCLOSING: u64 = 0x20_0000;
        const OVERLAY: u64 = ENCLOSING + 0x800;
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        memory
            .map_region_with_data(
                ENCLOSING,
                0x3000,
                P::READ_WRITE_EXECUTE,
                &vec![0x11; 0x3000],
            )
            .unwrap();
        memory
            .map_region_with_data(
                ENCLOSING + 0x4000,
                0x40,
                P::READ_WRITE_EXECUTE,
                &[0x33; 0x40],
            )
            .unwrap();
        insert_direct(
            &mut memory,
            direct_region(OVERLAY, &vec![0x22; 0x400], P::READ_WRITE_EXECUTE),
        );
        // Prime the slot for the enclosing region's page with the
        // enclosing resolution (below the overlay), then read it cached.
        assert_eq!(memory.read_u8(ENCLOSING + 0x100), Ok(0x11));
        assert_eq!(memory.read_u8(ENCLOSING + 0x100), Ok(0x11));
        // Inside the overlay, on the same guest page: the cached enclosing
        // region spans this address too, but the highest base at or below
        // it is the overlay's, so the overlay's bytes must come back.
        let probe = OVERLAY + 0x10;
        assert_eq!(memory.read_u8(probe), Ok(0x22));
        assert_eq!(memory.fetch_instruction_byte(probe), Ok(0x22));
        assert_eq!(memory.read_u8(probe + 1), Ok(0x22));
        assert_eq!(
            memory.first_ending_after(probe).map(|(index, _)| index),
            memory
                .regions
                .iter()
                .position(|region| region.base == OVERLAY)
        );
        // Below the overlay the enclosing bytes are still the answer.
        assert_eq!(memory.read_u8(ENCLOSING + 0x100), Ok(0x11));
    }

    #[test]
    fn region_hit_rechecks_after_a_guard_split() {
        const SPLIT: u64 = 0x30_0000;
        let mut memory = GuestMemory::new();
        pad_front(&mut memory, 8);
        let pattern: Vec<u8> = (0..0x3000usize).map(|i| (i >> 8) as u8 + 1).collect();
        memory
            .map_region_with_data(SPLIT, 0x3000, P::READ_WRITE_EXECUTE, &pattern)
            .unwrap();
        let split_index = memory
            .regions
            .iter()
            .position(|region| region.base == SPLIT)
            .unwrap();
        memory.regions[split_index].guard = true;
        // Prime the cache with the whole-region resolution, twice so the
        // second read is the cached path.
        let suffix = SPLIT + 0x2010;
        let mut byte = [0u8; 1];
        for _ in 0..2 {
            memory.read_checked(suffix, &mut byte, None).unwrap();
            assert_eq!(byte[0], pattern[0x2010]);
        }
        // Splitting replaces the one region with prefix/guard, page and
        // suffix/guard pieces: the cached index now holds the prefix
        // piece, which no longer spans the suffix.
        assert!(memory.consume_guard_page(SPLIT + 0x1010));
        let pieces: Vec<u64> = memory
            .regions
            .iter()
            .map(|region| region.base)
            .filter(|base| (SPLIT..SPLIT + 0x3000).contains(base))
            .collect();
        assert_eq!(pieces, [SPLIT, SPLIT + 0x1000, SPLIT + 0x2000]);
        // The unguarded middle page reads normally...
        assert_eq!(memory.read_u8(SPLIT + 0x1010), Ok(pattern[0x1010]));
        // ...the suffix piece resolves to its own bytes (bypassing its
        // guard) on both the re-search and the re-cached hit...
        for _ in 0..2 {
            memory.read_checked(suffix, &mut byte, None).unwrap();
            assert_eq!(byte[0], pattern[0x2010]);
        }
        // ...and both guard pieces still fault as guard violations.
        for at in [SPLIT + 0x10, suffix] {
            assert_eq!(
                memory.read_u8(at),
                Err(MemoryError::PermissionViolation {
                    address: at,
                    required: "guard",
                }),
                "{at:#x}"
            );
        }
    }

    /// Check every mapping of a run and the gaps around it.
    fn check_run(memory: &mut GuestMemory, start: u64, first: usize, count: usize) {
        for index in first..first + count {
            let base = start + (index - first) as u64 * STRIDE;
            let end = base + SIZE as u64;
            let byte = byte_of(index);
            let permissions = permissions_of(index);
            for at in [base, base + 1, end - 1] {
                assert_eq!(memory.read_u8(at), Ok(byte), "{at:#x}");
                assert_eq!(
                    memory.fetch_instruction_byte(at),
                    if permissions.execute {
                        Ok(byte)
                    } else {
                        Err(MemoryError::PermissionViolation {
                            address: at,
                            required: "execute",
                        })
                    },
                    "{at:#x}"
                );
            }
            let mut out = [0u8; SIZE];
            assert_eq!(memory.read_bytes(base, &mut out), Ok(()));
            assert_eq!(out, [byte; SIZE]);
            let written = if permissions.write {
                Ok(())
            } else {
                Err(MemoryError::PermissionViolation {
                    address: base + 2,
                    required: "write",
                })
            };
            assert_eq!(memory.write_u8(base + 2, byte), written, "{base:#x}");
            for gap in [base - 1, end] {
                assert_eq!(memory.read_u8(gap), Err(MemoryError::UnmappedAddress(gap)));
                assert_eq!(
                    memory.fetch_instruction_byte(gap),
                    Err(MemoryError::UnmappedAddress(gap))
                );
            }
            // Running off the end reports the first unmapped byte, and the
            // output is untouched.
            let mut failed = [0xee; 4];
            assert_eq!(
                memory.read_bytes(end - 2, &mut failed),
                Err(MemoryError::UnmappedAddress(end))
            );
            assert_eq!(failed, [0xee; 4]);
            assert_eq!(memory.read_bytes(end, &mut []), Ok(()), "{end:#x}");
        }
    }

    #[test]
    fn large_tables_keep_every_mapping_gap_and_permission() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, HIGH, 700, 700);
        map_run(&mut memory, LOW, 0, 700);
        check_run(&mut memory, LOW, 0, 700);
        check_run(&mut memory, HIGH, 700, 700);
        assert_eq!(memory.read_u8(0), Err(MemoryError::UnmappedAddress(0)));
        let last = HIGH + 699 * STRIDE + SIZE as u64;
        assert_eq!(
            memory.fetch_instruction_byte(u64::MAX - 1),
            Err(MemoryError::UnmappedAddress(u64::MAX - 1))
        );
        assert_eq!(
            memory.read_u8(last + 0x1000),
            Err(MemoryError::UnmappedAddress(last + 0x1000))
        );
    }

    #[test]
    fn overlapping_mappings_keep_first_mapping_priority_in_a_large_table() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, LOW, 0, 400);
        map_run(&mut memory, HIGH, 400, 400);
        // A mapping at the first candidate base, then two empty heap blocks,
        // one per heap, that land on it and grow in place over it: three
        // mappings at one base, in the order they were made.
        memory
            .map_region_with_data(SHARED, 4, P::READ_EXECUTE, &[1, 2, 3, 4])
            .unwrap();
        let first = memory.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(first, SHARED);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, first, 8, true),
            Ok(SHARED)
        );
        let heap = memory.create_private_heap(0).unwrap();
        let second = memory.map_heap_allocation(heap, 0).unwrap();
        assert_eq!(second, SHARED);
        assert_eq!(
            memory.resize_heap_allocation(heap, second, 12, true),
            Ok(SHARED)
        );
        // Bytes 0-3 come from the mapping, 4-7 from the first block and 8-11
        // from the second; both blocks start zeroed.
        let mut out = [0xee; 12];
        assert_eq!(memory.read_bytes(SHARED, &mut out), Ok(()));
        assert_eq!(out, [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0]);
        // The mapping is not writable, so a write that starts in it fails at
        // its first byte and writes nothing.
        assert_eq!(
            memory.write_u8(SHARED + 1, 9),
            Err(MemoryError::PermissionViolation {
                address: SHARED + 1,
                required: "write",
            })
        );
        // The blocks are writable and not executable.
        assert_eq!(memory.write_u8(SHARED + 5, 0x55), Ok(()));
        assert_eq!(memory.write_u8(SHARED + 9, 0x99), Ok(()));
        assert_eq!(memory.read_u8(SHARED + 5), Ok(0x55));
        assert_eq!(memory.read_u8(SHARED + 9), Ok(0x99));
        assert_eq!(memory.fetch_instruction_byte(SHARED + 3), Ok(4));
        for at in [SHARED + 4, SHARED + 11] {
            assert_eq!(
                memory.fetch_instruction_byte(at),
                Err(MemoryError::PermissionViolation {
                    address: at,
                    required: "execute",
                })
            );
        }
        // A write across the mapping into the blocks fails at the mapping;
        // one that starts in the first block runs on into the second.
        assert_eq!(
            memory.write_bytes(SHARED + 2, &[7; 4]),
            Err(MemoryError::PermissionViolation {
                address: SHARED + 2,
                required: "write",
            })
        );
        assert_eq!(memory.write_bytes(SHARED + 6, &[7; 6]), Ok(()));
        // Heap commits are page granular, so the blocks do not end at their
        // exact sizes: the slack reads back as zeroes, and memory ends at
        // the end of the shared commit page instead.
        let mut out = [0xee; 13];
        memory.read_bytes(SHARED, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 0, 0x55, 7, 7, 7, 7, 7, 7, 0]);
        let mut out = [0xee; 12];
        memory.read_bytes(SHARED, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 0, 0x55, 7, 7, 7, 7, 7, 7]);
        assert_eq!(
            memory.read_u8(SHARED + 0x1000),
            Err(MemoryError::UnmappedAddress(SHARED + 0x1000))
        );
        check_run(&mut memory, LOW, 0, 400);
        check_run(&mut memory, HIGH, 400, 400);
    }

    #[test]
    fn accesses_split_across_adjacent_mappings_in_a_large_table() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, LOW, 0, 500);
        // Three adjacent mappings in the middle of the table, the last not
        // readable.
        const SPLIT: u64 = 0x2_0000_0000;
        memory
            .map_region_with_data(SPLIT, 8, P::READ_WRITE, &[0x11; 8])
            .unwrap();
        memory
            .map_region_with_data(SPLIT + 8, 8, P::READ_EXECUTE, &[0x22; 8])
            .unwrap();
        memory
            .map_region_with_data(SPLIT + 16, 8, P::NO_ACCESS, &[0x33; 8])
            .unwrap();
        map_run(&mut memory, HIGH, 500, 500);
        // Twelve bytes from the middle of the first mapping run on through
        // the second.
        let mut out = [0u8; 12];
        assert_eq!(memory.read_bytes(SPLIT + 4, &mut out), Ok(()));
        assert_eq!(
            out,
            [
                0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22
            ]
        );
        // One byte further reaches the mapping that cannot be read.
        let mut out = [0xee; 13];
        assert_eq!(
            memory.read_bytes(SPLIT + 4, &mut out),
            Err(MemoryError::PermissionViolation {
                address: SPLIT + 16,
                required: "read",
            })
        );
        assert_eq!(out, [0xee; 13]);
        assert_eq!(
            memory.write_bytes(SPLIT + 4, &[0x44; 8]),
            Err(MemoryError::PermissionViolation {
                address: SPLIT + 8,
                required: "write",
            })
        );
        assert_eq!(memory.read_u64(SPLIT), Ok(0x1111_1111_1111_1111));
        assert_eq!(
            memory.fetch_instruction_byte(SPLIT + 7),
            Err(MemoryError::PermissionViolation {
                address: SPLIT + 7,
                required: "execute"
            })
        );
        assert_eq!(memory.fetch_instruction_byte(SPLIT + 8), Ok(0x22));
        assert_eq!(
            memory.read_u8(SPLIT + 24),
            Err(MemoryError::UnmappedAddress(SPLIT + 24))
        );
        check_run(&mut memory, LOW, 0, 500);
        check_run(&mut memory, HIGH, 500, 500);
    }
}

/// The indexed lookup against the front-to-back scan it replaced (#102),
/// after random sequences of every operation that changes the table.
#[cfg(test)]
mod region_lookup_differential_tests {
    use super::{MemoryPermissions as P, *};

    /// Where fixed mappings and dynamic allocations meet: dynamic bases
    /// start here, on 64 KiB boundaries.
    const WINDOW: u64 = 0x0000_0003_0000_0000;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len() as u64) as usize]
        }
    }

    /// The lookup before #102: the first region, from the front, that ends
    /// after `address`.
    fn scanned(memory: &GuestMemory, address: u64) -> Option<usize> {
        memory
            .regions
            .iter()
            .position(|region| region.base + region.data.len() as u64 > address)
    }

    /// The resolver before #102, unchanged: the same loop from the front of
    /// the table.
    fn resolve_scanned(
        memory: &GuestMemory,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<Vec<(usize, usize, usize)>, MemoryError> {
        let end = address
            .checked_add(len as u64)
            .ok_or(MemoryError::Overflow)?;
        if len == 0 {
            return if memory.regions.iter().any(|r| r.contains(address, 0)) {
                Ok(Vec::new())
            } else {
                Err(MemoryError::UnmappedAddress(address))
            };
        }
        let mut pieces = Vec::new();
        let mut cursor = address;
        for (index, region) in memory.regions.iter().enumerate() {
            let region_end = region.base + region.data.len() as u64;
            if region_end <= cursor {
                continue;
            }
            if region.base > cursor {
                break;
            }
            if region.guard && required.is_some() {
                return Err(MemoryError::PermissionViolation {
                    address: cursor,
                    required: "guard",
                });
            }
            // The permission kind is the last word of the required string:
            // callers pass either the bare kind or a descriptive spelling
            // like "condition write", which keeps the failure evidence
            // precise without losing the permission check itself.
            let permitted = match required {
                None => true,
                Some(text) if text.ends_with("read") => region.permissions.read,
                Some(text) if text.ends_with("write") => region.permissions.write,
                Some(_) => region.permissions.execute,
            };
            if let (false, Some(required)) = (permitted, required) {
                return Err(MemoryError::PermissionViolation {
                    address: cursor,
                    required,
                });
            }
            let take = (end.min(region_end) - cursor) as usize;
            pieces.push((index, (cursor - region.base) as usize, take));
            cursor += take as u64;
            if cursor == end {
                return Ok(pieces);
            }
        }
        Err(MemoryError::UnmappedAddress(cursor))
    }

    /// The order and the invariant `first_ending_after` relies on.
    fn check_table(memory: &GuestMemory) {
        let regions = &memory.regions;
        assert!(regions.windows(2).all(|pair| pair[0].base <= pair[1].base));
        for outer in regions {
            let outer_end = outer.base + outer.data.len() as u64;
            for inner in regions {
                assert!(
                    !(outer.base < inner.base && inner.base < outer_end),
                    "base {:#x} inside [{:#x}, {outer_end:#x})",
                    inner.base,
                    outer.base
                );
            }
        }
    }

    fn change(memory: &mut GuestMemory, rng: &mut Rng, heaps: &mut Vec<u64>) {
        let permissions = rng.pick(&[
            P::NO_ACCESS,
            P::READ_ONLY,
            P::READ_WRITE,
            P::READ_EXECUTE,
            P::READ_WRITE_EXECUTE,
        ]);
        let size = rng.pick(&[0usize, 0, 1, 8, 0x40, 0x4000, 0x1_0000, 0x1_8000]);
        let heap_blocks: Vec<(u64, u64)> = memory
            .regions
            .iter()
            .filter_map(|region| match region.allocation {
                AllocationKind::Heap(heap) => Some((heap, region.base)),
                _ => None,
            })
            .collect();
        match rng.below(10) {
            0 | 1 => {
                let base = if rng.below(16) == 0 {
                    u64::MAX - rng.below(0x100)
                } else {
                    WINDOW + rng.below(48) * 0x8000 + rng.pick(&[0, 0, 4, 0x40])
                };
                let size = size.min((u64::MAX - base) as usize);
                let _ = memory.map_region(base, size, permissions);
            }
            2 => {
                let fixed = WINDOW + rng.below(48) * 0x8000;
                let base = rng.pick(&[0, fixed]);
                let _ = memory.map_virtual_allocation(base, size, permissions);
            }
            3 | 4 => {
                let heap = rng.pick(heaps);
                let _ = memory.map_heap_allocation(heap, rng.pick(&[0, 0, 1, 8, 0x40]));
            }
            5 | 6 if !heap_blocks.is_empty() => {
                let (heap, base) = rng.pick(&heap_blocks);
                let _ = memory.resize_heap_allocation(heap, base, size, rng.below(2) == 0);
            }
            7 if !heap_blocks.is_empty() => {
                let (heap, base) = rng.pick(&heap_blocks);
                assert!(memory.release_heap_allocation(heap, base));
            }
            8 => {
                let virtual_bases: Vec<u64> = memory
                    .regions
                    .iter()
                    .filter(|region| region.allocation == AllocationKind::Virtual)
                    .map(|region| region.base)
                    .collect();
                if virtual_bases.is_empty() {
                    let _ = memory.map_thread_region(0, size, permissions);
                } else {
                    assert!(memory.release_virtual_allocation(rng.pick(&virtual_bases)));
                }
            }
            _ => {
                if heaps.len() > 1 && rng.below(3) == 0 {
                    let heap = heaps.remove(1 + rng.below(heaps.len() as u64 - 1) as usize);
                    assert!(memory.destroy_private_heap(heap));
                } else if let Some(heap) = memory.create_private_heap(0) {
                    heaps.push(heap);
                }
            }
        }
    }

    #[test]
    fn indexed_lookup_matches_a_front_to_back_scan_after_random_changes() {
        let (mut shared_bases, mut overlaps) = (0usize, 0usize);
        for seed in 1..=32u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut memory = GuestMemory::new();
            let mut heaps = vec![PROCESS_HEAP];
            for _ in 0..120 {
                change(&mut memory, &mut rng, &mut heaps);
                check_table(&memory);
                let regions = &memory.regions;
                shared_bases += regions
                    .windows(2)
                    .filter(|pair| pair[0].base == pair[1].base)
                    .count();
                overlaps += regions
                    .windows(2)
                    .filter(|pair| {
                        pair[0].base == pair[1].base
                            && !pair[0].data.is_empty()
                            && !pair[1].data.is_empty()
                    })
                    .count();
                let mut probes = vec![0, 1, WINDOW - 1, u64::MAX - 1, u64::MAX];
                for region in regions {
                    let end = region.base + region.data.len() as u64;
                    for probe in [region.base, end] {
                        probes.extend([probe.wrapping_sub(1), probe, probe.wrapping_add(1)]);
                    }
                }
                for _ in 0..16 {
                    probes.push(WINDOW + rng.below(48 * 0x8000 + 0x2_0000));
                }
                for &probe in &probes {
                    assert_eq!(
                        memory.first_ending_after(probe).map(|(index, _)| index),
                        scanned(&memory, probe),
                        "seed {seed} probe {probe:#x}"
                    );
                    for len in [0usize, 1, 2, 7, 0x41, 0x1_0001] {
                        for required in [None, Some("read"), Some("write"), Some("execute")] {
                            assert_eq!(
                                memory.resolve(probe, len, required),
                                resolve_scanned(&memory, probe, len, required),
                                "seed {seed} probe {probe:#x} len {len} {required:?}"
                            );
                        }
                    }
                }
            }
        }
        // The runs must reach the layouts the invariant is about: mappings
        // that share a base, and non-empty ones that overlap.
        eprintln!("shared bases {shared_bases}, overlaps {overlaps}");
        assert!(shared_bases > 0, "no two mappings ever shared a base");
        assert!(overlaps > 0, "no two non-empty mappings ever overlapped");
    }
}

#[cfg(test)]
mod planned_write_tests {
    use super::*;
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::{Arc, Mutex},
    };

    const W49: usize = W49_PAGE;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    /// `(page, within, take, nonzero)` chunks of `data` at `offset`,
    /// split at backing-page boundaries: the chunking the plan records.
    fn chunk_plan(offset: usize, data: &[u8]) -> Vec<(usize, usize, usize, bool)> {
        let mut chunks = Vec::new();
        let mut done = 0;
        while done < data.len() {
            let pos = offset + done;
            let within = pos % W49;
            let take = (W49 - within).min(data.len() - done);
            chunks.push((
                pos / W49,
                within,
                take,
                data[done..done + take].iter().any(|&b| b != 0),
            ));
            done += take;
        }
        chunks
    }

    fn nonzero_pages(model: &[u8]) -> BTreeSet<usize> {
        model
            .chunks(W49)
            .enumerate()
            .filter(|(_, page)| page.iter().any(|&b| b != 0))
            .map(|(index, _)| index)
            .collect()
    }

    fn random_op(rng: &mut Rng, total: usize) -> (usize, Vec<u8>) {
        let mut offset = rng.below((total - 1) as u64) as usize;
        if rng.below(3) == 0 {
            offset = offset / W49 * W49;
        }
        let max_len = (total - offset).min(2 * W49 + W49 / 3);
        let len = 1 + rng.below(max_len as u64) as usize;
        let mut data = vec![0u8; len];
        match rng.below(4) {
            0 => {}
            1 => data.iter_mut().for_each(|b| *b = (rng.next() as u8) | 1),
            2 => {
                for byte in &mut data {
                    *byte = (rng.next() >> 32) as u8;
                }
            }
            _ => {
                let at = rng.below(len as u64) as usize;
                data[at] = 0x5a;
            }
        }
        (offset, data)
    }

    fn wave49_pages(data: &RegionData) -> BTreeSet<usize> {
        match data {
            RegionData::Wave49 { pages, .. } => pages.keys().copied().collect(),
            _ => unreachable!("wave49 pages requested of other backing"),
        }
    }

    fn physical_store_pages(store: &Arc<Mutex<SparsePageStorage>>) -> BTreeSet<u64> {
        store.lock().unwrap().pages.keys().copied().collect()
    }

    /// Planned writes must land byte-for-byte and page-for-page where
    /// the old scan-then-write pair landed, including its Wave49 rule
    /// that a partial zero fill never releases a materialized page
    /// (only a full-page zero chunk does). The plan itself must not
    /// mutate bytes or presence, and its page count is re-derived here
    /// from the pre-write state, not from the plan.
    #[test]
    fn planned_wave49_write_matches_model_and_zero_release_rules() {
        let total = 3 * W49;
        let mut data = RegionData::Wave49 {
            len: total,
            pages: BTreeMap::new(),
        };
        let mut model = vec![0u8; total];
        let mut present: BTreeSet<usize> = BTreeSet::new();
        let mut rng = Rng(0x5eed_1);
        for step in 0..400 {
            let (offset, chunk) = random_op(&mut rng, total);
            let chunks = chunk_plan(offset, &chunk);
            let plan = data.plan_write(offset, &chunk);
            assert_eq!(
                wave49_pages(&data),
                present,
                "step {step} plan mutated presence"
            );
            let mut before = vec![0u8; total];
            data.read(0, &mut before);
            assert_eq!(before, model, "step {step} plan mutated bytes");
            let expected_new = chunks
                .iter()
                .filter(|&&(page, _, _, nonzero)| nonzero && !present.contains(&page))
                .count() as u64;
            assert_eq!(plan.needed_pages, expected_new, "step {step}");
            data.write_planned(offset, &chunk, &plan);
            model[offset..offset + chunk.len()].copy_from_slice(&chunk);
            for &(page, within, take, nonzero) in &chunks {
                if nonzero {
                    present.insert(page);
                } else if within == 0 && take == W49 {
                    present.remove(&page);
                }
            }
            let mut after = vec![0u8; total];
            data.read(0, &mut after);
            assert_eq!(after, model, "step {step}");
            assert_eq!(wave49_pages(&data), present, "step {step}");
        }
        let zeros = vec![0u8; total];
        let plan = data.plan_write(0, &zeros);
        assert_eq!(plan.needed_pages, 0);
        data.write_planned(0, &zeros, &plan);
        assert!(wave49_pages(&data).is_empty());
    }

    /// PhoenixPhysical keeps the stricter rule: a page is materialized
    /// exactly while it holds a nonzero byte, so partial zero fills
    /// release pages too. View offsets here keep region page numbers
    /// equal to store page numbers.
    #[test]
    fn planned_physical_write_matches_model_and_reclaims_zero_pages() {
        let total = 2 * PHOENIX_PHYSICAL_PAGE;
        let store = Arc::new(Mutex::new(SparsePageStorage {
            len: total as u64,
            pages: BTreeMap::new(),
        }));
        let mut data = RegionData::PhoenixPhysical {
            views: vec![
                PhoenixPhysicalSlice {
                    store: Arc::clone(&store),
                    offset: 0,
                },
                PhoenixPhysicalSlice {
                    store: Arc::clone(&store),
                    offset: PHOENIX_PHYSICAL_PAGE as u64,
                },
            ],
        };
        let mut model = vec![0u8; total];
        let mut rng = Rng(0x5eed_2);
        for step in 0..400 {
            let (offset, chunk) = random_op(&mut rng, total);
            let chunks = chunk_plan(offset, &chunk);
            let before_present = physical_store_pages(&store);
            let plan = data.plan_write(offset, &chunk);
            assert_eq!(
                physical_store_pages(&store),
                before_present,
                "step {step} plan mutated presence"
            );
            let expected_new = chunks
                .iter()
                .filter(|&&(page, _, _, nonzero)| {
                    nonzero && !before_present.contains(&(page as u64))
                })
                .count() as u64;
            assert_eq!(plan.needed_pages, expected_new, "step {step}");
            data.write_planned(offset, &chunk, &plan);
            model[offset..offset + chunk.len()].copy_from_slice(&chunk);
            let mut after = vec![0u8; total];
            data.read(0, &mut after);
            assert_eq!(after, model, "step {step}");
            let expected_present: BTreeSet<u64> = nonzero_pages(&model)
                .into_iter()
                .map(|p| p as u64)
                .collect();
            assert_eq!(
                physical_store_pages(&store),
                expected_present,
                "step {step}"
            );
        }
    }

    /// Two views of one store page inside a single write: the plan
    /// records the page absent at both occurrences, the first chunk
    /// materializes it, and the later full-page zero chunk through the
    /// alias view must still release it (the old write re-derived
    /// presence at write time; the planned write keeps the alias case
    /// by removing unconditionally on a full zero chunk).
    #[test]
    fn planned_physical_alias_span_releases_page_materialized_by_earlier_chunk() {
        let store = Arc::new(Mutex::new(SparsePageStorage {
            len: 2 * PHOENIX_PHYSICAL_PAGE as u64,
            pages: BTreeMap::new(),
        }));
        let mut data = RegionData::PhoenixPhysical {
            views: vec![
                PhoenixPhysicalSlice {
                    store: Arc::clone(&store),
                    offset: 0,
                },
                PhoenixPhysicalSlice {
                    store: Arc::clone(&store),
                    offset: 0,
                },
            ],
        };
        let mut span = vec![0u8; PHOENIX_PHYSICAL_PAGE + W49];
        span[..W49].fill(0xcd);
        let plan = data.plan_write(0, &span);
        assert_eq!(plan.needed_pages, 1);
        data.write_planned(0, &span, &plan);
        assert!(
            physical_store_pages(&store).is_empty(),
            "full zero alias chunk must release the earlier materialization"
        );
        let mut read = vec![0u8; W49];
        data.read(0, &mut read);
        assert!(read.iter().all(|&b| b == 0));
        data.read(PHOENIX_PHYSICAL_PAGE, &mut read);
        assert!(read.iter().all(|&b| b == 0));

        // A partial zero through the alias releases the page only once
        // its last nonzero byte is gone.
        let plan = data.plan_write(10, &[0x77]);
        assert_eq!(plan.needed_pages, 1);
        data.write_planned(10, &[0x77], &plan);
        assert_eq!(physical_store_pages(&store).len(), 1);
        let mut byte = [0u8; 1];
        data.read(PHOENIX_PHYSICAL_PAGE + 10, &mut byte);
        assert_eq!(byte, [0x77]);
        let zero = [0u8; 1];
        let plan = data.plan_write(PHOENIX_PHYSICAL_PAGE + 10, &zero);
        data.write_planned(PHOENIX_PHYSICAL_PAGE + 10, &zero, &plan);
        assert!(physical_store_pages(&store).is_empty());
    }

    /// `SparsePageStorage::write_at` reuses its materialization scan
    /// for the copy/reclaim decisions; it must still land exactly on
    /// the model, reclaim pages zeroed completely, and agree with
    /// `new_pages_for_write` (still used by host file storage).
    #[test]
    fn sparse_write_at_matches_model_and_reclaims_zero_pages() {
        let total = 3 * W49;
        let mut storage = SparsePageStorage::default();
        let mut model = vec![0u8; total];
        let mut rng = Rng(0x5eed_3);
        for step in 0..400 {
            let (offset, chunk) = random_op(&mut rng, total);
            let before: BTreeSet<u64> = storage.pages.keys().copied().collect();
            let expected_new = chunk_plan(offset, &chunk)
                .iter()
                .filter(|&&(page, _, _, nonzero)| nonzero && !before.contains(&(page as u64)))
                .count();
            assert_eq!(
                storage.new_pages_for_write(offset as u64, &chunk),
                expected_new,
                "step {step}"
            );
            storage.write_at(offset as u64, &chunk).unwrap();
            model[offset..offset + chunk.len()].copy_from_slice(&chunk);
            let len = storage.len() as usize;
            let mut after = vec![0xeeu8; total];
            assert_eq!(storage.read_at(0, &mut after), len, "step {step}");
            assert_eq!(&after[..len], &model[..len], "step {step}");
            let expected_present: BTreeSet<u64> = nonzero_pages(&model[..len])
                .into_iter()
                .map(|p| p as u64)
                .collect();
            let actual: BTreeSet<u64> = storage.pages.keys().copied().collect();
            assert_eq!(actual, expected_present, "step {step}");
        }
    }

    /// Budget refusal is charged from the plan before any byte moves:
    /// on the contiguous fast path, on the checked bypass path, and on
    /// a span crossing from a sparse region into a dense neighbour,
    /// every byte and the resident usage stay as they were. Writes to
    /// already-materialized pages need no new page and still succeed
    /// at the cap, and a full zero page releases its charge.
    #[test]
    fn planned_write_refusal_leaves_every_byte_unchanged() {
        fn snapshot(memory: &GuestMemory, base: u64) -> Vec<u8> {
            let mut bytes = vec![0u8; 2 * W49];
            memory.read_bytes(base, &mut bytes).unwrap();
            bytes
        }

        let mut memory = GuestMemory::new();
        memory.wave50_limits = Some(Wave50Budget {
            logical: W49_MAX_COMMITTED,
            resident: W49_PAGE as u64,
        });
        memory.wave48_configure_gpu_va(4).unwrap();
        let committed = memory.wave49_commit_gpu_va(65_536).unwrap();

        memory.write_bytes(committed, &[0x11; 16]).unwrap();
        // Already-materialized page: no new page, succeeds at the cap.
        memory.write_bytes(committed + 8, &[0x22; 8]).unwrap();
        let before = snapshot(&memory, committed);
        let usage_before = memory.wave50_xmem_usage();

        // Contiguous fast path: the tail of the materialized page plus
        // a new page must fail whole, prefix included.
        assert_eq!(
            memory.write_bytes(committed + W49 as u64 - 4, &[0xff; 8]),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(snapshot(&memory, committed), before);
        assert_eq!(memory.wave50_xmem_usage(), usage_before);

        // Checked (bypass) path reaching the same boundary.
        assert_eq!(
            memory.write_u64_bypass(committed + W49 as u64 - 4, u64::MAX),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(snapshot(&memory, committed), before);
        assert_eq!(memory.wave50_xmem_usage(), usage_before);

        // Cross-region span: sparse tail needing a new page, then a
        // dense neighbour. The dense bytes must not be reached.
        memory
            .map_region(committed + 65_536, 16, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u8(committed + 65_536, 0xee).unwrap();
        assert_eq!(
            memory.write_bytes(committed + 65_536 - 16, &[0xaa; 32]),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(snapshot(&memory, committed), before);
        assert_eq!(memory.read_u8(committed + 65_536), Ok(0xee));
        assert_eq!(memory.wave50_xmem_usage(), usage_before);

        // A full zero page releases its resident charge, and the
        // freed page admits the next materialization.
        memory.write_bytes(committed, &[0u8; W49]).unwrap();
        assert_eq!(memory.wave50_xmem_usage().1, 0);
        memory
            .write_bytes(committed + W49 as u64, &[0x33; 8])
            .unwrap();
        assert_eq!(memory.read_u8(committed + W49 as u64), Ok(0x33));
    }

    #[test]
    fn access_probes_resolve_once_and_keep_the_same_permission_answers() {
        use crate::memory::{FIRST_ENDING_AFTER_CALLS, GuestMemory, MemoryPermissions};
        let mut memory = GuestMemory::new();
        // Adjacent read-write regions, and a read-only one further up.
        memory
            .map_region(0x10_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10_1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x20_0000, 0x1000, MemoryPermissions::READ_ONLY)
            .unwrap();
        let reset = || FIRST_ENDING_AFTER_CALLS.with(|calls| calls.set(0));
        let resolves = || FIRST_ENDING_AFTER_CALLS.with(std::cell::Cell::get);

        // Single-region hit: one resolve, accepted.
        reset();
        assert!(memory.can_read(0x10_0000, 8));
        assert_eq!(resolves(), 1);
        // Cross-region span: the first region is resolved once and the walk
        // continues from it - a second full resolve would count two.
        reset();
        assert!(memory.can_read(0x10_0ffc, 8));
        assert_eq!(resolves(), 1);
        reset();
        assert!(memory.can_write(0x10_0ffc, 8));
        assert_eq!(resolves(), 1);
        // Permission refusal stays a refusal, still one resolve.
        reset();
        assert!(!memory.can_write(0x20_0000, 8));
        assert_eq!(resolves(), 1);
        assert!(memory.can_read(0x20_0000, 8));
        // Unmapped refusal.
        reset();
        assert!(!memory.can_read(0x30_0000, 8));
        assert_eq!(resolves(), 1);
        // Zero-length keeps the resolver's inclusive-end rule.
        assert!(memory.can_read(0x10_1000, 0));
        // Dense span with permission: one resolve, and the write answer
        // matches the read span + can_write pair it replaced.
        reset();
        assert!(memory.dense_write_span(0x10_0000, 8).is_some());
        assert_eq!(resolves(), 1);
        reset();
        assert!(memory.dense_write_span(0x20_0000, 8).is_none());
        assert_eq!(resolves(), 1);
        assert!(memory.dense_read_span(0x20_0000, 8).is_some());
        assert!(!memory.can_write(0x20_0000, 8));
    }

    #[test]
    fn shared_fill_handles_dense_sparse_zero_and_alloc_boundaries() {
        use crate::memory::{MemoryError, SharedMemory};
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x8000, 32, MemoryPermissions::READ_WRITE, &[7; 32])
            .unwrap();
        {
            let shared = SharedMemory::new(&memory);
            shared.fill_bytes(0x8004, 0, 16).unwrap();
            shared.fill_bytes(0x8000, 3, 4).unwrap();
            assert!(matches!(
                shared.fill_bytes(0x8000, 3, 33),
                Err(MemoryError::UnmappedAddress(_))
            ));
        }
        let mut dense = [0; 32];
        memory.read_bytes(0x8000, &mut dense).unwrap();
        assert_eq!(&dense[..4], &[3; 4]);
        assert_eq!(&dense[4..20], &[0; 16]);
        assert_eq!(&dense[20..], &[7; 12]);

        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        memory.write_u64(base, u64::MAX).unwrap();
        let snapshot = memory.clone();
        let before = memory.wave50_xmem_usage();
        let shared = SharedMemory::new(&memory);
        shared.fill_bytes(base + 8, 0, 8).unwrap();
        assert_eq!(memory.read_u64(base), Ok(u64::MAX));
        assert_eq!(memory.read_u64(base + 8), Ok(0));
        assert!(matches!(
            shared.fill_bytes(base, 0, W49_PAGE),
            Err(MemoryError::PermissionViolation {
                required: "dense-shared",
                ..
            })
        ));
        assert_eq!(memory.read_u64(base), Ok(u64::MAX));
        assert!(matches!(
            shared.fill_bytes(base + W49_PAGE as u64, 1, W49_PAGE),
            Err(MemoryError::PermissionViolation { .. })
        ));
        shared.fill_bytes(base + 8, 9, 8).unwrap();
        assert_eq!(memory.read_u64(base), Ok(u64::MAX));
        assert_eq!(memory.read_u64(base + 8), Ok(0x0909_0909_0909_0909));
        assert_eq!(snapshot.read_u64(base), Ok(u64::MAX));
        assert_eq!(snapshot.read_u64(base + 8), Ok(0));
        assert_eq!(memory.wave50_xmem_usage(), before);
    }
}
