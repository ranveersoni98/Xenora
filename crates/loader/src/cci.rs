// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded ingestion of console shader containers.
//!
//! The public DirectX container formats are documented (DXBC parts, the DXIL
//! program envelope and LLVM bitcode). The Xbox-specific `XDAT` directory,
//! `XBCH` record and `FSSM` metadata structures are **not** publicly
//! specified. This module implements one explicit, authored interpretation of
//! those three records so that Xenora's own fixtures can exercise the full
//! container -> native program -> RDNA2 -> Metal path. Every structure is
//! bounds checked, alignment checked and rejected when malformed.
//!
//! This is not a claim that the authored layout matches Xbox hardware or a
//! shipping title. A container that does not match the authored records is
//! rejected with a precise diagnostic instead of being guessed at.

use std::borrow::Cow;
use std::fmt;

/// Largest container the frontend accepts.
pub const MAX_CONTAINER_BYTES: usize = 1 << 20;
/// Largest number of DXBC parts accepted.
pub const MAX_CONTAINER_PARTS: usize = 128;
/// Largest number of XDAT directory entries accepted.
pub const MAX_XDAT_ENTRIES: usize = 32;
/// Largest native program code section accepted.
pub const MAX_NATIVE_CODE_BYTES: usize = 1 << 20;

pub const DXBC_MAGIC: [u8; 4] = *b"DXBC";
pub const DXIL_MAGIC: [u8; 4] = *b"DXIL";
pub const XDAT_MAGIC: [u8; 4] = *b"XDAT";
pub const XBCH_MAGIC: [u8; 4] = *b"XBCH";
pub const FSSM_MAGIC: [u8; 4] = *b"FSSM";
pub const NATIVE_ENTRY_MAGIC: [u8; 4] = *b"NATV";
pub const XR2S_MAGIC: [u8; 4] = *b"XR2S";

const XDAT_ENTRY_BYTES: usize = 12;
const XBCH_HEADER_BYTES: usize = 16;
const FSSM_HEADER_BYTES: usize = 28;
const XR2S_HEADER_BYTES: usize = 16;
const DXIL_HEADER_BYTES: usize = 24;
const DXBC_HEADER_BYTES: usize = 32;

/// `XBCH` record flags: `1` = stored (uncompressed), `2` = RFC 1950 zlib compressed.
/// Other flags are rejected with [`CciError::UnknownCompression`].
pub const XBCH_FLAG_STORED: u16 = 1;
pub const XBCH_FLAG_ZLIB: u16 = 2;

/// A shader stage named by a DXIL program version or an authored `FSSM`
/// record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShaderStage {
    Pixel,
    Vertex,
    Geometry,
    Hull,
    Domain,
    Compute,
    Mesh,
    Amplification,
}

impl ShaderStage {
    /// DXIL program kind (the high half of the program version word).
    pub const fn dxil_kind(self) -> u16 {
        match self {
            Self::Pixel => 0,
            Self::Vertex => 1,
            Self::Geometry => 2,
            Self::Hull => 3,
            Self::Domain => 4,
            Self::Compute => 5,
            Self::Mesh => 13,
            Self::Amplification => 14,
        }
    }

    /// Authored `XR2S` / `FSSM` stage code.
    pub const fn code(self) -> u32 {
        match self {
            Self::Vertex => 0,
            Self::Pixel => 1,
            Self::Geometry => 2,
            Self::Hull => 3,
            Self::Domain => 4,
            Self::Compute => 5,
            Self::Mesh => 6,
            Self::Amplification => 7,
        }
    }

    pub const fn from_dxil_kind(kind: u16) -> Option<Self> {
        Some(match kind {
            0 => Self::Pixel,
            1 => Self::Vertex,
            2 => Self::Geometry,
            3 => Self::Hull,
            4 => Self::Domain,
            5 => Self::Compute,
            // Public DXIL ShaderKind: 6 is Library, 7..=12 are ray stages.
            13 => Self::Mesh,
            14 => Self::Amplification,
            _ => return None,
        })
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        Some(match code {
            0 => Self::Vertex,
            1 => Self::Pixel,
            2 => Self::Geometry,
            3 => Self::Hull,
            4 => Self::Domain,
            5 => Self::Compute,
            6 => Self::Mesh,
            7 => Self::Amplification,
            _ => return None,
        })
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Pixel => "pixel",
            Self::Vertex => "vertex",
            Self::Geometry => "geometry",
            Self::Hull => "hull",
            Self::Domain => "domain",
            Self::Compute => "compute",
            Self::Mesh => "mesh",
            Self::Amplification => "amplification",
        }
    }
}

/// A rejected container, record or native program.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CciError {
    /// The blob exceeds [`MAX_CONTAINER_BYTES`].
    TooLarge,
    /// A field points outside the blob or past a declared bound.
    Truncated(&'static str),
    /// A required magic is missing.
    BadMagic(&'static str),
    /// A size or offset violates its alignment rule.
    Misaligned(&'static str),
    /// An addition or multiplication overflowed.
    Overflow(&'static str),
    /// A directory is empty, duplicated or out of order.
    BadDirectory(&'static str),
    /// An entry offset points back inside its own directory instead of past it.
    InsideDirectory(&'static str),
    /// Two parts or entries overlap.
    Overlap(&'static str),
    /// A shader record declared a different stage than the caller expected.
    StageMismatch {
        expected: ShaderStage,
        actual: ShaderStage,
    },
    /// A compression scheme other than the stored form is not implemented.
    UnknownCompression(u16),
    /// The container is structurally valid but names a record this frontend
    /// does not implement.
    Unsupported(&'static str),
    /// The `XDAT` body does not follow Xenora's own authored directory
    /// layout. The shipping console layout is not publicly documented, so
    /// this classifies the mismatch with the authored interpretation; it is
    /// not a claim that the container itself is malformed.
    AuthoredXdat(Box<CciError>),
}

impl fmt::Display for CciError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(formatter, "container exceeds the size bound"),
            Self::Truncated(what) => write!(formatter, "container is truncated in {what}"),
            Self::BadMagic(what) => write!(formatter, "{what} magic is missing"),
            Self::Misaligned(what) => write!(formatter, "{what} violates alignment"),
            Self::Overflow(what) => write!(formatter, "{what} overflows"),
            Self::BadDirectory(what) => write!(formatter, "{what} directory is malformed"),
            Self::InsideDirectory(what) => {
                write!(formatter, "{what} points inside its own directory")
            }
            Self::Overlap(what) => write!(formatter, "{what} ranges overlap"),
            Self::StageMismatch { expected, actual } => write!(
                formatter,
                "shader stage {} does not match expected {}",
                actual.name(),
                expected.name()
            ),
            Self::UnknownCompression(flags) => {
                write!(formatter, "unsupported XBCH compression flags {flags:#06x}")
            }
            Self::Unsupported(what) => write!(formatter, "{what}"),
            Self::AuthoredXdat(error) => write!(
                formatter,
                "the XDAT body does not match the authored XDAT directory layout ({error})"
            ),
        }
    }
}

impl std::error::Error for CciError {}

fn word(bytes: &[u8], at: usize) -> Result<u32, CciError> {
    let end = at.checked_add(4).ok_or(CciError::Overflow("word offset"))?;
    let raw: [u8; 4] = bytes
        .get(at..end)
        .ok_or(CciError::Truncated("container field"))?
        .try_into()
        .map_err(|_| CciError::Truncated("container field"))?;
    Ok(u32::from_le_bytes(raw))
}

fn tag(bytes: &[u8], at: usize) -> Result<[u8; 4], CciError> {
    let end = at.checked_add(4).ok_or(CciError::Overflow("tag offset"))?;
    bytes
        .get(at..end)
        .ok_or(CciError::Truncated("container tag"))?
        .try_into()
        .map_err(|_| CciError::Truncated("container tag"))
}

/// One DXBC part: its four-byte tag and the payload after the eight-byte
/// `tag`/`size` header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DxbcPart<'a> {
    pub tag: [u8; 4],
    pub payload: &'a [u8],
}

/// A validated public DXBC container.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxbcContainer<'a> {
    pub checksum: [u8; 16],
    pub parts: Vec<DxbcPart<'a>>,
}

impl<'a> DxbcContainer<'a> {
    /// Parse a public DXBC container.
    ///
    /// `total size` at +24 must equal the blob length, the part count at +28
    /// must be nonzero and bounded, every directory offset must fall past the
    /// directory and every payload must fall inside the blob without overlap.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CciError> {
        if bytes.len() > MAX_CONTAINER_BYTES {
            return Err(CciError::TooLarge);
        }
        if bytes.len() < DXBC_HEADER_BYTES {
            return Err(CciError::Truncated("DXBC header"));
        }
        if tag(bytes, 0)? != DXBC_MAGIC {
            return Err(CciError::BadMagic("DXBC"));
        }
        let checksum: [u8; 16] = bytes[4..20]
            .try_into()
            .map_err(|_| CciError::Truncated("DXBC checksum"))?;
        let total = word(bytes, 24)? as usize;
        let count = word(bytes, 28)? as usize;
        if total != bytes.len() {
            return Err(CciError::Truncated("DXBC total size"));
        }
        if count == 0 || count > MAX_CONTAINER_PARTS {
            return Err(CciError::BadDirectory("DXBC part"));
        }
        let directory_end = DXBC_HEADER_BYTES
            .checked_add(count.checked_mul(4).ok_or(CciError::Overflow(
                "DXBC directory",
            ))?)
            .ok_or(CciError::Overflow("DXBC directory"))?;
        if directory_end > total {
            return Err(CciError::Truncated("DXBC directory"));
        }

        let mut parts = Vec::with_capacity(count);
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(count);
        for index in 0..count {
            let offset = word(bytes, DXBC_HEADER_BYTES + index * 4)? as usize;
            if offset < directory_end {
                return Err(CciError::BadDirectory("DXBC part offset"));
            }
            let part_tag = tag(bytes, offset)?;
            let size = word(
                bytes,
                offset
                    .checked_add(4)
                    .ok_or(CciError::Overflow("DXBC part"))?,
            )? as usize;
            let payload = offset
                .checked_add(8)
                .ok_or(CciError::Overflow("DXBC part"))?;
            let end = payload
                .checked_add(size)
                .ok_or(CciError::Overflow("DXBC part"))?;
            if end > total {
                return Err(CciError::Truncated("DXBC part payload"));
            }
            if spans.iter().any(|&(start, stop)| offset < stop && start < end) {
                return Err(CciError::Overlap("DXBC part"));
            }
            spans.push((offset, end));
            parts.push(DxbcPart {
                tag: part_tag,
                payload: &bytes[payload..end],
            });
        }
        Ok(Self { checksum, parts })
    }

    pub fn part(&self, wanted: &[u8; 4]) -> Option<&'a [u8]> {
        self.parts
            .iter()
            .find(|part| &part.tag == wanted)
            .map(|part| part.payload)
    }
}

/// One resolved XDAT directory entry. `payload` already points at the entry's
/// bytes inside the enclosing container.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XdatEntry<'a> {
    pub tag: [u8; 4],
    pub payload: &'a [u8],
}

/// The authored `XDAT` directory.
///
/// Layout: `XDAT`, `u32 entry_count`, then `entry_count` records of
/// `{tag: [u8;4], offset: u32, size: u32}`. Offsets are relative to the start
/// of the `XDAT` magic. Entries must not overlap and must stay inside the
/// directory blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XdatDirectory<'a> {
    pub entries: Vec<XdatEntry<'a>>,
}

impl<'a> XdatDirectory<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CciError> {
        if bytes.len() < 8 {
            return Err(CciError::Truncated("XDAT header"));
        }
        if tag(bytes, 0)? != XDAT_MAGIC {
            return Err(CciError::BadMagic("XDAT"));
        }
        let count = word(bytes, 4)? as usize;
        if count == 0 || count > MAX_XDAT_ENTRIES {
            return Err(CciError::BadDirectory("XDAT entry"));
        }
        let directory_end = 8usize
            .checked_add(
                count
                    .checked_mul(XDAT_ENTRY_BYTES)
                    .ok_or(CciError::Overflow("XDAT directory"))?,
            )
            .ok_or(CciError::Overflow("XDAT directory"))?;
        if directory_end > bytes.len() {
            return Err(CciError::Truncated("XDAT directory"));
        }
        let mut entries = Vec::with_capacity(count);
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(count);
        for index in 0..count {
            let at = 8 + index * XDAT_ENTRY_BYTES;
            let entry_tag = tag(bytes, at)?;
            let offset = word(bytes, at + 4)? as usize;
            let size = word(bytes, at + 8)? as usize;
            // Two distinct faults: an offset that points back into the
            // directory, and one that breaks the authored four-byte record
            // alignment. They are reported separately so a trace names the
            // condition that actually fired.
            if offset < directory_end {
                return Err(CciError::InsideDirectory("XDAT entry offset"));
            }
            if !offset.is_multiple_of(4) {
                return Err(CciError::Misaligned("XDAT entry offset"));
            }
            let end = offset
                .checked_add(size)
                .ok_or(CciError::Overflow("XDAT entry"))?;
            if end > bytes.len() {
                return Err(CciError::Truncated("XDAT entry payload"));
            }
            if spans.iter().any(|&(start, stop)| offset < stop && start < end) {
                return Err(CciError::Overlap("XDAT entry"));
            }
            spans.push((offset, end));
            entries.push(XdatEntry {
                tag: entry_tag,
                payload: &bytes[offset..end],
            });
        }
        Ok(Self { entries })
    }

    pub fn entry(&self, wanted: &[u8; 4]) -> Option<&XdatEntry<'a>> {
        self.entries.iter().find(|entry| &entry.tag == wanted)
    }
}

/// The two bodies a DXIL program envelope can carry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DxilProgram<'a> {
    /// A standard LLVM bitcode module.
    Bitcode(&'a [u8]),
    /// The authored console `XDAT` directory instead of bitcode.
    Xdat(XdatDirectory<'a>),
}

/// A validated DXIL program envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxilEnvelope<'a> {
    pub stage: ShaderStage,
    pub shader_model: u8,
    pub dxil_version: u32,
    pub program: DxilProgram<'a>,
}

impl<'a> DxilEnvelope<'a> {
    /// Parse the DXIL part of a container.
    ///
    /// The public header is `version`, `size_in_dwords`, `DXIL`,
    /// `dxil_version`, `bitcode_offset_bytes` (relative to +8) and
    /// `bitcode_size`. When the body at +24 begins with `XDAT` the console
    /// directory replaces the bitcode and the declared bitcode region must be
    /// the four-byte placeholder the console container carries. Otherwise the
    /// declared region must begin with the LLVM bitcode magic.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CciError> {
        if bytes.len() > MAX_CONTAINER_BYTES {
            return Err(CciError::TooLarge);
        }
        if bytes.len() < DXIL_HEADER_BYTES {
            return Err(CciError::Truncated("DXIL header"));
        }
        let version = word(bytes, 0)?;
        let declared = (word(bytes, 4)? as usize)
            .checked_mul(4)
            .ok_or(CciError::Overflow("DXIL size"))?;
        if declared != bytes.len() {
            return Err(CciError::Truncated("DXIL total size"));
        }
        if tag(bytes, 8)? != DXIL_MAGIC {
            return Err(CciError::BadMagic("DXIL"));
        }
        let dxil_version = word(bytes, 12)?;
        let relative_offset = word(bytes, 16)? as usize;
        let bitcode_size = word(bytes, 20)? as usize;
        if relative_offset < 16 || !relative_offset.is_multiple_of(4) {
            return Err(CciError::Misaligned("DXIL bitcode offset"));
        }
        if bitcode_size == 0 {
            return Err(CciError::Truncated("DXIL bitcode region"));
        }
        let start = 8usize
            .checked_add(relative_offset)
            .ok_or(CciError::Overflow("DXIL bitcode offset"))?;
        let end = start
            .checked_add(bitcode_size)
            .ok_or(CciError::Overflow("DXIL bitcode size"))?;
        let bitcode = bytes
            .get(start..end)
            .ok_or(CciError::Truncated("DXIL bitcode region"))?;

        let kind = (version >> 16) as u16;
        let stage = ShaderStage::from_dxil_kind(kind)
            .ok_or(CciError::Unsupported("DXIL shader kind"))?;
        let shader_model = (version & 0xff) as u8;

        let body = &bytes[DXIL_HEADER_BYTES..];
        // PHOENIX_STREAM_BATCH_V1: a valid public bitcode range wins over
        // an opaque prefix. Never reinterpret the prefix as native code.
        let program = if start > DXIL_HEADER_BYTES && bitcode_size > 4 && bitcode.starts_with(b"BC\xc0\xde") {
            DxilProgram::Bitcode(bitcode)
        } else if body.len() >= 4 && body[..4] == XDAT_MAGIC {
            if bitcode_size != 4 || end != bytes.len() || start <= DXIL_HEADER_BYTES {
                return Err(CciError::Unsupported(
                    "authored XDAT requires a trailing four-byte placeholder",
                ));
            }
            // Every fault from here on belongs to Xenora's authored layout,
            // which the public DXBC and DXIL headers above do not define.
            DxilProgram::Xdat(XdatDirectory::parse(&bytes[DXIL_HEADER_BYTES..start])
                .map_err(|error| CciError::AuthoredXdat(Box::new(error)))?)
        } else {
            if !bitcode.starts_with(b"BC\xc0\xde") {
                return Err(CciError::BadMagic("LLVM bitcode"));
            }
            DxilProgram::Bitcode(bitcode)
        };

        Ok(Self {
            stage,
            shader_model,
            dxil_version,
            program,
        })
    }

    pub const fn shader_model_major(&self) -> u8 {
        self.shader_model >> 4
    }

    pub const fn shader_model_minor(&self) -> u8 {
        self.shader_model & 0x0f
    }
}

/// A validated authored `XBCH` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XbchRecord<'a> {
    pub version: u16,
    pub flags: u16,
    pub data: Cow<'a, [u8]>,
}

