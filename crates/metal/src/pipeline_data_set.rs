// SPDX-License-Identifier: GPL-3.0-or-later

//! Metadata and policy for `MTL4PipelineDataSetSerializer` pipeline-data sets.
//!
//! Apple's `MTL4PipelineDataSetSerializer` is a write-only capture container
//! attached to an `MTL4Compiler` through
//! `MTL4CompilerDescriptor.pipelineDataSetSerializer`. A compiler stores data
//! for every pipeline it creates into the attached serializer. The serializer
//! can then emit either:
//!
//! - a *pipeline script* (`serializeAsPipelinesScriptWithError:`) for the
//!   offline Metal binary generator (`metal-tt`), or
//! - a *binary archive* (`serializeAsArchiveAndFlushToURL:error:`).
//!
//! The serializer's contents are opaque: the program cannot read them back,
//! and they cannot accelerate a compiler they are not attached to. Xenora
//! therefore keeps its own descriptor manifest beside the serializer, keyed by
//! the same pipeline identity inputs that Metal matches on, so it can decide
//! whether flushing the data set is worth doing.
//!
//! This module is deliberately pure Rust. It mirrors the documented API
//! surface and implements descriptor/data-set keying, manifest
//! serialization/deserialization, and the serialize-or-recompile decision
//! without touching Metal objects. The Metal wiring requires a GPU-capable
//! macOS 26+ run and is an adoption task (below).
//!
//! Apple documentation:
//! - <https://developer.apple.com/documentation/metal/mtl4pipelinedatasetserializer>
//! - <https://developer.apple.com/documentation/metal/mtl4pipelinedatasetserializerdescriptor>
//! - <https://developer.apple.com/documentation/metal/mtl4compilerdescriptor/pipelinedatasetserializer>
//!
//! ## Adoption plan
//!
//! 1. `crates/metal/Cargo.toml:59` - add the
//!    `"MTL4PipelineDataSetSerializer"` feature to the `objc2-metal`
//!    dependency. `"MTL4Compiler"` is already enabled at
//!    `crates/metal/Cargo.toml:61`, and objc2-metal 0.3.2 already contains the
//!    generated bindings (`MTL4PipelineDataSetSerializerDescriptor`,
//!    `MTL4PipelineDataSetSerializer`, and the
//!    `MTL4CompilerDescriptor::pipelineDataSetSerializer` accessors).
//! 2. `crates/metal/src/compute.rs:851` - `new_metal4_compiler` is the only
//!    `MTL4Compiler` factory. Its macOS 26 gate is at `compute.rs:853` and its
//!    descriptor creation at `compute.rs:863`. Before
//!    `newCompilerWithDescriptor:error:` (`compute.rs:865`), create a
//!    `MTL4PipelineDataSetSerializerDescriptor`, set the configuration bits
//!    this module validates, obtain the serializer with
//!    `newPipelineDataSetSerializerWithDescriptor:` (`MTLDevice.h:1489`),
//!    and attach it with `descriptor.setPipelineDataSetSerializer(Some(..))`
//!    (`MTL4Compiler.h:51`). Keep the existing device-identity check at
//!    `compute.rs:875-879`.
//! 3. Descriptor tracking - the serializer captures pipelines automatically,
//!    but it cannot be read back. Insert a [`PipelineDescriptorKey`] for each
//!    pipeline submitted to the compiler, at the prepared-pipeline creation
//!    sites (`crates/metal/src/render_parts/prepared_prepare.rs:801` and the
//!    compute path that builds `MTLComputePipelineState`). The key inputs are
//!    already available from `PreparedPipelineDesc`
//!    (`crates/metal/src/render_parts/prepared_types.rs:164`) and
//!    `crate::archive::msl_content_id_cached`
//!    (`crates/metal/src/archive.rs:1287`).
//! 4. Flush - when [`SerializationCandidate`] plus [`SerializationPolicy`]
//!    return [`SerializationDecision::Serialize`], call
//!    `serializeAsPipelinesScriptWithError` (requires
//!    `CaptureDescriptors`) or `serializeAsArchiveAndFlushToURL_error`
//!    (requires `CaptureBinaries`) and persist the result under
//!    [`DataSetIdentity::namespace`]. The archive output can be offered back
//!    through `MTL4CompilerTaskOptions.lookupArchives`
//!    (`MTL4Compiler.h:70`). Keep `crates/metal/src/archive.rs` as the
//!    existing binary-archive store; the two namespaces must not collide
//!    (that file is owned by another session, so integration there needs
//!    coordination).
//! 5. Verification - the policy and manifest logic are covered by CPU unit
//!    tests here. Actual capture, flush, `metal-tt` consumption, and archive
//!    lookup require a GPU run on macOS 26+ and are not demonstrated yet.

