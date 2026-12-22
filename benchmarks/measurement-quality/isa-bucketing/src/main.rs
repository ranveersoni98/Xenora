// SPDX-License-Identifier: GPL-3.0-or-later
//
// Independent A/B check of the bits-31:26 form bucketing reported in
// CHANGELOG.md ("lookup 1,034 -> 99 ns/call (~10.5x) and identify
// 1,573 -> 141 ns/call (~11.2x)").
//
// It does not touch the crate: the bucketed path is the public
// `xenora_isa::meta::lookup`, and the pre-change path is reconstructed here as
// the linear first-match scan over the public `FORMS` table. Both see the same
// inputs in the same process, so the ratio is a paired measurement and the
// correctness check compares the two results for every input.

use std::hint::black_box;
use std::time::Instant;

use xenora_isa::meta::{FORMS, Form, lookup};

/// Deterministic xorshift64 so the corpus is reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn linear(raw: u64) -> Option<&'static Form> {
    FORMS.iter().find(|form| raw & form.mask == form.bits)
}

fn corpus() -> Vec<u64> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut words = Vec::new();
    for form in FORMS {
        // The exact identifying bits, plus random non-identifying bits.
        words.push(form.bits);
        words.push(form.bits | (rng.next() & !form.mask));
    }
    for _ in 0..4096 {
        words.push(rng.next());
    }
    words
}

fn main() {
    let words = corpus();

    // Correctness first: the bucketed lookup must return exactly the form the
    // full linear scan returns, for every input.
    let mut mismatches = 0usize;
    for &raw in &words {
        let fast = lookup(raw).map(|f| f.name);
        let slow = linear(raw).map(|f| f.name);
        if fast != slow {
            mismatches += 1;
        }
    }
    assert_eq!(mismatches, 0, "bucketed lookup disagreed with linear scan");

    // Warm both paths.
    let mut sink = 0usize;
    for _ in 0..8 {
        for &raw in &words {
            sink = sink.wrapping_add(lookup(black_box(raw)).map_or(0, |f| f.name.len()));
            sink = sink.wrapping_add(linear(black_box(raw)).map_or(0, |f| f.name.len()));
        }
    }

    let rounds = 200u64;
    let calls = rounds * words.len() as u64;

    let start = Instant::now();
    for _ in 0..rounds {
        for &raw in &words {
            sink = sink.wrapping_add(lookup(black_box(raw)).map_or(0, |f| f.name.len()));
        }
    }
    let bucketed = start.elapsed();

    let start = Instant::now();
    for _ in 0..rounds {
        for &raw in &words {
            sink = sink.wrapping_add(linear(black_box(raw)).map_or(0, |f| f.name.len()));
        }
    }
    let scanned = start.elapsed();

    let ns = |d: std::time::Duration| d.as_nanos() as f64 / calls as f64;
    println!("forms={} corpus={} calls={rounds}", FORMS.len(), words.len(), rounds = rounds);
    println!("bucketed lookup: {:.2} ns/call", ns(bucketed));
    println!("linear scan:     {:.2} ns/call", ns(scanned));
    println!("ratio:           {:.2}x  (sink {sink})", ns(scanned) / ns(bucketed));
    println!("correctness:     {mismatches} mismatches");
}
