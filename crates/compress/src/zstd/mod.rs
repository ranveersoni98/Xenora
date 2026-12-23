// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded clean-room Zstandard decoder implementing RFC 8878.
//!
//! This implementation was written from the public RFC text. It does not use
//! or link to a host zstd library. All input is treated as hostile: every
//! length, table and backward bitstream is validated before use.

mod bits;
pub mod encode;
mod fse;
mod huffman;
mod sequences;
pub mod xxhash64;

use bits::BackwardBits;
use fse::{FseTable, read_fse_table};
use huffman::HuffmanTable;
use sequences::{LL_BASE, LL_BITS, ML_BASE, ML_BITS, SymbolTable};

pub const MAGIC: u32 = 0xfd2f_b528;
pub const SKIPPABLE_MAGIC_START: u32 = 0x184d_2a50;
pub const SKIPPABLE_MAGIC_END: u32 = 0x184d_2a5f;
pub const DICTIONARY_MAGIC: u32 = 0xec30_a437;
pub const MAX_WINDOW_SIZE: usize = 64 * 1024 * 1024;
pub const MAX_BLOCK_SIZE: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZstdError {
    Truncated,
    Corrupt,
    OutputTooLarge,
    ChecksumMismatch,
    DictionaryMismatch,
    Unsupported,
}

pub type Result<T> = std::result::Result<T, ZstdError>;

impl std::fmt::Display for ZstdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Truncated => "truncated Zstandard stream",
            Self::Corrupt => "corrupt Zstandard stream",
            Self::OutputTooLarge => "Zstandard output exceeds the configured bound",
            Self::ChecksumMismatch => "Zstandard content checksum mismatch",
            Self::DictionaryMismatch => "Zstandard dictionary identifier mismatch",
            Self::Unsupported => "unsupported Zstandard feature",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ZstdError {}

fn u16le(input: &[u8], offset: usize) -> Result<u16> {
    let bytes = input.get(offset..offset + 2).ok_or(ZstdError::Truncated)?;
    Ok(u16::from_le_bytes(
        bytes.try_into().map_err(|_| ZstdError::Truncated)?,
    ))
}

fn u32le(input: &[u8], offset: usize) -> Result<u32> {
    let bytes = input.get(offset..offset + 4).ok_or(ZstdError::Truncated)?;
    Ok(u32::from_le_bytes(
        bytes.try_into().map_err(|_| ZstdError::Truncated)?,
    ))
}

fn u64le(input: &[u8], offset: usize) -> Result<u64> {
    let bytes = input.get(offset..offset + 8).ok_or(ZstdError::Truncated)?;
    Ok(u64::from_le_bytes(
        bytes.try_into().map_err(|_| ZstdError::Truncated)?,
    ))
}

#[derive(Clone, Copy, Debug, Default)]
struct FrameHeader {
    content_size: Option<u64>,
    window_size: usize,
    checksum: bool,
    dictionary_id: u32,
}

