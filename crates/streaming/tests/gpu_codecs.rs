// SPDX-License-Identifier: GPL-3.0-or-later

//! Native GPU codec witnesses. Expected decoded bytes come directly from the
//! original payloads. System zlib also provides an independent encoder and
//! the host compatibility control for two uncommon DEFLATE encodings.

#![cfg(feature = "gpu-tests")]

use std::ffi::{c_int, c_ulong};
use xenora_metal::NativeCompute;
use xenora_streaming::decode_archive;
use xenora_streaming::gpu_decode::{MAX_GPU_DEFLATE_BLOCKS, decode_archive_on_gpu};

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

#[link(name = "z")]
unsafe extern "C" {
    fn compressBound(source_len: c_ulong) -> c_ulong;
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: c_int,
    ) -> c_int;
}

fn zlib_encode(source: &[u8], level: c_int) -> Vec<u8> {
    let source_len = source.len() as c_ulong;
    // SAFETY: compressBound accepts a scalar length and has no pointers.
    let mut capacity = unsafe { compressBound(source_len) };
    let mut compressed = vec![0; capacity as usize];
    // SAFETY: source and destination are separate live allocations, and the
    // destination covers the documented maximum length returned by zlib.
    let status = unsafe {
        compress2(
            compressed.as_mut_ptr(),
            &mut capacity,
            source.as_ptr(),
            source_len,
            level,
        )
    };
    assert_eq!(status, 0);
    compressed.truncate(capacity as usize);
    compressed
}

/// RFC 1950 wraps RFC 1951 with a two-byte header and Adler-32 trailer
/// when the dictionary flag is clear.
fn deflate_encode(source: &[u8], level: c_int) -> Vec<u8> {
    let wrapped = zlib_encode(source, level);
    assert_eq!(wrapped[1] & 0x20, 0);
    wrapped[2..wrapped.len() - 4].to_vec()
}

fn frame(count: u32) -> Vec<u8> {
    let mut archive = b"XSTRM01\0".to_vec();
    archive.extend_from_slice(&count.to_le_bytes());
    archive
}

fn append_header(archive: &mut Vec<u8>, codec: u8, decoded: usize, encoded: usize) {
    archive.extend_from_slice(&[codec, 0, 0, 0]);
    archive.extend_from_slice(&(decoded as u32).to_le_bytes());
    archive.extend_from_slice(&(encoded as u32).to_le_bytes());
}

fn append(archive: &mut Vec<u8>, codec: u8, decoded: usize, encoded: &[u8]) {
    append_header(archive, codec, decoded, encoded.len());
    archive.extend_from_slice(encoded);
}

fn one(codec: u8, decoded: usize, encoded: &[u8]) -> Vec<u8> {
    let mut archive = frame(1);
    append(&mut archive, codec, decoded, encoded);
    archive
}

/// Draw a distance-one match from one literal, then end with five
/// literal bytes. For a match length of 19 or more, extension bytes
/// represent the amount above the base length of 19.
fn lz4_run(decoded_len: usize, symbol: u8, tail: [u8; 5]) -> (Vec<u8>, Vec<u8>) {
    assert!(decoded_len >= 25);
    let match_len = decoded_len - 6;
    let extension = match_len - 19;
    let mut compressed = vec![0x1f, symbol, 1, 0];
    compressed.extend(std::iter::repeat_n(255, extension / 255));
    compressed.push((extension % 255) as u8);
    compressed.push(0x50);
    compressed.extend_from_slice(&tail);
    let mut original = vec![symbol; decoded_len - 5];
    original.extend_from_slice(&tail);
    (compressed, original)
}

#[test]
fn mixed_multimegabyte_archive_matches_every_original_byte() {
    const BLOCK: usize = 64 * KIB;
    const BLOCKS: usize = 64;
    let context = NativeCompute::new().expect("native Metal device");
    let mut archive = frame(BLOCKS as u32);
    let mut expected = Vec::new();
    for index in 0..BLOCKS {
        let codec = (index % 4) as u8;
        let level = [0, 1, 6, 9][index / 4 % 4];
        let (encoded, original) = if codec == 3 {
            lz4_run(BLOCK, index as u8, [0, 255, 128, index as u8, 41])
        } else {
            // Vary across chunk boundaries, including zero and high bytes.
            let original: Vec<u8> = (0..BLOCK)
                .map(|i| ((i / 29) ^ (i / 1173) ^ (index * 31)) as u8)
                .collect();
            let encoded = match codec {
                0 => original.clone(),
                1 => zlib_encode(&original, level),
                2 => deflate_encode(&original, level),
                _ => unreachable!(),
            };
            (encoded, original)
        };
        append(&mut archive, codec, original.len(), &encoded);
        expected.extend_from_slice(&original);
    }
    assert_eq!(expected.len(), 4 * MIB);
    assert_eq!(
        decode_archive_on_gpu(&context, &archive).expect("decode mixed archive on native Metal"),
        expected
    );
}

