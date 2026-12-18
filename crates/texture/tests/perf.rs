// SPDX-License-Identifier: GPL-3.0-or-later
//! Release-mode microbenchmarks for the CPU decode and tiling paths.
//!
//! These are ignored by default because timing assertions are not tests. Run
//! them on an idle machine with:
//!
//! ```text
//! cargo test -p xenora-texture --release --test perf -- --ignored --nocapture
//! ```
//!
//! Each case prints nanoseconds per unit and MiB/s of output. Blocks come from
//! a deterministic xorshift stream, so repeated runs decode identical input.

use std::hint::black_box;
use std::time::Instant;

use xenora_texture::{
    ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout, decode_bc1, decode_bc2,
    decode_bc3, decode_bc4_unorm, decode_bc5_unorm, decode_bc7, decode_bc7_rgba8, detile_to_linear,
    tile_from_linear,
};

/// Deterministic xorshift64 stream for reproducible inputs.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        for chunk in out.chunks_mut(8) {
            let word = self.next().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
        out
    }

    fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            let word = self.next().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

/// Runs `f` until at least `MIN_RUN` has elapsed in one round, keeps the best
/// of `ROUNDS` rounds, and returns the best nanoseconds per call.
fn best_ns(mut f: impl FnMut()) -> f64 {
    const ROUNDS: usize = 7;
    const MIN_RUN: f64 = 0.1;
    // Warm up caches and branch predictors.
    for _ in 0..3 {
        f();
    }
    let mut best = f64::INFINITY;
    for _ in 0..ROUNDS {
        let mut calls = 0u64;
        let start = Instant::now();
        loop {
            f();
            calls += 1;
            let elapsed = start.elapsed().as_secs_f64();
            if elapsed >= MIN_RUN {
                best = best.min(elapsed / calls as f64);
                break;
            }
        }
    }
    best * 1e9
}

fn report(label: &str, ns_per_call: f64, calls: usize, units_per_call: usize, out_bytes: usize) {
    let ns_per_unit = ns_per_call / units_per_call as f64;
    let mib_s = (calls as f64 * out_bytes as f64) / (ns_per_call * 1e-9) / (1024.0 * 1024.0);
    println!("{label:38} {ns_per_call:10.2} ns/call {ns_per_unit:8.3} ns/unit {mib_s:9.1} MiB/s");
}

const BLOCKS: usize = 4096;

#[test]
#[ignore = "microbenchmark; run with --release --ignored --nocapture"]
fn bc_block_decoders() {
    let mut rng = XorShift(0x1234_5678_9abc_def0);
    let bc7: Vec<[u8; 16]> = (0..BLOCKS).map(|_| rng.bytes()).collect();
    let bc3: Vec<[u8; 16]> = (0..BLOCKS).map(|_| rng.bytes()).collect();
    let bc2: Vec<[u8; 16]> = (0..BLOCKS).map(|_| rng.bytes()).collect();
    let bc1: Vec<[u8; 8]> = (0..BLOCKS).map(|_| rng.bytes()).collect();
    let bc4: Vec<[u8; 8]> = (0..BLOCKS).map(|_| rng.bytes()).collect();
    let bc5: Vec<[u8; 16]> = (0..BLOCKS).map(|_| rng.bytes()).collect();

    let ns = best_ns(|| {
        for block in &bc7 {
            black_box(decode_bc7(black_box(*block)));
        }
    });
    report("BC7 block -> RGBA8", ns / BLOCKS as f64, 1, 16, 64);

    let ns = best_ns(|| {
        for block in &bc3 {
            black_box(decode_bc3(black_box(*block)));
        }
    });
    report("BC3 block -> RGBA8", ns / BLOCKS as f64, 1, 16, 64);

    let ns = best_ns(|| {
        for block in &bc2 {
            black_box(decode_bc2(black_box(*block)));
        }
    });
    report("BC2 block -> RGBA8", ns / BLOCKS as f64, 1, 16, 64);

    let ns = best_ns(|| {
        for block in &bc1 {
            black_box(decode_bc1(black_box(*block)));
        }
    });
    report("BC1 block -> RGBA8", ns / BLOCKS as f64, 1, 16, 64);

    let ns = best_ns(|| {
        for block in &bc4 {
            black_box(decode_bc4_unorm(black_box(*block)));
        }
    });
    report("BC4 block -> R8", ns / BLOCKS as f64, 1, 16, 16);

    let ns = best_ns(|| {
        for block in &bc5 {
            black_box(decode_bc5_unorm(black_box(*block)));
        }
    });
    report("BC5 block -> RG8", ns / BLOCKS as f64, 1, 16, 32);
}

#[test]
#[ignore = "microbenchmark; run with --release --ignored --nocapture"]
fn bc7_image_expansion() {
    const W: usize = 1024;
    const H: usize = 1024;
    let mut rng = XorShift(0x0fed_cba9_8765_4321);
    let mut payload = vec![0u8; W.div_ceil(4) * H.div_ceil(4) * 16];
    rng.fill(&mut payload);
    let ns = best_ns(|| {
        black_box(decode_bc7_rgba8(black_box(&payload), W, H).unwrap());
    });
    let frames = (W * H * 4) as f64 / 1e6;
    println!(
        "{:38} {ns:10.2} ns/call {:8.3} ns/texel {frames:9.1} MiB/s",
        "BC7 1024x1024 -> RGBA8",
        ns / (W * H) as f64
    );
}

#[test]
#[ignore = "microbenchmark; run with --release --ignored --nocapture"]
fn rdna2_tiling() {
    const W: usize = 1024;
    const H: usize = 1024;
    let desc = TiledSurfaceDesc {
        width: W,
        height: H,
        element: ElementLayout::Bpp4,
        swizzle: SwizzleMode::Block64KBS,
        pipe_bank_xor: 0,
    };
    let layout = TiledSurfaceLayout::new(desc).unwrap();
    let mut rng = XorShift(0x5555_aaaa_1234_9876);
    let mut linear = vec![0u8; layout.linear_byte_len()];
    rng.fill(&mut linear);
    let tiled = tile_from_linear(&linear, desc).unwrap();
    let mib = layout.linear_byte_len() as f64 / (1024.0 * 1024.0);
    let mut out = vec![0u8; layout.linear_byte_len()];
    let ns = best_ns(|| {
        layout
            .detile_into(black_box(&tiled), black_box(&mut out))
            .unwrap();
    });
    println!(
        "{:38} {ns:10.2} ns/call {:8.3} ns/byte {mib:9.1} MiB/s",
        "detile_into 1024x1024 Bpp4 64KB S",
        ns / layout.linear_byte_len() as f64
    );
    let ns = best_ns(|| {
        black_box(detile_to_linear(black_box(&tiled), desc).unwrap());
    });
    println!(
        "{:38} {ns:10.2} ns/call {:8.3} ns/byte {mib:9.1} MiB/s",
        "detile_to_linear 1024x1024 Bpp4 64KB S",
        ns / layout.linear_byte_len() as f64
    );
    let mut tiled_out = vec![0u8; layout.tiled_byte_len()];
    let ns = best_ns(|| {
        layout
            .tile_into(black_box(&linear), black_box(&mut tiled_out))
            .unwrap();
    });
    println!(
        "{:38} {ns:10.2} ns/call {:8.3} ns/byte {mib:9.1} MiB/s",
        "tile_into 1024x1024 Bpp4 64KB S",
        ns / layout.linear_byte_len() as f64
    );
}
