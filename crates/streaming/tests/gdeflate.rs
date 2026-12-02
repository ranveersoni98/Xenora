// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_streaming::gdeflate::{decode_gdeflate, GDeflateError, GDEFLATE_TILE_SIZE};

fn small_plaintext() -> Vec<u8> {
    let mut data = b"Xenora clean room streaming middleware test vector. ".repeat(180);
    for _ in 0..4 {
        data.extend(0u8..=255);
    }
    data.extend(b"0123456789abcdef".repeat(256));
    data
}

fn multi_plaintext() -> Vec<u8> {
    (0..200_000usize)
        .map(|i| {
            if i % 23 == 0 {
                ((i / 512) & 0xff) as u8
            } else {
                ((i * 31 + (i / 251) * 17 + (i % 19)) & 0xff) as u8
            }
        })
        .collect()
}

fn random_plaintext() -> Vec<u8> {
    let mut x = 0x1234_5678u32;
    (0..300)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7fff_ffff;
            ((x >> 7) & 0xff) as u8
        })
        .collect()
}

fn large_plaintext(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i % 36) as u8 + 48).collect()
}

fn check(name: &str, expected: &[u8]) {
    let compressed = match name {
        "small" => &include_bytes!("gdeflate-vectors/small.gd")[..],
        "random" => &include_bytes!("gdeflate-vectors/random.gd")[..],
        "multi" => &include_bytes!("gdeflate-vectors/multi.gd")[..],
        "large4" => &include_bytes!("gdeflate-vectors/large4.gd")[..],
        _ => unreachable!(),
    };
    assert_eq!(decode_gdeflate(compressed).unwrap(), expected, "{name}");
}

#[test]
fn decodes_reference_static_dynamic_stored_and_multitile_vectors() {
    check("small", &small_plaintext());
    check("random", &random_plaintext());
    check("multi", &multi_plaintext());
    check("large4", &large_plaintext(4 * 1024 * 1024));
}

#[test]
fn rejects_bad_headers_tables_and_truncation() {
    let compressed = include_bytes!("gdeflate-vectors/small.gd");
    assert_eq!(
        decode_gdeflate(&compressed[..7]),
        Err(GDeflateError::Truncated)
    );
    for len in [8, 11, 12, 64, 127] {
        assert!(decode_gdeflate(&compressed[..len]).is_err());
    }
    for (offset, value) in [(0usize, 3u8), (1, 4), (4, 0), (5, 0)] {
        let mut bad = compressed.to_vec();
        bad[offset] = value;
        assert!(decode_gdeflate(&bad).is_err(), "header offset {offset}");
    }
    let mut bad = compressed.to_vec();
    bad[2] = 0;
    bad[3] = 0;
    assert_eq!(decode_gdeflate(&bad), Err(GDeflateError::InvalidHeader));
}

#[test]
fn corruption_is_bounded_and_never_panics() {
    let compressed = include_bytes!("gdeflate-vectors/multi.gd");
    let mut accepted = 0usize;
    for index in (0..compressed.len()).step_by(97) {
        let mut bad = compressed.to_vec();
        bad[index] ^= 0x5a;
        if decode_gdeflate(&bad).is_ok() {
            accepted += 1;
        }
    }
    assert!(accepted < compressed.len() / 97);
}

#[test]
fn tile_boundaries_are_independent() {
    let compressed = include_bytes!("gdeflate-vectors/multi.gd");
    let output = decode_gdeflate(compressed).unwrap();
    let expected = multi_plaintext();
    assert_eq!(output.len(), 200000);
    for tile in 0..3 {
        let start = tile * GDEFLATE_TILE_SIZE;
        let end = (start + GDEFLATE_TILE_SIZE).min(output.len());
        assert_eq!(&output[start..end], &expected[start..end]);
    }
}

#[test]
fn multi_megabyte_decode_is_exact() {
    let compressed = include_bytes!("gdeflate-vectors/large4.gd");
    let start = std::time::Instant::now();
    let output = decode_gdeflate(compressed).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(output, large_plaintext(4 * 1024 * 1024));
    eprintln!(
        "GDeflate 4 MiB decode: {:?} ({:.1} MiB/s, debug build)",
        elapsed,
        4.0 / elapsed.as_secs_f64()
    );
}
