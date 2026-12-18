use super::*;
use xenora_loader::MemoryError;

// Reconstruct from loader bytes only. Never seed expected data from the model.
fn rebuild(old: &GuestMemory, layout: &[Mapping], changed: u64, old_size: usize) -> GuestMemory {
    let mut next = GuestMemory::new();
    for m in layout {
        let n = if m.base == changed {
            m.size.min(old_size)
        } else {
            m.size
        };
        let mut data = vec![0; n];
        for (i, chunk) in data.chunks_exact_mut(8).enumerate() {
            chunk.copy_from_slice(
                &old.read_u64_bypass(m.base + 8 * i as u64)
                    .unwrap()
                    .to_le_bytes(),
            );
        }
        next.map_region_with_data(m.base, m.size, m.permissions, &data)
            .unwrap();
    }
    next
}

pub fn run() {
    let mut seed = 0x724ada155u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut loader = GuestMemory::new();
    let mut model = Model::new();
    let mut counts = [0; 4];
    for round in 0..512 {
        let b = 0x100000 + (next() % 16) * PAGE_SIZE * 2;
        let index = model.cache.regions().0.binary_search_by_key(&b, |m| m.base);
        if let Ok(i) = index {
            let previous = model.cache.regions().0[i].size;
            let op = 1 + (next() % 3) as usize;
            counts[op] += 1;
            let map = &mut model.cache.edit().0;
            match op {
                1 => {
                    map.remove(i);
                    model.bytes.remove(i);
                }
                2 => {
                    map[i].permissions = if map[i].permissions.write {
                        Perm::READ_ONLY
                    } else {
                        Perm::READ_WRITE
                    }
                }
                _ => {
                    map[i].size = if previous == 8192 { 4088 } else { 8192 };
                    model.bytes[i].resize(map[i].size, 0);
                }
            }
            loader = rebuild(&loader, map, b, previous);
        } else {
            counts[0] += 1;
            let m = Mapping {
                base: b,
                size: 8192,
                permissions: Perm::READ_WRITE,
            };
            let bytes = vec![round as u8; m.size];
            loader
                .map_region_with_data(b, m.size, m.permissions, &bytes)
                .unwrap();
            model.insert(m, bytes);
            assert!(matches!(
                loader.map_region(b, 8, Perm::READ_WRITE),
                Err(MemoryError::OverlappingRegion { .. })
            ));
        }
        for a in [
            b,
            b + 4084,
            b + 4096,
            b + 8188,
            b - 4,
            0x100000 + next() % (32 * PAGE_SIZE),
            u64::MAX - 2,
        ] {
            assert_eq!(model.read(a), loader.read_u64(a), "before {round} {a:#x}");
            let value = next();
            assert_eq!(
                model.write(a, value),
                loader.write_u64(a, value),
                "write {round} {a:#x}"
            );
            assert_eq!(model.read(a), loader.read_u64(a), "after {round} {a:#x}");
        }
        // Include inaccessible bytes so partial writes cannot hide behind faults.
        for (m, bytes) in model.cache.regions().0.iter().zip(&model.bytes) {
            for (i, chunk) in bytes.chunks_exact(8).enumerate() {
                let a = m.base + 8 * i as u64;
                assert_eq!(
                    loader.read_u64_bypass(a).unwrap().to_le_bytes(),
                    chunk,
                    "{round} {a:#x}"
                );
            }
        }
    }
    assert!(counts.iter().all(|&n| n > 0));
    println!("Verified 512 mutations [map, remove, protect, resize] {counts:?}");
}

#[test]
fn loader_matches_fastmem_model() {
    run();
}
