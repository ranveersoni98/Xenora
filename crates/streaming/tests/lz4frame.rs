// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent LZ4 frame vectors produced by the reference `lz4` command-line
//! implementation (version 1.11.1) from a deterministic test input. The input
//! is recreated arithmetically below, so the compressed bytes never provide
//! their own expected plaintext. The vectors are embedded because tests must
//! not require an lz4 executable on the host.

use xenora_streaming::lz4frame::{Lz4FrameError, decode_lz4_frame};

fn unhex(parts: &[&str]) -> Vec<u8> {
    let text = parts.concat();
    assert_eq!(text.len() % 2, 0);
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).expect("hex vector"))
        .collect()
}

fn expected_payload() -> Vec<u8> {
    (0..100 * 1024)
        .map(|index| ((index % 251) ^ ((index / 251) % 7)) as u8)
        .collect()
}

const INDEPENDENT_BLOCKS_FRAME: &[&str] = &[
    "04224d187c4000900100000000004e9e070000f0ffffffe0000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2021222324252627",
    "28292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f6061626364656667",
    "68696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4a5a6a7",
    "a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7",
    "e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fa010003020504070609080b0a0d0c0f0e111013121514171619181b1a1d1c1f1e212023222524272629282b2a2d",
    "2c2f2e313033323534373639383b3a3d3c3f3e414043424544474649484b4a4d4c4f4e515053525554575659585b5a5d5c5f5e616063626564676669686b6a6d",
    "6c6f6e717073727574777679787b7a7d7c7f7e818083828584878689888b8a8d8c8f8e919093929594979699989b9a9d9c9f9ea1a0a3a2a5a4a7a6a9a8abaaad",
    "acafaeb1b0b3b2b5b4b7b6b9b8bbbabdbcbfbec1c0c3c2c5c4c7c6c9c8cbcacdcccfced1d0d3d2d5d4d7d6d9d8dbdadddcdfdee1e0e3e2e5e4e7e6e9e8ebeaed",
    "ecefeef1f0f3f2f5f4f7f6f9f8fb02030001060704050a0b08090e0f0c0d12131011161714151a1b18191e1f1c1d22232021262724252a2b28292e2f2c2d3233",
    "3031363734353a3b38393e3f3c3d42434041464744454a4b48494e4f4c4d52535051565754555a5b58595e5f5c5d62636061666764656a6b68696e6f6c6d7273",
    "7071767774757a7b78797e7f7c7d82838081868784858a8b88898e8f8c8d92939091969794959a9b98999e9f9c9da2a3a0a1a6a7a4a5aaaba8a9aeafacadb2b3",
    "b0b1b6b7b4b5babbb8b9bebfbcbdc2c3c0c1c6c7c4c5cacbc8c9cecfcccdd2d3d0d1d6d7d4d5dadbd8d9dedfdcdde2e3e0e1e6e7e4e5eaebe8e9eeefecedf2f3",
    "f0f1f6f7f4f5fafbf803020100070605040b0a09080f0e0d0c13121110171615141b1a19181f1e1d1c23222120272625242b2a29282f2e2d2c33323130373635",
    "343b3a39383f3e3d3c43424140474645444b4a49484f4e4d4c53525150575655545b5a59585f5e5d5c63626160676665646b6a69686f6e6d6c73727170777675",
    "747b7a79787f7e7d7c83828180878685848b8a89888f8e8d8c93929190979695949b9a99989f9e9d9ca3a2a1a0a7a6a5a4abaaa9a8afaeadacb3b2b1b0b7b6b5",
    "b4bbbab9b8bfbebdbcc3c2c1c0c7c6c5c4cbcac9c8cfcecdccd3d2d1d0d7d6d5d4dbdad9d8dfdedddce3e2e1e0e7e6e5e4ebeae9e8efeeedecf3f2f1f0f7f6f5",
    "f4fbfaf9e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300",
    "e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f0",
    "0300e80300f00300e80300f00300e80300f00340c4c5c6c7f00340cccdcecff00300e803f001d0d1d2d3dcdddedfd8d9dadbe4e5e6e7f00300e803f004e8e9ea",
    "ebf4f5f6f7f0f1f2f3fcfdfe05040706f00300e803f00109080b0a15141716111013121d1c1f1ef00300e803f001212023222d2c2f2e29282b2a35343736f003",
    "00e803f00139383b3a45444746414043424d4c4f4ef00300e803f001515053525d5c5f5e59585b5a65646766f00300e803f00169686b6a75747776717073727d",
    "7c7f7ef00300e803f0bc818083828d8c8f8e89888b8a95949796919093929d9c9f9e99989b9aa5a4a7a6a1a0a3a2adacafaea9a8abaab5b4b7b6b1b0b3b2bdbc",
    "bfbeb9b8bbbac5c4c7c6c1c0c3c2cdcccfcec9c8cbcad5d4d7d6d1d0d3d2dddcdfded9d8dbdae5e4e7e6e1e0e3e2edecefeee9e8ebeaf5f4f7f6f1f0f3f2fdfc",
    "ff06070405020300010e0f0c0d0a0b080916171415121310111e1f1c1d1a1b181926272425222320212e2f2c2d2a2b282936373435323330313e3f3c3d3a3b38",
    "3946474445424340414e4f4c4d4a4b484956575455f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f00300e80300f0",
    "03f00596979495929390919e9f9c9d9a9b9899a6a7a4a5f00380aeafacadaaaba8a9e803f009b2b3b0b1bebfbcbdbabbb8b9c6c7c4c5c2c3c0c1cecfcccdf003",
    "80d6d7d4d5d2d3d0d1e803f009dadbd8d9e6e7e4e5e2e3e0e1eeefecedeaebe8e9f6f7f4f5f00330fefffced020fdd06ffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff0150161714151aa5e23b7071070000f0ffffffffffe7",
    "1b18191e1f1c1d22232021262724252a2b28292e2f2c2d32333031363734353a3b38393e3f3c3d42434041464744454a4b48494e4f4c4d52535051565754555a",
    "5b58595e5f5c5d62636061666764656a6b68696e6f6c6d72737071767774757a7b78797e7f7c7d82838081868784858a8b88898e8f8c8d92939091969794959a",
    "9b98999e9f9c9da2a3a0a1a6a7a4a5aaaba8a9aeafacadb2b3b0b1b6b7b4b5babbb8b9bebfbcbdc2c3c0c1c6c7c4c5cacbc8c9cecfcccdd2d3d0d1d6d7d4d5da",
    "dbd8d9dedfdcdde2e3e0e1e6e7e4e5eaebe8e9eeefecedf2f3f0f1f6f7f4f5fafbf803020100070605040b0a09080f0e0d0c13121110171615141b1a19181f1e",
    "1d1c23222120272625242b2a29282f2e2d2c33323130373635343b3a39383f3e3d3c43424140474645444b4a49484f4e4d4c53525150575655545b5a59585f5e",
    "5d5c63626160676665646b6a69686f6e6d6c73727170777675747b7a79787f7e7d7c83828180878685848b8a89888f8e8d8c93929190979695949b9a99989f9e",
    "9d9ca3a2a1a0a7a6a5a4abaaa9a8afaeadacb3b2b1b0b7b6b5b4bbbab9b8bfbebdbcc3c2c1c0c7c6c5c4cbcac9c8cfcecdccd3d2d1d0d7d6d5d4dbdad9d8dfde",
    "dddce3e2e1e0e7e6e5e4ebeae9e8efeeedecf3f2f1f0f7f6f5f4fbfaf904050607000102030c0d0e0f08090a0b14151617101112131c1d1e1f18191a1b242526",
    "27202122232c2d2e2f28292a2b34353637303132333c3d3e3f38393a3b44454647404142434c4d4e4f48494a4b54555657505152535c5d5e5f58595a5b646566",
    "67606162636c6d6e6f68696a6b74757677707172737c7d7e7f78797a7b84858687808182838c8d8e8f88898a8b94959697909192939c9d9e9f98999a9ba4a5a6",
    "a7a0a1a2a3acadaeafa8a9aaabb4b5b6b7b0b1b2b3bcbdbebfb8b9babbc4c5c6c7c0c1c2c3cccdcecfc8c9cacbd4d5d6d7d0d1d2d3dcdddedfd8d9dadbe4e5e6",
    "e7e0e1e2e3ecedeeefe8e9eaebf4f5f6f7f0f1f2f3fcfdfe05040706010003020d0c0f0e09080b0a15141716111013121d1c1f1e19181b1a2524272621202322",
    "2d2c2f2e29282b2a35343736313033323d3c3f3e39383b3a45444746414043424d4c4f4e49484b4a55545756515053525d5c5f5e59585b5a6564676661606362",
    "6d6c6f6e69686b6a75747776717073727d7c7f7e79787b7a85848786818083828d8c8f8e89888b8a95949796919093929d9c9f9e99989b9aa5a4a7a6a1a0a3a2",
    "adacafaea9a8abaab5b4b7b6b1b0b3b2bdbcbfbeb9b8bbbac5c4c7c6c1c0c3c2cdcccfcec9c8cbcad5d4d7d6d1d0d3d2dddcdfded9d8dbdae5e4e7e6e1e0e3e2",
    "edecefeee9e8ebeaf5f4f7f6f1f0f3f2fdfcff06070405020300010e0f0c0d0a0b080916171415121310111e1f1c1d1a1b181926272425222320212e2f2c2d2a",
    "2b282936373435323330313e3f3c3d3a3b383946474445424340414e4f4c4d4a4b484956575455525350515e5f5c5d5a5b585966676465626360616e6f6c6d6a",
    "6b686976777475727370717e7f7c7d7a7b787986878485828380818e8f8c8d8a8b888996979495929390919e9f9c9d9a9b9899a6a7a4a5a2a3a0a1aeafacadaa",
    "aba8a9b6b7b4b5b2b3b0b1bebfbcbdbabbb8b9c6c7c4c5c2c3c0c1cecfcccdcacbc8c9d6d7d4d5d2d3d0d1dedfdcdddadbd8d9e6e7e4e5e2e3e0e1eeefecedea",
    "ebe8e9f6f7f4f5f2f3f0f1fefffc000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f3031",
    "32333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f7071",
    "72737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1",
    "b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1",
    "f2f3f4f5f6f7f8f9fa010003020504070609080b0a0d0c0f0e111013121514171619181b1a1d1c1f1e2120232225242726ed02f0092d2c2f2e31303332353437",
    "3639383b3a3d3c3f3e41404342f5028049484b4a4d4c4f4eed02f0095554575659585b5a5d5c5f5e616063626564676669686b6af502807170737275747776ed",
    "02f0097d7c7f7e818083828584878689888b8a8d8c8f8e91909392f5028099989b9a9d9c9f9eed02f009a5a4a7a6a9a8abaaadacafaeb1b0b3b2b5b4b7b6b9b8",
    "bbbaf50280c1c0c3c2c5c4c7c6ed02f009cdcccfced1d0d3d2d5d4d7d6d9d8dbdadddcdfdee1e0e3e2f502c0e9e8ebeaedecefeef1f0f3f2f502ff0df9f8fb02",
    "030001060704050a0b08090e0f0c0d12131011161714151add06ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff9450efeef1f0f3ad8ee732000000004cd35b42",
];

