// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room Zstandard encoder implementing RFC 8878.
//!
//! The encoder is written from the public RFC text and uses no host Zstandard
//! library. It is deliberately simple rather than fast: a level-parameterized
//! hash-chain LZ77 parser feeds canonical Huffman literal coding and FSE
//! sequence coding. Every output is a standard frame that any conforming
//! decoder accepts. Its correctness evidence is round trips through this
//! crate's independent decoder and agreement with the reference `zstd`
//! command-line decoder on committed vectors, not a compression-ratio claim.
//!
//! Supported: raw, RLE and compressed blocks; raw, RLE, Huffman (one and four
//! streams) and treeless literals; predefined, RLE, FSE-compressed and repeat
//! sequence tables; repeat-offset tracking; a content-size field; the
//! xxHash-64 content checksum; and raw or formatted dictionaries.

mod bits;
mod fse;
mod huffman;
mod matcher;

use super::sequences::{LL_BASE, LL_BITS, ML_BASE, ML_BITS, SymbolTable};
use super::{
    Dictionary, MAGIC, MAX_BLOCK_SIZE, MAX_WINDOW_SIZE, Result, ZstdError, predefined_ll,
    predefined_ml, predefined_of, xxhash64,
};
use crate::zstd::fse::FseTable;
use bits::BitWriter;
use fse::{FseEncoder, normalize, write_ncount};
use huffman::HufTable;
use matcher::{Matcher, Reps, Sequence};

/// How sequence (literal-length, offset, match-length) tables are chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TablePolicy {
    /// Pick the cheapest of repeat, RLE, predefined and FSE-compressed.
    #[default]
    Auto,
    /// Use the predefined distributions whenever they can code the block;
    /// otherwise fall back to an FSE-compressed table.
    Predefined,
    /// Always describe an FSE table (or an RLE symbol when only one code is
    /// used, because an FSE table needs two symbols).
    Fse,
}

/// Encoder settings.
#[derive(Clone, Debug)]
pub struct EncodeOptions<'a> {
    /// Search effort, 1 (fastest) to 9 (most thorough).
    pub level: u8,
    /// Append the 32-bit xxHash-64 content checksum.
    pub checksum: bool,
    /// Record the uncompressed size in the frame header.
    pub content_size: bool,
    /// Window size exponent, 10 to 26. Defaults to the level's window.
    pub window_log: Option<u8>,
    /// Raw or formatted RFC 8878 dictionary the decoder will also be given.
    pub dictionary: Option<&'a [u8]>,
    pub tables: TablePolicy,
}

impl Default for EncodeOptions<'_> {
    fn default() -> Self {
        Self {
            level: 3,
            checksum: true,
            content_size: true,
            window_log: None,
            dictionary: None,
            tables: TablePolicy::Auto,
        }
    }
}

/// Compress `input` into one Zstandard frame at `level`.
pub fn compress(input: &[u8], level: u8) -> Result<Vec<u8>> {
    compress_with(
        input,
        &EncodeOptions {
            level,
            ..EncodeOptions::default()
        },
    )
}

#[derive(Clone)]
enum Table {
    Fse(FseEncoder),
    Rle(u8),
}

impl Table {
    fn accuracy(&self) -> u32 {
        match self {
            Self::Fse(encoder) => encoder.accuracy(),
            Self::Rle(_) => 0,
        }
    }

    fn head(&self, symbol: u8) -> usize {
        match self {
            Self::Fse(encoder) => encoder.head(usize::from(symbol)),
            Self::Rle(_) => 0,
        }
    }

    fn step(&self, symbol: u8, next: usize) -> (usize, u32, u32) {
        match self {
            Self::Fse(encoder) => encoder.step(usize::from(symbol), next),
            Self::Rle(_) => (0, 0, 0),
        }
    }

    /// Estimated cost of coding `histogram` in bits times 256, including the
    /// initial state, or `None` when the table cannot code a present symbol.
    fn cost_q8(&self, histogram: &[u32]) -> Option<u64> {
        match self {
            Self::Rle(symbol) => histogram
                .iter()
                .enumerate()
                .all(|(code, &count)| count == 0 || code == usize::from(*symbol))
                .then_some(0),
            Self::Fse(encoder) => {
                let mut total = u64::from(encoder.accuracy()) * 256;
                for (code, &count) in histogram.iter().enumerate() {
                    if count != 0 {
                        total += u64::from(count) * encoder.cost_q8(code)?;
                    }
                }
                Some(total)
            }
        }
    }
}