#[test]
fn stored_fixed_and_dynamic_deflate_blocks_and_wrapped_zlib_are_bit_exact() {
    let context = NativeCompute::new().expect("native Metal device");

    // RFC 1951 BFINAL=1, BTYPE=0, LEN=22, one's complement NLEN, then data.
    let original = b"abc\0abcdefabcdefabc\xff\x80\0";
    let mut stored = vec![1, 22, 0, 233, 255];
    stored.extend_from_slice(original);

    // Independently generated with Python zlib. This fixed stream uses
    // BTYPE=1, including backreferences into the current block.
    let fixed = [
        75, 76, 74, 102, 72, 76, 74, 78, 73, 77, 131, 147, 255, 27, 24, 0,
    ];

    // Python zlib level 9 encoding of bytes(i // 29 for i in range(512)).
    // Keeping exact encoded bytes pins BTYPE=2 across encoder versions.
    let wrapped = [
        120, 218, 125, 193, 135, 13, 128, 32, 0, 0, 48, 68, 5, 89, 130, 255, 63, 203, 1, 38, 109,
        67, 128, 67, 162, 156, 114, 201, 45, 73, 178, 60, 82, 164, 74, 147, 46, 67, 94, 153, 178,
        228, 251, 219, 212, 236, 16, 172,
    ];
    let dynamic = &wrapped[2..wrapped.len() - 4];
    let dynamic_original: Vec<u8> = (0..512).map(|i| (i / 29) as u8).collect();

    assert_eq!((stored[0] >> 1) & 3, 0);
    assert_eq!((fixed[0] >> 1) & 3, 1);
    assert_eq!((dynamic[0] >> 1) & 3, 2);

    let mut archive = frame(4);
    append(&mut archive, 2, original.len(), &stored);
    append(&mut archive, 2, original.len(), &fixed);
    append(&mut archive, 2, dynamic_original.len(), dynamic);
    append(&mut archive, 1, dynamic_original.len(), &wrapped);

    let mut expected = original.to_vec();
    expected.extend_from_slice(original);
    expected.extend_from_slice(&dynamic_original);
    expected.extend_from_slice(&dynamic_original);
    assert_eq!(
        decode_archive_on_gpu(&context, &archive).expect("decode all DEFLATE block types"),
        expected
    );
}

#[test]
fn overlap_partial_final_words_and_max_chunk_boundary_are_exact() {
    let context = NativeCompute::new().expect("native Metal device");
    let mut archive = frame(5);
    let mut expected = Vec::new();

    // Offset-three overlap, eight match bytes, five final literals.
    let overlapping = b"\x34abc\x03\x00\x50ABCDE";
    append(&mut archive, 3, 16, overlapping);
    expected.extend_from_slice(b"abcabcabcabABCDE");

    let (max_chunk, max_original) = lz4_run(256 * KIB, 0xa7, [200, 0, 255, 14, 99]);
    append(&mut archive, 3, max_original.len(), &max_chunk);
    expected.extend_from_slice(&max_original);

    let one_byte = [0xfe];
    append(&mut archive, 3, one_byte.len(), &[0x10, 0xfe]);
    expected.extend_from_slice(&one_byte);

    let raw_tail = [0, 0xff, 0x80];
    append(
        &mut archive,
        2,
        raw_tail.len(),
        &deflate_encode(&raw_tail, 9),
    );
    expected.extend_from_slice(&raw_tail);

    let wrapped_tail = [0, 255, 128, 33, 173];
    append(
        &mut archive,
        1,
        wrapped_tail.len(),
        &zlib_encode(&wrapped_tail, 9),
    );
    expected.extend_from_slice(&wrapped_tail);

    assert_eq!(expected.len() % 4, 1);
    assert_eq!(
        decode_archive_on_gpu(&context, &archive).expect("decode odd byte tails"),
        expected
    );
}