const LINKED_BLOCKS_FRAME: &[&str] = &[
    "04224d184c40009001000000000074e8070000ffffffffffffffd4000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2021222324",
    "25262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f6061626364",
    "65666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4",
    "a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4",
    "e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fa010003020504070609080b0a0d0c0f0e111013121514171619181b1a1d1c1f1e21202322252427262928",
    "2b2a2d2c2f2e313033323534373639383b3a3d3c3f3e414043424544474649484b4a4d4c4f4e515053525554575659585b5a5d5c5f5e61606362656467666968",
    "6b6a6d6c6f6e717073727574777679787b7a7d7c7f7e818083828584878689888b8a8d8c8f8e919093929594979699989b9a9d9c9f9ea1a0a3a2a5a4a7a6a9a8",
    "abaaadacafaeb1b0b3b2b5b4b7b6b9b8bbbabdbcbfbec1c0c3c2c5c4c7c6c9c8cbcacdcccfced1d0d3d2d5d4d7d6d9d8dbdadddcdfdee1e0e3e2e5e4e7e6e9e8",
    "ebeaedecefeef1f0f3f2f5f4f7f6f9f8fb02030001060704050a0b08090e0f0c0d12131011161714151a1b18191e1f1c1d22232021262724252a2b28292e2f2c",
    "2d32333031363734353a3b38393e3f3c3d42434041464744454a4b48494e4f4c4d52535051565754555a5b58595e5f5c5d62636061666764656a6b68696e6f6c",
    "6d72737071767774757a7b78797e7f7c7d82838081868784858a8b88898e8f8c8d92939091969794959a9b98999e9f9c9da2a3a0a1a6a7a4a5aaaba8a9aeafac",
    "adb2b3b0b1b6b7b4b5babbb8b9bebfbcbdc2c3c0c1c6c7c4c5cacbc8c9cecfcccdd2d3d0d1d6d7d4d5dadbd8d9dedfdcdde2e3e0e1e6e7e4e5eaebe8e9eeefec",
    "edf2f3f0f1f6f7f4f5fafbf803020100070605040b0a09080f0e0d0c13121110171615141b1a19181f1e1d1c23222120272625242b2a29282f2e2d2c33323130",
    "373635343b3a39383f3e3d3c43424140474645444b4a49484f4e4d4c53525150575655545b5a59585f5e5d5c63626160676665646b6a69686f6e6d6c73727170",
    "777675747b7a79787f7e7d7c83828180878685848b8a89888f8e8d8c93929190979695949b9a99989f9e9d9ca3a2a1a0a7a6a5a4abaaa9a8afaeadacb3b2b1b0",
    "b7b6b5b4bbbab9b8bfbebdbcc3c2c1c0c7c6c5c4cbcac9c8cfcecdccd3d2d1d0d7d6d5d4dbdad9d8dfdedddce3e2e1e0e7e6e5e4ebeae9e8efeeedecf3f2f1f0",
    "f7f6f5f4fbfaf904050607000102030c0d0e0f08090a0b14151617101112131c1d1e1f18191a1b24252627202122232c2d2e2f28292a2b34353637303132333c",
    "3d3e3f38393a3b44454647404142434c4d4e4f48494a4b54555657505152535c5d5e5f58595a5b64656667606162636c6d6e6f68696a6b74757677707172737c",
    "7d7e7f78797a7b84858687808182838c8d8e8f88898a8b94959697909192939c9d9e9f98999a9ba4a5a6a7a0a1a2a3acadaeafa8a9aaabb4b5b6b7b0b1b2b3bc",
    "bdbebfb8b9babbc4c5c6c7c0c1c2c3cccdcecfc8c9cacbd4d5d6d7d0d1d2d3dcdddedfd8d9dadbe4e5e6e7e0e1e2e3ecedeeefe8e9eaebf4f5f6f7f0f1f2f3fc",
    "fdfe05040706010003020d0c0f0e09080b0a15141716111013121d1c1f1e19181b1a25242726212023222d2c2f2e29282b2a35343736313033323d3c3f3e3938",
    "3b3a45444746414043424d4c4f4e49484b4a55545756515053525d5c5f5e59585b5a65646766616063626d6c6f6e69686b6a75747776717073727d7c7f7e7978",
    "7b7a85848786818083828d8c8f8e89888b8a95949796919093929d9c9f9e99989b9aa5a4a7a6a1a0a3a2adacafaea9a8abaab5b4b7b6b1b0b3b2bdbcbfbeb9b8",
    "bbbac5c4c7c6c1c0c3c2cdcccfcec9c8cbcad5d4d7d6d1d0d3d2dddcdfded9d8dbdae5e4e7e6e1e0e3e2edecefeee9e8ebeaf5f4f7f6f1f0f3f2fdfcff060704",
    "05020300010e0f0c0d0a0b080916171415121310111e1f1c1d1a1b181926272425222320212e2f2c2d2a2b282936373435323330313e3f3c3d3a3b3839464744",
    "45424340414e4f4c4d4a4b484956575455525350515e5f5c5d5a5b585966676465626360616e6f6c6d6a6b686976777475727370717e7f7c7d7a7b7879868784",
    "85828380818e8f8c8d8a8b888996979495929390919e9f9c9d9a9b9899a6a7a4a5a2a3a0a1aeafacadaaaba8a9b6b7b4b5b2b3b0b1bebfbcbdbabbb8b9c6c7c4",
    "c5c2c3c0c1cecfcccdcacbc8c9d6d7d4d5d2d3d0d1dedfdcdddadbd8d9e6e7e4e5e2e3e0e1eeefecedeaebe8e9f6f7f4f5f2f3f0f1fefffcdd06ffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff0550161714151a9a0000000f",
    "f1fdffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    "ffffffffffffffffffffffffffffffffffff7850efeef1f0f3000000004cd35b42",
];

