// SPDX-License-Identifier: GPL-3.0-or-later

//! String comparison, search, case mapping, classification and folding.
//!
//! Comparison is code-unit order with the documented modifiers, not a full
//! linguistic collation (no collation elements, contractions or tailorings).
//! The modifiers Xenora does implement are exact for the repertoire it
//! carries: ASCII case folding, Latin-1/Greek/Cyrillic simple case mapping,
//! combining-mark removal for `NORM_IGNORENONSPACE`/`LINGUISTIC_IGNOREDIACRITIC`,
//! and symbol removal for `NORM_IGNORESYMBOLS`. A locale's tailored order is
//! therefore *not* modelled; the module documentation says so instead of
//! pretending to sort like Windows.
//!
//! `LCMAP_SORTKEY` produces a deterministic byte key whose lexicographic
//! order agrees with this module's comparison. It is a Xenora sort key, not a
//! byte-for-byte copy of a Windows NLS sort key, and the docs say so.

use super::{
    CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, ERROR_INVALID_FLAGS, LINGUISTIC_IGNORECASE,
    LINGUISTIC_IGNOREDIACRITIC, NORM_IGNORECASE, NORM_IGNORENONSPACE, NORM_IGNORESYMBOLS,
    SORT_STRINGSORT,
};

pub(crate) const LCMAP_LOWERCASE: u32 = 0x0000_0100;
pub(crate) const LCMAP_UPPERCASE: u32 = 0x0000_0200;
pub(crate) const LCMAP_SORTKEY: u32 = 0x0000_0400;
pub(crate) const LCMAP_BYTEREV: u32 = 0x0000_0800;

const MAP_FOLDCZONE: u32 = 0x0000_0010;
const MAP_PRECOMPOSED: u32 = 0x0000_0020;
const MAP_COMPOSITE: u32 = 0x0000_0040;
const MAP_FOLDDIGITS: u32 = 0x0000_0080;
const MAP_LOWERCASE: u32 = 0x0000_0100;
const MAP_UPPERCASE: u32 = 0x0000_0200;
const MAP_EXPAND_LIGATURES: u32 = 0x0000_2000;

/// Simple uppercase mapping for the repertoire the catalogue carries. The
/// returned unit is a single UTF-16 code unit; the full Unicode special
/// casings (`ß` to `SS`, final sigma) are not modelled.
pub(crate) fn upper(unit: u16) -> u16 {
    match unit {
        0x0061..=0x007A => unit - 32,
        0x00E0..=0x00FE if unit != 0x00F7 => unit - 32,
        0x00FF => 0x0178,
        0x0100..=0x012F if !unit.is_multiple_of(2) => unit - 1,
        0x0132..=0x0137 if !unit.is_multiple_of(2) => unit - 1,
        0x0139..=0x0148 if unit.is_multiple_of(2) => unit - 1,
        0x014A..=0x0177 if !unit.is_multiple_of(2) => unit - 1,
        0x03B1..=0x03C1 => unit - 32,
        0x03C2 => 0x03A3,
        0x03C3..=0x03CB => unit - 32,
        0x0430..=0x044F => unit - 32,
        0x0451 => 0x0401,
        _ => unit,
    }
}

/// Simple lowercase mapping; the inverse of [`upper`] for the same
/// repertoire.
pub(crate) fn lower(unit: u16) -> u16 {
    match unit {
        0x0041..=0x005A => unit + 32,
        0x00C0..=0x00DE if unit != 0x00D7 => unit + 32,
        0x0178 => 0x00FF,
        0x0100..=0x012E if unit.is_multiple_of(2) => unit + 1,
        0x0132..=0x0136 if unit.is_multiple_of(2) => unit + 1,
        0x0139..=0x0147 if !unit.is_multiple_of(2) => unit + 1,
        0x014A..=0x0176 if unit.is_multiple_of(2) => unit + 1,
        0x0391..=0x03A1 => unit + 32,
        0x03A3..=0x03AB => unit + 32,
        0x0401 => 0x0451,
        0x0410..=0x042F => unit + 32,
        _ => unit,
    }
}

/// Whether a unit is a combining mark the comparison modifiers can ignore.
pub(crate) fn is_combining(unit: u16) -> bool {
    (0x0300..=0x036F).contains(&unit) || (0x1AB0..=0x1AFF).contains(&unit)
}

