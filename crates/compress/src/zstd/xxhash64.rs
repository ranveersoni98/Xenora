// SPDX-License-Identifier: GPL-3.0-or-later

const PRIME1: u64 = 11_400_714_785_074_694_791;
const PRIME2: u64 = 14_029_467_366_897_019_727;
const PRIME3: u64 = 1_609_587_929_392_839_161;
const PRIME4: u64 = 9_650_029_242_287_828_579;
const PRIME5: u64 = 2_870_177_450_012_600_261;

#[inline]
fn round(accumulator: u64, input: u64) -> u64 {
    accumulator
        .wrapping_add(input.wrapping_mul(PRIME2))
        .rotate_left(31)
        .wrapping_mul(PRIME1)
}

#[inline]
fn merge(accumulator: u64, value: u64) -> u64 {
    (accumulator ^ round(0, value))
        .wrapping_mul(PRIME1)
        .wrapping_add(PRIME4)
}

fn u64le(input: &[u8]) -> u64 {
    u64::from_le_bytes(input[..8].try_into().expect("slice length checked"))
}

fn u32le(input: &[u8]) -> u32 {
    u32::from_le_bytes(input[..4].try_into().expect("slice length checked"))
}

pub fn hash_with_seed(input: &[u8], seed: u64) -> u64 {
    let mut at = 0usize;
    let mut hash;
    if input.len() >= 32 {
        let mut acc1 = seed.wrapping_add(PRIME1).wrapping_add(PRIME2);
        let mut acc2 = seed.wrapping_add(PRIME2);
        let mut acc3 = seed;
        let mut acc4 = seed.wrapping_sub(PRIME1);
        while at + 32 <= input.len() {
            acc1 = round(acc1, u64le(&input[at..]));
            acc2 = round(acc2, u64le(&input[at + 8..]));
            acc3 = round(acc3, u64le(&input[at + 16..]));
            acc4 = round(acc4, u64le(&input[at + 24..]));
            at += 32;
        }
        hash = acc1
            .rotate_left(1)
            .wrapping_add(acc2.rotate_left(7))
            .wrapping_add(acc3.rotate_left(12))
            .wrapping_add(acc4.rotate_left(18));
        hash = merge(hash, acc1);
        hash = merge(hash, acc2);
        hash = merge(hash, acc3);
        hash = merge(hash, acc4);
    } else {
        hash = seed.wrapping_add(PRIME5);
    }
    hash = hash.wrapping_add(input.len() as u64);
    while at + 8 <= input.len() {
        hash ^= round(0, u64le(&input[at..]));
        hash = hash
            .rotate_left(27)
            .wrapping_mul(PRIME1)
            .wrapping_add(PRIME4);
        at += 8;
    }
    if at + 4 <= input.len() {
        hash ^= u64::from(u32le(&input[at..])).wrapping_mul(PRIME1);
        hash = hash
            .rotate_left(23)
            .wrapping_mul(PRIME2)
            .wrapping_add(PRIME3);
        at += 4;
    }
    while at < input.len() {
        hash ^= u64::from(input[at]).wrapping_mul(PRIME5);
        hash = hash.rotate_left(11).wrapping_mul(PRIME1);
        at += 1;
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(PRIME2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(PRIME3);
    hash ^= hash >> 32;
    hash
}

pub fn hash(input: &[u8]) -> u64 {
    hash_with_seed(input, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_vectors() {
        assert_eq!(hash(b""), 0xef46_db37_51d8_e999);
        assert_eq!(hash(b"a"), 0xd24e_c4f1_a98c_6e5b);
        assert_eq!(hash(b"abc"), 0x44bc_2cf5_ad77_0999);
        assert_eq!(hash(b"Hello, world!"), 0xf583_36a7_8b6f_9476);
    }
}