use std::collections::BTreeSet;
use std::fmt;

/// On-disk manifest magic: Xenora pipeline data set, format 1.
pub const MANIFEST_MAGIC: [u8; 4] = *b"XPD1";

/// Manifest format version written by this module.
pub const MANIFEST_VERSION: u16 = 1;

/// Upper bound on one encoded manifest. Local Xenora policy bound: a
/// 64 MiB binary-archive shard is the existing ceiling
/// (`crate::archive::MAX_ARCHIVE_BYTES`), so a bookkeeping manifest that
/// describes it is capped well below it.
pub const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;

/// Maximum descriptor keys in one manifest.
pub const MAX_MANIFEST_DESCRIPTORS: usize = 65_536;

/// Maximum UTF-8 bytes in a device identity string.
pub const MAX_DEVICE_IDENTITY_BYTES: usize = 256;

/// Maximum canonical bytes in one descriptor key.
pub const MAX_DESCRIPTOR_KEY_BYTES: usize = 4 * 1024;

/// Canonical descriptor-key format version.
const DESCRIPTOR_KEY_VERSION: u8 = 1;

/// A compute key has one entry point; a render key has vertex and fragment.
const MAX_ENTRY_POINTS: usize = 2;

/// Maximum bytes in one entry-point name.
const MAX_ENTRY_NAME_BYTES: usize = 1_024;

/// Maximum 32-bit fixed-state words in one descriptor key (color formats,
/// depth format, sample count, and blend/write-mask words together).
const MAX_STATE_WORDS: usize = 64;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a 64 over `parts`, with a `0xff` separator between parts.
///
/// Non-cryptographic: used only for a manifest integrity check and for the
/// bounded device-name component of a namespace, never for security.
fn fnv1a_64(parts: &[&[u8]]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hash ^= 0xff;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        for byte in *part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    hash
}

/// Which documented serializer output is being produced.
///
/// The SDK header ties each output to one configuration bit: a pipeline
/// script needs `MTL4PipelineDataSetSerializerConfigurationCaptureDescriptors`
/// and an archive needs `...CaptureBinaries`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DataSetOutput {
    /// `serializeAsPipelinesScriptWithError:`, consumed by `metal-tt`.
    PipelinesScript,
    /// `serializeAsArchiveAndFlushToURL:error:`.
    BinaryArchive,
}

impl DataSetOutput {
    /// Stable short name for logs and manifests.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::PipelinesScript => "pipelines-script",
            Self::BinaryArchive => "binary-archive",
        }
    }
}

/// Mirror of `MTL4PipelineDataSetSerializerConfiguration` raw values.
///
/// Unknown bits are preserved rather than rejected so a manifest written by a
/// newer Apple SDK can still be read; [`Self::supports`] only answers for the
/// two bits documented today.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DataSetConfiguration(u64);

impl DataSetConfiguration {
    /// `MTL4PipelineDataSetSerializerConfigurationCaptureDescriptors`.
    pub const CAPTURE_DESCRIPTORS: Self = Self(1 << 0);
    /// `MTL4PipelineDataSetSerializerConfigurationCaptureBinaries`.
    pub const CAPTURE_BINARIES: Self = Self(1 << 1);

    /// The empty configuration: no output can be serialized.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Both documented capture bits.
    #[must_use]
    pub const fn all() -> Self {
        Self(Self::CAPTURE_DESCRIPTORS.0 | Self::CAPTURE_BINARIES.0)
    }