/// The base letter of a Latin-1 precomposed character, used when diacritics
/// are ignored. The catalogue's accented repertoire is Latin-1; characters
/// outside it keep their code unit.
fn base_letter(unit: u16) -> Option<u16> {
    let base = match unit {
        0x00C0..=0x00C5 => 'A',
        0x00C7 => 'C',
        0x00C8..=0x00CB => 'E',
        0x00CC..=0x00CF => 'I',
        0x00D1 => 'N',
        0x00D2..=0x00D6 => 'O',
        0x00D9..=0x00DC => 'U',
        0x00DD => 'Y',
        0x00E0..=0x00E5 => 'a',
        0x00E7 => 'c',
        0x00E8..=0x00EB => 'e',
        0x00EC..=0x00EF => 'i',
        0x00F1 => 'n',
        0x00F2..=0x00F6 => 'o',
        0x00F9..=0x00FC => 'u',
        0x00FD => 'y',
        0x00FF => 'y',
        _ => return None,
    };
    Some(u16::from(base as u8))
}

/// Whether a unit is a symbol or punctuation mark for `NORM_IGNORESYMBOLS`.
pub(crate) fn is_symbol(unit: u16) -> bool {
    matches!(unit,
        0x0021..=0x002F
            | 0x003A..=0x0040
            | 0x005B..=0x0060
            | 0x007B..=0x007E
            | 0x00A1..=0x00BF
            | 0x2010..=0x2027
            | 0x2030..=0x205E)
}

/// Normalise one side of a comparison according to the documented
/// modifiers, returning the units that participate in the comparison.
fn normalized(units: &[u16], flags: u32) -> Vec<u16> {
    let ignore_case = flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) != 0;
    let ignore_non_space = flags & (NORM_IGNORENONSPACE | LINGUISTIC_IGNOREDIACRITIC) != 0;
    let ignore_symbols = flags & NORM_IGNORESYMBOLS != 0;
    let mut output = Vec::with_capacity(units.len());
    for &unit in units {
        if ignore_non_space && is_combining(unit) {
            continue;
        }
        if ignore_symbols && is_symbol(unit) {
            continue;
        }
        let unit = if ignore_non_space {
            base_letter(unit).unwrap_or(unit)
        } else {
            unit
        };
        output.push(if ignore_case { upper(unit) } else { unit });
    }
    output
}

/// Compare two strings under the documented modifiers. The result is the
/// `CompareString*` constant, never zero, because the caller has already
/// validated the flags and pointers.
pub(crate) fn compare(left: &[u16], right: &[u16], flags: u32) -> i32 {
    let left = normalized(left, flags);
    let right = normalized(right, flags);
    match left.cmp(&right) {
        std::cmp::Ordering::Less => CSTR_LESS_THAN,
        std::cmp::Ordering::Equal => CSTR_EQUAL,
        std::cmp::Ordering::Greater => CSTR_GREATER_THAN,
    }
}

/// `CompareStringOrdinal`: UTF-16 code-unit order, with the invariant simple
/// uppercase fold when `ignore_case` is set.
pub(crate) fn compare_ordinal(left: &[u16], right: &[u16], ignore_case: bool) -> i32 {
    let compare_unit = |a: u16, b: u16| {
        if ignore_case {
            (upper(a), upper(b))
        } else {
            (a, b)
        }
    };
    for (&a, &b) in left.iter().zip(right.iter()) {
        let (a, b) = compare_unit(a, b);
        if a != b {
            return if a < b {
                CSTR_LESS_THAN
            } else {
                CSTR_GREATER_THAN
            };
        }
    }
    match left.len().cmp(&right.len()) {
        std::cmp::Ordering::Less => CSTR_LESS_THAN,
        std::cmp::Ordering::Equal => CSTR_EQUAL,
        std::cmp::Ordering::Greater => CSTR_GREATER_THAN,
    }
}

/// The comparison flags `FindNLSString*` accepts.
pub(crate) fn compare_flags_valid(flags: u32) -> bool {
    let allowed = NORM_IGNORECASE
        | NORM_IGNORENONSPACE
        | NORM_IGNORESYMBOLS
        | LINGUISTIC_IGNORECASE
        | LINGUISTIC_IGNOREDIACRITIC
        | SORT_STRINGSORT;
    flags & !allowed == 0
}

