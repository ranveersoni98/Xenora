// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded Microsoft Cabinet (`MS-CAB`) archive parser and extractor.
//!
//! The parser validates fixed structure, bounds, names, folder/file ordering
//! and CFDATA checksums. Extraction supports uncompressed, MSZIP and LZX
//! folders (LZX windows of 2^15 to 2^21 bytes). Quantum and unknown
//! compression types fail explicitly.
//!
//! [`CabBuilder`] writes single-cabinet archives with uncompressed or MSZIP
//! folders. It is the format layer under the FCI (File Compression Interface)
//! services. Both directions follow the public MS-CAB description.

use crate::{CompressError, Result, crc32, deflate, lzx, mszip};

/// File attribute bits of a CFFILE record.
pub const ATTR_READONLY: u16 = 0x01;
pub const ATTR_HIDDEN: u16 = 0x02;
pub const ATTR_SYSTEM: u16 = 0x04;
pub const ATTR_ARCHIVE: u16 = 0x20;
pub const ATTR_EXECUTE: u16 = 0x40;
/// The file name is UTF-8 rather than the local code page.
pub const ATTR_NAME_IS_UTF: u16 = 0x80;

/// Compression type of a folder (low nibble of `typeCompress`).
pub const TYPE_NONE: u16 = 0;
pub const TYPE_MSZIP: u16 = 1;
pub const TYPE_QUANTUM: u16 = 2;
pub const TYPE_LZX: u16 = 3;

/// Uncompressed bytes in one CFDATA block (all but the last of a folder).
const BLOCK_SIZE: usize = 32 * 1024;
const MAX_FOLDERS: usize = 64;
const MAX_FILES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CabFile {
    pub name: String,
    pub size: u32,
    pub folder_index: u16,
    pub folder_offset: u32,
    pub attributes: u16,
    /// MS-DOS date and time of the file.
    pub date: u16,
    pub time: u16,
}

#[derive(Clone, Debug)]
struct Folder {
    data_offset: usize,
    blocks: u16,
    compression: u16,
}

#[derive(Clone, Debug)]
pub struct Cabinet {
    pub files: Vec<CabFile>,
    pub cabinet_size: u32,
    pub folder_count: u16,
    pub file_count: u16,
    pub set_id: u16,
    pub cabinet_index: u16,
    pub has_reserved: bool,
    folders: Vec<Folder>,
    data: Vec<u8>,
}

fn u16le(input: &[u8], pos: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        input
            .get(pos..pos + 2)
            .ok_or(CompressError::Truncated)?
            .try_into()
            .unwrap(),
    ))
}
fn u32le(input: &[u8], pos: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        input
            .get(pos..pos + 4)
            .ok_or(CompressError::Truncated)?
            .try_into()
            .unwrap(),
    ))
}