/// Entropy tables the decoder will hold after the blocks emitted so far.
#[derive(Clone, Default)]
struct Entropy {
    huffman: Option<HufTable>,
    /// Literal-length, offset and match-length tables, in that order.
    tables: [Option<Table>; 3],
}

struct Candidate {
    bytes: Vec<u8>,
    entropy: Entropy,
    reps: Reps,
}

// Table geometry per kind: (largest accuracy, alphabet size).
const KINDS: [(u32, usize); 3] = [(9, 36), (8, 32), (9, 53)];

struct Predefined([FseEncoder; 3]);

impl Predefined {
    fn new() -> Result<Self> {
        let build = |table: Result<SymbolTable>| match table? {
            SymbolTable::Fse(table) => Ok(FseEncoder::from_table(&table)),
            SymbolTable::Rle(_) => Err(ZstdError::Corrupt),
        };
        Ok(Self([
            build(predefined_ll())?,
            build(predefined_of())?,
            build(predefined_ml())?,
        ]))
    }
}

fn high_bit(value: usize) -> i32 {
    (usize::BITS - 1 - value.max(1).leading_zeros()) as i32
}

/// Accuracy log for a custom table, following the usual FSE trade-off between
/// header size and precision for `count` coded symbols.
fn pick_accuracy(count: usize, max_symbol: usize, distinct: usize, max_accuracy: u32) -> u32 {
    let max_source = high_bit(count.saturating_sub(1)) - 2;
    let min_bits = (high_bit(count.saturating_sub(1)) + 1).min(high_bit(max_symbol) + 2);
    let mut accuracy = max_accuracy as i32;
    if max_source < accuracy {
        accuracy = max_source;
    }
    if min_bits > accuracy {
        accuracy = min_bits;
    }
    let mut accuracy = accuracy.clamp(5, max_accuracy as i32) as u32;
    while (1usize << accuracy) < distinct && accuracy < max_accuracy {
        accuracy += 1;
    }
    accuracy
}

struct Chosen {
    mode: u8,
    description: Vec<u8>,
    table: Table,
}

fn choose_table(
    kind: usize,
    codes: &[u8],
    previous: Option<&Table>,
    predefined: &FseEncoder,
    policy: TablePolicy,
) -> Chosen {
    let (max_accuracy, alphabet) = KINDS[kind];
    let mut histogram = vec![0u32; alphabet];
    for &code in codes {
        histogram[usize::from(code)] += 1;
    }
    let distinct = histogram.iter().filter(|&&count| count != 0).count();
    let only_symbol = histogram.iter().position(|&count| count != 0).unwrap_or(0) as u8;

    let mut best: Option<(u64, Chosen)> = None;
    let mut consider = |cost: u64, chosen: Chosen| {
        if best.as_ref().is_none_or(|(current, _)| cost < *current) {
            best = Some((cost, chosen));
        }
    };
    let allow_reuse = policy == TablePolicy::Auto;
    let allow_predefined = policy != TablePolicy::Fse;
    let allow_custom = policy != TablePolicy::Predefined || {
        // Predefined is the request; custom is only the fallback.
        let table = Table::Fse(predefined.clone());
        table.cost_q8(&histogram).is_none()
    };

    if allow_reuse
        && let Some(previous) = previous
        && let Some(cost) = previous.cost_q8(&histogram)
    {
        consider(
            cost,
            Chosen {
                mode: 3,
                description: Vec::new(),
                table: previous.clone(),
            },
        );
    }
    if distinct == 1 && policy != TablePolicy::Predefined {
        consider(
            8 * 256,
            Chosen {
                mode: 1,
                description: vec![only_symbol],
                table: Table::Rle(only_symbol),
            },
        );
    }
    if allow_predefined {
        let table = Table::Fse(predefined.clone());
        if let Some(cost) = table.cost_q8(&histogram) {
            consider(
                cost,
                Chosen {
                    mode: 0,
                    description: Vec::new(),
                    table,
                },
            );
        }
    }
    if allow_custom && distinct >= 2 {
        let max_symbol = histogram.iter().rposition(|&count| count != 0).unwrap_or(0);
        let accuracy = pick_accuracy(codes.len(), max_symbol, distinct, max_accuracy);
        if let Some(norm) = normalize(&histogram, accuracy)
            && let Ok(built) = FseTable::build(&norm, accuracy)
        {
            let description = write_ncount(&norm, accuracy);
            let table = Table::Fse(FseEncoder::from_table(&built));
            if let Some(data) = table.cost_q8(&histogram) {
                consider(
                    description.len() as u64 * 8 * 256 + data,
                    Chosen {
                        mode: 2,
                        description,
                        table,
                    },
                );
            }
        }
    }
    best.map(|(_, chosen)| chosen).unwrap_or(Chosen {
        mode: 1,
        description: vec![only_symbol],
        table: Table::Rle(only_symbol),
    })
}

