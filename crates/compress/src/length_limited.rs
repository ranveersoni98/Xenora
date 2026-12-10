// SPDX-License-Identifier: GPL-3.0-or-later
//! Optimal length-limited prefix codes by package-merge (the coin-collector
//! formulation of Larmore and Hirschberg). Shared by the Zstandard literal
//! coder (limit 11) and the DEFLATE block coder (limit 15).

/// Code lengths for `frequencies`, none longer than `limit` bits. Symbols with
/// a zero frequency get length zero. The result is a complete prefix code
/// (its Kraft sum is exactly one) with minimum total weighted length among all
/// codes under the limit. Returns `None` unless at least two symbols are used
/// and they fit in `limit` bits.
pub(crate) fn limited_lengths(frequencies: &[u32], limit: u32) -> Option<Vec<u8>> {
    let used: Vec<usize> = (0..frequencies.len())
        .filter(|&symbol| frequencies[symbol] != 0)
        .collect();
    let count = used.len();
    if count < 2 || limit == 0 || limit > 15 || count > 1usize << limit {
        return None;
    }
    // Leaves ordered by weight, ties by symbol, so the result is deterministic.
    let mut leaves: Vec<(u64, Vec<u16>)> = used
        .iter()
        .enumerate()
        .map(|(index, &symbol)| (u64::from(frequencies[symbol]), vec![index as u16]))
        .collect();
    leaves.sort_by_key(|(weight, members)| (*weight, members[0]));

    let mut current = leaves.clone();
    for _ in 1..limit {
        let mut packages: Vec<(u64, Vec<u16>)> = Vec::with_capacity(current.len() / 2);
        for pair in current.as_chunks::<2>().0 {
            let mut members = pair[0].1.clone();
            members.extend_from_slice(&pair[1].1);
            packages.push((pair[0].0 + pair[1].0, members));
        }
        let mut merged = Vec::with_capacity(leaves.len() + packages.len());
        let (mut a, mut b) = (0, 0);
        while a < leaves.len() || b < packages.len() {
            let take_leaf =
                b >= packages.len() || (a < leaves.len() && leaves[a].0 <= packages[b].0);
            if take_leaf {
                merged.push(leaves[a].clone());
                a += 1;
            } else {
                merged.push(packages[b].clone());
                b += 1;
            }
        }
        current = merged;
    }
    let mut lengths = vec![0u8; frequencies.len()];
    for (_, members) in current.iter().take(2 * count - 2) {
        for &member in members {
            lengths[used[usize::from(member)]] += 1;
        }
    }
    Some(lengths)
}

#[cfg(test)]
mod tests {
    use super::limited_lengths;

    fn kraft(lengths: &[u8]) -> f64 {
        lengths
            .iter()
            .filter(|&&len| len != 0)
            .map(|&len| 0.5f64.powi(i32::from(len)))
            .sum()
    }

    #[test]
    fn pathological_fibonacci_weights_stay_within_the_limit() {
        // Fibonacci weights force an unrestricted Huffman tree far deeper than
        // eleven bits.
        let mut frequencies = Vec::new();
        let (mut a, mut b) = (1u32, 1u32);
        for _ in 0..40 {
            frequencies.push(a);
            let next = a.saturating_add(b);
            a = b;
            b = next;
        }
        for limit in [11u32, 15] {
            let lengths = limited_lengths(&frequencies, limit).unwrap();
            assert!(lengths.iter().all(|&len| u32::from(len) <= limit));
            assert!((kraft(&lengths) - 1.0).abs() < 1e-12, "limit {limit}");
            assert!(lengths.iter().all(|&len| len != 0));
        }
    }

    #[test]
    fn loose_limit_matches_the_textbook_huffman_cost() {
        let frequencies = [5u32, 9, 12, 13, 16, 45];
        let lengths = limited_lengths(&frequencies, 15).unwrap();
        let cost: u32 = frequencies
            .iter()
            .zip(&lengths)
            .map(|(&count, &len)| count * u32::from(len))
            .sum();
        // The classic example costs 224 weighted bits.
        assert_eq!(cost, 224);
    }

    #[test]
    fn zero_frequencies_get_no_code_and_two_symbols_get_one_bit() {
        let lengths = limited_lengths(&[0, 7, 0, 3, 0], 11).unwrap();
        assert_eq!(lengths, [0, 1, 0, 1, 0]);
        assert!(limited_lengths(&[0, 7, 0], 11).is_none());
        assert!(limited_lengths(&[1, 1, 1, 1, 1], 2).is_none());
        assert!(limited_lengths(&[1, 1, 1, 1], 2).is_some());
    }

    #[test]
    fn full_byte_alphabet_with_a_skewed_distribution_is_complete() {
        let frequencies: Vec<u32> = (0..256u32).map(|i| 1 + i * i * i % 977).collect();
        let lengths = limited_lengths(&frequencies, 11).unwrap();
        assert!(lengths.iter().all(|&len| (1..=11).contains(&len)));
        assert!((kraft(&lengths) - 1.0).abs() < 1e-12);
    }
}