pub fn parse(input: &[u8]) -> Result<Cabinet> {
    if input.len() > crate::MAX_INPUT {
        return Err(CompressError::InputTooLarge);
    }
    if input.len() < 36 || &input[..4] != b"MSCF" {
        return Err(CompressError::Corrupt);
    }
    let cabinet_size = u32le(input, 8)? as usize;
    if cabinet_size != input.len() {
        return Err(CompressError::Corrupt);
    }
    let files_offset = u32le(input, 16)? as usize;
    let folder_count = usize::from(u16le(input, 26)?);
    let file_count = usize::from(u16le(input, 28)?);
    let flags = u16le(input, 30)?;
    if folder_count == 0 || folder_count > MAX_FOLDERS || file_count > MAX_FILES {
        return Err(CompressError::Corrupt);
    }
    // A cabinet chained to a previous or next one carries extra name fields
    // after the header, and its folders and files may continue across the
    // set. The bounded extractor reads single cabinets only.
    if flags & 0x0003 != 0 {
        return Err(CompressError::Unsupported);
    }
    let mut header_size = 36usize;
    if flags & 0x0004 != 0 {
        if input.len() < 42 {
            return Err(CompressError::Truncated);
        }
        let reserved_header = usize::from(u16le(input, 36)?);
        header_size = 42usize
            .checked_add(reserved_header)
            .ok_or(CompressError::Corrupt)?;
        // Per-folder and per-data reserved bytes are not supported by the
        // bounded extractor because their layout shifts every later record.
        if input[38] != 0 || input[39] != 0 {
            return Err(CompressError::Unsupported);
        }
    }
    let folders_end = header_size
        .checked_add(folder_count.checked_mul(8).ok_or(CompressError::Corrupt)?)
        .ok_or(CompressError::Corrupt)?;
    if folders_end > input.len() || files_offset < folders_end {
        return Err(CompressError::Corrupt);
    }
    let mut folders = Vec::with_capacity(folder_count);
    for index in 0..folder_count {
        let pos = header_size + index * 8;
        folders.push(Folder {
            data_offset: u32le(input, pos)? as usize,
            blocks: u16le(input, pos + 4)?,
            compression: u16le(input, pos + 6)?,
        });
    }
    let mut files = Vec::with_capacity(file_count);
    let mut pos = files_offset;
    for _ in 0..file_count {
        if pos.checked_add(16).ok_or(CompressError::Corrupt)? > input.len() {
            return Err(CompressError::Truncated);
        }
        let size = u32le(input, pos)?;
        let folder_offset = u32le(input, pos + 4)?;
        let folder_index = u16le(input, pos + 8)?;
        let date = u16le(input, pos + 10)?;
        let time = u16le(input, pos + 12)?;
        let attributes = u16le(input, pos + 14)?;
        let name_start = pos + 16;
        let name_end = input[name_start..]
            .iter()
            .position(|&b| b == 0)
            .map(|n| name_start + n)
            .ok_or(CompressError::Truncated)?;
        if name_end == name_start || name_end - name_start > 255 {
            return Err(CompressError::Corrupt);
        }
        let name_bytes = &input[name_start..name_end];
        if name_bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
            return Err(CompressError::Corrupt);
        }
        let name = String::from_utf8(name_bytes.to_vec()).map_err(|_| CompressError::Corrupt)?;
        if usize::from(folder_index) >= folder_count {
            return Err(CompressError::Corrupt);
        }
        files.push(CabFile {
            name,
            size,
            folder_index,
            folder_offset,
            attributes,
            date,
            time,
        });
        pos = name_end + 1;
    }
    for folder in &folders {
        if folder.data_offset < pos || folder.data_offset >= input.len() {
            return Err(CompressError::Corrupt);
        }
    }
    // Validate every CFDATA block and checksum before exposing the archive.
    for folder in &folders {
        let mut pos = folder.data_offset;
        for _ in 0..folder.blocks {
            let checksum = u32le(input, pos)?;
            let compressed = usize::from(u16le(input, pos + 4)?);
            let uncompressed = usize::from(u16le(input, pos + 6)?);
            pos += 8;
            let bytes = input
                .get(pos..pos.checked_add(compressed).ok_or(CompressError::Corrupt)?)
                .ok_or(CompressError::Truncated)?;
            if checksum != 0 {
                let actual =
                    crc32::cfdata_block_checksum(compressed as u16, uncompressed as u16, bytes);
                if actual != checksum {
                    return Err(CompressError::CrcMismatch);
                }
            }
            if uncompressed > 32 * 1024 * 1024 || compressed > input.len() {
                return Err(CompressError::Corrupt);
            }
            pos += compressed;
        }
    }
    Ok(Cabinet {
        files,
        cabinet_size: cabinet_size as u32,
        folder_count: folder_count as u16,
        file_count: file_count as u16,
        set_id: u16le(input, 32)?,
        cabinet_index: u16le(input, 34)?,
        has_reserved: flags & 0x0004 != 0,
        folders,
        data: input.to_vec(),
    })
}