fn uncompressed_frame(payload: &[u8]) -> Vec<u8> {
    // Public empty-frame descriptor: version 1, independent blocks, 64 KiB
    // maximum, no optional fields or content checksum. Its descriptor checksum
    // byte is 0x82.
    let mut frame = Vec::from([0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82]);
    for chunk in payload.chunks(64 * 1024) {
        let header = chunk.len() as u32 | 0x8000_0000;
        frame.extend_from_slice(&header.to_le_bytes());
        frame.extend_from_slice(chunk);
    }
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame
}

fn compressed_periodic_block(pattern: &[u8; 64], output_len: usize) -> Vec<u8> {
    assert!(output_len >= 64 + 4 + 5 + 12);
    let match_len = output_len - 64 - 5;
    let mut block = vec![0xff, 64 - 15];
    block.extend_from_slice(pattern);
    block.extend_from_slice(&64u16.to_le_bytes());
    let mut extra = match_len - 4 - 15;
    while extra >= 255 {
        block.push(255);
        extra -= 255;
    }
    block.push(extra as u8);
    block.push(0x50);
    for index in 0..5 {
        block.push(pattern[(output_len - 5 + index) % 64]);
    }
    block
}

fn compressed_periodic_frame(total_len: usize) -> (Vec<u8>, Vec<u8>) {
    let pattern: [u8; 64] = std::array::from_fn(|index| (index as u8) ^ 0x35);
    let payload: Vec<u8> = (0..total_len).map(|index| pattern[index % 64]).collect();
    let mut frame = Vec::from([0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82]);
    for chunk_len in std::iter::repeat_n(64 * 1024, total_len / (64 * 1024)) {
        let block = compressed_periodic_block(&pattern, chunk_len);
        frame.extend_from_slice(&(block.len() as u32).to_le_bytes());
        frame.extend_from_slice(&block);
    }
    frame.extend_from_slice(&0u32.to_le_bytes());
    (frame, payload)
}