impl<'a> XbchRecord<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CciError> {
        if bytes.len() < XBCH_HEADER_BYTES {
            return Err(CciError::Truncated("XBCH header"));
        }
        if tag(bytes, 0)? != XBCH_MAGIC {
            return Err(CciError::BadMagic("XBCH"));
        }
        let version = u16::from_le_bytes(
            bytes[4..6]
                .try_into()
                .map_err(|_| CciError::Truncated("XBCH version"))?,
        );
        if version != 1 {
            return Err(CciError::Unsupported("XBCH version"));
        }
        let flags = u16::from_le_bytes(
            bytes[6..8]
                .try_into()
                .map_err(|_| CciError::Truncated("XBCH flags"))?,
        );
        let raw_size = word(bytes, 8)? as usize;
        let stored_size = word(bytes, 12)? as usize;
        let payload = bytes
            .get(XBCH_HEADER_BYTES..)
            .ok_or(CciError::Truncated("XBCH payload"))?;
        if stored_size != payload.len() {
            return Err(CciError::Truncated("XBCH stored size"));
        }
        if raw_size > MAX_NATIVE_CODE_BYTES {
            return Err(CciError::TooLarge);
        }
        match flags {
            XBCH_FLAG_STORED => {
                if raw_size != stored_size {
                    return Err(CciError::Truncated("XBCH expanded size"));
                }
                Ok(Self {
                    version,
                    flags,
                    data: Cow::Borrowed(payload),
                })
            }
            XBCH_FLAG_ZLIB => {
                let decompressed =
                    crate::zlib::decompress_zlib_exact(payload, raw_size, MAX_NATIVE_CODE_BYTES)
                        .map_err(|err| match err {
                            crate::zlib::ZlibError::OutputExceedsLimit => CciError::TooLarge,
                            crate::zlib::ZlibError::Truncated => {
                                CciError::Truncated("XBCH zlib stream")
                            }
                            _ => CciError::Unsupported("invalid XBCH zlib stream"),
                        })?;
                Ok(Self {
                    version,
                    flags,
                    data: Cow::Owned(decompressed),
                })
            }
            _ => Err(CciError::UnknownCompression(flags)),
        }
    }
}

/// The authored `FSSM` shader metadata record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FssmMetadata {
    pub version: u16,
    pub stage: ShaderStage,
    /// Architecture identifier. `0x0000_1030` means gfx1030.
    pub architecture: u32,
    /// User SGPRs the native program expects to be initialized.
    pub user_sgpr_count: u32,
    /// The program reads `vertex_id`.
    pub vertex_id: bool,
    /// The program reads `instance_id`.
    pub instance_id: bool,
}

impl FssmMetadata {
    pub fn parse(bytes: &[u8]) -> Result<Self, CciError> {
        if bytes.len() < FSSM_HEADER_BYTES {
            return Err(CciError::Truncated("FSSM header"));
        }
        if tag(bytes, 0)? != FSSM_MAGIC {
            return Err(CciError::BadMagic("FSSM"));
        }
        let version = u16::from_le_bytes(
            bytes[4..6]
                .try_into()
                .map_err(|_| CciError::Truncated("FSSM version"))?,
        );
        if version != 1 {
            return Err(CciError::Unsupported("FSSM version"));
        }
        let stage_code = u16::from_le_bytes(
            bytes[6..8]
                .try_into()
                .map_err(|_| CciError::Truncated("FSSM stage"))?,
        );
        let stage = ShaderStage::from_code(u32::from(stage_code))
            .ok_or(CciError::Unsupported("FSSM stage"))?;
        let size = word(bytes, 8)? as usize;
        if size != bytes.len() || size < FSSM_HEADER_BYTES {
            return Err(CciError::Truncated("FSSM size"));
        }
        let architecture = word(bytes, 12)?;
        let user_sgpr_count = word(bytes, 16)?;
        let flags = word(bytes, 20)?;
        if flags & !0b11 != 0 {
            return Err(CciError::Unsupported("FSSM flag"));
        }
        if word(bytes, 24)? != 0 {
            return Err(CciError::Unsupported("FSSM reserved field"));
        }
        Ok(Self {
            version,
            stage,
            architecture,
            user_sgpr_count,
            vertex_id: flags & 1 != 0,
            instance_id: flags & 2 != 0,
        })
    }
}

/// A native RDNA2 program extracted from the authored container.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProgram<'a> {
    pub stage: ShaderStage,
    /// gfx1030 instruction bytes, four-byte aligned.
    pub code: Cow<'a, [u8]>,
}

/// Parse an authored `XR2S` native program container.
pub fn parse_xr2s(bytes: &[u8], expected: ShaderStage) -> Result<NativeProgram<'_>, CciError> {
    if bytes.len() < XR2S_HEADER_BYTES {
        return Err(CciError::Truncated("XR2S header"));
    }
    if tag(bytes, 0)? != XR2S_MAGIC {
        return Err(CciError::BadMagic("XR2S"));
    }
    let version = word(bytes, 4)?;
    if version != 1 {
        return Err(CciError::Unsupported("XR2S version"));
    }
    let stage_code = word(bytes, 8)?;
    let stage = ShaderStage::from_code(stage_code)
        .ok_or(CciError::Unsupported("XR2S stage"))?;
    if stage != expected {
        return Err(CciError::StageMismatch {
            expected,
            actual: stage,
        });
    }
    let code_len = word(bytes, 12)? as usize;
    if code_len == 0
        || !code_len.is_multiple_of(4)
        || code_len > MAX_NATIVE_CODE_BYTES
    {
        return Err(CciError::Misaligned("XR2S code length"));
    }
    if bytes.len() != XR2S_HEADER_BYTES + code_len {
        return Err(CciError::Truncated("XR2S code"));
    }
    Ok(NativeProgram {
        stage,
        code: Cow::Borrowed(&bytes[XR2S_HEADER_BYTES..]),
    })
}

/// A fully ingested console shader.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsoleShader<'a> {
    pub stage: ShaderStage,
    pub shader_model: u8,
    pub dxil_version: u32,
    pub metadata: Option<FssmMetadata>,
    pub native: Vec<NativeProgram<'a>>,
    /// Tags of every XDAT entry, including ones this frontend does not read.
    pub entry_tags: Vec<[u8; 4]>,
}

