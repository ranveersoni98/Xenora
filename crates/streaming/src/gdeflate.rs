// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded clean-room GDeflate tiled-stream decoding.
//!
//! This original scalar Rust model follows the expired public IETF draft
//! `draft-uralsky-gdeflate-00`, RFC 1951, and Microsoft's public GDeflate
//! format description. It implements the 32-lane scheduling and packet-order
//! rules exactly, but performs the lanes sequentially on the CPU. No reference
//! decoder code is copied or translated here.

#![forbid(unsafe_code)]

use std::fmt;

pub const GDEFLATE_TILE_SIZE: usize = 64 * 1024;
pub const MAX_GDEFLATE_INPUT_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_GDEFLATE_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const LANES: usize = 32;
const MAX_TILES: usize = MAX_GDEFLATE_OUTPUT_BYTES / GDEFLATE_TILE_SIZE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GDeflateError {
    InputSizeLimit,
    OutputSizeLimit,
    Truncated,
    InvalidHeader,
    InvalidTileTable,
    PacketOutOfRange,
    InvalidBlockType,
    InvalidHuffmanCode,
    InvalidCodeLengths,
    InvalidSymbol,
    InvalidDistance,
    OutputOverflow,
    OutputSizeMismatch,
    Allocation,
}

impl fmt::Display for GDeflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InputSizeLimit => "GDeflate input exceeds the decoder bound",
            Self::OutputSizeLimit => "GDeflate output exceeds the decoder bound",
            Self::Truncated => "truncated GDeflate stream",
            Self::InvalidHeader => "invalid GDeflate tile-stream header",
            Self::InvalidTileTable => "invalid GDeflate tile table",
            Self::PacketOutOfRange => "GDeflate lane packet lies outside its tile",
            Self::InvalidBlockType => "invalid GDeflate block type",
            Self::InvalidHuffmanCode => "invalid GDeflate Huffman code",
            Self::InvalidCodeLengths => "invalid GDeflate Huffman code lengths",
            Self::InvalidSymbol => "invalid GDeflate symbol",
            Self::InvalidDistance => "invalid GDeflate copy distance",
            Self::OutputOverflow => "GDeflate output would exceed its tile",
            Self::OutputSizeMismatch => "GDeflate tile produced the wrong output size",
            Self::Allocation => "could not allocate bounded GDeflate output",
        };
        f.write_str(text)
    }
}
impl std::error::Error for GDeflateError {}

type Result<T> = std::result::Result<T, GDeflateError>;

#[derive(Clone, Copy, Default)]
struct Lane {
    bits: u64,
    count: u32,
}

struct BitLanes<'a> {
    data: &'a [u8],
    lanes: [Lane; LANES],
    packet: usize,
}

impl<'a> BitLanes<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() < 4 * LANES {
            return Err(GDeflateError::Truncated);
        }
        let mut lanes = [Lane::default(); LANES];
        let mut packet = 0;
        for lane in &mut lanes {
            lane.bits = u64::from(Self::word_at(data, packet)?);
            lane.count = 32;
            packet += 1;
        }
        Ok(Self {
            data,
            lanes,
            packet,
        })
    }

    fn word_at(data: &[u8], packet: usize) -> Result<u32> {
        let at = packet
            .checked_mul(4)
            .ok_or(GDeflateError::PacketOutOfRange)?;
        if at >= data.len() {
            return Err(GDeflateError::PacketOutOfRange);
        }
        let mut word = [0u8; 4];
        for (index, byte) in word.iter_mut().enumerate() {
            if let Some(&value) = data.get(at + index) {
                *byte = value;
            }
        }
        Ok(u32::from_le_bytes(word))
    }

    fn finish_field(&mut self, lane: usize) -> Result<()> {
        // The format reserves the next packet as soon as a lane falls below
        // 32 valid bits, immediately after that lane finishes an atomic field.
        if self.lanes[lane].count < 32 {
            let word = Self::word_at(self.data, self.packet)?;
            self.packet += 1;
            let state = &mut self.lanes[lane];
            state.bits |= u64::from(word) << state.count;
            state.count += 32;
        }
        Ok(())
    }

    fn bits(&mut self, lane: usize, count: u32) -> Result<u32> {
        debug_assert!(count <= 31);
        let state = &mut self.lanes[lane];
        if state.count < count {
            return Err(GDeflateError::PacketOutOfRange);
        }
        let value = (state.bits & ((1u64 << count) - 1)) as u32;
        state.bits >>= count;
        state.count -= count;
        Ok(value)
    }

    fn bit(&mut self, lane: usize) -> Result<u32> {
        // Huffman-code bits are still part of the same already-refilled field
        // when decode_symbol calls this; single-bit use is limited to tree decoding.
        let state = &mut self.lanes[lane];
        if state.count == 0 {
            return Err(GDeflateError::PacketOutOfRange);
        }
        let value = (state.bits & 1) as u32;
        state.bits >>= 1;
        state.count -= 1;
        Ok(value)
    }
}

