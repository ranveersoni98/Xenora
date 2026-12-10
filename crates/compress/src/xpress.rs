// SPDX-License-Identifier: GPL-3.0-or-later
//! Plain LZ77 XPRESS (`[MS-XCA]` section 2.3).
//!
//! The encoder emits a valid literal-only stream. The decoder implements the
//! full public match grammar, including shared length nibbles and long lengths.

use crate::{CompressError, Result, read_u16le, read_u32le};

#[derive(Clone, Copy, Debug)]
enum Token {
    Literal(u8),
    Match { distance: usize, length: usize },
}

/// Greedy single-hash LZ77 tokenization. This is intentionally simple and
/// deterministic; validity and exact round-trip fidelity are prioritized over
/// compression ratio. Matches obey the public Plain LZ77 8192-byte window.
fn tokenize(input: &[u8]) -> Vec<Token> {
    const HASH_BITS: usize = 15;
    const NONE: usize = usize::MAX;
    let mut latest = vec![NONE; 1 << HASH_BITS];
    let mut tokens = Vec::new();
    let mut pos = 0usize;
    while pos < input.len() {
        let mut best_len = 0usize;
        let mut best_distance = 0usize;
        if pos + 3 <= input.len() {
            let hash = usize::try_from(
                ((u32::from(input[pos]) << 16)
                    ^ (u32::from(input[pos + 1]) << 8)
                    ^ u32::from(input[pos + 2]))
                .wrapping_mul(0x9e37_79b1)
                    >> (32 - HASH_BITS),
            )
            .unwrap();
            let candidate = latest[hash];
            latest[hash] = pos;
            if candidate != NONE {
                let distance = pos - candidate;
                if distance <= 8192 {
                    let limit = input.len() - pos;
                    let mut length = 0usize;
                    while length < limit && input[candidate + length] == input[pos + length] {
                        length += 1;
                    }
                    if length >= 3 {
                        best_len = length;
                        best_distance = distance;
                    }
                }
            }
        }
        if best_len >= 3 {
            tokens.push(Token::Match {
                distance: best_distance,
                length: best_len,
            });
            // Populate a small bounded portion of the match interior. This is
            // enough to find nested repetitions without quadratic behavior on
            // long runs.
            let interior_end = (pos + best_len).min(pos + 64);
            for inner in pos + 1..interior_end {
                if inner + 3 <= input.len() {
                    let hash = usize::try_from(
                        ((u32::from(input[inner]) << 16)
                            ^ (u32::from(input[inner + 1]) << 8)
                            ^ u32::from(input[inner + 2]))
                        .wrapping_mul(0x9e37_79b1)
                            >> (32 - HASH_BITS),
                    )
                    .unwrap();
                    latest[hash] = inner;
                }
            }
            pos += best_len;
        } else {
            tokens.push(Token::Literal(input[pos]));
            pos += 1;
        }
    }
    tokens
}

fn put_length(out: &mut Vec<u8>, half: &mut Option<usize>, mut length_minus_three: usize) {
    if length_minus_three < 7 {
        unreachable!("short lengths stay in the packed token");
    }
    length_minus_three -= 7;
    let nibble = length_minus_three.min(15) as u8;
    if let Some(index) = half.take() {
        out[index] |= nibble << 4;
    } else {
        *half = Some(out.len());
        out.push(nibble);
    }
    if length_minus_three < 15 {
        return;
    }
    length_minus_three -= 15;
    if length_minus_three < 255 {
        out.push(length_minus_three as u8);
        return;
    }
    out.push(255);
    // As in the public encoder pseudocode, restore the contributions already
    // encoded in the three low bits and nibble: the following integer carries
    // length-3, not merely the residual.
    let encoded = length_minus_three + 7 + 15;
    if encoded < 65_536 {
        out.extend_from_slice(&(encoded as u16).to_le_bytes());
    } else {
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(encoded as u32).to_le_bytes());
    }
}

fn encode_group(tokens: &[Token], out: &mut Vec<u8>, half: &mut Option<usize>) {
    let flag_pos = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut flags = 0u32;
    for token in tokens {
        flags <<= 1;
        match *token {
            Token::Literal(byte) => out.push(byte),
            Token::Match { distance, length } => {
                flags |= 1;
                let adjusted_length = length - 3;
                let mut packed = ((distance - 1) as u16) << 3;
                if adjusted_length < 7 {
                    packed |= adjusted_length as u16;
                    out.extend_from_slice(&packed.to_le_bytes());
                } else {
                    packed |= 7;
                    out.extend_from_slice(&packed.to_le_bytes());
                    put_length(out, half, adjusted_length);
                }
            }
        }
    }
    if tokens.len() < 32 {
        flags <<= 32 - tokens.len();
        flags |= (1u32 << (32 - tokens.len())) - 1;
    }
    out[flag_pos..flag_pos + 4].copy_from_slice(&flags.to_le_bytes());
}

