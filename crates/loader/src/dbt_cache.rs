// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded, versioned on-disk translations for the native ARM64 DBT.
//!
//! Translations live as records in a fixed set of append-only shard files,
//! not one file per entry. An in-memory index of key to (shard, offset,
//! length) is rebuilt from the shard record headers when a handle first needs
//! the cache, so a warm hit is one index probe and one positional read - no
//! per-entry open, stat or advisory lock. A record is trusted only when its
//! header version, architecture and translator identity match, its SHA-256
//! digest covers every payload byte, its source bytes still match the guest
//! bytes at the same address, and the capture recorded no host pointer in the
//! emitted machine code. Before publication the caller must also re-derive
//! the ARM64 words from the current guest source and compare them with the
//! stored words, so an attacker who rewrites the digest cannot execute an
//! altered translation. The cache never translates a failure into a silent
//! fallback: a rejected entry is an error the caller must handle.

use crate::cpu::ExitReason;
use crate::jit::JitError;
use crate::memory::GuestMemory;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// On-disk format revision. Any incompatible layout change must increment it.
pub const CACHE_VERSION: u32 = 2;
const MAGIC: &[u8; 8] = b"XDBTCCH2";
const ARCH_LEN: usize = 16;
const DIGEST_LEN: usize = 32;
const HEADER_LEN: usize = 8 + 4 + ARCH_LEN + DIGEST_LEN + DIGEST_LEN;
/// Only translations proven free of host pointers by the emitter may carry
/// this kind. A file with any other kind is rejected before its code is read.
const PORTABLE_KIND: u32 = 1;
const ENTRY_FIXED_LEN: usize = 8 + 8 + 4 + 4 + 4 + DIGEST_LEN + DIGEST_LEN;
const MAX_SOURCE_BYTES: usize = 16 * 1024;
pub const MAX_NATIVE_WORDS: usize = 16 * 1024;
const MAX_PAYLOAD_BYTES: usize =
    HEADER_LEN + ENTRY_FIXED_LEN + MAX_SOURCE_BYTES + MAX_NATIVE_WORDS * 4 + DIGEST_LEN;

/// Number of append-only shard files. A record lives in the shard selected by
/// its key, so one guest's blocks spread over every shard.
const SHARD_COUNT: usize = 16;
/// Record header: magic, key, write sequence, payload length. A length of
/// zero is a tombstone written by [`PersistentTranslationCache::invalidate`].
const RECORD_MAGIC: u32 = u32::from_le_bytes(*b"XDBT");
const RECORD_HEADER_LEN: usize = 4 + 8 + 8 + 4;

/// Translator identity for the portable, link-free ARM64 blocks this cache
/// may store. The version is part of the identity: any emitter change that
/// alters machine code must change this string.
pub const TRANSLATOR_ID: &[u8] = b"xenora-dbt-portable-v3-aarch64";

/// SHA-256 of [`TRANSLATOR_ID`], computed once: `current()` runs on every
/// cache lookup, so re-hashing the identity per call was pure overhead.
static TRANSLATOR_DIGEST: std::sync::OnceLock<[u8; DIGEST_LEN]> = std::sync::OnceLock::new();

/// Build the identity for one guest image using the portable translator.
pub fn default_identity(guest_code: &[u8]) -> CacheIdentity {
    CacheIdentity::new(TRANSLATOR_ID, guest_code)
}