#[derive(Debug)]
struct Huffman {
    counts: [u16; 16],
    first: [u16; 16],
    symbols: Vec<u16>,
    single: Option<u16>,
}

impl Huffman {
    fn build(lengths: &[u8], allow_empty: bool) -> Result<Option<Self>> {
        let mut counts = [0u16; 16];
        let mut used = 0usize;
        let mut single = None;
        for (symbol, &length) in lengths.iter().enumerate() {
            if length > 15 {
                return Err(GDeflateError::InvalidCodeLengths);
            }
            if length != 0 {
                counts[usize::from(length)] += 1;
                used += 1;
                single = Some(symbol as u16);
            }
        }
        if used == 0 {
            return if allow_empty {
                Ok(None)
            } else {
                Err(GDeflateError::InvalidHuffmanCode)
            };
        }
        let mut kraft = 0u32;
        for (length, &count) in counts.iter().enumerate().skip(1) {
            kraft += u32::from(count) << (15 - length);
        }
        if kraft > (1 << 15) {
            return Err(GDeflateError::InvalidHuffmanCode);
        }
        let complete = kraft == (1 << 15);
        let single_length_one = used == 1 && lengths[usize::from(single.unwrap())] == 1;
        if !complete && !single_length_one {
            return Err(GDeflateError::InvalidHuffmanCode);
        }
        let mut first = [0u16; 16];
        let mut offsets = [0usize; 17];
        let mut code = 0u32;
        for length in 1..=15 {
            first[length] = code as u16;
            code = (code + u32::from(counts[length])) << 1;
            offsets[length + 1] = offsets[length] + usize::from(counts[length]);
        }
        let mut symbols = vec![0u16; used];
        let mut fill = offsets;
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let slot = fill[usize::from(length)];
                symbols[slot] = symbol as u16;
                fill[usize::from(length)] += 1;
            }
        }
        Ok(Some(Self {
            counts,
            first,
            symbols,
            single: single_length_one.then_some(single.unwrap()),
        }))
    }

    fn decode(&self, lanes: &mut BitLanes<'_>, lane: usize) -> Result<u16> {
        if let Some(symbol) = self.single {
            lanes.bit(lane)?;
            return Ok(symbol);
        }
        let mut code = 0u32;
        let mut index = 0usize;
        for length in 1..=15 {
            code = (code << 1) | lanes.bit(lane)?;
            let count = u32::from(self.counts[length]);
            let first = u32::from(self.first[length]);
            if code >= first && code < first + count {
                return Ok(self.symbols[index + usize::try_from(code - first).unwrap()]);
            }
            index += count as usize;
        }
        Err(GDeflateError::InvalidHuffmanCode)
    }
}

const LENGTH_BASE: [u32; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 3,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 16,
];
const DIST_BASE: [u32; 32] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577, 32769, 49153,
];
const DIST_EXTRA: [u32; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14,
];

fn static_tables() -> Result<&'static (Huffman, Huffman)> {
    static TABLES: std::sync::OnceLock<std::result::Result<(Huffman, Huffman), GDeflateError>> =
        std::sync::OnceLock::new();
    match TABLES.get_or_init(|| {
        let mut lit = [0u8; 288];
        for (index, length) in lit.iter_mut().enumerate() {
            *length = match index {
                0..=143 => 8,
                144..=255 => 9,
                256..=279 => 7,
                _ => 8,
            };
        }
        let dist = [5u8; 32];
        Ok((
            Huffman::build(&lit, false)?.unwrap(),
            Huffman::build(&dist, false)?.unwrap(),
        ))
    }) {
        Ok(tables) => Ok(tables),
        Err(error) => Err(*error),
    }
}

fn precode(lanes: &mut BitLanes<'_>, lane: usize, huffman: &Huffman) -> Result<u16> {
    huffman.decode(lanes, lane)
}