pub fn compress(input: &[u8]) -> Result<Vec<u8>> {
    if input.len() > crate::MAX_INPUT {
        return Err(CompressError::InputTooLarge);
    }
    let tokens = tokenize(input);
    let mut out = Vec::with_capacity(input.len() / 2 + 4);
    let mut half = None;
    for group in tokens.chunks(32) {
        encode_group(group, &mut out, &mut half);
    }
    Ok(out)
}

pub fn decompress(input: &[u8], expected: usize) -> Result<Vec<u8>> {
    if input.len() == expected {
        return Ok(input.to_vec());
    }
    let mut out = Vec::with_capacity(expected.min(crate::MAX_OUTPUT));
    let mut pos = 0usize;
    // Length nibbles share bytes pairwise. Consuming the low nibble consumes
    // the byte in the ordinary input cursor; a later long match may then use
    // the saved high nibble.
    let mut saved_half: Option<u8> = None;
    while out.len() < expected {
        let flags = read_u32le(input, pos)?;
        pos += 4;
        for bit in (0..32).rev() {
            if out.len() == expected {
                break;
            }
            if (flags >> bit) & 1 == 0 {
                let byte = *input.get(pos).ok_or(CompressError::Truncated)?;
                pos += 1;
                out.push(byte);
                continue;
            }
            let packed = read_u16le(input, pos)?;
            pos += 2;
            let distance = usize::from(packed >> 3) + 1;
            let length_code = packed & 7;
            let mut length_minus_three = usize::from(length_code);
            if length_code == 7 {
                let nibble = if let Some(byte) = saved_half.take() {
                    usize::from(byte >> 4)
                } else {
                    let byte = *input.get(pos).ok_or(CompressError::Truncated)?;
                    pos += 1;
                    saved_half = Some(byte);
                    usize::from(byte & 0xf)
                };
                if nibble < 15 {
                    length_minus_three += nibble;
                } else {
                    length_minus_three += 15;
                    let byte = usize::from(*input.get(pos).ok_or(CompressError::Truncated)?);
                    pos += 1;
                    if byte < 255 {
                        length_minus_three += byte;
                    } else {
                        let short = usize::from(read_u16le(input, pos)?);
                        pos += 2;
                        length_minus_three = if short == 0 {
                            usize::try_from(read_u32le(input, pos)?)
                                .map_err(|_| CompressError::OutputTooLarge)?
                        } else {
                            short
                        };
                    }
                }
            }
            let length = length_minus_three
                .checked_add(3)
                .ok_or(CompressError::OutputTooLarge)?;
            if distance == 0 || distance > out.len() || length > expected - out.len() {
                return Err(CompressError::Corrupt);
            }
            for _ in 0..length {
                let byte = out[out.len() - distance];
                out.push(byte);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{compress, decompress};

    #[test]
    fn documented_alphabet_vector() {
        let input = b"abcdefghijklmnopqrstuvwxyz";
        let encoded = compress(input).unwrap();
        let mut expected = vec![0x3f, 0, 0, 0];
        expected.extend_from_slice(input);
        assert_eq!(encoded, expected);
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn compressed_repetition_round_trips() {
        let mut input = Vec::new();
        for _ in 0..100 {
            input.extend_from_slice(b"abcabcabcxyzxyz");
        }
        let encoded = compress(&input).unwrap();
        assert!(
            encoded.len() < input.len(),
            "{} vs {}",
            encoded.len(),
            input.len()
        );
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn mixed_binary_round_trips() {
        let mut input = Vec::new();
        for i in 0..8192usize {
            input.push((i * 37 + i / 13) as u8);
        }
        let repeated = input[..2048].to_vec();
        input.extend_from_slice(&repeated);
        let encoded = compress(&input).unwrap();
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn documented_long_match_vector() {
        let encoded = [
            0xff, 0xff, 0xff, 0x1f, b'a', b'b', b'c', 0x17, 0x00, 0x0f, 0xff, 0x26, 0x01,
        ];
        let out = decompress(&encoded, 300).unwrap();
        assert_eq!(out.len(), 300);
        assert!(out.chunks(3).all(|c| c == b"abc"));
    }
}