#[test]
fn rejects_corruption_in_later_chunk_and_exact_stream_boundary_violations() {
    let context = NativeCompute::new().expect("native Metal device");
    let original = b"independent binary stream boundary and checksum\0\xff";
    let wrapped = zlib_encode(original, 9);
    let mut corrupt = wrapped.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 1;
    let mut archive = frame(2);
    append(&mut archive, 0, 3, b"abc");
    append(&mut archive, 1, original.len(), &corrupt);
    assert!(decode_archive_on_gpu(&context, &archive).is_err());

    for (codec, stream) in [(1, wrapped), (2, deflate_encode(original, 9))] {
        for declared in [original.len() - 1, original.len() + 1] {
            assert!(decode_archive_on_gpu(&context, &one(codec, declared, &stream)).is_err());
        }
        let prefix = &stream[..stream.len() - 1];
        assert!(decode_archive_on_gpu(&context, &one(codec, original.len(), prefix)).is_err());

        let mut extra = stream.clone();
        extra.push(0);
        assert!(decode_archive_on_gpu(&context, &one(codec, original.len(), &extra)).is_err());

        let mut concatenated = stream.clone();
        concatenated.extend_from_slice(&stream);
        assert!(
            decode_archive_on_gpu(&context, &one(codec, original.len() * 2, &concatenated))
                .is_err()
        );
    }

    // RFC 1951 reserves block type 3.
    assert!(decode_archive_on_gpu(&context, &one(2, 1, &[0x07])).is_err());

    // RFC 1950 stream with a preset dictionary (generated independently
    // by Python zlib with b"original shared data; " as the dictionary).
    let dictionary_wrapped = [
        120, 249, 98, 80, 8, 2, 203, 39, 65, 180, 52, 47, 59, 47, 191, 60, 79, 161, 164, 40, 49,
        51, 39, 181, 8, 0, 150, 161, 22, 38,
    ];
    assert!(decode_archive_on_gpu(&context, &one(1, 59, &dictionary_wrapped)).is_err());
}

#[test]
fn rejects_invalid_lz4_offsets_and_out_of_range_sequences() {
    let context = NativeCompute::new().expect("native Metal device");
    for (length, bytes) in [
        (16, &b"\x34abc\x00\x00\x50ABCDE"[..]), // offset zero
        (16, &b"\x34abc\x04\x00\x50ABCDE"[..]), // offset before output
        (16, &b"\x34abc\x03"[..]),              // incomplete offset
        (16, &b"\x1fA\x01\x00\xff"[..]),        // incomplete match extension
        (16, &b"\xf0\xff"[..]),                 // incomplete literal extension
        (3, &b"\x50ABC"[..]),                   // missing literals
        (11, &b"\x34abc\x03\x00"[..]),          // missing final sequence
        (12, &b"\x34abc\x03\x00\x10A"[..]),     // short final literal run
        (12, &b"\x12A\x01\x00\x50ABCDE"[..]),   // final match too late
        (3, &b"\x10A"[..]),                     // incorrect expanded length
    ] {
        assert!(
            decode_archive_on_gpu(&context, &one(3, length, bytes)).is_err(),
            "malformed LZ4 block {bytes:02x?}"
        );
    }
}

#[test]
fn rejects_invalid_archive_framing_and_limits() {
    let context = NativeCompute::new().expect("native Metal device");
    let valid = one(0, 3, b"abc");
    for cut in 0..valid.len() {
        assert!(decode_archive_on_gpu(&context, &valid[..cut]).is_err());
    }
    let mut extra = valid.clone();
    extra.push(0);
    assert!(decode_archive_on_gpu(&context, &extra).is_err());

    for (index, value) in [(0, b'Y'), (8, 0), (13, 1), (14, 1), (15, 1), (12, 4)] {
        let mut malformed = valid.clone();
        malformed[index] = value;
        assert!(decode_archive_on_gpu(&context, &malformed).is_err());
    }
    assert!(decode_archive_on_gpu(&context, &frame(0)).is_err());
    assert!(decode_archive_on_gpu(&context, &frame(1025)).is_err());
    assert!(decode_archive_on_gpu(&context, &one(0, 0, b"x")).is_err());
    assert!(decode_archive_on_gpu(&context, &one(0, 1, &[])).is_err());
    assert!(decode_archive_on_gpu(&context, &one(0, 2, b"abc")).is_err());
    assert!(decode_archive_on_gpu(&context, &one(0, 256 * KIB + 1, b"x")).is_err());

    let mut oversized_encoded = frame(1);
    append_header(&mut oversized_encoded, 1, 1, 512 * KIB + 1);
    assert!(decode_archive_on_gpu(&context, &oversized_encoded).is_err());

    let (compressed, _) = lz4_run(256 * KIB, 0xa7, [0; 5]);
    let mut oversized_output = frame(65);
    for _ in 0..65 {
        append(&mut oversized_output, 3, 256 * KIB, &compressed);
    }
    assert!(decode_archive_on_gpu(&context, &oversized_output).is_err());

    let oversized_input = vec![0; 16 * MIB + 1];
    assert!(decode_archive_on_gpu(&context, &oversized_input).is_err());
}

