// SPDX-License-Identifier: GPL-3.0-or-later

//! PE-bound checks for incremental CNG hashing. Digest expectations are
//! independent FIPS/RFC known-answer vectors, not values produced by Xenora.

mod support;

use support::{Guest, SCRATCH};

const BCRYPT: &str = "bcrypt.dll";
const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (BCRYPT, "BCryptOpenAlgorithmProvider"),
    (BCRYPT, "BCryptCreateHash"),
    (BCRYPT, "BCryptHash"),
    (BCRYPT, "BCryptDuplicateHash"),
    (BCRYPT, "BCryptHashData"),
    (BCRYPT, "BCryptFinishHash"),
    (BCRYPT, "BCryptDestroyHash"),
    (BCRYPT, "BCryptGetProperty"),
    (BCRYPT, "BCryptCloseAlgorithmProvider"),
    (KERNEL32, "SetLastError"),
    (KERNEL32, "GetLastError"),
];

const STATUS_SUCCESS: u64 = 0;
const STATUS_INVALID_HANDLE: u64 = 0xC000_0008;
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
const STATUS_BUFFER_TOO_SMALL: u64 = 0xC000_0023;
const STATUS_NOT_SUPPORTED: u64 = 0xC000_00BB;
const BCRYPT_HASH_REUSABLE_FLAG: u64 = 0x20;
const BCRYPT_ALG_HANDLE_HMAC_FLAG: u64 = 0x8;

const ALG_NAME: u64 = SCRATCH + 0x20;
const PROPERTY: u64 = SCRATCH + 0x60;
const HANDLE_OUT: u64 = SCRATCH + 0x100;
const HASH_OUT: u64 = SCRATCH + 0x108;
const RESULT_LEN: u64 = SCRATCH + 0x110;
const INPUT: u64 = SCRATCH + 0x140;
const OUTPUT: u64 = SCRATCH + 0x180;
const OBJECT: u64 = SCRATCH + 0x200;

fn wide(guest: &mut Guest, address: u64, text: &str) {
    let bytes: Vec<_> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(address, &bytes).unwrap();
}

fn open(guest: &mut Guest, algorithm: &str, flags: u64) -> u64 {
    wide(guest, ALG_NAME, algorithm);
    assert_eq!(
        guest.call(
            "BCryptOpenAlgorithmProvider",
            &[HANDLE_OUT, ALG_NAME, 0, flags]
        ),
        STATUS_SUCCESS
    );
    guest.u64_at(HANDLE_OUT)
}