impl<'a> ConsoleShader<'a> {
    /// Ingest a DXBC container and extract every authored record.
    ///
    /// A standard bitcode program is returned with an empty `native` list; the
    /// caller decides whether its own translation path can consume it.
    pub fn parse(
        bytes: &'a [u8],
        expected: ShaderStage,
    ) -> Result<Self, CciError> {
        let container = DxbcContainer::parse(bytes)?;
        let dxil = container
            .part(&DXIL_MAGIC)
            .ok_or(CciError::Unsupported("container has no DXIL part"))?;
        let envelope = DxilEnvelope::parse(dxil)?;
        if envelope.stage != expected {
            return Err(CciError::StageMismatch {
                expected,
                actual: envelope.stage,
            });
        }
        let mut metadata = None;
        let mut native = Vec::new();
        let mut entry_tags = Vec::new();
        if let DxilProgram::Xdat(directory) = &envelope.program {
            for entry in &directory.entries {
                entry_tags.push(entry.tag);
                match &entry.tag {
                    b"NATV" => {
                        if !native.is_empty() {
                            return Err(CciError::BadDirectory("duplicate NATV entry"));
                        }
                        let record = XbchRecord::parse(entry.payload)?;
                        match record.data {
                            Cow::Borrowed(data) => {
                                native.push(parse_xr2s(data, expected)?);
                            }
                            Cow::Owned(data) => {
                                let parsed = parse_xr2s(&data, expected)?;
                                native.push(NativeProgram {
                                    stage: parsed.stage,
                                    code: Cow::Owned(parsed.code.into_owned()),
                                });
                            }
                        }
                    }
                    b"FSSM" => {
                        if metadata.is_some() {
                            return Err(CciError::BadDirectory("duplicate FSSM entry"));
                        }
                        let parsed = FssmMetadata::parse(entry.payload)?;
                        if parsed.stage != expected {
                            return Err(CciError::StageMismatch {
                                expected,
                                actual: parsed.stage,
                            });
                        }
                        metadata = Some(parsed);
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            stage: envelope.stage,
            shader_model: envelope.shader_model,
            dxil_version: envelope.dxil_version,
            metadata,
            native,
            entry_tags,
        })
    }

    pub fn code(&self, stage: ShaderStage) -> Option<&[u8]> {
        self.native
            .iter()
            .find(|program| program.stage == stage)
            .map(|program| program.code.as_ref())
    }

    pub const fn shader_model_major(&self) -> u8 {
        self.shader_model >> 4
    }

    pub const fn shader_model_minor(&self) -> u8 {
        self.shader_model & 0x0f
    }
}

/// Authored container builder used by fixtures and tests.
///
/// This is deliberately small: it only emits structures this module accepts.
#[derive(Clone, Debug, Default)]
pub struct ContainerBuilder {
    parts: Vec<([u8; 4], Vec<u8>)>,
}

impl ContainerBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn part(mut self, tag: [u8; 4], payload: Vec<u8>) -> Self {
        self.parts.push((tag, payload));
        self
    }

    /// Emit the DXBC container.
    pub fn build(self) -> Vec<u8> {
        let count = self.parts.len();
        let directory_end = DXBC_HEADER_BYTES + count * 4;
        let mut offsets = Vec::with_capacity(count);
        let mut cursor = directory_end;
        for (_, payload) in &self.parts {
            offsets.push(cursor);
            cursor += 8 + payload.len();
        }
        let mut out = vec![0u8; cursor];
        out[..4].copy_from_slice(&DXBC_MAGIC);
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        out[24..28].copy_from_slice(&(cursor as u32).to_le_bytes());
        out[28..32].copy_from_slice(&(count as u32).to_le_bytes());
        for (index, ((tag_bytes, payload), offset)) in
            self.parts.iter().zip(offsets).enumerate()
        {
            out[32 + index * 4..36 + index * 4]
                .copy_from_slice(&(offset as u32).to_le_bytes());
            out[offset..offset + 4].copy_from_slice(tag_bytes);
            out[offset + 4..offset + 8]
                .copy_from_slice(&(payload.len() as u32).to_le_bytes());
            out[offset + 8..offset + 8 + payload.len()].copy_from_slice(payload);
        }
        out
    }
}

/// Build an authored DXIL part carrying the given stage and XDAT payload.
pub fn build_dxil_part(stage: ShaderStage, model: u8, xdat: &[u8]) -> Vec<u8> {
    // Header (24 bytes), XDAT directory, then the four-byte placeholder the
    // declared bitcode region points at.
    // The public DXIL envelope declares its total in dwords. Keep the
    // authored trailing placeholder aligned without changing entry sizes.
    let padded_xdat_len = xdat.len().next_multiple_of(4);
    let body_len = DXIL_HEADER_BYTES + padded_xdat_len + 4;
    let mut out = vec![0u8; body_len];
    let version = (u32::from(stage.dxil_kind()) << 16) | u32::from(model);
    out[0..4].copy_from_slice(&version.to_le_bytes());
    out[4..8].copy_from_slice(&((body_len / 4) as u32).to_le_bytes());
    out[8..12].copy_from_slice(&DXIL_MAGIC);
    out[12..16].copy_from_slice(&0x106u32.to_le_bytes());
    let placeholder_offset = DXIL_HEADER_BYTES + padded_xdat_len - 8;
    out[16..20].copy_from_slice(&(placeholder_offset as u32).to_le_bytes());
    out[20..24].copy_from_slice(&4u32.to_le_bytes());
    out[DXIL_HEADER_BYTES..DXIL_HEADER_BYTES + xdat.len()].copy_from_slice(xdat);
    out
}

/// Build an authored XDAT directory from `(tag, payload)` entries.
pub fn build_xdat(entries: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    assert!(!entries.is_empty() && entries.len() <= MAX_XDAT_ENTRIES);
    let directory_end = 8 + entries.len() * XDAT_ENTRY_BYTES;
    let mut cursor = directory_end;
    let mut offsets = Vec::with_capacity(entries.len());
    for (_, payload) in entries {
        offsets.push(cursor);
        // Pad outside the record, not inside its declared payload.
        cursor = cursor
            .checked_add(payload.len())
            .expect("authored XDAT size overflow")
            .next_multiple_of(4);
    }
    let mut out = vec![0u8; cursor];
    out[..4].copy_from_slice(&XDAT_MAGIC);
    out[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (index, ((entry_tag, payload), offset)) in
        entries.iter().zip(offsets).enumerate()
    {
        let at = 8 + index * XDAT_ENTRY_BYTES;
        out[at..at + 4].copy_from_slice(entry_tag);
        out[at + 4..at + 8].copy_from_slice(&(offset as u32).to_le_bytes());
        out[at + 8..at + 12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out[offset..offset + payload.len()].copy_from_slice(payload);
    }
    out
}

/// Build an authored stored `XBCH` record.
pub fn build_xbch(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; XBCH_HEADER_BYTES + data.len()];
    out[..4].copy_from_slice(&XBCH_MAGIC);
    out[4..6].copy_from_slice(&1u16.to_le_bytes());
    out[6..8].copy_from_slice(&XBCH_FLAG_STORED.to_le_bytes());
    out[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[12..16].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[XBCH_HEADER_BYTES..].copy_from_slice(data);
    out
}

/// Build the authored `FSSM` metadata record.
pub fn build_fssm(stage: ShaderStage, user_sgprs: u32, flags: u32) -> Vec<u8> {
    let mut out = vec![0u8; FSSM_HEADER_BYTES];
    out[..4].copy_from_slice(&FSSM_MAGIC);
    out[4..6].copy_from_slice(&1u16.to_le_bytes());
    out[6..8].copy_from_slice(&(stage.code() as u16).to_le_bytes());
    out[8..12].copy_from_slice(&(FSSM_HEADER_BYTES as u32).to_le_bytes());
    out[12..16].copy_from_slice(&0x0000_1030u32.to_le_bytes());
    out[16..20].copy_from_slice(&user_sgprs.to_le_bytes());
    out[20..24].copy_from_slice(&flags.to_le_bytes());
    out
}

/// Build a numeric `DXIL` part carrying one unpacked `FSSM` record for `stage`.
///
/// The numeric directory uses offsets relative to the start of the `DXIL` part
/// (including the 24-byte part header), not the authored XDAT layout. Entry
/// kind `0x0c` declares the record is stored unpacked.
pub fn build_numeric_dxil_part(stage: ShaderStage, model: u8, fssm: &[u8]) -> Vec<u8> {
    assert!(!fssm.is_empty());
    // One directory entry: the 12-byte numeric entry table ends at part offset
    // 48 after the 24-byte DXIL header plus the 12-byte XDAT header.
    let offset = 48usize;
    let len = (offset + fssm.len()).next_multiple_of(4);
    let mut out = vec![0u8; len];
    let version = (u32::from(stage.dxil_kind()) << 16) | u32::from(model);
    out[0..4].copy_from_slice(&version.to_le_bytes());
    out[4..8].copy_from_slice(&((len / 4) as u32).to_le_bytes());
    out[8..12].copy_from_slice(&DXIL_MAGIC);
    out[12..16].copy_from_slice(&0x106u32.to_le_bytes());
    out[20..24].copy_from_slice(&4u32.to_le_bytes());
    out[24..28].copy_from_slice(&XDAT_MAGIC);
    out[28..32].copy_from_slice(&1u32.to_le_bytes());
    out[32..36].copy_from_slice(&(XDAT_ENTRY_BYTES as u32).to_le_bytes());
    out[36..40].copy_from_slice(&0x0cu32.to_le_bytes());
    out[40..44].copy_from_slice(&(offset as u32).to_le_bytes());
    out[44..48].copy_from_slice(&(fssm.len() as u32).to_le_bytes());
    out[offset..offset + fssm.len()].copy_from_slice(fssm);
    out
}

/// Assemble a complete console shader container around a numeric `DXIL` part.
pub fn build_numeric_console_shader(stage: ShaderStage, model: u8, fssm: &[u8]) -> Vec<u8> {
    ContainerBuilder::new()
        .part(*b"SFI0", vec![0u8; 8])
        .part(*b"ISG1", vec![0u8; 8])
        .part(*b"DXIL", build_numeric_dxil_part(stage, model, fssm))
        .build()
}

/// Build an authored `XR2S` native program container.
pub fn build_xr2s(stage: ShaderStage, code: &[u8]) -> Vec<u8> {
    assert!(code.len().is_multiple_of(4));
    let mut out = vec![0u8; XR2S_HEADER_BYTES + code.len()];
    out[..4].copy_from_slice(&XR2S_MAGIC);
    out[4..8].copy_from_slice(&1u32.to_le_bytes());
    out[8..12].copy_from_slice(&stage.code().to_le_bytes());
    out[12..16].copy_from_slice(&(code.len() as u32).to_le_bytes());
    out[XR2S_HEADER_BYTES..].copy_from_slice(code);
    out
}

/// Assemble a complete authored console shader container for one stage.
pub fn build_console_shader(
    stage: ShaderStage,
    model: u8,
    code: &[u8],
    user_sgprs: u32,
    flags: u32,
) -> Vec<u8> {
    let xdat = build_xdat(&[
        (NATIVE_ENTRY_MAGIC, build_xbch(&build_xr2s(stage, code))),
        (FSSM_MAGIC, build_fssm(stage, user_sgprs, flags)),
    ]);
    ContainerBuilder::new()
        .part(*b"SFI0", vec![0u8; 8])
        .part(
            *b"ISG1",
            vec![0u8; 8],
        )
        .part(*b"DXIL", build_dxil_part(stage, model, &xdat))
        .build()
}

/// Largest number of `XDAT` directory entries a structure trace reads.
const MAX_TRACED_XDAT_ENTRIES: usize = 8;

/// Render a four-character tag for a diagnostic. A tag is printed only when
/// every byte is printable ASCII; anything else is reported as `non-ascii`,
/// so a trace line can never carry program bytes sitting where a tag was
/// expected.
fn fourcc(tag: &[u8; 4]) -> String {
    if tag.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
        format!("'{}'", std::str::from_utf8(tag).unwrap_or("non-ascii"))
    } else {
        "non-ascii".to_string()
    }
}

fn decimal(value: Option<u32>) -> String {
    value.map_or_else(|| "none".to_string(), |value| value.to_string())
}

fn hexadecimal(value: Option<u32>) -> String {
    value.map_or_else(|| "none".to_string(), |value| format!("{value:#x}"))
}

/// A structure-only description of a shader container for diagnostics.
///
/// Each line reports sizes, offsets, counts and four-character tags. The
/// `xdat` lines read the body with Xenora's own authored directory layout and
/// say so, because the shipping console layout is not publicly documented. No
/// program bytes are ever included, so the lines can be traced from a
/// compatibility run without logging shader content.
pub fn structure_lines(bytes: &[u8]) -> Vec<String> {
    let mut lines = vec![format!("bytes={}", bytes.len())];
    let container = match DxbcContainer::parse(bytes) {
        Ok(container) => container,
        Err(error) => {
            lines.push(format!("dxbc: rejected: {error}"));
            return lines;
        }
    };
    let parts = container
        .parts
        .iter()
        .map(|part| format!("{}({})", fourcc(&part.tag), part.payload.len()))
        .collect::<Vec<_>>()
        .join(" ");
    lines.push(format!(
        "dxbc parts={}: {parts}",
        container.parts.len()
    ));

    let Some(dxil) = container.part(&DXIL_MAGIC) else {
        return lines;
    };
    // The public DXIL part header: program version, size in dwords, `DXIL`,
    // DXIL version, bitcode offset in bytes relative to +8, bitcode size.
    let field = |at: usize| word(dxil, at).ok();
    let program_version = field(0);
    let kind = program_version
        .and_then(|version| ShaderStage::from_dxil_kind((version >> 16) as u16))
        .map_or_else(|| "unknown".to_string(), |stage| stage.name().to_string());
    let model = program_version.map_or_else(
        || "none".to_string(),
        |version| format!("{}.{}", (version >> 4) & 0xf, version & 0xf),
    );
    lines.push(format!(
        "dxil part_bytes={} program_version={} kind={kind} model={model} dxil_version={} bitcode_offset_bytes={} bitcode_size={}",
        dxil.len(),
        hexadecimal(program_version),
        hexadecimal(field(12)),
        decimal(field(16)),
        decimal(field(20)),
    ));

    let Some(body) = dxil.get(DXIL_HEADER_BYTES..) else {
        return lines;
    };
    let body_tag = body.get(..4).and_then(|raw| raw.try_into().ok());
    lines.push(format!(
        "dxil body_bytes={} body_tag={}",
        body.len(),
        body_tag.map_or_else(|| "none".to_string(), |tag| fourcc(&tag))
    ));
    if body_tag != Some(XDAT_MAGIC) {
        return lines;
    }
    let xdat_field = |at: usize| word(body, at).ok();
    lines.push(format!(
        "xdat header_words: w1={} w2={} w3={}",
        hexadecimal(xdat_field(4)),
        hexadecimal(xdat_field(8)),
        hexadecimal(xdat_field(12)),
    ));
    // PHOENIX_STREAM_BATCH_V2: independently inspect the numeric layout.
    match numeric_xdat(dxil) {
        Ok(entries) => {
            for e in &entries { lines.push(format!("numeric XDAT kind={:#x} offset={} bytes={}",e.kind,e.offset,e.size)); }
            match numeric_native_census(dxil) {
                Ok(records) => for r in records { lines.push(format!("native census slot={} code_offset={} code_size={} wave32={} roots={} resources={}",r.slot,r.code_offset,r.code_size,r.wave32,r.root_count,r.resource_count)); },
                Err(error) => lines.push(format!("native census rejected: {error}")),
            }
            // PHOENIX_V42_SLOT86_RESOURCE: a validated numeric directory has a
            // different coordinate system from the authored directory.
            // Do not print a second, misleading interpretation of its fields.
            return lines;
        }
        Err(error) => lines.push(format!("numeric XDAT rejected: {error}")),
    }
    let count = xdat_field(4);
    lines.push(format!(
        "xdat authored-layout reading (evidence class U): count={} directory_bytes={}",
        decimal(count),
        count.map_or_else(
            || "none".to_string(),
            |count| 8usize.saturating_add(count as usize * XDAT_ENTRY_BYTES).to_string()
        ),
    ));
    for index in 0..count.map_or(0, |count| (count as usize).min(MAX_TRACED_XDAT_ENTRIES)) {
        let at = 8 + index * XDAT_ENTRY_BYTES;
        let entry_tag = body.get(at..at + 4).and_then(|raw| raw.try_into().ok());
        lines.push(format!(
            "xdat entry[{index}] tag={} offset={} size={}",
            entry_tag.map_or_else(|| "none".to_string(), |tag| fourcc(&tag)),
            decimal(xdat_field(at + 4)),
            decimal(xdat_field(at + 8)),
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &[u8] = &[0x00, 0x00, 0x81, 0xbf];

    #[test]
    fn public_dxil_shader_kind_ids_do_not_alias_authored_stage_ids() {
        // Microsoft's public DXIL ShaderKind enumeration, not XR2S/FSSM.
        assert_eq!(ShaderStage::Mesh.dxil_kind(), 13);
        assert_eq!(ShaderStage::Amplification.dxil_kind(), 14);
        assert_eq!(ShaderStage::from_dxil_kind(13), Some(ShaderStage::Mesh));
        assert_eq!(ShaderStage::from_dxil_kind(14), Some(ShaderStage::Amplification));
        for kind in 6..=12 {
            assert_eq!(ShaderStage::from_dxil_kind(kind), None);
        }
        assert_eq!(ShaderStage::Mesh.code(), 6);
        assert_eq!(ShaderStage::Amplification.code(), 7);
    }

    #[test]
    fn authored_xdat_builder_aligns_odd_records_without_changing_sizes() {
        let mut xdat = build_xdat(&[(*b"ODD1", vec![1, 2, 3]), (*b"ODD2", vec![4])]);
        assert_eq!(xdat.len(), 40);
        assert_eq!(word(&xdat, 12).unwrap(), 32);
        assert_eq!(word(&xdat, 16).unwrap(), 3);
        assert_eq!(word(&xdat, 24).unwrap(), 36);
        assert_eq!(word(&xdat, 28).unwrap(), 1);
        assert_eq!(&xdat[32..40], &[1, 2, 3, 0, 4, 0, 0, 0]);
        let directory = XdatDirectory::parse(&xdat).unwrap();
        assert_eq!(directory.entry(b"ODD1").unwrap().payload, &[1, 2, 3]);
        assert_eq!(directory.entry(b"ODD2").unwrap().payload, &[4]);
        // Exercise a caller-provided directory lacking final padding.
        xdat.truncate(37);
        let dxil = build_dxil_part(ShaderStage::Vertex, 0x66, &xdat);
        assert_eq!(dxil.len(), 68);
        assert_eq!(word(&dxil, 4).unwrap(), 17);
        assert_eq!(word(&dxil, 16).unwrap(), 56);
        assert!(matches!(DxilEnvelope::parse(&dxil).unwrap().program, DxilProgram::Xdat(_)));
    }


    fn shader(stage: ShaderStage) -> Vec<u8> {
        build_console_shader(stage, 0x66, CODE, 2, 0b11)
    }

    #[test]
    fn ingests_authored_container_and_extracts_every_record() {
        let bytes = shader(ShaderStage::Vertex);
        let shader = ConsoleShader::parse(&bytes, ShaderStage::Vertex).unwrap();
        assert_eq!(shader.stage, ShaderStage::Vertex);
        assert_eq!(shader.shader_model, 0x66);
        assert_eq!(shader.shader_model_major(), 6);
        assert_eq!(shader.shader_model_minor(), 6);
        assert_eq!(shader.dxil_version, 0x106);
        let metadata = shader.metadata.unwrap();
        assert_eq!(metadata.architecture, 0x1030);
        assert_eq!(metadata.user_sgpr_count, 2);
        assert!(metadata.vertex_id && metadata.instance_id);
        assert_eq!(shader.code(ShaderStage::Vertex), Some(CODE));
        assert_eq!(
            shader.entry_tags,
            vec![NATIVE_ENTRY_MAGIC, FSSM_MAGIC]
        );
    }

    #[test]
    fn rejects_a_container_with_the_wrong_stage() {
        let bytes = shader(ShaderStage::Vertex);
        assert_eq!(
            ConsoleShader::parse(&bytes, ShaderStage::Pixel).unwrap_err(),
            CciError::StageMismatch {
                expected: ShaderStage::Pixel,
                actual: ShaderStage::Vertex,
            }
        );
    }

    #[test]
    fn rejects_truncated_dxbc_directory() {
        let mut bytes = shader(ShaderStage::Vertex);
        bytes[28..32].copy_from_slice(&200u32.to_le_bytes());
        assert!(matches!(
            DxbcContainer::parse(&bytes),
            Err(CciError::BadDirectory("DXBC part"))
        ));
        let mut bytes = shader(ShaderStage::Vertex);
        bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(
            DxbcContainer::parse(&bytes),
            Err(CciError::Truncated("DXBC total size"))
        ));
    }

    #[test]
    fn rejects_overlapping_xdat_entries() {
        let mut xdat = build_xdat(&[
            (NATIVE_ENTRY_MAGIC, vec![0u8; 16]),
            (FSSM_MAGIC, vec![0u8; 16]),
        ]);
        // Make the second entry start inside the first.
        let first = u32::from_le_bytes(xdat[12..16].try_into().unwrap());
        xdat[24..28].copy_from_slice(&first.to_le_bytes());
        assert!(matches!(
            XdatDirectory::parse(&xdat),
            Err(CciError::Overlap("XDAT entry"))
        ));
    }

    #[test]
    fn rejects_unknown_compression_and_bad_sizes() {
        let mut record = build_xbch(CODE);
        record[6..8].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            XbchRecord::parse(&record).unwrap_err(),
            CciError::UnknownCompression(0)
        );
        let mut record = build_xbch(CODE);
        record[12..16].copy_from_slice(&8u32.to_le_bytes());
        assert!(matches!(
            XbchRecord::parse(&record),
            Err(CciError::Truncated("XBCH stored size"))
        ));
    }

    #[test]
    fn rejects_bitcode_without_the_llvm_magic() {
        let body = vec![0u8; 32];
        let mut part = vec![0u8; 24];
        part[0..4].copy_from_slice(&0x0001_0066u32.to_le_bytes());
        part[8..12].copy_from_slice(&DXIL_MAGIC);
        part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
        part[16..20].copy_from_slice(&16u32.to_le_bytes());
        part[20..24].copy_from_slice(&4u32.to_le_bytes());
        part.extend_from_slice(&body);
        let words = (part.len() / 4) as u32;
        part[4..8].copy_from_slice(&words.to_le_bytes());
        assert_eq!(
            DxilEnvelope::parse(&part).unwrap_err(),
            CciError::BadMagic("LLVM bitcode")
        );
    }

    #[test]
    fn accepts_a_standard_bitcode_envelope() {
        let mut part = vec![0u8; 24];
        part[0..4].copy_from_slice(&0x0000_0066u32.to_le_bytes());
        part[4..8].copy_from_slice(&8u32.to_le_bytes());
        part[8..12].copy_from_slice(&DXIL_MAGIC);
        part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
        part[16..20].copy_from_slice(&16u32.to_le_bytes());
        part[20..24].copy_from_slice(&8u32.to_le_bytes());
        part.extend_from_slice(&[0u8; 8]);
        part[24..28].copy_from_slice(b"BC\xc0\xde");
        let envelope = DxilEnvelope::parse(&part).unwrap();
        assert_eq!(envelope.stage, ShaderStage::Pixel);
        assert!(matches!(envelope.program, DxilProgram::Bitcode(_)));
    }

    #[test]
    fn rejects_malformed_fssm_and_xr2s() {
        let mut fssm = build_fssm(ShaderStage::Vertex, 1, 0);
        fssm[24..28].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            FssmMetadata::parse(&fssm).unwrap_err(),
            CciError::Unsupported("FSSM reserved field")
        );
        let mut program = build_xr2s(ShaderStage::Vertex, CODE);
        program[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            parse_xr2s(&program, ShaderStage::Vertex).unwrap_err(),
            CciError::StageMismatch {
                expected: ShaderStage::Vertex,
                actual: ShaderStage::Pixel,
            }
        );
        let program = build_xr2s(ShaderStage::Vertex, CODE);
        assert!(matches!(
            parse_xr2s(&program, ShaderStage::Vertex),
            Ok(native) if native.code == CODE
        ));
    }

    #[test]
    fn authored_xdat_requires_a_trailing_four_byte_placeholder() {
        let xdat = build_xdat(&[(FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0))]);
        let mut part = build_dxil_part(ShaderStage::Vertex, 6, &xdat);
        part[20..24].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(
            DxilEnvelope::parse(&part).unwrap_err(),
            CciError::Truncated("DXIL bitcode region")
        );

        let mut part = build_dxil_part(ShaderStage::Vertex, 6, &xdat);
        part[16..20].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(
            DxilEnvelope::parse(&part).unwrap_err(),
            CciError::Unsupported("authored XDAT requires a trailing four-byte placeholder")
        );
    }

    #[test]
    fn rejects_duplicate_authored_executable_entries() {
        let program = build_xbch(&build_xr2s(ShaderStage::Vertex, CODE));
        let xdat = build_xdat(&[
            (NATIVE_ENTRY_MAGIC, program.clone()),
            (NATIVE_ENTRY_MAGIC, program),
        ]);
        let bytes = ContainerBuilder::new()
            .part(DXIL_MAGIC, build_dxil_part(ShaderStage::Vertex, 6, &xdat))
            .build();
        assert_eq!(
            ConsoleShader::parse(&bytes, ShaderStage::Vertex).unwrap_err(),
            CciError::BadDirectory("duplicate NATV entry")
        );
    }

    #[test]
    fn xdat_rejections_name_the_condition_that_fired() {
        // One entry: the directory ends at 8 + 12 = 20 and the payload
        // starts there.
        let xdat = build_xdat(&[(FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0))]);
        assert!(XdatDirectory::parse(&xdat).is_ok());

        // An offset of 12 points back inside the directory.
        let mut inside = xdat.clone();
        inside[12..16].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(
            XdatDirectory::parse(&inside),
            Err(CciError::InsideDirectory("XDAT entry offset"))
        );

        // An offset of 21 is past the directory but not four-byte aligned.
        let mut misaligned = xdat;
        misaligned[12..16].copy_from_slice(&21u32.to_le_bytes());
        assert_eq!(
            XdatDirectory::parse(&misaligned),
            Err(CciError::Misaligned("XDAT entry offset"))
        );
    }

    #[test]
    fn authored_layout_faults_are_labelled_as_authored() {
        let mut xdat = build_xdat(&[(FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0))]);
        xdat[12..16].copy_from_slice(&12u32.to_le_bytes());
        let bytes = ContainerBuilder::new()
            .part(DXIL_MAGIC, build_dxil_part(ShaderStage::Vertex, 6, &xdat))
            .build();
        assert_eq!(
            ConsoleShader::parse(&bytes, ShaderStage::Vertex).unwrap_err(),
            CciError::AuthoredXdat(Box::new(CciError::InsideDirectory(
                "XDAT entry offset"
            )))
        );
        // The text names the authored interpretation instead of blaming the
        // container for a layout the public headers do not define.
        let text = ConsoleShader::parse(&bytes, ShaderStage::Vertex)
            .unwrap_err()
            .to_string();
        assert!(text.contains("authored XDAT directory layout"), "{text}");
    }

    #[test]
    fn structure_lines_report_structure_only() {
        let lines = structure_lines(&shader(ShaderStage::Vertex)).join("\n");
        assert!(lines.contains("'SFI0'(8)"), "{lines}");
        assert!(lines.contains("'ISG1'(8)"), "{lines}");
        assert!(lines.contains("kind=vertex model=6.6"), "{lines}");
        assert!(lines.contains("bitcode_offset_bytes="), "{lines}");
        assert!(!lines.contains("bitcode_offset_dwords="), "{lines}");
        assert!(lines.contains("body_tag='XDAT'"), "{lines}");
        assert!(lines.contains("xdat header_words:"), "{lines}");
        assert!(
            lines.contains("xdat authored-layout reading (evidence class U): count=2"),
            "{lines}"
        );
        assert!(lines.contains("entry[0] tag='NATV'"), "{lines}");
        assert!(lines.contains("entry[1] tag='FSSM'"), "{lines}");

        // A tag that is not printable ASCII is never rendered as text, and
        // the program bytes are never part of the description.
        let secret = [0x5a, 0xa5, 0x0f, 0xf0, 0x11, 0x22, 0x33, 0x44];
        let bytes = ContainerBuilder::new()
            .part([0xff, 0xc0, 0xde, 0x00], secret.to_vec())
            .build();
        let lines = structure_lines(&bytes).join("\n");
        assert!(lines.contains("non-ascii(8)"), "{lines}");
        assert!(!lines.contains(&format!("{:02x}", secret[0])), "{lines}");

        // A blob that is not a DXBC container is reported as such.
        let lines = structure_lines(&[0u8; 40]).join("\n");
        assert!(lines.contains("dxbc: rejected: DXBC magic is missing"), "{lines}");
    }

    #[test]
    fn zlib_xbch_record_decompresses_and_validates_errors() {
        let xr2s = build_xr2s(ShaderStage::Vertex, CODE);
        let compressed = crate::zlib::compress_zlib_stored(&xr2s);
        let mut xbch = vec![0u8; XBCH_HEADER_BYTES + compressed.len()];
        xbch[..4].copy_from_slice(&XBCH_MAGIC);
        xbch[4..6].copy_from_slice(&1u16.to_le_bytes());
        xbch[6..8].copy_from_slice(&XBCH_FLAG_ZLIB.to_le_bytes());
        xbch[8..12].copy_from_slice(&(xr2s.len() as u32).to_le_bytes());
        xbch[12..16].copy_from_slice(&(compressed.len() as u32).to_le_bytes());
        xbch[XBCH_HEADER_BYTES..].copy_from_slice(&compressed);

        let mut xdat = build_xdat(&[
            (FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0)),
            (NATIVE_ENTRY_MAGIC, xbch.clone()),
        ]);
        while !xdat.len().is_multiple_of(4) {
            xdat.push(0);
        }
        let container = ContainerBuilder::new()
            .part(*b"DXIL", build_dxil_part(ShaderStage::Vertex, 0x66, &xdat))
            .build();
        let parsed = ConsoleShader::parse(&container, ShaderStage::Vertex).unwrap();
        assert_eq!(parsed.code(ShaderStage::Vertex), Some(CODE));

        // The compressed record can precede metadata even when its encoded
        // length is not dword-aligned. Padding belongs to the directory builder.
        let reversed = build_xdat(&[
            (NATIVE_ENTRY_MAGIC, xbch.clone()),
            (FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0)),
        ]);
        let container = ContainerBuilder::new()
            .part(*b"DXIL", build_dxil_part(ShaderStage::Vertex, 0x66, &reversed))
            .build();
        let parsed = ConsoleShader::parse(&container, ShaderStage::Vertex).unwrap();
        assert_eq!(parsed.code(ShaderStage::Vertex), Some(CODE));

        // Corrupt Adler-32 checksum -> rejected.
        let mut bad_crc = xbch.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xff;
        assert!(matches!(
            XbchRecord::parse(&bad_crc),
            Err(CciError::Unsupported(_))
        ));

        // Truncated zlib stream -> rejected.
        let mut truncated = xbch[..xbch.len() - 3].to_vec();
        truncated[12..16].copy_from_slice(&((compressed.len() - 3) as u32).to_le_bytes());
        assert!(matches!(
            XbchRecord::parse(&truncated),
            Err(CciError::Truncated(_))
        ));

        // Declared raw_size mismatch -> rejected.
        let mut bad_raw = xbch;
        bad_raw[8..12].copy_from_slice(&((xr2s.len() + 4) as u32).to_le_bytes());
        assert!(matches!(
            XbchRecord::parse(&bad_raw),
            Err(CciError::Unsupported(_))
        ));
    }
}