fn parse_frame_header(input: &[u8], mut offset: usize) -> Result<(FrameHeader, usize)> {
    let descriptor = *input.get(offset).ok_or(ZstdError::Truncated)?;
    offset += 1;
    if descriptor & 0x08 != 0 {
        return Err(ZstdError::Corrupt);
    }
    let fcs_flag = descriptor >> 6;
    let single_segment = descriptor & 0x20 != 0;
    let checksum = descriptor & 0x04 != 0;
    let did_size = match descriptor & 0x03 {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let mut window_size = 0usize;
    if !single_segment {
        let window = *input.get(offset).ok_or(ZstdError::Truncated)?;
        offset += 1;
        let exponent = u32::from(window >> 3);
        let mantissa = usize::from(window & 7);
        let window_log = 10usize + exponent as usize;
        if window_log >= usize::BITS as usize {
            return Err(ZstdError::OutputTooLarge);
        }
        let base = 1usize << window_log;
        window_size = base
            .checked_add(
                (base / 8)
                    .checked_mul(mantissa)
                    .ok_or(ZstdError::OutputTooLarge)?,
            )
            .ok_or(ZstdError::OutputTooLarge)?;
        if window_size > MAX_WINDOW_SIZE {
            return Err(ZstdError::OutputTooLarge);
        }
    }
    let dictionary_id = match did_size {
        0 => 0,
        1 => {
            let value = u32::from(*input.get(offset).ok_or(ZstdError::Truncated)?);
            offset += 1;
            value
        }
        2 => {
            let value = u32::from(u16le(input, offset)?);
            offset += 2;
            value
        }
        _ => {
            let value = u32le(input, offset)?;
            offset += 4;
            value
        }
    };
    let fcs_size = match fcs_flag {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let content_size = match fcs_size {
        0 => None,
        1 => {
            let value = u64::from(*input.get(offset).ok_or(ZstdError::Truncated)?);
            offset += 1;
            Some(value)
        }
        2 => {
            let value = u64::from(u16le(input, offset)?) + 256;
            offset += 2;
            Some(value)
        }
        4 => {
            let value = u64::from(u32le(input, offset)?);
            offset += 4;
            Some(value)
        }
        _ => {
            let value = u64le(input, offset)?;
            offset += 8;
            Some(value)
        }
    };
    if single_segment {
        let size = content_size.ok_or(ZstdError::Corrupt)?;
        if size > MAX_WINDOW_SIZE as u64 {
            return Err(ZstdError::OutputTooLarge);
        }
        window_size = size as usize;
    }
    Ok((
        FrameHeader {
            content_size,
            window_size,
            checksum,
            dictionary_id,
        },
        offset,
    ))
}

#[derive(Clone)]
struct FrameTables {
    huffman: Option<HuffmanTable>,
    ll: Option<SymbolTable>,
    of: Option<SymbolTable>,
    ml: Option<SymbolTable>,
    repeat_offsets: [u32; 3],
}

impl Default for FrameTables {
    fn default() -> Self {
        Self {
            huffman: None,
            ll: None,
            of: None,
            ml: None,
            repeat_offsets: [1, 4, 8],
        }
    }
}

struct Literals {
    bytes: Vec<u8>,
    consumed: usize,
    tree: Option<HuffmanTable>,
}

fn literals_header(input: &[u8]) -> Result<(u8, usize, usize, usize, usize)> {
    let first = *input.first().ok_or(ZstdError::Truncated)?;
    let kind = first & 3;
    let size_format = usize::from((first >> 2) & 3);
    if kind <= 1 {
        match size_format {
            0 | 2 => Ok((kind, size_format, usize::from(first >> 3), 0, 1)),
            1 => {
                if input.len() < 2 {
                    return Err(ZstdError::Truncated);
                }
                let regenerated = usize::from(first >> 4) + (usize::from(input[1]) << 4);
                Ok((kind, size_format, regenerated, 0, 2))
            }
            _ => {
                if input.len() < 3 {
                    return Err(ZstdError::Truncated);
                }
                let regenerated = usize::from(first >> 4)
                    + (usize::from(input[1]) << 4)
                    + (usize::from(input[2]) << 12);
                Ok((kind, size_format, regenerated, 0, 3))
            }
        }
    } else {
        let (width, header_size) = match size_format {
            0 | 1 => (10usize, 3usize),
            2 => (14, 4),
            _ => (18, 5),
        };
        if input.len() < header_size {
            return Err(ZstdError::Truncated);
        }
        let mut raw = 0u64;
        for (index, byte) in input[..header_size].iter().enumerate() {
            raw |= u64::from(*byte) << (index * 8);
        }
        let mask = (1u64 << width) - 1;
        // The bit fields are serialized in the RFC table order:
        // Regenerated_Size first, then Compressed_Size.
        let regenerated = usize::try_from((raw >> 4) & mask).map_err(|_| ZstdError::Corrupt)?;
        let compressed =
            usize::try_from((raw >> (4 + width)) & mask).map_err(|_| ZstdError::Corrupt)?;
        Ok((kind, size_format, regenerated, compressed, header_size))
    }
}

fn decode_huffman_stream(table: &HuffmanTable, input: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut bits = BackwardBits::new(input)?;
    let mut output = Vec::with_capacity(expected);
    for _ in 0..expected {
        output.push(table.decode(&mut bits)?);
    }
    if !bits.exhausted() {
        return Err(ZstdError::Corrupt);
    }
    Ok(output)
}

fn decode_literals(input: &[u8], previous: Option<&HuffmanTable>) -> Result<Literals> {
    let (kind, size_format, regenerated, compressed, header_size) = literals_header(input)?;
    if regenerated > MAX_BLOCK_SIZE {
        return Err(ZstdError::OutputTooLarge);
    }
    match kind {
        0 => {
            let end = header_size
                .checked_add(regenerated)
                .ok_or(ZstdError::Corrupt)?;
            let bytes = input
                .get(header_size..end)
                .ok_or(ZstdError::Truncated)?
                .to_vec();
            Ok(Literals {
                bytes,
                consumed: end,
                tree: None,
            })
        }
        1 => {
            let byte = *input.get(header_size).ok_or(ZstdError::Truncated)?;
            Ok(Literals {
                bytes: vec![byte; regenerated],
                consumed: header_size + 1,
                tree: None,
            })
        }
        2 | 3 => {
            if compressed == 0 {
                return Err(ZstdError::Corrupt);
            }
            let end = header_size
                .checked_add(compressed)
                .ok_or(ZstdError::Corrupt)?;
            let body = input.get(header_size..end).ok_or(ZstdError::Truncated)?;
            let (tree, tree_size) = if kind == 2 {
                let (tree, used) = HuffmanTable::parse(body)?;
                (Some(tree), used)
            } else {
                (previous.cloned(), 0)
            };
            let tree = tree.ok_or(ZstdError::Corrupt)?;
            if tree_size >= body.len() {
                return Err(ZstdError::Corrupt);
            }
            let streams = &body[tree_size..];
            let mut bytes = Vec::with_capacity(regenerated);
            if size_format == 0 {
                bytes = decode_huffman_stream(&tree, streams, regenerated)?;
            } else {
                if streams.len() < 6 {
                    return Err(ZstdError::Truncated);
                }
                let first = usize::from(u16le(streams, 0)?);
                let second = usize::from(u16le(streams, 2)?);
                let third = usize::from(u16le(streams, 4)?);
                let total = streams.len().checked_sub(6).ok_or(ZstdError::Corrupt)?;
                let fourth = total
                    .checked_sub(first)
                    .and_then(|v| v.checked_sub(second))
                    .and_then(|v| v.checked_sub(third))
                    .ok_or(ZstdError::Corrupt)?;
                let sizes = [first, second, third, fourth];
                let each = regenerated.div_ceil(4);
                let mut at = 6;
                for (index, size) in sizes.iter().copied().enumerate() {
                    let expected = if index == 3 {
                        regenerated
                            .checked_sub(each * 3)
                            .ok_or(ZstdError::Corrupt)?
                    } else {
                        each.min(regenerated)
                    };
                    let part = streams.get(at..at + size).ok_or(ZstdError::Truncated)?;
                    bytes.extend_from_slice(&decode_huffman_stream(&tree, part, expected)?);
                    at += size;
                }
                if at != streams.len() {
                    return Err(ZstdError::Corrupt);
                }
            }
            if bytes.len() != regenerated {
                return Err(ZstdError::Corrupt);
            }
            Ok(Literals {
                bytes,
                consumed: end,
                tree: Some(tree),
            })
        }
        _ => Err(ZstdError::Corrupt),
    }
}

fn predefined_ll() -> Result<SymbolTable> {
    const COUNTS: [i16; 36] = [
        4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1,
        1, 1, -1, -1, -1, -1,
    ];
    Ok(SymbolTable::Fse(FseTable::build(&COUNTS, 6)?))
}

fn predefined_ml() -> Result<SymbolTable> {
    const COUNTS: [i16; 53] = [
        1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
    ];
    Ok(SymbolTable::Fse(FseTable::build(&COUNTS, 6)?))
}

fn predefined_of() -> Result<SymbolTable> {
    const COUNTS: [i16; 29] = [
        1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
    ];
    Ok(SymbolTable::Fse(FseTable::build(&COUNTS, 5)?))
}

fn read_symbol_table(
    input: &[u8],
    mode: u8,
    max_accuracy: u32,
    max_symbols: usize,
    repeated: Option<&SymbolTable>,
) -> Result<(SymbolTable, usize)> {
    match mode {
        0 => Err(ZstdError::Unsupported),
        1 => {
            let symbol = *input.first().ok_or(ZstdError::Truncated)?;
            if usize::from(symbol) >= max_symbols {
                return Err(ZstdError::Corrupt);
            }
            Ok((SymbolTable::Rle(symbol), 1))
        }
        2 => {
            let (table, used) = read_fse_table(input, max_accuracy, max_symbols)?;
            Ok((SymbolTable::Fse(table), used))
        }
        3 => repeated
            .cloned()
            .map(|table| (table, 0))
            .ok_or(ZstdError::Corrupt),
        _ => Err(ZstdError::Corrupt),
    }
}

fn resolve_mode_table(
    input: &[u8],
    offset: &mut usize,
    mode: u8,
    kind: u8,
    repeated: Option<&SymbolTable>,
) -> Result<SymbolTable> {
    if mode == 0 {
        let table = match kind {
            0 => predefined_ll()?,
            1 => predefined_of()?,
            _ => predefined_ml()?,
        };
        return Ok(table);
    }
    let (max_accuracy, max_symbols) = match kind {
        0 => (9, 36),
        1 => (8, 32),
        _ => (9, 53),
    };
    let slice = input.get(*offset..).ok_or(ZstdError::Truncated)?;
    let (table, used) = read_symbol_table(slice, mode, max_accuracy, max_symbols, repeated)?;
    *offset = offset.checked_add(used).ok_or(ZstdError::Corrupt)?;
    Ok(table)
}

#[derive(Clone, Copy)]
struct Sequence {
    literals: usize,
    offset_value: u32,
    matches: usize,
}

fn decode_sequences(input: &[u8], tables: &mut FrameTables) -> Result<Vec<Sequence>> {
    let first = *input.first().ok_or(ZstdError::Truncated)?;
    let (count, mut offset) = match first {
        0 => return Ok(Vec::new()),
        value if value < 128 => (usize::from(value), 1),
        255 => {
            if input.len() < 3 {
                return Err(ZstdError::Truncated);
            }
            (
                usize::from(input[1]) + (usize::from(input[2]) << 8) + 0x7f00,
                3,
            )
        }
        value => {
            if input.len() < 2 {
                return Err(ZstdError::Truncated);
            }
            (((usize::from(value) - 128) << 8) + usize::from(input[1]), 2)
        }
    };
    if count > MAX_BLOCK_SIZE {
        return Err(ZstdError::OutputTooLarge);
    }
    let modes = *input.get(offset).ok_or(ZstdError::Truncated)?;
    offset += 1;
    if modes & 3 != 0 {
        return Err(ZstdError::Corrupt);
    }
    let ll_mode = modes >> 6;
    let of_mode = (modes >> 4) & 3;
    let ml_mode = (modes >> 2) & 3;
    let ll = resolve_mode_table(input, &mut offset, ll_mode, 0, tables.ll.as_ref())?;
    let of = resolve_mode_table(input, &mut offset, of_mode, 1, tables.of.as_ref())?;
    let ml = resolve_mode_table(input, &mut offset, ml_mode, 2, tables.ml.as_ref())?;
    let bitstream = input.get(offset..).ok_or(ZstdError::Truncated)?;
    let mut bits = BackwardBits::new(bitstream)?;
    let mut ll_state = ll.initial_state(&mut bits)?;
    let mut of_state = of.initial_state(&mut bits)?;
    let mut ml_state = ml.initial_state(&mut bits)?;
    let mut sequences = Vec::with_capacity(count);
    for index in 0..count {
        let ll_code = usize::from(ll.symbol(ll_state));
        let of_code = usize::from(of.symbol(of_state));
        let ml_code = usize::from(ml.symbol(ml_state));
        if ll_code >= LL_BASE.len() || ml_code >= ML_BASE.len() || of_code >= 32 {
            return Err(ZstdError::Corrupt);
        }
        let of_extra = bits.read_bits_u32(of_code)?;
        let offset_value = (1u32 << of_code)
            .checked_add(of_extra)
            .ok_or(ZstdError::Corrupt)?;
        let ml_extra = bits.read_bits_u32(usize::from(ML_BITS[ml_code]))?;
        let literals_extra = bits.read_bits_u32(usize::from(LL_BITS[ll_code]))?;
        let literals =
            usize::try_from(LL_BASE[ll_code] + literals_extra).map_err(|_| ZstdError::Corrupt)?;
        let matches =
            usize::try_from(ML_BASE[ml_code] + ml_extra).map_err(|_| ZstdError::Corrupt)?;
        sequences.push(Sequence {
            literals,
            offset_value,
            matches,
        });
        if index + 1 != count {
            ll_state = ll.update(ll_state, &mut bits)?;
            ml_state = ml.update(ml_state, &mut bits)?;
            of_state = of.update(of_state, &mut bits)?;
        }
    }
    if !bits.exhausted() {
        return Err(ZstdError::Corrupt);
    }
    tables.ll = Some(ll);
    tables.of = Some(of);
    tables.ml = Some(ml);
    Ok(sequences)
}

fn resolve_offset(repeats: &mut [u32; 3], offset_value: u32, literals_len: usize) -> Result<usize> {
    if offset_value == 0 {
        return Err(ZstdError::Corrupt);
    }
    let (offset, rotate) = if offset_value > 3 {
        (offset_value - 3, 0usize)
    } else if literals_len == 0 {
        match offset_value {
            1 => (repeats[1], 2),
            2 => (repeats[2], 3),
            3 => {
                let value = repeats[0].checked_sub(1).ok_or(ZstdError::Corrupt)?;
                (value, 0)
            }
            _ => return Err(ZstdError::Corrupt),
        }
    } else {
        match offset_value {
            1 => (repeats[0], 1),
            2 => (repeats[1], 2),
            3 => (repeats[2], 3),
            _ => return Err(ZstdError::Corrupt),
        }
    };
    if offset == 0 {
        return Err(ZstdError::Corrupt);
    }
    match rotate {
        0 => {
            repeats[2] = repeats[1];
            repeats[1] = repeats[0];
            repeats[0] = offset;
        }
        1 => {}
        2 => repeats.swap(0, 1),
        3 => {
            let third = repeats[2];
            repeats[2] = repeats[1];
            repeats[1] = repeats[0];
            repeats[0] = third;
        }
        _ => unreachable!(),
    }
    usize::try_from(offset).map_err(|_| ZstdError::Corrupt)
}

#[derive(Clone, Copy)]
struct DecodeBounds {
    window_size: usize,
    block_max: usize,
    max_output: usize,
}

fn execute_sequences(
    frame_output: &mut Vec<u8>,
    dictionary_len: usize,
    literals: &[u8],
    sequences: &[Sequence],
    tables: &mut FrameTables,
    bounds: DecodeBounds,
) -> Result<()> {
    let block_start = frame_output.len();
    let mut literal_at = 0usize;
    for sequence in sequences {
        let literal_end = literal_at
            .checked_add(sequence.literals)
            .ok_or(ZstdError::Corrupt)?;
        let literal_bytes = literals
            .get(literal_at..literal_end)
            .ok_or(ZstdError::Corrupt)?;
        frame_output.extend_from_slice(literal_bytes);
        literal_at = literal_end;
        if frame_output.len().saturating_sub(dictionary_len) > bounds.max_output
            || frame_output.len() - block_start > bounds.block_max
        {
            return Err(ZstdError::OutputTooLarge);
        }
        let offset = resolve_offset(
            &mut tables.repeat_offsets,
            sequence.offset_value,
            sequence.literals,
        )?;
        let produced = frame_output.len().saturating_sub(dictionary_len);
        // While total frame output has not passed Window_Size, the dictionary
        // prefix remains addressable even when the selected offset is larger
        // than Window_Size. Afterwards normal window rules apply to all
        // history. Without a dictionary this collapses to the ordinary test.
        if offset > frame_output.len()
            || (produced > bounds.window_size && offset > bounds.window_size)
        {
            return Err(ZstdError::Corrupt);
        }
        // Copy the match in place. Each chunk is bounded by the bytes already
        // available at `start`, so an overlapping match (offset < matches) is
        // replicated exactly as the byte-at-a-time loop did, and a
        // non-overlapping one becomes a single `memcpy`.
        let start = frame_output.len() - offset;
        let mut copied = 0usize;
        while copied < sequence.matches {
            let chunk = (sequence.matches - copied).min(frame_output.len() - start);
            frame_output.extend_from_within(start..start + chunk);
            copied += chunk;
        }
        if frame_output.len().saturating_sub(dictionary_len) > bounds.max_output
            || frame_output.len() - block_start > bounds.block_max
        {
            return Err(ZstdError::OutputTooLarge);
        }
    }
    if literal_at > literals.len() {
        return Err(ZstdError::Corrupt);
    }
    frame_output.extend_from_slice(&literals[literal_at..]);
    if frame_output.len().saturating_sub(dictionary_len) > bounds.max_output
        || frame_output.len() - block_start > bounds.block_max
    {
        return Err(ZstdError::OutputTooLarge);
    }
    Ok(())
}

fn decode_compressed_block(
    input: &[u8],
    frame_output: &mut Vec<u8>,
    tables: &mut FrameTables,
    dictionary_len: usize,
    bounds: DecodeBounds,
) -> Result<()> {
    let literals = decode_literals(input, tables.huffman.as_ref())?;
    if literals.consumed >= input.len() {
        return Err(ZstdError::Truncated);
    }
    if let Some(tree) = literals.tree {
        tables.huffman = Some(tree);
    }
    let sequences_input = &input[literals.consumed..];
    let sequences = decode_sequences(sequences_input, tables)?;
    execute_sequences(
        frame_output,
        dictionary_len,
        &literals.bytes,
        &sequences,
        tables,
        bounds,
    )
}

struct Dictionary {
    id: u32,
    formatted: bool,
    content: Vec<u8>,
    tables: FrameTables,
}

impl Dictionary {
    fn none() -> Self {
        Self {
            id: 0,
            formatted: false,
            content: Vec::new(),
            tables: FrameTables::default(),
        }
    }

    fn parse(input: &[u8]) -> Result<Self> {
        if input.len() > MAX_WINDOW_SIZE {
            return Err(ZstdError::OutputTooLarge);
        }
        if u32le(input, 0)? != DICTIONARY_MAGIC {
            if input.len() < 8 {
                return Err(ZstdError::Corrupt);
            }
            return Ok(Self {
                id: 0,
                formatted: false,
                content: input.to_vec(),
                tables: FrameTables::default(),
            });
        }
        let id = u32le(input, 4)?;
        if id == 0 {
            return Err(ZstdError::Corrupt);
        }
        let mut at = 8usize;
        let (huffman, used) = HuffmanTable::parse(input.get(at..).ok_or(ZstdError::Truncated)?)?;
        at = at.checked_add(used).ok_or(ZstdError::Corrupt)?;
        let (of, used) = read_fse_table(input.get(at..).ok_or(ZstdError::Truncated)?, 8, 32)?;
        at = at.checked_add(used).ok_or(ZstdError::Corrupt)?;
        let (ml, used) = read_fse_table(input.get(at..).ok_or(ZstdError::Truncated)?, 9, 53)?;
        at = at.checked_add(used).ok_or(ZstdError::Corrupt)?;
        let (ll, used) = read_fse_table(input.get(at..).ok_or(ZstdError::Truncated)?, 9, 36)?;
        at = at.checked_add(used).ok_or(ZstdError::Corrupt)?;
        let mut repeat_offsets = [0u32; 3];
        for repeat in &mut repeat_offsets {
            *repeat = u32le(input, at)?;
            at += 4;
        }
        if repeat_offsets
            .iter()
            .any(|&offset| offset == 0 || offset as usize >= input.len())
        {
            return Err(ZstdError::Corrupt);
        }
        let content = input.get(at..).ok_or(ZstdError::Truncated)?.to_vec();
        if content.is_empty() {
            return Err(ZstdError::Corrupt);
        }
        Ok(Self {
            id,
            formatted: true,
            content,
            tables: FrameTables {
                huffman: Some(huffman),
                ll: Some(SymbolTable::Fse(ll)),
                of: Some(SymbolTable::Fse(of)),
                ml: Some(SymbolTable::Fse(ml)),
                repeat_offsets,
            },
        })
    }
}

fn decode_frame(
    input: &[u8],
    mut offset: usize,
    output: &mut Vec<u8>,
    max_output: usize,
    dictionary: &Dictionary,
) -> Result<usize> {
    let (header, mut at) = parse_frame_header(input, offset)?;
    if header.dictionary_id != 0 {
        if !dictionary.formatted || dictionary.id != header.dictionary_id {
            return Err(ZstdError::DictionaryMismatch);
        }
        if header.dictionary_id <= 32767 || header.dictionary_id >= (1 << 31) {
            return Err(ZstdError::DictionaryMismatch);
        }
    }
    let mut frame_data = Vec::with_capacity(dictionary.content.len().min(MAX_WINDOW_SIZE));
    frame_data.extend_from_slice(&dictionary.content);
    let dictionary_len = frame_data.len();
    let remaining_output = max_output.saturating_sub(output.len());
    let block_max = header.window_size.clamp(1, MAX_BLOCK_SIZE);
    let mut tables = dictionary.tables.clone();
    loop {
        // The block header is three bytes. Reading four would reject a frame
        // that ends with an empty last block and no checksum, which is how
        // libzstd encodes empty input without a content checksum.
        let header_bytes = input.get(at..at + 3).ok_or(ZstdError::Truncated)?;
        let raw_header = u32::from(header_bytes[0])
            | u32::from(header_bytes[1]) << 8
            | u32::from(header_bytes[2]) << 16;
        at += 3;
        let last = raw_header & 1 != 0;
        let block_type = (raw_header >> 1) & 3;
        let block_size = usize::try_from(raw_header >> 3).map_err(|_| ZstdError::Corrupt)?;
        if block_size > block_max {
            return Err(ZstdError::Corrupt);
        }
        match block_type {
            0 => {
                let bytes = input.get(at..at + block_size).ok_or(ZstdError::Truncated)?;
                frame_data.extend_from_slice(bytes);
                at += block_size;
            }
            1 => {
                let byte = *input.get(at).ok_or(ZstdError::Truncated)?;
                at += 1;
                frame_data.resize(frame_data.len() + block_size, byte);
            }
            2 => {
                let block = input.get(at..at + block_size).ok_or(ZstdError::Truncated)?;
                decode_compressed_block(
                    block,
                    &mut frame_data,
                    &mut tables,
                    dictionary_len,
                    DecodeBounds {
                        window_size: header.window_size,
                        block_max,
                        max_output: remaining_output,
                    },
                )?;
                at += block_size;
            }
            _ => return Err(ZstdError::Corrupt),
        }
        if frame_data.len().saturating_sub(dictionary_len) > remaining_output {
            return Err(ZstdError::OutputTooLarge);
        }
        if last {
            break;
        }
    }
    let produced = frame_data.len() - dictionary_len;
    if let Some(expected) = header.content_size
        && expected != produced as u64
    {
        return Err(ZstdError::Corrupt);
    }
    if header.checksum {
        let stored = u32le(input, at)?;
        at += 4;
        let actual = xxhash64::hash(&frame_data[dictionary_len..]);
        if stored != actual as u32 {
            return Err(ZstdError::ChecksumMismatch);
        }
    }
    output.extend_from_slice(&frame_data[dictionary_len..]);
    offset = at;
    Ok(offset)
}

fn decode_impl(input: &[u8], max_output: usize, dictionary: Option<&[u8]>) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Err(ZstdError::Truncated);
    }
    let dictionary = match dictionary {
        Some(bytes) => Dictionary::parse(bytes)?,
        None => Dictionary::none(),
    };
    let mut output = Vec::new();
    let mut offset = 0usize;
    while offset < input.len() {
        let magic = u32le(input, offset)?;
        if (SKIPPABLE_MAGIC_START..=SKIPPABLE_MAGIC_END).contains(&magic) {
            let size =
                usize::try_from(u32le(input, offset + 4)?).map_err(|_| ZstdError::Corrupt)?;
            let end = offset
                .checked_add(8)
                .and_then(|base| base.checked_add(size))
                .ok_or(ZstdError::Corrupt)?;
            if end > input.len() {
                return Err(ZstdError::Truncated);
            }
            offset = end;
            continue;
        }
        if magic != MAGIC {
            return Err(ZstdError::Corrupt);
        }
        offset = decode_frame(input, offset + 4, &mut output, max_output, &dictionary)?;
    }
    Ok(output)
}

