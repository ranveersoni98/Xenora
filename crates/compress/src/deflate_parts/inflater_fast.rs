// ---------------------------------------------------------------------------
// Allocation-free one-shot inflate over a caller-supplied input slice.
//
// The resumable `Inflater` above copies every fed chunk into its own buffer,
// allocates a 32 KiB window, and rebuilds the fixed Huffman tables (two heap
// vectors each) for every fixed block. DirectStorage-style landings instead
// have the complete compressed block and a preallocated destination up
// front, so they run thousands of one-shot decompressions and should pay for
// none of that: this decoder reads `input` in place with a 64-bit bit
// accumulator, keeps both Huffman tables in stack arrays (the fixed pair is
// built once per process), resolves back-references directly against the
// destination (with the dictionary as a prefix before it), and copies
// non-overlapping matches with `copy_within`. Accept/reject behaviour and
// error precedence mirror the streaming decoder for raw and zlib streams:
// header, block framing, oversubscribed/incomplete Huffman codes, distance
// bounds, the Adler-32 trailer and trailing-byte rejection are all checked
// identically. Gzip keeps the streaming path (member framing is stateful).
// ---------------------------------------------------------------------------

trait FastSink {
    fn limit(&self) -> usize;
    fn written(&self) -> usize;
    fn push_byte(&mut self, byte: u8);
    fn push_bytes(&mut self, bytes: &[u8]);
    fn push_match(&mut self, dictionary: &[u8], dist: usize, length: usize);
    fn as_slice(&self) -> &[u8];
}

/// Destination borrowed from the caller: no allocation at all.
struct SliceSink<'a> {
    buf: &'a mut [u8],
    written: usize,
}

impl FastSink for SliceSink<'_> {
    fn limit(&self) -> usize {
        self.buf.len()
    }
    fn written(&self) -> usize {
        self.written
    }
    fn push_byte(&mut self, byte: u8) {
        self.buf[self.written] = byte;
        self.written += 1;
    }
    fn push_bytes(&mut self, bytes: &[u8]) {
        let end = self.written + bytes.len();
        self.buf[self.written..end].copy_from_slice(bytes);
        self.written = end;
    }
    fn push_match(&mut self, dictionary: &[u8], dist: usize, length: usize) {
        let mut remaining = length;
        let mut src = dictionary.len() + self.written - dist;
        while remaining > 0 {
            if src < dictionary.len() {
                let count = remaining.min(dictionary.len() - src);
                let end = self.written + count;
                self.buf[self.written..end].copy_from_slice(&dictionary[src..src + count]);
                self.written = end;
                src += count;
                remaining -= count;
            } else {
                // `count <= dist` keeps the source inside already-written
                // bytes, so `copy_within` never reads unwritten output.
                let count = remaining.min(dist);
                let start = src - dictionary.len();
                self.buf.copy_within(start..start + count, self.written);
                self.written += count;
                src += count;
                remaining -= count;
            }
        }
    }
    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.written]
    }
}

/// Growing destination for the `Vec`-returning one-shot APIs. The caller
/// reserves capacity once; match bytes are staged through a stack buffer
/// (lengths are at most 258) instead of byte-at-a-time pushes.
struct VecSink<'a> {
    vec: &'a mut Vec<u8>,
    limit: usize,
}

impl FastSink for VecSink<'_> {
    fn limit(&self) -> usize {
        self.limit
    }
    fn written(&self) -> usize {
        self.vec.len()
    }
    fn push_byte(&mut self, byte: u8) {
        self.vec.push(byte);
    }
    fn push_bytes(&mut self, bytes: &[u8]) {
        self.vec.extend_from_slice(bytes);
    }
    fn push_match(&mut self, dictionary: &[u8], dist: usize, length: usize) {
        let base = dictionary.len() + self.vec.len();
        let mut staged = [0u8; MAX_MATCH];
        for index in 0..length {
            let virtual_pos = base - dist + index;
            staged[index] = if virtual_pos < dictionary.len() {
                dictionary[virtual_pos]
            } else if virtual_pos < base {
                self.vec[virtual_pos - dictionary.len()]
            } else {
                staged[virtual_pos - base]
            };
        }
        self.vec.extend_from_slice(&staged[..length]);
    }
    fn as_slice(&self) -> &[u8] {
        self.vec
    }
}

struct FastTable {
    fast: [u16; 1 << FAST_BITS],
    counts: [u16; 16],
    symbols: [u16; 288],
}