#[cfg(test)]
#[test]
fn phoenix_stream_batch_prefixed_bitcode() {
    // Authored, opaque prefix and a correctly located LLVM magic. This checks
    // the public envelope only; it does not claim LLVM or native GPU execution.
    let mut bytes = vec![0u8; 44];
    bytes[0..4].copy_from_slice(&0x66u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&11u32.to_le_bytes());
    bytes[8..12].copy_from_slice(b"DXIL");
    bytes[16..20].copy_from_slice(&28u32.to_le_bytes());
    bytes[20..24].copy_from_slice(&8u32.to_le_bytes());
    bytes[24..28].copy_from_slice(b"XDAT");
    bytes[36..40].copy_from_slice(b"BC\xc0\xde");
    let envelope = DxilEnvelope::parse(&bytes).unwrap();
    assert!(matches!(envelope.program, DxilProgram::Bitcode(data) if data.len()==8));
    bytes[36] = 0;
    assert!(DxilEnvelope::parse(&bytes).is_err());
}

// PHOENIX_STREAM_BATCH_V2: independent parser for the reference-observed numeric
// XDAT directory. This is a census, not an executable shader ABI contract.
// No native instructions are submitted until bindings/stage I/O are validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumericXdatEntry {
    pub kind: u32,
    pub offset: usize,
    pub size: usize,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRecordCensus {
    pub slot: &'static str,
    pub code_offset: usize,
    pub code_size: usize,
    pub wave32: bool,
    pub root_count: u32,
    pub resource_count: u32,
    pub roots:Vec<NativeRootBinding>,
    pub used:Vec<NativeUsedBinding>,
    pub vgprs:u32,
}

// PHOENIX_FIRST_LIGHT_V11: preserve root/resource table metadata rather than
// inventing a fixture binding. All numeric kinds remain visible to the caller.
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct NativeRootBinding {pub kind:u32,pub table_offset_dwords:u32,pub words:u32,pub register:u32,pub user_data:u8,pub root_slot:u8}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct NativeUsedBinding {pub kind:u8,pub root_kind:u8,pub table_offset_dwords:u32,pub register:u32,pub stride:u32,pub descriptor_words:u8,pub user_data:u8,pub root_slot:u8}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct NativeUserData {pub root_slot:u8,pub table_offset_dwords:u32,pub words:Vec<u32>}
impl NativeRecordCensus {
    /// Assemble a checked initial SGPR bank from explicitly supplied guest
    /// values, not from guessed offsets or fabricated GPU addresses. This is
    /// a binding primitive; the command-list descriptor resolver is separate.
    pub fn build_user_sgprs(&self,values:&[NativeUserData])->Result<[Option<u32>;106],&'static str>{
        let base=if matches!(self.slot,"LS"|"HS"|"ES"|"GS"|"MS"){8usize}else{0};
        let mut bank=[None;106];
        for root in &self.roots {
            if !matches!(root.kind,0|1|3|4|5|6)||root.words==0||root.words>32{return Err("unsupported root type or word count");}
            let first=base+usize::from(root.user_data);let count=root.words as usize;
            let end=first.checked_add(count).ok_or("SGPR range")?;if end>bank.len(){return Err("SGPR range");}
            let mut matching=values.iter().filter(|v|v.root_slot==root.root_slot&&v.table_offset_dwords==root.table_offset_dwords);
            let value=matching.next().ok_or("missing root user data")?;
            if matching.next().is_some()||value.words.len()!=count{return Err("ambiguous or wrong-sized user data");}
            for (target,&word) in bank[first..end].iter_mut().zip(&value.words){if target.is_some_and(|v|v!=word){return Err("overlapping SGPR bindings");}*target=Some(word);}
        }
        Ok(bank)
    }
}
fn phoenix_v11_root_records(payload:&[u8],record:&[u8],count:u32)->Result<Vec<NativeRootBinding>,&'static str>{
    if count==0{return Ok(Vec::new());}if count>4096{return Err("root count");}
    let b=v2_span(payload,v2_usize(v2_u64(record,0x28)?)?,count as usize*20)?;
    b.chunks_exact(20).map(|e|Ok(NativeRootBinding{kind:v2_u32(e,0)?,table_offset_dwords:v2_u32(e,4)?,words:v2_u32(e,8)?,register:v2_u32(e,12)?,user_data:e[16],root_slot:e[17]})).collect()
}
fn phoenix_v11_used_records(payload:&[u8],record:&[u8],count:u32)->Result<Vec<NativeUsedBinding>,&'static str>{
    if count==0{return Ok(Vec::new());}if count>4096{return Err("resource count");}
    let b=v2_span(payload,v2_usize(v2_u64(record,0x30)?)?,count as usize*20)?;
    b.chunks_exact(20).map(|e|Ok(NativeUsedBinding{kind:e[0],root_kind:e[1],table_offset_dwords:v2_u32(e,4)?,register:v2_u32(e,8)?,stride:v2_u32(e,12)?,descriptor_words:e[16],user_data:e[17],root_slot:e[18]})).collect()
}

fn v2_u32(b: &[u8], at: usize) -> Result<u32, &'static str> {
    let end = at.checked_add(4).ok_or("integer overflow")?;
    Ok(u32::from_le_bytes(b.get(at..end).ok_or("truncated u32")?.try_into().map_err(|_| "u32")?))
}
fn v2_u64(b: &[u8], at: usize) -> Result<u64, &'static str> {
    let end = at.checked_add(8).ok_or("integer overflow")?;
    Ok(u64::from_le_bytes(b.get(at..end).ok_or("truncated u64")?.try_into().map_err(|_| "u64")?))
}
fn v2_usize(v:u64)->Result<usize,&'static str> { usize::try_from(v).map_err(|_|"size overflow") }
fn v2_span(b:&[u8], at:usize, size:usize)->Result<&[u8],&'static str> {
    b.get(at..at.checked_add(size).ok_or("range overflow")?).ok_or("range outside payload")
}
/// The numeric directory uses DXIL-part-relative offsets, unlike authored XDAT.
pub fn numeric_xdat(part:&[u8])->Result<Vec<NumericXdatEntry>,&'static str> {
    if part.len()>MAX_CONTAINER_BYTES || part.get(8..12)!=Some(&b"DXIL"[..]) || part.get(24..28)!=Some(&b"XDAT"[..]) {return Err("not a numeric XDAT envelope");}
    if (v2_u32(part,4)? as usize).checked_mul(4)!=Some(part.len()) {return Err("DXIL size mismatch");}
    let count=v2_u32(part,28)? as usize;
    if !(1..=64).contains(&count) {return Err("XDAT entry count");}
    let table_end=36+count*12;
    v2_span(part,0,table_end)?;
    let mut entries:Vec<NumericXdatEntry>=Vec::with_capacity(count);
    for i in 0..count {
        let at=36+i*12;
        let kind=v2_u32(part,at)?;
        let offset=v2_u32(part,at+4)? as usize;
        let size=v2_u32(part,at+8)? as usize;
        if offset<table_end || size==0 {return Err("entry overlaps directory or is empty");}
        v2_span(part,offset,size)?;
        if entries.iter().any(|e| offset<e.offset+e.size && e.offset<offset+size) {return Err("overlapping numeric entries");}
        entries.push(NumericXdatEntry{kind,offset,size});
    }
    Ok(entries)
}
const V2_NATIVE_MAX:usize=16*1024*1024;
fn v2_unpack(blob:&[u8])->Result<Vec<u8>,&'static str> {
    if blob.get(..4)!=Some(&b"XBCH"[..]) || v2_u32(blob,4)?!=3 {return Err("unsupported XBCH version");}
    let packed=v2_usize(v2_u64(blob,8)?)?;
    let unpacked=v2_usize(v2_u64(blob,16)?)?;
    if packed==0 || unpacked==0 || packed>V2_NATIVE_MAX || unpacked>V2_NATIVE_MAX {return Err("XBCH size limit");}
    let input=v2_span(blob,24,packed)?;
    crate::zlib::decompress_zlib_exact(input,unpacked,V2_NATIVE_MAX).map_err(|_|"XBCH inflate failed")
}
fn v2_fssm(blob:&[u8])->Result<Vec<NativeRecordCensus>,&'static str> {
    if blob.get(..4)!=Some(&b"FSSM"[..]) || v2_u32(blob,4)?!=0x101 {return Err("unsupported FSSM version");}
    let size=v2_usize(v2_u64(blob,8)?)?;
    let payload=v2_span(blob,16,size)?;
    if v2_u64(payload,0)?!=6 {return Err("unsupported FSSM graphics slot count");}
    let mut out=Vec::new();
    for (slot,at) in [("LS",8),("HS",16),("ES",24),("GS",32),("VS",40),("PS",48),("MS",72),("CS",96)] {
        // Optional later slot locations are not read past the payload.
        if at+8>payload.len() {continue;}
        let off=v2_u64(payload,at)?;
        if off==0 || off==0xdeadbeef_deadbeef {continue;}
        let off=v2_usize(off)?;
        let record=v2_span(payload,off,0x54)?;
        let code_offset=v2_usize(v2_u64(record,0)?)?;
        let code_size=v2_usize(v2_u64(record,8)?)?;
        if code_size==0 || code_size%4!=0 || code_offset%4!=0 {return Err("invalid native code range");}
        v2_span(payload,code_offset,code_size)?;
        let root_count=v2_u32(record,0x38)?;
        let resource_count=v2_u32(record,0x3c)?;
        for (table,count) in [(0x28,root_count),(0x30,resource_count)] {
            if count>4096 {return Err("resource table count");}
            if count!=0 {v2_span(payload,v2_usize(v2_u64(record,table)?)?,count as usize*20)?;}
        }
        let roots=phoenix_v11_root_records(payload,record,root_count)?;
        let used=phoenix_v11_used_records(payload,record,resource_count)?;
        let vgprs=v2_u32(record,0x50)?&0x3ff;
        out.push(NativeRecordCensus{slot,code_offset,code_size,wave32:v2_u32(record,0x14)?&32!=0,root_count,resource_count,roots,used,vgprs});
    }
    Ok(out)
}
/// Returns metadata only, not native executable code or executable MSL.
pub fn numeric_native_census(part:&[u8])->Result<Vec<NativeRecordCensus>,&'static str> {
    let mut out=Vec::new();
    let mut total=0usize;
    for e in numeric_xdat(part)? {
        if e.kind!=0x0c && e.kind!=0x0d {continue;}
        let blob=v2_span(part,e.offset,e.size)?;
        let owned;
        let raw=if e.kind==0x0d {owned=v2_unpack(blob)?;owned.as_slice()}else{blob};
        total=total.checked_add(raw.len()).ok_or("native census overflow")?;
        if total>V2_NATIVE_MAX {return Err("aggregate native census limit");}
        out.extend(v2_fssm(raw)?);
    }
    Ok(out)
}
#[cfg(test)]
mod phoenix_v2_numeric_tests {
    use super::*;
    fn put32(b:&mut[u8],at:usize,v:u32){b[at..at+4].copy_from_slice(&v.to_le_bytes());}
    fn put64(b:&mut[u8],at:usize,v:u64){b[at..at+8].copy_from_slice(&v.to_le_bytes());}
    fn fixture(compressed:bool)->Vec<u8>{
        let mut payload=vec![0u8;256];
        put64(&mut payload,0,6);
        for at in [8,16,24,32,40,48,72,96] {put64(&mut payload,at,0xdeadbeef_deadbeef);}
        put64(&mut payload,40,112);
        put64(&mut payload,112,224);put64(&mut payload,120,4);put32(&mut payload,112+0x14,32);
        let mut fssm=vec![0u8;16];fssm[..4].copy_from_slice(b"FSSM");put32(&mut fssm,4,0x101);put64(&mut fssm,8,payload.len() as u64);fssm.extend(payload);
        let blob=if compressed {
            let packed=crate::zlib::compress_zlib_stored(&fssm);
            let mut b=vec![0u8;24];b[..4].copy_from_slice(b"XBCH");put32(&mut b,4,3);put64(&mut b,8,packed.len() as u64);put64(&mut b,16,fssm.len() as u64);b.extend(packed);b
        }else{fssm};
        let mut part=vec![0u8;48];part[8..12].copy_from_slice(b"DXIL");part[24..28].copy_from_slice(b"XDAT");put32(&mut part,28,1);put32(&mut part,32,12);
        put32(&mut part,36,if compressed{13}else{12});put32(&mut part,40,48);put32(&mut part,44,blob.len() as u32);part.extend(blob);
        let len=part.len().next_multiple_of(4);part.resize(len,0);put32(&mut part,4,(len/4) as u32);part
    }
    #[test]fn phoenix_v2_numeric_raw_and_packed(){
        for compressed in [false,true] {
            let part=fixture(compressed);
            let records=numeric_native_census(&part).unwrap();assert_eq!(records.len(),1);assert_eq!(records[0].slot,"VS");assert_eq!(records[0].code_size,4);assert!(records[0].wave32);
        }
    }
    #[test]fn phoenix_v3_extracts_owned_code_and_checks_stage(){
        for compressed in [false,true] {
            let mut part=fixture(compressed);
            put32(&mut part,0,0x00010066);
            let programs=phoenix_v3_extract_part(&part,ShaderStage::Vertex).unwrap();
            assert_eq!(programs.len(),1);
            assert_eq!(programs[0].code,vec![0;4]);
            assert!(phoenix_v3_extract_part(&part,ShaderStage::Pixel).is_err());
        }
    }
    #[test]fn phoenix_v2_numeric_rejects_bad_ranges(){
        let mut part=fixture(false);put32(&mut part,40,36);assert!(numeric_xdat(&part).is_err());
        let mut part=fixture(true);put64(&mut part,48+16,u64::MAX);assert!(numeric_native_census(&part).is_err());
        let mut part=fixture(false);put64(&mut part,48+16+112+8,u64::MAX);assert!(numeric_native_census(&part).is_err());
    }
}

// PHOENIX_GRAPHICS_BATCH_V3: owned native code plus verified record bounds.
// The returned code is not an executable graphics ABI. No shader is submitted here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoenixV3Program {
    pub record: NativeRecordCensus,
    pub code: Vec<u8>,
}
fn phoenix_v3_extract_part(part: &[u8], expected: ShaderStage) -> Result<Vec<PhoenixV3Program>, &'static str> {
    let kind = (v2_u32(part,0)? >> 16) as u16;
    if ShaderStage::from_dxil_kind(kind) != Some(expected) { return Err("native stage mismatch"); }
    let wanted = match expected {
        ShaderStage::Vertex => "VS", ShaderStage::Pixel => "PS", ShaderStage::Compute => "CS",
        _ => return Err("stage extraction unsupported"),
    };
    let mut total = 0usize;
    let mut programs = Vec::new();
    for entry in numeric_xdat(part)? {
        if !matches!(entry.kind, 0x0c | 0x0d) { continue; }
        let blob = v2_span(part,entry.offset,entry.size)?;
        let owned;
        let raw = if entry.kind == 0x0d { owned=v2_unpack(blob)?; owned.as_slice() } else { blob };
        total=total.checked_add(raw.len()).ok_or("aggregate overflow")?;
        if total>V2_NATIVE_MAX { return Err("aggregate extraction limit"); }
        let records=v2_fssm(raw)?;
        let payload=v2_span(raw,16,v2_usize(v2_u64(raw,8)?)?)?;
        for record in records.into_iter().filter(|r| r.slot==wanted) {
            let code=v2_span(payload,record.code_offset,record.code_size)?.to_vec();
            programs.push(PhoenixV3Program{record,code});
        }
    }
    if programs.is_empty() { return Err("requested native hardware stage absent"); }
    Ok(programs)
}
pub fn phoenix_v3_extract_numeric_programs(container: &[u8], expected: ShaderStage) -> Result<Vec<PhoenixV3Program>, &'static str> {
    let parsed=DxbcContainer::parse(container).map_err(|_|"invalid DXBC")?;
    let part=parsed.part(&DXIL_MAGIC).ok_or("missing DXIL")?;
    phoenix_v3_extract_part(part,expected)
}


// PHOENIX_COMPUTE_BATCH_V8: independently authored bounded FSPX reader. The
// ACCC part can carry this envelope rather than a DXIL/XDAT native record.
// Preserve threadgroup and register information without inventing a root ABI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoenixV8Fspx {
    pub code: Vec<u8>,
    pub threads: [u32;3],
    pub wave32: bool,
    pub pgm_rsrc: [u32;2],
    pub metadata_bytes: usize,
}
pub fn phoenix_v8_extract_fspx(part: &[u8]) -> Result<PhoenixV8Fspx, &'static str> {
    if part.len()>MAX_CONTAINER_BYTES || part.get(..4)!=Some(&b"FSPX"[..]) || v2_u32(part,4)?!=1 {
        return Err("not supported FSPX v1");
    }
    // PHOENIX_NATIVE_BATCH_V9: bound the declared FSPX extent before offsets.
    if v2_u32(part,12)? as usize != part.len() {return Err("FSPX declared size mismatch");}
    let n=v2_u32(part,8)? as usize;
    if !(1..=64).contains(&n) {return Err("FSPX entry count");}
    let header=16+n*16;
    v2_span(part,0,header)?;
    let mut spans:Vec<(usize,usize)>=Vec::with_capacity(n);
    let mut entries=std::collections::BTreeMap::new();
    for i in 0..n {
        let at=16+i*16;
        let k=v2_u32(part,at)?;
        let o=v2_u32(part,at+4)? as usize;
        let len=v2_u32(part,at+8)? as usize;
        if o<header || len==0 {return Err("FSPX invalid entry");}
        let b=v2_span(part,o,len)?;
        let end=o.checked_add(len).ok_or("FSPX overflow")?;
        if spans.iter().any(|&(a,z)|o<z && a<end) {return Err("FSPX overlap");}
        spans.push((o,end));
        if entries.insert(k,b).is_some() {return Err("FSPX duplicate entry");}
    }
    let regs=*entries.get(&0).ok_or("FSPX registers absent")?;
    let code=*entries.get(&6).ok_or("FSPX code absent")?;
    let meta=*entries.get(&7).ok_or("FSPX metadata absent")?;
    if regs.len()<28 || meta.len()<24 || code.len()>MAX_NATIVE_CODE_BYTES || code.len()%4!=0 {
        return Err("FSPX invalid code or header size");
    }
    if (v2_u32(meta,8)? as usize).checked_mul(4)!=Some(code.len()) {return Err("FSPX code size mismatch");}
    let w=|o:usize| -> u32 {u16::from_le_bytes([regs[o],regs[o+1]]) as u32};
    let threads=[w(12),w(14),w(16)];
    let product=threads.iter().try_fold(1u32,|a,&b|a.checked_mul(b)).ok_or("FSPX group overflow")?;
    if threads.contains(&0) || product>1024 {return Err("FSPX invalid threadgroup");}
    Ok(PhoenixV8Fspx{code:code.to_vec(),threads,wave32:w(18)&16!=0,
        pgm_rsrc:[v2_u32(regs,20)?,v2_u32(regs,24)?],metadata_bytes:meta.len()})
}