fn starts_with(haystack: &[u16], needle: &[u16], flags: u32) -> bool {
    haystack.len() >= needle.len()
        && compare(&haystack[..needle.len()], needle, flags) == CSTR_EQUAL
}

fn ends_with(haystack: &[u16], needle: &[u16], flags: u32) -> bool {
    haystack.len() >= needle.len()
        && compare(&haystack[haystack.len() - needle.len()..], needle, flags) == CSTR_EQUAL
}

/// Find a substring under the documented `FIND_*` modes. Returns the index
/// and length in UTF-16 units, or `None`.
pub(crate) fn find(haystack: &[u16], needle: &[u16], flags: u32) -> Option<(usize, usize)> {
    const FIND_STARTSWITH: u32 = 0x0010_0000;
    const FIND_ENDSWITH: u32 = 0x0020_0000;
    const FIND_FROMEND: u32 = 0x0080_0000;
    // A needle longer than the haystack (or an empty needle) cannot match; the
    // caller has already validated the pointers, and the slice arithmetic
    // below would otherwise run past the source.
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    if flags & FIND_STARTSWITH != 0 {
        return starts_with(haystack, needle, flags).then_some((0, needle.len()));
    }
    if flags & FIND_ENDSWITH != 0 {
        return ends_with(haystack, needle, flags)
            .then(|| (haystack.len() - needle.len(), needle.len()));
    }
    let compare_flags = flags & !(0x0010_0000 | 0x0020_0000 | 0x0040_0000 | 0x0080_0000);
    if flags & FIND_FROMEND != 0 {
        (0..=haystack.len().saturating_sub(needle.len()))
            .rev()
            .find(|&at| {
                compare(&haystack[at..at + needle.len()], needle, compare_flags) == CSTR_EQUAL
            })
            .map(|at| (at, needle.len()))
    } else {
        (0..=haystack.len().saturating_sub(needle.len()))
            .find(|&at| {
                compare(&haystack[at..at + needle.len()], needle, compare_flags) == CSTR_EQUAL
            })
            .map(|at| (at, needle.len()))
    }
}

/// `LCMapString*` without the sort key: lower or upper case for the
/// repertoire, title case refused because the documented word-breaking rules
/// need a linguistic word segmenter Xenora does not model. With neither case
/// flag the string is copied unchanged, and `LCMAP_BYTEREV` reverses the byte
/// order of the result.
pub(crate) fn map_case(units: &[u16], flags: u32) -> Result<Vec<u16>, u32> {
    let allowed = LCMAP_LOWERCASE | LCMAP_UPPERCASE | LCMAP_BYTEREV;
    if flags & !allowed != 0 {
        return Err(ERROR_INVALID_FLAGS);
    }
    if flags & LCMAP_LOWERCASE != 0 && flags & LCMAP_UPPERCASE != 0 {
        return Err(ERROR_INVALID_FLAGS);
    }
    let mut output: Vec<u16> = if flags & LCMAP_LOWERCASE != 0 {
        units.iter().copied().map(lower).collect()
    } else if flags & LCMAP_UPPERCASE != 0 {
        units.iter().copied().map(upper).collect()
    } else {
        units.to_vec()
    };
    if flags & LCMAP_BYTEREV != 0 {
        // The documented byte reversal applies to the whole destination, not
        // to the unit order: reverse the units' in-memory (little-endian)
        // bytes and read them back.
        let mut bytes: Vec<u8> = output.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        bytes.reverse();
        output = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
    }
    Ok(output)
}

/// The flags a sort-key mapping accepts: the sort-key and byte-reversal bits
/// plus the documented comparison modifiers. Case mapping flags are not part
/// of a sort key and are rejected by the caller.
pub(crate) fn sort_key_flags_valid(flags: u32) -> bool {
    let allowed = LCMAP_SORTKEY
        | LCMAP_BYTEREV
        | NORM_IGNORECASE
        | NORM_IGNORENONSPACE
        | NORM_IGNORESYMBOLS
        | LINGUISTIC_IGNORECASE
        | LINGUISTIC_IGNOREDIACRITIC
        | SORT_STRINGSORT;
    flags & !allowed == 0
}

