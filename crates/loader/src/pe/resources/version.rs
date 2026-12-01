// SPDX-License-Identifier: GPL-3.0-or-later

//! A bounded reader for the documented Win32 version-resource tree.
//!
//! Offsets refer to the original resource, so a caller can return pointers
//! into a guest-owned copy without exposing host addresses. The reader handles
//! the fixed-file information, translation array and localized UTF-16 strings.
//! See <https://learn.microsoft.com/en-us/windows/win32/menurc/vs-versioninfo>
//! and <https://learn.microsoft.com/en-us/windows/win32/menurc/string-str>.

use std::fmt;

const FIXED_INFO_SIZE: usize = 52;
const FIXED_INFO_SIGNATURE: u32 = 0xfeef04bd;

/// A malformed or unsupported version-resource structure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VersionError;

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid version resource")
    }
}

impl std::error::Error for VersionError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VersionValueKind {
    Binary,
    Utf16,
}

/// Location and encoding of a value within the original resource bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VersionValue {
    pub offset: usize,
    pub byte_len: usize,
    pub kind: VersionValueKind,
}

/// A validated version resource. The declared root length bounds all reads.
pub struct VersionInfo<'a> {
    bytes: &'a [u8],
    root: Block,
}

#[derive(Debug)]
struct Block {
    key: String,
    end: usize,
    value: VersionValue,
}

#[derive(Clone, Copy)]
enum Level {
    Root,
    Strings,
    Table,
    String,
    Variables,
    Translation,
}

impl VersionInfo<'_> {
    /// Read the declared resource, ignoring bytes after the root block.
    pub fn parse(bytes: &[u8]) -> Result<VersionInfo<'_>, VersionError> {
        let root = Block::read(bytes, 0)?;
        let bytes = &bytes[..root.end];
        root.validate(bytes, Level::Root)?;
        Ok(VersionInfo { bytes, root })
    }

    /// Declared root length in bytes.
    pub fn byte_len(&self) -> usize {
        self.root.end
    }

    /// Enumerate localized UTF-16 values in on-disk order. This lets guest
    /// version services append deterministic narrow-encoding copies to the
    /// caller-owned buffer while preserving all original offsets.
    pub fn string_values(&self) -> Result<Vec<VersionValue>, VersionError> {
        let mut values = Vec::new();
        if let Some(strings) = self.root.child(self.bytes, "StringFileInfo")? {
            strings.each_child(self.bytes, |table| {
                table.each_child(self.bytes, |entry| {
                    values.push(entry.value);
                    Ok(())
                })
            })?;
        }
        Ok(values)
    }

    /// Resolve the documented VerQueryValue sub-block paths, case-insensitively
    /// for ASCII keys. The returned value length is always in bytes, including
    /// the terminating UTF-16 NUL for strings. Unknown paths return `None`.
    pub fn query(&self, path: &str) -> Result<Option<VersionValue>, VersionError> {
        if path == "\\" {
            return Ok((self.root.value.byte_len != 0).then_some(self.root.value));
        }
        let Some(path) = path.strip_prefix('\\') else {
            return Ok(None);
        };
        let mut parts = path.split('\\');
        let Some(first) = parts.next() else {
            return Ok(None);
        };
        let Some(second) = parts.next() else {
            return Ok(None);
        };
        let third = parts.next();
        let valid = if first.eq_ignore_ascii_case("VarFileInfo") {
            second.eq_ignore_ascii_case("Translation") && third.is_none()
        } else {
            first.eq_ignore_ascii_case("StringFileInfo")
                && is_table_key(second)
                && third.is_some_and(|key| !key.is_empty())
                && parts.next().is_none()
        };
        if !valid {
            return Ok(None);
        }
        let Some(first) = self.root.child(self.bytes, first)? else {
            return Ok(None);
        };
        let Some(second) = first.child(self.bytes, second)? else {
            return Ok(None);
        };
        let value = match third {
            Some(key) => second.child(self.bytes, key)?.map(|block| block.value),
            None => Some(second.value),
        };
        Ok(value.filter(|value| value.byte_len != 0))
    }
}

fn align4(offset: usize) -> usize {
    // All offsets are bounded by the WORD-sized root or its child blocks.
    (offset + 3) & !3
}

