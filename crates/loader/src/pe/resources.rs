// SPDX-License-Identifier: GPL-3.0-or-later

//! Checked reader for the PE32+ resource data directory.
//!
//! Directory, name and descriptor offsets are relative to the directory RVA;
//! payload addresses are image RVAs. A resource index contains no host or guest
//! pointers. It is intended for use with the original immutable image bytes.

pub mod guest;
pub mod manifest;
pub mod strings;
pub mod version;

use super::{ParsedPe, PeError, PeSection};
use std::collections::BTreeMap;
use std::fmt;

const DIRECTORY_INDEX: usize = 2;
const DIRECTORY_HEADER_SIZE: usize = 16;
const DIRECTORY_ENTRY_SIZE: usize = 8;
const DATA_ENTRY_SIZE: usize = 16;
const HIGH_BIT: u32 = 1 << 31;
const OFFSET_MASK: u32 = HIGH_BIT - 1;
/// Xenora policy bounds for one resource tree, independent of the PE format.
pub const MAX_RESOURCE_DIRECTORY_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_RESOURCE_ENTRIES: usize = 65_536;
pub const MAX_RESOURCE_NAME_UNITS: usize = 1024 * 1024;

/// On-disk identifier. Names retain their original UTF-16 code units.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceIdentifier {
    Name(Vec<u16>),
    Id(u32),
}

/// A resource leaf. The payload is file-backed at the recorded RVA and offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceData {
    pub rva: u32,
    pub size: u32,
    pub code_page: u32,
    pub file_offset: usize,
}

impl ResourceData {
    /// Read the payload from the same immutable file passed to the parser.
    pub fn payload<'a>(&self, file: &'a [u8]) -> Option<&'a [u8]> {
        let end = self.file_offset.checked_add(self.size as usize)?;
        file.get(self.file_offset..end)
    }
}

/// A language-specific entry under a resource name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceLanguage {
    pub language: u16,
    pub data: ResourceData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceName {
    pub identifier: ResourceIdentifier,
    pub languages: Vec<ResourceLanguage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceType {
    pub identifier: ResourceIdentifier,
    pub names: Vec<ResourceName>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceTable {
    pub directory_rva: u32,
    pub directory_size: u32,
    pub types: Vec<ResourceType>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResourceError {
    Pe(PeError),
    InvalidDirectory,
    UnbackedRange { rva: u32, size: u32 },
    MetadataOutsideDirectory { offset: usize, size: usize },
    InvalidMetadata { offset: usize, reason: &'static str },
    BudgetExceeded(&'static str),
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pe(error) => write!(f, "{error}"),
            Self::InvalidDirectory => write!(f, "invalid PE resource data directory"),
            Self::UnbackedRange { rva, size } => write!(
                f,
                "resource RVA {rva:#x} of size {size:#x} is not backed by readable file data"
            ),
            Self::MetadataOutsideDirectory { offset, size } => write!(
                f,
                "resource metadata at offset {offset:#x} of size {size:#x} exceeds its directory"
            ),
            Self::InvalidMetadata { offset, reason } => {
                write!(
                    f,
                    "invalid resource metadata at offset {offset:#x}: {reason}"
                )
            }
            Self::BudgetExceeded(what) => {
                write!(f, "resource {what} exceeds the image policy limit")
            }
        }
    }
}

impl std::error::Error for ResourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pe(error) => Some(error),
            _ => None,
        }
    }
}

