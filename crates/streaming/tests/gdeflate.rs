// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_streaming::gdeflate::{GDEFLATE_TILE_SIZE, GDeflateError, decode_gdeflate};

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

fn long_distance_plaintext() -> Vec<u8> {
    let mut x = 0x1234_5678u32;
    let mut first = Vec::with_capacity(40_000);
    for _ in 0..40_000 {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7fff_ffff;
        first.push(((x >> 7) & 0xff) as u8);
    }
    let mut data = first.clone();
    data.extend_from_slice(&first[..20_000]);
    data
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
        "longdist" => &include_bytes!("gdeflate-vectors/longdist.gd")[..],
        _ => unreachable!(),
    };
    assert_eq!(decode_gdeflate(compressed).unwrap(), expected, "{name}");
}

// A small purpose-built bitstream writer for block-boundary tests. The binary
// vectors above remain the independent reference-compressor oracle; this helper
// only exercises container-independent block transitions that the reference
// compressor does not normally emit for one 64 KiB page.
struct TestLaneWriter {
    bits: [Vec<u8>; 32],
    counts: [u32; 32],
    packet_lanes: Vec<usize>,
}

impl TestLaneWriter {
    fn new() -> Self {
        Self {
            bits: std::array::from_fn(|_| Vec::new()),
            counts: [32; 32],
            packet_lanes: (0..32).collect(),
        }
    }

    fn field(&mut self, lane: usize, count: u32, value: u32) {
        for bit in 0..count {
            self.bits[lane].push(((value >> bit) & 1) as u8);
        }
        self.counts[lane] -= count;
        if self.counts[lane] < 32 {
            self.packet_lanes.push(lane);
            self.counts[lane] += 32;
        }
    }

    fn huffman(&mut self, lane: usize, count: u32, code: u32) {
        // Huffman code bits are emitted most-significant bit first, unlike
        // fixed-width integer fields.
        let mut packed = 0u32;
        for bit in 0..count {
            packed |= ((code >> (count - 1 - bit)) & 1) << bit;
        }
        self.field(lane, count, packed);
    }

    fn finish(self) -> Vec<u8> {
        let mut next_packet = [0usize; 32];
        let mut out = Vec::new();
        for lane in self.packet_lanes {
            let packet = next_packet[lane];
            next_packet[lane] += 1;
            let mut word = 0u32;
            for bit in 0..32 {
                if self.bits[lane].get(packet * 32 + bit) == Some(&1) {
                    word |= 1 << bit;
                }
            }
            out.extend_from_slice(&word.to_le_bytes());
        }
        for lane in 0..32 {
            assert!(
                self.bits[lane].len() <= next_packet[lane] * 32,
                "lane {lane} produced more bits than its reserved packets"
            );
        }
        out
    }
}

fn static_code(symbol: u16) -> (u32, u32) {
    match symbol {
        0..=143 => (0x30 + u32::from(symbol), 8),
        144..=255 => (0x190 + u32::from(symbol - 144), 9),
        256..=279 => (u32::from(symbol - 256), 7),
        _ => (0xc0 + u32::from(symbol - 280), 8),
    }
}

fn tiled_single_stream(tile: &[u8], last_size: usize) -> Vec<u8> {
    assert!(tile.len() >= 128 && tile.len().is_multiple_of(4));
    let packed = 1u32 | ((last_size as u32) << 2);
    let mut stream = vec![4, 0xfb, 1, 0];
    stream.extend_from_slice(&packed.to_le_bytes());
    stream.extend_from_slice(&(tile.len() as u32).to_le_bytes());
    stream.extend_from_slice(tile);
    stream
}

#[test]
fn decodes_multiple_blocks_across_lane_state() {
    let mut writer = TestLaneWriter::new();

    // A non-final stored block. Stored bytes are fixed eight-bit fields in
    // round-robin lane order and are not byte-aligned in the lane bitstream.
    let stored = *b"STOR";
    writer.field(0, 3, 0);
    writer.field(0, 16, stored.len() as u32);
    for (index, &byte) in stored.iter().enumerate() {
        writer.field(index % 32, 8, u32::from(byte));
    }

    // A final static-Huffman block containing only literals and end-of-block.
    let text = *b"-then-static-literals";
    writer.field(0, 3, 0b011);
    for (index, &byte) in text.iter().enumerate() {
        let (code, bits) = static_code(u16::from(byte));
        writer.huffman(index % 32, bits, code);
    }
    let (code, bits) = static_code(256);
    writer.huffman(text.len() % 32, bits, code);

    let tile = writer.finish();
    let mut expected = stored.to_vec();
    expected.extend_from_slice(&text);
    let stream = tiled_single_stream(&tile, expected.len());
    assert_eq!(decode_gdeflate(&stream).unwrap(), expected);
}