#[derive(Clone, Copy)]
struct Coded {
    ll_code: u8,
    ll_extra: u32,
    ml_code: u8,
    ml_extra: u32,
    of_code: u8,
    of_extra: u32,
}

fn code_of(base: &[u32], value: u32) -> u8 {
    (base.partition_point(|&entry| entry <= value) - 1) as u8
}

fn code_sequences(sequences: &[Sequence], mut reps: Reps) -> (Vec<Coded>, Reps) {
    let mut coded = Vec::with_capacity(sequences.len());
    for sequence in sequences {
        let (value, next) = reps.encode(sequence.offset, sequence.literals);
        reps = next;
        let ll_code = code_of(&LL_BASE, sequence.literals);
        let ml_code = code_of(&ML_BASE, sequence.length);
        let of_code = (31 - value.leading_zeros()) as u8;
        coded.push(Coded {
            ll_code,
            ll_extra: sequence.literals - LL_BASE[usize::from(ll_code)],
            ml_code,
            ml_extra: sequence.length - ML_BASE[usize::from(ml_code)],
            of_code,
            of_extra: value - (1 << of_code),
        });
    }
    (coded, reps)
}

fn write_sequence_stream(coded: &[Coded], tables: &[Table; 3]) -> Vec<u8> {
    let [ll, of, ml] = tables;
    let last = coded[coded.len() - 1];
    let mut ll_state = ll.head(last.ll_code);
    let mut of_state = of.head(last.of_code);
    let mut ml_state = ml.head(last.ml_code);
    let mut writer = BitWriter::new();
    let extras = |writer: &mut BitWriter, item: &Coded| {
        writer.put(item.ll_extra, u32::from(LL_BITS[usize::from(item.ll_code)]));
        writer.put(item.ml_extra, u32::from(ML_BITS[usize::from(item.ml_code)]));
        writer.put(item.of_extra, u32::from(item.of_code));
    };
    extras(&mut writer, &last);
    for item in coded[..coded.len() - 1].iter().rev() {
        let (of_next, of_value, of_width) = of.step(item.of_code, of_state);
        let (ml_next, ml_value, ml_width) = ml.step(item.ml_code, ml_state);
        let (ll_next, ll_value, ll_width) = ll.step(item.ll_code, ll_state);
        writer.put(of_value, of_width);
        writer.put(ml_value, ml_width);
        writer.put(ll_value, ll_width);
        extras(&mut writer, item);
        of_state = of_next;
        ml_state = ml_next;
        ll_state = ll_next;
    }
    writer.put(ml_state as u32, ml.accuracy());
    writer.put(of_state as u32, of.accuracy());
    writer.put(ll_state as u32, ll.accuracy());
    writer.finish_backward()
}

fn put_sequence_count(out: &mut Vec<u8>, count: usize) {
    if count < 128 {
        out.push(count as u8);
    } else if count < 0x7f00 {
        out.push(((count >> 8) + 128) as u8);
        out.push(count as u8);
    } else {
        let value = count - 0x7f00;
        out.push(255);
        out.push(value as u8);
        out.push((value >> 8) as u8);
    }
}

struct SequenceSection {
    bytes: Vec<u8>,
    tables: [Option<Table>; 3],
    reps: Reps,
}

fn build_sequences(
    sequences: &[Sequence],
    reps: Reps,
    previous: &[Option<Table>; 3],
    predefined: &Predefined,
    policy: TablePolicy,
) -> SequenceSection {
    let mut bytes = Vec::new();
    put_sequence_count(&mut bytes, sequences.len());
    if sequences.is_empty() {
        return SequenceSection {
            bytes,
            tables: previous.clone(),
            reps,
        };
    }
    let (coded, reps) = code_sequences(sequences, reps);
    let columns: [Vec<u8>; 3] = [
        coded.iter().map(|item| item.ll_code).collect(),
        coded.iter().map(|item| item.of_code).collect(),
        coded.iter().map(|item| item.ml_code).collect(),
    ];
    let chosen: Vec<Chosen> = (0..3)
        .map(|kind| {
            choose_table(
                kind,
                &columns[kind],
                previous[kind].as_ref(),
                &predefined.0[kind],
                policy,
            )
        })
        .collect();
    bytes.push((chosen[0].mode << 6) | (chosen[1].mode << 4) | (chosen[2].mode << 2));
    for entry in &chosen {
        bytes.extend_from_slice(&entry.description);
    }
    let tables = [
        chosen[0].table.clone(),
        chosen[1].table.clone(),
        chosen[2].table.clone(),
    ];
    bytes.extend_from_slice(&write_sequence_stream(&coded, &tables));
    let [ll, of, ml] = tables;
    SequenceSection {
        bytes,
        tables: [Some(ll), Some(of), Some(ml)],
        reps,
    }
}