fn word(bytes: &[u8], offset: usize) -> Result<u16, VersionError> {
    let bytes = bytes.get(offset..offset + 2).ok_or(VersionError)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn is_table_key(key: &str) -> bool {
    key.len() == 8 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Block {
    fn read(bytes: &[u8], start: usize) -> Result<Self, VersionError> {
        let len = usize::from(word(bytes, start)?);
        let end = start + len;
        if len < 8 || !len.is_multiple_of(2) || end > bytes.len() {
            return Err(VersionError);
        }
        let bytes = &bytes[..end];
        let value_len = usize::from(word(bytes, start + 2)?);
        let kind = match word(bytes, start + 4)? {
            0 => VersionValueKind::Binary,
            1 => VersionValueKind::Utf16,
            _ => return Err(VersionError),
        };
        let byte_len = match kind {
            VersionValueKind::Binary => value_len,
            VersionValueKind::Utf16 => value_len * 2,
        };
        let mut key = Vec::new();
        let mut key_end = start + 6;
        loop {
            let unit = word(bytes, key_end)?;
            key_end += 2;
            if unit == 0 {
                break;
            }
            key.push(unit);
        }
        let key = String::from_utf16(&key).map_err(|_| VersionError)?;
        // A valueless block may end just after its key with no padding.
        let offset = if byte_len == 0 && key_end == end {
            end
        } else {
            align4(key_end)
        };
        if key.is_empty() || offset + byte_len > end {
            return Err(VersionError);
        }
        if bytes[key_end..offset].iter().any(|byte| *byte != 0) {
            return Err(VersionError);
        }
        Ok(Self {
            key,
            end,
            value: VersionValue {
                offset,
                byte_len,
                kind,
            },
        })
    }

    fn each_child(
        &self,
        bytes: &[u8],
        mut visit: impl FnMut(Block) -> Result<(), VersionError>,
    ) -> Result<(), VersionError> {
        let bytes = &bytes[..self.end];
        let mut cursor = self.value.offset + self.value.byte_len;
        while cursor < self.end {
            let next = align4(cursor).min(self.end);
            if bytes[cursor..next].iter().any(|byte| *byte != 0) {
                return Err(VersionError);
            }
            if next == self.end {
                break;
            }
            let child = Self::read(bytes, next)?;
            cursor = child.end;
            visit(child)?;
        }
        Ok(())
    }

    fn child(&self, bytes: &[u8], name: &str) -> Result<Option<Self>, VersionError> {
        let mut result = None;
        self.each_child(bytes, |child| {
            if child.key.eq_ignore_ascii_case(name) {
                result = Some(child);
            }
            Ok(())
        })?;
        Ok(result)
    }

    fn validate(&self, bytes: &[u8], level: Level) -> Result<(), VersionError> {
        let value = &bytes[self.value.offset..self.value.offset + self.value.byte_len];
        match level {
            Level::Root => {
                if self.key != "VS_VERSION_INFO"
                    || self.value.kind != VersionValueKind::Binary
                    || (!value.is_empty()
                        && (value.len() != FIXED_INFO_SIZE
                            || value[..4] != FIXED_INFO_SIGNATURE.to_le_bytes()))
                {
                    return Err(VersionError);
                }
            }
            Level::Strings | Level::Table | Level::Variables => {
                if !value.is_empty() {
                    return Err(VersionError);
                }
            }
            Level::String => {
                if self.value.kind != VersionValueKind::Utf16
                    || value.len() < 2
                    || !value.ends_with(&[0, 0])
                {
                    return Err(VersionError);
                }
                let units = value
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|unit| u16::from_le_bytes(*unit));
                if char::decode_utf16(units).any(|unit| unit.is_err()) {
                    return Err(VersionError);
                }
            }
            Level::Translation => {
                if self.value.kind != VersionValueKind::Binary
                    || value.is_empty()
                    || !value.len().is_multiple_of(4)
                {
                    return Err(VersionError);
                }
            }
        }
        let mut keys = std::collections::BTreeSet::new();
        self.each_child(bytes, |child| {
            if !keys.insert(child.key.to_ascii_lowercase()) {
                return Err(VersionError);
            }
            let next = match level {
                Level::Root if child.key == "StringFileInfo" => Level::Strings,
                Level::Root if child.key == "VarFileInfo" => Level::Variables,
                Level::Strings if is_table_key(&child.key) => Level::Table,
                Level::Table => Level::String,
                Level::Variables if child.key == "Translation" => Level::Translation,
                _ => return Err(VersionError),
            };
            child.validate(bytes, next)
        })?;
        if matches!(level, Level::Strings | Level::Table | Level::Variables) && keys.is_empty() {
            return Err(VersionError);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_words(bytes: &mut [u8], offset: usize, words: &[u16]) {
        for (index, word) in words.iter().enumerate() {
            let at = offset + 2 * index;
            bytes[at..at + 2].copy_from_slice(&word.to_le_bytes());
        }
    }

    fn put_key(bytes: &mut [u8], offset: usize, key: &str) {
        put_words(bytes, offset, &key.encode_utf16().collect::<Vec<_>>());
    }

    // Hand-laid vector with known offsets, deliberately placing VarFileInfo
    // before StringFileInfo and omitting the final inter-block alignment.
    fn resource() -> Vec<u8> {
        let mut bytes = vec![0; 274];
        put_words(&mut bytes, 0, &[274, 52, 0]);
        put_key(&mut bytes, 6, "VS_VERSION_INFO");
        put_words(&mut bytes, 40, &[0x04bd, 0xfeef, 0, 1, 2, 1, 4, 3]);
        put_words(&mut bytes, 92, &[68, 0, 1]);
        put_key(&mut bytes, 98, "VarFileInfo");
        put_words(&mut bytes, 124, &[36, 4, 0]);
        put_key(&mut bytes, 130, "Translation");
        put_words(&mut bytes, 156, &[0x0409, 0x04b0]);
        put_words(&mut bytes, 160, &[114, 0, 1]);
        put_key(&mut bytes, 166, "StringFileInfo");
        put_words(&mut bytes, 196, &[78, 0, 1]);
        put_key(&mut bytes, 202, "040904b0");
        put_words(&mut bytes, 220, &[54, 7, 1]);
        put_key(&mut bytes, 226, "FileDescription");
        put_key(&mut bytes, 260, "Xenora");
        bytes
    }

    #[test]
    fn resolves_all_documented_query_forms() {
        let mut bytes = resource();
        // A caller may allocate a larger destination than the raw resource.
        bytes.extend_from_slice(&[0x99; 16]);
        let version = VersionInfo::parse(&bytes).unwrap();
        assert_eq!(version.byte_len(), 274);
        assert_eq!(
            version.query("\\").unwrap(),
            Some(VersionValue {
                offset: 40,
                byte_len: 52,
                kind: VersionValueKind::Binary,
            })
        );
        assert_eq!(
            &bytes[40..56],
            &[0xbd, 4, 0xef, 0xfe, 0, 0, 1, 0, 2, 0, 1, 0, 4, 0, 3, 0]
        );
        assert_eq!(
            version.query("\\VarFileInfo\\Translation").unwrap(),
            Some(VersionValue {
                offset: 156,
                byte_len: 4,
                kind: VersionValueKind::Binary,
            })
        );
        assert_eq!(&bytes[156..160], &[9, 4, 0xb0, 4]);
        assert_eq!(
            version
                .query("\\StringFileInfo\\040904B0\\FileDescription")
                .unwrap(),
            Some(VersionValue {
                offset: 260,
                byte_len: 14,
                kind: VersionValueKind::Utf16,
            })
        );
        assert_eq!(&bytes[260..274], b"X\0e\0n\0o\0r\0a\0\0\0");
        for path in [
            "",
            "VarFileInfo\\Translation",
            "\\VarFileInfo\\Translation\\extra",
            "\\StringFileInfo\\040904b0",
            "\\StringFileInfo\\040904b0\\CompanyName",
            "\\StringFileInfo\\040704b0\\FileDescription",
            "\\StringFileInfo\\040904b0\\FileDescription\\extra",
        ] {
            assert_eq!(version.query(path).unwrap(), None, "{path}");
        }
    }

    #[test]
    fn rejects_odd_block_lengths_and_empty_version_containers() {
        let mut bytes = resource();
        put_words(&mut bytes, 0, &[93]);
        assert!(VersionInfo::parse(&bytes).is_err());
        let mut bytes = resource();
        put_words(&mut bytes, 124, &[32, 0, 0]);
        assert!(VersionInfo::parse(&bytes).is_err());
        let mut bytes = resource();
        // Root with only an empty VarFileInfo container.
        put_words(&mut bytes, 0, &[124]);
        put_words(&mut bytes, 92, &[32, 0, 1]);
        assert!(VersionInfo::parse(&bytes).is_err());
    }

    #[test]
    fn rejects_malformed_resource_extents_values_and_keys() {
        let original = resource();
        for length in 0..original.len() {
            assert!(VersionInfo::parse(&original[..length]).is_err(), "{length}");
        }
        for (offset, word) in [
            (2, 51),       // fixed-info length
            (40, 0),       // fixed-info signature
            (92, 0),       // non-progressing child
            (124, 37),     // child extends beyond its parent
            (126, 3),      // incomplete translation pair
            (130, 0),      // missing translation key
            (198, 1),      // table with a value
            (222, 8),      // oversized localized value
            (260, 0xd800), // ill-formed UTF-16
            (272, 1),      // missing string terminator
        ] {
            let mut bytes = original.clone();
            put_words(&mut bytes, offset, &[word]);
            assert!(VersionInfo::parse(&bytes).is_err(), "{offset}");
        }
    }
}