impl Cabinet {
    pub fn extract(&self, name: &str) -> Result<Vec<u8>> {
        let file = self
            .files
            .iter()
            .find(|f| f.name == name)
            .ok_or(CompressError::Corrupt)?;
        let folder = self
            .folders
            .get(usize::from(file.folder_index))
            .ok_or(CompressError::Corrupt)?;
        let plain = self.folder_data(folder)?;
        let start = usize::try_from(file.folder_offset).map_err(|_| CompressError::Corrupt)?;
        let end = start
            .checked_add(file.size as usize)
            .ok_or(CompressError::Corrupt)?;
        let bytes = plain.get(start..end).ok_or(CompressError::Corrupt)?;
        Ok(bytes.to_vec())
    }

    /// The compression type word (`typeCompress`) of the folder holding `name`.
    pub fn compression_of(&self, name: &str) -> Option<u16> {
        let file = self.files.iter().find(|f| f.name == name)?;
        Some(
            self.folders
                .get(usize::from(file.folder_index))?
                .compression,
        )
    }

    fn folder_data(&self, folder: &Folder) -> Result<Vec<u8>> {
        let compression = folder.compression & 0x000f;
        let mut pos = folder.data_offset;
        let mut plain = Vec::new();
        let mut stream = Vec::new();
        let mut frames = Vec::new();
        let mut produced = 0usize;
        for _ in 0..folder.blocks {
            let compressed = usize::from(u16le(&self.data, pos + 4)?);
            let uncompressed = usize::from(u16le(&self.data, pos + 6)?);
            pos += 8;
            let bytes = self
                .data
                .get(pos..pos + compressed)
                .ok_or(CompressError::Truncated)?;
            pos += compressed;
            match compression {
                TYPE_NONE => {
                    if compressed != uncompressed {
                        return Err(CompressError::Corrupt);
                    }
                    plain.extend_from_slice(bytes);
                }
                TYPE_MSZIP => {
                    // Each block is primed with the 32 KiB that precede it.
                    let history = &plain[plain.len().saturating_sub(BLOCK_SIZE)..];
                    let decoded = mszip::decompress(bytes, uncompressed, history)?;
                    if decoded.len() != uncompressed {
                        return Err(CompressError::Corrupt);
                    }
                    plain.extend_from_slice(&decoded);
                }
                TYPE_LZX => {
                    // One stream spans the whole folder.
                    stream.extend_from_slice(bytes);
                    frames.push(uncompressed);
                }
                TYPE_QUANTUM => return Err(CompressError::Unsupported),
                _ => return Err(CompressError::Corrupt),
            }
            produced += uncompressed;
            if produced > crate::MAX_OUTPUT {
                return Err(CompressError::OutputTooLarge);
            }
        }
        if compression == TYPE_LZX {
            let window_bits = u32::from((folder.compression >> 8) & 0x1f);
            return lzx::decode_stream(window_bits, &stream, &frames);
        }
        Ok(plain)
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Per-file metadata stored in a CFFILE record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileMeta {
    pub attributes: u16,
    /// MS-DOS date: `(year - 1980) << 9 | month << 5 | day`.
    pub date: u16,
    /// MS-DOS time: `hour << 11 | minute << 5 | second / 2`.
    pub time: u16,
}

/// How [`CabBuilder`] compresses a folder it is given plain data for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    MsZip,
}

/// One CFDATA block of a folder that was compressed elsewhere.
#[derive(Clone, Debug)]
pub struct CfData {
    pub payload: Vec<u8>,
    /// Uncompressed bytes this block stands for.
    pub uncompressed: u16,
}

enum Content {
    Plain {
        compression: Compression,
        data: Vec<u8>,
    },
    Blocks {
        type_word: u16,
        blocks: Vec<CfData>,
    },
}

struct BuildFile {
    name: String,
    size: u32,
    meta: FileMeta,
}

struct BuildFolder {
    content: Content,
    files: Vec<BuildFile>,
}

/// Builds one cabinet in memory.
///
/// A folder is a single compression stream holding its files back to back, cut
/// into CFDATA blocks of 32 768 uncompressed bytes. MSZIP blocks are
/// `CK` + a DEFLATE stream primed with the previous 32 KiB of the folder.
pub struct CabBuilder {
    set_id: u16,
    folders: Vec<BuildFolder>,
}

fn validate_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 255 || bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err(CompressError::Corrupt);
    }
    Ok(())
}

