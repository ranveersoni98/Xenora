#[derive(Default)]
struct ClxxxviPagePools {
    next_handle: u64,
    pools: BTreeMap<u64, (u64, u64)>,
}

impl ClxxxviPagePools {
    fn clxxxvi_register_page_pool(
        &mut self,
        memory: &mut GuestMemory,
        base: u64,
        pages: u32,
        out: u64,
    ) -> Result<u64, u64> {
        const PAGE: u64 = 65536;
        const MAX_POOLS: usize = 128;

        if base == 0 || base % PAGE != 0 || pages == 0 || pages > 262144 || out == 0 || out % 8 != 0
        {
            return Err(INVALID);
        }

        let size = u64::from(pages).checked_mul(PAGE).ok_or(INVALID)?;

        let end = base.checked_add(size).ok_or(INVALID)?;

        let out_end = out.checked_add(8).ok_or(INVALID)?;

        // Never overwrite pool backing with its output handle.
        if out < end && base < out_end {
            return Err(INVALID);
        }

        // Require actual mapped physical backing.
        // Ordinary heap allocations are insufficient.
        if !memory.cxxviii_is_physical_span(base, size) {
            return Err(INVALID);
        }

        if memory.check_write(out, 8).is_err() {
            return Err(INVALID);
        }

        // Duplicate and overlapping pool registration
        // semantics remain unsupported.
        if self.pools.values().any(|&(lo, hi)| base < hi && lo < end) {
            return Err(INVALID);
        }

        if self.pools.len() >= MAX_POOLS {
            return Err(OUT_OF_MEMORY);
        }

        let handle = self.next_handle.checked_add(1).ok_or(OUT_OF_MEMORY)?;

        // Publish only after all validation succeeds.
        memory.write_u64(out, handle).map_err(|_| INVALID)?;

        self.pools.insert(handle, (base, end));
        self.next_handle = handle;

        Ok(handle)
    }
}

#[cfg(test)]
mod phoenix_clxxxvi_tests {
    use super::*;

    fn setup() -> (GuestMemory, u64) {
        let mut m = GuestMemory::new();

        m.wave48_configure_gpu_va(4).unwrap();

        m.map_region(0x100000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();

        m.write_u64(0x100000, 2).unwrap();

        assert_eq!(m.cxiv_allocate_pages(0x280, 0x100000, 0x100008,), Ok(2));

        let base = m.cxxvi_reserve_placeholder(131072).unwrap();

        m.cxxvi_replace_placeholder(base, 131072, 0x2004).unwrap();

        m.cxxvii_map_physical_pages(base, 2, 0x100008).unwrap();

        (m, base)
    }

    #[test]
    fn phoenix_clxxxvi_register() {
        let (mut m, base) = setup();
        let mut pools = ClxxxviPagePools::default();

        let handle = pools
            .clxxxvi_register_page_pool(&mut m, base, 2, 0x100100)
            .unwrap();

        assert_ne!(handle, 0);

        assert_eq!(m.read_u64(0x100100), Ok(handle));

        assert_eq!(pools.pools.get(&handle), Some(&(base, base + 131072)));
    }

    #[test]
    fn phoenix_clxxxvi_invalid_requests() {
        let (mut m, base) = setup();
        let mut pools = ClxxxviPagePools::default();

        m.write_u64(0x100100, 0xfeedface).unwrap();

        for (address, pages, out) in [
            (0, 2, 0x100100),
            (base + 1, 2, 0x100100),
            (base, 0, 0x100100),
            (base, 3, 0x100100),
            (base, 2, 0),
            (base, 2, 0x100101),
            (base, 2, base),
            (0x100000, 1, 0x100100),
        ] {
            assert!(
                pools
                    .clxxxvi_register_page_pool(&mut m, address, pages, out,)
                    .is_err()
            );
        }

        assert!(pools.pools.is_empty());
        assert_eq!(pools.next_handle, 0);

        assert_eq!(m.read_u64(0x100100), Ok(0xfeedface));
    }

    #[test]
    fn phoenix_clxxxvi_unique_handles() {
        let (mut m, base) = setup();
        let mut pools = ClxxxviPagePools::default();

        let first = pools
            .clxxxvi_register_page_pool(&mut m, base, 1, 0x100100)
            .unwrap();

        let second = pools
            .clxxxvi_register_page_pool(&mut m, base + 65536, 1, 0x100108)
            .unwrap();

        assert_ne!(first, second);

        assert!(
            pools
                .clxxxvi_register_page_pool(&mut m, base, 2, 0x100110,)
                .is_err()
        );

        assert_eq!(pools.pools.len(), 2);
    }
}

