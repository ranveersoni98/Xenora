// SPDX-License-Identifier: GPL-3.0-or-later

//! Counted UTF-16 strings in an RT_STRING resource block. Microsoft documents
//! the sixteen-slot layout under FindResourceW and LoadStringW, and the block
//! numbering in "The format of string resources" (The Old New Thing).

/// The one-based resource block ID and zero-based slot for a string ID.
/// A resource block ID must fit the Win32 integer resource identifier.
pub fn string_location(id: u32) -> Option<(u16, u8)> {
    Some((u16::try_from(id / 16 + 1).ok()?, (id % 16) as u8))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StringTableError {
    InvalidSlot,
    Truncated,
    TrailingData,
}

/// The selected string and its offset from the resource payload start, after
/// its length word. The string itself has no implicit terminating NUL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringSlot {
    pub byte_offset: usize,
    pub units: Vec<u16>,
}

/// Validate all sixteen counted strings in a single block before returning
/// the requested slot. Zero-length slots have zero units. UTF-16 units are
/// preserved verbatim, including embedded NULs and unpaired surrogates.
pub fn string_slot(bytes: &[u8], slot: u8) -> Result<StringSlot, StringTableError> {
    if slot >= 16 {
        return Err(StringTableError::InvalidSlot);
    }
    let mut offset = 0;
    let mut selected = None;
    for index in 0..16 {
        let count = bytes
            .get(offset..offset + 2)
            .ok_or(StringTableError::Truncated)?;
        let byte_len = usize::from(u16::from_le_bytes([count[0], count[1]])) * 2;
        offset += 2;
        let units = bytes
            .get(offset..offset + byte_len)
            .ok_or(StringTableError::Truncated)?;
        if index == slot {
            selected = Some(StringSlot {
                byte_offset: offset,
                units: units
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect(),
            });
        }
        offset += byte_len;
    }
    if offset != bytes.len() {
        return Err(StringTableError::TrailingData);
    }
    selected.ok_or(StringTableError::InvalidSlot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_ids_select_one_based_blocks_and_zero_based_slots() {
        assert_eq!(string_location(0), Some((1, 0)));
        assert_eq!(string_location(15), Some((1, 15)));
        assert_eq!(string_location(16), Some((2, 0)));
        assert_eq!(string_location(31), Some((2, 15)));
        assert_eq!(string_location(u32::MAX), None);
    }

    #[test]
    fn counted_strings_preserve_code_units_and_point_past_count() {
        // Two slots followed by fourteen empty slots. The first string has
        // an embedded NUL. The second contains a surrogate pair.
        let mut bytes = vec![2, 0, 65, 0, 0, 0, 2, 0, 0x3d, 0xd8, 0x00, 0xde];
        bytes.extend_from_slice(&[0; 28]);
        assert_eq!(
            string_slot(&bytes, 0),
            Ok(StringSlot {
                byte_offset: 2,
                units: vec![65, 0]
            })
        );
        assert_eq!(
            string_slot(&bytes, 1),
            Ok(StringSlot {
                byte_offset: 8,
                units: vec![0xd83d, 0xde00]
            })
        );
        assert_eq!(
            string_slot(&bytes, 15),
            Ok(StringSlot {
                byte_offset: 40,
                units: vec![]
            })
        );
    }

    #[test]
    fn reject_missing_count_or_payload_even_after_selected_slot() {
        assert_eq!(string_slot(&[0; 31], 0), Err(StringTableError::Truncated));
        assert_eq!(
            string_slot(&[255, 255], 0),
            Err(StringTableError::Truncated)
        );
        assert_eq!(
            string_slot(&[0; 33], 0),
            Err(StringTableError::TrailingData)
        );
        assert_eq!(
            string_slot(&[0; 32], 16),
            Err(StringTableError::InvalidSlot)
        );
    }
}
