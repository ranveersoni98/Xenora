#![forbid(unsafe_code)]
mod model;
mod verify;
use model::{Mapping, Model};
use std::{hint::black_box, time::Instant};
use xenora_fastmem::PAGE_SIZE;
use xenora_loader::{GuestMemory, MemoryPermissions as Perm};

fn main() {
    let loader_only = std::env::args().any(|a| a == "--loader-only");
    println!("XENORA_FASTMEM={:?}", std::env::var_os("XENORA_FASTMEM"));
    verify::run();
    for count in [64u64, 4096] {
        let mut loader = GuestMemory::new();
        let mut model = Model::new();
        for i in 0..count {
            let base = 0x100000 + i * PAGE_SIZE;
            let m = Mapping {
                base,
                size: PAGE_SIZE as usize,
                permissions: Perm::READ_WRITE,
            };
            loader.map_region(base, m.size, m.permissions).unwrap();
            model.insert(m, vec![0; m.size]);
        }
        let trace: Vec<_> = (0..262144u64)
            .map(|i| {
                0x100000 + ((i.wrapping_mul(0x9e3779b97f4a7c15) >> 32) % count) * PAGE_SIZE + 128
            })
            .collect();
        for &a in &trace {
            assert_eq!(loader.read_u64(a), model.read(a));
        }
        for write in [false, true] {
            let mut times = [vec![], vec![]];
            for round in 0..12 {
                for j in 0..2 {
                    let k = (j + round) % 2;
                    if loader_only && k == 1 {
                        continue;
                    }
                    let start = Instant::now();
                    match (write, k) {
                        (false, 0) => {
                            for &a in &trace {
                                black_box(loader.read_u64(a).unwrap());
                            }
                        }
                        (false, _) => {
                            for &a in &trace {
                                black_box(model.cache.resolve(a).unwrap());
                                black_box(loader.read_u64(a).unwrap());
                            }
                        }
                        (true, 0) => {
                            for &a in &trace {
                                loader.write_u64(a, black_box(a)).unwrap();
                            }
                        }
                        (true, _) => {
                            for &a in &trace {
                                black_box(model.cache.resolve(a).unwrap());
                                loader.write_u64(a, black_box(a)).unwrap();
                            }
                        }
                    }
                    let ns = start.elapsed().as_secs_f64() * 1e9 / trace.len() as f64;
                    if round > 0 {
                        times[k].push(ns);
                    }
                }
            }
            for (name, mut samples) in ["loader", "loader+probe"].into_iter().zip(times) {
                if samples.is_empty() {
                    continue;
                }
                samples.sort_by(f64::total_cmp);
                let mean = samples.iter().sum::<f64>() / 11.;
                let variance = samples.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / 10.;
                println!(
                    "{count} {} {name} median {:.2} ns variance {variance:.2} ns²",
                    if write { "write" } else { "read" },
                    samples[5]
                );
            }
        }
        for &a in &trace {
            assert_eq!(loader.read_u64(a), Ok(a));
        }
    }
}