/// Read-only native decode and compute-lowering evidence. Do not expose guest
/// code or generated source in logs; do not install a pipeline from a probe.
pub fn phoenix_v8_probe_native(container:&[u8], stage:ShaderStage, lower_compute:bool) {
    use xenora_shader::{Architecture,phoenix_v8_native_decode_census};
    // PHOENIX_NATIVE_BATCH_V10: bound distinct input diagnostics rather
    // than spending the entire budget on repeated calls to the same shader.
    // This hash is diagnostic-only; never used as an executable cache key.
    use std::hash::{Hash,Hasher};
    static SEEN:std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>>=std::sync::OnceLock::new();
    let mut hash=std::collections::hash_map::DefaultHasher::new();
    stage.name().hash(&mut hash);container.hash(&mut hash);lower_compute.hash(&mut hash);
    let key=hash.finish();
    let Ok(mut seen)=SEEN.get_or_init(Default::default).lock() else {return;};
    if seen.len()>=1024 || !seen.insert(key) {return;}
    drop(seen);
    let inspect=|code:&[u8],wave:Option<bool>,kind:&str| {
        phoenix_v161_capture_code(code,stage.name(),kind);
        match phoenix_v8_native_decode_census(code) {
            Ok((insns,branches))=>eprintln!("[PHOENIX-V8-ISA] stage={} kind={kind} bytes={} instructions={insns} branches={branches} wave32={wave:?}",stage.name(),code.len()),
            Err(e)=>{
                eprintln!("[PHOENIX-V8-ISA] stage={} kind={kind} bytes={} decode_error={e:?}",stage.name(),code.len());
                if let xenora_shader::CompileError::Decode(ref d)=e {
                    let end=d.offset.saturating_add(16).min(code.len());
                    if let Some(window)=code.get(d.offset..end){eprintln!("[PHOENIX-V11-OPCODE] stage={} offset={} words={:08x?}",stage.name(),d.offset,window.chunks_exact(4).map(|b|u32::from_le_bytes(b.try_into().unwrap())).collect::<Vec<_>>());}
                }
            },
        }
        // Only probe the existing bounded compiler; it does not implement the
        // console's resource layout or wave64 lowering. Never use this result
        // for real dispatch. Avoid applying a fixture ABI to unknown wave64.
        if lower_compute && stage==ShaderStage::Compute && wave==Some(true) {
            match xenora_shader::compile(Architecture::Gfx1030,code) {
                Ok(out)=>eprintln!("[PHOENIX-V8-MSL] stage=compute bytes={} output={:?} execution=unverified",out.msl.len(),out.compute_output),
                Err(e)=>eprintln!("[PHOENIX-V8-MSL] stage=compute rejected={e:?}"),
            }
        }
    };
    if stage==ShaderStage::Compute {
        if let Ok(c)=DxbcContainer::parse(container) {
            if let Some(p)=c.part(b"ACCC") {
                match phoenix_v8_extract_fspx(p) {
                    Ok(p)=>{eprintln!("[PHOENIX-V8-FSPX] group={:?} wave32={} rsrc={:x?} metadata_bytes={}",p.threads,p.wave32,p.pgm_rsrc,p.metadata_bytes);inspect(&p.code,Some(p.wave32),"FSPX");},
                    Err(e)=>eprintln!("[PHOENIX-V8-FSPX] rejected={e}"),
                }
                return;
            }
        }
    }
    match phoenix_v3_extract_numeric_programs(container,stage) {
        Ok(programs)=>for p in programs {
            eprintln!("[PHOENIX-V11-ABI] stage={} hw={} wave32={} vgprs={} roots={:?} used={:?}",stage.name(),p.record.slot,p.record.wave32,p.record.vgprs,p.record.roots,p.record.used);
            inspect(&p.code,Some(p.record.wave32),"XDAT");
        },
        Err(reason)=>match ConsoleShader::parse(container,stage) {
            Ok(s)=>match s.code(stage) {Some(code)=>inspect(code,None,"authored"),None=>eprintln!("[PHOENIX-V8-ISA] stage={} no native code",stage.name())},
            Err(e)=>eprintln!("[PHOENIX-V8-ISA] stage={} extraction={reason} authored={e}",stage.name()),
        },
    }
}

#[cfg(test)]
mod phoenix_v8_fspx_tests {
    use super::*;
    fn fixture()->Vec<u8>{
        let mut p=vec![0u8;120];p[..4].copy_from_slice(b"FSPX");
        for (o,v) in [(4,1u32),(8,3),(12,120),(16,0),(20,64),(24,28),(32,6),(36,92),(40,4),(48,7),(52,96),(56,24),(76,1|(1<<16)),(80,1|(16<<16)),(92,0xbf810000),(104,1)] {
            p[o..o+4].copy_from_slice(&v.to_le_bytes());
        }
        p
    }
    #[test]fn phoenix_v8_fspx_bounds_and_group(){
        let p=fixture();let f=phoenix_v8_extract_fspx(&p).unwrap();
        assert_eq!(f.threads,[1,1,1]);assert!(f.wave32);assert_eq!(f.code,0xbf810000u32.to_le_bytes());
        assert!(phoenix_v8_extract_fspx(&p[..119]).is_err());
        let mut bad=p.clone();bad[36..40].copy_from_slice(&64u32.to_le_bytes());assert!(phoenix_v8_extract_fspx(&bad).is_err());
        let mut bad=p.clone();bad[76..80].fill(0);assert!(phoenix_v8_extract_fspx(&bad).is_err());
        let mut bad=p;bad[104..108].fill(0);assert!(phoenix_v8_extract_fspx(&bad).is_err());
    }
}


#[cfg(test)]
#[test]
fn phoenix_v11_native_binding_records(){
    let mut payload=[0u8;40];let mut record=[0u8;0x54];
    record[0x30..0x38].copy_from_slice(&20u64.to_le_bytes());
    for (o,v) in [(0,3u32),(4,8),(8,1),(12,12)]{payload[o..o+4].copy_from_slice(&v.to_le_bytes());}
    payload[16]=5;payload[17]=2;
    payload[20]=0;payload[21]=3;payload[24..28].copy_from_slice(&8u32.to_le_bytes());payload[28..32].copy_from_slice(&12u32.to_le_bytes());payload[32..36].copy_from_slice(&8u32.to_le_bytes());payload[36]=8;payload[37]=5;payload[38]=2;
    let roots=phoenix_v11_root_records(&payload,&record,1).unwrap();let used=phoenix_v11_used_records(&payload,&record,1).unwrap();
    assert_eq!(roots[0].root_slot,2);assert_eq!(roots[0].user_data,5);assert_eq!(used[0].descriptor_words,8);
    let n=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,roots,used,vgprs:16};
    let bank=n.build_user_sgprs(&[NativeUserData{root_slot:2,table_offset_dwords:8,words:vec![0x1234]}]).unwrap();assert_eq!(bank[5],Some(0x1234));assert_eq!(bank[4],None);
    assert!(n.build_user_sgprs(&[]).is_err());assert!(phoenix_v11_root_records(&payload,&record,4097).is_err());
}


// PHOENIX_FIRST_LIGHT_V13: typed native shader binding preparation.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum V13BindingKind { Constants, Cbv, Srv, Uav, Sampler }
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V13Binding {
    pub root_slot:u8,
    pub table_offset_dwords:u32,
    pub register:u32,
    pub kind:V13BindingKind,
    pub words:Vec<u32>,
    pub gpu_span:Option<(u64,u64)>,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct V13GpuRegion {pub address:u64,pub size:u64,pub writable:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V13PreparedBindings {pub sgprs:[Option<u32>;106],pub resources:Vec<V13Binding>}

impl NativeRecordCensus {
    /// Check explicit command-state bindings against parsed root/resource metadata.
    /// Numeric resource kinds are intentionally supplied by a verified caller
    /// mapping: no hard-coded interpretation of undocumented FSSM kinds.
    pub fn prepare_v13_bindings(&self,bindings:&[V13Binding],regions:&[V13GpuRegion],kind_map:&[(u8,V13BindingKind)])->Result<V13PreparedBindings,&'static str>{
        if bindings.len()>4096 || regions.len()>4096 || kind_map.len()>256{return Err("binding bounds");}
        for (i,r) in regions.iter().enumerate(){
            let end=r.address.checked_add(r.size).ok_or("GPU region overflow")?;
            if r.size==0{return Err("empty GPU region");}
            for q in &regions[..i]{if r.address<q.address.checked_add(q.size).ok_or("GPU region overflow")? && q.address<end{return Err("overlapping GPU regions");}}
        }
        for (i,(kind,_)) in kind_map.iter().enumerate(){if kind_map[..i].iter().any(|(k,_)|k==kind){return Err("duplicate kind mapping");}}
        for (i,b) in bindings.iter().enumerate(){
            if b.words.is_empty()||b.words.len()>32{return Err("binding words");}
            if bindings[..i].iter().any(|q|q.root_slot==b.root_slot&&q.table_offset_dwords==b.table_offset_dwords&&q.register==b.register){return Err("duplicate binding");}
            match b.kind {
                V13BindingKind::Constants|V13BindingKind::Sampler=>if b.gpu_span.is_some(){return Err("unexpected GPU span");},
                V13BindingKind::Cbv|V13BindingKind::Srv|V13BindingKind::Uav=>{
                    let (address,size)=b.gpu_span.ok_or("missing GPU span")?;
                    let end=address.checked_add(size).ok_or("GPU binding overflow")?;
                    if size==0||address%4!=0{return Err("invalid GPU binding span");}
                    if b.kind==V13BindingKind::Cbv && address%256!=0{return Err("CBV alignment");}
                    if !regions.iter().any(|r|address>=r.address&&end<=r.address+r.size&&(b.kind!=V13BindingKind::Uav||r.writable)){return Err("unmapped or readonly GPU resource");}
                }
            }
        }
        let mut root_values=Vec::with_capacity(self.roots.len());
        for r in &self.roots {
            let mut found=bindings.iter().filter(|b|b.root_slot==r.root_slot&&b.table_offset_dwords==r.table_offset_dwords&&b.register==r.register);
            let b=found.next().ok_or("missing root binding")?;
            if found.next().is_some(){return Err("ambiguous root binding");}
            root_values.push(NativeUserData{root_slot:r.root_slot,table_offset_dwords:r.table_offset_dwords,words:b.words.clone()});
        }
        let sgprs=self.build_user_sgprs(&root_values)?;
        let mut resources=Vec::with_capacity(self.used.len());
        for u in &self.used {
            let kind=kind_map.iter().find(|(k,_)|*k==u.kind).map(|(_,v)|*v).ok_or("unverified descriptor kind")?;
            let mut found=bindings.iter().filter(|b|b.root_slot==u.root_slot&&b.table_offset_dwords==u.table_offset_dwords&&b.register==u.register&&b.kind==kind);
            let b=found.next().ok_or("missing used resource")?;
            if found.next().is_some() || usize::from(u.descriptor_words)!=b.words.len(){return Err("invalid descriptor size");}
            if u.stride!=0 && b.gpu_span.is_some_and(|(_,size)|size<u64::from(u.stride)){return Err("descriptor stride exceeds span");}
            resources.push(b.clone());
        }
        Ok(V13PreparedBindings{sgprs,resources})
    }
}
#[cfg(test)]
#[test]
fn phoenix_v13_binding_checks(){
    let n=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,vgprs:16,
        roots:vec![NativeRootBinding{kind:3,table_offset_dwords:8,words:2,register:12,user_data:5,root_slot:2}],
        used:vec![NativeUsedBinding{kind:7,root_kind:3,table_offset_dwords:8,register:12,stride:4,descriptor_words:2,user_data:5,root_slot:2}]};
    let b=V13Binding{root_slot:2,table_offset_dwords:8,register:12,kind:V13BindingKind::Uav,words:vec![0x1000,0],gpu_span:Some((0x1000,256))};
    let r=V13GpuRegion{address:0x1000,size:4096,writable:true};
    let k=[(7,V13BindingKind::Uav)];
    let x=n.prepare_v13_bindings(&[b.clone()],&[r],&k).unwrap();
    assert_eq!(x.sgprs[5],Some(0x1000));assert_eq!(x.resources,vec![b.clone()]);
    assert!(n.prepare_v13_bindings(&[b.clone()],&[V13GpuRegion{writable:false,..r}],&k).is_err());
    assert!(n.prepare_v13_bindings(&[b.clone()],&[r],&[]).is_err());
    assert!(n.prepare_v13_bindings(&[b.clone(),b.clone()],&[r],&k).is_err());
    assert!(n.prepare_v13_bindings(&[b],&[r,r],&k).is_err());
}


// PHOENIX_FIRST_LIGHT_V14: separate root SGPR payloads from descriptor-table
// contents. A two-word pointer is not a four/eight-word resource descriptor.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V14RootValue {pub root_slot:u8,pub table_offset_dwords:u32,pub register:u32,pub words:Vec<u32>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V14Table {pub root_slot:u8,pub gpu_base:u64,pub dwords:u32}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V14Descriptor {pub metadata:NativeUsedBinding,pub address:u64,pub words:Vec<u32>}
impl NativeRecordCensus {
    /// `read` must read actual, currently mapped guest GPU descriptor storage.
    /// The caller supplies the table range from the bound command state.
    /// Zero-word roots consume no SGPRs, but their table ranges must still be
    /// resolved for any used descriptor. No inference of private kind values.
    pub fn resolve_v14_tables<F>(&self,roots:&[V14RootValue],tables:&[V14Table],mut read:F)->Result<([Option<u32>;106],Vec<V14Descriptor>),&'static str>
    where F:FnMut(u64,&mut [u32])->Result<(),&'static str>{
        if roots.len()>4096||tables.len()>256||self.used.len()>4096{return Err("binding count");}
        let mut bank=[None;106];let base=if matches!(self.slot,"LS"|"HS"|"ES"|"GS"|"MS"){8usize}else{0};
        for (i,t) in tables.iter().enumerate(){if t.dwords==0||t.gpu_base%4!=0||t.gpu_base.checked_add(u64::from(t.dwords)*4).is_none(){return Err("table extent");}if tables[..i].iter().any(|q|q.root_slot==t.root_slot){return Err("ambiguous root table");}}
        for r in &self.roots {
            if r.words==0 {continue;}
            let mut matches=roots.iter().filter(|v|v.root_slot==r.root_slot&&v.table_offset_dwords==r.table_offset_dwords&&v.register==r.register);
            let v=matches.next().ok_or("missing root value")?;
            if matches.next().is_some()||v.words.len()!=r.words as usize||r.words>32{return Err("root value size or ambiguity");}
            let first=base+usize::from(r.user_data);let end=first.checked_add(v.words.len()).ok_or("SGPR range")?;
            let dest=bank.get_mut(first..end).ok_or("SGPR range")?;
            for (d,&w) in dest.iter_mut().zip(&v.words){if d.is_some_and(|x|x!=w){return Err("overlapping SGPR values");}*d=Some(w);}
        }
        // Validate all descriptor extents before reading any guest memory.
        let mut plan=Vec::with_capacity(self.used.len());
        for u in &self.used {
            if !matches!(u.descriptor_words,4|8){return Err("unsupported descriptor width");}
            let t=tables.iter().find(|t|t.root_slot==u.root_slot).ok_or("missing descriptor table")?;
            let end=u.table_offset_dwords.checked_add(u32::from(u.descriptor_words)).ok_or("descriptor extent overflow")?;
            if end>t.dwords{return Err("descriptor outside root table");}
            let address=t.gpu_base.checked_add(u64::from(u.table_offset_dwords)*4).ok_or("descriptor address overflow")?;
            plan.push((u,address));
        }
        let mut descriptors=Vec::with_capacity(plan.len());
        for (u,address) in plan{let mut words=vec![0;usize::from(u.descriptor_words)];read(address,&mut words)?;descriptors.push(V14Descriptor{metadata:u.clone(),address,words});}
        Ok((bank,descriptors))
    }
}
#[cfg(test)]
#[test]
fn phoenix_v14_root_pointer_and_descriptor_are_distinct(){
    let record=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:2,resource_count:1,vgprs:8,
      roots:vec![NativeRootBinding{kind:4,table_offset_dwords:0,words:0,register:17,user_data:0,root_slot:0},NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:1}],
      used:vec![NativeUsedBinding{kind:0,root_kind:1,table_offset_dwords:4,register:0,stride:1,descriptor_words:4,user_data:8,root_slot:1}]};
    let root=V14RootValue{root_slot:1,table_offset_dwords:0,register:0,words:vec![0x1000,0]};
    let table=V14Table{root_slot:1,gpu_base:0x1000,dwords:8};
    let (bank,d)=record.resolve_v14_tables(&[root.clone()],&[table.clone()],|a,w|{assert_eq!(a,0x1010);w.copy_from_slice(&[1,2,3,4]);Ok(())}).unwrap();
    assert_eq!(bank[8],Some(0x1000));assert_eq!(bank[9],Some(0));assert_eq!(d[0].words,vec![1,2,3,4]);
    assert!(record.resolve_v14_tables(&[root],&[V14Table{dwords:7,..table}],|_,_|panic!("must validate before read")).is_err());
}

