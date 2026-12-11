// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent witnesses for RFC 1950/1951 and the LZ4 block format.
//! zlib's encoder produces the DEFLATE bitstreams; the expected output is the
//! original authored byte sequence, never a result of the decoder under test.

use std::ffi::{c_int, c_ulong};
use xenora_streaming::decode_archive;

const MIB: usize = 1024 * 1024;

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

fn zlib(source: &[u8], level: c_int) -> Vec<u8> {
    let len = source.len() as c_ulong;
    // SAFETY: compressBound accepts a length and has no pointer arguments.
    let mut bound = unsafe { compressBound(len) };
    let mut compressed = vec![0; bound as usize];
    // SAFETY: both slices remain live and disjoint during the call; the
    // destination is allocated to the documented maximum encoded length.
    let status = unsafe {
        compress2(
            compressed.as_mut_ptr(),
            &mut bound,
            source.as_ptr(),
            len,
            level,
        )
    };
    assert_eq!(status, 0);
    compressed.truncate(bound as usize);
    compressed
}

/// RFC 1950 wraps an RFC 1951 stream in a two-byte header and four-byte
/// Adler-32 trailer when FDICT is clear.
fn raw_deflate(source: &[u8], level: c_int) -> Vec<u8> {
    let wrapped = zlib(source, level);
    assert_eq!(wrapped[1] & 0x20, 0);
    wrapped[2..wrapped.len() - 4].to_vec()
}

fn archive_header(count: u32) -> Vec<u8> {
    let mut result = b"XSTRM01\0".to_vec();
    result.extend_from_slice(&count.to_le_bytes());
    result
}

fn chunk_header(archive: &mut Vec<u8>, codec: u8, decoded: u32, compressed: u32) {
    archive.extend_from_slice(&[codec, 0, 0, 0]);
    archive.extend_from_slice(&decoded.to_le_bytes());
    archive.extend_from_slice(&compressed.to_le_bytes());
}

fn chunk(archive: &mut Vec<u8>, codec: u8, decoded: usize, payload: &[u8]) {
    chunk_header(archive, codec, decoded as u32, payload.len() as u32);
    archive.extend_from_slice(payload);
}

fn single(codec: u8, decoded: usize, payload: &[u8]) -> Vec<u8> {
    let mut result = archive_header(1);
    chunk(&mut result, codec, decoded, payload);
    result
}

// Raw LZ4 block: one byte literal, offset 1, and an overlapping match
// of count-1 bytes; finish with five literal bytes. Match length is
// token.low + 4 with 255-byte extension units, terminated by a byte <255.
fn lz4_run(count: usize, byte: u8) -> Vec<u8> {
    assert!(count >= 20);
    let mut block = vec![0x1f, byte, 1, 0];
    let extension = count - 1 - 19;
    block.extend(std::iter::repeat_n(255, extension / 255));
    block.push((extension % 255) as u8);
    block.extend_from_slice(&[0x50, 0, 255, 128, 33, 10]);
    block
}

fn mixed_archive() -> (Vec<u8>, Vec<u8>) {
    let mut framed = archive_header(4);
    let mut expected = Vec::new();

    let stored: Vec<u8> = (0..MIB).map(|i| (i * 17 + i / 251) as u8).collect();
    chunk(&mut framed, 0, stored.len(), &stored);
    expected.extend_from_slice(&stored);

    let wrapped: Vec<u8> = (0..MIB).map(|i| ((i / 29) ^ (i / 1173)) as u8).collect();
    chunk(&mut framed, 1, wrapped.len(), &zlib(&wrapped, 9));
    expected.extend_from_slice(&wrapped);

    let raw: Vec<u8> = (0..MIB).map(|i| (i ^ (i / 256)) as u8).collect();
    chunk(&mut framed, 2, raw.len(), &raw_deflate(&raw, 0));
    expected.extend_from_slice(&raw);

    chunk(&mut framed, 3, MIB, &lz4_run(MIB - 5, 0xa7));
    expected.extend(std::iter::repeat_n(0xa7, MIB - 5));
    expected.extend_from_slice(&[0, 255, 128, 33, 10]);

    (framed, expected)
}

