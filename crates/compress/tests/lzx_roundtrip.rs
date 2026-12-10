// SPDX-License-Identifier: GPL-3.0-or-later
//! LZX decoder tests against a separate test-only encoder.
//!
//! The encoder in `support/lzx_encoder.rs` shares no code with the decoder
//! (its tables are the literal values from the format description), so a
//! mistake in either shows up as a round-trip failure. Agreement with an
//! independent decoder (libarchive) is checked in `lzx_cab.rs`.

#[path = "support/lzx_encoder.rs"]
mod lzx_encoder;
#[path = "support/samples.rs"]
mod samples;

use lzx_encoder::{Kind, Options, encode};
use samples::{Rng, code, noise, text};
use xenora_compress::CompressError;
use xenora_compress::lzx::{FRAME_SIZE, LzxDecoder, decode_stream};

fn round_trip(data: &[u8], options: &Options) {
    let encoded = encode(data, options);
    assert_eq!(encoded.frame_sizes.iter().sum::<usize>(), data.len());
    let decoded = decode_stream(options.window_bits, &encoded.stream, &encoded.frame_sizes)
        .unwrap_or_else(|error| panic!("{error:?} for {options:?}"));
    assert!(decoded == data, "mismatch for {options:?}");
}

#[test]
fn every_window_size_round_trips() {
    let data = text(1, 150_000);
    for window_bits in 15..=21 {
        for blocks in [vec![], vec![(Kind::Aligned, data.len())]] {
            let mut options = Options::new(window_bits);
            options.blocks = blocks;
            round_trip(&data, &options);
        }
    }
}

#[test]
fn single_frame_and_tiny_inputs() {
    for len in [
        1,
        2,
        3,
        10,
        11,
        12,
        100,
        FRAME_SIZE - 1,
        FRAME_SIZE,
        FRAME_SIZE + 1,
    ] {
        let data = text(len as u64, len);
        for e8_size in [None, Some(1 << 20)] {
            let mut options = Options::new(16);
            options.e8_size = e8_size;
            round_trip(&data, &options);
        }
    }
}

#[test]
fn block_mixtures_with_stored_blocks_and_odd_sizes() {
    let data = text(2, 260_001);
    let plans: Vec<Vec<(Kind, usize)>> = vec![
        vec![
            (Kind::Verbatim, 1000),
            (Kind::Aligned, 40_001),
            (Kind::Stored, 7777),
            (Kind::Stored, 5000),
            (Kind::Verbatim, data.len() - 53_778),
        ],
        // A stored block that spans several frames and ends mid-frame.
        vec![
            (Kind::Aligned, 12_345),
            (Kind::Stored, 100_001),
            (Kind::Aligned, data.len() - 112_346),
        ],
        // Blocks that end exactly on frame boundaries.
        vec![
            (Kind::Verbatim, FRAME_SIZE),
            (Kind::Stored, FRAME_SIZE),
            (Kind::Aligned, FRAME_SIZE),
            (Kind::Verbatim, data.len() - 3 * FRAME_SIZE),
        ],
        // Stored first and last, with an odd stored tail.
        vec![
            (Kind::Stored, 1),
            (Kind::Verbatim, data.len() - 3),
            (Kind::Stored, 2),
        ],
        vec![(Kind::Stored, data.len())],
    ];
    for blocks in plans {
        for e8_size in [None, Some(5_000_000)] {
            let mut options = Options::new(17);
            options.blocks = blocks.clone();
            options.e8_size = e8_size;
            round_trip(&data, &options);
        }
    }
}

#[test]
fn repeated_offsets_survive_stored_blocks() {
    // The stored block header carries R0..R2; matches after it may use them.
    let mut data = Vec::new();
    let unit = noise(3, 301);
    for _ in 0..40 {
        data.extend_from_slice(&unit);
    }
    for prefer in [false, true] {
        let mut options = Options::new(15);
        options.prefer_repeats = prefer;
        options.blocks = vec![
            (Kind::Verbatim, 4000),
            (Kind::Stored, 2001),
            (Kind::Aligned, data.len() - 6001),
        ];
        round_trip(&data, &options);
    }
}

#[test]
fn e8_translation_is_undone() {
    let data = code(4, 200_000);
    for size in [1, 1000, 123_456, 200_000, 0x7fff_ffff, 0xffff_ffff] {
        let mut options = Options::new(16);
        options.e8_size = Some(size);
        let translated = encode(&data, &options);
        round_trip(&data, &options);
        // The translation must have changed the stream: the same data
        // without it compresses differently.
        let plain = encode(&data, &Options::new(16));
        if size > 1000 {
            assert_ne!(translated.stream, plain.stream);
        }
    }
}

#[test]
fn e8_at_frame_edges_and_short_tails() {
    // E8 opcodes at the last bytes of a frame (inside the ten byte guard) are
    // never translated; those earlier are, using the frame's own position.
    let mut data = noise(5, 3 * FRAME_SIZE + 9);
    for frame in 0..4 {
        for back in 1..=16usize {
            let position = ((frame + 1) * FRAME_SIZE).min(data.len()) - back;
            data[position] = 0xe8;
        }
    }
    for size in [64, 100_000, 1 << 30] {
        let mut options = Options::new(15);
        options.e8_size = Some(size);
        round_trip(&data, &options);
    }
}