#[test]
fn reference_independent_blocks_with_checksums_decode_exactly() {
    let decoded = decode_lz4_frame(&unhex(INDEPENDENT_BLOCKS_FRAME)).expect("independent frame");
    assert_eq!(decoded, expected_payload());
}

#[test]
fn reference_linked_blocks_decode_exactly() {
    let frame = unhex(LINKED_BLOCKS_FRAME);
    assert_eq!(frame[4] & 0x20, 0, "fixture must use dependent blocks");
    let decoded = decode_lz4_frame(&frame).expect("linked frame");
    assert_eq!(decoded, expected_payload());
}

#[test]
fn uncompressed_multiblock_frame_decodes_multi_megabyte_output() {
    let payload: Vec<u8> = (0..1024 * 1024 + 17)
        .map(|index| ((index * 31) ^ (index >> 9) ^ (index / 8191)) as u8)
        .collect();
    let frame = uncompressed_frame(&payload);
    let started = std::time::Instant::now();
    let decoded = decode_lz4_frame(&frame).expect("uncompressed frame");
    let elapsed = started.elapsed();
    assert_eq!(decoded, payload);
    eprintln!(
        "lz4 frame uncompressed-block 1 MiB decode completed in {elapsed:?} ({:.1} MiB/s)",
        1.0 / elapsed.as_secs_f64()
    );
    assert!(
        elapsed.as_secs() < 5,
        "memory copy path unexpectedly slow: {elapsed:?}"
    );
}