impl CabBuilder {
    pub fn new(set_id: u16) -> Self {
        Self {
            set_id,
            folders: Vec::new(),
        }
    }

    /// Start a folder compressed by this builder; returns its index.
    pub fn add_folder(&mut self, compression: Compression) -> usize {
        self.folders.push(BuildFolder {
            content: Content::Plain {
                compression,
                data: Vec::new(),
            },
            files: Vec::new(),
        });
        self.folders.len() - 1
    }

    /// Append a file to a folder created by [`add_folder`](Self::add_folder).
    /// A non-ASCII name sets [`ATTR_NAME_IS_UTF`].
    pub fn add_file(
        &mut self,
        folder: usize,
        name: &str,
        data: &[u8],
        mut meta: FileMeta,
    ) -> Result<()> {
        validate_name(name)?;
        let folder = self.folders.get_mut(folder).ok_or(CompressError::Corrupt)?;
        let Content::Plain {
            data: folder_data, ..
        } = &mut folder.content
        else {
            return Err(CompressError::Unsupported);
        };
        if folder_data.len() + data.len() > crate::MAX_INPUT {
            return Err(CompressError::InputTooLarge);
        }
        if !name.is_ascii() {
            meta.attributes |= ATTR_NAME_IS_UTF;
        }
        folder_data.extend_from_slice(data);
        folder.files.push(BuildFile {
            name: name.to_owned(),
            size: data.len() as u32,
            meta,
        });
        Ok(())
    }

    /// Add a folder whose CFDATA blocks were produced elsewhere (for example
    /// an LZX stream). `files` are `(name, size, metadata)` in folder order.
    /// Every block but the last must stand for 32 768 bytes.
    pub fn add_precompressed_folder(
        &mut self,
        type_word: u16,
        blocks: Vec<CfData>,
        files: &[(&str, u32, FileMeta)],
    ) -> Result<usize> {
        let mut entries = Vec::with_capacity(files.len());
        for &(name, size, mut meta) in files {
            validate_name(name)?;
            if !name.is_ascii() {
                meta.attributes |= ATTR_NAME_IS_UTF;
            }
            entries.push(BuildFile {
                name: name.to_owned(),
                size,
                meta,
            });
        }
        self.folders.push(BuildFolder {
            content: Content::Blocks { type_word, blocks },
            files: entries,
        });
        Ok(self.folders.len() - 1)
    }

    pub fn file_count(&self) -> usize {
        self.folders.iter().map(|f| f.files.len()).sum()
    }