#[test]
fn raw_lz4_match_periods_preserve_exact_output_and_errors() {
    let cases: &[(&[u8], &[u8])] = &[
        (b"\x14A\x01\x00\x50BCDEF", b"AAAAAAAAABCDEF"),
        (b"\x24AB\x02\x00\x50CDEFG", b"ABABABABABCDEFG"),
        (b"\x84abcdefgh\x08\x00\x50IJKLM", b"abcdefghabcdefghIJKLM"),
        (
            b"\xf4\x01abcdefghijklmnop\x10\x00\x50QRSTU",
            b"abcdefghijklmnopabcdefghQRSTU",
        ),
    ];
    for &(encoded, expected) in cases {
        assert_eq!(
            decode_archive(&single(3, expected.len(), encoded)).unwrap(),
            expected
        );
        assert_eq!(
            decode_archive(&single(3, expected.len() - 1, encoded)),
            Err(xenora_streaming::DecodeError::InvalidChunkData { chunk: 0 })
        );
    }
    assert_eq!(
        decode_archive(&single(3, 14, b"\x14A\x00\x00\x50BCDEF")),
        Err(xenora_streaming::DecodeError::InvalidChunkData { chunk: 0 })
    );
}

#[test]
fn decodes_mixed_binary_chunks_at_the_per_chunk_limit() {
    let (archive, expected) = mixed_archive();
    assert_eq!(expected.len(), 4 * MIB);
    assert_eq!(decode_archive(&archive).unwrap(), expected);
}

#[test]
fn deflate_levels_and_lz4_overlapping_copy() {
    let input = b"abc\0abcdefabcdefabc\xff\x80\0";
    for level in [0, 1, 6, 9] {
        assert_eq!(
            decode_archive(&single(1, input.len(), &zlib(input, level))).unwrap(),
            input
        );
        assert_eq!(
            decode_archive(&single(2, input.len(), &raw_deflate(input, level))).unwrap(),
            input
        );
    }
    // Three literals, eight-byte match at distance three, five final literals.
    // The source of the later match bytes contains bytes created by the match.
    let lz4 = b"\x34abc\x03\x00\x50ABCDE";
    assert_eq!(
        decode_archive(&single(3, 16, lz4)).unwrap(),
        b"abcabcabcabABCDE"
    );
    assert_eq!(
        decode_archive(&single(3, 1, &[0x10, 0xfe])).unwrap(),
        [0xfe]
    );
}

#[test]
fn rejects_truncated_archive_at_every_position_and_extra_bytes() {
    let source = b"a small compressed binary chunk\0\xff";
    let compressed = zlib(source, 9);
    let mut archive = archive_header(2);
    chunk(&mut archive, 0, 3, b"abc");
    chunk(&mut archive, 1, source.len(), &compressed);
    let mut expected = b"abc".to_vec();
    expected.extend_from_slice(source);
    assert_eq!(decode_archive(&archive).unwrap(), expected);
    for end in 0..archive.len() {
        assert!(decode_archive(&archive[..end]).is_err(), "cut at {end}");
    }
    archive.push(0);
    assert!(decode_archive(&archive).is_err());
}

