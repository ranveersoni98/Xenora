// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_compress::zstd::{ZstdError, decode_bounded, decode_with_dictionary_bounded};

fn vector(name: &str) -> (Vec<u8>, Vec<u8>) {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/");
    let compressed = std::fs::read(format!("{root}{name}.zst")).unwrap();
    let plain = std::fs::read(format!("{root}{name}.plain")).unwrap();
    (compressed, plain)
}

fn round_trip(name: &str) {
    let (compressed, plain) = vector(name);
    let decoded = match decode_bounded(&compressed, plain.len()) {
        Ok(value) => value,
        Err(error) => panic!("vector {name}: {error:?}"),
    };
    assert_eq!(decoded, plain, "vector {name}");
}

#[test]
fn reference_cli_vectors() {
    for name in [
        "empty",
        "small",
        "medium",
        "large",
        "randomish",
        "repeatcoverage",
    ] {
        round_trip(name);
    }
}

#[test]
fn vector_randomish() {
    round_trip("randomish");
}
#[test]
fn vector_large() {
    round_trip("large");
}
#[test]
fn vector_medium() {
    round_trip("medium");
}

#[test]
fn vector_huffman1() {
    round_trip("huffman1");
}
#[test]
fn vector_huffman4() {
    round_trip("huffman4");
}
#[test]
fn vector_huffmanwide() {
    round_trip("huffmanwide");
}

#[test]
fn vector_huffmandirect() {
    round_trip("huffmandirect");
}
#[test]
fn vector_treeless_multiblock() {
    round_trip("treeless");
}

#[test]
fn formatted_dictionary_vector() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/");
    let compressed = std::fs::read(format!("{root}dict.zst")).unwrap();
    let plain = std::fs::read(format!("{root}dict.plain")).unwrap();
    let dictionary = std::fs::read(format!("{root}formatted.dict")).unwrap();
    assert_eq!(
        decode_with_dictionary_bounded(&compressed, plain.len(), &dictionary).unwrap(),
        plain
    );
    assert_eq!(
        decode_bounded(&compressed, plain.len()),
        Err(ZstdError::DictionaryMismatch)
    );
}

#[test]
fn raw_dictionary_vector() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/");
    let compressed = std::fs::read(format!("{root}rawdict.zst")).unwrap();
    let plain = std::fs::read(format!("{root}rawdict.plain")).unwrap();
    let dictionary = std::fs::read(format!("{root}raw.dict")).unwrap();
    assert_eq!(
        decode_with_dictionary_bounded(&compressed, plain.len(), &dictionary).unwrap(),
        plain
    );
}

#[test]
fn checksum_mutation_is_rejected() {
    let (mut compressed, plain) = vector("small");
    let last = compressed.len() - 1;
    compressed[last] ^= 1;
    assert_eq!(
        decode_bounded(&compressed, plain.len()),
        Err(ZstdError::ChecksumMismatch)
    );
}

#[test]
fn deterministic_malformed_inputs_do_not_panic() {
    let (compressed, _) = vector("medium");
    let mut state = 0x1234_5678u32;
    for end in 0..compressed.len() {
        let _ = decode_bounded(&compressed[..end], 64 * 1024);
    }
    for _ in 0..1024usize {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let len = 4 + (state as usize % 124);
        let mut random = Vec::with_capacity(len);
        random.extend_from_slice(&0xfd2f_b528u32.to_le_bytes());
        while random.len() < len {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            random.push((state >> 24) as u8);
        }
        let _ = decode_bounded(&random, 64 * 1024);
    }
    for index in 0..16384usize {
        let mut mutated = compressed.clone();
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let byte = (state >> 24) as usize;
        if index % 3 == 0 {
            let at = byte % mutated.len();
            mutated[at] ^= 1 << (byte % 8);
        } else if index % 3 == 1 {
            mutated.truncate(byte % mutated.len());
        } else {
            mutated.push(byte as u8);
        }
        let _ = decode_bounded(&mutated, 64 * 1024);
    }
}