impl ResourceTable {
    /// Parse the resource index of one PE32+ EXE or DLL without mapping it.
    /// An omitted or zeroed data directory is distinct from a malformed one.
    pub fn parse(file: &[u8]) -> Result<Option<Self>, ResourceError> {
        let pe = ParsedPe::parse(file).map_err(ResourceError::Pe)?;
        let Some((rva, size)) = data_directory(file)? else {
            return Ok(None);
        };
        if size as usize > MAX_RESOURCE_DIRECTORY_BYTES {
            return Err(ResourceError::BudgetExceeded("directory bytes"));
        }
        if !rva.is_multiple_of(4) {
            return Err(ResourceError::InvalidDirectory);
        }
        let backing = FileBacking::new(&pe, file);
        let file_offset = backing.offset(rva, size)?;
        let metadata = &file[file_offset..file_offset + size as usize];
        let mut reader = ResourceReader {
            backing,
            directory_rva: rva,
            metadata,
            ranges: BTreeMap::new(),
            entries_seen: 0,
            name_units: 0,
        };
        let mut types = Vec::new();
        for type_entry in reader.directory(0)? {
            let mut names = Vec::new();
            for name_entry in reader.directory(type_entry.subdirectory()?)? {
                let mut languages = Vec::new();
                for language_entry in reader.directory(name_entry.subdirectory()?)? {
                    let ResourceIdentifier::Id(language) = language_entry.identifier else {
                        return Err(invalid(language_entry.offset, "named language identifier"));
                    };
                    let language = u16::try_from(language)
                        .map_err(|_| invalid(language_entry.offset, "language exceeds LANGID"))?;
                    let data = reader.data(language_entry.data_entry()?)?;
                    languages.push(ResourceLanguage { language, data });
                }
                names.push(ResourceName {
                    identifier: name_entry.identifier,
                    languages,
                });
            }
            types.push(ResourceType {
                identifier: type_entry.identifier,
                names,
            });
        }
        // Check after all metadata has been registered, including directories
        // visited after a leaf. Actual payload bytes may share backing with
        // other payloads, but may not overlap directory metadata.
        for data in types
            .iter()
            .flat_map(|ty| &ty.names)
            .flat_map(|name| &name.languages)
            .map(|language| &language.data)
        {
            reader.check_payload(data)?;
        }
        Ok(Some(Self {
            directory_rva: rva,
            directory_size: size,
            types,
        }))
    }

    /// Exact on-disk match. Language fallback is a guest-service policy and is
    /// separate from the PE structure.
    pub fn find(
        &self,
        resource_type: &ResourceIdentifier,
        name: &ResourceIdentifier,
        language: u16,
    ) -> Option<&ResourceData> {
        self.types
            .iter()
            .find(|entry| &entry.identifier == resource_type)?
            .names
            .iter()
            .find(|entry| &entry.identifier == name)?
            .languages
            .iter()
            .find(|entry| entry.language == language)
            .map(|entry| &entry.data)
    }
}

fn invalid(offset: usize, reason: &'static str) -> ResourceError {
    ResourceError::InvalidMetadata { offset, reason }
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Parse only the directory entry, honoring the optional header's size and
/// NumberOfRvaAndSizes. The surrounding PE header has already been validated.
fn data_directory(file: &[u8]) -> Result<Option<(u32, u32)>, ResourceError> {
    let invalid = ResourceError::InvalidDirectory;
    let pe_offset = read_u32(file, 0x3c).ok_or(ResourceError::InvalidDirectory)? as usize;
    let optional = pe_offset
        .checked_add(24)
        .ok_or(ResourceError::InvalidDirectory)?;
    let optional_size =
        read_u16(file, optional - 4).ok_or(ResourceError::InvalidDirectory)? as usize;
    let optional_header = file
        .get(
            optional
                ..optional
                    .checked_add(optional_size)
                    .ok_or(ResourceError::InvalidDirectory)?,
        )
        .ok_or(ResourceError::InvalidDirectory)?;
    let count = read_u32(optional_header, 108).ok_or(ResourceError::InvalidDirectory)? as usize;
    if count > optional_header.len().saturating_sub(112) / 8 {
        return Err(invalid);
    }
    if count <= DIRECTORY_INDEX {
        return Ok(None);
    }
    let at = 112 + DIRECTORY_INDEX * 8;
    let rva = read_u32(optional_header, at).ok_or(ResourceError::InvalidDirectory)?;
    let size = read_u32(optional_header, at + 4).ok_or(ResourceError::InvalidDirectory)?;
    match (rva, size) {
        (0, 0) => Ok(None),
        (0, _) | (_, 0) => Err(invalid),
        _ => Ok(Some((rva, size))),
    }
}

/// Index the file-backed readable section spans once. ParsedPe has already
/// rejected overlapping virtual sections. Repeated leaf lookups therefore
/// take logarithmic time even for a large COFF section table.
struct FileBacking<'a> {
    sections: Vec<&'a PeSection>,
    image_size: u32,
    file: &'a [u8],
}

