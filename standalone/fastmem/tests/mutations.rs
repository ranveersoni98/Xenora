use xenora_fastmem::{FastMem, PAGE_SIZE as P, Regions, Translation};

struct Map(Vec<(u64, u64, bool)>);
impl Regions for Map {
    fn exact(&self, a: u64) -> Option<Translation> {
        let index = self.0.partition_point(|r| r.0 <= a).checked_sub(1)?;
        let (base, len, allowed) = self.0[index];
        let offset = a - base;
        (allowed && offset < len).then_some(Translation { index, offset })
    }
    fn base(&self, i: usize) -> u64 {
        self.0[i].0
    }
    fn covers_page(&self, i: usize, p: u64) -> bool {
        let (base, len, allowed) = self.0[i];
        allowed && p >= base && p + P <= base + len
    }
}

fn check(cache: &FastMem<Map>, a: u64) {
    let expected = cache
        .regions()
        .0
        .iter()
        .enumerate()
        .find_map(|(index, &(b, n, ok))| {
            (ok && (b..b + n).contains(&a)).then(|| Translation {
                index,
                offset: a - b,
            })
        });
    assert_eq!(cache.resolve(a), expected);
    assert_eq!(cache.resolve(a), expected);
}

#[test]
fn mutations() {
    let mut cache = FastMem::new(Map(vec![]));
    let mut seed = 123456789u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..10000 {
        let b = (next() % 128) * 4 * P;
        let table = &mut cache.edit().0;
        match table.binary_search_by_key(&b, |r| r.0) {
            Ok(i) => match next() % 3 {
                0 => {
                    table.remove(i);
                }
                1 => table[i].2 = !table[i].2,
                _ => {
                    table.splice(i..=i, [(b, 1 + next() % (4 * P), true)]);
                }
            },
            Err(i) => table.insert(i, (b, 3 * P, true)),
        }
        for a in [b, b + P - 1, b + P, b + 3 * P, next() % (512 * P)] {
            check(&cache, a);
        }
    }
}

#[test]
fn rollover_and_fallbacks() {
    let mut cache = FastMem::new(Map(vec![(7, 32 * 1024 * 1024, true), (1 << 40, P, true)]));
    for a in [0, 7, P, P + 123, 5 * P, 31 * 1024 * 1024, 1 << 40, u64::MAX] {
        check(&cache, a);
    }
    for _ in 0..u16::MAX {
        cache.edit().0[0].2 = false;
    }
    check(&cache, P);
}

#[test]
fn parallel_readers() {
    let cache = FastMem::new(Map(vec![(0, 4096 * P, true)]));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for i in 0..4096 {
                    check(&cache, i * P + 3);
                }
            });
        }
    });
}

#[test]
fn window_handles_cold_slots_edits_and_other_directories() {
    let boundary = 1 << 24;
    let mut cache = FastMem::new(Map(vec![
        (0, P, true),
        (boundary - P, P, true),
        (boundary, P, true),
        (1 << 40, P, true),
    ]));
    assert!(cache.window(0).is_none());
    cache.resolve(0);
    let window = cache.window(0).unwrap();
    for _ in 0..2 {
        assert_eq!(
            window.resolve(boundary - 1),
            Some(Translation {
                index: 1,
                offset: P - 1
            })
        );
        assert_eq!(window.resolve(P), None);
        assert_eq!(
            window.resolve(boundary),
            Some(Translation {
                index: 2,
                offset: 0
            })
        );
        assert_eq!(
            window.resolve(1 << 40),
            Some(Translation {
                index: 3,
                offset: 0
            })
        );
    }
    cache.edit().0.remove(0);
    let window = cache.window(0).unwrap();
    assert_eq!(window.resolve(0), None);
    assert_eq!(
        window.resolve(boundary - 1),
        Some(Translation {
            index: 0,
            offset: P - 1
        })
    );
}