// V15: resolve known table memory through the live GuestMemory authority.
// An explicit table supplied by the caller is still required; root-kind 4 is
// not treated as a pointer. Sparse bytes and physical mappings are admitted
// independently, and each read must remain inside one declared extent.
impl NativeRecordCensus {
    pub fn resolve_v15_guest_tables(&self,roots:&[V14RootValue],tables:&[V14Table],m:&crate::memory::GuestMemory)->Result<([Option<u32>;106],Vec<V14Descriptor>),&'static str>{
        for t in tables {
            let n=u64::from(t.dwords)*4;
            if n==0||n>16*1024*1024{return Err("descriptor table size");}
            if !m.cxxviii_is_physical_span(t.gpu_base,n)&&m.clxxvii_sparse_backing(t.gpu_base,n).is_none(){return Err("descriptor table lacks live mapped backing");}
        }
        self.resolve_v14_tables(roots,tables,|addr,words|{
            let mut raw=vec![0u8;words.len()*4];m.read_bytes(addr,&mut raw).map_err(|_|"descriptor memory read")?;
            for (dst,bytes) in words.iter_mut().zip(raw.chunks_exact(4)){*dst=u32::from_le_bytes(bytes.try_into().map_err(|_|"descriptor dword")?);}
            Ok(())
        })
    }
}

// PHOENIX_FIRST_LIGHT_V15

// V16: static sampler payloads are supplied by the bound root signature,
// rather than incorrectly looking them up in a guest descriptor table.
#[derive(Clone,Debug)]
pub struct V16StaticSampler{pub root_slot:u8,pub register:u32,pub words:[u32;4]}
impl NativeRecordCensus {
    pub fn resolve_v16_table_and_static(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],m:&crate::memory::GuestMemory)->Result<([Option<u32>;106],Vec<V14Descriptor>,Vec<V16StaticSampler>),&'static str>{
        let mut record=self.clone();record.used.retain(|u|u.root_kind!=4);
        // Only table-backed descriptors enter the table reader. A root
        // constant/direct descriptor must use its own explicit contract.
        if record.used.iter().any(|u|u.root_kind!=3){return Err("non-table resource requires direct root binding");}
        let mut static_used=Vec::new();
        for u in self.used.iter().filter(|u|u.root_kind==4){
            if u.kind!=1||u.descriptor_words!=4{return Err("invalid immediate sampler metadata");}
            let mut found=samplers.iter().filter(|s|s.root_slot==u.root_slot&&s.register==u.register);
            let value=found.next().ok_or("missing root signature sampler")?;if found.next().is_some(){return Err("ambiguous static sampler");}static_used.push(value.clone());
        }
        let (bank,descriptors)=record.resolve_v15_guest_tables(roots,tables,m)?;Ok((bank,descriptors,static_used))
    }
}

#[cfg(test)]
#[test]
fn phoenix_v16_static_sampler_is_not_a_table(){
    let record=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,vgprs:8,
        roots:vec![NativeRootBinding{kind:4,table_offset_dwords:0,words:0,register:3,user_data:0,root_slot:11}],
        used:vec![NativeUsedBinding{kind:1,root_kind:4,table_offset_dwords:0,register:3,stride:0,descriptor_words:4,user_data:0,root_slot:11}]};
    let memory=crate::memory::GuestMemory::new();let sampler=V16StaticSampler{root_slot:11,register:3,words:[1,2,3,4]};
    let (bank,descriptors,immediate)=record.resolve_v16_table_and_static(&[],&[],&[sampler.clone()],&memory).unwrap();
    assert!(bank.iter().all(Option::is_none));assert!(descriptors.is_empty());assert_eq!(immediate[0].words,[1,2,3,4]);
    assert!(record.resolve_v16_table_and_static(&[],&[],&[],&memory).is_err());
    assert!(record.resolve_v16_table_and_static(&[],&[],&[sampler.clone(),sampler],&memory).is_err());
}

fn phoenix_v161_capture_code(code:&[u8],stage:&str,kind:&str){
    use std::sync::atomic::{AtomicUsize,Ordering};
    use std::io::Write;
    static COUNT:AtomicUsize=AtomicUsize::new(0);
    let Some(dir)=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR") else{return;};
    if code.is_empty()||code.len()>1024*1024{return;}
    let n=COUNT.fetch_add(1,Ordering::Relaxed);if n>=128{return;}
    // Stage and kind are fixed labels supplied by the native ingestion path.
    let path=std::path::PathBuf::from(dir).join(format!("phoenix-{}-{n:03}-{stage}-{kind}.rdna",std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&path){
        Ok(mut f)=>if let Err(e)=f.write_all(code){drop(f);let _=std::fs::remove_file(&path);eprintln!("[PHOENIX-V161-CAPTURE] write error: {e}");}else{eprintln!("[PHOENIX-V161-CAPTURE] {} bytes={}",path.display(),code.len());},
        Err(e)=>eprintln!("[PHOENIX-V161-CAPTURE] open error: {e}"),
    }
}
// PHOENIX_V70_SLOT86_CAPTURE: the V42 numeric admission path bypasses the
// V8 probe, so the graphics shaders that actually reach Slot86 pipeline
// creation were never captured. Record each distinct numeric program (code
// bytes plus its record census) at admission time, behind the same opt-in
// capture directory. Local diagnostic only; never committed to Git.
pub fn phoenix_v70_capture_slot86(code:&[u8],stage:&str,record:&NativeRecordCensus){
    use std::sync::atomic::{AtomicUsize,Ordering};
    use std::io::Write;
    let Some(dir)=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR") else{return;};
    if code.is_empty()||code.len()>1024*1024{return;}
    static COUNT:AtomicUsize=AtomicUsize::new(0);
    static SEEN:std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>>=std::sync::OnceLock::new();
    use std::hash::{Hash,Hasher};
    let mut h=std::hash::DefaultHasher::new();stage.hash(&mut h);code.hash(&mut h);let key=h.finish();
    let Ok(mut seen)=SEEN.get_or_init(||std::sync::Mutex::new(std::collections::HashSet::new())).lock() else{return;};
    if !seen.insert(key){return;}
    let n=COUNT.fetch_add(1,Ordering::Relaxed);if n>=512{return;}
    drop(seen);
    let base=std::path::PathBuf::from(dir).join(format!("phoenix-{}-{n:03}-{stage}-slot86",std::process::id()));
    let mut bin=base.clone();bin.set_extension("rdna");
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&bin){
        Ok(mut f)=>if let Err(e)=f.write_all(code){drop(f);let _=std::fs::remove_file(&bin);eprintln!("[PHOENIX-V70-CAPTURE] write error: {e}");},
        Err(e)=>{eprintln!("[PHOENIX-V70-CAPTURE] open error: {e}");return;}
    }
    let mut txt=base.clone();txt.set_extension("txt");
    if let Ok(mut f)=std::fs::OpenOptions::new().write(true).create_new(true).open(&txt){
        let _=writeln!(f,"stage={stage} hash={key:#x} bytes={} wave32={} vgprs={} roots={:?} used={:?}",code.len(),record.wave32,record.vgprs,record.roots,record.used);
    }
    eprintln!("[PHOENIX-V70-CAPTURE] {} bytes={} hash={key:#x}",bin.display(),code.len());
}

#[cfg(test)]
#[test]
#[ignore="explicit local shader corpus required"]
fn phoenix_v161_replay_shader_corpus(){
    let dir=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR").expect("set XENORA_PHOENIX_CAPTURE_DIR");
    let mut paths=Vec::new();
    for entry in std::fs::read_dir(dir).expect("read capture dir"){
        let e=entry.expect("capture entry");if e.file_type().expect("entry type").is_file()&&e.path().extension().is_some_and(|x|x=="rdna"){
            assert!(paths.len()<128,"too many corpus files; use a fresh directory per run");paths.push(e.path());
        }
    }
    paths.sort();assert!(!paths.is_empty(),"empty corpus");
    let mut passed=0;let mut failed=0;
    for path in &paths {
        let size=std::fs::metadata(path).expect("shader metadata").len();assert!((1..=1024*1024).contains(&size));
        let code=std::fs::read(path).expect("shader read");
        match xenora_shader::phoenix_v8_native_decode_census(&code){
            Ok((n,b))=>{passed+=1;println!("PASS {} instructions={n} branches={b}",path.display());},
            Err(e)=>{failed+=1;println!("FAIL {} {e:?}",path.display());if let xenora_shader::CompileError::Decode(ref d)=e{
                let end=d.offset.saturating_add(16).min(code.len());if let Some(window)=code.get(d.offset..end){let words:Vec<_>=window.chunks_exact(4).map(|b|u32::from_le_bytes(b.try_into().unwrap())).collect();println!("[PHOENIX-V161-OPCODE] offset={} words={words:08x?}",d.offset);}
            }},
        }
    }
    println!("CORPUS decoded={passed} failed={failed} total={}",paths.len());
    if let Ok(expected)=std::env::var("XENORA_PHOENIX_EXPECT_SHADERS"){assert_eq!(paths.len(),expected.parse::<usize>().expect("expected count"));}
    assert_eq!(failed,0,"native corpus has unresolved forms");
}

// PHOENIX_FIRST_LIGHT_V16

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V17DirectRoot {pub root_slot:u8,pub register:u32,pub address:u64,pub bytes:u64,pub writable:bool}
impl NativeRecordCensus {
    /// Verify normal direct buffer roots against the bound values and guest
    /// address space. No attempt to synthesize native T#/S# encodings.
    pub fn validate_v17_direct_roots(&self,values:&[V14RootValue],spans:&[V17DirectRoot],m:&crate::memory::GuestMemory)->Result<Vec<V17DirectRoot>,&'static str>{
        if values.len()>4096||spans.len()>256{return Err("direct root count");}
        let mut out=Vec::new();
        for r in self.roots.iter().filter(|r|r.kind==1){
            if r.words!=2{return Err("direct root address width");}
            let mut v=values.iter().filter(|v|v.root_slot==r.root_slot&&v.register==r.register&&v.table_offset_dwords==r.table_offset_dwords);
            let v0=v.next().ok_or("missing direct root value")?;if v.next().is_some()||v0.words.len()!=2{return Err("ambiguous direct root address");}
            let address=u64::from(v0.words[0])|(u64::from(v0.words[1])<<32);
            let mut p=spans.iter().filter(|p|p.root_slot==r.root_slot&&p.register==r.register);
            let p0=p.next().ok_or("missing direct root extent")?;
            if p.next().is_some()||address!=p0.address||address==0||address%4!=0||p0.bytes==0||address.checked_add(p0.bytes).is_none(){return Err("invalid direct root extent");}
            let len=usize::try_from(p0.bytes).map_err(|_|"direct root size")?;
            if !m.cxxviii_is_physical_span(address,p0.bytes)&&m.clxxvii_sparse_backing(address,p0.bytes).is_none(){return Err("direct root backing not live");}
            if m.validate_access(address,len,"read").is_err(){return Err("direct root backing not readable");}
            if p0.writable&&m.check_write(address,len).is_err(){return Err("direct root backing not writable");}
            out.push(p0.clone());
        }
        Ok(out)
    }
}
#[cfg(test)]
#[test]
fn phoenix_v17_direct_root_refuses_unmapped_address(){
    let r=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:0,vgprs:8,roots:vec![NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:0}],used:vec![]};
    let v=V14RootValue{root_slot:0,table_offset_dwords:0,register:0,words:vec![0x1000,0]};
    let p=V17DirectRoot{root_slot:0,register:0,address:0x1000,bytes:64,writable:false};let m=crate::memory::GuestMemory::new();
    assert!(r.validate_v17_direct_roots(&[v.clone()],&[p.clone()],&m).is_err());assert!(r.validate_v17_direct_roots(&[v.clone()],&[],&m).is_err());
    let mut m=crate::memory::GuestMemory::new();m.wave48_configure_gpu_va(4).unwrap();let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let v=V14RootValue{words:vec![base as u32,(base>>32)as u32],..v};let p=V17DirectRoot{address:base,writable:true,..p};
    assert_eq!(r.validate_v17_direct_roots(&[v.clone()],&[p.clone()],&m).unwrap(),vec![p]);
    for stage in ["LS","HS","ES","GS","MS"] {let mut record=r.clone();record.slot=stage;let (bank,_) = record.resolve_v14_tables(&[v.clone()],&[],|_,_|panic!("direct root has no table" )).unwrap();assert_eq!(bank[16],Some(base as u32));assert_eq!(bank[17],Some((base>>32)as u32));assert_eq!(bank[8],None);}
}

// PHOENIX_FIRST_LIGHT_V17

/// Validated values from the caller's current root state. Retains direct GPU
/// addresses separately from native descriptor words and immediate samplers.
#[derive(Clone,Debug)]
pub struct V18ResolvedBindings {pub sgprs:[Option<u32>;106],pub tables:Vec<V14Descriptor>,pub direct:Vec<V17DirectRoot>,pub samplers:Vec<V16StaticSampler>}
impl NativeRecordCensus {
    pub fn resolve_v18_bindings(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],direct:&[V17DirectRoot],m:&crate::memory::GuestMemory)->Result<V18ResolvedBindings,&'static str>{
        if self.used.len()>4096||self.roots.len()>4096{return Err("native binding count");}
        let direct=self.validate_v17_direct_roots(roots,direct,m)?;
        // Do not feed direct SRV/CBV/UAV roots through table pointer decoding.
        for u in self.used.iter().filter(|u|u.root_kind==1){
            if !matches!(u.kind,0|2|3)||!direct.iter().any(|d|d.root_slot==u.root_slot&&d.register==u.register&&(u.kind!=3||d.writable)){return Err("direct resource has no compatible live extent");}
        }
        let mut record=self.clone();record.used.retain(|u|u.root_kind!=1);
        let (sgprs,tables,samplers)=record.resolve_v16_table_and_static(roots,tables,samplers,m)?;
        Ok(V18ResolvedBindings{sgprs,tables,direct,samplers})
    }
}
#[cfg(test)]
#[test]
fn phoenix_v18_unified_direct_and_static(){
    let mut m=crate::memory::GuestMemory::new();m.wave48_configure_gpu_va(4).unwrap();let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let r=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:2,resource_count:2,vgprs:8,roots:vec![NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:0},NativeRootBinding{kind:4,table_offset_dwords:0,words:0,register:3,user_data:0,root_slot:11}],used:vec![NativeUsedBinding{kind:0,root_kind:1,table_offset_dwords:0,register:0,stride:1,descriptor_words:4,user_data:8,root_slot:0},NativeUsedBinding{kind:1,root_kind:4,table_offset_dwords:0,register:3,stride:0,descriptor_words:4,user_data:0,root_slot:11}]};
    let roots=[V14RootValue{root_slot:0,table_offset_dwords:0,register:0,words:vec![base as u32,(base>>32)as u32]}];let d=[V17DirectRoot{root_slot:0,register:0,address:base,bytes:64,writable:false}];let samplers=[V16StaticSampler{root_slot:11,register:3,words:[1,2,3,4]}];
    let b=r.resolve_v18_bindings(&roots,&[],&samplers,&d,&m).unwrap();assert_eq!(b.direct.len(),1);assert_eq!(b.samplers.len(),1);assert_eq!(b.sgprs[8],Some(base as u32));assert!(b.tables.is_empty());assert!(r.resolve_v18_bindings(&roots,&[],&samplers,&[],&m).is_err());
}

// PHOENIX_FIRST_LIGHT_V18

// PHOENIX_FIRST_LIGHT_V23


/// A validated metadata-only plan for one shader stage. Descriptor words are
/// still resolved at execution time from the actual bound resource storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoenixV373ResourcePlan {
    pub tables: Vec<(u8,u32)>, // root slot, minimum dword extent
    pub direct: Vec<(u8,u32)>, // root slot, register
    pub static_samplers: Vec<(u8,u32)>,
}

impl NativeRecordCensus {
    pub fn phoenix_v373_resource_plan(&self) -> Result<PhoenixV373ResourcePlan,&'static str> {
        use std::collections::{BTreeMap,BTreeSet};
        if !matches!(self.slot,"VS"|"PS"|"CS") || self.roots.len()>4096 || self.used.len()>4096 ||
           self.root_count as usize!=self.roots.len() || self.resource_count as usize!=self.used.len() {
            return Err("V37.3 stage/count mismatch");
        }
        let mut tables=BTreeMap::<u8,u32>::new();
        let mut direct=BTreeSet::<(u8,u32)>::new();
        let mut static_samplers=BTreeSet::<(u8,u32)>::new();
        let mut ranges=BTreeMap::<u8,Vec<(u32,u32,&NativeUsedBinding)>>::new();
        for u in &self.used {
            if !matches!(u.descriptor_words,4|8) || !matches!(u.kind,0..=3) {
                return Err("V37.3 unsupported resource kind/width");
            }
            let mut roots=self.roots.iter().filter(|r|r.kind==u32::from(u.root_kind) && r.root_slot==u.root_slot && r.register==u.register && r.table_offset_dwords==u.table_offset_dwords && r.user_data==u.user_data);
            let r=roots.next().ok_or("V37.3 used resource has no matching root record")?;
            if roots.next().is_some(){return Err("V37.3 ambiguous root record");}
            match u.root_kind {
                1 if r.words==2 && r.table_offset_dwords==0 && u.kind!=1 => {
                    direct.insert((u.root_slot,u.register));
                }
                // A caller-authored two-dword table address is supported only
                // with the live pointer/extent checks in the resolver below.
                // The existing one-dword token contract is unchanged.
                3 if matches!(r.words,1|2) => {
                    let end=u.table_offset_dwords.checked_add(u32::from(u.descriptor_words)).ok_or("V37.3 descriptor overflow")?;
                    if end>4*1024*1024 {return Err("V37.3 descriptor range exceeds 16 MiB");}
                    let previous=ranges.entry(u.root_slot).or_default();
                    for &(start,stop,old) in previous.iter(){
                        if start<end && u.table_offset_dwords<stop && old!=u {
                            return Err("V37.3 overlapping incompatible descriptors");
                        }
                    }
                    previous.push((u.table_offset_dwords,end,u));
                    tables.entry(u.root_slot).and_modify(|n|*n=(*n).max(end)).or_insert(end);
                }
                4 if r.words==0 && u.kind==1 && u.descriptor_words==4 => {
                    static_samplers.insert((u.root_slot,u.register));
                }
                _=>return Err("V37.3 unimplemented native resource root form"),
            }
        }
        Ok(PhoenixV373ResourcePlan {tables:tables.into_iter().collect(),direct:direct.into_iter().collect(),static_samplers:static_samplers.into_iter().collect()})
    }

    /// Resolve the complete live descriptor set using the existing V18
    /// memory authority, after checking the per-stage minimum table extents.
    /// This does not invent descriptor data or claim a shader was dispatched.
    pub fn phoenix_v373_resolve_resources(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],direct:&[V17DirectRoot],m:&crate::memory::GuestMemory)->Result<V18ResolvedBindings,&'static str>{
        let p=self.phoenix_v373_resource_plan()?;
        for &(slot,words) in &p.tables {
            let mut found=tables.iter().filter(|t|t.root_slot==slot);
            let t=found.next().ok_or("V37.3 required table missing")?;
            if found.next().is_some() || t.dwords<words {return Err("V37.3 ambiguous/short table");}
            // PHOENIX_V42_SLOT86_RESOURCE: do not treat a two-word address as
            // an opaque one-word token. Require the actual caller-bound table
            // pointer for every associated root record; V15 checks mapped backing.
            for r in self.roots.iter().filter(|r|r.kind==3 && r.root_slot==slot && r.words==2) {
                let mut values=roots.iter().filter(|v|v.root_slot==r.root_slot &&
                    v.register==r.register && v.table_offset_dwords==r.table_offset_dwords);
                let v=values.next().ok_or("V42 missing two-word table address")?;
                if values.next().is_some() || v.words.len()!=2 {
                    return Err("V42 ambiguous or invalid two-word table address");
                }
                let address=u64::from(v.words[0]) | (u64::from(v.words[1])<<32);
                if address==0 || address!=t.gpu_base || address%4!=0 {
                    return Err("V42 table address differs from live bound table");
                }
            }
        }
        for &(slot,reg) in &p.direct {
            if direct.iter().filter(|d|d.root_slot==slot&&d.register==reg).count()!=1{return Err("V37.3 required direct resource missing/ambiguous");}
        }
        for &(slot,reg) in &p.static_samplers {
            if samplers.iter().filter(|s|s.root_slot==slot&&s.register==reg).count()!=1{return Err("V37.3 required static sampler missing/ambiguous");}
        }
        self.resolve_v18_bindings(roots,tables,samplers,direct,m)
    }
}