#[test]
fn decodes_multiple_stored_blocks() {
    let first = *b"first-stored-block";
    let second = *b"and-a-shorter-second";
    let mut writer = TestLaneWriter::new();
    writer.field(0, 3, 0);
    writer.field(0, 16, first.len() as u32);
    for (index, &byte) in first.iter().enumerate() {
        writer.field(index % 32, 8, u32::from(byte));
    }
    writer.field(0, 3, 1);
    writer.field(0, 16, second.len() as u32);
    for (index, &byte) in second.iter().enumerate() {
        writer.field(index % 32, 8, u32::from(byte));
    }
    let tile = writer.finish();
    let mut expected = first.to_vec();
    expected.extend_from_slice(&second);
    let stream = tiled_single_stream(&tile, expected.len());
    assert_eq!(decode_gdeflate(&stream).unwrap(), expected);
}

#[test]
fn decodes_reference_static_dynamic_stored_multitile_and_deflate64_vectors() {
    check("small", &small_plaintext());
    check("random", &random_plaintext());
    check("multi", &multi_plaintext());
    check("large4", &large_plaintext(4 * 1024 * 1024));
    check("longdist", &long_distance_plaintext());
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
fn trailing_bytes_after_the_final_tile_are_rejected() {
    // Exact consumption, like the LZ4/zlib sibling decoders: a valid
    // stream plus any trailing byte is a corrupt source range, for both
    // the single-tile and multi-tile reference vectors.
    for vector in [
        &include_bytes!("gdeflate-vectors/small.gd")[..],
        &include_bytes!("gdeflate-vectors/multi.gd")[..],
    ] {
        assert!(decode_gdeflate(vector).is_ok(), "vector decodes unmodified");
        let mut bad = vector.to_vec();
        bad.push(0x00);
        assert_eq!(
            decode_gdeflate(&bad),
            Err(GDeflateError::InvalidTileTable),
            "one trailing byte"
        );
        let mut bad = vector.to_vec();
        bad.extend_from_slice(b"trailing-garbage");
        assert_eq!(
            decode_gdeflate(&bad),
            Err(GDeflateError::InvalidTileTable),
            "trailing garbage"
        );
    }
}

#[test]
fn corruption_is_bounded_and_never_panics() {
    let compressed = include_bytes!("gdeflate-vectors/multi.gd");
    let mut accepted = 0usize;
    for index in (0..compressed.len()).step_by(997) {
        let mut bad = compressed.to_vec();
        bad[index] ^= 0x5a;
        if decode_gdeflate(&bad).is_ok() {
            accepted += 1;
        }
    }
    assert!(accepted < compressed.len() / 997);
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
        "GDeflate 4 MiB decode: {:?} ({:.1} MiB/s)",
        elapsed,
        4.0 / elapsed.as_secs_f64()
    );
}

#[test]
fn every_short_prefix_is_rejected_without_partial_output() {
    for vector in [
        &include_bytes!("gdeflate-vectors/small.gd")[..],
        &include_bytes!("gdeflate-vectors/random.gd")[..],
    ] {
        for len in 0..vector.len() {
            assert!(
                decode_gdeflate(&vector[..len]).is_err(),
                "prefix length {len} of {} bytes unexpectedly succeeded",
                vector.len()
            );
        }
    }
}

#[test]
fn deterministic_single_and_multi_byte_corruption_remains_bounded() {
    let compressed = include_bytes!("gdeflate-vectors/small.gd");
    let expected_len = small_plaintext().len();
    for index in 0..compressed.len() {
        for mask in [0x01, 0x80, 0xff] {
            let mut bad = compressed.to_vec();
            bad[index] ^= mask;
            if let Ok(output) = decode_gdeflate(&bad) {
                assert_eq!(
                    output.len(),
                    expected_len,
                    "single-byte case {index}/{mask}"
                );
            }
        }
    }

    let compressed = include_bytes!("gdeflate-vectors/multi.gd");
    let expected_len = multi_plaintext().len();
    let mut seed = 0x243f_6a88u32;
    for case in 0..2_048 {
        let mut bad = compressed.to_vec();
        for _ in 0..4 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let index = (seed as usize) % bad.len();
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            bad[index] ^= (seed >> 24) as u8;
        }
        if let Ok(output) = decode_gdeflate(&bad) {
            assert_eq!(output.len(), expected_len, "multi-byte case {case}");
        }
    }
}

#[test]
fn ten_thousand_decode_cycles_are_deterministic() {
    let compressed = include_bytes!("gdeflate-vectors/small.gd");
    let expected = small_plaintext();
    for cycle in 0..10_000usize {
        let output = decode_gdeflate(compressed).unwrap();
        assert_eq!(output.len(), expected.len(), "cycle {cycle}");
        if cycle % 1024 == 0 {
            assert_eq!(output, expected, "cycle {cycle}");
        }
    }
}
