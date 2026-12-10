// SPDX-License-Identifier: GPL-3.0-or-later
//! Small independent CRC-32 (IEEE reflected) implementation.

const fn table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = table();

pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut value = !crc;
    for &byte in data {
        value = TABLE[((value ^ u32::from(byte)) & 0xff) as usize] ^ (value >> 8);
    }
    !value
}

pub fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Microsoft Cabinet CFDATA checksum. This is not CRC-32: full little-endian
/// u32 words are XORed, while a trailing one-to-three-byte partial word is
/// folded most-significant-byte first as specified by MS-CAB. The caller first
/// checksums the payload with seed zero and then folds the cbData/cbUncomp
/// header bytes with that seed.
pub fn cfdata_checksum(bytes: &[u8], mut sum: u32) -> u32 {
    let (chunks, rem) = bytes.as_chunks::<4>();
    for chunk in chunks {
        sum ^= u32::from_le_bytes(*chunk);
    }
    if !rem.is_empty() {
        let mut word = 0u32;
        for (index, &byte) in rem.iter().enumerate() {
            word |= u32::from(byte) << (8 * (rem.len() - 1 - index));
        }
        sum ^= word;
    }
    sum
}

pub fn cfdata_block_checksum(cbdata: u16, cbuncomp: u16, payload: &[u8]) -> u32 {
    let seed = cfdata_checksum(payload, 0);
    let header = [
        cbdata as u8,
        (cbdata >> 8) as u8,
        cbuncomp as u8,
        (cbuncomp >> 8) as u8,
    ];
    cfdata_checksum(&header, seed)
}

#[cfg(test)]
mod tests {
    use super::crc32;

    #[test]
    fn ieee_vector() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }
}