impl<'a> BitLanes<'a> {
    fn bits_continuation(&mut self, lane: usize, count: u32) -> Result<u32> {
        let state = &mut self.lanes[lane];
        if state.count < count {
            return Err(GDeflateError::PacketOutOfRange);
        }
        let value = (state.bits & ((1u64 << count) - 1)) as u32;
        state.bits >>= count;
        state.count -= count;
        Ok(value)
    }
}

#[derive(Clone, Copy, Default)]
struct PendingMatch {
    active: bool,
    position: usize,
    length: usize,
}

fn copy_match(output: &mut [u8], position: usize, length: usize, distance: usize) -> Result<()> {
    if distance == 0 || distance > position {
        return Err(GDeflateError::InvalidDistance);
    }
    if position
        .checked_add(length)
        .is_none_or(|end| end > output.len())
    {
        return Err(GDeflateError::OutputOverflow);
    }
    // Short matches are cheaper as the plain loop than as a library move.
    const CHUNKED_COPY_MIN: usize = 64;
    if length < CHUNKED_COPY_MIN {
        for index in 0..length {
            output[position + index] = output[position + index - distance];
        }
        return Ok(());
    }
    if distance >= length {
        // The whole match is existing history: one move.
        output.copy_within(position - distance..position - distance + length, position);
        return Ok(());
    }
    // Overlapping match: copy one full period, then double the initialized
    // run. `copied` stays a multiple of the period, and every source range
    // ends where its destination starts, so the copies reproduce the forward
    // byte-by-byte semantics exactly.
    output.copy_within(position - distance..position, position);
    let mut copied = distance;
    while copied < length {
        let count = copied.min(length - copied);
        output.copy_within(position..position + count, position + copied);
        copied += count;
    }
    Ok(())
}

fn dynamic_tables(lanes: &mut BitLanes<'_>) -> Result<(Huffman, Option<Huffman>)> {
    let header = lanes.bits(0, 14)?;
    lanes.finish_field(0)?;
    let hlit = usize::try_from(header & 31).unwrap() + 257;
    let hdist = usize::try_from((header >> 5) & 31).unwrap() + 1;
    let hclen = usize::try_from((header >> 10) & 15).unwrap() + 4;
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut pre_lengths = [0u8; 19];
    for lane in 0..hclen {
        pre_lengths[ORDER[lane]] = lanes.bits(lane, 3)? as u8;
        lanes.finish_field(lane)?;
    }
    let pre = Huffman::build(&pre_lengths, false)?.unwrap();
    let total = hlit + hdist;
    let mut lengths = Vec::new();
    lengths
        .try_reserve_exact(total)
        .map_err(|_| GDeflateError::Allocation)?;
    let mut symbol_index = 0usize;
    while lengths.len() < total {
        let lane = symbol_index % LANES;
        let symbol = precode(lanes, lane, &pre)?;
        match symbol {
            0..=15 => lengths.push(symbol as u8),
            16 => {
                let previous = *lengths.last().ok_or(GDeflateError::InvalidCodeLengths)?;
                let repeat = 3 + usize::try_from(lanes.bits_continuation(lane, 2)?).unwrap();
                if lengths.len() + repeat > total {
                    return Err(GDeflateError::InvalidCodeLengths);
                }
                lengths.extend(std::iter::repeat_n(previous, repeat));
            }
            17 | 18 => {
                let extra = if symbol == 17 { 3 } else { 7 };
                let base = if symbol == 17 { 3 } else { 11 };
                let repeat = base + usize::try_from(lanes.bits_continuation(lane, extra)?).unwrap();
                if lengths.len() + repeat > total {
                    return Err(GDeflateError::InvalidCodeLengths);
                }
                lengths.extend(std::iter::repeat_n(0, repeat));
            }
            _ => return Err(GDeflateError::InvalidCodeLengths),
        }
        lanes.finish_field(lane)?;
        symbol_index += 1;
    }
    if hlit > 286 && (lengths[286] != 0 || (hlit > 287 && lengths[287] != 0)) {
        return Err(GDeflateError::InvalidCodeLengths);
    }
    if lengths[256] == 0 {
        return Err(GDeflateError::InvalidCodeLengths);
    }
    let lit = Huffman::build(&lengths[..hlit], false)?.unwrap();
    let dist = Huffman::build(&lengths[hlit..], true)?;
    Ok((lit, dist))
}