/// Stack-table equivalent of `Table::build` with identical validation.
fn build_fast_table(lengths: &[u8], allow_incomplete: bool) -> Result<FastTable> {
    let mut counts = [0u16; 16];
    for &len in lengths {
        if len > 15 {
            return Err(CompressError::Corrupt);
        }
        counts[usize::from(len)] += 1;
    }
    let used = lengths.len() - usize::from(counts[0]);
    let mut left = 1i32;
    for count in &counts[1..] {
        left = (left << 1) - i32::from(*count);
        if left < 0 {
            return Err(CompressError::Corrupt);
        }
    }
    let lone = used == 0 || (used == 1 && counts[1] == 1);
    if left > 0 && !(allow_incomplete && lone) {
        return Err(CompressError::Corrupt);
    }
    let mut offsets = [0usize; 17];
    for len in 1..16 {
        offsets[len + 1] = offsets[len] + usize::from(counts[len]);
    }
    let mut symbols = [0u16; 288];
    let mut next_code = [0u32; 16];
    let mut code = 0u32;
    for len in 1..16 {
        code = (code + u32::from(counts[len - 1] * u16::from(len > 1))) << 1;
        next_code[len] = code;
    }
    let mut fast = [0u16; 1 << FAST_BITS];
    for (symbol, &len) in lengths.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let len = usize::from(len);
        symbols[offsets[len]] = symbol as u16;
        offsets[len] += 1;
        let value = next_code[len];
        next_code[len] += 1;
        if len as u32 <= FAST_BITS {
            let reversed = reverse_bits(value, len as u32) as usize;
            let entry = ((len as u16) << 9) | symbol as u16;
            let mut index = reversed;
            while index < fast.len() {
                fast[index] = entry;
                index += 1 << len;
            }
        }
    }
    Ok(FastTable {
        fast,
        counts,
        symbols,
    })
}

fn fixed_fast_tables() -> (&'static FastTable, &'static FastTable) {
    static LITERAL: std::sync::OnceLock<FastTable> = std::sync::OnceLock::new();
    static DISTANCE: std::sync::OnceLock<FastTable> = std::sync::OnceLock::new();
    let literal = LITERAL.get_or_init(|| {
        build_fast_table(&fixed_literal_lengths(), false).unwrap()
    });
    let distance = DISTANCE.get_or_init(|| build_fast_table(&[5u8; 32], false).unwrap());
    (literal, distance)
}

struct FastDecoder<'a> {
    input: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_count: u32,
}

