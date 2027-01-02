// SPDX-License-Identifier: GPL-3.0-or-later
use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use std::{hint::black_box, io::Write, time::Instant};

#[allow(dead_code)]
#[path = "../../../crates/loader/src/zlib.rs"]
mod system;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn rust_decode(input: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut output = vec![0; size.checked_add(1)?];
    let mut decoder = Decompress::new(true);
    let status = decoder
        .decompress(input, &mut output, FlushDecompress::Finish)
        .ok()?;
    if status != Status::StreamEnd
        || decoder.total_in() != input.len() as u64
        || decoder.total_out() != size as u64
    {
        return None;
    }
    output.truncate(size);
    Some(output)
}

fn main() {
    println!("mimalloc={}", cfg!(feature = "mimalloc"));
    for n in [4096, 65536, 1048576] {
        let plain: Vec<u8> = (0..n).map(|i| ((i / 1024) ^ (i % 251)) as u8).collect();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&plain).unwrap();
        let z = encoder.finish().unwrap();
        let lz = lz4_flex::block::compress(&plain);
        let mut trailing = z.clone();
        trailing.push(0);
        let mut corrupt = z.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        for bad in [&trailing[..], &corrupt, &z[..z.len() - 1]] {
            assert!(rust_decode(bad, n).is_none());
            assert!(system::decompress_zlib_exact(bad, n, n).is_err());
        }
        assert!(rust_decode(&z, n - 1).is_none());
        assert!(rust_decode(&z, n + 1).is_none());
        let decode = |kind| match kind {
            0 => system::decompress_zlib_exact(&z, n, n).unwrap(),
            1 => rust_decode(&z, n).unwrap(),
            _ => lz4_flex::block::decompress(&lz, n).unwrap(),
        };
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        for trial in 0..9 {
            for slot in 0..3 {
                let kind = (slot + trial) % 3;
                assert_eq!(decode(kind), plain);
                let start = Instant::now();
                for _ in 0..(8 * 1024 * 1024 / n) {
                    black_box(decode(black_box(kind)));
                }
                samples[kind].push(start.elapsed().as_nanos());
            }
        }
        for (name, mut times) in ["system", "zlib-rs", "lz4"].into_iter().zip(samples) {
            times.sort_unstable();
            println!("{n} {name} median_ns_per_8MiB={}", times[4]);
        }
    }
}