/// Errors from creating, reading or validating a persistent translation.
#[derive(Debug)]
pub enum CacheError {
    Io(io::Error),
    Jit(JitError),
    Translation(ExitReason),
    Format(&'static str),
    IdentityMismatch,
    SourceChanged,
    TranslationValidation,
    HostPointers,
    StorageBound,
    UnsupportedArchitecture,
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "DBT cache I/O failed: {error}"),
            Self::Jit(error) => write!(f, "DBT cache restore failed: {error}"),
            Self::Translation(reason) => write!(f, "DBT cache capture failed: {reason:?}"),
            Self::Format(message) => write!(f, "DBT cache entry is malformed: {message}"),
            Self::IdentityMismatch => write!(f, "DBT cache identity does not match"),
            Self::SourceChanged => write!(f, "DBT cache guest source bytes changed"),
            Self::TranslationValidation => write!(
                f,
                "DBT cache translation does not match a fresh translation of its verified source"
            ),
            Self::HostPointers => write!(f, "DBT cache entry contains host pointers"),
            Self::StorageBound => write!(f, "DBT cache storage bound exceeded"),
            Self::UnsupportedArchitecture => write!(f, "DBT cache is ARM64 only"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<JitError> for CacheError {
    fn from(value: JitError) -> Self {
        Self::Jit(value)
    }
}

/// Bounds applied to the whole cache directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheLimits {
    pub max_entries: usize,
    pub max_bytes: u64,
}

impl Default for CacheLimits {
    fn default() -> Self {
        // Sized for a real guest boot working set (tens of thousands of
        // translated blocks at roughly 1 KiB per entry), not a toy bound
        // that would evict on nearly every insert and never serve a warm
        // hit for boot code. The bound still caps total disk use.
        Self {
            max_entries: 262_144,
            max_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Identity of all translations in one cache. A change to any field makes old
/// entries unusable without relying on a stale file name or modification time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheIdentity {
    version: u32,
    architecture: [u8; ARCH_LEN],
    translator: [u8; DIGEST_LEN],
    guest: [u8; DIGEST_LEN],
}

fn fixed_bytes(bytes: &[u8]) -> [u8; DIGEST_LEN] {
    let digest = Sha256::digest(bytes);
    let mut out = [0; DIGEST_LEN];
    out.copy_from_slice(&digest);
    out
}

/// One step of the multiply-shift key hash. The key only locates a record:
/// identity, start address and block limit are re-checked from the payload,
/// so a collision costs a rejection, never trust.
#[inline]
fn key_mix(hash: u64, value: u64) -> u64 {
    (hash.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95)
}

fn key_words(bytes: &[u8], mut hash: u64) -> u64 {
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        hash = key_mix(hash, u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        let mut word = [0u8; 8];
        word[..tail.len()].copy_from_slice(tail);
        hash = key_mix(hash, u64::from_le_bytes(word));
    }
    hash
}

impl CacheIdentity {
    /// Bind a cache to the translator configuration and the guest code bytes.
    /// `translator_config` must include the translator revision, block limit
    /// and any feature flags that change emitted code.
    pub fn new(translator_config: &[u8], guest_code: &[u8]) -> Self {
        if !cfg!(target_arch = "aarch64") {
            // The constructor still works on other hosts so tests can check
            // rejection, but every cache operation refuses them.
            return Self {
                version: CACHE_VERSION,
                architecture: [0; ARCH_LEN],
                translator: fixed_bytes(translator_config),
                guest: fixed_bytes(guest_code),
            };
        }
        let mut architecture = [0; ARCH_LEN];
        let target = std::env::consts::ARCH.as_bytes();
        architecture[..target.len()].copy_from_slice(target);
        Self {
            version: CACHE_VERSION,
            architecture,
            translator: fixed_bytes(translator_config),
            guest: fixed_bytes(guest_code),
        }
    }

    fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(MAGIC);
        push_u32(out, self.version);
        out.extend_from_slice(&self.architecture);
        out.extend_from_slice(&self.translator);
        out.extend_from_slice(&self.guest);
    }

    fn read_from(input: &[u8]) -> Result<Self, CacheError> {
        if input.len() != HEADER_LEN {
            return Err(CacheError::Format("header length"));
        }
        if &input[..8] != MAGIC {
            return Err(CacheError::Format("magic"));
        }
        let version = read_u32(&input[8..12])?;
        if version != CACHE_VERSION {
            return Err(CacheError::IdentityMismatch);
        }
        let mut architecture = [0; ARCH_LEN];
        architecture.copy_from_slice(&input[12..28]);
        let mut translator = [0; DIGEST_LEN];
        translator.copy_from_slice(&input[28..60]);
        let mut guest = [0; DIGEST_LEN];
        guest.copy_from_slice(&input[60..92]);
        Ok(Self {
            version,
            architecture,
            translator,
            guest,
        })
    }

    /// Location key for one block. Allocation-free and only a dozen
    /// multiply-xors, because this runs on every lookup, including
    /// remembered misses during boot spin loops.
    fn file_key(&self, start_rip: u64, block_limit: usize) -> u64 {
        let mut hash = key_mix(0, self.version as u64);
        hash = key_words(&self.architecture, hash);
        hash = key_words(&self.translator, hash);
        hash = key_words(&self.guest, hash);
        hash = key_mix(hash, start_rip);
        key_mix(hash, block_limit as u64)
    }

    /// Reject an identity that is not for this host and translator revision.
    fn current(&self) -> Result<(), CacheError> {
        if !cfg!(target_arch = "aarch64") {
            return Err(CacheError::UnsupportedArchitecture);
        }
        let target = std::env::consts::ARCH.as_bytes();
        if self.version != CACHE_VERSION
            || &self.architecture[..target.len()] != target
            || self.architecture[target.len()..]
                .iter()
                .any(|&byte| byte != 0)
            || self.translator != *TRANSLATOR_DIGEST.get_or_init(|| fixed_bytes(TRANSLATOR_ID))
        {
            return Err(CacheError::IdentityMismatch);
        }
        Ok(())
    }
}

/// Native bytes captured from a translation that can safely be restored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedTranslation {
    pub start_rip: u64,
    pub block_limit: usize,
    source: Box<[u8]>,
    native: Box<[u32]>,
    portable: bool,
}

impl CachedTranslation {
    pub(crate) fn new(
        start_rip: u64,
        block_limit: usize,
        source: Box<[u8]>,
        native: Box<[u32]>,
        portable: bool,
    ) -> Self {
        Self {
            start_rip,
            block_limit,
            source,
            native,
            portable,
        }
    }

    /// Guest bytes the translation was made from.
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    pub(crate) fn into_source(self) -> Box<[u8]> {
        self.source
    }

    /// ARM64 instruction words to publish into write-protected executable memory.
    pub fn native(&self) -> &[u32] {
        &self.native
    }

    /// Whether the capture contains no host pointers and no direct links.
    pub fn portable(&self) -> bool {
        self.portable
    }

    /// Check every condition that must hold before publishing cached code.
    pub fn verify(&self, identity: &CacheIdentity, memory: &GuestMemory) -> Result<(), CacheError> {
        identity.current()?;
        if !self.portable {
            return Err(CacheError::HostPointers);
        }
        if self.native.is_empty() || self.native.len() > MAX_NATIVE_WORDS {
            return Err(CacheError::Format("native length"));
        }
        if self.source.is_empty() || self.source.len() > MAX_SOURCE_BYTES {
            return Err(CacheError::Format("source length"));
        }
        if self
            .start_rip
            .checked_add(self.source.len() as u64)
            .is_none()
        {
            return Err(CacheError::Format("source range"));
        }
        // Fast path: one region resolution plus one slice compare for the
        // span when it lies in a single eligible mapping. `None` (split
        // span, sparse/shared backing, short tail) falls back to the
        // per-byte fetch below, preserving its exact selection/faults.
        if let Some(matches) =
            memory.contiguous_code_matches::<MAX_SOURCE_BYTES>(self.start_rip, &self.source)
        {
            return if matches {
                Ok(())
            } else {
                Err(CacheError::SourceChanged)
            };
        }
        for (offset, &byte) in self.source.iter().enumerate() {
            let address = self.start_rip.wrapping_add(offset as u64);
            let current = memory
                .fetch_instruction_byte(address)
                .map_err(|_| CacheError::SourceChanged)?;
            if current != byte {
                return Err(CacheError::SourceChanged);
            }
        }
        Ok(())
    }

    fn encode(&self, identity: &CacheIdentity) -> Result<Vec<u8>, CacheError> {
        if !self.portable {
            return Err(CacheError::HostPointers);
        }
        let mut out = Vec::with_capacity(HEADER_LEN + ENTRY_FIXED_LEN + 1024);
        identity.write_to(&mut out);
        push_u64(&mut out, self.start_rip);
        push_u64(&mut out, self.block_limit as u64);
        push_u32(&mut out, PORTABLE_KIND);
        push_u32(&mut out, self.source.len() as u32);
        push_u32(&mut out, self.native.len() as u32);
        out.extend_from_slice(&fixed_bytes(&self.source));
        let mut native_bytes = Vec::with_capacity(self.native.len() * 4);
        for word in self.native.iter() {
            push_u32(&mut native_bytes, *word);
        }
        out.extend_from_slice(&fixed_bytes(&native_bytes));
        out.extend_from_slice(&self.source);
        out.extend_from_slice(&native_bytes);
        let digest = Sha256::digest(&out);
        out.extend_from_slice(&digest);
        Ok(out)
    }