fn compressed_block(
    lanes: &mut BitLanes<'_>,
    output: &mut [u8],
    produced: &mut usize,
    lit: &Huffman,
    dist: Option<&Huffman>,
) -> Result<()> {
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Mode {
        Lit,
        Dist,
    }
    let mut modes = [Mode::Lit; LANES];
    let mut pending = [PendingMatch::default(); LANES];
    let mut end_seen = false;
    loop {
        let mut end_this_round = false;
        for lane in 0..LANES {
            if modes[lane] == Mode::Dist {
                let distance_code = dist.ok_or(GDeflateError::InvalidSymbol)?;
                let symbol = distance_code.decode(lanes, lane)?;
                if usize::from(symbol) >= DIST_BASE.len() {
                    return Err(GDeflateError::InvalidSymbol);
                }
                let index = usize::from(symbol);
                let extra = lanes.bits_continuation(lane, DIST_EXTRA[index])?;
                let distance = (DIST_BASE[index] + extra) as usize;
                let pending_match = pending[lane];
                if !pending_match.active {
                    return Err(GDeflateError::InvalidSymbol);
                }
                copy_match(
                    output,
                    pending_match.position,
                    pending_match.length,
                    distance,
                )?;
                pending[lane].active = false;
                modes[lane] = Mode::Lit;
                lanes.finish_field(lane)?;
                continue;
            }
            if end_this_round {
                continue;
            }
            let symbol = lit.decode(lanes, lane)?;
            match symbol {
                0..=255 => {
                    if *produced >= output.len() {
                        return Err(GDeflateError::OutputOverflow);
                    }
                    output[*produced] = symbol as u8;
                    *produced += 1;
                }
                256 => {
                    end_this_round = true;
                    end_seen = true;
                }
                257..=285 => {
                    let index = usize::from(symbol - 257);
                    let extra = lanes.bits_continuation(lane, LENGTH_EXTRA[index])?;
                    let length = (LENGTH_BASE[index] + extra) as usize;
                    if produced
                        .checked_add(length)
                        .is_none_or(|end| end > output.len())
                    {
                        return Err(GDeflateError::OutputOverflow);
                    }
                    pending[lane] = PendingMatch {
                        active: true,
                        position: *produced,
                        length,
                    };
                    *produced += length;
                    modes[lane] = Mode::Dist;
                }
                _ => return Err(GDeflateError::InvalidSymbol),
            }
            lanes.finish_field(lane)?;
        }
        if end_seen {
            // Run exactly one distance-only round for matches whose length was
            // read in the end-of-block round. Earlier distances already ran in
            // normal lane order before the end marker was processed.
            for lane in 0..LANES {
                if modes[lane] == Mode::Dist {
                    let distance_code = dist.ok_or(GDeflateError::InvalidSymbol)?;
                    let symbol = distance_code.decode(lanes, lane)? as usize;
                    if symbol >= DIST_BASE.len() {
                        return Err(GDeflateError::InvalidSymbol);
                    }
                    let extra = lanes.bits_continuation(lane, DIST_EXTRA[symbol])?;
                    let distance = (DIST_BASE[symbol] + extra) as usize;
                    let pending_match = pending[lane];
                    copy_match(
                        output,
                        pending_match.position,
                        pending_match.length,
                        distance,
                    )?;
                    pending[lane].active = false;
                    modes[lane] = Mode::Lit;
                    lanes.finish_field(lane)?;
                }
            }
            if pending.iter().any(|pending| pending.active) {
                return Err(GDeflateError::InvalidSymbol);
            }
            return Ok(());
        }
    }
}

fn decode_tile(data: &[u8], output: &mut [u8]) -> Result<()> {
    let mut lanes = BitLanes::new(data)?;
    let mut produced = 0usize;
    loop {
        let header = lanes.bits(0, 3)?;
        lanes.finish_field(0)?;
        let final_block = header & 1 != 0;
        match (header >> 1) & 3 {
            0 => {
                let length = lanes.bits(0, 16)? as usize;
                lanes.finish_field(0)?;
                if produced
                    .checked_add(length)
                    .is_none_or(|end| end > output.len())
                {
                    return Err(GDeflateError::OutputOverflow);
                }
                for index in 0..length {
                    let lane = index % LANES;
                    output[produced + index] = lanes.bits(lane, 8)? as u8;
                    lanes.finish_field(lane)?;
                }
                produced += length;
            }
            1 => {
                let (lit, dist) = static_tables()?;
                compressed_block(&mut lanes, output, &mut produced, lit, Some(dist))?;
            }
            2 => {
                let (lit, dist) = dynamic_tables(&mut lanes)?;
                compressed_block(&mut lanes, output, &mut produced, &lit, dist.as_ref())?;
            }
            _ => return Err(GDeflateError::InvalidBlockType),
        }
        if final_block {
            break;
        }
    }
    if produced != output.len() {
        return Err(GDeflateError::OutputSizeMismatch);
    }
    Ok(())
}