#[test]
fn far_matches_use_the_large_position_slots() {
    let head = noise(6, 4096);
    let mut data = head.clone();
    data.extend_from_slice(&noise(7, 1_200_000));
    data.extend_from_slice(&head);
    data.extend_from_slice(&noise(8, 5000));
    data.extend_from_slice(&head);
    for blocks in [vec![], vec![(Kind::Aligned, data.len())]] {
        let mut options = Options::new(21);
        options.blocks = blocks;
        let encoded = encode(&data, &options);
        // The far copies must really be matches: noise does not compress, so
        // the stream is smaller than the input only if they were found.
        assert!(
            encoded.stream.len() < data.len(),
            "{} bytes for {}",
            encoded.stream.len(),
            data.len()
        );
        let decoded = decode_stream(21, &encoded.stream, &encoded.frame_sizes).unwrap();
        assert!(decoded == data);
    }
}

#[test]
fn long_runs_cross_frame_boundaries() {
    let mut data = vec![0u8; 100_000];
    data.extend(vec![0xe8u8; 70_000]);
    data.extend(text(9, 5000));
    for e8_size in [None, Some(1 << 24)] {
        let mut options = Options::new(15);
        options.e8_size = e8_size;
        round_trip(&data, &options);
    }
}

#[test]
fn incompressible_data_round_trips() {
    let data = noise(10, 140_000);
    round_trip(&data, &Options::new(16));
    let mut stored = Options::new(16);
    stored.blocks = vec![(Kind::Stored, data.len())];
    round_trip(&data, &stored);
}

#[test]
fn frames_can_be_decoded_one_at_a_time() {
    let data = text(11, 200_000);
    let mut options = Options::new(16);
    options.blocks = vec![(Kind::Aligned, 90_000), (Kind::Verbatim, 110_000)];
    options.e8_size = Some(1 << 20);
    let encoded = encode(&data, &options);
    let mut decoder = LzxDecoder::new(16, &encoded.stream).unwrap();
    let mut out = Vec::new();
    for (index, &size) in encoded.frame_sizes.iter().enumerate() {
        decoder.decode_frame(size, &mut out).unwrap();
        let end = encoded.frame_sizes[..=index].iter().sum::<usize>();
        assert!(out == data[..end]);
    }
    assert_eq!(encoded.payloads().concat(), encoded.stream);
}

#[test]
fn truncation_and_corruption_never_panic() {
    let data = code(12, 90_000);
    let mut options = Options::new(16);
    options.e8_size = Some(1 << 20);
    options.blocks = vec![
        (Kind::Verbatim, 30_000),
        (Kind::Stored, 3001),
        (Kind::Aligned, 90_000 - 33_001),
    ];
    let encoded = encode(&data, &options);

    // Cutting the stream anywhere must fail cleanly (never succeed with
    // different data and never panic).
    for cut in (0..encoded.stream.len())
        .step_by(997)
        .chain([encoded.stream.len() - 1])
    {
        if let Ok(decoded) = decode_stream(16, &encoded.stream[..cut], &encoded.frame_sizes) {
            assert!(
                decoded == data,
                "a prefix of {cut} bytes decoded to other data"
            );
        }
    }

    let mut rng = Rng::new(99);
    for _ in 0..600 {
        let mut damaged = encoded.stream.clone();
        for _ in 0..1 + rng.below(3) {
            let at = rng.below(damaged.len() as u64) as usize;
            damaged[at] ^= 1 << rng.below(8);
        }
        // Either an error or some output of the right size; no panic.
        if let Ok(decoded) = decode_stream(16, &damaged, &encoded.frame_sizes) {
            assert_eq!(decoded.len(), data.len());
        }
    }
}

#[test]
fn hostile_headers_are_rejected() {
    // No E8 header, then block type 0.
    assert!(matches!(
        decode_stream(15, &[0, 0, 0, 0, 0, 0], &[100]),
        Err(CompressError::Corrupt)
    ));
    // Block type 4 and block type 7.
    assert!(decode_stream(15, &[0x20, 0, 0, 0, 0, 0], &[100]).is_err());
    assert!(decode_stream(15, &[0xe0, 0, 0, 0, 0, 0], &[100]).is_err());
    // Verbatim block of size zero.
    assert!(decode_stream(15, &[0x10, 0, 0, 0, 0, 0], &[100]).is_err());
    // An empty stream.
    assert!(matches!(
        decode_stream(15, &[], &[100]),
        Err(CompressError::Truncated)
    ));
    // Unsupported windows, empty and oversized frames.
    assert!(decode_stream(14, &[0; 8], &[10]).is_err());
    assert!(decode_stream(22, &[0; 8], &[10]).is_err());
    assert!(decode_stream(15, &[0; 8], &[0]).is_err());
    assert!(decode_stream(15, &[0; 8], &[FRAME_SIZE + 1]).is_err());
    // Only the last frame may be short.
    assert!(decode_stream(15, &[0; 8], &[100, FRAME_SIZE]).is_err());
}

#[test]
fn output_size_is_bounded() {
    let frames = vec![FRAME_SIZE; xenora_compress::MAX_OUTPUT / FRAME_SIZE + 1];
    assert!(matches!(
        decode_stream(15, &[0; 8], &frames),
        Err(CompressError::OutputTooLarge)
    ));
}