    fn decode(
        bytes: &[u8],
        wanted: &CacheIdentity,
        wanted_start: u64,
        wanted_limit: usize,
    ) -> Result<Self, CacheError> {
        if bytes.len() < HEADER_LEN + ENTRY_FIXED_LEN + DIGEST_LEN {
            return Err(CacheError::Format("short entry"));
        }
        let split = bytes.len() - DIGEST_LEN;
        let expected = Sha256::digest(&bytes[..split]);
        if expected[..] != bytes[split..] {
            return Err(CacheError::Format("digest"));
        }
        let body = &bytes[..split];
        let identity = CacheIdentity::read_from(&body[..HEADER_LEN])?;
        if &identity != wanted {
            return Err(CacheError::IdentityMismatch);
        }
        let fixed = &body[HEADER_LEN..HEADER_LEN + ENTRY_FIXED_LEN];
        let start_rip = read_u64(&fixed[..8])?;
        let block_limit = read_u64(&fixed[8..16])? as usize;
        // The shard key is a hash, so the address is re-checked here: a
        // colliding record must never be published for another block.
        if start_rip != wanted_start || block_limit != wanted_limit {
            return Err(CacheError::Format("block address"));
        }
        if read_u32(&fixed[16..20])? != PORTABLE_KIND {
            return Err(CacheError::Format("translation kind"));
        }
        let source_len = read_u32(&fixed[20..24])? as usize;
        let native_len = read_u32(&fixed[24..28])? as usize;
        if source_len == 0 || source_len > MAX_SOURCE_BYTES {
            return Err(CacheError::Format("source length"));
        }
        if native_len == 0 || native_len > MAX_NATIVE_WORDS {
            return Err(CacheError::Format("native length"));
        }
        let mut digest = [0; DIGEST_LEN];
        digest.copy_from_slice(&fixed[28..60]);
        let mut native_digest = [0; DIGEST_LEN];
        native_digest.copy_from_slice(&fixed[60..92]);
        let tail = &body[HEADER_LEN + ENTRY_FIXED_LEN..];
        if tail.len() != source_len + native_len * 4 {
            return Err(CacheError::Format("body length"));
        }
        let source = tail[..source_len].to_vec().into_boxed_slice();
        if fixed_bytes(&source) != digest {
            return Err(CacheError::Format("source digest"));
        }
        let mut native_bytes = Vec::with_capacity(native_len * 4);
        native_bytes.extend_from_slice(&tail[source_len..]);
        if fixed_bytes(&native_bytes) != native_digest {
            return Err(CacheError::Format("native digest"));
        }
        let native = native_len
            .checked_mul(4)
            .and_then(|len| tail.get(source_len..source_len + len))
            .ok_or(CacheError::Format("native words"))?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(Self::new(start_rip, block_limit, source, native, true))
    }
}

/// Stable process-local snapshot used by cold/warm benchmarks.
///
/// These are cache-operation counters, not guest timing or host speed. A
/// benchmark harness can record them before and after a run without depending
/// on the private layout of [`PersistentTranslationCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheBenchmarkSnapshot {
    pub writes: u64,
    pub reads: u64,
    pub hits: u64,
    pub rejections: u64,
    pub evictions: u64,
}

/// Diagnostic counters for one cache handle. They are process-local; the
/// files themselves carry no mutable statistics.
#[derive(Debug, Default)]
pub struct CacheStats {
    writes: AtomicU64,
    reads: AtomicU64,
    hits: AtomicU64,
    rejections: AtomicU64,
    evictions: AtomicU64,
}

impl CacheStats {
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    pub fn rejections(&self) -> u64 {
        self.rejections.load(Ordering::Relaxed)
    }
    pub fn evictions(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }

    /// Stable benchmark-facing view of all counters at one instant.
    pub fn snapshot(&self) -> CacheBenchmarkSnapshot {
        CacheBenchmarkSnapshot {
            writes: self.writes(),
            reads: self.reads(),
            hits: self.hits(),
            rejections: self.rejections(),
            evictions: self.evictions(),
        }
    }
}

/// Most entry keys one handle remembers as absent. Reaching it forgets them
/// all, so a guest that probes many addresses cannot grow host memory.
const MAX_REMEMBERED_MISSES: usize = 4096;

/// Records published between durability barriers. Every record is
/// self-verifying (its digest covers the whole payload and a restored
/// translation is re-derived from guest source before publication), so a
/// crash can only leave a torn tail that the next load truncates, never a
/// mistranslated block. Syncing once per batch instead of once per insert
/// removes the journal flush from the cold-translation path; a normal
/// shutdown still syncs the tail (see `Drop`).
const SYNC_BATCH_ENTRIES: u64 = 1024;

/// Where one live record is stored.
#[derive(Clone, Copy, Debug)]
struct Location {
    shard: u16,
    offset: u64,
    len: u32,
    /// Write order, used to choose eviction victims oldest first.
    seq: u64,
}

/// One append-only shard file, kept open so a hit is a positional read with
/// no open or lock. Readers clone the `Arc`; compaction swaps in a fresh one
/// while an in-flight read keeps the old inode alive.
struct Shard {
    file: File,
}

/// Index and accounting of one handle. Rebuilt by scanning the shards, then
/// kept current by this handle's own inserts and invalidations.
struct State {
    index: HashMap<u64, Location>,
    shards: Vec<Arc<Shard>>,
    /// Disk bytes this handle accounted at its last load or rewrite.
    bytes: u64,
    next_seq: u64,
    /// Shards appended to since the last durability barrier.
    dirty: u32,
}