/// Decode a concatenated Zstandard frame sequence, including skippable frames.
///
/// The returned plaintext is capped at `max_output` bytes. A frame requiring a
/// window larger than Xenora's fixed 64 MiB implementation limit is rejected
/// before allocation.
pub fn decode_bounded(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    decode_impl(input, max_output, None)
}

/// Decode with an out-of-band raw or formatted RFC 8878 dictionary.
pub fn decode_with_dictionary_bounded(
    input: &[u8],
    max_output: usize,
    dictionary: &[u8],
) -> Result<Vec<u8>> {
    decode_impl(input, max_output, Some(dictionary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_header(fcs: usize) -> Vec<u8> {
        assert!(fcs < 256);
        vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, fcs as u8]
    }

    #[test]
    fn frame_ending_at_an_empty_last_block_header() {
        // `zstd -c --no-check` of an empty file: single segment, content size
        // 0, no checksum, and a last raw block of size 0 that is the final
        // three bytes of the input.
        let frame = [0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00];
        assert_eq!(decode_bounded(&frame, 0).unwrap(), b"");
        assert_eq!(decode_bounded(&frame, 16).unwrap(), b"");
        // One byte short is still truncated.
        assert_eq!(decode_bounded(&frame[..8], 16), Err(ZstdError::Truncated));
        // The same frame followed by a second frame.
        let mut two = frame.to_vec();
        two.extend_from_slice(&frame_header(3));
        two.extend_from_slice(&[25, 0, 0]);
        two.extend_from_slice(b"abc");
        assert_eq!(decode_bounded(&two, 16).unwrap(), b"abc");
    }

    #[test]
    fn raw_single_segment_frame() {
        let mut frame = frame_header(3);
        frame.extend_from_slice(&[25, 0, 0]);
        frame.extend_from_slice(b"abc");
        assert_eq!(decode_bounded(&frame, 16).unwrap(), b"abc");
    }

    #[test]
    fn rle_frame_and_concatenated_skippable() {
        let mut frame = frame_header(4);
        frame.extend_from_slice(&[35, 0, 0]);
        frame.push(b'x');
        let mut stream = vec![0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];
        stream.extend_from_slice(&frame);
        assert_eq!(decode_bounded(&stream, 16).unwrap(), b"xxxx");
    }

    fn raw_frame_with_fcs(field_size: usize, size: usize) -> (Vec<u8>, Vec<u8>) {
        assert!(size <= 128 * 1024);
        let flag = match field_size {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => unreachable!(),
        };
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, (flag << 6) | 0x20];
        match field_size {
            1 => frame.push(size as u8),
            2 => frame.extend_from_slice(&(size as u16).checked_sub(256).unwrap().to_le_bytes()),
            4 => frame.extend_from_slice(&(size as u32).to_le_bytes()),
            8 => frame.extend_from_slice(&(size as u64).to_le_bytes()),
            _ => unreachable!(),
        }
        let header = ((size as u32) << 3) | 1;
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        let plain: Vec<u8> = (0..size)
            .map(|index| (index * 17 + index / 7) as u8)
            .collect();
        frame.extend_from_slice(&plain);
        (frame, plain)
    }

    #[test]
    fn frame_content_size_field_widths_are_decoded() {
        for (field_size, size) in [(1, 17), (2, 300), (4, 70_000), (8, 70_001)] {
            let (frame, plain) = raw_frame_with_fcs(field_size, size);
            assert_eq!(decode_bounded(&frame, size).unwrap(), plain);
        }
    }

    #[test]
    fn window_descriptor_and_dictionary_id_widths_are_decoded() {
        // exponent 2, mantissa 5: 2^12 + 5 * (2^12 / 8) = 6656.
        let (header, used) = parse_frame_header(&[0x00, 0x15], 0).unwrap();
        assert_eq!(header.window_size, 6656);
        assert_eq!(header.content_size, None);
        assert_eq!(used, 2);

        for (did_bits, bytes, expected) in [
            (1u8, vec![0x7u8], 7u32),
            (2u8, vec![0x00, 0x80], 32768),
            (3u8, vec![0x42, 0x42, 0x42, 0x42], 0x4242_4242),
        ] {
            let mut input = vec![0x20 | did_bits];
            input.extend_from_slice(&bytes);
            input.push(1); // one-byte frame content size
            let (header, used) = parse_frame_header(&input, 0).unwrap();
            assert_eq!(header.dictionary_id, expected);
            assert_eq!(header.content_size, Some(1));
            assert_eq!(used, 1 + bytes.len() + 1);
        }
    }

    fn compressed_frame(blocks: &[&[u8]], content_size: usize) -> Vec<u8> {
        // Use a 1 KiB window rather than a single-segment frame: compressed
        // block size is bounded by Window_Size even when the regenerated
        // output is only a few bytes. The four-byte FCS keeps exact checking.
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x00];
        frame.extend_from_slice(&(content_size as u32).to_le_bytes());
        for (index, block) in blocks.iter().enumerate() {
            let last = u32::from(index + 1 == blocks.len());
            let header = ((block.len() as u32) << 3) | 4 | last;
            frame.extend_from_slice(&header.to_le_bytes()[..3]);
            frame.extend_from_slice(block);
        }
        frame
    }

    #[test]
    fn rle_and_repeat_sequence_table_modes_are_decoded() {
        // Two RLE-coded sequences: one literal then a three-byte match each.
        // The all-RLE tables consume no FSE state bits; 0x01 is the empty
        // backward bitstream containing only its sentinel bit.
        let rle_block = [0x10, b'a', b'b', 2, 0x54, 1, 0, 0, 1];
        let frame = compressed_frame(&[&rle_block], 8);
        assert_eq!(decode_bounded(&frame, 16).unwrap(), b"aaaabbbb");

        // The first compressed block installs those same RLE tables. The
        // second uses mode 3 (Repeat) independently for LL, OF and ML, so it
        // carries no table description bytes at all.
        let first_block = [0x08, b'a', 1, 0x54, 1, 0, 0, 1];
        let repeat_block = [0x08, b'b', 1, 0xfc, 1];
        let frame = compressed_frame(&[&first_block, &repeat_block], 8);
        assert_eq!(decode_bounded(&frame, 16).unwrap(), b"aaaabbbb");
    }

    #[test]
    fn resource_bomb_shapes_are_rejected_before_allocation() {
        // Non-single-segment frame: no content size, maximum window descriptor.
        let huge_window = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0xff];
        assert_eq!(
            decode_bounded(&huge_window, usize::MAX),
            Err(ZstdError::OutputTooLarge)
        );
        // Single-segment window one byte, then a two-byte block: the RFC block
        // maximum is clamped by the window and rejects this before output growth.
        let mut oversized_block = frame_header(1);
        oversized_block.extend_from_slice(&[17, 0, 0]);
        oversized_block.extend_from_slice(b"ab");
        assert_eq!(
            decode_bounded(&oversized_block, 16),
            Err(ZstdError::Corrupt)
        );

        // A zero-literal repeat code selects Repeated_Offset2 (initially 4);
        // with no frame or dictionary history it is a bounded corruption, not
        // a negative/zero offset or an out-of-bounds read.
        let repeat_bomb = [0x00, 1, 0x54, 0, 0, 0, 1];
        let frame = compressed_frame(&[&repeat_bomb], 3);
        assert_eq!(decode_bounded(&frame, 16), Err(ZstdError::Corrupt));
    }

    type ShapeCounts = std::collections::BTreeMap<(u32, bool), usize>;
    type ModeCounts = std::collections::BTreeMap<(u8, u8, u8), usize>;

    fn sequence_stats(name: &str) -> (ShapeCounts, ModeCounts) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/");
        let input = std::fs::read(format!("{path}{name}.zst")).unwrap();
        assert_eq!(u32le(&input, 0).unwrap(), MAGIC);
        let (_header, mut at) = parse_frame_header(&input, 4).unwrap();
        let mut tables = FrameTables::default();
        let mut counts = std::collections::BTreeMap::new();
        let mut modes_seen = std::collections::BTreeMap::new();
        loop {
            let raw_header = u32le(&input, at).unwrap() & 0x00ff_ffff;
            at += 3;
            let last = raw_header & 1 != 0;
            let kind = (raw_header >> 1) & 3;
            let size = (raw_header >> 3) as usize;
            if kind == 2 {
                let block = &input[at..at + size];
                let literals = decode_literals(block, tables.huffman.as_ref()).unwrap();
                if let Some(tree) = literals.tree {
                    tables.huffman = Some(tree);
                }
                let sequences_input = &block[literals.consumed..];
                if let Some(&first) = sequences_input.first() {
                    let table_at = match first {
                        0 => None,
                        value if value < 128 => Some(1),
                        255 => Some(3),
                        _ => Some(2),
                    };
                    if let Some(table_at) = table_at {
                        let modes = sequences_input[table_at];
                        *modes_seen
                            .entry((modes >> 6, (modes >> 4) & 3, (modes >> 2) & 3))
                            .or_insert(0usize) += 1;
                    }
                }
                let sequences = decode_sequences(sequences_input, &mut tables).unwrap();
                for sequence in sequences {
                    *counts
                        .entry((sequence.offset_value, sequence.literals == 0))
                        .or_insert(0) += 1;
                }
            }
            at += size;
            if last {
                break;
            }
        }
        (counts, modes_seen)
    }

    #[test]
    fn cli_vectors_exercise_every_repeat_offset_shape() {
        let mut combined = std::collections::BTreeMap::new();
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/");
        let mut names = vec![
            "small".to_owned(),
            "medium".to_owned(),
            "large".to_owned(),
            "treeless".to_owned(),
        ];
        for entry in std::fs::read_dir(root).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name.starts_with("repeat") && name.ends_with(".zst") {
                names.push(name.trim_end_matches(".zst").to_owned());
            }
        }
        for name in names {
            let (counts, _) = sequence_stats(&name);
            for (key, count) in counts {
                if key.0 <= 3 {
                    *combined.entry(key).or_insert(0usize) += count;
                }
            }
        }
        for literals_zero in [false, true] {
            for offset_value in 1..=3 {
                assert!(
                    combined
                        .get(&(offset_value, literals_zero))
                        .copied()
                        .unwrap_or(0)
                        > 0,
                    "missing offset_value={offset_value} literals_zero={literals_zero}; repeat counts={combined:?}"
                );
            }
        }
    }

    #[test]
    fn cli_vectors_cover_predefined_and_custom_fse_sequence_modes() {
        let mut combined = std::collections::BTreeMap::new();
        for name in ["small", "medium", "large", "treeless", "repeatcoverage"] {
            let (_, modes) = sequence_stats(name);
            for (key, count) in modes {
                *combined.entry(key).or_insert(0usize) += count;
            }
        }
        for position in 0..3 {
            assert!(
                combined
                    .keys()
                    .any(|modes| [modes.0, modes.1, modes.2][position] == 0),
                "missing predefined sequence table mode at position {position}: {combined:?}"
            );
            assert!(
                combined
                    .keys()
                    .any(|modes| [modes.0, modes.1, modes.2][position] == 2),
                "missing custom FSE sequence table mode at position {position}: {combined:?}"
            );
        }
    }

    #[test]
    fn reserved_bit_and_checksum_are_rejected() {
        let mut frame = frame_header(1);
        frame[4] |= 0x08;
        assert_eq!(decode_bounded(&frame, 16), Err(ZstdError::Corrupt));
        let mut frame = frame_header(1);
        frame[4] |= 0x04;
        frame.extend_from_slice(&[9, 0, 0]);
        frame.push(b'a');
        frame.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode_bounded(&frame, 16), Err(ZstdError::ChecksumMismatch));
    }
}