fn read(guest: &Guest, address: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    guest.memory.read_bytes(address, &mut bytes).unwrap();
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn property_len(guest: &mut Guest, object: u64, name: &str, output: u64, size: u32) -> u64 {
    wide(guest, PROPERTY, name);
    guest.call(
        "BCryptGetProperty",
        &[object, PROPERTY, output, u64::from(size), RESULT_LEN, 0],
    )
}

#[test]
fn bcrypt_sha256_incremental_hash_matches_known_answer_and_lifetime_rules() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let provider = open(&mut guest, "SHA256", 0);
    assert_eq!(
        property_len(&mut guest, provider, "HashDigestLength", 0, 0),
        STATUS_SUCCESS
    );
    assert_eq!(guest.u32_at(RESULT_LEN), 4);
    assert_eq!(
        property_len(&mut guest, provider, "HashDigestLength", OUTPUT, 0),
        STATUS_BUFFER_TOO_SMALL
    );
    assert_eq!(guest.u32_at(RESULT_LEN), 4);
    assert_eq!(
        property_len(&mut guest, provider, "HashDigestLength", OUTPUT, 4),
        STATUS_SUCCESS
    );
    assert_eq!(guest.u32_at(OUTPUT), 32);
    assert_eq!(
        property_len(&mut guest, provider, "HashBlockLength", OUTPUT, 4),
        STATUS_SUCCESS
    );
    assert_eq!(guest.u32_at(OUTPUT), 64);
    assert_eq!(
        property_len(&mut guest, provider, "ObjectLength", OUTPUT, 4),
        STATUS_SUCCESS
    );
    assert_eq!(guest.u32_at(OUTPUT), 128);

    assert_eq!(
        guest.call("BCryptCreateHash", &[provider, HASH_OUT, 0, 0, 0, 0, 0]),
        STATUS_SUCCESS
    );
    let hash = guest.u64_at(HASH_OUT);
    assert_ne!(hash, 0);
    guest.memory.write_bytes(INPUT, b"abc").unwrap();
    assert_eq!(
        guest.call("BCryptHashData", &[hash, INPUT, 1, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptHashData", &[hash, INPUT + 1, 2, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[hash, OUTPUT, 31, 0]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[hash, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        guest.call("BCryptHashData", &[hash, INPUT, 1, 0]),
        STATUS_INVALID_HANDLE
    );
    assert_eq!(guest.call("BCryptDestroyHash", &[hash]), STATUS_SUCCESS);
    assert_eq!(
        guest.call("BCryptDestroyHash", &[hash]),
        STATUS_INVALID_HANDLE
    );
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );
}

#[test]
fn bcrypt_md5_sha1_and_reusable_sha256_known_answers() {
    let mut guest = Guest::new(IMPORTS, &[]);
    for (algorithm, input, expected, length) in [
        ("MD5", &b""[..], "d41d8cd98f00b204e9800998ecf8427e", 16),
        (
            "SHA1",
            &b"abc"[..],
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            20,
        ),
    ] {
        let provider = open(&mut guest, algorithm, 0);
        assert_eq!(
            guest.call("BCryptCreateHash", &[provider, HASH_OUT, 0, 0, 0, 0, 0]),
            STATUS_SUCCESS
        );
        let hash = guest.u64_at(HASH_OUT);
        guest.memory.write_bytes(INPUT, input).unwrap();
        assert_eq!(
            guest.call("BCryptHashData", &[hash, INPUT, input.len() as u64, 0]),
            STATUS_SUCCESS
        );
        assert_eq!(
            guest.call("BCryptFinishHash", &[hash, OUTPUT, length, 0]),
            STATUS_SUCCESS
        );
        assert_eq!(hex(&read(&guest, OUTPUT, length as usize)), expected);
        assert_eq!(guest.call("BCryptDestroyHash", &[hash]), STATUS_SUCCESS);
        assert_eq!(
            guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
            STATUS_SUCCESS
        );
    }

    let provider = open(&mut guest, "SHA256", BCRYPT_HASH_REUSABLE_FLAG);
    assert_eq!(
        guest.call("BCryptCreateHash", &[provider, HASH_OUT, 0, 0, 0, 0, 0]),
        STATUS_SUCCESS
    );
    let hash = guest.u64_at(HASH_OUT);
    assert_eq!(
        guest.call("BCryptFinishHash", &[hash, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    guest.memory.write_bytes(INPUT, b"x").unwrap();
    assert_eq!(
        guest.call("BCryptHashData", &[hash, INPUT, 1, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[hash, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881"
    );
    assert_eq!(guest.call("BCryptDestroyHash", &[hash]), STATUS_SUCCESS);
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );
}

#[test]
fn bcrypt_hash_one_shot_matches_known_answers_and_validates_output() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.memory.write_bytes(INPUT, b"abc").unwrap();

    let provider = open(&mut guest, "SHA256", 0);
    assert_eq!(
        guest.call("BCryptHash", &[provider, 0, 0, INPUT, 3, OUTPUT, 32]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        guest.call("BCryptHash", &[provider, 0, 0, INPUT, 3, OUTPUT, 31]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptHash", &[provider, INPUT, 1, INPUT, 3, OUTPUT, 32]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptHash", &[provider, 0, 0, 0, 1, OUTPUT, 32]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );

    guest.memory.write_bytes(INPUT, &[0x0b; 20]).unwrap();
    guest.memory.write_bytes(INPUT + 0x20, b"Hi There").unwrap();
    let provider = open(&mut guest, "SHA256", BCRYPT_ALG_HANDLE_HMAC_FLAG);
    assert_eq!(
        guest.call(
            "BCryptHash",
            &[provider, INPUT, 20, INPUT + 0x20, 8, OUTPUT, 32]
        ),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );
}

#[test]
fn bcrypt_hmac_sha256_sha1_and_reuse_match_rfc4231() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.memory.write_bytes(INPUT, &[0x0b; 20]).unwrap();

    for (algorithm, length, expected) in [
        (
            "SHA256",
            32u64,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        ("SHA1", 20u64, "b617318655057264e28bc0b6fb378c8ef146be00"),
    ] {
        guest.memory.write_bytes(INPUT + 0x40, b"Hi There").unwrap();
        let provider = open(&mut guest, algorithm, BCRYPT_ALG_HANDLE_HMAC_FLAG);
        assert_eq!(
            guest.call(
                "BCryptCreateHash",
                &[provider, HASH_OUT, 0, 0, INPUT, 20, 0]
            ),
            STATUS_SUCCESS
        );
        let hash = guest.u64_at(HASH_OUT);
        assert_eq!(
            guest.call("BCryptHashData", &[hash, INPUT + 0x40, 8, 0]),
            STATUS_SUCCESS
        );
        assert_eq!(
            guest.call("BCryptFinishHash", &[hash, OUTPUT, length, 0]),
            STATUS_SUCCESS
        );
        assert_eq!(hex(&read(&guest, OUTPUT, length as usize)), expected);
        assert_eq!(guest.call("BCryptDestroyHash", &[hash]), STATUS_SUCCESS);
        assert_eq!(
            guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
            STATUS_SUCCESS
        );
    }

    // A reusable HMAC object resets to the original keyed state rather than
    // degrading into an unkeyed digest after completion.
    let provider = open(
        &mut guest,
        "SHA256",
        BCRYPT_ALG_HANDLE_HMAC_FLAG | BCRYPT_HASH_REUSABLE_FLAG,
    );
    assert_eq!(
        guest.call(
            "BCryptCreateHash",
            &[provider, HASH_OUT, 0, 0, INPUT, 20, 0]
        ),
        STATUS_SUCCESS
    );
    let hash = guest.u64_at(HASH_OUT);
    guest.memory.write_bytes(INPUT + 0x40, b"Hi There").unwrap();
    assert_eq!(
        guest.call("BCryptHashData", &[hash, INPUT + 0x40, 8, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[hash, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[hash, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "999a901219f032cd497cadb5e6051e97b6a29ab297bd6ae722bd6062a2f59542"
    );
    assert_eq!(guest.call("BCryptDestroyHash", &[hash]), STATUS_SUCCESS);
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );

    // Keys remain invalid for unkeyed hash providers.
    let provider = open(&mut guest, "SHA256", 0);
    assert_eq!(
        guest.call(
            "BCryptCreateHash",
            &[provider, HASH_OUT, 0, 0, INPUT, 20, 0]
        ),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );
}

#[test]
fn bcrypt_duplicate_hash_diverges_independently() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let provider = open(&mut guest, "SHA256", 0);
    assert_eq!(
        guest.call("BCryptCreateHash", &[provider, HASH_OUT, 0, 0, 0, 0, 0]),
        STATUS_SUCCESS
    );
    let original = guest.u64_at(HASH_OUT);
    guest.memory.write_bytes(INPUT, b"abc").unwrap();
    assert_eq!(
        guest.call("BCryptHashData", &[original, INPUT, 3, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptDuplicateHash", &[original, HASH_OUT, OBJECT, 128, 0]),
        STATUS_SUCCESS
    );
    let duplicate = guest.u64_at(HASH_OUT);
    assert_ne!(duplicate, original);
    assert_ne!(read(&guest, OBJECT, 8), [0; 8].to_vec());

    guest.memory.write_bytes(INPUT + 8, b"d").unwrap();
    guest.memory.write_bytes(INPUT + 16, b"e").unwrap();
    assert_eq!(
        guest.call("BCryptHashData", &[original, INPUT + 8, 1, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptHashData", &[duplicate, INPUT + 16, 1, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[original, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "88d4266fd4e6338d13b845fcf289579d209c897823b9217da3e161936f031589"
    );
    assert_eq!(
        guest.call("BCryptFinishHash", &[duplicate, OUTPUT, 32, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        hex(&read(&guest, OUTPUT, 32)),
        "84e73dc50f2be9000ab2a87f8026c1f45e1fec954af502e9904031645b190d4f"
    );
    assert_eq!(
        guest.call("BCryptDuplicateHash", &[0xdead, HASH_OUT, 0, 0, 0]),
        STATUS_INVALID_HANDLE
    );
    assert_eq!(
        guest.call("BCryptDuplicateHash", &[original, HASH_OUT, 0, 0, 1]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(guest.call("BCryptDestroyHash", &[original]), STATUS_SUCCESS);
    assert_eq!(
        guest.call("BCryptDestroyHash", &[duplicate]),
        STATUS_SUCCESS
    );
    assert_eq!(read(&guest, OBJECT, 16), [0; 16].to_vec());
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );
}

#[test]
fn bcrypt_hash_validates_arguments_and_scrubs_caller_object_memory() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let provider = open(&mut guest, "SHA256", 0);
    guest.memory.write_bytes(OBJECT, &[0xA5; 128]).unwrap();
    assert_eq!(
        guest.call(
            "BCryptCreateHash",
            &[provider, HASH_OUT, OBJECT, 128, 0, 0, 0]
        ),
        STATUS_SUCCESS
    );
    let hash = guest.u64_at(HASH_OUT);
    assert_ne!(read(&guest, OBJECT, 16), [0xA5; 16].to_vec());
    assert_eq!(
        guest.call("BCryptHashData", &[hash, 0, 1, 0]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptHashData", &[hash, INPUT, 1, 1]),
        STATUS_INVALID_PARAMETER
    );
    wide(&mut guest, PROPERTY, "NoSuchProperty");
    assert_eq!(
        guest.call(
            "BCryptGetProperty",
            &[hash, PROPERTY, OUTPUT, 4, RESULT_LEN, 0]
        ),
        STATUS_NOT_SUPPORTED
    );
    wide(&mut guest, PROPERTY, "HashDigestLength");
    assert_eq!(
        guest.call(
            "BCryptGetProperty",
            &[0xdead_beef, PROPERTY, OUTPUT, 4, RESULT_LEN, 0]
        ),
        STATUS_INVALID_HANDLE
    );
    assert_eq!(guest.call("BCryptDestroyHash", &[hash]), STATUS_SUCCESS);
    assert_eq!(read(&guest, OBJECT, 128), vec![0; 128]);
    assert_eq!(
        guest.call(
            "BCryptCreateHash",
            &[provider, HASH_OUT, OBJECT, 127, 0, 0, 0]
        ),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(guest.u64_at(HASH_OUT), 0);
    assert_eq!(
        guest.call("BCryptCreateHash", &[provider, HASH_OUT, 0, 0, INPUT, 1, 0]),
        STATUS_INVALID_PARAMETER
    );
    assert_eq!(
        guest.call("BCryptCloseAlgorithmProvider", &[provider, 0]),
        STATUS_SUCCESS
    );
    assert_eq!(
        guest.call("BCryptCreateHash", &[provider, HASH_OUT, 0, 0, 0, 0, 0]),
        STATUS_INVALID_HANDLE
    );
}