/// A bounded directory of verified ARM64 translations.
///
/// A handle remembers the entry keys it found absent, so a block that misses
/// again costs no file system call. An entry another process publishes later
/// is therefore not seen by this handle; that only costs a translation, never
/// trust, because every hit is still fully verified. Inserting or
/// invalidating a key through this handle forgets it.
pub struct PersistentTranslationCache {
    root: PathBuf,
    limits: CacheLimits,
    stats: CacheStats,
    misses: Mutex<HashSet<u64>>,
    /// `None` until the first operation that needs the index. Loading scans
    /// every shard once and truncates an interrupted tail; inserts by other
    /// handles after that are not indexed here (see the type docs).
    state: Mutex<Option<State>>,
    /// Records appended since the last durability barrier.
    unsynced: AtomicU64,
}

impl PersistentTranslationCache {
    pub fn open(root: impl Into<PathBuf>, limits: CacheLimits) -> Result<Self, CacheError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            limits,
            stats: CacheStats::default(),
            misses: Mutex::new(HashSet::new()),
            state: Mutex::new(None),
            unsynced: AtomicU64::new(0),
        })
    }

    pub fn stats(&self) -> &CacheStats {
        &self.stats
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join(".lock")
    }

    fn shard_path(&self, shard: usize) -> PathBuf {
        self.root.join(format!("shard-{shard:02}.log"))
    }

    fn remembered_miss(&self, key: u64) -> bool {
        self.misses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&key)
    }

    fn remember_miss(&self, key: u64) {
        let mut misses = self
            .misses
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if misses.len() >= MAX_REMEMBERED_MISSES {
            misses.clear();
        }
        misses.insert(key);
    }

    fn forget_miss(&self, key: u64) {
        self.misses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
    }

    /// Load the index on first use. The scan runs under the exclusive lock so
    /// a torn tail from an interrupted append can be truncated safely.
    fn ensure_loaded(&self) -> Result<(), CacheError> {
        if self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let _lock = FileLock::new(&self.lock_path(), true)?;
        self.ensure_loaded_locked()
    }

    /// [`Self::ensure_loaded`] for a caller that already holds the lock.
    fn ensure_loaded_locked(&self) -> Result<(), CacheError> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.is_some() {
            return Ok(());
        }
        *state = Some(self.load()?);
        Ok(())
    }

    /// Scan every shard, building the index and truncating an invalid tail.
    fn load(&self) -> Result<State, CacheError> {
        let mut index: HashMap<u64, Location> = HashMap::new();
        let mut shards = Vec::with_capacity(SHARD_COUNT);
        let mut bytes = 0u64;
        let mut next_seq = 1u64;
        for shard in 0..SHARD_COUNT {
            let path = self.shard_path(shard);
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&path)?;
            let file_len = file.metadata()?.len();
            let mut valid = 0u64;
            {
                let mut reader = BufReader::with_capacity(256 * 1024, &file);
                reader.seek(SeekFrom::Start(0))?;
                loop {
                    let mut header = [0u8; RECORD_HEADER_LEN];
                    match reader.read_exact(&mut header) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                        Err(error) => return Err(error.into()),
                    }
                    let key = u64::from_le_bytes(header[4..12].try_into().unwrap());
                    let seq = u64::from_le_bytes(header[12..20].try_into().unwrap());
                    let len = u32::from_le_bytes(header[20..24].try_into().unwrap());
                    let magic = u32::from_le_bytes(header[..4].try_into().unwrap());
                    if magic != RECORD_MAGIC
                        || len as usize > MAX_PAYLOAD_BYTES
                        || valid + RECORD_HEADER_LEN as u64 + len as u64 > file_len
                    {
                        // An interrupted append: everything from here on is
                        // incomplete and no index entry points into it.
                        break;
                    }
                    valid += RECORD_HEADER_LEN as u64 + len as u64;
                    next_seq = next_seq.max(seq.saturating_add(1));
                    if len == 0 {
                        if index.get(&key).is_none_or(|existing| existing.seq <= seq) {
                            index.remove(&key);
                        }
                    } else {
                        let offset = valid - len as u64;
                        if index.get(&key).is_none_or(|existing| existing.seq <= seq) {
                            index.insert(
                                key,
                                Location {
                                    shard: shard as u16,
                                    offset,
                                    len,
                                    seq,
                                },
                            );
                        }
                    }
                    reader.seek_relative(len as i64)?;
                }
            }
            if valid < file_len {
                file.set_len(valid)?;
            }
            bytes = bytes.saturating_add(valid);
            shards.push(Arc::new(Shard { file }));
        }
        Ok(State {
            index,
            shards,
            bytes,
            next_seq,
            dirty: 0,
        })
    }

    /// Store or replace one entry. Records append to a shard; when the bounds
    /// are reached the live records are rewritten without the oldest ones.
    pub fn insert(
        &self,
        identity: &CacheIdentity,
        translation: &CachedTranslation,
    ) -> Result<(), CacheError> {
        identity.current()?;
        let payload = translation.encode(identity)?;
        let record_len = (RECORD_HEADER_LEN + payload.len()) as u64;
        if payload.len() > MAX_PAYLOAD_BYTES || self.limits.max_entries == 0 {
            return Err(CacheError::StorageBound);
        }
        if record_len > self.limits.max_bytes {
            return Err(CacheError::StorageBound);
        }
        let key = identity.file_key(translation.start_rip, translation.block_limit);
        let _lock = FileLock::new(&self.lock_path(), true)?;
        self.ensure_loaded_locked()?;
        self.forget_miss(key);
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let state = guard.as_mut().expect("loaded under the lock");
        let replacing = state.index.contains_key(&key);
        if state.index.len() + usize::from(!replacing) > self.limits.max_entries
            || state.bytes.saturating_add(record_len) > self.limits.max_bytes
        {
            let evicted = self.compact(state, record_len, usize::from(!replacing))?;
            self.stats
                .evictions
                .fetch_add(evicted as u64, Ordering::Relaxed);
            self.unsynced.store(0, Ordering::Relaxed);
        }
        let shard = (key as usize) % SHARD_COUNT;
        let seq = state.next_seq;
        state.next_seq += 1;
        // The real end of the file, not an accounted length: another handle
        // may have appended since this one loaded.
        let offset = state.shards[shard].file.metadata()?.len();
        let mut record = Vec::with_capacity(RECORD_HEADER_LEN + payload.len());
        record.extend_from_slice(&record_header(key, seq, payload.len() as u32));
        record.extend_from_slice(&payload);
        let mut shard_file = &state.shards[shard].file;
        shard_file.write_all(&record)?;
        state.bytes = state.bytes.saturating_add(record.len() as u64);
        state.dirty |= 1 << shard;
        state.index.insert(
            key,
            Location {
                shard: shard as u16,
                offset: offset + RECORD_HEADER_LEN as u64,
                len: payload.len() as u32,
                seq,
            },
        );
        drop(guard);
        if self.unsynced.fetch_add(1, Ordering::Relaxed) + 1 >= SYNC_BATCH_ENTRIES {
            self.sync_pending()?;
        }
        self.stats.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Flush appended records and the directory entries that publish them.
    /// The record digest makes a partially durable file detectable, so a
    /// failed or skipped sync can cost a retranslation but never trust.
    fn sync_pending(&self) -> Result<(), CacheError> {
        if self.unsynced.swap(0, Ordering::Relaxed) == 0 {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(state) = guard.as_mut() {
            for (shard, file) in state.shards.iter().enumerate() {
                if state.dirty & (1 << shard) != 0 {
                    file.file.sync_all()?;
                }
            }
            state.dirty = 0;
        }
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    /// Read and fully verify one entry. Missing entries return `None`; a
    /// present but stale or damaged record is a rejection, not a silent miss.
    pub fn lookup(
        &self,
        identity: &CacheIdentity,
        start_rip: u64,
        block_limit: usize,
        memory: &GuestMemory,
    ) -> Result<Option<CachedTranslation>, CacheError> {
        if let Err(error) = identity.current() {
            self.stats.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(error);
        }
        let key = identity.file_key(start_rip, block_limit);
        self.stats.reads.fetch_add(1, Ordering::Relaxed);
        if self.remembered_miss(key) {
            return Ok(None);
        }
        self.ensure_loaded()?;
        let (shard, location) = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let state = state.as_ref().expect("loaded above");
            match state.index.get(&key) {
                Some(location) => (
                    Arc::clone(&state.shards[location.shard as usize]),
                    *location,
                ),
                None => {
                    drop(state);
                    self.remember_miss(key);
                    return Ok(None);
                }
            }
        };
        let mut bytes = vec![0u8; location.len as usize];
        shard.file.read_at(&mut bytes, location.offset)?;
        let translation = match CachedTranslation::decode(&bytes, identity, start_rip, block_limit)
        {
            Ok(translation) => translation,
            Err(error) => {
                self.stats.rejections.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        if let Err(error) = translation.verify(identity, memory) {
            self.stats.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(error);
        }
        self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Ok(Some(translation))
    }

    /// Record a rejection discovered after `lookup` counted an apparent hit.
    /// Translation validation happens in the engine because it needs the
    /// emitter; the cache counters must still report the true outcome.
    pub(crate) fn record_validation_rejection(&self) {
        self.stats.rejections.fetch_add(1, Ordering::Relaxed);
        self.stats.hits.fetch_sub(1, Ordering::Relaxed);
    }

    /// Remove one stale entry explicitly, for example after modified code.
    pub fn invalidate(
        &self,
        identity: &CacheIdentity,
        start_rip: u64,
        block_limit: usize,
    ) -> Result<(), CacheError> {
        identity.current()?;
        let key = identity.file_key(start_rip, block_limit);
        let _lock = FileLock::new(&self.lock_path(), true)?;
        self.ensure_loaded_locked()?;
        self.forget_miss(key);
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let state = guard.as_mut().expect("loaded under the lock");
        if state.index.remove(&key).is_none() {
            return Ok(());
        }
        // Tombstone: a later load must not resurrect the record. The bytes
        // stay until the next compaction rewrite.
        let shard = (key as usize) % SHARD_COUNT;
        let seq = state.next_seq;
        state.next_seq += 1;
        let mut shard_file = &state.shards[shard].file;
        shard_file.write_all(&record_header(key, seq, 0))?;
        state.bytes = state.bytes.saturating_add(RECORD_HEADER_LEN as u64);
        state.dirty |= 1 << shard;
        drop(guard);
        self.unsynced.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Test-only: the stored payload of one key, for tamper tests.
    #[cfg(test)]
    pub(crate) fn test_entry_payload(
        &self,
        identity: &CacheIdentity,
        start_rip: u64,
        block_limit: usize,
    ) -> Option<Vec<u8>> {
        self.ensure_loaded().unwrap();
        let key = identity.file_key(start_rip, block_limit);
        let (file, location) = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let state = state.as_ref().unwrap();
            let location = *state.index.get(&key)?;
            (Arc::clone(&state.shards[location.shard as usize]), location)
        };
        let mut bytes = vec![0u8; location.len as usize];
        file.file.read_at(&mut bytes, location.offset).unwrap();
        Some(bytes)
    }

    /// Test-only: overwrite a stored payload in place, keeping its length.
    #[cfg(test)]
    pub(crate) fn test_overwrite_entry_payload(
        &self,
        identity: &CacheIdentity,
        start_rip: u64,
        block_limit: usize,
        payload: &[u8],
    ) -> bool {
        let _lock = FileLock::new(&self.lock_path(), true).unwrap();
        self.ensure_loaded_locked().unwrap();
        let key = identity.file_key(start_rip, block_limit);
        let location = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            match state.as_ref().unwrap().index.get(&key) {
                Some(location) => *location,
                None => return false,
            }
        };
        if location.len as usize != payload.len() {
            return false;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shard_path(location.shard as usize))
            .unwrap();
        file.write_at(payload, location.offset).unwrap();
        true
    }

    /// Test-only: the stored payload with the highest write sequence.
    #[cfg(test)]
    pub(crate) fn test_last_entry_payload(&self) -> Option<Vec<u8>> {
        self.ensure_loaded().unwrap();
        let (file, location) = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let state = state.as_ref().unwrap();
            let (_, location) = state
                .index
                .iter()
                .max_by_key(|(_, location)| location.seq)?;
            (
                Arc::clone(&state.shards[location.shard as usize]),
                *location,
            )
        };
        let mut bytes = vec![0u8; location.len as usize];
        file.file.read_at(&mut bytes, location.offset).unwrap();
        Some(bytes)
    }

    /// Test-only: overwrite the newest stored payload in place.
    #[cfg(test)]
    pub(crate) fn test_overwrite_last_entry_payload(&self, payload: &[u8]) -> bool {
        let _lock = FileLock::new(&self.lock_path(), true).unwrap();
        self.ensure_loaded_locked().unwrap();
        let location = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            match state
                .as_ref()
                .unwrap()
                .index
                .values()
                .max_by_key(|location| location.seq)
            {
                Some(location) => *location,
                None => return false,
            }
        };
        if location.len as usize != payload.len() {
            return false;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shard_path(location.shard as usize))
            .unwrap();
        file.write_at(payload, location.offset).unwrap();
        true
    }

    /// Test-only: number of live records the index holds.
    #[cfg(test)]
    fn live_entries(&self) -> usize {
        self.ensure_loaded().unwrap();
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .unwrap()
            .index
            .len()
    }
}