impl<'a> FileBacking<'a> {
    fn new(pe: &'a ParsedPe, file: &'a [u8]) -> Self {
        let mut sections: Vec<_> = pe
            .sections
            .iter()
            .filter(|section| {
                section.permissions.read && section.raw_data_size != 0 && section.raw_data_ptr != 0
            })
            .collect();
        sections.sort_unstable_by_key(|section| section.virtual_address);
        Self {
            sections,
            image_size: pe.size_of_image,
            file,
        }
    }

    fn offset(&self, rva: u32, size: u32) -> Result<usize, ResourceError> {
        let error = || ResourceError::UnbackedRange { rva, size };
        // A zero-length resource still needs a valid mapped start address.
        let length = size.max(1);
        let end = rva.checked_add(length).ok_or_else(error)?;
        if end > self.image_size {
            return Err(error());
        }
        let index = self
            .sections
            .partition_point(|section| section.virtual_address <= rva);
        let section = self
            .sections
            .get(index.checked_sub(1).ok_or_else(error)?)
            .ok_or_else(error)?;
        let relative = rva - section.virtual_address;
        if relative
            .checked_add(length)
            .is_none_or(|end| end > section.raw_data_size)
        {
            return Err(error());
        }
        let offset = (section.raw_data_ptr as usize)
            .checked_add(relative as usize)
            .ok_or_else(error)?;
        let end = offset.checked_add(length as usize).ok_or_else(error)?;
        self.file.get(offset..end).ok_or_else(error)?;
        Ok(offset)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetadataKind {
    Directory,
    Name,
    Data,
}

struct DirectoryEntry {
    offset: usize,
    identifier: ResourceIdentifier,
    target: u32,
}

impl DirectoryEntry {
    fn subdirectory(&self) -> Result<usize, ResourceError> {
        if self.target & HIGH_BIT == 0 {
            return Err(invalid(self.offset, "expected a child directory"));
        }
        Ok((self.target & OFFSET_MASK) as usize)
    }

    fn data_entry(&self) -> Result<usize, ResourceError> {
        if self.target & HIGH_BIT != 0 {
            return Err(invalid(self.offset, "expected a leaf data entry"));
        }
        Ok(self.target as usize)
    }
}

struct ResourceReader<'a> {
    backing: FileBacking<'a>,
    directory_rva: u32,
    metadata: &'a [u8],
    /// Nonoverlapping root-relative metadata intervals, keyed by start.
    ranges: BTreeMap<usize, (usize, MetadataKind)>,
    entries_seen: usize,
    name_units: usize,
}

impl<'a> ResourceReader<'a> {
    fn bytes(&self, offset: usize, size: usize) -> Result<&'a [u8], ResourceError> {
        offset
            .checked_add(size)
            .and_then(|end| self.metadata.get(offset..end))
            .ok_or(ResourceError::MetadataOutsideDirectory { offset, size })
    }

    fn reserve(
        &mut self,
        start: usize,
        size: usize,
        kind: MetadataKind,
    ) -> Result<(), ResourceError> {
        self.bytes(start, size)?;
        let end = start + size;
        if let Some((&other_start, &(other_end, other_kind))) =
            self.ranges.range(..=start).next_back()
            && other_end > start
        {
            // Multiple entries can refer to the same name or descriptor.
            // A reused directory would turn the tree into a graph.
            if kind != MetadataKind::Directory
                && start == other_start
                && end == other_end
                && kind == other_kind
            {
                return Ok(());
            }
            return Err(invalid(start, "overlapping or reused resource metadata"));
        }
        if self.ranges.range(start..end).next().is_some() {
            return Err(invalid(start, "overlapping resource metadata"));
        }
        self.ranges.insert(start, (end, kind));
        Ok(())
    }

    fn name(&mut self, offset: usize) -> Result<ResourceIdentifier, ResourceError> {
        if !offset.is_multiple_of(2) {
            return Err(invalid(offset, "unaligned resource name"));
        }
        let count = usize::from(read_u16(self.bytes(offset, 2)?, 0).unwrap());
        let size = 2 + count * 2;
        self.reserve(offset, size, MetadataKind::Name)?;
        self.name_units += count;
        if self.name_units > MAX_RESOURCE_NAME_UNITS {
            return Err(ResourceError::BudgetExceeded("name units"));
        }
        let units: Vec<u16> = self
            .bytes(offset + 2, count * 2)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        if char::decode_utf16(units.iter().copied()).any(|unit| unit.is_err()) {
            return Err(invalid(offset, "invalid UTF-16 resource name"));
        }
        Ok(ResourceIdentifier::Name(units))
    }