#[test]
fn gpu_matches_system_zlib_at_reserved_distance_and_length_258_edges() {
    let context = NativeCompute::new().expect("native Metal device");
    // Independently assembled dynamic literal-only streams. The distance
    // alphabet is all zero, so no distance symbol is used. The system zlib
    // host accepts a declared alphabet of 30 and refuses 31/32 entries.
    let hdist30 = [
        5, 221, 1, 4, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 0, 0, 0, 128,
    ];
    let hdist31 = [
        5, 222, 1, 4, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 0, 0, 0, 0, 1,
    ];
    let hdist32 = [
        5, 223, 1, 4, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 0, 0, 0, 0, 2,
    ];
    let valid = one(2, 1, &hdist30);
    assert_eq!(decode_archive(&valid).unwrap(), b"A");
    assert_eq!(decode_archive_on_gpu(&context, &valid).unwrap(), b"A");
    for stream in [&hdist31[..], &hdist32[..]] {
        let invalid = one(2, 1, stream);
        assert!(decode_archive(&invalid).is_err());
        assert!(decode_archive_on_gpu(&context, &invalid).is_err());
    }

    // A literal 'A' plus the alternative length-258 encoding (fixed code
    // 284, extra value 31) at distance one. The host decoder accepts it.
    let expected = vec![b'A'; 259];
    let encoded = [115, 28, 249, 0, 0];
    let raw = one(2, expected.len(), &encoded);
    let wrapped = one(
        1,
        expected.len(),
        &[120, 1, 115, 28, 249, 0, 0, 103, 248, 65, 196],
    );
    for archive in [&raw, &wrapped] {
        assert_eq!(decode_archive(archive).unwrap(), expected);
        assert_eq!(decode_archive_on_gpu(&context, archive).unwrap(), expected);
    }
}

#[test]
fn gpu_deflate_empty_block_work_is_bounded() {
    let context = NativeCompute::new().expect("native Metal device");
    // Every nonfinal empty stored block has LEN=0 and NLEN=0xffff. The
    // final stored block writes exactly one byte, so output size alone does
    // not bound this stream's block count.
    let mut raw = Vec::new();
    for _ in 0..MAX_GPU_DEFLATE_BLOCKS - 1 {
        raw.extend_from_slice(&[0, 0, 0, 255, 255]);
    }
    let final_block = [1, 1, 0, 254, 255, b'A'];
    raw.extend_from_slice(&final_block);
    assert_eq!(
        decode_archive_on_gpu(&context, &one(2, 1, &raw)).unwrap(),
        b"A"
    );
    raw.truncate(raw.len() - final_block.len());
    raw.extend_from_slice(&[0, 0, 0, 255, 255]);
    raw.extend_from_slice(&final_block);
    let over_budget = one(2, 1, &raw);
    assert_eq!(decode_archive(&over_budget).unwrap(), b"A");
    assert!(decode_archive_on_gpu(&context, &over_budget).is_err());
}

#[test]
fn concurrent_gpu_decodes_share_no_payload_state() {
    let context = NativeCompute::new().expect("native Metal device");
    let mut archives = Vec::new();
    let mut expected = Vec::new();
    for stream in 0..2u8 {
        let original: Vec<u8> = (0..64 * KIB)
            .map(|index| (index as u8).wrapping_mul(13).wrapping_add(stream))
            .collect();
        let mut archive = frame(2);
        append(&mut archive, 1, original.len(), &zlib_encode(&original, 6));
        let (lz4, tail) = lz4_run(64 * KIB + 1, stream ^ 0xa5, [1, 0, 255, stream, 91]);
        append(&mut archive, 3, tail.len(), &lz4);
        let mut payload = original;
        payload.extend_from_slice(&tail);
        archives.push(archive);
        expected.push(payload);
    }

    // One native context, two caller threads, distinct private UMA buffers per
    // request. Repeated successful readback also exercises buffer destruction.
    std::thread::scope(|scope| {
        let workers: Vec<_> = archives
            .iter()
            .zip(&expected)
            .map(|(archive, expected)| {
                let context = &context;
                scope.spawn(move || {
                    for _ in 0..3 {
                        assert_eq!(decode_archive_on_gpu(context, archive).unwrap(), *expected);
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("GPU decoder worker returned");
        }
    });
}
