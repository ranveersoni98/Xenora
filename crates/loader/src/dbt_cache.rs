// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded, versioned on-disk translations for the native ARM64 DBT.
//!
//! An entry is trusted only when its header version, architecture and
//! translator identity match, its SHA-256 digest covers every byte, its source
//! bytes still match the guest bytes at the same address, and the capture
//! recorded no host pointer in the emitted machine code. Before publication the
//! caller must also re-derive the ARM64 words from the current guest source and
//! compare them with the stored words, so an attacker who rewrites the digest
//! cannot execute an altered translation. The cache never translates a failure
//! into a silent fallback: a rejected entry is an error the caller must handle.

use crate::cpu::ExitReason;
use crate::jit::JitError;
use crate::memory::GuestMemory;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// On-disk format revision. Any incompatible layout change must increment it.
pub const CACHE_VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"XDBTCCH1";
const ARCH_LEN: usize = 16;
const DIGEST_LEN: usize = 32;
const HEADER_LEN: usize = 8 + 4 + ARCH_LEN + DIGEST_LEN + DIGEST_LEN;
/// Only translations proven free of host pointers by the emitter may carry
/// this kind. A file with any other kind is rejected before its code is read.
const PORTABLE_KIND: u32 = 1;
const ENTRY_FIXED_LEN: usize = 8 + 8 + 4 + 4 + 4 + DIGEST_LEN + DIGEST_LEN;
const MAX_SOURCE_BYTES: usize = 16 * 1024;
pub const MAX_NATIVE_WORDS: usize = 16 * 1024;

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
        // translated blocks at roughly 1 KiB per entry), not the toy
        // 64-entry/8 MiB bound this replaced: at 64 entries the cache
        // evicted on nearly every insert and could never serve a warm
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

    fn file_key(&self, start_rip: u64, block_limit: usize) -> u64 {
        // Allocation-free equivalent of hashing `write_to` plus the two
        // trailing words, in the same field order: this runs on every
        // lookup, including remembered misses during boot spin loops.
        let mut hasher = Sha256::new();
        hasher.update(MAGIC);
        hasher.update(self.version.to_le_bytes());
        hasher.update(self.architecture);
        hasher.update(self.translator);
        hasher.update(self.guest);
        hasher.update(start_rip.to_le_bytes());
        hasher.update((block_limit as u64).to_le_bytes());
        let digest = hasher.finalize();
        u64::from_le_bytes(digest[..8].try_into().unwrap())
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

    fn decode(bytes: &[u8], wanted: &CacheIdentity) -> Result<Self, CacheError> {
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

/// Entries published between durability barriers. Every entry is
/// self-verifying (its digest covers the whole file and a restored
/// translation is re-derived from guest source before publication), so a
/// crash can only leave a torn entry that is rejected on read, never a
/// mistranslated block. Syncing the file and directory once per batch
/// instead of once per insert removes the per-entry journal flush from the
/// cold-translation path; a normal shutdown still syncs the tail (see
/// `Drop`).
const SYNC_BATCH_ENTRIES: u64 = 128;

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
    /// `(entries, bytes)` from this handle's last full directory scan,
    /// updated by every insert/invalidate through this handle. `None`
    /// until the first insert scans once. Inserts by *other* handles
    /// are seen at that scan or when this handle next needs eviction
    /// room, so concurrent writers can overshoot the bound between
    /// scans; a single guest process is the intended writer.
    stored: Mutex<Option<(usize, u64)>>,
    /// Entries renamed into place since the last durability barrier.
    unsynced: AtomicU64,
    /// Final path of the most recent insert, synced when the next
    /// barrier runs (including at shutdown).
    last_written: Mutex<Option<PathBuf>>,
}

impl PersistentTranslationCache {
    pub fn open(root: impl Into<PathBuf>, limits: CacheLimits) -> Result<Self, CacheError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            limits,
            stats: CacheStats::default(),
            misses: Mutex::default(),
            stored: Mutex::default(),
            unsynced: AtomicU64::new(0),
            last_written: Mutex::default(),
        })
    }

    pub fn stats(&self) -> &CacheStats {
        &self.stats
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join(".lock")
    }

    fn entry_path(&self, key: u64) -> PathBuf {
        self.root.join(format!("{key:016x}.bin"))
    }

    fn remembered_miss(&self, key: u64) -> bool {
        self.misses.lock().is_ok_and(|misses| misses.contains(&key))
    }

    fn remember_miss(&self, key: u64) {
        if let Ok(mut misses) = self.misses.lock() {
            if misses.len() >= MAX_REMEMBERED_MISSES {
                misses.clear();
            }
            misses.insert(key);
        }
    }

    fn forget_miss(&self, key: u64) {
        if let Ok(mut misses) = self.misses.lock() {
            misses.remove(&key);
        }
    }

    fn stored_totals(&self) -> Option<(usize, u64)> {
        self.stored.lock().ok().and_then(|stored| *stored)
    }

    fn set_stored(&self, totals: (usize, u64)) {
        if let Ok(mut stored) = self.stored.lock() {
            *stored = Some(totals);
        }
    }

    /// One full directory count. Called on a handle's first insert and
    /// again only when eviction room is actually needed, instead of on
    /// every insert (which made publishing N blocks cost N directory
    /// scans, i.e. quadratic in the cache size).
    fn scan_stored(&self, exclude: Option<&Path>) -> Result<(usize, u64), CacheError> {
        let mut entries = 0usize;
        let mut total = 0u64;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if exclude.is_some_and(|excluded| path == excluded) {
                continue;
            }
            if !path.extension().is_some_and(|extension| extension == "bin") {
                continue;
            }
            entries += 1;
            total = total.saturating_add(entry.metadata()?.len());
        }
        Ok((entries, total))
    }

    /// Store or replace one entry atomically. A partially written temporary
    /// file from an interrupted earlier run is removed while holding the
    /// lock on this handle's first insert; later inserts reuse the same
    /// temp name after a failed write (the writes counter only advances
    /// on success), so a failed temp is truncated by the next attempt.
    pub fn insert(
        &self,
        identity: &CacheIdentity,
        translation: &CachedTranslation,
    ) -> Result<(), CacheError> {
        identity.current()?;
        let bytes = translation.encode(identity)?;
        let incoming = bytes.len() as u64;
        if incoming > self.limits.max_bytes || self.limits.max_entries == 0 {
            return Err(CacheError::StorageBound);
        }
        let key = identity.file_key(translation.start_rip, translation.block_limit);
        let final_path = self.entry_path(key);
        let _lock = FileLock::new(&self.lock_path(), true)?;
        if self.stored_totals().is_none() {
            self.recover_temporaries()?;
            let scanned = self.scan_stored(None)?;
            self.set_stored(scanned);
        }
        self.forget_miss(key);
        // Totals excluding the entry being replaced, so replacing an
        // entry at the limit does not evict an unrelated one.
        let existing = fs::metadata(&final_path).ok();
        let (mut base_entries, mut base_bytes) = match (self.stored_totals(), &existing) {
            (Some((entries, total)), Some(meta)) => {
                (entries.saturating_sub(1), total.saturating_sub(meta.len()))
            }
            (Some(totals), None) => totals,
            // Unreachable: totals were just initialized above. Treat an
            // unreadable counter lock as an empty base and let the
            // eviction scan below re-derive accurate totals.
            (None, _) => (0, 0),
        };
        if base_entries.saturating_add(1) > self.limits.max_entries
            || base_bytes.saturating_add(incoming) > self.limits.max_bytes
        {
            // Eviction is the only remaining full scan: re-derive totals
            // excluding the replaced entry, then remove oldest-written
            // entries first (file mtime, name as tiebreak). This replaces
            // the previous name-ordered eviction, which was effectively
            // random by content hash. Reads do not refresh mtimes, so
            // this is FIFO by write time, not true LRU.
            let scanned = self.scan_stored(Some(&final_path))?;
            base_entries = scanned.0;
            base_bytes = scanned.1;
            let mut candidates: Vec<(SystemTime, String, u64, PathBuf)> = Vec::new();
            for entry in fs::read_dir(&self.root)? {
                let entry = entry?;
                let path = entry.path();
                if path == final_path {
                    continue;
                }
                if !path.extension().is_some_and(|extension| extension == "bin") {
                    continue;
                }
                let metadata = entry.metadata()?;
                candidates.push((
                    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    entry.file_name().to_string_lossy().into_owned(),
                    metadata.len(),
                    path,
                ));
            }
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut candidates = candidates.into_iter();
            while base_entries.saturating_add(1) > self.limits.max_entries
                || base_bytes.saturating_add(incoming) > self.limits.max_bytes
            {
                let Some((_, _, length, path)) = candidates.next() else {
                    break;
                };
                fs::remove_file(&path)?;
                base_entries = base_entries.saturating_sub(1);
                base_bytes = base_bytes.saturating_sub(length);
                self.stats.evictions.fetch_add(1, Ordering::Relaxed);
            }
            if base_entries.saturating_add(1) > self.limits.max_entries
                || base_bytes.saturating_add(incoming) > self.limits.max_bytes
            {
                return Err(CacheError::StorageBound);
            }
        }
        let temporary = self.root.join(format!(
            ".tmp-{key:016x}-{}-{}",
            std::process::id(),
            self.stats.writes() + 1
        ));
        {
            let mut file = File::create(&temporary)?;
            file.write_all(&bytes)?;
        }
        fs::rename(&temporary, &final_path)?;
        if let Ok(mut last) = self.last_written.lock() {
            *last = Some(final_path);
        }
        // Durability is batched (see `SYNC_BATCH_ENTRIES`): a crash can
        // lose or tear recent entries, which reads reject by digest, but
        // never a live entry's integrity.
        if self.unsynced.fetch_add(1, Ordering::Relaxed) + 1 >= SYNC_BATCH_ENTRIES {
            self.sync_pending()?;
        }
        self.set_stored((
            base_entries.saturating_add(1),
            base_bytes.saturating_add(incoming),
        ));
        self.stats.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Flush the most recently written entry and the directory rename that
    /// published it, then start a new batch. The entry digest makes a
    /// partially durable file detectable, so a failed or skipped sync can
    /// cost a retranslation but never trust.
    fn sync_pending(&self) -> Result<(), CacheError> {
        let pending = self.unsynced.swap(0, Ordering::Relaxed);
        if pending == 0 {
            return Ok(());
        }
        let last = self
            .last_written
            .lock()
            .ok()
            .and_then(|mut last| last.take());
        if let Some(path) = last
            && let Ok(file) = File::open(&path)
        {
            file.sync_all()?;
        }
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    /// Read and fully verify one entry. Missing entries return `None`; a
    /// present but stale or damaged file is a rejection, not a silent miss.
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
        let path = self.entry_path(key);
        // Entries appear only by atomic rename, so an entry found absent at
        // any instant is a valid miss and needs no lock. A present one is
        // read under the shared lock, which keeps eviction from removing it
        // between the check below and the read.
        if !path.exists() {
            self.remember_miss(key);
            return Ok(None);
        }
        let _lock = FileLock::new(&self.lock_path(), false)?;
        if !path.exists() {
            self.remember_miss(key);
            return Ok(None);
        }
        let mut bytes = Vec::new();
        File::open(&path)?.read_to_end(&mut bytes)?;
        let translation = match CachedTranslation::decode(&bytes, identity) {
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
        let _lock = FileLock::new(&self.lock_path(), true)?;
        let key = identity.file_key(start_rip, block_limit);
        self.forget_miss(key);
        let path = self.entry_path(key);
        let removed_len = fs::metadata(&path).map(|meta| meta.len()).ok();
        match fs::remove_file(&path) {
            Ok(()) => {
                if let (Some(length), Some((entries, total))) = (removed_len, self.stored_totals())
                {
                    self.set_stored((entries.saturating_sub(1), total.saturating_sub(length)));
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn recover_temporaries(&self) -> Result<(), CacheError> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".tmp-") {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

impl Drop for PersistentTranslationCache {
    fn drop(&mut self) {
        // Flush the tail of the last durability batch; a failure here can
        // only cost a retranslation on the next run, so it is not
        // propagated from a destructor.
        let _ = self.sync_pending();
    }
}

/// Advisory cross-process lock. Every cache mutation and lookup takes it;
/// stale or corrupt entries are rejected by content, never by lock state.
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

/// Test-only attacker model: alter one native word and recompute every digest
/// that the file format checks. Validation must still reject the entry.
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
        let file = cache.entry_path(identity.file_key(0x4000, 16));
        let mut bytes = fs::read(&file).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&file, &bytes).unwrap();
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
        let remembered = cache.misses.lock().unwrap().len();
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
        let key = identity.file_key(0x2000, 16);
        let file = cache.entry_path(key);
        let other = default_identity(b"other guest code");
        let other_file = cache.entry_path(other.file_key(0x2000, 16));
        fs::copy(&file, &other_file).unwrap();
        assert!(matches!(
            cache.lookup(&other, 0x2000, 16, &GuestMemory::new()),
            Err(CacheError::IdentityMismatch)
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

        let mut bytes = fs::read(&file).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&file, bytes).unwrap();
        assert!(matches!(
            cache.lookup(&identity, 0x2000, 16, &GuestMemory::new()),
            Err(CacheError::Format(_))
        ));
        assert_eq!(cache.stats().rejections(), 3);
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
        assert_eq!(
            fs::read_dir(&path)
                .unwrap()
                .filter(|entry| entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|e| e == "bin"))
                .count(),
            2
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
    fn interrupted_temporary_files_are_recovered_before_a_new_write() {
        let path = root("recovery");
        let cache = PersistentTranslationCache::open(&path, CacheLimits::default()).unwrap();
        fs::write(path.join(".tmp-stale"), b"partial").unwrap();
        let translation = CachedTranslation::new(
            0x4000,
            16,
            vec![0x90].into(),
            vec![0xD503_201F].into(),
            true,
        );
        cache.insert(&identity(), &translation).unwrap();
        assert!(!path.join(".tmp-stale").exists());
        assert_eq!(cache.stats().writes(), 1);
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
        assert_eq!(
            fs::read_dir(&path)
                .unwrap()
                .filter(|entry| entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|e| e == "bin"))
                .count(),
            4
        );
        fs::remove_dir_all(path).unwrap();
    }
}
