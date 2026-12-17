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

/// Extend the uncomplemented CRC register. For standard IEEE CRC-32,
/// start with all bits set and invert the result after the final chunk.
pub fn update_raw(crc: u32, bytes: &[u8]) -> u32 {
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU supports the ARM CRC extension. All loads use
        // bounded byte arrays and require no alignment from the caller.
        return unsafe { arm_crc(crc, bytes) };
    }
    portable(crc, bytes)
}

fn portable(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
fn arm_crc(mut crc: u32, bytes: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32b, __crc32d};

    let (words, tail) = bytes.as_chunks::<8>();
    for word in words {
        crc = __crc32d(crc, u64::from_le_bytes(*word));
    }
    for &byte in tail {
        crc = __crc32b(crc, byte);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ieee_check_value_and_split_updates() {
        let data = b"123456789";
        for split in 0..=data.len() {
            let state = update_raw(!0, &data[..split]);
            assert_eq!(!update_raw(state, &data[split..]), 0xcbf4_3926);
        }
    }

    #[test]
    fn every_alignment_and_tail_matches_bitwise_recurrence() {
        let data: Vec<u8> = (0..521).map(|i| (i * 37 + 11) as u8).collect();
        for start in 0..8 {
            let mut expected = 0x9876_5432u32;
            for len in 0..=512 {
                let slice = &data[start..start + len];
                assert_eq!(update_raw(0x9876_5432, slice), expected);
                assert_eq!(portable(0x9876_5432, slice), expected);
                expected ^= u32::from(data[start + len]);
                for _ in 0..8 {
                    expected = (expected >> 1) ^ if expected & 1 == 1 { 0xedb8_8320 } else { 0 };
                }
            }
        }
    }
}
