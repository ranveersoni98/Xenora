fn fixed_literal_lengths() -> [u8; 288] {
    let mut lengths = [8u8; 288];
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    lengths
}

struct Frequencies {
    literal: [u32; 286],
    distance: [u32; 30],
    extra_bits: u64,
}

fn frequencies(tokens: &[Token]) -> Frequencies {
    let mut result = Frequencies {
        literal: [0; 286],
        distance: [0; 30],
        extra_bits: 0,
    };
    for token in tokens {
        if token.length == 0 {
            result.literal[usize::from(token.value)] += 1;
        } else {
            let symbol = length_symbol(usize::from(token.length));
            result.literal[257 + symbol] += 1;
            result.extra_bits += u64::from(LENGTH_EXTRA[symbol]);
            let dsymbol = distance_symbol(usize::from(token.value));
            result.distance[dsymbol] += 1;
            result.extra_bits += u64::from(DIST_EXTRA[dsymbol]);
        }
    }
    result.literal[END_OF_BLOCK] += 1;
    result
}

/// A prefix code needs two used symbols to be complete; add a harmless unused
/// one when fewer are present, as zlib does.
fn ensure_two(frequencies: &mut [u32]) {
    let used = frequencies.iter().filter(|&&count| count != 0).count();
    let mut missing = 2usize.saturating_sub(used);
    for slot in frequencies.iter_mut() {
        if missing == 0 {
            break;
        }
        if *slot == 0 {
            *slot = 1;
            missing -= 1;
        }
    }
}

enum Rle {
    Literal(u8),
    Repeat { symbol: u8, bits: u32, value: u32 },
}

fn run_length_encode(lengths: &[u8]) -> Vec<Rle> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < lengths.len() {
        let value = lengths[index];
        let mut run = 1;
        while index + run < lengths.len() && lengths[index + run] == value {
            run += 1;
        }
        if value == 0 {
            if run >= 11 {
                let take = run.min(138);
                out.push(Rle::Repeat {
                    symbol: 18,
                    bits: 7,
                    value: (take - 11) as u32,
                });
                index += take;
            } else if run >= 3 {
                out.push(Rle::Repeat {
                    symbol: 17,
                    bits: 3,
                    value: (run - 3) as u32,
                });
                index += run;
            } else {
                out.push(Rle::Literal(0));
                index += 1;
            }
        } else {
            out.push(Rle::Literal(value));
            index += 1;
            let mut left = run - 1;
            while left >= 3 {
                let take = left.min(6);
                out.push(Rle::Repeat {
                    symbol: 16,
                    bits: 2,
                    value: (take - 3) as u32,
                });
                index += take;
                left -= take;
            }
            for _ in 0..left {
                out.push(Rle::Literal(value));
                index += 1;
            }
        }
    }
    out
}

struct DynamicPlan {
    literal_lengths: Vec<u8>,
    distance_lengths: Vec<u8>,
    code_lengths: Vec<u8>,
    rle: Vec<Rle>,
    hlit: usize,
    hdist: usize,
    hclen: usize,
    header_bits: u64,
}

fn plan_dynamic(stats: &Frequencies) -> Option<DynamicPlan> {
    let mut literal = stats.literal;
    let mut distance = stats.distance;
    ensure_two(&mut literal);
    ensure_two(&mut distance);
    let literal_lengths = limited_lengths(&literal, 15)?;
    let distance_lengths = limited_lengths(&distance, 15)?;
    let hlit = literal_lengths
        .iter()
        .rposition(|&len| len != 0)
        .map_or(257, |p| (p + 1).max(257));
    let hdist = distance_lengths
        .iter()
        .rposition(|&len| len != 0)
        .map_or(1, |p| p + 1);
    let mut all = literal_lengths[..hlit].to_vec();
    all.extend_from_slice(&distance_lengths[..hdist]);
    let rle = run_length_encode(&all);
    let mut code_frequencies = [0u32; 19];
    for item in &rle {
        match item {
            Rle::Literal(value) => code_frequencies[usize::from(*value)] += 1,
            Rle::Repeat { symbol, .. } => code_frequencies[usize::from(*symbol)] += 1,
        }
    }
    ensure_two(&mut code_frequencies);
    let code_lengths = limited_lengths(&code_frequencies, 7)?;
    let hclen = CODE_LENGTH_ORDER
        .iter()
        .rposition(|&symbol| code_lengths[symbol] != 0)
        .map_or(4, |p| (p + 1).max(4));
    let mut header_bits = 5 + 5 + 4 + 3 * hclen as u64;
    for item in &rle {
        match item {
            Rle::Literal(value) => header_bits += u64::from(code_lengths[usize::from(*value)]),
            Rle::Repeat { symbol, bits, .. } => {
                header_bits += u64::from(code_lengths[usize::from(*symbol)]) + u64::from(*bits);
            }
        }
    }
    Some(DynamicPlan {
        literal_lengths,
        distance_lengths,
        code_lengths,
        rle,
        hlit,
        hdist,
        hclen,
        header_bits,
    })
}

fn weighted_bits(frequencies: &[u32], lengths: &[u8]) -> u64 {
    frequencies
        .iter()
        .zip(lengths)
        .map(|(&count, &len)| u64::from(count) * u64::from(len))
        .sum()
}