/// The deterministic sort key: the units normalised by the comparison
/// modifiers, as big-endian bytes, each followed by a separator that keeps the
/// order prefix-free.
pub(crate) fn sort_key(units: &[u16], flags: u32) -> Vec<u8> {
    let normalized = normalized(units, flags);
    let mut key = Vec::with_capacity(normalized.len() * 3 + 1);
    for unit in normalized {
        key.extend(unit.to_be_bytes());
        key.push(1);
    }
    key.push(0);
    if flags & LCMAP_BYTEREV != 0 {
        key.reverse();
    }
    key
}

/// `CT_CTYPE1` classification for one BMP code unit. Supplementary-plane
/// input is represented as surrogate units here and remains outside this
/// bounded per-unit table.
pub(crate) fn ctype1(unit: u16) -> u16 {
    let Some(unit) = char::from_u32(u32::from(unit)) else {
        return 0;
    };
    let mut encoded = [0; 4];
    xenora_nls::classification::classify(unit.encode_utf8(&mut encoded), 1)
        .ok()
        .and_then(|classes| classes.first().copied())
        .unwrap_or(0)
}

/// A bounded `CT_CTYPE3`: diacritics, vowels and the ASCII letter classes.
pub(crate) fn ctype3(unit: u16) -> u16 {
    const NONSPACING: u16 = 0x0001;
    const DIACRITIC: u16 = 0x0002;
    const VOWEL: u16 = 0x0004;
    const IDEOGRAPHIC: u16 = 0x0010;
    const KATAKANA: u16 = 0x0020;
    const HIRAGANA: u16 = 0x0040;
    const HALFWIDTH_KATAKANA: u16 = 0x0080;
    if is_combining(unit) {
        return NONSPACING | DIACRITIC;
    }
    match unit {
        0x00C0..=0x00FF if !matches!(unit, 0x00D7 | 0x00F7) => DIACRITIC,
        0x0041 | 0x0045 | 0x0049 | 0x004F | 0x0055 | 0x0061 | 0x0065 | 0x0069 | 0x006F | 0x0075 => {
            VOWEL
        }
        0x3041..=0x3096 => HIRAGANA,
        0x30A1..=0x30FA => KATAKANA,
        0xFF66..=0xFF9D => HALFWIDTH_KATAKANA,
        0x4E00..=0x9FFF => IDEOGRAPHIC,
        _ => 0,
    }
}

