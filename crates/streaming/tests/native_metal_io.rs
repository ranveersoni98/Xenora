// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]

use xenora_streaming::metal_io::{
    MAX_METAL_IO_BYTES, MetalIoCodec, MetalIoError, MetalIoPriority, roundtrip_compressed,
};

#[test]
fn metal_io_reads_original_multimegabyte_assets_for_both_codecs() {
    // Original deterministic bytes, independently retained as the expected
    // output. Vary the sequence across chunks to expose wrong source offsets.
    let bytes: Vec<u8> = (0..(4 * 1024 * 1024 + 8192))
        .map(|index| {
            let word = (index / 16) as u32;
            let chunk = (index / 65536) as u32;
            (word.wrapping_mul(17) ^ (word >> 7) ^ chunk.wrapping_mul(31)) as u8
        })
        .collect();
    for (codec, priority) in [
        (MetalIoCodec::Zlib, MetalIoPriority::High),
        (MetalIoCodec::Lz4, MetalIoPriority::Low),
    ] {
        let start = std::time::Instant::now();
        let output = roundtrip_compressed(&bytes, codec, priority).unwrap_or_else(|error| {
            panic!("{codec:?} {priority:?} native Metal I/O did not complete: {error}")
        });
        eprintln!(
            "{codec:?} {priority:?}: completed after {:?}",
            start.elapsed()
        );
        assert_eq!(output.bytes.len(), bytes.len());
        assert_eq!(output.bytes, bytes, "{codec:?} readback differed");
        assert!(output.compressed_bytes > 0);
        assert!(output.chunk_bytes > 0);
        assert_eq!(output.commands, bytes.len().div_ceil(output.chunk_bytes));
        assert!(output.commands > 1);
        assert_eq!(output.event_value, 1);
    }
}

#[test]
fn metal_io_refuses_empty_and_over_budget_assets() {
    assert_eq!(
        roundtrip_compressed(&[], MetalIoCodec::Zlib, MetalIoPriority::Normal).unwrap_err(),
        MetalIoError::InvalidSize
    );
    let oversized = vec![0; MAX_METAL_IO_BYTES + 1];
    assert_eq!(
        roundtrip_compressed(&oversized, MetalIoCodec::Lz4, MetalIoPriority::Normal).unwrap_err(),
        MetalIoError::InvalidSize
    );
}

#[test]
fn metal_io_preserves_single_byte_and_odd_multichunk_tails() {
    let odd_tail: Vec<u8> = (0..(4 * 1024 * 1024 + 3))
        .map(|index| (index ^ (index >> 12) ^ (index >> 19)) as u8)
        .collect();
    for codec in [MetalIoCodec::Zlib, MetalIoCodec::Lz4] {
        for bytes in [&[0xe1][..], odd_tail.as_slice()] {
            let output = roundtrip_compressed(bytes, codec, MetalIoPriority::Normal)
                .expect("native Metal I/O must preserve the final partial chunk");
            assert_eq!(output.bytes, bytes, "{codec:?}, {} bytes", bytes.len());
            assert_eq!(output.commands, bytes.len().div_ceil(output.chunk_bytes));
            if bytes.len() > 1 {
                assert!(output.commands > 1);
                assert_ne!(bytes.len() % output.chunk_bytes, 0);
            }
            assert_eq!(output.event_value, 1);
        }
    }
}