#[test]
fn rejects_invalid_framing_lengths_and_codec() {
    let valid = single(0, 3, b"abc");
    for (index, value) in [(0, b'Y'), (8, 0), (13, 1), (14, 1), (15, 1), (12, 4)] {
        let mut bytes = valid.clone();
        bytes[index] = value;
        assert!(decode_archive(&bytes).is_err(), "index {index}");
    }
    assert!(decode_archive(&archive_header(0)).is_err());
    assert!(decode_archive(&archive_header(1025)).is_err());
    assert!(decode_archive(&single(0, 0, b"x")).is_err());
    assert!(decode_archive(&single(0, 1, &[])).is_err());
    assert!(decode_archive(&single(0, 2, b"abc")).is_err());
    assert!(decode_archive(&single(0, 4, b"abc")).is_err());
    assert!(decode_archive(&single(0, MIB + 1, b"x")).is_err());
    let mut oversized_compressed = archive_header(1);
    chunk_header(&mut oversized_compressed, 1, 1, (2 * MIB + 1) as u32);
    assert!(decode_archive(&oversized_compressed).is_err());
}

#[test]
fn rejects_invalid_compressed_streams_and_declared_output() {
    let source = b"independent checksum and exact stream boundary";
    let mut wrapped = zlib(source, 9);
    let last = wrapped.len() - 1;
    wrapped[last] ^= 1;
    assert!(decode_archive(&single(1, source.len(), &wrapped)).is_err());

    for (codec, stream) in [(1, zlib(source, 9)), (2, raw_deflate(source, 9))] {
        assert!(decode_archive(&single(codec, source.len() - 1, &stream)).is_err());
        assert!(decode_archive(&single(codec, source.len() + 1, &stream)).is_err());
        assert!(decode_archive(&single(codec, source.len(), &stream[..stream.len() - 1])).is_err());
        let mut trailing = stream.clone();
        trailing.push(0);
        assert!(decode_archive(&single(codec, source.len(), &trailing)).is_err());
        let mut concatenated = stream.clone();
        concatenated.extend_from_slice(&stream);
        assert!(decode_archive(&single(codec, source.len() * 2, &concatenated)).is_err());
    }
}

#[test]
fn rejects_invalid_lz4_offsets_lengths_and_final_sequences() {
    for (length, bytes) in [
        (16, &b"\x34abc\x00\x00\x50ABCDE"[..]), // zero offset
        (16, &b"\x34abc\x04\x00\x50ABCDE"[..]), // offset before block
        (16, &b"\x34abc\x03"[..]),              // missing offset high byte
        (16, &b"\x1fA\x01\x00\xff"[..]),        // unterminated match extension
        (16, &b"\xf0\xff"[..]),                 // unterminated literal extension
        (3, &b"\x50ABC"[..]),                   // truncated literals
        (11, &b"\x34abc\x03\x00"[..]),          // no final literals
        (12, &b"\x34abc\x03\x00\x10A"[..]),     // fewer than five final literals
        (12, &b"\x10A"[..]),                    // mismatched declared length
        (12, &b"\x12A\x01\x00\x50ABCDE"[..]),   // final match starts 11 bytes before end
    ] {
        assert!(
            decode_archive(&single(3, length, bytes)).is_err(),
            "{bytes:02x?}"
        );
    }
}

#[test]
fn count_and_total_output_bounds() {
    let mut many = archive_header(1024);
    for _ in 0..1024 {
        chunk(&mut many, 0, 1, &[0x76]);
    }
    assert_eq!(decode_archive(&many).unwrap(), vec![0x76; 1024]);

    let payload = lz4_run(MIB - 5, 0x63);
    let mut at_limit = archive_header(64);
    for _ in 0..64 {
        chunk(&mut at_limit, 3, MIB, &payload);
    }
    let result = decode_archive(&at_limit).unwrap();
    assert_eq!(result.len(), 64 * MIB);
    for block in result.as_chunks::<MIB>().0 {
        assert!(block[..MIB - 5].iter().all(|&value| value == 0x63));
        assert_eq!(&block[MIB - 5..], &[0, 255, 128, 33, 10]);
    }
    drop(result);

    at_limit[8..12].copy_from_slice(&65u32.to_le_bytes());
    chunk(&mut at_limit, 0, 1, &[0]);
    assert!(decode_archive(&at_limit).is_err());
}