/// The documented `FoldString` pictures.
pub(crate) fn fold(units: &[u16], flags: u32) -> Result<Vec<u16>, u32> {
    let allowed = MAP_FOLDCZONE
        | MAP_PRECOMPOSED
        | MAP_COMPOSITE
        | MAP_FOLDDIGITS
        | MAP_LOWERCASE
        | MAP_UPPERCASE
        | MAP_EXPAND_LIGATURES;
    if flags & !allowed != 0 {
        return Err(ERROR_INVALID_FLAGS);
    }
    if flags & MAP_PRECOMPOSED != 0 && flags & MAP_COMPOSITE != 0 {
        return Err(ERROR_INVALID_FLAGS);
    }
    if flags & MAP_LOWERCASE != 0 && flags & MAP_UPPERCASE != 0 {
        return Err(ERROR_INVALID_FLAGS);
    }
    let units: Vec<u16> = if flags & MAP_LOWERCASE != 0 {
        units.iter().copied().map(lower).collect()
    } else if flags & MAP_UPPERCASE != 0 {
        units.iter().copied().map(upper).collect()
    } else {
        units.to_vec()
    };
    let mut output = Vec::with_capacity(units.len());
    for &unit in &units {
        if flags & MAP_FOLDCZONE != 0 {
            match unit {
                // Fullwidth ASCII folds to its ASCII counterpart.
                0xFF01..=0xFF5E => {
                    output.push(unit - 0xFEE0);
                    continue;
                }
                0x3000 => {
                    output.push(0x0020);
                    continue;
                }
                _ => {}
            }
        }
        if flags & MAP_EXPAND_LIGATURES != 0 {
            match unit {
                // The compatibility ligatures.
                0xFB00 => {
                    output.extend(['f' as u16, 'f' as u16]);
                    continue;
                }
                0xFB01 => {
                    output.extend(['f' as u16, 'i' as u16]);
                    continue;
                }
                0xFB02 => {
                    output.extend(['f' as u16, 'l' as u16]);
                    continue;
                }
                0xFB03 => {
                    output.extend(['f' as u16, 'f' as u16, 'i' as u16]);
                    continue;
                }
                0xFB04 => {
                    output.extend(['f' as u16, 'f' as u16, 'l' as u16]);
                    continue;
                }
                _ => {}
            }
        }
        // `MAP_FOLDDIGITS` is accepted but has no effect: the modelled digits
        // are ASCII, which already map to themselves.
        output.push(unit);
    }
    if flags & MAP_COMPOSITE != 0 {
        return Ok(super::normaliz::decompose(&output, false));
    }
    if flags & MAP_PRECOMPOSED != 0 {
        return Ok(super::normaliz::compose(&output));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn case_insensitive_compare_and_ordinal_agree_on_ascii() {
        assert_eq!(
            compare(&units("HELLO"), &units("hello"), NORM_IGNORECASE),
            CSTR_EQUAL
        );
        assert_eq!(
            compare_ordinal(&units("HELLO"), &units("hello"), true),
            CSTR_EQUAL
        );
        assert_eq!(
            compare_ordinal(&units("HELLO"), &units("hello"), false),
            CSTR_LESS_THAN
        );
        assert_eq!(compare(&units("abc"), &units("abd"), 0), CSTR_LESS_THAN);
    }

    #[test]
    fn diacritics_can_be_ignored() {
        assert_eq!(
            compare(&units("café"), &units("cafe"), LINGUISTIC_IGNOREDIACRITIC),
            CSTR_EQUAL
        );
        assert_ne!(compare(&units("café"), &units("cafe"), 0), CSTR_EQUAL);
    }

    #[test]
    fn find_honours_start_end_and_reverse() {
        let haystack = units("banana");
        let needle = units("an");
        assert_eq!(find(&haystack, &needle, 0), Some((1, 2)));
        assert_eq!(find(&haystack, &needle, 0x0080_0000), Some((3, 2)));
        assert_eq!(find(&haystack, &needs("ban"), 0x0010_0000), Some((0, 3)));
        assert_eq!(find(&haystack, &needle, 0x0020_0000), None);
    }

    fn needs(text: &str) -> Vec<u16> {
        units(text)
    }

    #[test]
    fn sort_keys_order_like_comparison() {
        let a = sort_key(&units("abc"), 0);
        let b = sort_key(&units("abd"), 0);
        assert!(a < b);
        assert_eq!(sort_key(&units("abc"), 0), a);
    }

    #[test]
    fn a_needle_longer_than_the_haystack_never_matches() {
        assert_eq!(find(&[], &units("a"), 0), None);
        assert_eq!(find(&[], &units("a"), 0x0020_0000), None);
        assert_eq!(find(&units("ab"), &units("abc"), 0), None);
        assert_eq!(find(&units("ab"), &units("abc"), 0x0080_0000), None);
        assert_eq!(find(&units("ab"), &units("abc"), 0x0010_0000), None);
        assert_eq!(find(&units("ab"), &units("abc"), 0x0020_0000), None);
    }

    #[test]
    fn mapping_without_a_case_flag_is_the_identity() {
        assert_eq!(map_case(&units("aBc"), 0).unwrap(), units("aBc"));
        let reversed: Vec<u8> = units("aBc")
            .iter()
            .flat_map(|unit| unit.to_le_bytes())
            .rev()
            .collect();
        let expected: Vec<u16> = reversed
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert_eq!(map_case(&units("aBc"), LCMAP_BYTEREV).unwrap(), expected);
    }

    #[test]
    fn folding_only_changes_what_its_flags_name() {
        assert_eq!(fold(&units("ＡＢ"), 0).unwrap(), units("ＡＢ"));
        assert_eq!(fold(&units("ＡＢ"), MAP_FOLDCZONE).unwrap(), units("AB"));
        assert_eq!(fold(&units("ﬁ"), 0).unwrap(), units("ﬁ"));
        assert_eq!(
            fold(&units("ﬁ"), MAP_EXPAND_LIGATURES).unwrap(),
            units("fi")
        );
        assert_eq!(fold(&units("aB"), MAP_UPPERCASE).unwrap(), units("AB"));
        assert_eq!(fold(&units("aB"), MAP_LOWERCASE).unwrap(), units("ab"));
    }
}