impl PersistentTranslationCache {
    /// Rewrite the live records of `state`, dropping the oldest until
    /// `extra_entries` more records of `extra_bytes` fit. Dead records and
    /// tombstones disappear. Returns how many live records were evicted.
    fn compact(
        &self,
        state: &mut State,
        extra_bytes: u64,
        extra_entries: usize,
    ) -> Result<usize, CacheError> {
        let mut live: Vec<(u64, Location)> = state.index.iter().map(|(k, l)| (*k, *l)).collect();
        live.sort_by(|a, b| a.1.seq.cmp(&b.1.seq).then_with(|| a.0.cmp(&b.0)));
        let mut keep_from = 0usize;
        while live.len() - keep_from + extra_entries > self.limits.max_entries {
            keep_from += 1;
        }
        let mut bytes: u64 = live[keep_from..]
            .iter()
            .map(|(_, location)| (RECORD_HEADER_LEN + location.len as usize) as u64)
            .sum();
        while keep_from < live.len() && bytes + extra_bytes > self.limits.max_bytes {
            bytes -= (RECORD_HEADER_LEN + live[keep_from].1.len as usize) as u64;
            keep_from += 1;
        }
        if live.len() - keep_from + extra_entries > self.limits.max_entries
            || bytes + extra_bytes > self.limits.max_bytes
        {
            return Err(CacheError::StorageBound);
        }
        let next_seq = state.next_seq;
        let evicted = keep_from;
        let mut per_shard: Vec<Vec<(u64, Location)>> =
            (0..SHARD_COUNT).map(|_| Vec::new()).collect();
        for (key, location) in &live[keep_from..] {
            per_shard[*key as usize % SHARD_COUNT].push((*key, *location));
        }
        let mut index = HashMap::with_capacity(live.len() - keep_from);
        let mut shards = Vec::with_capacity(SHARD_COUNT);
        let mut total = 0u64;
        for (shard, records) in per_shard.iter().enumerate() {
            let target = self.shard_path(shard);
            let temporary = self.root.join(format!(".tmp-shard-{shard:02}"));
            let mut file = File::create(&temporary)?;
            let mut length = 0u64;
            for (key, location) in records {
                let mut payload = vec![0u8; location.len as usize];
                state.shards[location.shard as usize]
                    .file
                    .read_at(&mut payload, location.offset)?;
                file.write_all(&record_header(*key, location.seq, location.len))?;
                file.write_all(&payload)?;
                index.insert(
                    *key,
                    Location {
                        shard: shard as u16,
                        offset: length + RECORD_HEADER_LEN as u64,
                        len: location.len,
                        seq: location.seq,
                    },
                );
                length += RECORD_HEADER_LEN as u64 + location.len as u64;
            }
            file.sync_all()?;
            fs::rename(&temporary, &target)?;
            let file = OpenOptions::new().read(true).append(true).open(&target)?;
            shards.push(Arc::new(Shard { file }));
            total = total.saturating_add(length);
        }
        File::open(&self.root)?.sync_all()?;
        *state = State {
            index,
            shards,
            bytes: total,
            next_seq,
            dirty: 0,
        };
        Ok(evicted)
    }
}