#[test]
fn concurrent_decodes_do_not_share_state() {
    let (archive, expected) = mixed_archive();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                assert_eq!(decode_archive(&archive).unwrap(), expected);
                let mut invalid = archive.clone();
                invalid.pop();
                assert!(decode_archive(&invalid).is_err());
            });
        }
    });
}

#[test]
fn rejects_a_valid_zlib_stream_requiring_an_external_dictionary() {
    // Independently generated with Python compressobj(level=9, wbits=15,
    // zdict=b"original shared data; "). RFC 1950 FDICT is set and the
    // dictionary identifier is 0x62500802. The 59 decoded bytes are
    // b"original shared data; original shared data; unknown trailer".
    let wrapped = [
        120, 249, 98, 80, 8, 2, 203, 39, 65, 180, 52, 47, 59, 47, 191, 60, 79, 161, 164, 40, 49,
        51, 39, 181, 8, 0, 150, 161, 22, 38,
    ];
    assert_eq!(wrapped[1] & 0x20, 0x20);
    assert_eq!(u16::from_be_bytes([wrapped[0], wrapped[1]]) % 31, 0);
    assert!(decode_archive(&single(1, 59, &wrapped)).is_err());
}

#[test]
fn decodes_extended_literal_only_lz4_sequence() {
    // A 525-byte literal run uses a high token nibble of 15, followed
    // by two 255 extension bytes and a mandatory terminating zero byte.
    let expected: Vec<u8> = (0..525).map(|i| (i * 13 + i / 11) as u8).collect();
    let mut encoded = vec![0xf0, 255, 255, 0];
    encoded.extend_from_slice(&expected);
    assert_eq!(
        decode_archive(&single(3, expected.len(), &encoded)).unwrap(),
        expected
    );
}

#[test]
fn decodes_known_dynamic_huffman_block() {
    // Python zlib level 9 encoding of bytes(i // 29 for i in range(512)).
    // Retain a fixed stream so future encoder decisions cannot change the
    // RFC 1951 BTYPE=2 dynamic-Huffman coverage of this witness.
    let wrapped = [
        120, 218, 125, 193, 135, 13, 128, 32, 0, 0, 48, 68, 5, 89, 130, 255, 63, 203, 1, 38, 109,
        67, 128, 67, 162, 156, 114, 201, 45, 73, 178, 60, 82, 164, 74, 147, 46, 67, 94, 153, 178,
        228, 251, 219, 212, 236, 16, 172,
    ];
    let raw = &wrapped[2..wrapped.len() - 4];
    assert_eq!((raw[0] >> 1) & 0b11, 2);
    let expected: Vec<u8> = (0..512).map(|i| (i / 29) as u8).collect();
    assert_eq!(
        decode_archive(&single(1, expected.len(), &wrapped)).unwrap(),
        expected
    );
    assert_eq!(
        decode_archive(&single(2, expected.len(), raw)).unwrap(),
        expected
    );
}

