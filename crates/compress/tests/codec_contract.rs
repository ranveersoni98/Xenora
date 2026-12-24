// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_compress::cab;
use xenora_compress::crc32::{cfdata_block_checksum, crc32, crc32_update};
use xenora_compress::lzms;
use xenora_compress::mszip;
use xenora_compress::xpress;
use xenora_compress::xpress_huff;
use xenora_compress::{
    Algorithm, BUFFER_HEADER_SIZE, BUFFER_MAGIC, CompressError, compress_buffer, decompress_buffer,
    decompress_raw,
};

fn deterministic_input(len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < len {
        out.extend_from_slice(b"abcabcxyzxyz-deterministic-");
        out.push((out.len() * 37) as u8);
    }
    out.truncate(len);
    out
}

#[test]
fn buffer_mode_round_trips_every_advertised_algorithm() {
    let input = deterministic_input(4096);
    for algorithm in [
        Algorithm::Mszip,
        Algorithm::Xpress,
        Algorithm::XpressHuff,
        Algorithm::Lzms,
    ] {
        let encoded = compress_buffer(algorithm, &input).unwrap();
        assert_eq!(
            decompress_buffer(algorithm, &encoded, input.len()).unwrap(),
            input,
            "{algorithm:?}"
        );
    }
}

/// Build a buffer-mode header for a payload made of independently compressed
/// chunks of at most `chunk_size` bytes each.
fn buffer_header(algorithm: Algorithm, final_size: usize, chunk_size: usize) -> Vec<u8> {
    let mut header = Vec::with_capacity(BUFFER_HEADER_SIZE);
    header.extend_from_slice(&BUFFER_MAGIC);
    header.extend_from_slice(&(BUFFER_HEADER_SIZE as u16).to_le_bytes());
    header.push(0); // checksum patched below
    header.push(algorithm.raw() as u8);
    header.extend_from_slice(&(final_size as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(chunk_size as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    let mut crc = crc32(&header[..6]);
    crc = crc32_update(crc, &header[7..]);
    header[6] = (crc & 0xff) as u8;
    header
}

#[test]
fn buffer_mode_multi_chunk_lzms_matches_plaintext_and_truncates_the_same() {
    let chunk_size = 512usize;
    let input = deterministic_input(chunk_size * 4);
    let mut encoded = buffer_header(Algorithm::Lzms, input.len(), chunk_size);
    let mut blocks = Vec::new();
    for part in input.chunks(chunk_size) {
        let block = lzms::compress(part).unwrap();
        encoded.extend_from_slice(&(block.len() as u32).to_le_bytes());
        encoded.extend_from_slice(&block);
        blocks.push(block);
    }
    assert_eq!(blocks.len(), 4, "payload must span several chunks");
    assert!(
        blocks.iter().any(|block| block.len() != chunk_size),
        "at least one chunk must exercise the decoder, not the stored path"
    );

    // The multi-chunk container decodes to exactly the original bytes. The
    // per-chunk reference is the algorithm's own one-shot decoder.
    let expected: Vec<u8> = blocks
        .iter()
        .flat_map(|block| lzms::decompress(block, chunk_size).unwrap())
        .collect();
    assert_eq!(expected, input);
    assert_eq!(
        decompress_buffer(Algorithm::Lzms, &encoded, input.len()).unwrap(),
        input
    );

    // Dropping the last byte leaves the final chunk's size field intact but
    // its data short: the error must stay the Truncated mapping the old
    // fresh-Vec path produced.
    let truncated = &encoded[..encoded.len() - 1];
    assert_eq!(
        decompress_buffer(Algorithm::Lzms, truncated, input.len()),
        Err(CompressError::Truncated)
    );
}

#[test]
fn mszip_decodes_independent_python_zlib_fixed_vector() {
    // `zlib.compressobj(9, DEFLATE, -15)` over b"abc" produces this raw RFC
    // 1951 stream; the bytes are stable across zlib versions for this input.
    let encoded = [0x4b, 0x4c, 0x4a, 0x06, 0x00];
    let (plain, _) = mszip::inflate(&encoded, 3, b"").unwrap();
    assert_eq!(plain, b"abc");
}

#[test]
fn truncation_and_corruption_never_panic() {
    let input = deterministic_input(1024);
    let xpress_encoded = xpress::compress(&input).unwrap();
    let huff_encoded = xpress_huff::compress(&input).unwrap();
    let mszip_encoded = mszip::compress(&input).unwrap();
    for len in 0..xpress_encoded.len().min(512) {
        let _ = xpress::decompress(&xpress_encoded[..len], input.len());
    }
    for len in 0..huff_encoded.len().min(512) {
        let _ = xpress_huff::decompress(&huff_encoded[..len], input.len());
    }
    for len in 0..mszip_encoded.len().min(512) {
        let _ = mszip::decompress(&mszip_encoded[..len], input.len(), b"");
    }
    let mut lzms_input = Vec::new();
    for _ in 0..100 {
        lzms_input.extend_from_slice(b"abcabcabcxyzxyzxyz");
    }
    let lzms_encoded = lzms::compress(&lzms_input).unwrap();
    for len in 0..lzms_encoded.len() {
        let _ = lzms::decompress(&lzms_encoded[..len], lzms_input.len());
    }
    for index in [0, 1, 2, 3, 6, 7, 8, 23, 24] {
        for algorithm in [Algorithm::Xpress, Algorithm::Mszip] {
            let mut corrupted = compress_buffer(algorithm, &input).unwrap();
            if index < corrupted.len() {
                corrupted[index] ^= 0x5a;
            }
            let _ = decompress_buffer(algorithm, &corrupted, input.len());
        }
    }
}

#[test]
fn uncompressed_cabinet_extracts_two_files() {
    let first = b"first\n";
    let second = b"second-payload\n";
    let payload = [first.as_slice(), second.as_slice()].concat();
    let names = [b"one.txt\0".as_slice(), b"two.txt\0".as_slice()];
    let files_offset = 36 + 8;
    let data_offset = files_offset + (16 + names[0].len()) + (16 + names[1].len());
    let total = data_offset + 8 + payload.len();
    let mut archive = Vec::new();
    archive.extend_from_slice(b"MSCF\0\0\0\0");
    archive.extend_from_slice(&(total as u32).to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&(files_offset as u32).to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&[3, 1]);
    archive.extend_from_slice(&1u16.to_le_bytes());
    archive.extend_from_slice(&2u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0x5150u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&(data_offset as u32).to_le_bytes());
    archive.extend_from_slice(&1u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    for (name, data, offset) in [
        (names[0], first.as_slice(), 0usize),
        (names[1], second.as_slice(), first.len()),
    ] {
        archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(offset as u32).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0x211eu16.to_le_bytes());
        archive.extend_from_slice(&0x6d42u16.to_le_bytes());
        archive.extend_from_slice(&0x20u16.to_le_bytes());
        archive.extend_from_slice(name);
    }
    archive.extend_from_slice(
        &cfdata_block_checksum(payload.len() as u16, payload.len() as u16, &payload).to_le_bytes(),
    );
    archive.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    archive.extend_from_slice(&payload);
    assert_eq!(archive.len(), total);

    let parsed = cab::parse(&archive).unwrap();
    assert_eq!(parsed.files.len(), 2);
    assert_eq!(parsed.extract("one.txt").unwrap(), first);
    assert_eq!(parsed.extract("two.txt").unwrap(), second);

    let mut corrupted = archive.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 1;
    assert!(cab::parse(&corrupted).is_err());
}

#[test]
fn lzms_compressed_block_round_trips() {
    let mut input = Vec::new();
    for _ in 0..200 {
        input.extend_from_slice(b"abcabcabcxyzxyzxyz");
    }
    let encoded = lzms::compress(&input).unwrap();
    assert!(encoded.len() < input.len());
    assert_ne!(encoded, input);
    assert_eq!(lzms::decompress(&encoded, input.len()).unwrap(), input);
}

fn append_cffile(archive: &mut Vec<u8>, name: &[u8], size: usize, offset: usize) {
    archive.extend_from_slice(&(size as u32).to_le_bytes());
    archive.extend_from_slice(&(offset as u32).to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0x211eu16.to_le_bytes());
    archive.extend_from_slice(&0x6d42u16.to_le_bytes());
    archive.extend_from_slice(&0x20u16.to_le_bytes());
    archive.extend_from_slice(name);
    archive.push(0);
}

fn cabinet_header(
    total: usize,
    files_offset: usize,
    folder_count: u16,
    file_count: u16,
) -> Vec<u8> {
    let mut archive = Vec::new();
    archive.extend_from_slice(b"MSCF\0\0\0\0");
    archive.extend_from_slice(&(total as u32).to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&(files_offset as u32).to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&[3, 1]);
    archive.extend_from_slice(&folder_count.to_le_bytes());
    archive.extend_from_slice(&file_count.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0x5150u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive
}

#[test]
fn mszip_decodes_independent_multiblock_zlib_dictionary_chain() {
    // Python/zlib independently compressed three raw-DEFLATE blocks of the
    // repeating byte pattern 0,1,...,255. Blocks two and three were compressed
    // with all preceding plaintext as zdict; zlib itself uses the last 32 KiB
    // as the deflate window. This catches accidental loss of sliding history.
    let first = "edcf874208000040c1526820a1411a84a29422251a3293b434901295910889541ac86c50149576329a76146959953253f68eb2a2ad7cc8bb3f3801c13e42c27dfbf5171115131f307090c460c92143874949cbc80e1f2137525e415169d468e53163c7a9a88e9fa0a63e5143739296f6e4293a5375f5a6e94f9f616068643cd364d6ec3973e7cd375d60b6d07c9185a595b5cd625b3b7b87254b97392e77725ee1b27295ab9bfbea356bd779acf7dcb0d16bd3e62dde5b7db66df7dde1e71fb03330283864d7ee3da17bf7ed3f70f050587844e4e12351d1478fc5c41e3f11179f703231293925352d3de354e6e93367cf6565e7e4e6e59fbf70f1d2e52b570bae5d2f2cba71b3f85649695979c5ed3b77efddafacaa7e5053fbf0d1e3274f9fd53daf6f78f1f2d5eb376fdfbdfff0f1d3e72f8d5fbf35357ffff1f3d7ef963f7f5bdbda3b3abbbafff508f0e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffefcf9f3e7cf9f3f7ffeffffbd";
    let second = "edcf8100000000c3207fe9ef226590bfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfff3a";
    let third = "edcfb100000000c0207feb49ec2c83fcfdfdfdfdfdfdfdfdfdfdfdfdfdfdfdfddf7f";
    fn hexbytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }
    let mut compressed = Vec::new();
    for part in [first, second, third] {
        compressed.extend_from_slice(b"CK");
        compressed.extend_from_slice(&hexbytes(part));
    }
    let expected: Vec<u8> = (0..70_000).map(|index| (index % 256) as u8).collect();
    assert_eq!(
        mszip::decompress(&compressed, expected.len(), b"").unwrap(),
        expected
    );
}

#[test]
fn mszip_cabinet_uses_independent_zlib_streams_and_sliding_dictionary() {
    // Independent Python/zlib oracle:
    // first plaintext is (b"abcabcabcabc" * 100)[:1200], compressed with a
    // raw DEFLATE stream; second plaintext is (b"abcabcabcabc" * 50)+b"tail",
    // compressed with the first plaintext as zdict. Both are prefixed by the
    // MSZIP "CK" signature as MS-CAB requires.
    let first_plain = b"abcabcabcabc".repeat(100)[..1200].to_vec();
    let second_plain = [b"abcabcabcabc".repeat(50), b"tail".to_vec()].concat();
    let first_payload = [
        0x43, 0x4b, 0x4b, 0x4c, 0x4a, 0x4e, 0x1c, 0x45, 0xa3, 0x68, 0x14, 0x8d, 0xa2, 0xa1, 0x80,
        0x00,
    ];
    let second_payload = [
        0x43, 0x4b, 0x1b, 0x45, 0xa3, 0x88, 0x16, 0xa8, 0x24, 0x31, 0x33, 0x07, 0x00,
    ];
    assert_eq!(
        mszip::decompress(&first_payload, first_plain.len(), b"").unwrap(),
        first_plain
    );
    assert_eq!(
        mszip::decompress(&second_payload, second_plain.len(), &first_plain).unwrap(),
        second_plain
    );

    let files_offset = 36 + 8;
    let names = [b"first.bin".as_slice(), b"second.bin".as_slice()];
    let data_offset = files_offset + (16 + names[0].len() + 1) + (16 + names[1].len() + 1);
    let blocks_len = (8 + first_payload.len()) + (8 + second_payload.len());
    let total = data_offset + blocks_len;
    let mut archive = cabinet_header(total, files_offset, 1, 2);
    archive.extend_from_slice(&(data_offset as u32).to_le_bytes());
    archive.extend_from_slice(&2u16.to_le_bytes());
    archive.extend_from_slice(&1u16.to_le_bytes()); // MSZIP
    append_cffile(&mut archive, names[0], first_plain.len(), 0);
    append_cffile(
        &mut archive,
        names[1],
        second_plain.len(),
        first_plain.len(),
    );
    assert_eq!(archive.len(), data_offset);
    // Checksums are the independently calculated MS-CAB XOR checksums for
    // these exact oracle payloads, not values produced by the Rust implementation.
    archive.extend_from_slice(&0x8073cc18u32.to_le_bytes());
    archive.extend_from_slice(&(first_payload.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(first_plain.len() as u16).to_le_bytes());
    archive.extend_from_slice(&first_payload);
    archive.extend_from_slice(&0xe862f2c9u32.to_le_bytes());
    archive.extend_from_slice(&(second_payload.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(second_plain.len() as u16).to_le_bytes());
    archive.extend_from_slice(&second_payload);
    assert_eq!(archive.len(), total);

    let parsed = cab::parse(&archive).unwrap();
    assert_eq!(parsed.extract("first.bin").unwrap(), first_plain);
    assert_eq!(parsed.extract("second.bin").unwrap(), second_plain);
}

#[test]
fn raw_stored_representations_round_trip() {
    let input = deterministic_input(300);
    for algorithm in [
        Algorithm::Mszip,
        Algorithm::Xpress,
        Algorithm::XpressHuff,
        Algorithm::Lzms,
    ] {
        assert_eq!(
            decompress_raw(algorithm, &input, input.len(), b"").unwrap(),
            input
        );
    }
}
