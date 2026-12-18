// SPDX-License-Identifier: GPL-3.0-or-later

//! Timing helper for the bundled GDeflate vectors, ignored by default.
//!
//! `cargo test -p xenora-streaming --release --test codec_bench -- --ignored --nocapture`
//!
//! The vectors are the same independent reference streams the correctness
//! tests decode, so an optimization can be timed against exact output.

use std::time::Instant;

use xenora_streaming::gdeflate::decode_gdeflate;

#[test]
#[ignore = "timing benchmark"]
fn gdeflate_vector_timing() {
    let cases: [(&str, &[u8]); 3] = [
        ("large4", include_bytes!("gdeflate-vectors/large4.gd")),
        ("multi", include_bytes!("gdeflate-vectors/multi.gd")),
        ("longdist", include_bytes!("gdeflate-vectors/longdist.gd")),
    ];
    for (name, encoded) in cases {
        let reps = 2000;
        let start = Instant::now();
        let mut bytes = 0usize;
        for _ in 0..reps {
            bytes += decode_gdeflate(encoded).unwrap().len();
        }
        let elapsed = start.elapsed();
        println!(
            "gdeflate_{name}: {reps} decodes, {:.1} us/decode, {:.1} MiB/s",
            elapsed.as_secs_f64() * 1e6 / reps as f64,
            bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0)
        );
    }
}