#[cfg(feature = "gpu-tests")]
#[test]
fn mixed_archive_stages_directly_to_uma_and_is_consumed_by_metal() {
    use xenora_metal::{APPLE_VM_PAGE_SIZE, NativeCompute};
    use xenora_streaming::staging::decode_archive_to_uma;

    let context = NativeCompute::new().expect("native Metal context");
    let (archive, expected) = mixed_archive();
    let staged = decode_archive_to_uma(&context, &archive).expect("decode into UMA");
    assert_eq!(staged.logical_bytes(), expected.len());
    assert_eq!(staged.host_address(), staged.metal_address());
    assert_eq!(staged.host_address() % APPLE_VM_PAGE_SIZE, 0);
    assert_eq!(staged.as_bytes(), expected.as_slice());

    // Sample each of the four independently encoded 1 MiB chunks through
    // the same Metal buffer. Every invocation touches one word from each
    // chunk, exercising stored, zlib, raw DEFLATE and raw LZ4 data.
    const WORDS: usize = 1024;
    const KERNEL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void sample_chunks(device const uint *source [[buffer(0)]],
                          device uint *destination [[buffer(1)]],
                          uint index [[thread_position_in_grid]]) {
    uint a = source[index];
    uint b = source[262144u + index];
    uint c = source[524288u + index];
    uint d = source[786432u + index];
    destination[index] = (a * 17u) ^ (b + 0x12345678u) ^ (c * 3u) ^ d;
}
"#;
    let mut output = context.allocate_uma_buffer(WORDS * 4).expect("GPU output");
    context
        .dispatch_uma_words(KERNEL, "sample_chunks", &staged, &mut output, WORDS)
        .expect("GPU consumes the staged archive");
    let read_word = |offset: usize| {
        u32::from_le_bytes(expected[offset..offset + 4].try_into().expect("four bytes"))
    };
    for (index, &actual) in output
        .as_u32_slice()
        .expect("output words")
        .iter()
        .enumerate()
    {
        let offset = index * 4;
        let a = read_word(offset);
        let b = read_word(MIB + offset);
        let c = read_word(2 * MIB + offset);
        let d = read_word(3 * MIB + offset);
        assert_eq!(
            actual,
            a.wrapping_mul(17) ^ b.wrapping_add(0x1234_5678) ^ c.wrapping_mul(3) ^ d,
            "word {index}"
        );
    }
}

#[cfg(feature = "gpu-tests")]
#[test]
fn uma_staging_preserves_an_odd_final_chunk_and_rejects_later_decode_failure() {
    use xenora_metal::NativeCompute;
    use xenora_streaming::DecodeError;
    use xenora_streaming::staging::{StagingError, decode_archive_to_uma};

    let context = NativeCompute::new().expect("native Metal context");
    let tail = [0, 255, 128, 42, 0, 9, 173];
    for (codec, payload) in [(1, zlib(&tail, 9)), (2, raw_deflate(&tail, 9))] {
        let mut archive = archive_header(2);
        chunk(&mut archive, 0, 4, b"last");
        chunk(&mut archive, codec, tail.len(), &payload);
        let staged = decode_archive_to_uma(&context, &archive).expect("odd decoded tail");
        assert_eq!(staged.logical_bytes(), 11);
        assert_eq!(staged.host_address(), staged.metal_address());
        assert_eq!(staged.as_bytes(), b"last\0\xff\x80*\0\x09\xad");

        // One decoded byte exceeds the declared length, first in the final
        // scratch buffer and then at the next chunk's logical byte guard.
        let mut final_overflow = archive_header(2);
        chunk(&mut final_overflow, 0, 4, b"last");
        chunk(&mut final_overflow, codec, tail.len() - 1, &payload);
        assert!(matches!(
            decode_archive_to_uma(&context, &final_overflow),
            Err(StagingError::Archive(DecodeError::InvalidChunkData {
                chunk: 1
            }))
        ));

        let mut next_guard = archive_header(2);
        chunk(&mut next_guard, codec, tail.len() - 1, &payload);
        chunk(&mut next_guard, 0, 4, b"last");
        assert!(matches!(
            decode_archive_to_uma(&context, &next_guard),
            Err(StagingError::Archive(DecodeError::InvalidChunkData {
                chunk: 0
            }))
        ));
    }

    // The entire frame remains well-formed, so this error occurs only when
    // the second payload's zlib checksum is validated.
    let mut corrupted = zlib(&tail, 9);
    let last = corrupted.len() - 1;
    corrupted[last] ^= 1;
    let mut invalid = archive_header(2);
    chunk(&mut invalid, 0, 4, b"last");
    chunk(&mut invalid, 1, tail.len(), &corrupted);
    assert!(matches!(
        decode_archive_to_uma(&context, &invalid),
        Err(StagingError::Archive(DecodeError::InvalidChunkData {
            chunk: 1
        }))
    ));
}