    /// Build from the raw `NSUInteger` bits, preserving unknown bits.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Raw bits as stored by the descriptor.
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Whether every bit in `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether the documented configuration for `output` is present.
    ///
    /// This is exactly the SDK header's requirement, not a Xenora
    /// preference: `PipelinesScript` needs `CaptureDescriptors` and
    /// `BinaryArchive` needs `CaptureBinaries`.
    #[must_use]
    pub const fn supports(self, output: DataSetOutput) -> bool {
        match output {
            DataSetOutput::PipelinesScript => self.contains(Self::CAPTURE_DESCRIPTORS),
            DataSetOutput::BinaryArchive => self.contains(Self::CAPTURE_BINARIES),
        }
    }
}

impl std::ops::BitOr for DataSetConfiguration {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Kind of pipeline described by a [`PipelineDescriptorKey`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum PipelineKind {
    Compute,
    Render,
}

impl PipelineKind {
    const fn tag(self) -> u8 {
        match self {
            Self::Compute => 1,
            Self::Render => 2,
        }
    }

    const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Compute),
            2 => Some(Self::Render),
            _ => None,
        }
    }

    /// Stable short name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::Render => "render",
        }
    }
}

/// Canonical identity of one pipeline descriptor.
///
/// Fields are encoded in a versioned, length-prefixed byte form so equality,
/// ordering, and persistence do not depend on Rust layout or on `Debug`
/// formatting. The key carries exactly the inputs Metal uses to distinguish a
/// pipeline: the MSL content id, entry-point names, and the fixed-function
/// state words a caller supplies (color formats, depth format, sample count,
/// blend/write-mask state).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PipelineDescriptorKey {
    canonical: Vec<u8>,
}

impl PipelineDescriptorKey {
    /// Key for a compute pipeline.
    #[must_use]
    pub fn compute(msl_content_id: [u8; 32], entry: &str) -> Self {
        Self::build(PipelineKind::Compute, msl_content_id, &[entry], &[])
    }

    /// Key for a render pipeline.
    ///
    /// `state` is the caller's packed fixed-function state: attachment color
    /// formats, depth format, sample count, and per-attachment blend/write
    /// mask words, in whatever stable order the adapter documents. This
    /// module treats the words as opaque identity input.
    #[must_use]
    pub fn render(
        msl_content_id: [u8; 32],
        vertex_entry: &str,
        fragment_entry: &str,
        state: &[u32],
    ) -> Self {
        Self::build(
            PipelineKind::Render,
            msl_content_id,
            &[vertex_entry, fragment_entry],
            state,
        )
    }

    fn build(
        kind: PipelineKind,
        msl_content_id: [u8; 32],
        entries: &[&str],
        state: &[u32],
    ) -> Self {
        // Callers construct through the typed helpers, so all inputs are
        // already within the documented bounds; this debug assertion catches a
        // future helper that forgets one.
        debug_assert!(!entries.is_empty() && entries.len() <= MAX_ENTRY_POINTS);
        debug_assert!(state.len() <= MAX_STATE_WORDS);
        let mut canonical = Vec::with_capacity(
            2 + msl_content_id.len() + 1 + entries.len() * 4 + 2 + state.len() * 4,
        );
        canonical.push(DESCRIPTOR_KEY_VERSION);
        canonical.push(kind.tag());
        canonical.extend_from_slice(&msl_content_id);
        canonical.push(entries.len() as u8);
        for entry in entries {
            canonical.extend_from_slice(&(entry.len() as u16).to_le_bytes());
            canonical.extend_from_slice(entry.as_bytes());
        }
        canonical.extend_from_slice(&(state.len() as u16).to_le_bytes());
        for word in state {
            canonical.extend_from_slice(&word.to_le_bytes());
        }
        Self { canonical }
    }

    /// Parse and validate a canonical key previously produced by
    /// [`Self::canonical_bytes`].
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, DataSetError> {
        if bytes.len() > MAX_DESCRIPTOR_KEY_BYTES {
            return Err(DataSetError::DescriptorTooLarge);
        }
        let mut cursor = Cursor::new(bytes);
        let version = cursor.u8()?;
        if version != DESCRIPTOR_KEY_VERSION {
            return Err(DataSetError::UnsupportedDescriptorVersion(version));
        }
        let kind = PipelineKind::from_tag(cursor.u8()?).ok_or(DataSetError::MalformedDescriptor)?;
        let _content_id = cursor.take(32)?;
        let entry_count = usize::from(cursor.u8()?);
        let expected_entries = match kind {
            PipelineKind::Compute => 1,
            PipelineKind::Render => 2,
        };
        if entry_count != expected_entries {
            return Err(DataSetError::MalformedDescriptor);
        }
        for _ in 0..entry_count {
            let len = usize::from(cursor.u16()?);
            if len == 0 || len > MAX_ENTRY_NAME_BYTES {
                return Err(DataSetError::MalformedDescriptor);
            }
            let name = cursor.take(len)?;
            std::str::from_utf8(name).map_err(|_| DataSetError::MalformedDescriptor)?;
        }
        let state_count = usize::from(cursor.u16()?);
        if state_count > MAX_STATE_WORDS {
            return Err(DataSetError::MalformedDescriptor);
        }
        cursor.take(state_count * 4)?;
        if !cursor.is_empty() {
            return Err(DataSetError::MalformedDescriptor);
        }
        Ok(Self {
            canonical: bytes.to_vec(),
        })
    }

    /// Canonical bytes of this key.
    #[must_use]
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }

    /// Kind encoded in this key.
    #[must_use]
    pub fn kind(&self) -> PipelineKind {
        // `build` and `from_canonical_bytes` both validate the tag.
        PipelineKind::from_tag(self.canonical[1]).unwrap_or(PipelineKind::Compute)
    }
}

/// Identity of one persisted data set: everything that can change the meaning
/// of its contents.
///
/// Mirrors the reasoning of `crate::archive::binary_archive_identity_dir`
/// (`crates/metal/src/archive.rs:4409`): a data set is only valid for the same
/// device, OS build capability, shader-validation mode, serializer
/// configuration, and Xenora layout version. The namespace is a Xenora policy
/// convention, not an Apple-defined name.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct DataSetIdentity {
    /// Serializer configuration the data set was captured under.
    pub configuration: DataSetConfiguration,
    /// `MTLDevice.name`, used only to derive the namespace.
    pub device_name: String,
    /// macOS version as `(major, minor, patch)`.
    pub os: (u16, u16, u16),
    /// Latched `MTL_SHADER_VALIDATION` mode.
    pub shader_validation: bool,
    /// Xenora manifest/namespace layout version.
    pub layout: u16,
}

impl DataSetIdentity {
    /// Current Xenora data-set namespace layout version.
    pub const CURRENT_LAYOUT: u16 = 1;

    /// Directory-like namespace for the persisted data set.
    ///
    /// The device name is sanitized and capped, then mixed with an FNV-1a
    /// digest so two devices whose names share a prefix do not collide. This
    /// is a file-naming convention, not a hardware claim.
    #[must_use]
    pub fn namespace(&self) -> String {
        let mut slug = String::new();
        for ch in self.device_name.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
        }
        slug.truncate(48);
        while slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push_str("unknown-device");
        }
        let device_hash = fnv1a_64(&[self.device_name.as_bytes()]) as u32;
        let (major, minor, patch) = self.os;
        format!(
            "{slug}-{device_hash:08x}-macos{major}.{minor}.{patch}-val{}-xpd{}-cfg{:x}",
            u8::from(self.shader_validation),
            self.layout,
            self.configuration.bits() & 0xff,
        )
    }
}

/// One data-set manifest: identity plus the descriptor keys captured into it.
///
/// This is Xenora bookkeeping, not the serializer's contents. The serializer
/// remains opaque; the manifest lets Xenora know which pipelines a flush would
/// cover and whether a later run could reuse them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataSetManifest {
    identity: DataSetIdentity,
    descriptors: BTreeSet<PipelineDescriptorKey>,
}

impl DataSetManifest {
    /// Empty manifest for `identity`.
    #[must_use]
    pub fn new(identity: DataSetIdentity) -> Self {
        Self {
            identity,
            descriptors: BTreeSet::new(),
        }
    }

    /// Identity this manifest belongs to.
    #[must_use]
    pub fn identity(&self) -> &DataSetIdentity {
        &self.identity
    }

    /// Number of descriptor keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    /// Whether no descriptor has been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    /// Record one descriptor. Returns `true` when it was not already present.
    pub fn insert(&mut self, key: PipelineDescriptorKey) -> bool {
        self.descriptors.insert(key)
    }

    /// Whether `key` is recorded.
    #[must_use]
    pub fn contains(&self, key: &PipelineDescriptorKey) -> bool {
        self.descriptors.contains(key)
    }

    /// Iterate descriptor keys in canonical (lexicographic) order.
    pub fn descriptors(&self) -> impl Iterator<Item = &PipelineDescriptorKey> {
        self.descriptors.iter()
    }

    /// Merge `other` into this manifest. Fails when the identities differ.
    pub fn merge(&mut self, other: &Self) -> Result<usize, DataSetError> {
        if self.identity != other.identity {
            return Err(DataSetError::IdentityMismatch);
        }
        let before = self.descriptors.len();
        self.descriptors.extend(other.descriptors.iter().cloned());
        Ok(self.descriptors.len() - before)
    }

    /// Serialize this manifest to its canonical bounded byte form.
    ///
    /// Layout: magic, version, configuration, OS triple, validation flag,
    /// layout, device identity, descriptor count, length-prefixed descriptor
    /// keys, and a trailing FNV-1a 64 checksum over everything before it.
    pub fn encode(&self) -> Result<Vec<u8>, DataSetError> {
        if self.descriptors.len() > MAX_MANIFEST_DESCRIPTORS {
            return Err(DataSetError::TooManyDescriptors);
        }
        if self.identity.device_name.len() > MAX_DEVICE_IDENTITY_BYTES {
            return Err(DataSetError::DeviceIdentityTooLong);
        }
        let mut out = Vec::new();
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        out.extend_from_slice(&self.identity.configuration.bits().to_le_bytes());
        let (major, minor, patch) = self.identity.os;
        out.extend_from_slice(&major.to_le_bytes());
        out.extend_from_slice(&minor.to_le_bytes());
        out.extend_from_slice(&patch.to_le_bytes());
        out.push(u8::from(self.identity.shader_validation));
        out.extend_from_slice(&self.identity.layout.to_le_bytes());
        out.extend_from_slice(&(self.identity.device_name.len() as u16).to_le_bytes());
        out.extend_from_slice(self.identity.device_name.as_bytes());
        out.extend_from_slice(&(self.descriptors.len() as u32).to_le_bytes());
        for key in &self.descriptors {
            let bytes = key.canonical_bytes();
            if bytes.len() > MAX_DESCRIPTOR_KEY_BYTES {
                return Err(DataSetError::DescriptorTooLarge);
            }
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        if out.len() > MAX_MANIFEST_BYTES {
            return Err(DataSetError::ManifestTooLarge);
        }
        let checksum = fnv1a_64(&[&out]);
        out.extend_from_slice(&checksum.to_le_bytes());
        if out.len() > MAX_MANIFEST_BYTES {
            return Err(DataSetError::ManifestTooLarge);
        }
        Ok(out)
    }

    /// Parse a manifest produced by [`Self::encode`].
    ///
    /// Strict by design: exact version, bounded lengths, valid UTF-8, valid
    /// canonical descriptor keys, strictly ascending key order (so one
    /// manifest has exactly one encoding), and a matching trailing checksum.
    pub fn decode(bytes: &[u8]) -> Result<Self, DataSetError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(DataSetError::ManifestTooLarge);
        }
        if bytes.len() < 8 {
            return Err(DataSetError::Truncated);
        }
        let (body, checksum_bytes) = bytes.split_at(bytes.len() - 8);
        let stored_checksum = u64::from_le_bytes(
            checksum_bytes
                .try_into()
                .map_err(|_| DataSetError::Truncated)?,
        );
        if fnv1a_64(&[body]) != stored_checksum {
            return Err(DataSetError::ChecksumMismatch);
        }
        let mut cursor = Cursor::new(body);
        if cursor.take(4)? != MANIFEST_MAGIC {
            return Err(DataSetError::BadMagic);
        }
        let version = cursor.u16()?;
        if version != MANIFEST_VERSION {
            return Err(DataSetError::UnsupportedVersion(version));
        }
        let configuration = DataSetConfiguration::from_bits(cursor.u64()?);
        let os = (cursor.u16()?, cursor.u16()?, cursor.u16()?);
        let shader_validation = match cursor.u8()? {
            0 => false,
            1 => true,
            _ => return Err(DataSetError::MalformedManifest),
        };
        let layout = cursor.u16()?;
        let device_len = usize::from(cursor.u16()?);
        if device_len > MAX_DEVICE_IDENTITY_BYTES {
            return Err(DataSetError::DeviceIdentityTooLong);
        }
        let device_name = std::str::from_utf8(cursor.take(device_len)?)
            .map_err(|_| DataSetError::MalformedManifest)?
            .to_string();
        let count = cursor.u32()? as usize;
        if count > MAX_MANIFEST_DESCRIPTORS {
            return Err(DataSetError::TooManyDescriptors);
        }
        let mut descriptors = BTreeSet::new();
        let mut previous: Option<Vec<u8>> = None;
        for _ in 0..count {
            let len = cursor.u32()? as usize;
            if len == 0 || len > MAX_DESCRIPTOR_KEY_BYTES {
                return Err(DataSetError::DescriptorTooLarge);
            }
            let key = PipelineDescriptorKey::from_canonical_bytes(cursor.take(len)?)?;
            if let Some(previous) = &previous
                && previous.as_slice() >= key.canonical_bytes()
            {
                return Err(DataSetError::NonCanonicalOrder);
            }
            previous = Some(key.canonical_bytes().to_vec());
            descriptors.insert(key);
        }
        if !cursor.is_empty() {
            return Err(DataSetError::TrailingBytes);
        }
        Ok(Self {
            identity: DataSetIdentity {
                configuration,
                device_name,
                os,
                shader_validation,
                layout,
            },
            descriptors,
        })
    }
}

/// Caller-supplied thresholds for the serialize-or-recompile decision.
///
/// These are Xenora policy values, not Apple guidance. A caller that wants to
/// amortize a flush over many future runs raises `min_new_descriptors`; a
/// caller under disk pressure lowers `max_serialized_bytes`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SerializationPolicy {
    /// Upper bound on the serialized output this call may write.
    pub max_serialized_bytes: u64,
    /// Minimum number of descriptors not yet persisted before a flush is worth it.
    pub min_new_descriptors: usize,
}

impl Default for SerializationPolicy {
    fn default() -> Self {
        Self {
            max_serialized_bytes: MAX_MANIFEST_BYTES as u64,
            min_new_descriptors: 1,
        }
    }
}

/// Inputs to one serialize-or-recompile decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SerializationCandidate {
    /// Which output the caller wants to produce.
    pub output: DataSetOutput,
    /// Configuration of the serializer the compiler is attached to.
    pub configuration: DataSetConfiguration,
    /// Descriptors captured since the last successful flush.
    pub new_descriptors: usize,
    /// Descriptors known to the current manifest.
    pub total_descriptors: usize,
    /// Descriptors already present in the persisted manifest.
    pub persisted_descriptors: usize,
    /// Caller's estimate of the serialized output size in bytes.
    pub estimated_serialized_bytes: u64,
}

/// Outcome of [`SerializationCandidate::decide`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerializationDecision {
    /// Flushing the data set is expected to pay for itself.
    Serialize,
    /// Do not flush; keep capturing or reuse the existing data set.
    Hold(HoldReason),
}

impl SerializationDecision {
    /// Whether the caller should invoke the serializer now.
    #[must_use]
    pub const fn should_serialize(self) -> bool {
        matches!(self, Self::Serialize)
    }
}

/// Why [`SerializationDecision::Hold`] was chosen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoldReason {
    /// The serializer configuration cannot produce the requested output.
    UnsupportedConfiguration,
    /// Nothing new was captured, so a flush would repeat the previous output.
    NoNewDescriptors,
    /// Every known descriptor is already persisted.
    AlreadyPersisted,
    /// Fewer new descriptors than the policy's minimum.
    BelowThreshold,
    /// The estimated output exceeds the policy budget.
    OverBudget,
}

impl HoldReason {
    /// Stable short name for logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UnsupportedConfiguration => "unsupported-configuration",
            Self::NoNewDescriptors => "no-new-descriptors",
            Self::AlreadyPersisted => "already-persisted",
            Self::BelowThreshold => "below-threshold",
            Self::OverBudget => "over-budget",
        }
    }
}

impl SerializationCandidate {
    /// Decide whether to serialize now or let the caller recompile/reuse.
    ///
    /// Order is deliberate: an unsupported configuration can never serialize,
    /// an empty capture has nothing to persist, an already-persisted set has
    /// nothing new to gain, and only then do the policy thresholds apply.
    #[must_use]
    pub fn decide(self, policy: &SerializationPolicy) -> SerializationDecision {
        if !self.configuration.supports(self.output) {
            return SerializationDecision::Hold(HoldReason::UnsupportedConfiguration);
        }
        if self.new_descriptors == 0 {
            return SerializationDecision::Hold(HoldReason::NoNewDescriptors);
        }
        if self.total_descriptors > 0 && self.persisted_descriptors >= self.total_descriptors {
            return SerializationDecision::Hold(HoldReason::AlreadyPersisted);
        }
        if self.new_descriptors < policy.min_new_descriptors {
            return SerializationDecision::Hold(HoldReason::BelowThreshold);
        }
        if self.estimated_serialized_bytes > policy.max_serialized_bytes {
            return SerializationDecision::Hold(HoldReason::OverBudget);
        }
        SerializationDecision::Serialize
    }
}

/// Errors from descriptor-key or manifest parsing, and from manifest encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataSetError {
    /// Input ended before a complete value could be read.
    Truncated,
    /// Bytes remained after the last expected value.
    TrailingBytes,
    /// The manifest did not start with [`MANIFEST_MAGIC`].
    BadMagic,
    /// A manifest version this module does not understand.
    UnsupportedVersion(u16),
    /// A descriptor-key version this module does not understand.
    UnsupportedDescriptorVersion(u8),
    /// The trailing integrity checksum did not match.
    ChecksumMismatch,
    /// The encoded manifest exceeds [`MAX_MANIFEST_BYTES`].
    ManifestTooLarge,
    /// The manifest holds more than [`MAX_MANIFEST_DESCRIPTORS`] keys.
    TooManyDescriptors,
    /// The device identity exceeds [`MAX_DEVICE_IDENTITY_BYTES`].
    DeviceIdentityTooLong,
    /// One descriptor key exceeds [`MAX_DESCRIPTOR_KEY_BYTES`].
    DescriptorTooLarge,
    /// A descriptor key's internal structure is invalid.
    MalformedDescriptor,
    /// A manifest field is invalid (UTF-8, flag value, or length).
    MalformedManifest,
    /// Descriptor keys were not strictly ascending.
    NonCanonicalOrder,
    /// Two manifests with different identities were merged.
    IdentityMismatch,
}

impl fmt::Display for DataSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated pipeline data set metadata"),
            Self::TrailingBytes => f.write_str("trailing bytes after pipeline data set metadata"),
            Self::BadMagic => f.write_str("not a Xenora pipeline data set manifest"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported manifest version {v}"),
            Self::UnsupportedDescriptorVersion(v) => {
                write!(f, "unsupported descriptor key version {v}")
            }
            Self::ChecksumMismatch => f.write_str("pipeline data set manifest checksum mismatch"),
            Self::ManifestTooLarge => f.write_str("pipeline data set manifest exceeds size cap"),
            Self::TooManyDescriptors => f.write_str("too many descriptor keys in manifest"),
            Self::DeviceIdentityTooLong => f.write_str("device identity exceeds length cap"),
            Self::DescriptorTooLarge => f.write_str("descriptor key exceeds size cap"),
            Self::MalformedDescriptor => f.write_str("malformed descriptor key"),
            Self::MalformedManifest => f.write_str("malformed pipeline data set manifest"),
            Self::NonCanonicalOrder => f.write_str("descriptor keys are not strictly ascending"),
            Self::IdentityMismatch => f.write_str("pipeline data set identities differ"),
        }
    }
}

impl std::error::Error for DataSetError {}

/// Bounds-checked byte cursor used by the decoders.
struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], DataSetError> {
        let end = self
            .position
            .checked_add(len)
            .ok_or(DataSetError::Truncated)?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or(DataSetError::Truncated)?;
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, DataSetError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, DataSetError> {
        Ok(u16::from_le_bytes(
            self.take(2)?
                .try_into()
                .map_err(|_| DataSetError::Truncated)?,
        ))
    }

    fn u32(&mut self) -> Result<u32, DataSetError> {
        Ok(u32::from_le_bytes(
            self.take(4)?
                .try_into()
                .map_err(|_| DataSetError::Truncated)?,
        ))
    }

    fn u64(&mut self) -> Result<u64, DataSetError> {
        Ok(u64::from_le_bytes(
            self.take(8)?
                .try_into()
                .map_err(|_| DataSetError::Truncated)?,
        ))
    }

    fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test keeps the peripheral pure-Python-free logic covered without a
    /// GPU: canonical keying, manifest round-trip and rejection, and every
    /// branch of the serialize-or-recompile decision.
    #[test]
    fn metadata_round_trips_and_decision_covers_every_branch() {
        let content = [7_u8; 32];
        let compute = PipelineDescriptorKey::compute(content, "main0");
        let render = PipelineDescriptorKey::render(content, "vs0", "fs0", &[28, 0, 1]);
        assert_eq!(compute.kind(), PipelineKind::Compute);
        assert_eq!(render.kind(), PipelineKind::Render);
        assert_ne!(compute, render);
        assert_eq!(
            PipelineDescriptorKey::from_canonical_bytes(compute.canonical_bytes()),
            Ok(compute.clone())
        );
        assert_eq!(
            PipelineDescriptorKey::from_canonical_bytes(&compute.canonical_bytes()[..4]),
            Err(DataSetError::Truncated)
        );

        let identity = DataSetIdentity {
            configuration: DataSetConfiguration::all(),
            device_name: "Apple M4 Max".to_string(),
            os: (26, 0, 0),
            shader_validation: false,
            layout: DataSetIdentity::CURRENT_LAYOUT,
        };
        assert!(identity.namespace().starts_with("apple-m4-max-"));
        assert!(identity.namespace().contains("-macos26.0.0-val0-xpd1-"));

        let mut manifest = DataSetManifest::new(identity.clone());
        assert!(manifest.is_empty());
        assert!(manifest.insert(render.clone()));
        assert!(!manifest.insert(render.clone()));
        assert!(manifest.insert(compute.clone()));
        let encoded = manifest.encode().expect("manifest encodes");
        let decoded = DataSetManifest::decode(&encoded).expect("manifest decodes");
        assert_eq!(decoded, manifest);
        assert_eq!(decoded.len(), 2);
        assert!(decoded.contains(&compute));

        let mut other = DataSetManifest::new(identity);
        other.insert(PipelineDescriptorKey::compute(content, "main1"));
        assert_eq!(manifest.merge(&other), Ok(1));
        let mut different = other.clone();
        different.identity.device_name.push('X');
        assert_eq!(
            manifest.merge(&different),
            Err(DataSetError::IdentityMismatch)
        );

        let mut corrupt = encoded.clone();
        corrupt[10] ^= 0xff;
        assert_eq!(
            DataSetManifest::decode(&corrupt),
            Err(DataSetError::ChecksumMismatch)
        );
        assert_eq!(
            DataSetManifest::decode(&encoded[..encoded.len() - 1]),
            Err(DataSetError::ChecksumMismatch)
        );
        assert_eq!(
            DataSetManifest::decode(b"nope"),
            Err(DataSetError::Truncated)
        );

        let policy = SerializationPolicy {
            max_serialized_bytes: 1_000,
            min_new_descriptors: 2,
        };
        let mut candidate = SerializationCandidate {
            output: DataSetOutput::PipelinesScript,
            configuration: DataSetConfiguration::CAPTURE_DESCRIPTORS,
            new_descriptors: 2,
            total_descriptors: 5,
            persisted_descriptors: 3,
            estimated_serialized_bytes: 500,
        };
        assert_eq!(candidate.decide(&policy), SerializationDecision::Serialize);
        assert!(SerializationDecision::Serialize.should_serialize());

        candidate.configuration = DataSetConfiguration::CAPTURE_BINARIES;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::UnsupportedConfiguration)
        );
        candidate.configuration = DataSetConfiguration::all();
        candidate.new_descriptors = 0;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::NoNewDescriptors)
        );
        candidate.new_descriptors = 2;
        candidate.persisted_descriptors = 5;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::AlreadyPersisted)
        );
        candidate.persisted_descriptors = 3;
        candidate.new_descriptors = 1;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::BelowThreshold)
        );
        candidate.new_descriptors = 2;
        candidate.estimated_serialized_bytes = 1_001;
        assert_eq!(
            candidate.decide(&policy),
            SerializationDecision::Hold(HoldReason::OverBudget)
        );
        assert_eq!(HoldReason::OverBudget.name(), "over-budget");
    }
}
