use std::{hint::black_box, time::Instant};
use xenora_fastmem::{FastMem, PAGE_SIZE, Regions, Translation};

struct Table(Vec<u64>);
impl Regions for Table {
    fn exact(&self, a: u64) -> Option<Translation> {
        let index = self.0.partition_point(|&base| base <= a).checked_sub(1)?;
        let offset = a - self.0[index];
        (offset < PAGE_SIZE).then_some(Translation { index, offset })
    }
    fn base(&self, i: usize) -> u64 {
        self.0[i]
    }
    fn covers_page(&self, i: usize, p: u64) -> bool {
        self.0[i] == p
    }
}
fn measure(trace: &[u64], lookup: impl Fn(u64) -> Option<Translation>) -> f64 {
    let start = Instant::now();
    for _ in 0..64 {
        for &a in trace {
            black_box(lookup(black_box(a)));
        }
    }
    start.elapsed().as_secs_f64() * 1e9 / (64 * trace.len()) as f64
}
fn main() {
    for count in [64, 4096, 16384] {
        let cache = FastMem::new(Table((0..count).map(|i| i * PAGE_SIZE).collect()));
        let trace: Vec<_> = (0..16384u64)
            .map(|i| (i.wrapping_mul(0x9e3779b97f4a7c15) >> 32) % (count * PAGE_SIZE))
            .collect();
        for &a in &trace {
            assert_eq!(cache.resolve(a), cache.regions().exact(a));
        }
        let window = cache.window(0).unwrap();
        for &a in &trace {
            assert_eq!(window.resolve(a), cache.regions().exact(a));
        }
        let mut samples = [vec![], vec![], vec![]];
        for round in 0..11 {
            for j in 0..3 {
                let k = (j + round) % 3;
                samples[k].push(if k == 0 {
                    measure(&trace, |a| cache.regions().exact(a))
                } else if k == 1 {
                    measure(&trace, |a| cache.resolve(a))
                } else {
                    measure(&trace, |a| window.resolve(a))
                });
            }
        }
        for (name, mut times) in ["exact", "cached", "window"].into_iter().zip(samples) {
            times.sort_by(f64::total_cmp);
            let mean = times.iter().sum::<f64>() / 11.;
            let variance = times.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / 10.;
            println!(
                "{count} {name} median {:.3} ns, variance {variance:.4} ns²",
                times[5]
            );
        }
    }
}