#[cfg(test)]
#[test]
fn phoenix_v37_3_multi_resource_metadata_plan(){
    let make=|kind:u8,root_kind:u8,offset:u32,register:u32,words:u8,user_data:u8,root_slot:u8| NativeUsedBinding{kind,root_kind,table_offset_dwords:offset,register,stride:0,descriptor_words:words,user_data,root_slot};
    let used=vec![make(0,3,0,10,8,4,0),make(3,3,8,11,8,4,0),make(2,3,16,12,4,4,0),make(1,4,0,3,4,0,1),make(0,1,0,4,4,8,2)];
    let roots=used.iter().map(|u|NativeRootBinding{kind:u32::from(u.root_kind),table_offset_dwords:u.table_offset_dwords,words:match u.root_kind{1=>2,3=>1,_=>0},register:u.register,user_data:u.user_data,root_slot:u.root_slot}).collect();
    let mut r=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:5,resource_count:5,roots,used,vgprs:8};
    let p=r.phoenix_v373_resource_plan().unwrap();
    assert_eq!(p.tables,vec![(0,20)]);assert_eq!(p.direct,vec![(2,4)]);assert_eq!(p.static_samplers,vec![(1,3)]);
    let mut m=crate::memory::GuestMemory::new();
    assert!(r.phoenix_v373_resolve_resources(&[],&[V14Table{root_slot:0,gpu_base:0x1000,dwords:19}],&[],&[],&m).is_err());
    m.wave48_configure_gpu_va(4).unwrap();
    let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let table_words:Vec<u32>=(0..20).map(|i|0x100+i).collect();
    let bytes:Vec<u8>=table_words.iter().flat_map(|x|x.to_le_bytes()).collect();
    m.write_bytes(base,&bytes).unwrap();
    let address=base+4096;
    let values=vec![V14RootValue{root_slot:0,table_offset_dwords:0,register:10,words:vec![17]},
        V14RootValue{root_slot:0,table_offset_dwords:8,register:11,words:vec![17]},
        V14RootValue{root_slot:0,table_offset_dwords:16,register:12,words:vec![17]},
        V14RootValue{root_slot:2,table_offset_dwords:0,register:4,words:vec![address as u32,(address>>32)as u32]}];
    let table=V14Table{root_slot:0,gpu_base:base,dwords:20};
    let direct=V17DirectRoot{root_slot:2,register:4,address,bytes:64,writable:false};
    let sampler=V16StaticSampler{root_slot:1,register:3,words:[1,2,3,4]};
    let result=r.phoenix_v373_resolve_resources(&values,&[table],&[sampler],&[direct],&m).unwrap();
    assert_eq!(result.sgprs[4],Some(17));assert_eq!(result.sgprs[8],Some(address as u32));
    assert_eq!(result.tables.len(),3);assert_eq!(result.tables[0].words,table_words[0..8]);
    assert_eq!(result.tables[1].words,table_words[8..16]);assert_eq!(result.tables[2].words,table_words[16..20]);
    assert_eq!(result.direct.len(),1);assert_eq!(result.samplers.len(),1);
    r.used[1].table_offset_dwords=4;r.roots[1].table_offset_dwords=4;
    assert_eq!(r.phoenix_v373_resource_plan().unwrap_err(),"V37.3 overlapping incompatible descriptors");
    r.used[1].table_offset_dwords=8;r.roots[1].table_offset_dwords=8;
    r.used[0].register=99;
    assert!(r.phoenix_v373_resource_plan().is_err());
}


// PHOENIX_V37_6_FRAGMENT_BINDINGS
/// A caller-verified raw buffer view. This is not a typed RDNA descriptor
/// decoder. The byte extent and raw semantics must be established from the
/// live resource/view contract, not inferred from opaque descriptor words.
#[derive(Clone,Debug)]
pub struct V376RawView {
    pub root_slot:u8,pub register:u32,pub table_offset_dwords:u32,
    pub address:u64,pub bytes:u64,
}
#[derive(Clone,Debug)]
pub struct V376WaveSnapshot {
    pub layout:xenora_shader::phoenix_v36_wave::RuntimeWaveAbi,
    pub resolved:V18ResolvedBindings,
}
impl V376WaveSnapshot {
    pub fn packet(&self,vgprs:&[u32])->Result<Vec<u32>,String>{
        let sgprs:Vec<_>=self.layout.base.scalar_words.iter().map(|&(_,v)|v).collect();
        let regions:Vec<_>=self.layout.base.regions.iter().map(|r|r.words.as_slice()).collect();
        self.layout.packet(vgprs,&sgprs,&regions)
    }
}
fn v376_snapshot_region(regions:&mut Vec<xenora_shader::phoenix_v36_wave::Region>,memory:&crate::memory::GuestMemory,address:u64,bytes:u64)->Result<usize,String>{
    if address==0||address%4!=0||bytes==0||bytes%4!=0||bytes>32768{return Err("V37.6 immutable snapshot extent".into());}
    let end=address.checked_add(bytes).ok_or("V37.6 region overflow")?;
    for (i,r) in regions.iter().enumerate(){
        let stop=r.address.checked_add(r.words.len() as u64*4).ok_or("V37.6 existing region overflow")?;
        if r.address==address&&stop==end{return Ok(i);}
        if address<stop&&r.address<end{return Err("V37.6 overlapping snapshot regions".into());}
    }
    if regions.len()>=32||regions.iter().map(|r|r.words.len()).sum::<usize>()+bytes as usize/4>8192{return Err("V37.6 snapshot budget".into());}
    if !memory.cxxviii_is_physical_span(address,bytes)&&memory.clxxvii_sparse_backing(address,bytes).is_none(){return Err("V37.6 resource backing not live".into());}
    memory.validate_access(address,bytes as usize,"read").map_err(|_|"V37.6 resource not readable")?;
    let mut raw=vec![0u8;bytes as usize];memory.read_bytes(address,&mut raw).map_err(|_|"V37.6 resource snapshot read")?;
    let words=raw.chunks_exact(4).map(|b|u32::from_le_bytes(b.try_into().unwrap())).collect();
    let i=regions.len();regions.push(xenora_shader::phoenix_v36_wave::Region{address,words});Ok(i)
}
impl NativeRecordCensus {
    /// Resolve actual mapped table/direct-root data and build a V37.5 packet
    /// layout. Caller supplies recorded stage bindings, proven raw view
    /// extents and vertex/fragment input registers. No implicit table pointer
    /// encoding or fabricated descriptor; writable resources are unsupported.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v376_wave_snapshot(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],direct:&[V17DirectRoot],raw:&[V376RawView],memory:&crate::memory::GuestMemory,mut base:xenora_shader::phoenix_v36_wave::Abi,vgprs:Vec<u8>)->Result<V376WaveSnapshot,String>{
        use xenora_shader::phoenix_v36_wave::{RuntimeRawBuffer,RuntimeWaveAbi};
        if self.wave32||!base.regions.is_empty()||!base.scalar_words.is_empty()||raw.len()>32||direct.iter().any(|d|d.writable)||self.used.iter().any(|u|u.kind==3){return Err("V37.6 unsupported mutable resource or wave/layout mode".into());}
        let resolved=self.phoenix_v373_resolve_resources(roots,tables,samplers,direct,memory)?;
        base.scalar_words=resolved.sgprs.iter().enumerate().filter_map(|(i,v)|v.map(|w|(i as u8,w))).collect();
        let mut regions=Vec::new();let mut raw_buffers=Vec::new();
        for t in tables{v376_snapshot_region(&mut regions,memory,t.gpu_base,u64::from(t.dwords)*4)?;}
        for d in &resolved.direct{v376_snapshot_region(&mut regions,memory,d.address,d.bytes)?;}
        for view in raw{
            let mut matches=resolved.tables.iter().filter(|d|d.metadata.root_slot==view.root_slot&&d.metadata.register==view.register&&d.metadata.table_offset_dwords==view.table_offset_dwords&&d.metadata.kind==0&&d.metadata.descriptor_words==4);
            let desc=matches.next().ok_or("V37.6 raw view missing from resolved descriptors")?;
            if matches.next().is_some(){return Err("V37.6 ambiguous raw view".into());}
            let descriptor:[u32;4]=desc.words.as_slice().try_into().map_err(|_|"V37.6 descriptor width")?;
            let address=u64::from(descriptor[0])|(u64::from(descriptor[1]&65535)<<32);
            if address!=view.address{return Err("V37.6 raw view address mismatch".into());}
            let region=v376_snapshot_region(&mut regions,memory,view.address,view.bytes)?;
            raw_buffers.push(RuntimeRawBuffer{descriptor,region});
        }
        base.regions=regions;
        let layout=RuntimeWaveAbi{base,vgprs,raw_buffers};layout.validate()?;
        Ok(V376WaveSnapshot{layout,resolved})
    }
}
#[cfg(test)]
#[test]
fn phoenix_v37_6_live_snapshot_refresh(){
    use xenora_shader::phoenix_v36_wave::Abi;
    let mut m=crate::memory::GuestMemory::new();m.wave48_configure_gpu_va(4).unwrap();let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let record=NativeRecordCensus{slot:"VS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,vgprs:8,
        roots:vec![NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:0}],
        used:vec![NativeUsedBinding{kind:0,root_kind:1,table_offset_dwords:0,register:0,stride:0,descriptor_words:4,user_data:8,root_slot:0}]};
    let roots=[V14RootValue{root_slot:0,table_offset_dwords:0,register:0,words:vec![base as u32,(base>>32)as u32]}];
    let spans=[V17DirectRoot{root_slot:0,register:0,address:base,bytes:16,writable:false}];
    m.write_bytes(base,&[1,0,0,0,2,0,0,0,3,0,0,0,4,0,0,0]).unwrap();
    let x=record.phoenix_v376_wave_snapshot(&roots,&[],&[],&spans,&[],&m,Abi::register(64,0,0),vec![0]).unwrap();
    assert_eq!(&x.packet(&[0;64]).unwrap()[66..],&[1,2,3,4]);
    m.write_bytes(base,&9u32.to_le_bytes()).unwrap();
    let y=record.phoenix_v376_wave_snapshot(&roots,&[],&[],&spans,&[],&m,Abi::register(64,0,0),vec![0]).unwrap();
    assert_eq!(&y.packet(&[0;64]).unwrap()[66..],&[9,2,3,4]);assert_eq!(x.packet(&[0;64]).unwrap()[66],1);
    let mut bad=spans.clone();bad[0].writable=true;assert!(record.phoenix_v376_wave_snapshot(&roots,&[],&[],&bad,&[],&m,Abi::register(64,0,0),vec![0]).is_err());
}


// PHOENIX_V38_AUTHORED_INTEGRATION
/// An immutable, explicitly authored fragment input snapshot. Does not
/// establish raster coverage, helper lanes or derivatives. Recreate after
/// relevant resource updates. No implicit writable resource support.
#[derive(Clone, Debug)]
pub struct V38FragmentSnapshot {
    pub wave: V376WaveSnapshot,
    interpolants: Vec<(u8, u8)>,
}

impl V38FragmentSnapshot {
    pub fn abi(&self) -> Result<xenora_shader::phoenix_v36_wave::FragmentWaveAbi, String> {
        let abi = xenora_shader::phoenix_v36_wave::FragmentWaveAbi {
            runtime: self.wave.layout.clone(),
            interpolants: self.interpolants.clone(),
        };
        abi.validate()?;
        Ok(abi)
    }

    pub fn packet(&self, vgprs: &[u32], interpolated: &[f32]) -> Result<Vec<u32>, String> {
        self.abi()?.packet_from_runtime(self.wave.packet(vgprs)?, interpolated)
    }
}

impl NativeRecordCensus {
    /// Authored-stage bridge: resolve actual read-only resources before
    /// assembling transport inputs. Reject other stages and unknown bindings.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v38_fragment_snapshot(
        &self, roots: &[V14RootValue], tables: &[V14Table],
        samplers: &[V16StaticSampler], direct: &[V17DirectRoot], raw: &[V376RawView],
        memory: &crate::memory::GuestMemory, base: xenora_shader::phoenix_v36_wave::Abi,
        vgprs: Vec<u8>, interpolants: Vec<(u8, u8)>,
    ) -> Result<V38FragmentSnapshot, String> {
        if self.slot != "PS" { return Err("V38 expected pixel stage".into()); }
        let wave = self.phoenix_v376_wave_snapshot(roots, tables, samplers, direct, raw, memory, base, vgprs)?;
        let result = V38FragmentSnapshot { wave, interpolants };
        result.abi()?;
        Ok(result)
    }
}

#[cfg(test)]
#[test]
fn phoenix_v38_fragment_snapshot_refresh_and_reject() {
    use xenora_shader::phoenix_v36_wave::Abi;
    let mut m = crate::memory::GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let addr = m.wave49_commit_gpu_va(0x200000).unwrap();
    let mut r = NativeRecordCensus {
        slot: "PS", code_offset: 0, code_size: 4, wave32: false,
        root_count: 1, resource_count: 1, vgprs: 8,
        roots: vec![NativeRootBinding { kind: 1, table_offset_dwords: 0, words: 2, register: 0, user_data: 8, root_slot: 0 }],
        used: vec![NativeUsedBinding { kind: 0, root_kind: 1, table_offset_dwords: 0, register: 0, stride: 0, descriptor_words: 4, user_data: 8, root_slot: 0 }],
    };
    let roots = [V14RootValue { root_slot: 0, table_offset_dwords: 0, register: 0, words: vec![addr as u32, (addr >> 32) as u32] }];
    let spans = [V17DirectRoot { root_slot: 0, register: 0, address: addr, bytes: 16, writable: false }];
    let v = [0u32; 64];
    let varying = [0.25f32; 64];
    let capture = |rec: &NativeRecordCensus, mem: &crate::memory::GuestMemory| {
        rec.phoenix_v38_fragment_snapshot(&roots, &[], &[], &spans, &[], mem, Abi::position(64, 0), vec![0], vec![(0, 0)])
    };
    m.write_bytes(addr, &[1,0,0,0,2,0,0,0,3,0,0,0,4,0,0,0]).unwrap();
    let a = capture(&r, &m).unwrap();
    let first = a.packet(&v, &varying).unwrap();
    let prefix = a.wave.packet(&v).unwrap();
    assert_eq!(&first[..prefix.len()], prefix.as_slice());
    assert_eq!(&prefix[prefix.len()-4..], &[1,2,3,4]);
    assert_eq!(first[prefix.len()], 0.25f32.to_bits());
    assert_eq!(first.len(), a.abi().unwrap().packet_words().unwrap());
    m.write_bytes(addr, &9u32.to_le_bytes()).unwrap();
    let b = capture(&r, &m).unwrap();
    assert_eq!(b.packet(&v, &varying).unwrap()[prefix.len()-4], 9);
    assert_eq!(a.packet(&v, &varying).unwrap(), first);
    assert!(a.packet(&v, &varying[..63]).is_err());
    assert!(a.packet(&v[..63], &varying).is_err());
    r.slot = "VS"; assert!(capture(&r, &m).is_err());
    r.slot = "PS"; r.wave32 = true; assert!(capture(&r, &m).is_err());
    r.wave32 = false;
    let mut writable = spans.clone(); writable[0].writable = true;
    assert!(r.phoenix_v38_fragment_snapshot(&roots, &[], &[], &writable, &[], &m, Abi::position(64,0), vec![0], vec![(0,0)]).is_err());
}