    fn directory(&mut self, offset: usize) -> Result<Vec<DirectoryEntry>, ResourceError> {
        if !offset.is_multiple_of(4) {
            return Err(invalid(offset, "unaligned resource directory"));
        }
        let header = self.bytes(offset, DIRECTORY_HEADER_SIZE)?;
        if read_u32(header, 0) != Some(0) {
            return Err(invalid(
                offset,
                "nonzero reserved directory characteristics",
            ));
        }
        let named = usize::from(read_u16(header, 12).unwrap());
        let ids = usize::from(read_u16(header, 14).unwrap());
        let count = named + ids;
        self.entries_seen += count;
        if self.entries_seen > MAX_RESOURCE_ENTRIES {
            return Err(ResourceError::BudgetExceeded("entries"));
        }
        self.reserve(
            offset,
            DIRECTORY_HEADER_SIZE + count * DIRECTORY_ENTRY_SIZE,
            MetadataKind::Directory,
        )?;
        let bytes = self.bytes(offset + DIRECTORY_HEADER_SIZE, count * DIRECTORY_ENTRY_SIZE)?;
        let mut entries: Vec<DirectoryEntry> = Vec::with_capacity(count);
        for (index, entry) in bytes
            .as_chunks::<DIRECTORY_ENTRY_SIZE>()
            .0
            .iter()
            .enumerate()
        {
            let entry_offset = offset + DIRECTORY_HEADER_SIZE + index * DIRECTORY_ENTRY_SIZE;
            let raw_identifier = read_u32(entry, 0).unwrap();
            let target = read_u32(entry, 4).unwrap();
            let identifier = if index < named {
                if raw_identifier & HIGH_BIT == 0 {
                    return Err(invalid(entry_offset, "expected a named identifier"));
                }
                self.name((raw_identifier & OFFSET_MASK) as usize)?
            } else {
                if raw_identifier & HIGH_BIT != 0 {
                    return Err(invalid(entry_offset, "expected a numeric identifier"));
                }
                ResourceIdentifier::Id(raw_identifier)
            };
            if entries
                .last()
                .is_some_and(|previous| previous.identifier >= identifier)
            {
                return Err(invalid(
                    entry_offset,
                    "duplicate or unordered resource identifier",
                ));
            }
            entries.push(DirectoryEntry {
                offset: entry_offset,
                identifier,
                target,
            });
        }
        Ok(entries)
    }

    fn data(&mut self, offset: usize) -> Result<ResourceData, ResourceError> {
        if !offset.is_multiple_of(4) {
            return Err(invalid(offset, "unaligned resource data entry"));
        }
        self.reserve(offset, DATA_ENTRY_SIZE, MetadataKind::Data)?;
        let bytes = self.bytes(offset, DATA_ENTRY_SIZE)?;
        let rva = read_u32(bytes, 0).unwrap();
        let size = read_u32(bytes, 4).unwrap();
        let code_page = read_u32(bytes, 8).unwrap();
        if read_u32(bytes, 12) != Some(0) {
            return Err(invalid(offset, "nonzero reserved data field"));
        }
        Ok(ResourceData {
            rva,
            size,
            code_page,
            file_offset: self.backing.offset(rva, size)?,
        })
    }

    fn check_payload(&self, data: &ResourceData) -> Result<(), ResourceError> {
        // Compare image RVAs instead of raw offsets: the resource data entry
        // addresses data in the image, while our interval index stores
        // directory-relative metadata.
        let start = u64::from(data.rva);
        let end = start + u64::from(data.size);
        let root = u64::from(self.directory_rva);
        if start == end || end <= root || start >= root + self.metadata.len() as u64 {
            return Ok(());
        }
        let relative_start = start.saturating_sub(root) as usize;
        let relative_end = (end - root) as usize;
        if self
            .ranges
            .range(..relative_end)
            .next_back()
            .is_some_and(|(_, &(other_end, _))| other_end > relative_start)
        {
            return Err(invalid(
                relative_start,
                "resource payload overlaps metadata",
            ));
        }
        Ok(())
    }
}