fn raw_literal_header(kind: u8, size: usize, out: &mut Vec<u8>) {
    if size < 32 {
        out.push(kind | ((size as u8) << 3));
    } else if size < 4096 {
        out.push(kind | 0x04 | (((size & 0xf) as u8) << 4));
        out.push((size >> 4) as u8);
    } else {
        out.push(kind | 0x0c | (((size & 0xf) as u8) << 4));
        out.push((size >> 4) as u8);
        out.push((size >> 12) as u8);
    }
}

fn compressed_literal_header(
    kind: u8,
    regenerated: usize,
    compressed: usize,
    four: bool,
) -> Option<Vec<u8>> {
    let (format, width, length) = if !four {
        (0u32, 10u32, 3usize)
    } else {
        match regenerated.max(compressed) {
            0..=1023 => (1, 10, 3),
            1024..=16383 => (2, 14, 4),
            16384..=262_143 => (3, 18, 5),
            _ => return None,
        }
    };
    if regenerated >= 1 << width || compressed >= 1 << width {
        return None;
    }
    let raw = u64::from(kind)
        | u64::from(format) << 2
        | (regenerated as u64) << 4
        | (compressed as u64) << (4 + width);
    Some(raw.to_le_bytes()[..length].to_vec())
}

struct Literals {
    bytes: Vec<u8>,
    huffman: Option<HufTable>,
}

fn build_literals(literals: &[u8], previous: Option<&HufTable>) -> Literals {
    let size = literals.len();
    let mut raw = Vec::with_capacity(size + 3);
    raw_literal_header(0, size, &mut raw);
    raw.extend_from_slice(literals);
    let mut best = Literals {
        bytes: raw,
        huffman: None,
    };
    if size < 2 {
        return best;
    }
    let mut histogram = [0u32; 256];
    for &byte in literals {
        histogram[usize::from(byte)] += 1;
    }
    let distinct = histogram.iter().filter(|&&count| count != 0).count();
    if distinct == 1 {
        let mut rle = Vec::new();
        raw_literal_header(1, size, &mut rle);
        rle.push(literals[0]);
        if rle.len() < best.bytes.len() {
            best.bytes = rle;
        }
        return best;
    }
    let four = size >= 1024;
    let mut consider = |kind: u8, table: &HufTable, with_tree: bool| {
        let description = if with_tree {
            match table.description() {
                Some(description) => description,
                None => return,
            }
        } else {
            Vec::new()
        };
        let Some(streams) = table.encode_streams(literals, four) else {
            return;
        };
        let compressed = description.len() + streams.len();
        let Some(mut bytes) = compressed_literal_header(kind, size, compressed, four) else {
            return;
        };
        bytes.extend_from_slice(&description);
        bytes.extend_from_slice(&streams);
        if bytes.len() < best.bytes.len() {
            best = Literals {
                bytes,
                huffman: Some(table.clone()),
            };
        }
    };
    if let Some(previous) = previous
        && previous.can_encode(&histogram)
    {
        consider(3, previous, false);
    }
    if let Some(fresh) = HufTable::build(&histogram) {
        consider(2, &fresh, true);
    }
    best
}

fn put_block_header(out: &mut Vec<u8>, kind: u32, size: usize, last: bool) {
    let header = ((size as u32) << 3) | (kind << 1) | u32::from(last);
    out.extend_from_slice(&header.to_le_bytes()[..3]);
}

struct Frame {
    block_max: usize,
    policy: TablePolicy,
    predefined: Predefined,
    entropy: Entropy,
    reps: Reps,
}