// PHOENIX_V42_SLOT86_RESOURCE: metadata only. No shader bytes or memory dumps.
impl NativeRecordCensus {
    pub fn phoenix_v42_resource_diagnostics(&self) -> Vec<String> {
        let mut out=vec![format!("stage={} wave32={} roots={} used={}",self.slot,self.wave32,self.roots.len(),self.used.len())];
        for r in self.roots.iter().take(32) {
            out.push(format!("root kind={} slot={} reg={} offset_dw={} words={} sgpr={}",
                r.kind,r.root_slot,r.register,r.table_offset_dwords,r.words,r.user_data));
        }
        for u in self.used.iter().take(32) {
            let matching: Vec<_>=self.roots.iter().filter(|r|r.kind==u32::from(u.root_kind) &&
                r.root_slot==u.root_slot && r.register==u.register &&
                r.table_offset_dwords==u.table_offset_dwords && r.user_data==u.user_data).collect();
            let reason=if matching.len()!=1 {"missing-or-ambiguous-root"}
                else if !matches!(u.descriptor_words,4|8) || !matches!(u.kind,0..=3) {"unsupported-kind-or-width"}
                else {let r=matching[0]; match u.root_kind {
                    1 if r.words==2 && r.table_offset_dwords==0 && u.kind!=1 => "direct-candidate",
                    3 if matches!(r.words,1|2) => "table-candidate",
                    4 if r.words==0 && u.kind==1 && u.descriptor_words==4 => "static-sampler-candidate",
                    _=>"unsupported-root-form",
                }};
            out.push(format!("used kind={} root_kind={} slot={} reg={} offset_dw={} width={} sgpr={} stride={} match_count={} classification={}",
                u.kind,u.root_kind,u.root_slot,u.register,u.table_offset_dwords,u.descriptor_words,u.user_data,u.stride,matching.len(),reason));
        }
        if self.roots.len()>32 || self.used.len()>32 {out.push("metadata trace truncated at 32 records per category".into());}
        out
    }
}

#[cfg(test)]
#[test]
fn phoenix_v42_two_word_table_address_contract() {
    let mut memory=crate::memory::GuestMemory::new();
    memory.wave48_configure_gpu_va(4).unwrap();
    let base=memory.wave49_commit_gpu_va(0x200000).unwrap();
    let words=[11u32,22,33,44];
    let bytes:Vec<u8>=words.iter().flat_map(|w|w.to_le_bytes()).collect();
    memory.write_bytes(base,&bytes).unwrap();
    let mut record=NativeRecordCensus{slot:"PS",code_offset:0,code_size:4,wave32:false,
        root_count:1,resource_count:1,vgprs:8,
        roots:vec![NativeRootBinding{kind:3,table_offset_dwords:0,words:2,register:7,user_data:4,root_slot:0}],
        used:vec![NativeUsedBinding{kind:0,root_kind:3,table_offset_dwords:0,register:7,stride:0,descriptor_words:4,user_data:4,root_slot:0}]};
    let value=V14RootValue{root_slot:0,table_offset_dwords:0,register:7,words:vec![base as u32,(base>>32)as u32]};
    let table=V14Table{root_slot:0,gpu_base:base,dwords:4};
    assert_eq!(record.phoenix_v373_resource_plan().unwrap().tables,vec![(0,4)]);
    let resolved=record.phoenix_v373_resolve_resources(&[value.clone()],&[table.clone()],&[],&[],&memory).unwrap();
    assert_eq!(resolved.sgprs[4],Some(base as u32));
    assert_eq!(resolved.sgprs[5],Some((base>>32)as u32));
    assert_eq!(resolved.tables[0].words.as_slice(),&words);
    let mut wrong=value.clone(); wrong.words[0]^=4;
    assert!(record.phoenix_v373_resolve_resources(&[wrong],&[table.clone()],&[],&[],&memory).is_err());
    assert!(record.phoenix_v373_resolve_resources(&[],&[table.clone()],&[],&[],&memory).is_err());
    assert!(record.phoenix_v373_resolve_resources(&[value.clone(),value.clone()],&[table.clone()],&[],&[],&memory).is_err());
    assert!(record.phoenix_v373_resolve_resources(&[value],&[V14Table{dwords:3,..table}],&[],&[],&memory).is_err());
    assert!(record.phoenix_v42_resource_diagnostics().iter().any(|s|s.contains("classification=table-candidate")));
    record.roots[0].words=3;
    assert!(record.phoenix_v373_resource_plan().is_err());
    assert!(record.phoenix_v42_resource_diagnostics().iter().any(|s|s.contains("classification=unsupported-root-form")));
}


// PHOENIX_V48_VERTEX_FETCH
#[derive(Clone,Debug,PartialEq,Eq)]
pub(crate) struct PhoenixV48FetchInput {
    pub semantic:String,
    pub semantic_index:u32,
    pub component_type:u32,
    pub vgpr:u8,
    pub components:u8,
}
#[derive(Clone,Debug)]
struct PhoenixV48SignatureInput {
    semantic:String,index:u32,component_type:u32,system_value:u32,register:u32,mask:u8,read_mask:u8,
}

fn phoenix_v48_signature(part:&[u8])->Result<Vec<PhoenixV48SignatureInput>,&'static str>{
    // Public ISG1 signature: count, record offset, 32-byte records.
    let count=v2_u32(part,0)? as usize;
    let start=v2_u32(part,4)? as usize;
    if !(1..=32).contains(&count)||start<8||start%4!=0{return Err("V48 ISG1 header");}
    let end=start.checked_add(count*32).ok_or("V48 ISG1 extent")?;
    let entries=v2_span(part,start,count*32)?;
    let mut result=Vec::new();
    for r in entries.chunks_exact(32){
        if v2_u32(r,0)?!=0{return Err("V48 nonzero signature stream");}
        let off=v2_u32(r,4)? as usize;
        if off<end{return Err("V48 signature string overlaps records");}
        let tail=part.get(off..).ok_or("V48 signature string offset")?;
        let len=tail.iter().take(129).position(|v|*v==0).ok_or("V48 signature name length")?;
        if len==0||!tail[..len].iter().all(|c|c.is_ascii_alphanumeric()||*c==b'_'){return Err("V48 signature semantic name");}
        let semantic=std::str::from_utf8(&tail[..len]).map_err(|_|"V48 signature text")?.to_ascii_uppercase();
        let input=PhoenixV48SignatureInput{semantic,index:v2_u32(r,8)?,system_value:v2_u32(r,12)?,component_type:v2_u32(r,16)?,register:v2_u32(r,20)?,mask:r[24],read_mask:r[25]};
        if input.mask==0||input.mask&!15!=0||input.read_mask&!input.mask!=0{return Err("V49 signature mask");}
        if result.iter().any(|p:&PhoenixV48SignatureInput|p.register==input.register||(p.semantic==input.semantic&&p.index==input.index)){return Err("V48 ambiguous signature input");}
        result.push(input);
    }
    Ok(result)
}

fn phoenix_v48_fetch_table(header:&[u8],signature:&[PhoenixV48SignatureInput])->Result<Vec<PhoenixV48FetchInput>,&'static str>{
    // Experimental FSSM v0x101 header contract. These offsets are a bounded
    // hypothesis until witnessed on the user's local, authorized corpus.
    // Never scan other offsets or infer unknown record kinds from code.
    const START:usize=0x138;
    const COUNT:usize=0x1d8;
    if header.get(..4)!=Some(&b"FSSM"[..])||v2_u32(header,4)?!=0x101{return Err("V48 fetch header version");}
    let count=v2_u32(header,COUNT)? as usize;
    if !(1..=32).contains(&count)||START+count*5>COUNT{return Err("V48 fetch record count/header layout");}
    let records=v2_span(header,START,count*5)?;
    let mut out=Vec::new();
    let mut occupied=[false;256];
    for rec in records.chunks_exact(5){
        let kind=rec[0];let register=u32::from(rec[1]);let mask=rec[2];let vgpr=rec[3];
        let components=rec[4].checked_add(1).filter(|n|(1..=4).contains(n)).ok_or("V48 fetch component count")?;
        // Independently authored subset: kind zero, ordinary contiguous full
        // format loads. Other kinds and partial/missing components need a
        // measured contract rather than speculative defaults.
        if kind!=0 {return Err("V48 unverified fetch record kind");}
        if mask!=((1u16<<components)-1)as u8{return Err("V48 sparse fetch mask unsupported");}
        let input=signature.iter().find(|p|p.register==register).ok_or("V48 fetch signature register")?;
        if input.system_value!=0||input.mask!=mask||!(1..=3).contains(&input.component_type){return Err("V48 signature/fetch mismatch");}
        let start=usize::from(vgpr);let end=start+usize::from(components);
        if end>256||occupied[start..end].iter().any(|p|*p){return Err("V48 fetch VGPR overlap");}
        if out.iter().any(|p:&PhoenixV48FetchInput|p.semantic==input.semantic&&p.semantic_index==input.index){return Err("V48 duplicate fetched semantic");}
        occupied[start..end].fill(true);
        out.push(PhoenixV48FetchInput{semantic:input.semantic.clone(),semantic_index:input.index,component_type:input.component_type,vgpr,components});
    }
    Ok(out)
}

/// Resolve metadata only from the exact numeric container that supplied the
/// vertex program. No raw shader file, arbitrary address, or alternate header
/// offset is substituted for this validated container.
pub(crate) fn phoenix_v48_fetch_inputs(container:&[u8],code:&[u8])->Result<Vec<PhoenixV48FetchInput>,&'static str>{
    let parsed=DxbcContainer::parse(container).map_err(|_|"V48 invalid DXBC")?;
    if parsed.parts.iter().filter(|p|p.tag==*b"ISG1").count()!=1||parsed.parts.iter().filter(|p|p.tag==*b"DXIL").count()!=1{return Err("V48 unique DXIL/ISG1 required");}
    let signature=phoenix_v48_signature(parsed.part(b"ISG1").ok_or("V48 ISG1 missing")?)?;
    let part=parsed.part(b"DXIL").ok_or("V48 DXIL missing")?;
    let mut found=None;
    for e in numeric_xdat(part)?{
        if !matches!(e.kind,0x0c|0x0d){continue;}
        let blob=v2_span(part,e.offset,e.size)?;
        let owned;
        let raw=if e.kind==0x0d{owned=v2_unpack(blob)?;owned.as_slice()}else{blob};
        let payload=v2_span(raw,16,v2_usize(v2_u64(raw,8)?)?)?;
        for rec in v2_fssm(raw)?.into_iter().filter(|r|r.slot=="VS"){
            if v2_span(payload,rec.code_offset,rec.code_size)?!=code{continue;}
            if found.is_some(){return Err("V48 ambiguous matching native vertex record");}
            let header=v2_span(raw,0,16usize.checked_add(rec.code_offset).ok_or("V48 header extent")?)?;
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some(){
                // Bounded metadata-only evidence. No shader bytes or assets.
                let count=v2_u32(header,0x1d8).ok();
                let kinds=count.filter(|n|(1..=32).contains(n)).and_then(|n|v2_span(header,0x138,n as usize*5).ok()).map(|r|r.chunks_exact(5).map(|x|x[0]).collect::<Vec<_>>());
                eprintln!("[PHOENIX-V48-FETCH-HEADER] header_bytes={} count={count:?} kinds={kinds:?} signature_inputs={}",header.len(),signature.len());
            }
            found=Some(phoenix_v49_fetch_contract(header,&signature)?);
        }
    }
    found.ok_or("V48 matching fetch header absent")
}

#[cfg(test)]
#[test]
fn phoenix_v48_fetch_table_is_semantic_not_declaration_order(){
    let mut sig=vec![0u8;80];
    let put=|b:&mut[u8],at:usize,v:u32|b[at..at+4].copy_from_slice(&v.to_le_bytes());
    put(&mut sig,0,2);put(&mut sig,4,8);
    for (at,name,reg,mask) in [(8,72,4,3u8),(40,76,1,15u8)]{
        put(&mut sig,at+4,name);put(&mut sig,at+16,3);put(&mut sig,at+20,reg);sig[at+24]=mask;
    }
    sig[72..76].copy_from_slice(b"POS\0");sig[76..80].copy_from_slice(b"COL\0");
    let sig=phoenix_v48_signature(&sig).unwrap();
    let mut h=vec![0u8;0x1dc];h[..4].copy_from_slice(b"FSSM");put(&mut h,4,0x101);put(&mut h,0x1d8,2);
    h[0x138..0x142].copy_from_slice(&[0,1,15,8,3,0,4,3,2,1]);
    let plan=phoenix_v48_fetch_table(&h,&sig).unwrap();
    assert_eq!((plan[0].semantic.as_str(),plan[0].vgpr,plan[0].components),("COL",8,4));
    assert_eq!((plan[1].semantic.as_str(),plan[1].vgpr,plan[1].components),("POS",2,2));
    let mut bad=h.clone();bad[0x138]=7;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    let mut bad=h.clone();bad[0x140]=9;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    let mut bad=h.clone();bad[0x139]=99;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    let mut bad=h.clone();bad[0x13a]=5;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    assert!(phoenix_v48_fetch_table(&h[..0x1d8],&sig).is_err());
}


// PHOENIX_V49_SIGNATURE_RECOVERY
fn phoenix_v49_signature_plan(
    signature: &[PhoenixV48SignatureInput],
) -> Result<Vec<PhoenixV48FetchInput>, &'static str> {
    if signature.is_empty() || signature.len() > 32 {
        return Err("V49 vertex signature count");
    }
    let read_info = signature.iter().any(|s| s.read_mask != 0);
    let mut active: Vec<_> = signature.iter()
        .filter(|s| !read_info || s.read_mask != 0).collect();
    active.sort_by_key(|s| s.register);
    let mut result = Vec::with_capacity(active.len());
    let mut previous = None;
    for (ordinal, entry) in active.into_iter().enumerate() {
        if entry.system_value != 0 || entry.semantic.starts_with("SV_") {
            return Err("V49 system vertex input needs explicit hardware ABI");
        }
        if previous == Some(entry.register) || entry.register >= 32 {
            return Err("V49 ambiguous or out-of-range signature register");
        }
        previous = Some(entry.register);
        let components = entry.mask.count_ones() as u8;
        if components == 0 || components > 4 || entry.mask != ((1u16 << components)-1) as u8
            || entry.read_mask & !entry.mask != 0 || !(1..=3).contains(&entry.component_type) {
            return Err("V49 sparse/invalid vertex signature component contract");
        }
        let vgpr = u8::try_from(4usize + ordinal*4).map_err(|_| "V49 VGPR extent")?;
        result.push(PhoenixV48FetchInput {
            semantic: entry.semantic.clone(), semantic_index: entry.index,
            component_type: entry.component_type, vgpr, components,
        });
    }
    if result.is_empty() { return Err("V49 no active vertex attributes"); }
    Ok(result)
}

fn phoenix_v49_fetch_contract(header: &[u8], signature: &[PhoenixV48SignatureInput])
    -> Result<Vec<PhoenixV48FetchInput>, &'static str>
{
    if header.get(..4) != Some(&b"FSSM"[..]) || v2_u32(header,4)? != 0x101 {
        return Err("V49 unsupported FSSM envelope");
    }
    // Keep the previously authored kind-zero fixture valid, but do not
    // transplant its speculative record-field interpretation into kind six.
    let count = v2_u32(header,0x1d8)? as usize;
    if !(1..=32).contains(&count) { return Err("V49 fetch metadata count"); }
    let records = v2_span(header,0x138,count*5)?;
    if records.chunks_exact(5).all(|r| r[0] == 0) {
        return phoenix_v48_fetch_table(header,signature);
    }
    if v2_u32(header,0x10)? != 6 || !records.chunks_exact(5).all(|r| r[0] == 6) {
        return Err("V49 unsupported vertex signature metadata generation");
    }
    let plan = phoenix_v49_signature_plan(signature)?;
    // Corroborate the signature against the bounded header count observed
    // by V48. Other record bytes are NOT claimed to be physical registers.
    if count != signature.len() && count != plan.len() {
        return Err("V49 header/signature count disagreement");
    }
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        use std::sync::{Mutex, OnceLock};
        static SEEN: OnceLock<Mutex<std::collections::BTreeSet<String>>> = OnceLock::new();
        let message = format!("[PHOENIX-V49-FETCH-PLAN] declared={} active={} plan={plan:?}",signature.len(),plan.len());
        if let Ok(mut set) = SEEN.get_or_init(||Mutex::new(std::collections::BTreeSet::new())).lock() {
            if set.len() < 128 && set.insert(message.clone()) { eprintln!("{message}"); }
        }
    }
    Ok(plan)
}

#[cfg(test)]
#[test]
fn phoenix_v49_signature_order_and_read_masks() {
    let input = |name:&str, register, mask, read_mask| PhoenixV48SignatureInput {
        semantic:name.into(),index:0,component_type:3,system_value:0,register,mask,read_mask,
    };
    let sig = vec![input("UV",7,3,3),input("UNUSED",2,15,0),input("POSITION",0,3,3),input("COLOR",4,15,15)];
    let plan=phoenix_v49_signature_plan(&sig).unwrap();
    let mapped:Vec<_>=plan.iter().map(|p|(p.semantic.as_str(),p.vgpr,p.components)).collect();
    assert_eq!(mapped,[("POSITION",4,2),("COLOR",8,4),("UV",12,2)]);
    let mut bad=sig.clone();bad[0].read_mask=8;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    let mut bad=sig.clone();bad[0].register=4;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    let mut bad=sig.clone();bad[0].system_value=6;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    let mut bad=sig.clone();bad[0].mask=5;bad[0].read_mask=1;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    // No read-mask information: retain every declared input, rather than
    // assuming unread or shifting a later physical register down.
    let mut all=sig.clone();for p in &mut all {p.read_mask=0;}
    assert_eq!(phoenix_v49_signature_plan(&all).unwrap().len(),4);
}

#[cfg(test)]
#[test]
fn phoenix_v49_kind6_metadata_is_not_a_vgpr_address() {
    let sig=[PhoenixV48SignatureInput{semantic:"POSITION".into(),index:0,
        component_type:3,system_value:0,register:3,mask:3,read_mask:3}];
    let mut h=vec![0u8;0x308];
    h[..4].copy_from_slice(b"FSSM");h[4..8].copy_from_slice(&0x101u32.to_le_bytes());
    h[0x10..0x14].copy_from_slice(&6u32.to_le_bytes());h[0x1d8..0x1dc].copy_from_slice(&1u32.to_le_bytes());
    // Unknown bytes in the old guessed VGPR field must not choose a VGPR.
    h[0x138..0x13d].copy_from_slice(&[6,3,3,99,0]);
    let plan=phoenix_v49_fetch_contract(&h,&sig).unwrap();assert_eq!(plan[0].vgpr,4);
    h[0x138]=7;assert!(phoenix_v49_fetch_contract(&h,&sig).is_err());
    h[0x138]=6;h[0x10]=5;assert!(phoenix_v49_fetch_contract(&h,&sig).is_err());
    assert!(phoenix_v49_fetch_contract(&h[..100],&sig).is_err());
}