fn record_header(key: u64, seq: u64, len: u32) -> [u8; RECORD_HEADER_LEN] {
    let mut header = [0u8; RECORD_HEADER_LEN];
    header[..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
    header[4..12].copy_from_slice(&key.to_le_bytes());
    header[12..20].copy_from_slice(&seq.to_le_bytes());
    header[20..24].copy_from_slice(&len.to_le_bytes());
    header
}

impl Drop for PersistentTranslationCache {
    fn drop(&mut self) {
        // Flush the tail of the last durability batch; a failure here can
        // only cost a retranslation on the next run, so it is not
        // propagated from a destructor.
        let _ = self.sync_pending();
    }
}

/// Advisory cross-process lock. Every cache mutation and every index load
/// takes it; stale or corrupt records are rejected by content, never by lock
/// state. A warm hit reads an already indexed record without it.
struct FileLock(File);

impl FileLock {
    fn new(path: &Path, exclusive: bool) -> Result<Self, CacheError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        let operation = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        let result = unsafe { libc::flock(file.as_raw_fd(), operation) };
        if result != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn read_u32(bytes: &[u8]) -> Result<u32, CacheError> {
    let bytes: [u8; 4] = bytes
        .get(..4)
        .and_then(|value| value.try_into().ok())
        .ok_or(CacheError::Format("u32"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(bytes: &[u8]) -> Result<u64, CacheError> {
    let bytes: [u8; 8] = bytes
        .get(..8)
        .and_then(|value| value.try_into().ok())
        .ok_or(CacheError::Format("u64"))?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
pub(crate) fn tamper_native_with_valid_digests(bytes: &mut [u8]) {
    let split = bytes.len() - DIGEST_LEN;
    let source_len = read_u32(&bytes[HEADER_LEN + 20..HEADER_LEN + 24]).unwrap() as usize;
    let native_len = read_u32(&bytes[HEADER_LEN + 24..HEADER_LEN + 28]).unwrap() as usize;
    assert!(native_len > 0);
    let native_start = HEADER_LEN + ENTRY_FIXED_LEN + source_len;
    let native_end = native_start + native_len * 4;
    let word_start = native_end - 4;
    let old = u32::from_le_bytes(bytes[word_start..native_end].try_into().unwrap());
    bytes[word_start..native_end].copy_from_slice(&(old ^ 1).to_le_bytes());
    let native_digest = fixed_bytes(&bytes[native_start..native_end]);
    bytes[HEADER_LEN + 60..HEADER_LEN + 92].copy_from_slice(&native_digest);
    let file_digest = Sha256::digest(&bytes[..split]);
    bytes[split..].copy_from_slice(&file_digest);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("xenora-dbt-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path
    }

    fn identity() -> CacheIdentity {
        default_identity(b"guest code")
    }

    #[test]
    fn round_trip_and_source_change_rejection() {
        let path = root("round-trip");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let identity = identity();
        let translation = CachedTranslation::new(
            0x1000,
            16,
            vec![0xB8, 1, 0, 0, 0].into(),
            vec![0xD503_201F, 0xD65F_03C0].into(),
            true,
        );
        cache.insert(&identity, &translation).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x1000,
                5,
                crate::memory::MemoryPermissions::READ_WRITE_EXECUTE,
                &[0xB8, 1, 0, 0, 0],
            )
            .unwrap();
        let restored = cache
            .lookup(&identity, 0x1000, 16, &memory)
            .unwrap()
            .unwrap();
        assert_eq!(restored, translation);
        assert_eq!(
            cache.stats().snapshot(),
            CacheBenchmarkSnapshot {
                writes: 1,
                reads: 1,
                hits: 1,
                rejections: 0,
                evictions: 0,
            }
        );

        memory.write_bytes(0x1000, &[0x90, 1, 0, 0, 0]).unwrap();
        assert!(matches!(
            cache.lookup(&identity, 0x1000, 16, &memory),
            Err(CacheError::SourceChanged)
        ));
        fs::remove_dir_all(path).unwrap();
    }

    fn nop_translation(start_rip: u64) -> CachedTranslation {
        CachedTranslation::new(
            start_rip,
            16,
            vec![0x90].into(),
            vec![0xD503_201F].into(),
            true,
        )
    }

    fn nop_memory(start_rip: u64) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                start_rip,
                1,
                crate::memory::MemoryPermissions::READ_EXECUTE,
                &[0x90],
            )
            .unwrap();
        memory
    }

    #[test]
    fn a_miss_is_remembered_until_this_handle_inserts_the_key() {
        let path = root("remembered-miss");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let identity = identity();
        let memory = nop_memory(0x3000);
        for _ in 0..3 {
            assert!(
                cache
                    .lookup(&identity, 0x3000, 16, &memory)
                    .unwrap()
                    .is_none()
            );
        }
        // Another handle publishes the entry; this one keeps its miss, which
        // costs a translation but never trust.
        let other = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        other.insert(&identity, &nop_translation(0x3000)).unwrap();
        assert!(
            cache
                .lookup(&identity, 0x3000, 16, &memory)
                .unwrap()
                .is_none()
        );
        // A fresh handle sees the published entry, fully verified.
        let fresh = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        assert_eq!(
            fresh.lookup(&identity, 0x3000, 16, &memory).unwrap(),
            Some(nop_translation(0x3000))
        );
        // Inserting through the handle that missed forgets the miss.
        cache.insert(&identity, &nop_translation(0x3000)).unwrap();
        assert_eq!(
            cache.lookup(&identity, 0x3000, 16, &memory).unwrap(),
            Some(nop_translation(0x3000))
        );
        // Every lookup is a read, remembered misses included.
        assert_eq!(
            cache.stats().snapshot(),
            CacheBenchmarkSnapshot {
                writes: 1,
                reads: 5,
                hits: 1,
                rejections: 0,
                evictions: 0,
            }
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_present_damaged_entry_is_still_rejected_on_every_lookup() {
        let path = root("damaged-not-remembered");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let identity = identity();
        let memory = nop_memory(0x4000);
        cache.insert(&identity, &nop_translation(0x4000)).unwrap();
        let mut bytes = cache
            .test_entry_payload(&identity, 0x4000, 16)
            .expect("stored");
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert!(cache.test_overwrite_entry_payload(&identity, 0x4000, 16, &bytes));
        for _ in 0..2 {
            assert!(matches!(
                cache.lookup(&identity, 0x4000, 16, &memory),
                Err(CacheError::Format(_))
            ));
        }
        assert_eq!(cache.stats().rejections(), 2);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn invalidation_forgets_a_miss_and_the_remembered_set_is_bounded() {
        let path = root("bounded-misses");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let identity = identity();
        let memory = GuestMemory::new();
        for start in 0..(MAX_REMEMBERED_MISSES as u64 + 10) {
            assert!(
                cache
                    .lookup(&identity, start, 16, &memory)
                    .unwrap()
                    .is_none()
            );
        }
        let remembered = cache
            .misses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        assert!(
            (1..=MAX_REMEMBERED_MISSES).contains(&remembered),
            "{remembered}"
        );

        let key = identity.file_key(0x5000, 16);
        assert!(
            cache
                .lookup(&identity, 0x5000, 16, &memory)
                .unwrap()
                .is_none()
        );
        assert!(cache.remembered_miss(key));
        cache.invalidate(&identity, 0x5000, 16).unwrap();
        assert!(!cache.remembered_miss(key));
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn corrupt_and_identity_mismatched_entries_are_rejected() {
        let path = root("corrupt");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let identity = identity();
        let translation = CachedTranslation::new(
            0x2000,
            16,
            vec![0x90].into(),
            vec![0xD503_201F].into(),
            true,
        );
        cache.insert(&identity, &translation).unwrap();
        // A different identity looks under a different key and misses; the
        // payload check still refuses a record presented under the wrong one.
        let other = default_identity(b"other guest code");
        assert!(
            cache
                .lookup(&other, 0x2000, 16, &GuestMemory::new())
                .unwrap()
                .is_none()
        );
        let stored = cache.test_entry_payload(&identity, 0x2000, 16).unwrap();
        assert!(matches!(
            CachedTranslation::decode(&stored, &other, 0x2000, 16),
            Err(CacheError::IdentityMismatch)
        ));
        assert!(matches!(
            CachedTranslation::decode(&stored, &identity, 0x2001, 16),
            Err(CacheError::Format("block address"))
        ));
        let stale_translator = CacheIdentity::new(b"translator-v0", b"guest code");
        assert!(matches!(
            cache.lookup(&stale_translator, 0x2000, 16, &GuestMemory::new()),
            Err(CacheError::IdentityMismatch)
        ));
        assert_eq!(
            CacheIdentity::read_from(&identity_bytes(&identity)).unwrap(),
            identity
        );

        let mut bytes = stored;
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert!(cache.test_overwrite_entry_payload(&identity, 0x2000, 16, &bytes));
        assert!(matches!(
            cache.lookup(&identity, 0x2000, 16, &GuestMemory::new()),
            Err(CacheError::Format(_))
        ));
        assert_eq!(cache.stats().rejections(), 2);
        fs::remove_dir_all(path).unwrap();
    }

    fn identity_bytes(identity: &CacheIdentity) -> Vec<u8> {
        let mut bytes = Vec::new();
        identity.write_to(&mut bytes);
        bytes
    }

    #[test]
    fn host_pointer_entries_are_never_written() {
        let path = root("host-pointers");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let translation = CachedTranslation::new(
            0x3000,
            16,
            vec![0x90].into(),
            vec![0xD503_201F].into(),
            false,
        );
        assert!(matches!(
            cache.insert(&identity(), &translation),
            Err(CacheError::HostPointers)
        ));
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn bounded_storage_evicts_old_entries() {
        let path = root("bounds");
        let limits = CacheLimits {
            max_entries: 2,
            max_bytes: u64::MAX,
        };
        let cache = PersistentTranslationCache::open(&path, limits).unwrap();
        let identity = identity();
        for start in [0x1000, 0x2000, 0x3000] {
            let translation = CachedTranslation::new(
                start,
                16,
                vec![0x90].into(),
                vec![0xD503_201F].into(),
                true,
            );
            cache.insert(&identity, &translation).unwrap();
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(
                    start,
                    1,
                    crate::memory::MemoryPermissions::READ_EXECUTE,
                    &[0x90],
                )
                .unwrap();
            let _ = cache.lookup(&identity, start, 16, &memory);
        }
        assert_eq!(cache.stats().evictions(), 1);
        assert_eq!(cache.live_entries(), 2);
        // The oldest block is gone from disk; the newest remains readable.
        assert!(
            cache
                .lookup(&identity, 0x1000, 16, &nop_memory(0x1000))
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .lookup(&identity, 0x3000, 16, &nop_memory(0x3000))
                .unwrap()
                .is_some()
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn replacing_the_only_entry_at_the_limit_evicts_nothing() {
        let path = root("replace-at-limit");
        let limits = CacheLimits {
            max_entries: 1,
            max_bytes: u64::MAX,
        };
        let cache = PersistentTranslationCache::open(&path, limits).unwrap();
        let identity = identity();
        cache.insert(&identity, &nop_translation(0x1000)).unwrap();
        cache.insert(&identity, &nop_translation(0x1000)).unwrap();
        assert_eq!(cache.stats().evictions(), 0);
        assert_eq!(
            cache
                .lookup(&identity, 0x1000, 16, &nop_memory(0x1000))
                .unwrap(),
            Some(nop_translation(0x1000))
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn interrupted_tail_is_truncated_before_a_new_write() {
        let path = root("recovery");
        {
            let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
            cache.insert(&identity(), &nop_translation(0x4000)).unwrap();
        }
        // Simulate a crash in the middle of an append: a partial header
        // after the last complete record.
        let shard = path.join("shard-00.log");
        let intact = fs::metadata(&shard).unwrap().len();
        let mut file = OpenOptions::new().append(true).open(&shard).unwrap();
        file.write_all(&[0x58, 0x44, 0x42]).unwrap();
        drop(file);
        // The next handle truncates the incomplete tail at load.
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let translation = CachedTranslation::new(
            0x5000,
            16,
            vec![0x90].into(),
            vec![0xD503_201F].into(),
            true,
        );
        cache.insert(&identity(), &translation).unwrap();
        assert_eq!(fs::metadata(&shard).unwrap().len(), intact);
        assert_eq!(
            cache
                .lookup(&identity(), 0x4000, 16, &nop_memory(0x4000))
                .unwrap(),
            Some(nop_translation(0x4000))
        );
        assert_eq!(cache.stats().writes(), 1);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn invalidated_entries_do_not_return_after_a_reload() {
        let path = root("invalidate-reload");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        let identity = identity();
        cache.insert(&identity, &nop_translation(0x6000)).unwrap();
        cache.invalidate(&identity, 0x6000, 16).unwrap();
        let reloaded = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        assert!(
            reloaded
                .lookup(&identity, 0x6000, 16, &nop_memory(0x6000))
                .unwrap()
                .is_none()
        );
        // A later insert for the same key is newer than the tombstone.
        reloaded
            .insert(&identity, &nop_translation(0x6000))
            .unwrap();
        let again = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        assert_eq!(
            again
                .lookup(&identity, 0x6000, 16, &nop_memory(0x6000))
                .unwrap(),
            Some(nop_translation(0x6000))
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn concurrent_handles_share_one_bounded_directory() {
        use std::sync::Arc;
        use std::thread;

        let path = root("concurrent");
        let cache = Arc::new(
            PersistentTranslationCache::open(
                &path,
                CacheLimits {
                    max_entries: 8,
                    max_bytes: u64::MAX,
                },
            )
            .unwrap(),
        );
        let identity = Arc::new(identity());
        let mut workers = Vec::new();
        for index in 0..4_u64 {
            let cache = Arc::clone(&cache);
            let identity = Arc::clone(&identity);
            workers.push(thread::spawn(move || {
                let start = 0x5000 + index * 0x100;
                let translation = CachedTranslation::new(
                    start,
                    16,
                    vec![0x90].into(),
                    vec![0xD503_201F].into(),
                    true,
                );
                cache.insert(&identity, &translation).unwrap();
                let mut memory = GuestMemory::new();
                memory
                    .map_region_with_data(
                        start,
                        1,
                        crate::memory::MemoryPermissions::READ_EXECUTE,
                        &[0x90],
                    )
                    .unwrap();
                let restored = cache
                    .lookup(&identity, start, 16, &memory)
                    .unwrap()
                    .unwrap();
                assert_eq!(restored, translation);
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(cache.stats().hits(), 4);
        assert_eq!(cache.live_entries(), 4);
        fs::remove_dir_all(path).unwrap();
    }
}