impl FastDecoder<'_> {
    fn fill(&mut self) {
        while self.bit_count <= 56 {
            let Some(&byte) = self.input.get(self.pos) else {
                break;
            };
            self.bit_buf |= u64::from(byte) << self.bit_count;
            self.pos += 1;
            self.bit_count += 8;
        }
    }

    fn take(&mut self, count: u32) -> Result<u32> {
        if count == 0 {
            return Ok(0);
        }
        self.fill();
        if self.bit_count < count {
            return Err(CompressError::Truncated);
        }
        let value = (self.bit_buf & ((1u64 << count) - 1)) as u32;
        self.bit_buf >>= count;
        self.bit_count -= count;
        Ok(value)
    }

    fn align(&mut self) {
        let discard = self.bit_count % 8;
        self.bit_buf >>= discard;
        self.bit_count -= discard;
    }

    /// Whole bytes still available after alignment: buffered bytes plus
    /// unconsumed input.
    fn aligned_bytes(&self) -> usize {
        usize::try_from(self.bit_count / 8).unwrap() + (self.input.len() - self.pos)
    }

    fn decode_symbol(&mut self, table: &FastTable) -> Result<u16> {
        self.fill();
        let peeked = (self.bit_buf & ((1u64 << FAST_BITS) - 1)) as usize;
        let entry = table.fast[peeked];
        if entry != 0 {
            let len = u32::from(entry >> 9);
            if len > self.bit_count {
                return Err(CompressError::Truncated);
            }
            self.bit_buf >>= len;
            self.bit_count -= len;
            return Ok(entry & 0x1ff);
        }
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for len in 1..=15usize {
            code |= self.take(1)?;
            let count = u32::from(table.counts[len]);
            if code < first + count {
                return Ok(table.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(CompressError::Corrupt)
    }

    fn parse_dynamic(&mut self) -> Result<(FastTable, FastTable)> {
        let hlit = self.take(5)? as usize + 257;
        let hdist = self.take(5)? as usize + 1;
        let hclen = self.take(4)? as usize + 4;
        if hlit > 286 || hdist > 30 {
            return Err(CompressError::Corrupt);
        }
        let mut code_lengths = [0u8; 19];
        for &symbol in &CODE_LENGTH_ORDER[..hclen] {
            code_lengths[symbol] = self.take(3)? as u8;
        }
        let code_table = build_fast_table(&code_lengths, false)?;
        let mut lengths = [0u8; 286 + 30];
        let total = hlit + hdist;
        let mut index = 0;
        while index < total {
            let symbol = self.decode_symbol(&code_table)?;
            match symbol {
                0..=15 => {
                    lengths[index] = symbol as u8;
                    index += 1;
                }
                16 => {
                    if index == 0 {
                        return Err(CompressError::Corrupt);
                    }
                    let repeat = 3 + self.take(2)? as usize;
                    let value = lengths[index - 1];
                    if index + repeat > total {
                        return Err(CompressError::Corrupt);
                    }
                    lengths[index..index + repeat].fill(value);
                    index += repeat;
                }
                17 | 18 => {
                    let repeat = if symbol == 17 {
                        3 + self.take(3)? as usize
                    } else {
                        11 + self.take(7)? as usize
                    };
                    if index + repeat > total {
                        return Err(CompressError::Corrupt);
                    }
                    index += repeat;
                }
                _ => return Err(CompressError::Corrupt),
            }
        }
        if lengths[END_OF_BLOCK] == 0 {
            return Err(CompressError::Corrupt);
        }
        Ok((
            build_fast_table(&lengths[..hlit], true)?,
            build_fast_table(&lengths[hlit..total], true)?,
        ))
    }

}

fn decode_fast_codes<S: FastSink>(
    decoder: &mut FastDecoder<'_>,
    literal: &FastTable,
    distance: &FastTable,
    dictionary: &[u8],
    sink: &mut S,
) -> Result<()> {
    loop {
        let symbol = usize::from(decoder.decode_symbol(literal)?);
        match symbol {
            0..=255 => {
                if sink.written() >= sink.limit() {
                    return Err(CompressError::OutputTooLarge);
                }
                sink.push_byte(symbol as u8);
            }
            END_OF_BLOCK => return Ok(()),
            257..=285 => {
                let index = symbol - 257;
                let length = usize::from(LENGTH_BASE[index])
                    + decoder.take(u32::from(LENGTH_EXTRA[index]))? as usize;
                let dsymbol = usize::from(decoder.decode_symbol(distance)?);
                if dsymbol >= DIST_BASE.len() {
                    return Err(CompressError::Corrupt);
                }
                let dist = usize::from(DIST_BASE[dsymbol])
                    + decoder.take(u32::from(DIST_EXTRA[dsymbol]))? as usize;
                if dist > dictionary.len() + sink.written() {
                    return Err(CompressError::Corrupt);
                }
                if sink.written().checked_add(length).is_none_or(|end| end > sink.limit()) {
                    return Err(CompressError::OutputTooLarge);
                }
                sink.push_match(dictionary, dist, length);
            }
            _ => return Err(CompressError::Corrupt),
        }
    }
}

/// Decode one complete raw or zlib stream from `input` into `sink`, where
/// `dictionary` is the full preset dictionary (only its last 32 KiB can be
/// referenced). Returns the number of bytes written. Error precedence
/// mirrors the streaming `Inflater`: distance validation precedes the
/// output-limit check for a match, and a stored block reports
/// `OutputTooLarge` only for the bytes actually present in the input.
fn decode_fast<S: FastSink>(
    container: Container,
    input: &[u8],
    dictionary: &[u8],
    sink: &mut S,
) -> Result<usize> {
    debug_assert!(container != Container::Gzip);
    let effective = &dictionary[dictionary.len().saturating_sub(WINDOW)..];
    let mut decoder = FastDecoder {
        input,
        pos: 0,
        bit_buf: 0,
        bit_count: 0,
    };
    if container == Container::Zlib {
        let cmf = decoder.take(8)?;
        let flg = decoder.take(8)?;
        if cmf & 0x0f != 8
            || cmf >> 4 > 7
            || (u16::try_from(cmf).unwrap() * 256 + u16::try_from(flg).unwrap()) % 31 != 0
        {
            return Err(CompressError::Corrupt);
        }
        if flg & 0x20 != 0 {
            let mut id = 0u32;
            for _ in 0..4 {
                id = (id << 8) | decoder.take(8)?;
            }
            if dictionary.is_empty() {
                return Err(CompressError::Unsupported);
            }
            if adler32(dictionary) != id {
                return Err(CompressError::Corrupt);
            }
        }
    }
    loop {
        let last = decoder.take(1)? == 1;
        match decoder.take(2)? {
            0 => {
                decoder.align();
                let len = decoder.take(16)? as usize;
                let nlen = decoder.take(16)? as usize;
                if len ^ nlen != 0xffff {
                    return Err(CompressError::Corrupt);
                }
                let present = len.min(decoder.aligned_bytes());
                if sink.written() + present > sink.limit() {
                    return Err(CompressError::OutputTooLarge);
                }
                if present < len {
                    return Err(CompressError::Truncated);
                }
                let buffered = usize::try_from(decoder.bit_count / 8).unwrap().min(len);
                for shift in 0..buffered {
                    let byte = (decoder.bit_buf >> (8 * shift)) as u8;
                    sink.push_byte(byte);
                }
                decoder.bit_buf >>= 8 * buffered;
                decoder.bit_count -= (8 * buffered) as u32;
                let rest = len - buffered;
                if rest > 0 {
                    sink.push_bytes(&decoder.input[decoder.pos..decoder.pos + rest]);
                    decoder.pos += rest;
                }
            }
            1 => {
                let (literal, distance) = fixed_fast_tables();
                decode_fast_codes(&mut decoder, literal, distance, effective, sink)?;
            }
            2 => {
                let (literal, distance) = decoder.parse_dynamic()?;
                decode_fast_codes(&mut decoder, &literal, &distance, effective, sink)?;
            }
            _ => return Err(CompressError::Corrupt),
        }
        if last {
            break;
        }
    }
    decoder.align();
    if container == Container::Zlib {
        let mut stored = 0u32;
        for _ in 0..4 {
            stored = (stored << 8) | decoder.take(8)?;
        }
        if decoder.aligned_bytes() != 0 {
            return Err(CompressError::Corrupt);
        }
        if stored != adler32_update(1, sink.as_slice()) {
            return Err(CompressError::CrcMismatch);
        }
    } else if decoder.aligned_bytes() != 0 {
        return Err(CompressError::Corrupt);
    }
    Ok(sink.written())
}

/// Decompress a raw DEFLATE stream into a caller-supplied destination,
/// returning the bytes written. A stream that ends cleanly short of the
/// destination is a success (the model the DirectStorage zlib landing in
/// the reference emulator's `dstorage` module uses); producing more than
/// the destination holds is `OutputTooLarge`. No allocation is performed.
pub fn inflate_into(input: &[u8], output: &mut [u8]) -> Result<usize> {
    inflate_into_inner(input, &[], output, false)
}

/// Dictionary-primed form of [`inflate_into`].
pub fn inflate_into_with_dictionary(
    input: &[u8],
    dictionary: &[u8],
    output: &mut [u8],
) -> Result<usize> {
    inflate_into_inner(input, dictionary, output, false)
}

/// Like [`inflate_into`], but a stream that ends short of the destination
/// is `Corrupt`: the caller knows the exact expected size.
pub fn inflate_exact_into(input: &[u8], output: &mut [u8]) -> Result<usize> {
    inflate_into_inner(input, &[], output, true)
}

/// Decompress a zlib (RFC 1950) stream into a caller-supplied destination,
/// returning the bytes written. Short-of-capacity clean streams succeed;
/// see [`inflate_into`]. No allocation is performed.
pub fn zlib_decompress_into(input: &[u8], output: &mut [u8]) -> Result<usize> {
    zlib_into_inner(input, &[], output, false)
}

/// Dictionary-primed form of [`zlib_decompress_into`]; the stream's preset
/// dictionary id is verified against `dictionary` as in
/// [`zlib_decompress_with_dictionary`].
pub fn zlib_decompress_into_with_dictionary(
    input: &[u8],
    dictionary: &[u8],
    output: &mut [u8],
) -> Result<usize> {
    zlib_into_inner(input, dictionary, output, false)
}

/// Like [`zlib_decompress_into`], but a stream that ends short of the
/// destination is `Corrupt`. This is the exact-length contract of a
/// DirectStorage zlib landing, whose destination size is known upfront.
pub fn zlib_decompress_exact_into(input: &[u8], output: &mut [u8]) -> Result<usize> {
    zlib_into_inner(input, &[], output, true)
}

fn inflate_into_inner(
    input: &[u8],
    dictionary: &[u8],
    output: &mut [u8],
    exact: bool,
) -> Result<usize> {
    let mut sink = SliceSink {
        buf: output,
        written: 0,
    };
    let written = decode_fast(Container::Raw, input, dictionary, &mut sink)?;
    if exact && written != sink.limit() {
        return Err(CompressError::Corrupt);
    }
    Ok(written)
}

fn zlib_into_inner(
    input: &[u8],
    dictionary: &[u8],
    output: &mut [u8],
    exact: bool,
) -> Result<usize> {
    let mut sink = SliceSink {
        buf: output,
        written: 0,
    };
    let written = decode_fast(Container::Zlib, input, dictionary, &mut sink)?;
    if exact && written != sink.limit() {
        return Err(CompressError::Corrupt);
    }
    Ok(written)
}

#[cfg(test)]
mod fast_tests {
    use super::*;

    #[test]
    fn into_apis_match_one_shot_and_enforce_limits() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i.wrapping_mul(31) >> 8) as u8).collect();
        for level in [0u8, 1, 6, 9] {
            let packed = zlib_compress(&data, level).unwrap();
            let mut exact = vec![0u8; data.len()];
            assert_eq!(
                zlib_decompress_exact_into(&packed, &mut exact).unwrap(),
                data.len()
            );
            assert_eq!(exact, data);
            // Short clean stream into an oversized destination: at-most
            // success reporting the bytes written, exact-mode refusal.
            let mut roomy = vec![0u8; data.len() + 16];
            assert_eq!(
                zlib_decompress_into(&packed, &mut roomy).unwrap(),
                data.len()
            );
            assert_eq!(
                zlib_decompress_exact_into(&packed, &mut roomy),
                Err(CompressError::Corrupt)
            );
            // One byte short of capacity.
            let mut tight = vec![0u8; data.len() - 1];
            assert_eq!(
                zlib_decompress_into(&packed, &mut tight),
                Err(CompressError::OutputTooLarge)
            );
            // Trailing garbage and a corrupted Adler-32 are rejected.
            let mut trailing = packed.clone();
            trailing.push(0);
            let mut scratch = vec![0u8; data.len()];
            assert_eq!(
                zlib_decompress_into(&trailing, &mut scratch),
                Err(CompressError::Corrupt)
            );
            let mut bad_adler = packed.clone();
            let last = bad_adler.len() - 1;
            bad_adler[last] ^= 1;
            assert_eq!(
                zlib_decompress_into(&bad_adler, &mut scratch),
                Err(CompressError::CrcMismatch)
            );
            // Raw form round-trips through inflate_into as well.
            let raw = deflate(&data, level).unwrap();
            assert_eq!(inflate_exact_into(&raw, &mut exact).unwrap(), data.len());
            assert_eq!(exact, data);
        }
    }

    #[test]
    fn into_apis_handle_empty_and_dictionary_streams() {
        let empty = zlib_compress(b"", 6).unwrap();
        let mut none: [u8; 0] = [];
        assert_eq!(zlib_decompress_into(&empty, &mut none), Ok(0));
        assert_eq!(zlib_decompress_exact_into(&empty, &mut none), Ok(0));

        let dictionary = b"the quick brown fox ";
        let mut with_dict = Deflater::new(6, Container::Zlib)
            .unwrap()
            .with_dictionary(dictionary)
            .unwrap();
        let mut packed = Vec::new();
        with_dict.write(b"the quick brown fox jumps", &mut packed).unwrap();
        with_dict.finish(&mut packed).unwrap();
        let mut out = vec![0u8; 25];
        assert_eq!(
            zlib_decompress_into_with_dictionary(&packed, dictionary, &mut out).unwrap(),
            25
        );
        assert_eq!(&out, b"the quick brown fox jumps");
        // Wrong dictionary id and missing dictionary are distinct errors.
        let mut scratch = vec![0u8; 25];
        assert_eq!(
            zlib_decompress_into_with_dictionary(&packed, b"other dictionary.......", &mut scratch),
            Err(CompressError::Corrupt)
        );
        assert_eq!(
            zlib_decompress_into(&packed, &mut scratch),
            Err(CompressError::Unsupported)
        );
    }
}