    /// Serialize the cabinet. Fails for a folder without data, and past the
    /// limits [`parse`] enforces (64 folders, 1024 files).
    pub fn finish(&self) -> Result<Vec<u8>> {
        if self.folders.is_empty()
            || self.folders.len() > MAX_FOLDERS
            || self.file_count() > MAX_FILES
        {
            return Err(CompressError::Unsupported);
        }
        let mut compressed = Vec::with_capacity(self.folders.len());
        for folder in &self.folders {
            let (type_word, blocks) = match &folder.content {
                Content::Plain { compression, data } => (
                    type_word_of(*compression),
                    compress_blocks(*compression, data)?,
                ),
                Content::Blocks { type_word, blocks } => (*type_word, blocks.clone()),
            };
            if blocks.is_empty() || blocks.len() > usize::from(u16::MAX) {
                return Err(CompressError::Unsupported);
            }
            compressed.push((type_word, blocks));
        }

        let files_offset = 36 + 8 * self.folders.len();
        let files_size: usize = self
            .folders
            .iter()
            .flat_map(|f| &f.files)
            .map(|f| 16 + f.name.len() + 1)
            .sum();
        let mut data_offset = files_offset + files_size;
        let mut out = Vec::new();
        out.extend_from_slice(b"MSCF");
        out.extend_from_slice(&[0; 4]); // reserved1
        out.extend_from_slice(&[0; 4]); // cbCabinet, patched below
        out.extend_from_slice(&[0; 4]); // reserved2
        out.extend_from_slice(&(files_offset as u32).to_le_bytes());
        out.extend_from_slice(&[0; 4]); // reserved3
        out.extend_from_slice(&[3, 1]); // version 1.3
        out.extend_from_slice(&(self.folders.len() as u16).to_le_bytes());
        out.extend_from_slice(&(self.file_count() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&self.set_id.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // iCabinet: a set of one

        for (type_word, blocks) in &compressed {
            out.extend_from_slice(&(data_offset as u32).to_le_bytes());
            out.extend_from_slice(&(blocks.len() as u16).to_le_bytes());
            out.extend_from_slice(&type_word.to_le_bytes());
            data_offset += blocks.iter().map(|b| 8 + b.payload.len()).sum::<usize>();
        }
        for (index, folder) in self.folders.iter().enumerate() {
            let mut offset = 0u32;
            for file in &folder.files {
                out.extend_from_slice(&file.size.to_le_bytes());
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&(index as u16).to_le_bytes());
                out.extend_from_slice(&file.meta.date.to_le_bytes());
                out.extend_from_slice(&file.meta.time.to_le_bytes());
                out.extend_from_slice(&file.meta.attributes.to_le_bytes());
                out.extend_from_slice(file.name.as_bytes());
                out.push(0);
                offset = offset
                    .checked_add(file.size)
                    .ok_or(CompressError::Corrupt)?;
            }
        }
        for (_, blocks) in &compressed {
            for block in blocks {
                let compressed_len = u16::try_from(block.payload.len())
                    .map_err(|_| CompressError::OutputTooLarge)?;
                let checksum = crc32::cfdata_block_checksum(
                    compressed_len,
                    block.uncompressed,
                    &block.payload,
                );
                out.extend_from_slice(&checksum.to_le_bytes());
                out.extend_from_slice(&compressed_len.to_le_bytes());
                out.extend_from_slice(&block.uncompressed.to_le_bytes());
                out.extend_from_slice(&block.payload);
            }
        }
        if out.len() > crate::MAX_INPUT || u32::try_from(out.len()).is_err() {
            return Err(CompressError::InputTooLarge);
        }
        let total = out.len() as u32;
        out[8..12].copy_from_slice(&total.to_le_bytes());
        Ok(out)
    }
}

/// The `typeCompress` word of a folder this builder compresses.
pub fn type_word_of(compression: Compression) -> u16 {
    match compression {
        Compression::None => TYPE_NONE,
        // MSZIP carries no parameters.
        Compression::MsZip => TYPE_MSZIP,
    }
}

/// Cut `data` into CFDATA blocks of 32 768 bytes and compress each the way a
/// folder of this type stores them.
pub fn compress_blocks(compression: Compression, data: &[u8]) -> Result<Vec<CfData>> {
    let mut blocks = Vec::with_capacity(data.len().div_ceil(BLOCK_SIZE));
    for (index, chunk) in data.chunks(BLOCK_SIZE).enumerate() {
        let payload = match compression {
            Compression::None => chunk.to_vec(),
            Compression::MsZip => {
                let start = index * BLOCK_SIZE;
                let history = &data[start.saturating_sub(BLOCK_SIZE)..start];
                let mut payload = b"CK".to_vec();
                payload.extend_from_slice(&deflate::deflate_with_dictionary(chunk, history, 6)?);
                payload
            }
        };
        blocks.push(CfData {
            payload,
            uncompressed: chunk.len() as u16,
        });
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn rejects_truncated_header() {
        assert!(parse(b"MSCF").is_err());
    }
}