impl Frame {
    fn compressed_block(
        &self,
        buffer: &[u8],
        matcher: &mut Matcher<'_>,
        start: usize,
        end: usize,
    ) -> Candidate {
        let sequences = matcher.parse(start, end, self.reps);
        let mut literals = Vec::new();
        let mut at = start;
        for sequence in &sequences {
            let next = at + sequence.literals as usize;
            literals.extend_from_slice(&buffer[at..next]);
            at = next + sequence.length as usize;
        }
        literals.extend_from_slice(&buffer[at..end]);
        let built = build_literals(&literals, self.entropy.huffman.as_ref());
        let section = build_sequences(
            &sequences,
            self.reps,
            &self.entropy.tables,
            &self.predefined,
            self.policy,
        );
        let mut bytes = built.bytes;
        bytes.extend_from_slice(&section.bytes);
        let mut entropy = self.entropy.clone();
        if let Some(huffman) = built.huffman {
            entropy.huffman = Some(huffman);
        }
        entropy.tables = section.tables;
        Candidate {
            bytes,
            entropy,
            reps: section.reps,
        }
    }

    /// Emit one block. Table and repeat-offset state only advances when a
    /// compressed block is actually written, mirroring the decoder.
    fn emit_block(
        &mut self,
        buffer: &[u8],
        matcher: &mut Matcher<'_>,
        range: (usize, usize),
        last: bool,
        out: &mut Vec<u8>,
    ) {
        let (start, end) = range;
        let size = end - start;
        let block = &buffer[start..end];
        if size >= 2 && block.iter().all(|&byte| byte == block[0]) {
            put_block_header(out, 1, size, last);
            out.push(block[0]);
            return;
        }
        let candidate = self.compressed_block(buffer, matcher, start, end);
        if candidate.bytes.len() < size {
            put_block_header(out, 2, candidate.bytes.len(), last);
            out.extend_from_slice(&candidate.bytes);
            self.entropy = candidate.entropy;
            self.reps = candidate.reps;
        } else {
            put_block_header(out, 0, size, last);
            out.extend_from_slice(block);
        }
    }
}

fn put_frame_header(
    out: &mut Vec<u8>,
    options: &EncodeOptions<'_>,
    content_size: u64,
    window_log: u32,
    single_segment: bool,
    dictionary_id: u32,
) {
    out.extend_from_slice(&MAGIC.to_le_bytes());
    let id_flag = match dictionary_id {
        0 => 0u8,
        1..=0xff => 1,
        0x100..=0xffff => 2,
        _ => 3,
    };
    // Flag 0 means "absent" unless the frame is single-segment, where it
    // selects a one-byte size; sizes under 256 have no two-byte form.
    let fcs_flag = if !options.content_size || (single_segment && content_size < 256) {
        0u8
    } else if (256..256 + 65_536).contains(&content_size) {
        1
    } else if content_size <= u64::from(u32::MAX) {
        2
    } else {
        3
    };
    let descriptor = (fcs_flag << 6)
        | (u8::from(single_segment) << 5)
        | (u8::from(options.checksum) << 2)
        | id_flag;
    out.push(descriptor);
    if !single_segment {
        out.push(((window_log - 10) << 3) as u8);
    }
    match id_flag {
        1 => out.push(dictionary_id as u8),
        2 => out.extend_from_slice(&(dictionary_id as u16).to_le_bytes()),
        3 => out.extend_from_slice(&dictionary_id.to_le_bytes()),
        _ => {}
    }
    if options.content_size {
        match fcs_flag {
            0 if single_segment => out.push(content_size as u8),
            0 => {}
            1 => out.extend_from_slice(&((content_size - 256) as u16).to_le_bytes()),
            2 => out.extend_from_slice(&(content_size as u32).to_le_bytes()),
            _ => out.extend_from_slice(&content_size.to_le_bytes()),
        }
    }
}