#[test]
fn compressed_multi_megabyte_frame_decodes_matches_at_bounded_cost() {
    let (frame, payload) = compressed_periodic_frame(8 * 1024 * 1024);
    assert!(frame.len() < 64 * 1024);
    let started = std::time::Instant::now();
    let decoded = decode_lz4_frame(&frame).expect("compressed periodic frame");
    let elapsed = started.elapsed();
    assert_eq!(decoded, payload);
    eprintln!(
        "lz4 frame compressed-match 8 MiB decode completed in {elapsed:?} ({:.1} MiB/s)",
        8.0 / elapsed.as_secs_f64()
    );
    assert!(
        elapsed.as_secs() < 5,
        "compressed-match decode path unexpectedly slow: {elapsed:?}"
    );
}

#[test]
fn compressed_blocks_append_around_an_uncompressed_block() {
    let pattern: [u8; 64] = std::array::from_fn(|index| index as u8 ^ 0x35);
    let first = compressed_periodic_block(&pattern, 64 * 1024);
    let last_len = 128;
    let last = compressed_periodic_block(&pattern, last_len);
    let raw = b"original raw block between compressed blocks";
    let mut frame = Vec::from([0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82]);
    frame.extend_from_slice(&(first.len() as u32).to_le_bytes());
    frame.extend_from_slice(&first);
    frame.extend_from_slice(&((raw.len() as u32) | 0x8000_0000).to_le_bytes());
    frame.extend_from_slice(raw);
    frame.extend_from_slice(&(last.len() as u32).to_le_bytes());
    frame.extend_from_slice(&last);
    frame.extend_from_slice(&0u32.to_le_bytes());

    let mut expected: Vec<u8> = (0..64 * 1024).map(|i| pattern[i % 64]).collect();
    expected.extend_from_slice(raw);
    expected.extend((0..last_len).map(|i| pattern[i % 64]));
    assert_eq!(decode_lz4_frame(&frame).expect("mixed frame"), expected);
}