/// Decode one public tiled GDeflate stream and return its exact plaintext.
pub fn decode_gdeflate(input: &[u8]) -> Result<Vec<u8>> {
    if input.len() > MAX_GDEFLATE_INPUT_BYTES {
        return Err(GDeflateError::InputSizeLimit);
    }
    if input.len() < 8 {
        return Err(GDeflateError::Truncated);
    }
    if input[0] != 4 || input[1] != (4u8 ^ 0xff) {
        return Err(GDeflateError::InvalidHeader);
    }
    let tiles = usize::from(u16::from_le_bytes([input[2], input[3]]));
    if tiles == 0 || tiles > MAX_TILES {
        return Err(GDeflateError::InvalidHeader);
    }
    let packed = u32::from_le_bytes(input[4..8].try_into().unwrap());
    if packed & 3 != 1 || packed >> 20 != 0 {
        return Err(GDeflateError::InvalidHeader);
    }
    let last_size = usize::try_from((packed >> 2) & 0x3ffff).unwrap();
    if last_size > GDEFLATE_TILE_SIZE {
        return Err(GDeflateError::InvalidHeader);
    }
    let final_size = if last_size == 0 {
        GDEFLATE_TILE_SIZE
    } else {
        last_size
    };
    let output_size = (tiles - 1)
        .checked_mul(GDEFLATE_TILE_SIZE)
        .and_then(|size| size.checked_add(final_size))
        .ok_or(GDeflateError::OutputSizeLimit)?;
    if output_size > MAX_GDEFLATE_OUTPUT_BYTES {
        return Err(GDeflateError::OutputSizeLimit);
    }
    let table_bytes = tiles
        .checked_mul(4)
        .ok_or(GDeflateError::InvalidTileTable)?;
    let table_end = 8usize
        .checked_add(table_bytes)
        .ok_or(GDeflateError::InvalidTileTable)?;
    if input.len() < table_end {
        return Err(GDeflateError::Truncated);
    }
    let mut entries = Vec::with_capacity(tiles);
    for index in 0..tiles {
        let at = 8 + 4 * index;
        entries.push(u32::from_le_bytes(input[at..at + 4].try_into().unwrap()) as usize);
    }
    let available = input.len() - table_end;
    if tiles > 1 && !entries[1..].windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(GDeflateError::InvalidTileTable);
    }
    // Exact consumption, like every sibling decoder in this crate: the
    // final tile starts at entries[tiles - 1] (0 for a single tile) and
    // is entries[0] bytes long, so the stream must end exactly there.
    // Trailing bytes mean a corrupt or mis-sized source range, not a
    // longer stream to ignore silently.
    let last_start = if tiles == 1 { 0 } else { entries[tiles - 1] };
    let expected_end = table_end
        .checked_add(last_start)
        .and_then(|start| start.checked_add(entries[0]))
        .ok_or(GDeflateError::InvalidTileTable)?;
    if expected_end != input.len() {
        return Err(GDeflateError::InvalidTileTable);
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(output_size)
        .map_err(|_| GDeflateError::Allocation)?;
    output.resize(output_size, 0);
    for tile in 0..tiles {
        let start = if tile == 0 { 0 } else { entries[tile] };
        let compressed_len = if tile + 1 == tiles {
            entries[0]
        } else if tile == 0 {
            entries[1]
        } else {
            entries[tile + 1]
                .checked_sub(entries[tile])
                .ok_or(GDeflateError::InvalidTileTable)?
        };
        if compressed_len < 4 * LANES
            || start
                .checked_add(compressed_len)
                .is_none_or(|end| end > available)
        {
            return Err(GDeflateError::InvalidTileTable);
        }
        let expected = if tile + 1 == tiles {
            final_size
        } else {
            GDEFLATE_TILE_SIZE
        };
        let at = table_end + start;
        let output_at = tile * GDEFLATE_TILE_SIZE;
        decode_tile(
            &input[at..at + compressed_len],
            &mut output[output_at..output_at + expected],
        )?;
    }
    Ok(output)
}
