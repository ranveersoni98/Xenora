// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

enum Stop {
    NeedInput,
    Fail(CompressError),
}

type Step<T> = std::result::Result<T, Stop>;

fn corrupt<T>() -> Step<T> {
    Err(Stop::Fail(CompressError::Corrupt))
}

const FAST_BITS: u32 = 10;

#[derive(Clone)]
struct Table {
    // Shared so the process-wide fixed tables can be cloned per block
    // without reallocating or rebuilding them.
    fast: std::sync::Arc<[u16]>,
    counts: [u16; 16],
    symbols: std::sync::Arc<[u16]>,
}

impl Table {
    /// Build a decoding table. Over-subscribed codes are rejected; incomplete
    /// codes only when `allow_incomplete` and at most one symbol is coded
    /// (RFC 1951 section 3.2.7 allows a lone distance code).
    fn build(lengths: &[u8], allow_incomplete: bool) -> Step<Self> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len > 15 {
                return corrupt();
            }
            counts[usize::from(len)] += 1;
        }
        let used = lengths.len() - usize::from(counts[0]);
        let mut left = 1i32;
        for count in &counts[1..] {
            left = (left << 1) - i32::from(*count);
            if left < 0 {
                return corrupt();
            }
        }
        // zlib accepts an incomplete length or distance code only when it is
        // empty or a single one-bit code; a literal/length alphabet of just
        // the end-of-block symbol is the practical case.
        let lone = used == 0 || (used == 1 && counts[1] == 1);
        if left > 0 && !(allow_incomplete && lone) {
            return corrupt();
        }
        let mut offsets = [0usize; 17];
        for len in 1..16 {
            offsets[len + 1] = offsets[len] + usize::from(counts[len]);
        }
        let mut symbols = vec![0u16; used];
        let mut next_code = [0u32; 16];
        let mut code = 0u32;
        for len in 1..16 {
            code = (code + u32::from(counts[len - 1] * u16::from(len > 1))) << 1;
            next_code[len] = code;
        }
        let mut fast = vec![0u16; 1 << FAST_BITS];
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
        Ok(Self {
            fast: std::sync::Arc::from(fast),
            counts,
            symbols: std::sync::Arc::from(symbols),
        })
    }
}

enum State {
    Header,
    BlockHeader,
    Stored {
        remaining: usize,
        last: bool,
    },
    Codes {
        literal: Table,
        distance: Table,
        last: bool,
    },
    Trailer,
    Boundary,
    Done,
}