#[test]
fn empty_public_vector_and_exact_footer_are_accepted() {
    let frame = unhex(&["04224d186440a700000000055dcc02"]);
    assert_eq!(decode_lz4_frame(&frame).expect("empty frame"), b"");
}

#[test]
fn malformed_checksums_truncation_and_trailing_data_are_rejected() {
    assert_eq!(
        decode_lz4_frame(b"not a frame"),
        Err(Lz4FrameError::InvalidMagic)
    );
    let independent = unhex(INDEPENDENT_BLOCKS_FRAME);

    let mut header = independent.clone();
    header[14] ^= 1;
    assert_eq!(
        decode_lz4_frame(&header),
        Err(Lz4FrameError::HeaderChecksum)
    );

    let mut block_checksum = independent.clone();
    // The first block checksum follows its first encoded block. Flipping the
    // checksum is rejected even though the compressed bytes are unchanged.
    let first_len =
        u32::from_le_bytes(block_checksum[15..19].try_into().unwrap()) as usize & 0x7fff_ffff;
    let checksum_at = 19 + first_len;
    block_checksum[checksum_at] ^= 1;
    assert_eq!(
        decode_lz4_frame(&block_checksum),
        Err(Lz4FrameError::BlockChecksum)
    );

    let mut content = unhex(LINKED_BLOCKS_FRAME);
    let last = content.len() - 1;
    content[last] ^= 1;
    assert_eq!(
        decode_lz4_frame(&content),
        Err(Lz4FrameError::ContentChecksum)
    );

    let mut trailing = independent.clone();
    trailing.push(0);
    assert_eq!(
        decode_lz4_frame(&trailing),
        Err(Lz4FrameError::TrailingData)
    );

    for len in [0, 3, 4, 5, 6, 7, 10, 14, 18, independent.len() - 1] {
        assert!(
            decode_lz4_frame(&independent[..len]).is_err(),
            "truncated length {len} must fail"
        );
    }

    // A frame without optional checksums still rejects semantically invalid
    // compressed blocks: a zero match offset and a match with no following
    // final literal-only sequence are both malformed.
    for encoded in [
        b"\x00\x00\x00\x50ABCDE".as_slice(),
        b"\x00\x01\x00".as_slice(),
    ] {
        let mut frame = Vec::from([0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82]);
        frame.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        frame.extend_from_slice(encoded);
        frame.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode_lz4_frame(&frame), Err(Lz4FrameError::InvalidBlock));
    }
}

