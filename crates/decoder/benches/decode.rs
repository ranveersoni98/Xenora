//! Decode throughput on a synthetic instruction stream.
//!
//! The stream is the flattened instruction list of several checked-in
//! gfx1030 fixtures, repeated until the timed region is long enough to
//! measure. Each timed operation decodes exactly one instruction through
//! [`decode_at`], so the reported figure is nanoseconds per instruction
//! for the same mix of encoding families the fixtures contain.

use std::hint::black_box;
use std::time::Instant;

use xenora_decoder::{Architecture, decode, decode_at};

const FIXTURES: &[&[u8]] = &[
    include_bytes!("../../../fixtures/rdna2/add.bin"),
    include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin"),
    include_bytes!("../../../fixtures/rdna2/shifts.bin"),
    include_bytes!("../../../fixtures/rdna2/float-exact.bin"),
    include_bytes!("../../../fixtures/rdna2/data-share.bin"),
];

/// One full repetition over every fixture instruction.
fn instruction_stream() -> Vec<Vec<u8>> {
    let mut stream = Vec::new();
    for fixture in FIXTURES {
        for item in decode(Architecture::Gfx1030, fixture).unwrap() {
            let start = item.offset;
            let end = start + usize::from(item.byte_len);
            stream.push(fixture[start..end].to_vec());
        }
    }
    stream
}

fn main() {
    let stream = instruction_stream();
    let repetitions = 20_000usize;
    let total = stream.len() * repetitions;

    // Warm up caches and branch predictors on the same path.
    let mut sink = 0u8;
    for _ in 0..2_000 {
        for bytes in &stream {
            sink ^= decode_at(Architecture::Gfx1030, black_box(bytes), 0)
                .unwrap()
                .byte_len;
        }
    }

    let start = Instant::now();
    for _ in 0..repetitions {
        for bytes in &stream {
            sink ^= decode_at(Architecture::Gfx1030, black_box(bytes), 0)
                .unwrap()
                .byte_len;
        }
    }
    let elapsed = start.elapsed();

    let per_instruction = elapsed.as_nanos() as f64 / total as f64;
    println!(
        "decode: {} instructions from {} fixture forms in {:?}: {:.2} ns/instruction (sink {sink})",
        total,
        stream.len(),
        elapsed,
        per_instruction
    );
}