/// Compress `input` into one Zstandard frame with explicit options.
pub fn compress_with(input: &[u8], options: &EncodeOptions<'_>) -> Result<Vec<u8>> {
    let params = matcher::params(options.level).ok_or(ZstdError::Unsupported)?;
    if input.len() > MAX_WINDOW_SIZE {
        return Err(ZstdError::OutputTooLarge);
    }
    let window_log = match options.window_log {
        Some(value) if (10..=26).contains(&value) => u32::from(value),
        Some(_) => return Err(ZstdError::Unsupported),
        None => params.window_log,
    };
    let dictionary = match options.dictionary {
        Some(bytes) => Some(Dictionary::parse(bytes)?),
        None => None,
    };
    let (dictionary_id, dictionary_content, initial_reps) = match &dictionary {
        Some(dictionary) => {
            if dictionary.formatted && !(32_768..(1u32 << 31)).contains(&dictionary.id) {
                return Err(ZstdError::DictionaryMismatch);
            }
            let reps = if dictionary.formatted {
                Reps(dictionary.tables.repeat_offsets)
            } else {
                Reps::INITIAL
            };
            (dictionary.id, dictionary.content.as_slice(), reps)
        }
        None => (0, &[][..], Reps::INITIAL),
    };
    let window = 1usize << window_log;
    let single_segment = options.content_size && dictionary.is_none() && input.len() <= window;
    let block_max = if single_segment {
        input.len().clamp(1, MAX_BLOCK_SIZE)
    } else {
        window.min(MAX_BLOCK_SIZE)
    };

    let mut out = Vec::new();
    put_frame_header(
        &mut out,
        options,
        input.len() as u64,
        window_log,
        single_segment,
        dictionary_id,
    );

    let mut buffer = Vec::with_capacity(dictionary_content.len() + input.len());
    buffer.extend_from_slice(dictionary_content);
    buffer.extend_from_slice(input);
    let dictionary_len = dictionary_content.len();
    let total = buffer.len();
    let mut frame = Frame {
        block_max,
        policy: options.tables,
        predefined: Predefined::new()?,
        entropy: Entropy::default(),
        reps: initial_reps,
    };
    if input.is_empty() {
        put_block_header(&mut out, 0, 0, true);
    } else {
        let mut matcher = Matcher::new(&buffer, dictionary_len, window, params);
        let mut start = dictionary_len;
        while start < total {
            let end = (start + frame.block_max).min(total);
            frame.emit_block(&buffer, &mut matcher, (start, end), end == total, &mut out);
            start = end;
        }
    }
    if options.checksum {
        out.extend_from_slice(&(xxhash64::hash(input) as u32).to_le_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zstd::{decode_bounded, decode_with_dictionary_bounded};

    struct Prng(u64);
    impl Prng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut prng = Prng(seed);
        (0..len).map(|_| prng.next() as u8).collect()
    }

    fn text(seed: u64, len: usize) -> Vec<u8> {
        const WORDS: [&str; 12] = [
            "alpha", "beta", "gamma", "delta", "xenora", "metal", "shader", "cabinet", "frame",
            "offset", "literal", "sequence",
        ];
        let mut prng = Prng(seed);
        let mut out = Vec::new();
        while out.len() < len {
            out.extend_from_slice(WORDS[(prng.next() % 12) as usize].as_bytes());
            out.push(if prng.next().is_multiple_of(9) {
                b'\n'
            } else {
                b' '
            });
        }
        out.truncate(len);
        out
    }

    fn round_trip(input: &[u8], options: &EncodeOptions<'_>) -> Vec<u8> {
        let frame = compress_with(input, options).expect("encode");
        let decoded = match options.dictionary {
            Some(dictionary) => {
                decode_with_dictionary_bounded(&frame, input.len(), dictionary).expect("decode")
            }
            None => decode_bounded(&frame, input.len()).expect("decode"),
        };
        assert_eq!(decoded.len(), input.len());
        assert!(decoded == input, "round trip mismatch");
        frame
    }

    #[test]
    fn empty_and_tiny_inputs() {
        for len in 0..40usize {
            round_trip(&vec![b'a'; len], &EncodeOptions::default());
            round_trip(&noise(len as u64 + 1, len), &EncodeOptions::default());
        }
    }

    #[test]
    fn empty_frame_is_a_single_empty_raw_block() {
        let frame = compress(b"", 3).unwrap();
        // magic, descriptor (single segment + checksum), FCS 0, last raw block
        // of size 0, 32-bit checksum.
        assert_eq!(&frame[..4], &MAGIC.to_le_bytes());
        assert_eq!(frame[4], 0x24);
        assert_eq!(frame[5], 0);
        assert_eq!(&frame[6..9], &[1, 0, 0]);
        assert_eq!(frame.len(), 13);
    }

    #[test]
    fn every_level_round_trips_text_and_noise() {
        let data = text(7, 60_000);
        let random = noise(9, 5_000);
        for level in 1..=9 {
            let options = EncodeOptions {
                level,
                ..EncodeOptions::default()
            };
            let frame = round_trip(&data, &options);
            assert!(
                frame.len() < data.len() / 2,
                "level {level} did not compress"
            );
            round_trip(&random, &options);
        }
    }

    #[test]
    fn invalid_options_are_rejected() {
        for level in [0, 10, 255] {
            let options = EncodeOptions {
                level,
                ..EncodeOptions::default()
            };
            assert_eq!(compress_with(b"x", &options), Err(ZstdError::Unsupported));
        }
        let options = EncodeOptions {
            window_log: Some(9),
            ..EncodeOptions::default()
        };
        assert_eq!(compress_with(b"x", &options), Err(ZstdError::Unsupported));
    }

    #[test]
    fn rle_runs_use_rle_blocks() {
        let data = vec![0x5au8; 300_000];
        let frame = round_trip(&data, &EncodeOptions::default());
        // Three 128 KiB-or-smaller RLE blocks of four bytes each plus framing.
        assert!(frame.len() < 40, "frame is {} bytes", frame.len());
    }

    #[test]
    fn multi_block_repeats_use_cross_block_matches() {
        let unit = text(3, 50_000);
        let mut data = Vec::new();
        for _ in 0..8 {
            data.extend_from_slice(&unit);
        }
        assert!(data.len() > 256 * 1024);
        let frame = round_trip(&data, &EncodeOptions::default());
        assert!(frame.len() < unit.len(), "frame is {} bytes", frame.len());
    }

    #[test]
    fn incompressible_data_is_stored_in_raw_blocks() {
        let data = noise(0xfeed, 200_000);
        let frame = round_trip(&data, &EncodeOptions::default());
        assert!(
            frame.len() <= data.len() + 40,
            "frame is {} bytes",
            frame.len()
        );
    }

    #[test]
    fn content_size_checksum_and_window_variants() {
        let data = text(11, 20_000);
        for (content_size, checksum, window_log) in [
            (true, true, None),
            (true, false, None),
            (false, true, None),
            (false, false, None),
            (true, true, Some(10)),
            (true, true, Some(17)),
            (false, true, Some(20)),
        ] {
            let options = EncodeOptions {
                content_size,
                checksum,
                window_log,
                ..EncodeOptions::default()
            };
            round_trip(&data, &options);
        }
    }

    #[test]
    fn content_size_field_widths() {
        for len in [0usize, 1, 255, 256, 257, 300, 65_791, 65_792, 70_000] {
            let data = text(len as u64 + 5, len);
            for single in [true, false] {
                let options = EncodeOptions {
                    window_log: if single { None } else { Some(10) },
                    ..EncodeOptions::default()
                };
                round_trip(&data, &options);
            }
        }
    }

    #[test]
    fn forced_table_modes_round_trip() {
        let data = text(21, 100_000);
        for policy in [TablePolicy::Predefined, TablePolicy::Fse, TablePolicy::Auto] {
            let options = EncodeOptions {
                tables: policy,
                ..EncodeOptions::default()
            };
            round_trip(&data, &options);
        }
    }

    fn sequence_modes(frame: &[u8]) -> Vec<(u8, u8, u8)> {
        // Walk the blocks of a single-frame stream and report the
        // Symbol_Compression_Modes byte of each compressed block.
        let header = frame[4];
        let mut at = 5;
        if header & 0x20 == 0 {
            at += 1;
        }
        at += match header & 3 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        at += match header >> 6 {
            0 => usize::from(header & 0x20 != 0),
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let mut modes = Vec::new();
        loop {
            let raw = u32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], 0]);
            at += 3;
            let last = raw & 1 != 0;
            let kind = (raw >> 1) & 3;
            let size = (raw >> 3) as usize;
            if kind == 2 {
                let block = &frame[at..at + size];
                let literal_kind = block[0] & 3;
                let format = (block[0] >> 2) & 3;
                let literals_len = match literal_kind {
                    0 | 1 => {
                        let (header_len, regenerated) = match format {
                            0 | 2 => (1, usize::from(block[0] >> 3)),
                            1 => (2, usize::from(block[0] >> 4) + (usize::from(block[1]) << 4)),
                            _ => (
                                3,
                                usize::from(block[0] >> 4)
                                    + (usize::from(block[1]) << 4)
                                    + (usize::from(block[2]) << 12),
                            ),
                        };
                        header_len + if literal_kind == 0 { regenerated } else { 1 }
                    }
                    _ => {
                        let (header_len, width) = match format {
                            0 | 1 => (3usize, 10u32),
                            2 => (4, 14),
                            _ => (5, 18),
                        };
                        let mut raw = 0u64;
                        for (index, byte) in block[..header_len].iter().enumerate() {
                            raw |= u64::from(*byte) << (index * 8);
                        }
                        header_len + ((raw >> (4 + width)) & ((1 << width) - 1)) as usize
                    }
                };
                let sequences = &block[literals_len..];
                let count_len = match sequences[0] {
                    0 => 0,
                    value if value < 128 => 1,
                    255 => 3,
                    _ => 2,
                };
                if sequences[0] != 0 {
                    let byte = sequences[count_len];
                    modes.push((byte >> 6, (byte >> 4) & 3, (byte >> 2) & 3));
                }
            }
            at += if kind == 1 { 1 } else { size };
            if last {
                return modes;
            }
        }
    }

    #[test]
    fn predefined_and_fse_compressed_modes_are_both_emitted() {
        let data = text(33, 80_000);
        let predefined = round_trip(
            &data,
            &EncodeOptions {
                tables: TablePolicy::Predefined,
                ..EncodeOptions::default()
            },
        );
        let modes = sequence_modes(&predefined);
        assert!(!modes.is_empty());
        assert!(
            modes
                .iter()
                .all(|&(ll, of, ml)| ll == 0 && of == 0 && ml == 0),
            "{modes:?}"
        );

        let custom = round_trip(
            &data,
            &EncodeOptions {
                tables: TablePolicy::Fse,
                ..EncodeOptions::default()
            },
        );
        let modes = sequence_modes(&custom);
        assert!(!modes.is_empty());
        assert!(
            modes
                .iter()
                .any(|&(ll, of, ml)| ll == 2 || of == 2 || ml == 2),
            "{modes:?}"
        );
    }

    #[test]
    fn automatic_policy_reuses_tables_across_blocks() {
        let data = text(44, 600_000);
        let frame = round_trip(&data, &EncodeOptions::default());
        let modes = sequence_modes(&frame);
        assert!(modes.len() > 2);
        assert!(
            modes
                .iter()
                .any(|&(ll, of, ml)| ll == 3 || of == 3 || ml == 3),
            "no repeat mode among {modes:?}"
        );
    }

    #[test]
    fn raw_dictionary_improves_and_round_trips() {
        let dictionary = text(55, 8_000);
        let data = text(55, 3_000);
        let with = round_trip(
            &data,
            &EncodeOptions {
                dictionary: Some(&dictionary),
                ..EncodeOptions::default()
            },
        );
        let without = round_trip(&data, &EncodeOptions::default());
        assert!(
            with.len() < without.len(),
            "{} vs {}",
            with.len(),
            without.len()
        );
    }

    #[test]
    fn formatted_dictionary_round_trips_and_records_its_id() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/");
        let dictionary = std::fs::read(format!("{root}formatted.dict")).unwrap();
        let plain = std::fs::read(format!("{root}dict.plain")).unwrap();
        let frame = round_trip(
            &plain,
            &EncodeOptions {
                dictionary: Some(&dictionary),
                ..EncodeOptions::default()
            },
        );
        let id = u32::from_le_bytes(dictionary[4..8].try_into().unwrap());
        assert_eq!(
            frame[4] & 3,
            if id < 256 {
                1
            } else if id < 65_536 {
                2
            } else {
                3
            }
        );
        let mut other = dictionary.clone();
        other[4] ^= 1;
        assert!(decode_with_dictionary_bounded(&frame, plain.len(), &other).is_err());
    }

    #[test]
    fn matches_into_the_dictionary_may_exceed_the_window() {
        // A dictionary larger than the 1 KiB window: while the frame is
        // younger than the window the whole dictionary stays addressable.
        let dictionary = noise(77, 9_000);
        let mut data = dictionary[100..2_100].to_vec();
        data.extend_from_slice(&noise(78, 500));
        let options = EncodeOptions {
            window_log: Some(10),
            dictionary: Some(&dictionary),
            ..EncodeOptions::default()
        };
        let frame = round_trip(&data, &options);
        assert!(frame.len() < data.len());
    }

    #[test]
    fn huge_sequence_counts_use_the_three_byte_header() {
        let mut out = Vec::new();
        put_sequence_count(&mut out, 0x7f00 + 300);
        assert_eq!(out, [255, 44, 1]);
        out.clear();
        put_sequence_count(&mut out, 5000);
        assert_eq!(out, [(5000 >> 8) as u8 + 128, (5000 & 255) as u8]);
        out.clear();
        put_sequence_count(&mut out, 127);
        assert_eq!(out, [127]);
    }
}