#[test]
fn reserved_version_dictionary_and_block_size_fields_are_rejected() {
    let frame = unhex(&["04224d186440a700000000055dcc02"]);
    for (index, value) in [(4, 0x24), (4, 0x66), (4, 0x65), (5, 0x30)] {
        let mut changed = frame.clone();
        changed[index] = value;
        assert!(decode_lz4_frame(&changed).is_err());
    }
}

#[test]
fn systematic_truncation_and_byte_mutation_do_not_corrupt_output_silently() {
    let frame = unhex(INDEPENDENT_BLOCKS_FRAME);
    let expected = expected_payload();
    assert_eq!(decode_lz4_frame(&frame).expect("valid frame"), expected);

    // Every strict prefix is incomplete, including prefixes that end exactly
    // inside a block header, checksum or terminal end mark.
    for len in 0..frame.len() {
        assert!(
            decode_lz4_frame(&frame[..len]).is_err(),
            "truncated length {len} must fail"
        );
    }

    // The reference vector carries block and content checksums. Some encoded
    // mutations can describe the same bytes through a different valid LZ4
    // encoding, so success is not itself malformed; however a successful
    // mutation must never decode to different plaintext.
    let mut accepted_equivalent = 0usize;
    for index in 0..frame.len() {
        let mut changed = frame.clone();
        changed[index] ^= 1 << (index % 8);
        if let Ok(decoded) = decode_lz4_frame(&changed) {
            assert_eq!(
                decoded, expected,
                "byte mutation at {index} silently changed decoded plaintext"
            );
            accepted_equivalent += 1;
        }
    }
    eprintln!(
        "lz4 systematic byte corpus: {} bytes, {} equivalent encodings accepted",
        frame.len(),
        accepted_equivalent
    );
}

#[test]
fn deterministic_malformed_frame_corpus_is_bounded_and_panic_free() {
    let base = uncompressed_frame(&expected_payload()[..1024]);
    let mut state = 0x4c5a_3456_789a_bcdeu64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    for case in 0..1024usize {
        let mut input = base.clone();
        for _ in 0..(random() % 7 + 1) {
            let position = (random() as usize) % input.len();
            input[position] ^= (random() as u8) | 1;
        }
        match random() % 4 {
            0 => {
                let end = (random() as usize) % (input.len() + 1);
                input.truncate(end);
            }
            1 => {
                let position = (random() as usize) % (input.len() + 1);
                input.insert(position, random() as u8);
            }
            2 => input.extend_from_slice(&(random() as u32).to_le_bytes()),
            _ => {}
        }
        let decoded = decode_lz4_frame(&input);
        if let Ok(bytes) = decoded {
            assert!(
                bytes.len() <= xenora_streaming::lz4frame::MAX_LZ4_FRAME_OUTPUT_BYTES,
                "case {case} exceeded the output bound"
            );
        }
    }
}
