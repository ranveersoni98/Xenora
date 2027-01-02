// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded `MTLBinaryArchive` persistent compute pipeline cache.
//!
//! Wraps Metal binary archives with explicit file-hygiene validation (leaf
//! symlink refusal, regular-file checks, `MAX_ARCHIVE_BYTES` caps, atomic
//! temp-file + rename persistence with a `sync_all` of the serialized file
//! before the rename and rejection of zero-length output) and explicit
//! `MTL_SHADER_VALIDATION` mode matching so cached pipelines never silently
//! cross validation configurations.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSError, NSProcessInfo, NSString, NSURL};
use objc2_metal::{
    MTLBinaryArchive, MTLBinaryArchiveDescriptor, MTLCompileOptions, MTLComputePipelineDescriptor,
    MTLComputePipelineState, MTLDevice, MTLFunction, MTLFunctionType, MTLLibrary,
    MTLPipelineOption, MTLRenderPipelineDescriptor,
};

use crate::compute::MetalError;

/// Upper bound on serialized `MTLBinaryArchive` files accepted or written.
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum number of binary archives that may be attached at once.
///
/// This is a local Xenora policy bound, not an Apple-derived limit: Apple
/// publishes no numeric maximum for the archive array passed to
/// `MTLPipelineDescriptor::setBinaryArchives`. Sixty-four bounds accidental
/// unbounded shard fan-out (and the per-pipeline-build lookup cost that
/// grows with shard count) while leaving ample headroom over current shard
/// counts.
///
/// Generation chaining -- keeping superseded generations of a shard file and
/// attaching them all -- is deliberately not implemented. Every attached
/// archive is searched on every pipeline build, so chaining multiplies that
/// per-build search cost by the generation count (it counts against this
/// bound too), while the fixed shard set plus the
/// [`DEFAULT_ARCHIVE_DIR_MAX_BYTES`] ceiling already bound total cache size.
/// No measurement justified that cost: compaction of a shard (rewriting one
/// file from its generations) would recover space without touching the build
/// path, and is the cheaper alternative if generation loss is ever observed.
pub const MAX_ATTACHED_BINARY_ARCHIVES: usize = 64;

/// Default total size ceiling for one binary-archive directory (the
/// attached shards, the `libraries/` persisted-metallib sub-cache, and
/// the small run manifests beside them), enforced oldest-first by
/// [`cleanup_archive_dir`]. Local Xenora policy bound, not an Apple
/// limit: sixteen 64 MiB shards alone can reach 1 GiB, so 2 GiB leaves
/// headroom for shards plus libraries while still bounding a directory
/// that previously grew without any total bound at all (killed runs
/// stranding multi-gigabyte serialize temp files, a forever-appended
/// drawn-pipelines manifest, and library metallibs that were only ever
/// added, never evicted). Override with
/// `XENORA_BINARY_ARCHIVE_DIR_MAX_BYTES` (bytes; `0` disables the
/// ceiling, unparseable values fall back to this default).
pub const DEFAULT_ARCHIVE_DIR_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Age below which a cache file is treated as possibly owned by a live
/// concurrent run and left alone by cleanup/eviction. A killed run's
/// stranded temp file is therefore removed on the *next* startup that
/// finds it older than this grace, not instantly; that one-run delay is
/// the price of never deleting a temp file another live process is
/// mid-serialize on. Local policy bound.
const ARCHIVE_DIR_RECENT_GRACE: Duration = Duration::from_secs(60);

/// Periodic ceiling scans during a run run once per this many
/// successful saves (the first save of a process included), so the
/// directory scan cost is amortized instead of paid per autosave.
const ARCHIVE_CEILING_SCAN_EVERY_SAVES: u64 = 64;

static ARCHIVE_CEILING_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Process-wide archive telemetry. Per-shard counters live in
/// [`BinaryArchiveStats`]; these are facts that span every shard and device
/// context and therefore cannot be attributed to one. Read through
/// [`archive_runtime_stats`].
struct RuntimeCounters {
    /// Pipeline builds that ran the archive-hit probe
    /// (`FailOnBinaryArchiveMiss`).
    probes: AtomicU64,
    /// Probes that loaded the pipeline from an archive (no source compile).
    cache_hits: AtomicU64,
    /// Pipeline creations that fell through to a full source compile.
    source_compiles: AtomicU64,
    /// Async save requests that coalesced into an already queued/running
    /// save of the same shard object (duplicate-save suppression).
    coalesced_saves: AtomicU64,
    /// Corrupt shards quarantined (renamed aside).
    corrupt_recoveries: AtomicU64,
    /// Bytes preserved under quarantine names.
    quarantined_bytes: AtomicU64,
    /// Cache files evicted by the directory ceiling.
    evictions: AtomicU64,
    /// Resident `MTLBinaryArchive` objects right now (lazy shards are not
    /// resident until materialized).
    resident_archives: AtomicU64,
    /// High-water mark of `resident_archives`.
    peak_resident_archives: AtomicU64,
    /// Accounted cache bytes at the last directory scan (shards, libraries,
    /// quarantine copies).
    disk_footprint_bytes: AtomicU64,
}

static RUNTIME_COUNTERS: RuntimeCounters = RuntimeCounters {
    probes: AtomicU64::new(0),
    cache_hits: AtomicU64::new(0),
    source_compiles: AtomicU64::new(0),
    coalesced_saves: AtomicU64::new(0),
    corrupt_recoveries: AtomicU64::new(0),
    quarantined_bytes: AtomicU64::new(0),
    evictions: AtomicU64::new(0),
    resident_archives: AtomicU64::new(0),
    peak_resident_archives: AtomicU64::new(0),
    disk_footprint_bytes: AtomicU64::new(0),
};

/// One snapshot of the process-wide archive counters (see
/// [`RuntimeCounters`]). Diagnostic only: nothing in the cache's correctness
/// depends on them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveRuntimeStats {
    pub probes: u64,
    pub cache_hits: u64,
    pub source_compiles: u64,
    pub coalesced_saves: u64,
    pub corrupt_recoveries: u64,
    pub quarantined_bytes: u64,
    pub evictions: u64,
    pub resident_archives: u64,
    pub peak_resident_archives: u64,
    pub disk_footprint_bytes: u64,
}

/// Snapshot of the process-wide archive counters.
#[must_use]
pub fn archive_runtime_stats() -> ArchiveRuntimeStats {
    ArchiveRuntimeStats {
        probes: RUNTIME_COUNTERS.probes.load(Ordering::Relaxed),
        cache_hits: RUNTIME_COUNTERS.cache_hits.load(Ordering::Relaxed),
        source_compiles: RUNTIME_COUNTERS.source_compiles.load(Ordering::Relaxed),
        coalesced_saves: RUNTIME_COUNTERS.coalesced_saves.load(Ordering::Relaxed),
        corrupt_recoveries: RUNTIME_COUNTERS.corrupt_recoveries.load(Ordering::Relaxed),
        quarantined_bytes: RUNTIME_COUNTERS.quarantined_bytes.load(Ordering::Relaxed),
        evictions: RUNTIME_COUNTERS.evictions.load(Ordering::Relaxed),
        resident_archives: RUNTIME_COUNTERS.resident_archives.load(Ordering::Relaxed),
        peak_resident_archives: RUNTIME_COUNTERS
            .peak_resident_archives
            .load(Ordering::Relaxed),
        disk_footprint_bytes: RUNTIME_COUNTERS
            .disk_footprint_bytes
            .load(Ordering::Relaxed),
    }
}

/// Updates the resident-object gauge and its high-water mark. Called when a
/// shard installs or drops its `MTLBinaryArchive` object.
fn note_archive_residency(resident: bool) {
    let current = if resident {
        RUNTIME_COUNTERS
            .resident_archives
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
    } else {
        // Saturating compare-exchange loop instead of the deprecated
        // `fetch_update`: a mismatched install/drop pair must never wrap the
        // gauge to `u64::MAX`.
        let mut current = RUNTIME_COUNTERS.resident_archives.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(1);
            match RUNTIME_COUNTERS.resident_archives.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(observed) => current = observed,
            }
        }
    };
    RUNTIME_COUNTERS
        .peak_resident_archives
        .fetch_max(current, Ordering::Relaxed);
}

/// Saturating wall-clock nanoseconds of one measured interval.
fn elapsed_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Pure parse of `XENORA_BINARY_ARCHIVE_DIR_MAX_BYTES`: unset or
/// unparseable yields [`DEFAULT_ARCHIVE_DIR_MAX_BYTES`], `"0"` yields
/// `None` (ceiling disabled), any other value must parse to a positive
/// byte count.
fn archive_dir_max_bytes_from(value: Option<&str>) -> Option<u64> {
    match value {
        None => Some(DEFAULT_ARCHIVE_DIR_MAX_BYTES),
        Some(raw) => match raw.trim() {
            "0" => None,
            other => other
                .parse::<u64>()
                .ok()
                .filter(|bytes| *bytes > 0)
                .or(Some(DEFAULT_ARCHIVE_DIR_MAX_BYTES)),
        },
    }
}

/// Latched archive-directory ceiling (see
/// [`DEFAULT_ARCHIVE_DIR_MAX_BYTES`]).
pub(crate) fn archive_dir_max_bytes() -> Option<u64> {
    static MAX_BYTES: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MAX_BYTES.get_or_init(|| {
        archive_dir_max_bytes_from(
            std::env::var("XENORA_BINARY_ARCHIVE_DIR_MAX_BYTES")
                .ok()
                .as_deref(),
        )
    })
}

/// What one [`cleanup_archive_dir`] pass removed. `remaining_bytes` is
/// the accounted cache-pattern total left in the directory (files
/// outside the recognized cache patterns are neither counted nor
/// touched).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveDirCleanupStats {
    pub stale_files_removed: u64,
    pub stale_bytes_removed: u64,
    pub evicted_files: u64,
    pub evicted_bytes: u64,
    pub remaining_bytes: u64,
}

/// One recognized cache file found by [`scan_archive_cache_dir`].
struct ArchiveCacheCandidate {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    stale_temp_pid: Option<u32>,
    is_uuid_metallib: bool,
    is_library_metallib: bool,
}

/// PID embedded in one of this crate's own temp names
/// (`".{file}.tmp.{pid}.{seq}"`, written by `serialize_shard_to_path`
/// and `write_library_manifest`), or `None` when the name does not
/// match that shape exactly. Anything else is never treated as our
/// temp file.
fn stale_temp_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix('.')?;
    let (_head, tail) = rest.split_once(".tmp.")?;
    let mut parts = tail.split('.');
    let pid: u32 = parts.next()?.parse().ok()?;
    let seq = parts.next()?;
    if seq.is_empty() || !seq.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(pid)
}

/// Whether `name` is an uppercase/lowercase hex UUID stem plus
/// `.metallib` (the `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX.metallib`
/// shape). No code in this tree ever installs such a name -- installed
/// names are `shard-NN.metallib` at the root and 64-hex
/// `{id}.metallib` under `libraries/` -- so a file of this shape in
/// the archive directory is driver scratch (four ~1.7 GiB instances
/// and later zero-length instances were found beside the shards after
/// killed runs) or foreign junk, never a cache entry this crate
/// loads: shard paths are fixed names and library loads are hex
/// names in the sub-cache.
fn is_uuid_metallib_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".metallib") else {
        return false;
    };
    let mut groups = stem.split('-');
    let shape = [8usize, 4, 4, 4, 12];
    shape.iter().all(|&len| {
        groups
            .next()
            .is_some_and(|group| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()))
    }) && groups.next().is_none()
}

fn is_shard_metallib_name(name: &str) -> bool {
    name.strip_prefix("shard-")
        .and_then(|rest| rest.strip_suffix(".metallib"))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn is_hex64_stem(stem: &str) -> bool {
    stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Names this crate installs at an archive root: shards, the drawn
/// manifest/summary text files, and the run's used-pipeline list.
fn is_root_cache_name(name: &str) -> bool {
    is_shard_metallib_name(name)
        || matches!(
            name,
            "drawn-pipelines.txt" | "drawn-summary.txt" | "pso-used-pipelines.txt"
        )
}

/// Names this crate installs in the `libraries/` sub-cache:
/// `{64-hex}.metallib` plus its `{64-hex}.funcs` manifest.
fn is_library_cache_name(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, "metallib" | "funcs")) => is_hex64_stem(stem),
        _ => false,
    }
}

/// Scans an archive root and its `libraries/` sub-directory (one level
/// each, no deeper recursion, symlinks skipped) for regular files
/// under a recognized cache pattern. Files matching no pattern are
/// invisible here and therefore never counted or removed, so pointing
/// `XENORA_BINARY_ARCHIVE_DIR` at a directory with unrelated files
/// cannot make cleanup delete them.
fn scan_archive_cache_dir(root: &Path) -> Vec<ArchiveCacheCandidate> {
    let mut candidates = Vec::new();
    for (dir, in_libraries) in [
        (root.to_path_buf(), false),
        (root.join(LIBRARY_CACHE_DIR_NAME), true),
    ] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let name = match path.file_name().and_then(|name| name.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };
            let temp_pid = stale_temp_pid(&name);
            let uuid = !in_libraries && is_uuid_metallib_name(&name);
            // Quarantined corrupt shards (see `quarantine_corrupt_shard`)
            // are kept for diagnosis but still count toward the
            // directory ceiling, so a burst of corruptions can never grow
            // the cache without bound. They are never treated as stale
            // (the evidence is kept until the ceiling evicts it).
            let quarantine = !in_libraries && is_quarantined_shard_name(&name);
            let library_metallib =
                in_libraries && is_library_cache_name(&name) && name.ends_with(".metallib");
            let recognized = temp_pid.is_some()
                || uuid
                || quarantine
                || if in_libraries {
                    is_library_cache_name(&name)
                } else {
                    is_root_cache_name(&name)
                };
            if !recognized {
                continue;
            }
            candidates.push(ArchiveCacheCandidate {
                path,
                size: meta.len(),
                modified: meta.modified().ok(),
                stale_temp_pid: temp_pid,
                is_uuid_metallib: uuid,
                is_library_metallib: library_metallib,
            });
        }
    }
    candidates
}

/// Whether a file modified at `modified` counts as recent under
/// `grace` at `now`. Missing timestamps count as old (evictable);
/// future timestamps count as recent (kept).
fn archive_file_is_recent(modified: Option<SystemTime>, now: SystemTime, grace: Duration) -> bool {
    match modified {
        None => false,
        Some(time) => now.duration_since(time).is_ok_and(|age| age < grace),
    }
}

/// Removes stale temp/UUID-scratch files, then evicts oldest-first
/// until the accounted cache-pattern total is at or under
/// `max_bytes` (`None` disables eviction; stale removal still runs).
/// Files inside `grace` of `now` and files in `protected` are never
/// removed. Evicting a library metallib also removes its sibling
/// `.funcs` manifest when present.
fn cleanup_archive_dir_inner(
    root: &Path,
    max_bytes: Option<u64>,
    grace: Duration,
    protected: &[PathBuf],
    now: SystemTime,
) -> ArchiveDirCleanupStats {
    let mut stats = ArchiveDirCleanupStats::default();
    let protected: HashSet<&Path> = protected.iter().map(PathBuf::as_path).collect();
    let own_pid = std::process::id();
    let mut remaining_bytes = 0u64;
    let mut remaining: Vec<ArchiveCacheCandidate> = Vec::new();
    for candidate in scan_archive_cache_dir(root) {
        remaining_bytes = remaining_bytes.saturating_add(candidate.size);
        let stale = (candidate.stale_temp_pid.is_some_and(|pid| pid != own_pid)
            || candidate.is_uuid_metallib)
            && !protected.contains(candidate.path.as_path())
            && !archive_file_is_recent(candidate.modified, now, grace);
        if stale && fs::remove_file(&candidate.path).is_ok() {
            stats.stale_files_removed = stats.stale_files_removed.saturating_add(1);
            stats.stale_bytes_removed = stats.stale_bytes_removed.saturating_add(candidate.size);
            remaining_bytes = remaining_bytes.saturating_sub(candidate.size);
        } else {
            remaining.push(candidate);
        }
    }
    if let Some(max) = max_bytes {
        // Oldest first; a missing timestamp sorts as the epoch (oldest);
        // path order breaks ties so the result is deterministic.
        remaining.sort_by(|a, b| {
            a.modified
                .unwrap_or(SystemTime::UNIX_EPOCH)
                .cmp(&b.modified.unwrap_or(SystemTime::UNIX_EPOCH))
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut removed: HashSet<PathBuf> = HashSet::new();
        for candidate in &remaining {
            if remaining_bytes <= max {
                break;
            }
            if removed.contains(&candidate.path)
                || protected.contains(candidate.path.as_path())
                || archive_file_is_recent(candidate.modified, now, grace)
            {
                continue;
            }
            if fs::remove_file(&candidate.path).is_err() {
                continue;
            }
            removed.insert(candidate.path.clone());
            let mut freed = candidate.size;
            if candidate.is_library_metallib
                && let sibling = candidate.path.with_extension("funcs")
                && let Ok(sibling_meta) = fs::symlink_metadata(&sibling)
                && sibling_meta.file_type().is_file()
                && fs::remove_file(&sibling).is_ok()
            {
                freed = freed.saturating_add(sibling_meta.len());
                removed.insert(sibling);
            }
            stats.evicted_files = stats.evicted_files.saturating_add(1);
            stats.evicted_bytes = stats.evicted_bytes.saturating_add(freed);
            remaining_bytes = remaining_bytes.saturating_sub(freed);
        }
    }
    stats.remaining_bytes = remaining_bytes;
    // Observability: the footprint is the accounted cache total of the last
    // scanned root (one archive root per device identity in practice), and
    // evictions accumulate across every pass.
    RUNTIME_COUNTERS
        .disk_footprint_bytes
        .store(remaining_bytes, Ordering::Relaxed);
    RUNTIME_COUNTERS
        .evictions
        .fetch_add(stats.evicted_files, Ordering::Relaxed);
    stats
}

/// Startup hygiene for one binary-archive directory: removes stale
/// temp files stranded by earlier killed runs (this crate's own
/// `.{name}.tmp.{pid}.{seq}` pattern plus never-installed UUID-named
/// metallib scratch), then enforces the
/// [`archive_dir_max_bytes`] ceiling oldest-first. Recent files
/// (modified within [`ARCHIVE_DIR_RECENT_GRACE`]) are skipped so a
/// concurrently running process's in-flight writes are left alone.
/// Best-effort and fail-open: unreadable directories and per-file
/// removal failures are skipped, never propagated.
pub fn cleanup_archive_dir(dir: &Path) -> ArchiveDirCleanupStats {
    let stats = cleanup_archive_dir_inner(
        dir,
        archive_dir_max_bytes(),
        ARCHIVE_DIR_RECENT_GRACE,
        &[],
        SystemTime::now(),
    );
    if stats.stale_files_removed > 0 || stats.evicted_files > 0 {
        eprintln!(
            "xenora-metal: binary archive dir {} cleanup: removed {} stale file(s) \
             ({} bytes), evicted {} file(s) ({} bytes), {} bytes remain",
            dir.display(),
            stats.stale_files_removed,
            stats.stale_bytes_removed,
            stats.evicted_files,
            stats.evicted_bytes,
            stats.remaining_bytes,
        );
    }
    stats
}

// ---- Corrupt-shard quarantine -------------------------------------------
//
// A shard whose `MTLBinaryArchive` open fails is latched unloaded for the
// session (`ArchiveState::lazy_open_failed`). Without a quarantine that latch
// dies with the process: every restart retries the same bad file. The helpers
// below classify the failure so only a *confirmed* bad file is renamed aside
// (a permission, I/O or resource failure must never cost a healthy shard),
// rename it under `{name}.corrupt-{unix-seconds}`, and persist a failure
// count beside the shard so an unclassifiable failure also converges after
// [`OPEN_FAILURE_QUARANTINE_THRESHOLD`] restarts instead of retrying forever.

/// Marker inserted before the timestamp of a quarantined archive file:
/// `shard-NN.metallib.corrupt-<unix-seconds>` (a `-<n>` suffix on collision
/// within one second).
const QUARANTINE_MARKER: &str = ".corrupt-";

/// Newest quarantined copies kept per archive file name when a new one is
/// installed (local policy, like the directory ceiling). Older copies are
/// pruned; every surviving copy also counts toward
/// [`DEFAULT_ARCHIVE_DIR_MAX_BYTES`], so quarantine storage stays bounded.
const MAX_QUARANTINED_COPIES: usize = 4;

/// Persisted unclassified open failures after which a shard is treated as
/// confirmed corrupt. Only failures that carry neither an explicit
/// transient-I/O signal nor an explicit corruption signal are counted (see
/// [`OpenFailureKind`]); the count lives beside the shard so repeated
/// restarts cannot retry an unopenable file forever.
const OPEN_FAILURE_QUARANTINE_THRESHOLD: u32 = 3;

/// Whether `name` is a quarantined shard this crate installed:
/// `shard-<digits>.metallib.corrupt-<stamp>[-<n>]`.
fn is_quarantined_shard_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("shard-") else {
        return false;
    };
    let Some((digits, tail)) = rest.split_once(".metallib") else {
        return false;
    };
    !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && tail.starts_with(QUARANTINE_MARKER)
        && tail.len() > QUARANTINE_MARKER.len()
}

/// Classification of one binary-archive open failure, used only to decide
/// whether the shard may be quarantined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenFailureKind {
    /// The file itself was reported bad, or is structurally impossible
    /// (zero length: this crate never installs one, see
    /// [`validate_serialized_archive_len`]). Quarantined immediately.
    Corrupt,
    /// A permission, I/O or resource failure. The file may be perfectly
    /// healthy and the environment is not: never quarantined, no matter how
    /// often it repeats.
    Transient,
    /// Metal refused the file without a recognizable reason. Kept until
    /// [`OPEN_FAILURE_QUARANTINE_THRESHOLD`] such failures accumulate across
    /// restarts.
    Unclassified,
}

/// Lowercase substrings of a Metal/NSError description that name an
/// environment problem rather than a bad file. Checked before corruption
/// wording because a permission or disk error says nothing about contents.
const TRANSIENT_OPEN_MARKERS: &[&str] = &[
    "permission",
    "not permitted",
    "operation not permitted",
    "i/o error",
    "input/output",
    "no space",
    "out of memory",
    "cannot allocate",
    "too many open files",
    "temporarily unavailable",
    "resource busy",
    "device busy",
    "interrupted",
    "timed out",
    "timeout",
    "device not configured",
    "read-only",
    "quota",
    "no such file",
    "file not found",
    "does not exist",
    "doesn't exist",
];

/// Lowercase substrings of a Metal/NSError description that name a bad file.
const CORRUPT_OPEN_MARKERS: &[&str] = &[
    "invalid",
    "corrupt",
    "malformed",
    "truncat",
    "unrecognized",
    "unsupported",
    "not a valid",
    "bad magic",
    "deserializ",
    "could not be parsed",
    "cannot be parsed",
    "parse error",
    "failed to parse",
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Darwin `errno` values (`sys/errno.h`) that describe an environment or
/// resource problem rather than a bad file. Spelled as numbers with their
/// names because this crate has no libc dependency.
fn posix_errno_is_transient(code: i32) -> bool {
    matches!(
        code,
        1 /* EPERM */
            | 4 /* EINTR */
            | 5 /* EIO */
            | 6 /* ENXIO */
            | 11 /* EDEADLK */
            | 12 /* ENOMEM */
            | 13 /* EACCES */
            | 16 /* EBUSY */
            | 19 /* ENODEV */
            | 23 /* ENFILE */
            | 24 /* EMFILE */
            | 28 /* ENOSPC */
            | 30 /* EROFS */
            | 35 /* EAGAIN */
            | 60 /* ETIMEDOUT */
            | 69 /* EDQUOT */
            | 70 /* ESTALE */
    )
}

/// `errno` values a reader reports for a malformed file once the path
/// itself has been validated: `EINVAL` (invalid argument) and `ENOEXEC`
/// (exec format error). Deliberately narrow -- anything else stays
/// unclassified.
fn posix_errno_indicates_bad_file(code: i32) -> bool {
    matches!(code, 22 /* EINVAL */ | 8 /* ENOEXEC */)
}

/// Classifies one open failure from the evidence gathered so far. Order
/// matters: an explicit transient signal always wins, then a zero-length
/// existing file (definitively not an archive this crate wrote), then
/// explicit corruption wording, then a POSIX errno.
fn archive_open_failure_kind(
    existing_len: Option<u64>,
    message: &str,
    posix_code: Option<i32>,
) -> OpenFailureKind {
    if posix_code.is_some_and(posix_errno_is_transient) {
        return OpenFailureKind::Transient;
    }
    let lower = message.to_ascii_lowercase();
    if contains_any(&lower, TRANSIENT_OPEN_MARKERS) {
        return OpenFailureKind::Transient;
    }
    if existing_len == Some(0) {
        return OpenFailureKind::Corrupt;
    }
    if contains_any(&lower, CORRUPT_OPEN_MARKERS) {
        return OpenFailureKind::Corrupt;
    }
    if posix_code.is_some_and(posix_errno_indicates_bad_file) {
        return OpenFailureKind::Corrupt;
    }
    OpenFailureKind::Unclassified
}

/// Classifies a filesystem error encountered while inspecting a shard.
fn classify_io_error(error: &std::io::Error) -> OpenFailureKind {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => OpenFailureKind::Transient,
        ErrorKind::PermissionDenied
        | ErrorKind::Interrupted
        | ErrorKind::WouldBlock
        | ErrorKind::TimedOut => OpenFailureKind::Transient,
        _ => match error.raw_os_error() {
            Some(code) if posix_errno_is_transient(code) => OpenFailureKind::Transient,
            Some(code) if posix_errno_indicates_bad_file(code) => OpenFailureKind::Corrupt,
            _ => OpenFailureKind::Unclassified,
        },
    }
}

/// One failed shard open with its quarantine classification.
struct ArchiveOpenFailure {
    error: MetalError,
    kind: OpenFailureKind,
}

impl ArchiveOpenFailure {
    /// Classifies a failure from the shard path inspection. The file is
    /// re-inspected only on this error path: a missing, symlinked or
    /// non-regular path is a configuration or race problem (never evidence
    /// the contents are bad), an unreadable one keeps its I/O kind, and an
    /// existing regular file is classified from its length plus the error.
    fn from_path_error(path: &Path, error: MetalError) -> Self {
        let kind = match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                archive_open_failure_kind(Some(meta.len()), &error.detail, None)
            }
            Ok(_) => OpenFailureKind::Transient,
            Err(io_error) => classify_io_error(&io_error),
        };
        Self { error, kind }
    }

    /// Classifies a failed `newBinaryArchiveWithDescriptor` call. The
    /// NSError's POSIX domain code is used as an errno when present.
    fn from_metal_error(error: &NSError, existing_len: Option<u64>) -> Self {
        let message = error.localizedDescription().to_string();
        let domain = error.domain().to_string();
        let posix_code = if domain == "NSPOSIXErrorDomain" {
            i32::try_from(error.code()).ok()
        } else {
            None
        };
        Self {
            kind: archive_open_failure_kind(existing_len, &message, posix_code),
            error: MetalError::new("newBinaryArchiveWithDescriptor", message),
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Parses `{secs}[-{seq}]` after the quarantine marker into a sortable
/// stamp. `None` for anything else, which pruning never deletes.
fn quarantine_stamp(tail: &str) -> Option<(u64, u64)> {
    let mut parts = tail.split('-');
    let secs = parts.next()?.parse().ok()?;
    let seq = match parts.next() {
        Some(seq) => seq.parse().ok()?,
        None => 0,
    };
    parts.next().is_none().then_some((secs, seq))
}

/// Removes the oldest quarantined copies of `path` beyond `keep`.
/// Best-effort: only names that parse as this crate's quarantine stamps are
/// ever deleted, and a failed removal is ignored (the ceiling can evict
/// them later).
fn prune_quarantined_copies(path: &Path, keep: usize) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{name}{QUARANTINE_MARKER}");
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let mut copies: Vec<((u64, u64), PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let file_name = file_name.to_str()?;
            let stamp = quarantine_stamp(file_name.strip_prefix(&prefix)?)?;
            Some((stamp, entry.path()))
        })
        .collect();
    if copies.len() <= keep {
        return;
    }
    // Newest first; delete everything past the retention window.
    copies.sort_by_key(|(stamp, _)| std::cmp::Reverse(*stamp));
    for (_, copy) in copies.into_iter().skip(keep) {
        let _ = fs::remove_file(copy);
    }
}

/// Renames `path` aside as `{name}.corrupt-{stamp_secs}` (a `-{n}` suffix on
/// collision), prunes old copies, and returns the installed path. The
/// rename preserves the file's inode and bytes exactly as found for later
/// diagnosis, and leaves `path` absent so the next open creates a fresh
/// archive instead of retrying the corrupt one.
fn quarantine_corrupt_shard(path: &Path, stamp_secs: u64) -> std::io::Result<PathBuf> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::other(
            "quarantine target is not a regular file",
        ));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::other("archive file name must be valid UTF-8"))?;
    let mut candidate = path.with_file_name(format!("{name}{QUARANTINE_MARKER}{stamp_secs}"));
    let mut seq = 0u32;
    while fs::symlink_metadata(&candidate).is_ok() {
        seq = seq.saturating_add(1);
        candidate = path.with_file_name(format!("{name}{QUARANTINE_MARKER}{stamp_secs}-{seq}"));
    }
    fs::rename(path, &candidate)?;
    prune_quarantined_copies(path, MAX_QUARANTINED_COPIES);
    Ok(candidate)
}

/// Sibling counter of consecutive unclassified open failures for `path`:
/// `.{name}.open-failures`, a decimal count. Hidden and not a recognized
/// cache pattern, so directory cleanup never evicts it. Removed on a
/// successful open and after quarantine.
fn open_failure_count_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archive");
    path.with_file_name(format!(".{name}.open-failures"))
}

fn read_open_failure_count(path: &Path) -> u32 {
    fs::read_to_string(open_failure_count_path(path))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// Stores the failure count (`0` removes the sidecar). A plain write, not the
/// temp+rename discipline: this is a diagnostic counter, and a torn file
/// parses as zero, which only means one extra retry.
fn write_open_failure_count(path: &Path, count: u32) {
    let counter = open_failure_count_path(path);
    if count == 0 {
        let _ = fs::remove_file(counter);
    } else if let Err(error) = fs::write(&counter, format!("{count}\n")) {
        eprintln!(
            "xenora-metal: failed to record binary archive open-failure count at {}: {error}",
            counter.display()
        );
    }
}

/// Decides and performs quarantine after one failed open of `path` at `now`.
/// `Corrupt` quarantines immediately, `Unclassified` only once
/// [`OPEN_FAILURE_QUARANTINE_THRESHOLD`] persisted failures accumulated, and
/// `Transient` never does. A shard modified within [`ARCHIVE_DIR_RECENT_GRACE`]
/// is left alone (a concurrent live run may own it; the next run retries),
/// matching the directory cleanup's live-run protection. Returns whether the
/// file was quarantined, in which case the caller may install a fresh empty
/// shard to rebuild from source on demand.
fn maybe_quarantine_after_open_failure(
    path: &Path,
    kind: OpenFailureKind,
    now: SystemTime,
) -> bool {
    match kind {
        OpenFailureKind::Transient => return false,
        OpenFailureKind::Corrupt => {}
        OpenFailureKind::Unclassified => {
            let attempts = read_open_failure_count(path).saturating_add(1);
            write_open_failure_count(path, attempts);
            if attempts < OPEN_FAILURE_QUARANTINE_THRESHOLD {
                eprintln!(
                    "xenora-metal: binary archive {} failed to open \
                     ({attempts}/{OPEN_FAILURE_QUARANTINE_THRESHOLD} unclassified failures \
                     across restarts; keeping the file)",
                    path.display()
                );
                return false;
            }
        }
    }
    let meta = fs::symlink_metadata(path).ok();
    if archive_file_is_recent(
        meta.as_ref().and_then(|meta| meta.modified().ok()),
        now,
        ARCHIVE_DIR_RECENT_GRACE,
    ) {
        eprintln!(
            "xenora-metal: binary archive {} failed to open but was modified recently; \
             deferring quarantine (a concurrent run may own it)",
            path.display()
        );
        return false;
    }
    let bytes = meta.map(|meta| meta.len()).unwrap_or(0);
    match quarantine_corrupt_shard(path, unix_now_secs()) {
        Ok(quarantined) => {
            write_open_failure_count(path, 0);
            RUNTIME_COUNTERS
                .corrupt_recoveries
                .fetch_add(1, Ordering::Relaxed);
            RUNTIME_COUNTERS
                .quarantined_bytes
                .fetch_add(bytes, Ordering::Relaxed);
            eprintln!(
                "xenora-metal: quarantined corrupt binary archive {} as {} \
                 ({bytes} bytes); the shard is rebuilt from source on demand",
                path.display(),
                quarantined.display()
            );
            true
        }
        Err(error) => {
            eprintln!(
                "xenora-metal: failed to quarantine binary archive {}: {error} \
                 (shard stays unloaded this session)",
                path.display()
            );
            false
        }
    }
}

/// Archive root whose ceiling a save into `parent` should enforce:
/// library-metallib saves land in `parent` itself when it is the
/// `libraries/` sub-cache, and the ceiling spans the parent root.
fn archive_ceiling_root(parent: &Path) -> &Path {
    if parent
        .file_name()
        .is_some_and(|name| name == LIBRARY_CACHE_DIR_NAME)
        && let Some(grandparent) = parent.parent().filter(|dir| !dir.as_os_str().is_empty())
    {
        return grandparent;
    }
    parent
}

/// Amortized mid-run ceiling enforcement after a successful save:
/// every [`ARCHIVE_CEILING_SCAN_EVERY_SAVES`]-th save (the first
/// included) rescans the archive root and evicts oldest-first down to
/// the ceiling, never removing the just-saved `protected` path or
/// recent files. The scan itself is filesystem-only and takes no
/// archive locks, so it is safe to call with a shard lock held.
fn maybe_enforce_archive_dir_ceiling(parent: &Path, protected: &Path) {
    let seq = ARCHIVE_CEILING_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
    if !seq.is_multiple_of(ARCHIVE_CEILING_SCAN_EVERY_SAVES) {
        return;
    }
    let root = archive_ceiling_root(parent);
    let stats = cleanup_archive_dir_inner(
        root,
        archive_dir_max_bytes(),
        ARCHIVE_DIR_RECENT_GRACE,
        std::slice::from_ref(&protected.to_path_buf()),
        SystemTime::now(),
    );
    if stats.evicted_files > 0 {
        eprintln!(
            "xenora-metal: binary archive dir {} ceiling: evicted {} file(s) \
             ({} bytes), {} bytes remain",
            root.display(),
            stats.evicted_files,
            stats.evicted_bytes,
            stats.remaining_bytes,
        );
    }
}

/// Number of functions recorded into one shard since its last successful
/// save at which that shard is saved again automatically during pipeline
/// creation. This bounds how much harvested work a process exit can lose:
/// at most one interval of adds per shard is unsaved at any time. Autosave
/// failures are logged and never fail the pipeline build.
///
/// The save itself is asynchronous: reaching this interval *enqueues* a
/// save on the shared writer thread (see [`MAX_PENDING_ARCHIVE_SAVES`])
/// instead of serializing inline on the pipeline-build thread, so a build
/// never waits on `serializeToURL`, the temp-file sync, or the rename.
/// The compute caller polls for the finished write on a later build and
/// only then swaps in the reopened replacement object.
///
/// This constant bounds only the compute-path autosave caller. The
/// prepared *render* path autosaves on its own, much larger interval
/// ([`RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS`]): serializing a whole shard
/// inline would rewrite the entire archive (`serializeToURL` writes the
/// whole file) under lock on the build thread, thousands of times over a
/// long enumeration, so render saves enqueue onto the same writer thread
/// and are collected (with the shard reopened) on a later build.
pub const ARCHIVE_AUTOSAVE_EVERY_ADDS: u64 = 32;

/// Number of render functions harvested into one shard since its last
/// successful periodic save at which that shard is saved again during
/// render pipeline creation. This is the crash-loss bound for the render
/// cache: a process exit (or kill) loses at most one interval of adds per
/// shard instead of everything harvested since attach, which the
/// finish-time-only save previously risked (a ~50,000-pipeline enumeration
/// that never reached a clean finish persisted nothing).
///
/// The save is asynchronous and periodic, mirroring the save-during-play
/// pattern of external compatibility layers that flush their pipeline
/// creations to disk from a background sweep (at most every few seconds /
/// tens of seconds) instead of only at shutdown: reaching this interval
/// *enqueues* a whole-shard save on the shared writer thread; the build
/// thread never waits on the write. A later build's shard-lock acquisition
/// collects the finished write and reopens the shard from the file just
/// written (serialize-once: the replacement object has never been
/// serialized), after which harvesting resumes on the fresh object. While
/// the writer holds the shard lock across its serialize, render builds on
/// that shard skip the archive search (the try-lock rule in
/// `prepared_prepare.rs`) and compile from source, so the periodic save
/// never queues a build behind a whole-shard write.
///
/// The interval is deliberately far larger than the compute path's 32:
/// `serializeToURL` rewrites the whole shard file each time, so at 50,000
/// harvested pipelines over 16 shards a 512-add interval means roughly
/// six saves per shard per enumeration instead of thousands of inline
/// rewrites. It is a local Xenora policy bound, not an Apple limit.
/// Periodic render saves only run on shards explicitly opted in via
/// [`PipelineBinaryArchive::set_periodic_save_path`] (the
/// attach-from-paths setup in `compute.rs`); plain attaches never save
/// periodically. Failures are logged and counted, never fail a build, and
/// disable further periodic saves for that shard object until reattach.
pub const RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS: u64 = 512;

/// Recorded adds at which a shard whose per-add size estimate has never
/// been measured from a real serialization enqueues its first periodic
/// save. Deliberately far below [`RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS`]:
/// until that first measurement the only size estimate is the
/// conservative prior ([`DEFAULT_BYTES_PER_ADD_ESTIMATE`]), and a first
/// interval sized by a wrong prior is exactly how a shard serialized
/// gigabytes before any save could measure the true average (v76: one
/// shard wrote 2,198,543,056 bytes before the length validation refused
/// it). Measuring after a handful of adds bounds that first write and
/// replaces the prior with the measured average for the rest of the
/// lineage. Local Xenora policy bound, not an Apple limit.
pub(crate) const RENDER_ARCHIVE_UNMEASURED_AUTOSAVE_EVERY_ADDS: u64 = 8;

/// Whether one render harvest should enqueue a periodic shard save.
/// Pure decision table for [`PipelineBinaryArchive::maybe_enqueue_periodic_render_save`]:
/// not disabled, a save path is registered, the shard has not failed or
/// been serialized, no save is already pending, and either at least
/// [`RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS`] functions were recorded since
/// the last successful save (the counter restarts at zero on the reopened
/// replacement object, so `recorded_functions` here is always
/// since-the-last-save by construction) or, while the per-add estimate
/// is still the unmeasured prior, at least
/// [`RENDER_ARCHIVE_UNMEASURED_AUTOSAVE_EVERY_ADDS`] were recorded so the
/// first measurement happens early.
fn render_autosave_due(
    recorded_functions: u64,
    serialized: bool,
    save_pending: bool,
    autosave_failed: bool,
    has_periodic_save_path: bool,
    autosave_disabled: bool,
    bytes_per_add_measured: bool,
) -> bool {
    !autosave_disabled
        && has_periodic_save_path
        && !serialized
        && !save_pending
        && !autosave_failed
        && (recorded_functions >= RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS
            || (!bytes_per_add_measured
                && recorded_functions >= RENDER_ARCHIVE_UNMEASURED_AUTOSAVE_EVERY_ADDS))
}

/// Kill switch for periodic/autosave serialization, latched on first use
/// (`XENORA_BINARY_ARCHIVE_AUTOSAVE=0` disables; finish-time saves are
/// unaffected). Mirrors the compute path's switch in `compute.rs`.
pub(crate) fn binary_archive_autosave_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var("XENORA_BINARY_ARCHIVE_AUTOSAVE").as_deref() == Ok("0"))
}

/// Minimum wall-clock interval between two periodic (render) autosave
/// enqueues for one shard lineage (local Xenora policy bound, not an
/// Apple limit). The count interval ([`RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS`])
/// alone does not bound the *rate* of whole-shard serializations: during a
/// fast archive-hit enumeration 512 harvests can land in milliseconds, and
/// each completed cycle -- writer serialize of the whole shard file plus
/// the reopen-on-collect -- can immediately re-arm the next one, so the
/// single writer thread would serialize shards back-to-back for the whole
/// enumeration at default QoS. The floor debounces that to at most one
/// periodic enqueue per second per shard; a harvest that crosses the
/// count interval inside the window simply retries on a later harvest
/// once the window opens (the recorded count is not reset by the skip).
/// The crash-loss bound therefore becomes the later of the count interval
/// and this floor, per shard. Finish-time saves and the idle trim path
/// do not pass through this debounce.
const RENDER_ARCHIVE_AUTOSAVE_MIN_INTERVAL_MS: u64 = 1000;

/// Process-start instant anchoring the periodic-save debounce clock.
static ARCHIVE_PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Milliseconds since process start on the debounce clock. Monotonic
/// (`Instant`); the first call latches the anchor.
fn archive_now_ms() -> u64 {
    let start = ARCHIVE_PROCESS_START.get_or_init(Instant::now);
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Whether the periodic-save debounce window has opened: never enqueued
/// (`last_enqueue_ms == 0`) is always due, otherwise at least
/// [`RENDER_ARCHIVE_AUTOSAVE_MIN_INTERVAL_MS`] must have elapsed. A
/// backwards/corrupt reading (`now_ms < last_enqueue_ms`) is not due --
/// the next harvest retries once the clock passes the stamp.
fn periodic_save_debounce_due(last_enqueue_ms: u64, now_ms: u64) -> bool {
    last_enqueue_ms == 0
        || now_ms.saturating_sub(last_enqueue_ms) >= RENDER_ARCHIVE_AUTOSAVE_MIN_INTERVAL_MS
}

/// Apple's `QOS_CLASS_UTILITY` raw value (`<sys/qos.h>`), mirroring the
/// loader's `tasks::QOS_CLASS_UTILITY` spelling so no libc QoS binding is
/// needed in this crate.
#[allow(dead_code)]
const ARCHIVE_WRITER_QOS_UTILITY: u32 = 0x11;

/// Whether the archive writer thread keeps its inherited QoS, for one raw
/// `XENORA_HOST_QOS` value (mirrors the loader's host-QoS opt-out: only
/// `"0"` disables the lowering).
fn archive_writer_qos_keeping_from(var: Option<&str>) -> bool {
    var == Some("0")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    // Available since macOS 10.10; `qos_class_t` is an unsigned int.
    fn pthread_set_qos_class_self_np(
        qos_class: u32,
        relative_priority: std::ffi::c_int,
    ) -> std::ffi::c_int;
}

/// Lowers the archive writer thread to UTILITY QoS (macOS ARM64 only;
/// no-op elsewhere, and under `XENORA_HOST_QOS=0`). The writer serializes
/// whole shard files (observed 14-18 MiB per shard in the live cache) and
/// `sync_all`s them while holding the shard lock; it is pure background
/// persistence, so it must never compete at default QoS with the guest,
/// submitter, present, or PSO-prewarm threads during an enumeration.
/// UTILITY placement only delays the write when those threads need the
/// cores first. Called once at the top of the writer loop; the thread
/// only ever runs this loop, so no demotion/restore is needed.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn apply_archive_writer_qos() {
    static KEEPING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let keeping = *KEEPING.get_or_init(|| {
        archive_writer_qos_keeping_from(std::env::var("XENORA_HOST_QOS").ok().as_deref())
    });
    if !keeping {
        // SAFETY: the symbol is in libSystem on macOS 10.10+ and takes
        // the calling thread's QoS class plus a relative priority of 0.
        let _ = unsafe { pthread_set_qos_class_self_np(ARCHIVE_WRITER_QOS_UTILITY, 0) };
    }
}

/// No-op counterpart of the macOS ARM64 writer-QoS helper.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn apply_archive_writer_qos() {}

/// Lower bound of the PSO-prewarm worker pool.
const PREWARM_WORKERS_MIN: usize = 2;
/// Upper bound of the PSO-prewarm worker pool.
const PREWARM_WORKERS_MAX: usize = 6;

/// PSO-prewarm worker count for `parallelism` logical cores:
/// `min(parallelism - 2, 6)`, floored at 2. This mirrors the loader's
/// `slot86_prewarm_worker_count_for`
/// (`crates/loader/src/services/d3d12_device/pso.rs`) exactly: two cores
/// stay with the guest thread and host runtime, six caps concurrent-compile
/// RAM. The formula is duplicated rather than shared because this crate
/// sits below the loader and cannot call it; both copies must stay
/// identical.
fn prewarm_worker_count_for(parallelism: usize) -> usize {
    parallelism
        .saturating_sub(2)
        .clamp(PREWARM_WORKERS_MIN, PREWARM_WORKERS_MAX)
}

/// This machine's PSO-prewarm worker count (see
/// [`prewarm_worker_count_for`]).
pub(crate) fn prewarm_worker_count() -> usize {
    let parallelism =
        std::thread::available_parallelism().map_or(PREWARM_WORKERS_MIN, |count| count.get());
    prewarm_worker_count_for(parallelism)
}

/// Default number of pipeline builds that may compile from source
/// (archive miss) concurrently: the PSO-prewarm worker count (see
/// [`prewarm_worker_count`]), so first-time builds overlap exactly as
/// widely as the prewarm pool that already drives concurrent compiles.
/// Local Xenora policy bound, mirroring the loader's bounded PSO-compile
/// permits: the driver-internal compile tasks are already capped by the
/// device (`maximumConcurrentCompilationTaskCount`, maximized at device
/// setup), and this bound only has to stop a burst of first-time builds
/// from submitting unbounded concurrent driver compiles while still
/// overlapping them (and overlapping them with the pure-CPU translation
/// phase upstream). Archive hits never take this semaphore (see the
/// probe in `prepared_prepare.rs` / `compile_compute_pipeline_with_archives`).
pub(crate) fn default_miss_build_parallelism() -> usize {
    prewarm_worker_count()
}
/// Upper clamp for `XENORA_PSO_MISS_BUILD_PARALLELISM`. Local policy.
pub(crate) const MAX_MISS_BUILD_PARALLELISM: usize = 16;

/// Pure permits table for the archive-miss build semaphore, factored out
/// of the environment read so tests can pin it without mutating process
/// env. `serial` is `XENORA_PSO_SERIAL_COMPILE` and `override_env` is
/// `XENORA_PSO_MISS_BUILD_PARALLELISM` (both already read as text):
/// `"0"` restores the legacy unbounded parallel path (`usize::MAX`
/// permits, semaphore disabled), `"1"` restores the legacy fully serial
/// path (one permit), and unset/other uses the override when it parses
/// to `1..=MAX_MISS_BUILD_PARALLELISM`, else the default above. An
/// override of `0` or unparseable text is treated as unset rather than
/// as "no builds may run".
fn miss_build_permits_for(serial: Option<&str>, override_env: Option<&str>) -> usize {
    match serial {
        Some("0") => usize::MAX,
        Some("1") => 1,
        _ => match override_env.and_then(|value| value.parse::<usize>().ok()) {
            Some(permits @ 1..=MAX_MISS_BUILD_PARALLELISM) => permits,
            _ => default_miss_build_parallelism(),
        },
    }
}

fn miss_build_permits() -> usize {
    static PERMITS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PERMITS.get_or_init(|| {
        miss_build_permits_for(
            std::env::var("XENORA_PSO_SERIAL_COMPILE").ok().as_deref(),
            std::env::var("XENORA_PSO_MISS_BUILD_PARALLELISM")
                .ok()
                .as_deref(),
        )
    })
}

/// Minimal counting semaphore with an RAII permit, for bounding
/// concurrent Metal pipeline builds. `usize::MAX` permits means
/// unbounded (acquire never blocks and permits are not tracked),
/// restoring the pre-split legacy parallel behaviour. Poisoned locks
/// recover into the inner guard, mirroring the loader PSO gate: a
/// panicked build must not wedge every later build.
pub(crate) struct CountingSemaphore {
    available: std::sync::Mutex<usize>,
    released: std::sync::Condvar,
    unbounded: bool,
}

pub(crate) struct SemaphorePermit<'a> {
    semaphore: Option<&'a CountingSemaphore>,
}

impl CountingSemaphore {
    pub(crate) fn new(permits: usize) -> Self {
        Self {
            available: std::sync::Mutex::new(if permits == usize::MAX { 0 } else { permits }),
            released: std::sync::Condvar::new(),
            unbounded: permits == usize::MAX,
        }
    }

    pub(crate) fn acquire(&self) -> SemaphorePermit<'_> {
        if self.unbounded {
            return SemaphorePermit { semaphore: None };
        }
        let mut available = self
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *available == 0 {
            available = self
                .released
                .wait(available)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *available -= 1;
        SemaphorePermit {
            semaphore: Some(self),
        }
    }

    #[cfg(test)]
    fn available(&self) -> usize {
        *self
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        if let Some(semaphore) = self.semaphore {
            let mut available = semaphore
                .available
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *available += 1;
            drop(available);
            semaphore.released.notify_one();
        }
    }
}

/// Process-wide semaphore bounding concurrent archive-miss pipeline
/// builds (driver compiles from source). Archive hits and strict
/// fail-on-miss probes never acquire it; see the call sites.
pub(crate) fn miss_build_semaphore() -> &'static CountingSemaphore {
    static SEMAPHORE: std::sync::OnceLock<CountingSemaphore> = std::sync::OnceLock::new();
    SEMAPHORE.get_or_init(|| CountingSemaphore::new(miss_build_permits()))
}

/// Acquires one archive-miss build permit (see [`miss_build_semaphore`]).
/// The returned guard releases the permit on drop, on every exit path.
pub(crate) fn acquire_miss_build_permit() -> SemaphorePermit<'static> {
    miss_build_semaphore().acquire()
}

/// Default number of cold Metal library compiles allowed to overlap: the
/// PSO-prewarm worker count (see [`prewarm_worker_count`]), matching the
/// archive-miss default above. The former default was a process-wide
/// mutex (one at a time): every first-use pipeline paid its MSL compile
/// end to end with no overlap, even though Apple's compiler is a separate
/// service and the pipeline preparation around it (translation, archive
/// probes) is pure CPU. Sizing the gate to the prewarm pool keeps
/// compiler memory and driver pressure bounded by the same policy that
/// already bounds concurrent compiles, while letting every prewarm-sized
/// burst overlap. Local Xenora policy; tune with
/// `XENORA_PSO_LIBRARY_COMPILE_PARALLELISM`.
pub(crate) fn default_library_compile_parallelism() -> usize {
    prewarm_worker_count()
}
/// Upper clamp for `XENORA_PSO_LIBRARY_COMPILE_PARALLELISM`.
pub(crate) const MAX_LIBRARY_COMPILE_PARALLELISM: usize = 8;

/// Pure permits table for cold library compiles, factored out of the
/// environment read so tests can pin it without mutating process env.
/// `serial` is `XENORA_PSO_SERIAL_COMPILE` and `override_env` is
/// `XENORA_PSO_LIBRARY_COMPILE_PARALLELISM`: `"1"` restores the legacy
/// fully serial gate, `"0"` restores the legacy unbounded path
/// (`usize::MAX`, no tracking), and unset/other uses the override when
/// it parses to `1..=MAX_LIBRARY_COMPILE_PARALLELISM`, else the default
/// above. An override of `0` or unparseable text is treated as unset.
pub(crate) fn library_compile_permits_for(
    serial: Option<&str>,
    override_env: Option<&str>,
) -> usize {
    match serial {
        Some("0") => usize::MAX,
        Some("1") => 1,
        _ => match override_env.and_then(|value| value.parse::<usize>().ok()) {
            Some(permits @ 1..=MAX_LIBRARY_COMPILE_PARALLELISM) => permits,
            _ => default_library_compile_parallelism(),
        },
    }
}

fn library_compile_permits() -> usize {
    static PERMITS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PERMITS.get_or_init(|| {
        library_compile_permits_for(
            std::env::var("XENORA_PSO_SERIAL_COMPILE").ok().as_deref(),
            std::env::var("XENORA_PSO_LIBRARY_COMPILE_PARALLELISM")
                .ok()
                .as_deref(),
        )
    })
}

/// Runs one library-cache-miss Metal library compile under the bounded
/// compile semaphore above. Cache hits never reach this gate and stay
/// unthrottled. `XENORA_PSO_SERIAL_COMPILE=1` restores the former
/// one-at-a-time gate exactly (one permit); `=0` restores the legacy
/// unbounded path. Poison recovers into the permit so a panicked
/// compile cannot wedge every later compile.
pub(crate) fn with_serial_library_compile<T>(compile: impl FnOnce() -> T) -> T {
    static SEMAPHORE: std::sync::OnceLock<CountingSemaphore> = std::sync::OnceLock::new();
    let semaphore = SEMAPHORE.get_or_init(|| CountingSemaphore::new(library_compile_permits()));
    let _permit = semaphore.acquire();
    compile()
}

// ---- Hashed library cache: in-memory warm hits and persisted metallibs ----
//
// `compile_library` (see `compute_parts/core_dispatch.rs`) memoizes compiled
// `MTLLibrary` objects. The legacy memo key (`LibraryCacheKey` in
// `compute.rs`) embeds the full MSL source text, so every lookup cloned the
// whole source into a fresh key just to hash it again. The hashed path below
// replaces that with a streaming SHA-256 over the source plus the scalar
// compile-option fields: the key is 32 bytes, nothing retains source text,
// and the same digest names a persisted metallib on disk.
//
// Persisted metallibs use the one public serialization Metal offers for
// compiled code: a `MTLBinaryArchive` holding every function of the library
// (kernel functions via a compute descriptor, vertex/fragment via a render
// descriptor), serialized with `serializeToURL` through the same atomic
// temp-file + sync + rename discipline as the pipeline shards
// ([`PipelineBinaryArchive::save_to_path`]). Measured on device (see the
// probe-rooted tests below), such a serialized archive loads back through
// `newLibraryWithURL:error:` as an ordinary `MTLLibrary` whose functions
// create working pipelines. That load path never touches the bounded
// library-compile gate above: only a true cold `newLibraryWithSource`
// (no memory hit, no verified disk hit) takes the gate, which admits a
// bounded number of overlapping compiles (by default the PSO-prewarm
// worker count; fully serial under `XENORA_PSO_SERIAL_COMPILE=1`,
// unbounded under `=0`).
//
// Only option shapes whose full varying input the digest captures are
// eligible ([`library_options_cache_eligible`]): the sole in-tree
// `MTLCompileOptions` factory (`compile_options`) plus nil preprocessor
// macros / install name / dynamic-library dependencies. Anything else keeps
// the legacy full-source key path unchanged.

/// Kill switch for the persisted library cache, latched on first use
/// (`XENORA_LIBRARY_CACHE=0` disables disk stores and disk loads; the hashed
/// in-memory cache is unaffected). Mirrors the binary-archive switches.
pub(crate) fn library_disk_cache_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var("XENORA_LIBRARY_CACHE").as_deref() == Ok("0"))
}

/// Streaming SHA-256 (FIPS 180-4), implemented here because the crate has no
/// hash dependency and `Cargo.toml` is outside this change's scope. Only the
/// one-shot/update/finalize surface the library cache id needs. Correctness
/// is pinned by the published test vectors in this module's tests.
///
/// `Clone` copies the chaining state and the current block buffer (all plain
/// words), never any consumed input, so one pass over a source can seed
/// several derived digests.
#[derive(Clone)]
pub(crate) struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

const SHA256_INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bc_b5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_INITIAL_STATE,
            block: [0; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                self.compress(&block);
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            let (chunk, rest) = data.split_at(64);
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
            data = rest;
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.block_len != 56 {
            self.update(&[0]);
        }
        self.update(&bit_len.to_be_bytes());
        debug_assert_eq!(self.block_len, 0);
        let mut digest = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            self.state[0],
            self.state[1],
            self.state[2],
            self.state[3],
            self.state[4],
            self.state[5],
            self.state[6],
            self.state[7],
        );
        for index in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choice)
                .wrapping_add(SHA256_ROUND_CONSTANTS[index])
                .wrapping_add(w[index]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// Content identity of one compiled library: SHA-256 over a domain tag, the
/// source length and bytes, every scalar compile-option field read back from
/// the `MTLCompileOptions` in use, and the latched shader-validation mode
/// (pipeline/archive state rather than a library option, included so a
/// metallib persisted under one validation mode is never served under the
/// other even when both share one cache directory). 32 bytes replace the
/// full source text in every hashed-path key and file name.
///
/// This id carries no device identity: persisted metallibs are scoped to one
/// GPU only by the archive root directory they live under (see
/// [`binary_archive_identity_dir`]). Under the `XENORA_BINARY_ARCHIVE_DIR`
/// override that root is shared, so a metallib compiled for another GPU can
/// be loaded -- the override is documented there as an unsafe shared
/// namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LibraryCacheId([u8; 32]);

impl LibraryCacheId {
    fn hex(self) -> String {
        let mut text = String::with_capacity(64);
        for byte in self.0 {
            text.push_str(&format!("{byte:02x}"));
        }
        text
    }
}

/// Whether `options` carries only state the [`library_cache_id`] digest
/// captures. Preprocessor macros and an install name vary the compilation
/// result but are not digested field by field, so either makes the options
/// ineligible for the hashed path; the caller keeps the legacy full-source
/// key for those. Dynamic-library dependency linking (`MTLCompileOptions
/// .libraries`) needs a dynamic-typed compile with an install name, so
/// requiring the executable type here also excludes it (the typed accessor
/// itself is behind an objc2 feature this crate does not enable). The sole
/// in-tree factory (`compile_options`) sets none of them.
pub(crate) fn library_options_cache_eligible(options: &MTLCompileOptions) -> bool {
    options.preprocessorMacros().is_none()
        && options.installName().is_none()
        && options.libraryType() == objc2_metal::MTLLibraryType::Executable
}

/// Streams `source` and the scalar compile-option fields of `options` into
/// the library's content id. No source clone: the digest consumes the
/// borrowed text in place. Callers gate on
/// [`library_options_cache_eligible`] first.
pub(crate) fn library_cache_id(source: &str, options: &MTLCompileOptions) -> LibraryCacheId {
    library_cache_id_from_hasher(msl_content_hasher(source), options)
}

/// SHA-256 state with the library-id domain tag, the source length and the
/// source bytes already fed. `sha2::Sha256` copies its chaining state and
/// block buffer, never the consumed source, so one pass over the source can
/// feed both the prepared-pipeline content id ([`msl_content_id`]) and the
/// library cache id ([`library_cache_id_from_hasher`]).
pub(crate) fn msl_content_hasher(source: &str) -> Sha256 {
    let mut hasher = Sha256::new();
    hasher.update(b"xenora-metal-library-v1\0");
    hasher.update(&(source.len() as u64).to_le_bytes());
    hasher.update(source.as_bytes());
    hasher
}

/// Content id of the MSL alone: the digest of the state
/// [`msl_content_hasher`] produced, before any compile-option fields.
pub(crate) fn msl_content_id(hasher: &Sha256) -> [u8; 32] {
    hasher.clone().finalize().into()
}

/// Completes a [`msl_content_hasher`] state with the compile-option fields
/// [`library_cache_id`] digests. Splitting the hasher at the option boundary
/// keeps the resulting id byte-identical to the former one-shot form (pinned
/// by `library_cache_id_split_matches_one_shot`), so persisted metallibs are
/// not invalidated.
pub(crate) fn library_cache_id_from_hasher(
    mut hasher: Sha256,
    options: &MTLCompileOptions,
) -> LibraryCacheId {
    hasher.update(&options.mathMode().0.to_le_bytes());
    hasher.update(&options.mathFloatingPointFunctions().0.to_le_bytes());
    hasher.update(&(options.languageVersion().0 as u64).to_le_bytes());
    hasher.update(&options.libraryType().0.to_le_bytes());
    hasher.update(&options.optimizationLevel().0.to_le_bytes());
    hasher.update(&options.compileSymbolVisibility().0.to_le_bytes());
    // The deprecated `fastMathEnabled` toggle is deliberately not fed: it is
    // the legacy view of the same state `mathMode` captures above.
    hasher.update(&[u8::from(options.preserveInvariance())]);
    hasher.update(&[u8::from(current_shader_validation())]);
    LibraryCacheId(hasher.finalize())
}

/// Telemetry for the hashed library cache (process-global counters).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LibraryCacheStats {
    /// Warm hits in the hashed in-memory cache (no compile, no gate).
    pub memory_hits: u64,
    /// Verified loads of a persisted metallib (no compile, no gate).
    pub disk_hits: u64,
    /// Disk lookups with no metallib present (cold compile follows).
    pub disk_misses: u64,
    /// Disk entries present but unusable (bad/missing manifest, load
    /// failure, name mismatch); a cold compile follows and overwrites.
    pub disk_invalid: u64,
    /// Persisted metallibs installed after a cold compile.
    pub disk_stores: u64,
    /// Persist attempts that failed; the compiled library was still
    /// returned and memoized in memory, so this loses persistence only.
    pub disk_store_failures: u64,
    /// In-memory entries evicted by the LRU when it was at
    /// [`MAX_HASHED_LIBRARIES`] and a new library was stored. An evicted
    /// library is not lost: it is either still a verified disk entry or
    /// recompiles on its next use.
    pub memory_evictions: u64,
}

struct LibraryCacheCounters {
    memory_hits: AtomicU64,
    disk_hits: AtomicU64,
    disk_misses: AtomicU64,
    disk_invalid: AtomicU64,
    disk_stores: AtomicU64,
    disk_store_failures: AtomicU64,
    memory_evictions: AtomicU64,
}

static LIBRARY_CACHE_COUNTERS: LibraryCacheCounters = LibraryCacheCounters {
    memory_hits: AtomicU64::new(0),
    disk_hits: AtomicU64::new(0),
    disk_misses: AtomicU64::new(0),
    disk_invalid: AtomicU64::new(0),
    disk_stores: AtomicU64::new(0),
    disk_store_failures: AtomicU64::new(0),
    memory_evictions: AtomicU64::new(0),
};

pub(crate) fn library_cache_stats() -> LibraryCacheStats {
    LibraryCacheStats {
        memory_hits: LIBRARY_CACHE_COUNTERS.memory_hits.load(Ordering::Relaxed),
        disk_hits: LIBRARY_CACHE_COUNTERS.disk_hits.load(Ordering::Relaxed),
        disk_misses: LIBRARY_CACHE_COUNTERS.disk_misses.load(Ordering::Relaxed),
        disk_invalid: LIBRARY_CACHE_COUNTERS.disk_invalid.load(Ordering::Relaxed),
        disk_stores: LIBRARY_CACHE_COUNTERS.disk_stores.load(Ordering::Relaxed),
        disk_store_failures: LIBRARY_CACHE_COUNTERS
            .disk_store_failures
            .load(Ordering::Relaxed),
        memory_evictions: LIBRARY_CACHE_COUNTERS
            .memory_evictions
            .load(Ordering::Relaxed),
    }
}

/// Upper bound on hashed in-memory library entries. Unlike the legacy cache's
/// `MAX_CACHED_LIBRARIES` insertion bound, reaching it does not stop caching:
/// [`LruCache::insert`] evicts the least recently used entry, so a pipeline
/// that is bound after a long tail of one-shot libraries still finds its
/// library in memory instead of reloading it from disk. No byte budget is
/// needed beside the count: hashed keys retain no source text (32 bytes each),
/// unlike the legacy key.
const MAX_HASHED_LIBRARIES: usize = 256;

/// Small LRU map backing the hashed in-memory library cache.
///
/// `entries` owns the values; `recency` lists keys least- to most-recently
/// used (front is the eviction victim). Both are mutated together under the
/// one mutex, so the two structures can never be observed out of sync.
struct LruCache<K, V> {
    capacity: usize,
    entries: HashMap<K, V>,
    recency: VecDeque<K>,
}

impl<K, V> LruCache<K, V>
where
    K: std::hash::Hash + Eq + Clone,
{
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            recency: VecDeque::new(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    /// Looks `key` up and, on a hit, refreshes its recency.
    fn get(&mut self, key: &K) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.touch(key);
        self.entries.get(key)
    }

    /// Moves `key` to the most-recently-used end. `key` must be present.
    fn touch(&mut self, key: &K) {
        if let Some(position) = self.recency.iter().position(|present| present == key) {
            self.recency.remove(position);
        }
        self.recency.push_back(key.clone());
    }

    /// Inserts `key` unless it is already present (the existing entry wins
    /// and only its recency is refreshed). At capacity the least recently
    /// used entry is evicted; its value is returned.
    fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.entries.contains_key(&key) {
            self.touch(&key);
            return None;
        }
        if self.capacity == 0 {
            return Some(value);
        }
        let evicted = if self.entries.len() >= self.capacity {
            let victim = self
                .recency
                .pop_front()
                .expect("a full cache always has a recency entry");
            self.entries.remove(&victim)
        } else {
            None
        };
        self.entries.insert(key.clone(), value);
        self.recency.push_back(key);
        evicted
    }
}

/// Upper bound on memoized MSL content ids. Each entry retains its source
/// `Arc`, so an address can never be recycled under a stale id, plus the
/// hasher state (chaining words and one block buffer, never the source); the
/// cap matches the hashed-library cache bound.
const MAX_MSL_CONTENT_IDS: usize = 256;
// Bound the source allocations pinned solely for pointer identity. This is
// independent of the lifetime of prepared pipelines holding their own Arc.
const MAX_MSL_CONTENT_BYTES: usize = 16 * 1024 * 1024;
type SourceIds = LruCache<(usize, usize), (std::sync::Arc<str>, Sha256)>;

fn remember_source(ids: &mut SourceIds, msl: &std::sync::Arc<str>, hasher: Sha256, budget: usize) {
    if msl.len() > budget {
        return;
    }
    let key = (msl.as_ptr() as usize, msl.len());
    // Another miss may have finished hashing while we were outside the lock.
    if ids.get(&key).is_some() {
        return;
    }
    let mut held: usize = ids.recency.iter().map(|(_, len)| *len).sum();
    while held > budget - msl.len() {
        let oldest = ids.recency.pop_front().expect("nonempty source cache");
        held -= oldest.1;
        ids.entries.remove(&oldest);
    }
    ids.insert(key, (std::sync::Arc::clone(msl), hasher));
}

/// SHA-256 state for one MSL allocation, memoized by allocation identity.
///
/// The key is `(data address, length)` and the entry keeps a strong `Arc` to
/// the source, so a freed allocation can never lend its address to a different
/// string. A distinct allocation with equal contents recomputes the same state
/// once and then has its own entry. This is what lets the prepared key, shard
/// selection, library cache id and pipeline-registry intern share one pass
/// over the source instead of each hashing the whole text again.
pub(crate) fn msl_hasher_cached(msl: &std::sync::Arc<str>) -> Sha256 {
    static IDS: std::sync::OnceLock<std::sync::Mutex<SourceIds>> = std::sync::OnceLock::new();
    let ids = IDS.get_or_init(|| std::sync::Mutex::new(LruCache::new(MAX_MSL_CONTENT_IDS)));
    let key = (msl.as_ptr() as usize, msl.len());
    {
        let mut cache = ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, hasher)) = cache.get(&key) {
            return hasher.clone();
        }
    }
    let hasher = msl_content_hasher(msl);
    let mut cache = ids
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    remember_source(&mut cache, msl, hasher.clone(), MAX_MSL_CONTENT_BYTES);
    hasher
}

/// Content id of one MSL allocation, memoized by allocation identity (see
/// [`msl_hasher_cached`]).
pub fn msl_content_id_cached(msl: &std::sync::Arc<str>) -> [u8; 32] {
    msl_content_id(&msl_hasher_cached(msl))
}

/// The hashed in-memory library cache, scoped by `(device_registry_id,
/// LibraryCacheId)` and bounded as an LRU by [`MAX_HASHED_LIBRARIES`].
type HashedLibrary = Retained<ProtocolObject<dyn MTLLibrary>>;
type HashedLibraryKey = (u64, LibraryCacheId);

fn hashed_libraries() -> &'static std::sync::Mutex<LruCache<HashedLibraryKey, HashedLibrary>> {
    static LIBRARIES: std::sync::OnceLock<
        std::sync::Mutex<LruCache<HashedLibraryKey, HashedLibrary>>,
    > = std::sync::OnceLock::new();
    LIBRARIES.get_or_init(|| std::sync::Mutex::new(LruCache::new(MAX_HASHED_LIBRARIES)))
}

/// Warm hashed-memory lookup scoped by `device_registry_id`
/// (`MTLDevice.registryID`, unique per GPU across wrappers), so a library
/// compiled on one device is never handed to another. A hit refreshes the
/// entry's LRU recency. The lock is held only to clone the `Retained` handle
/// out; no compile and no serial gate.
pub(crate) fn hashed_library_memory_hit(
    device_registry_id: u64,
    id: &LibraryCacheId,
) -> Option<Retained<ProtocolObject<dyn MTLLibrary>>> {
    let mut cache = hashed_libraries()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let hit = cache.get(&(device_registry_id, *id)).cloned();
    if hit.is_some() {
        LIBRARY_CACHE_COUNTERS
            .memory_hits
            .fetch_add(1, Ordering::Relaxed);
    }
    hit
}

/// Inserts `library` into the hashed in-memory LRU cache. An existing entry
/// for the same key wins; at capacity the least recently used entry is
/// evicted so later libraries keep getting cached.
pub(crate) fn store_hashed_library(
    device_registry_id: u64,
    id: &LibraryCacheId,
    library: &Retained<ProtocolObject<dyn MTLLibrary>>,
) {
    let mut cache = hashed_libraries()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache
        .insert((device_registry_id, *id), Retained::clone(library))
        .is_some()
    {
        LIBRARY_CACHE_COUNTERS
            .memory_evictions
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// Subdirectory name, under the binary-archive root, holding persisted
/// library metallibs. The root itself is the parent directory of the
/// attached archive shards (the runner's identity directory, which already
/// namespaces device, macOS version, and shader-validation mode), so library
/// entries inherit those conventions instead of inventing a parallel one.
pub(crate) const LIBRARY_CACHE_DIR_NAME: &str = "libraries";

/// Persisted-library directory derived from one attached shard's save path:
/// `<shard parent>/libraries`. `None` when the shard path has no usable
/// parent (a bare relative file name) -- the disk cache then stays off
/// rather than writing into an implicit current-directory-relative root.
pub(crate) fn library_cache_dir_from_save_path(shard_path: &Path) -> Option<PathBuf> {
    let parent = shard_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())?;
    Some(parent.join(LIBRARY_CACHE_DIR_NAME))
}

pub(crate) fn library_metallib_path(cache_dir: &Path, id: &LibraryCacheId) -> PathBuf {
    cache_dir.join(format!("{}.metallib", id.hex()))
}

pub(crate) fn library_manifest_path(cache_dir: &Path, id: &LibraryCacheId) -> PathBuf {
    cache_dir.join(format!("{}.funcs", id.hex()))
}

/// Upper bound on a function-name manifest (names are MSL identifiers; the
/// cap only refuses absurd/corrupt files before reading them whole).
const MAX_LIBRARY_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Sorted function names of `library`, for manifests and comparisons.
fn sorted_library_function_names(library: &ProtocolObject<dyn MTLLibrary>) -> Vec<String> {
    let mut names: Vec<String> = library
        .functionNames()
        .iter()
        .map(|name| name.to_string())
        .collect();
    names.sort();
    names
}

/// Atomically installs the sorted-names manifest at `path` (sibling temp
/// file, `sync_all`, rename, best-effort parent-dir sync -- the same
/// discipline as archive serialization). The parent directory must exist.
fn write_library_manifest(path: &Path, names: &[String]) -> Result<(), MetalError> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            MetalError::new(
                "write_library_manifest",
                "manifest path must name a directory",
            )
        })?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            MetalError::new(
                "write_library_manifest",
                "manifest file name must be valid UTF-8",
            )
        })?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    if fs::symlink_metadata(&temp_path).is_ok() {
        return Err(MetalError::new(
            "write_library_manifest",
            "temporary manifest path already exists",
        ));
    }
    let mut contents = String::new();
    for name in names {
        contents.push_str(name);
        contents.push('\n');
    }
    if let Err(error) = fs::write(&temp_path, &contents) {
        let _ = fs::remove_file(&temp_path);
        return Err(MetalError::new(
            "write_library_manifest",
            format!("failed to write manifest temp file: {error}"),
        ));
    }
    if let Err(error) = fs::OpenOptions::new()
        .write(true)
        .open(&temp_path)
        .and_then(|file| file.sync_all())
    {
        let _ = fs::remove_file(&temp_path);
        return Err(MetalError::new(
            "write_library_manifest",
            format!("failed to sync manifest temp file: {error}"),
        ));
    }
    fs::rename(&temp_path, path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        MetalError::new(
            "write_library_manifest",
            format!("failed to install manifest: {error}"),
        )
    })?;
    sync_parent_dir_best_effort(parent);
    Ok(())
}

fn read_library_manifest(path: &Path) -> Result<Vec<String>, MetalError> {
    let meta = inspect_leaf_path(path, "read_library_manifest")?
        .ok_or_else(|| MetalError::new("read_library_manifest", "manifest file does not exist"))?;
    if meta.len() > MAX_LIBRARY_MANIFEST_BYTES {
        return Err(MetalError::new(
            "read_library_manifest",
            format!(
                "manifest file ({} bytes) exceeds {}-byte bound",
                meta.len(),
                MAX_LIBRARY_MANIFEST_BYTES
            ),
        ));
    }
    let contents = fs::read_to_string(path).map_err(|error| {
        MetalError::new(
            "read_library_manifest",
            format!("failed to read manifest: {error}"),
        )
    })?;
    Ok(contents.lines().map(str::to_string).collect())
}

/// Whether the manifest at `manifest_path` lists exactly `loaded_names`
/// (order-insensitive). Any read failure is a mismatch: a metallib whose
/// function set cannot be proven complete is never served.
fn library_manifest_matches(manifest_path: &Path, loaded_names: &[String]) -> bool {
    let Ok(mut expected) = read_library_manifest(manifest_path) else {
        return false;
    };
    // The writer and Metal loader both supply sorted names. Compare that
    // common case without cloning the loaded strings or sorting twice.
    if expected == loaded_names {
        return true;
    }
    if expected.len() != loaded_names.len() {
        return false;
    }
    let mut loaded: Vec<_> = loaded_names.iter().collect();
    expected.sort_unstable();
    loaded.sort_unstable();
    expected.iter().eq(loaded)
}

/// Persists every function of `library` as a loadable metallib at
/// `metallib_path` plus its function-name manifest at `manifest_path`.
///
/// Builds a fresh `MTLBinaryArchive`, adds each kernel function through a
/// compute descriptor and each vertex/fragment function through a render
/// descriptor, writes the manifest first (so a metallib can never be
/// installed without one), then serializes the archive atomically via
/// [`PipelineBinaryArchive::save_to_path`]. Any function of an unsupported
/// type (visible/intersection/mesh/object), a missing function handle, or a
/// failed add aborts the whole persist: a partial metallib must never be
/// installed, because a later warm load would serve a library missing
/// entries. Returns the installed byte length, or 0 when the library has no
/// functions (nothing to serialize; no files are written). Callers treat an
/// error as lost persistence only -- the library has already compiled and
/// been returned to its caller.
pub(crate) fn persist_library_metallib(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    metallib_path: &Path,
    manifest_path: &Path,
) -> Result<u64, MetalError> {
    let names = sorted_library_function_names(library);
    if names.is_empty() {
        return Ok(0);
    }
    let parent = metallib_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            MetalError::new(
                "persist_library_metallib",
                "metallib path must name a directory",
            )
        })?;
    fs::create_dir_all(parent).map_err(|error| {
        MetalError::new(
            "persist_library_metallib",
            format!("failed to create library cache directory: {error}"),
        )
    })?;
    let outcome = (|| -> Result<u64, MetalError> {
        let mut archive = PipelineBinaryArchive::create_empty(device)?;
        // Classify first. Render functions must be added as
        // vertex+fragment pairs in ONE descriptor:
        // addRenderPipelineFunctionsWithDescriptor validates the
        // descriptor as a render pipeline, and a fragment-only (or
        // vertex-only) descriptor aborts Metal validation with
        // "vertexFunction must not be nil" instead of returning an
        // error. Unpaired render functions are skipped (and left
        // out of the manifest) rather than added alone.
        let mut kernels: Vec<(String, Retained<ProtocolObject<dyn MTLFunction>>)> = Vec::new();
        let mut vertices: Vec<(String, Retained<ProtocolObject<dyn MTLFunction>>)> = Vec::new();
        let mut fragments: Vec<(String, Retained<ProtocolObject<dyn MTLFunction>>)> = Vec::new();
        for name in &names {
            let function = library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| {
                    MetalError::new(
                        "persist_library_metallib",
                        format!("library function {name} vanished before persist"),
                    )
                })?;
            match function.functionType() {
                MTLFunctionType::Kernel => kernels.push((name.clone(), function)),
                MTLFunctionType::Vertex => vertices.push((name.clone(), function)),
                MTLFunctionType::Fragment => fragments.push((name.clone(), function)),
                other => {
                    return Err(MetalError::new(
                        "persist_library_metallib",
                        format!(
                            "function {name} has unsupported type {other:?} for metallib persist; \
                             skipping persistence for this library"
                        ),
                    ));
                }
            }
        }
        let mut added: Vec<String> = Vec::new();
        for (name, function) in &kernels {
            archive.add_compute_function(function)?;
            added.push(name.clone());
        }
        let pairs = vertices.len().min(fragments.len());
        for i in 0..pairs {
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(Some(&vertices[i].1));
            descriptor.setFragmentFunction(Some(&fragments[i].1));
            archive.add_render_pipeline_functions(&descriptor)?;
            added.push(vertices[i].0.clone());
            added.push(fragments[i].0.clone());
        }
        added.sort();
        // Manifest first: a crash after this point leaves at most a
        // manifest without a metallib (a clean miss), never the reverse.
        // The manifest lists exactly the functions added above.
        write_library_manifest(manifest_path, &added)?;
        let written = archive.save_to_path(metallib_path)?;
        if written == 0 {
            let _ = fs::remove_file(manifest_path);
        }
        Ok(written)
    })();
    match outcome {
        Ok(written) if written > 0 => {
            LIBRARY_CACHE_COUNTERS
                .disk_stores
                .fetch_add(1, Ordering::Relaxed);
            Ok(written)
        }
        Ok(written) => Ok(written),
        Err(error) => {
            LIBRARY_CACHE_COUNTERS
                .disk_store_failures
                .fetch_add(1, Ordering::Relaxed);
            Err(error)
        }
    }
}

/// Outcome of a persisted-metallib lookup. `Miss` (no file) and `Invalid`
/// (file present but unusable) both fall through to a cold compile; the
/// distinction exists for telemetry and tests.
pub(crate) enum CachedLibraryLoad {
    Hit(Retained<ProtocolObject<dyn MTLLibrary>>),
    Miss,
    Invalid(String),
}

/// Loads and verifies the persisted metallib for one content id: leaf/size
/// validation (symlink refusal, [`MAX_ARCHIVE_BYTES`] cap, non-empty) on
/// both files, `newLibraryWithURL:error:` load, and an exact function-name
/// match against the manifest. Never touches the serial library-compile
/// gate: loading compiled code is not a source compile.
pub(crate) fn load_cached_library(
    device: &ProtocolObject<dyn MTLDevice>,
    cache_dir: &Path,
    id: &LibraryCacheId,
) -> CachedLibraryLoad {
    let metallib_path = library_metallib_path(cache_dir, id);
    let manifest_path = library_manifest_path(cache_dir, id);
    let invalid = |detail: String| {
        LIBRARY_CACHE_COUNTERS
            .disk_invalid
            .fetch_add(1, Ordering::Relaxed);
        CachedLibraryLoad::Invalid(detail)
    };
    let metallib_meta = match inspect_leaf_path(&metallib_path, "load_cached_library") {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            LIBRARY_CACHE_COUNTERS
                .disk_misses
                .fetch_add(1, Ordering::Relaxed);
            return CachedLibraryLoad::Miss;
        }
        Err(error) => return invalid(error.detail),
    };
    if metallib_meta.len() == 0 || metallib_meta.len() > MAX_ARCHIVE_BYTES {
        return invalid(format!(
            "persisted metallib size {} outside 1..={MAX_ARCHIVE_BYTES} bytes",
            metallib_meta.len()
        ));
    }
    let library = match autoreleasepool(|_| {
        let url = match path_to_file_url(&metallib_path, "load_cached_library") {
            Ok(url) => url,
            Err(error) => return Err(error.detail),
        };
        device
            .newLibraryWithURL_error(&url)
            .map_err(|error| error.localizedDescription().to_string())
    }) {
        Ok(library) => library,
        Err(detail) => return invalid(format!("newLibraryWithURL failed: {detail}")),
    };
    let loaded_names = sorted_library_function_names(&library);
    if loaded_names.is_empty() {
        return invalid("persisted metallib exposes no functions".to_string());
    }
    if !library_manifest_matches(&manifest_path, &loaded_names) {
        return invalid("persisted metallib function names do not match its manifest".to_string());
    }
    LIBRARY_CACHE_COUNTERS
        .disk_hits
        .fetch_add(1, Ordering::Relaxed);
    CachedLibraryLoad::Hit(library)
}

/// Maximum number of not-yet-started asynchronous archive saves held in
/// the shared writer queue (the job currently being written is not counted
/// against this bound). Enqueueing beyond it drops the new save request
/// instead of blocking the caller: the drop is counted (per-shard
/// [`BinaryArchiveStats::dropped_saves`] and the queue's own dropped
/// counter) and the shard simply saves on a later retry, exactly like an
/// autosave that never fired. At most one save per shard object can be
/// outstanding at a time (an object serializes at most once), so a second
/// enqueue for a shard whose save is already queued or running coalesces
/// into that save rather than consuming queue space; with at most
/// [`MAX_ATTACHED_BINARY_ARCHIVES`] attached shards the queue bound is
/// reached only when detached/replaced objects' saves are also queued.
pub const MAX_PENDING_ARCHIVE_SAVES: usize = 64;

/// Maximum functions harvested into one archive object since it was opened.
///
/// This is a local Xenora policy bound, not an Apple-derived limit (the same
/// status as [`MAX_ATTACHED_BINARY_ARCHIVES`]). Harvesting is cross-run
/// warming only: both creation paths harvest only after pipeline creation
/// has already succeeded, so refusing a harvest past this bound cannot change
/// rendered output -- the pipeline simply is not persisted and recompiles
/// from source on a later run, exactly like an archive miss. The bound caps
/// in-memory growth of a shard object between saves: the compute path
/// reopens its shard after every autosave (`ARCHIVE_AUTOSAVE_EVERY_ADDS`
/// adds, resetting this count), but the render path does not autosave, so
/// without a bound a long session's shard objects accumulate every distinct
/// pipeline harvested into them until the finish-time save -- past which a
/// save rejected at [`MAX_ARCHIVE_BYTES`] would leave the oversized object
/// attached and still growing. The persisted bound remains the file cap:
/// an object reopened from disk restarts this count at zero, and its file
/// can never exceed [`MAX_ARCHIVE_BYTES`] on save.
pub(crate) const MAX_HARVESTED_FUNCTIONS_PER_SHARD: u64 = 4096;

/// Initial per-add serialized-size estimate (bytes) used before this
/// shard lineage has produced a measured save. Local Xenora policy prior,
/// not an Apple-derived limit. The previous 128 KiB prior proved too
/// low on v76: admission at that estimate allows at most
/// `MAX_ARCHIVE_BYTES / 128 KiB` = 512 adds into an empty-base object,
/// yet one shard's object serialized 2,198,543,056 bytes before
/// [`validate_serialized_archive_len`] refused it -- a derived lower
/// bound on that object's true average of about 4.3 MiB per add, over
/// 33x the prior (fewer adds, or a nonzero base, only raise the bound).
/// At 1 MiB this prior is 8x the previous one and is the largest round
/// value that still lets the 32-add compute autosave fire within the
/// harvest budget below on a first object (51 adds at the budget from
/// an empty base); the render path instead measures after
/// [`RENDER_ARCHIVE_UNMEASURED_AUTOSAVE_EVERY_ADDS`] adds. The first
/// measured interval replaces this prior outright; after that the
/// estimate only ever rises (see [`updated_bytes_per_add_estimate`]),
/// so the prior governs only a lineage's first object. Residual risk,
/// stated honestly: a first object whose true average far exceeds
/// 1 MiB still overshoots on its first serialize -- bounded by the
/// budget/admission arithmetic above instead of by the old prior --
/// after which the oversize measurement raises the estimate
/// monotonically for every later object in the lineage.
pub(crate) const DEFAULT_BYTES_PER_ADD_ESTIMATE: u64 = 1024 * 1024;

/// Estimated-size budget for admitting one more harvest (bytes):
/// 80% of [`MAX_ARCHIVE_BYTES`]. Admission stops at this budget rather
/// than at the bound itself so the last admitted add still leaves
/// headroom for estimate error (a true average up to 1.25x the estimate
/// still serializes within the bound), and the serialize-time pre-check
/// keeps the full bound as its own refusal line. Local Xenora policy,
/// not an Apple-derived limit.
pub(crate) const HARVEST_SIZE_BUDGET_BYTES: u64 = MAX_ARCHIVE_BYTES * 4 / 5;

/// Bounds for the adaptive per-add size estimate: a measured average can
/// be near zero when Metal deduplicates re-added functions, and the
/// floor keeps a minimum reserve per add; the ceiling is the archive
/// bound itself, so a lineage whose measured average is huge admits no
/// further adds at the harvest budget instead of clamping down to a
/// lower estimate that would repeat the same oversize write every
/// interval.
const MIN_BYTES_PER_ADD_ESTIMATE: u64 = 48 * 1024;
const MAX_BYTES_PER_ADD_ESTIMATE: u64 = MAX_ARCHIVE_BYTES;

/// Estimated serialized length of one shard object: the bytes of the
/// file it was opened from (`base_len`, zero for a fresh empty object)
/// plus `recorded_functions` harvested since, at `bytes_per_add`
/// estimated bytes each. Saturating throughout: adversarial counts
/// estimate at `u64::MAX`, which every bound check refuses.
fn serialized_size_estimate(base_len: u64, recorded_functions: u64, bytes_per_add: u64) -> u64 {
    base_len.saturating_add(recorded_functions.saturating_mul(bytes_per_add))
}

/// Re-derives the per-add estimate from one measured serialization:
/// `measured_len` bytes were written for an object opened from a
/// `base_len`-byte file with `recorded_functions` adds since. The
/// observed average gains half again plus a fixed slack for interval
/// variance, clamped to the policy bounds above. With no recorded adds
/// there is nothing to measure and the current estimate stands.
///
/// Monotonicity: the very first measurement of a lineage
/// (`bytes_per_add_measured` false, i.e. `current` is still the
/// conservative prior) replaces the prior outright, down as well as
/// up, because the prior is a guess rather than evidence. Every later
/// measurement can only raise the estimate: a cheap or deduplicated
/// interval must never lower the reserve an earlier expensive interval
/// proved necessary, or the next expensive interval would be admitted
/// at the cheap interval's rate and overshoot again.
fn updated_bytes_per_add_estimate(
    current: u64,
    bytes_per_add_measured: bool,
    base_len: u64,
    measured_len: u64,
    recorded_functions: u64,
) -> u64 {
    if recorded_functions == 0 {
        return current;
    }
    let observed = measured_len.saturating_sub(base_len) / recorded_functions;
    let candidate = observed
        .saturating_add(observed / 2)
        .saturating_add(32 * 1024)
        .clamp(MIN_BYTES_PER_ADD_ESTIMATE, MAX_BYTES_PER_ADD_ESTIMATE);
    if bytes_per_add_measured {
        current.max(candidate)
    } else {
        candidate
    }
}

/// Folds one measured serialization of `state`'s current object into
/// its per-add estimate (see [`updated_bytes_per_add_estimate`]) and
/// latches the measured flag once a real interval has been measured.
/// Used for both successful saves and oversize writes refused after
/// the fact: the written length is evidence either way.
fn apply_measured_bytes_per_add_estimate(state: &mut ArchiveState, measured_len: u64) {
    let recorded_functions = state.stats.recorded_functions;
    state.bytes_per_add_estimate = updated_bytes_per_add_estimate(
        state.bytes_per_add_estimate,
        state.bytes_per_add_measured,
        state.base_len,
        measured_len,
        recorded_functions,
    );
    if recorded_functions > 0 {
        // Observability: what this save wrote per newly harvested pipeline.
        state.stats.measured_bytes_per_harvest = measured_len
            .saturating_sub(state.base_len)
            .checked_div(recorded_functions)
            .unwrap_or(0);
        state.bytes_per_add_measured = true;
    }
}

/// Whether one harvest into a shard object should be admitted.
///
/// An already-serialized object is refused first: `serialized` is latched
/// before the single permitted `serializeToURL` call and never cleared
/// (see [`ArchiveState::serialized`]), so an object still attached with the
/// latch set -- its save failed partway, or replacement failed -- can never
/// be persisted again, and every further add would grow in-memory state
/// with no persistence path. Successful saves are followed by the caller
/// replacing the object with a reopened, un-latched copy, so this refusal
/// does not affect the normal save/replace cycle. Past
/// [`MAX_HARVESTED_FUNCTIONS_PER_SHARD`] recorded adds the object is likewise
/// refused further harvests (see that constant); skipping is
/// correctness-neutral on both creation paths because creation already
/// succeeded before harvest.
///
/// The count cap alone does not bound the serialized file: a shard
/// object reopened from its just-saved file keeps every previously
/// harvested function, so the file relevant to the next save is the
/// base file's length plus this object's adds -- and at wr114 scale
/// (tens of thousands of recorded adds in one enumeration) that file
/// reached gigabytes in a single shard before any save validated its
/// size, so the first save attempt wrote a multi-gigabyte temp file
/// and was refused after the fact. Admission therefore also refuses a
/// harvest whose estimated serialized length (see
/// [`serialized_size_estimate`]) would exceed the harvest budget
/// ([`HARVEST_SIZE_BUDGET_BYTES`], 80% of [`MAX_ARCHIVE_BYTES`]):
/// the object stays saveable well inside the bound instead of growing
/// past it, and functions that do not fit this shard lineage simply
/// recompile next run, exactly like a harvest skipped at the count cap.
/// Every refused harvest is counted by the callers in
/// [`BinaryArchiveStats::skipped_harvests`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HarvestAdmission {
    Admit,
    SkipSerialized,
    SkipFull,
}

fn harvest_admission(
    serialized: bool,
    recorded_functions: u64,
    base_len: u64,
    bytes_per_add: u64,
) -> HarvestAdmission {
    if serialized {
        HarvestAdmission::SkipSerialized
    } else if recorded_functions >= MAX_HARVESTED_FUNCTIONS_PER_SHARD
        || serialized_size_estimate(
            base_len,
            recorded_functions.saturating_add(1),
            bytes_per_add,
        ) > HARVEST_SIZE_BUDGET_BYTES
    {
        HarvestAdmission::SkipFull
    } else {
        HarvestAdmission::Admit
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Sequence source for binary-archive trace lines. One sequence number is
/// allocated per traced interval (only when tracing is enabled) and shared
/// by its BEGIN/END pair, so pairs can be matched even when lines from
/// concurrent threads interleave in the output.
static ARCHIVE_TRACE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether env-gated binary-archive tracing is enabled
/// (`XENORA_BINARY_ARCHIVE_TRACE=1`, read once per process on first use,
/// mirroring [`current_shader_validation`]'s latching). When disabled,
/// [`BinaryArchiveTraceGuard::begin`] allocates no sequence number and
/// prints nothing.
pub(crate) fn binary_archive_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("XENORA_BINARY_ARCHIVE_TRACE").as_deref() == Ok("1"))
}

/// Apple `os_signpost` intervals (Instruments visibility) for the compile
/// and archive-creation paths. The log uses category `DynamicTracing`, so
/// `os_signpost_enabled` is true only while a performance tool records
/// (SDK `<os/signpost.h>`), and the process-lifetime handle is created
/// once via `_os_log_create` with the dso anchor below (the `os_log_create`
/// macro's `&__dso_handle`) and intentionally never released. `begin` is
/// the single enablement check per interval: the latched trace gate
/// first (no allocation, FFI, log creation, or id generation when off),
/// then one `os_signpost_enabled` call, then the generated id. Ids come
/// from `os_signpost_id_generate` because leaders for different pipeline
/// keys build in parallel and archive creation may run on several
/// threads. `Drop` emits END with the stored id, so every exit path
/// (`?`, early return, unwind) closes the interval; END does not
/// re-check enablement.
#[used]
static SIGNPOST_DSO: u8 = 0;

unsafe extern "C" {
    fn _os_log_create(
        dso: *mut c_void,
        subsystem: *const c_char,
        category: *const c_char,
    ) -> *mut c_void;
    fn os_signpost_enabled(log: *mut c_void) -> bool;
    fn os_signpost_id_generate(log: *mut c_void) -> u64;
    fn _os_signpost_emit_with_name_impl(
        dso: *mut c_void,
        log: *mut c_void,
        signpost_type: u8,
        signpost_id: u64,
        name: *const c_char,
        format: *const c_char,
        buf: *mut u8,
        size: u32,
    );
}

const SIGNPOST_INTERVAL_BEGIN: u8 = 1;
const SIGNPOST_INTERVAL_END: u8 = 2;

fn signpost_dso() -> *mut c_void {
    &raw const SIGNPOST_DSO as *mut c_void
}

fn signpost_log() -> *mut c_void {
    // Stored as an address: raw pointers are neither `Send` nor `Sync`
    // for the `OnceLock`, while `os_log_t` handles are thread-safe and
    // this one is process-lifetime.
    static LOG: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LOG.get_or_init(|| unsafe {
        _os_log_create(
            signpost_dso(),
            c"org.xenora.app".as_ptr(),
            c"DynamicTracing".as_ptr(),
        ) as usize
    }) as *mut c_void
}

fn signpost_emit(signpost_type: u8, signpost_id: u64, name: &CStr) {
    // SAFETY: `signpost_log` is process-lifetime and never null in
    // practice (checked by callers of the BEGIN/END pair's id path);
    // `name` is a `&'static CStr` and the empty format carries no
    // arguments. The buffer replicates the SDK macro's no-argument form
    // exactly: `__builtin_os_log_format_buffer_size("")` is 2 and the
    // packed bytes for an empty format are `00 00`, so a zeroed buffer
    // passed with size 2 matches `OS_LOG_CALL_WITH_FORMAT_NAME`. (A null
    // buffer with size 0 traps inside libsystem even while signposts are
    // enabled; the zeroed 2-byte form survives in both states.)
    let mut buf = [0u64; 1];
    unsafe {
        _os_signpost_emit_with_name_impl(
            signpost_dso(),
            signpost_log(),
            signpost_type,
            signpost_id,
            name.as_ptr(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast::<u8>(),
            2,
        );
    }
}

/// One `os_signpost` interval (see the note above). `id == 0`
/// (`OS_SIGNPOST_ID_NULL`, also what id generation returns while disabled)
/// is the inactive interval: construction and drop are then no-ops beyond
/// the latched-gate check.
pub(crate) struct SignpostInterval {
    id: u64,
    name: &'static CStr,
}

impl SignpostInterval {
    pub(crate) fn begin(name: &'static CStr) -> Self {
        if !binary_archive_trace_enabled() {
            return Self { id: 0, name };
        }
        let log = signpost_log();
        // SAFETY: `log` is the process-lifetime handle from `signpost_log`.
        let id = unsafe {
            if log.is_null() || !os_signpost_enabled(log) {
                0
            } else {
                os_signpost_id_generate(log)
            }
        };
        if id != 0 {
            signpost_emit(SIGNPOST_INTERVAL_BEGIN, id, name);
        }
        Self { id, name }
    }
}

impl Drop for SignpostInterval {
    fn drop(&mut self) {
        if self.id != 0 {
            signpost_emit(SIGNPOST_INTERVAL_END, self.id, self.name);
        }
    }
}

/// One traced binary-archive interval. Creation emits the BEGIN line,
/// drop emits the matching END line with the same sequence number, so a
/// pair is printed on every exit path (`?`, early return, unwind), not
/// only on success. Callers set the outcome explicitly: the default is
/// `incomplete` (the interval was left by a `?`/return/panic before the
/// success point), `err` means the underlying Metal call returned an
/// error, and `ok` is set only at the intended end of the interval,
/// after which callers `drop` the guard at that exact point.
///
/// Line shape:
/// `[binarch-trace] seq=N BEGIN label=<label> thread=<ThreadId> archive=<0x…|-> detail=<detail>`
/// `[binarch-trace] seq=N END label=<label> thread=<ThreadId> archive=<0x…|-> outcome=<outcome> detail=<detail>`
///
/// `archive` is the underlying `MTLBinaryArchive` object address (or a
/// comma-separated list for multi-shard intervals, `-` when no archive
/// is involved). Intervals are inclusive: `add_*` events nested inside a
/// `*_create` interval on the same thread are expected (harvest runs inside
/// creation, under the harvested shard's own lock); events for the same
/// archive from different threads, or a `serialize_to_url` interval
/// overlapping a `*_create` interval for the same archive, would mean that
/// shard's lock was not held across the operation.
pub(crate) struct BinaryArchiveTraceGuard {
    label: &'static str,
    seq: u64,
    thread: std::thread::ThreadId,
    archive: String,
    detail: String,
    outcome: String,
}

impl BinaryArchiveTraceGuard {
    pub(crate) fn begin(
        label: &'static str,
        archive: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let thread = std::thread::current().id();
        if !binary_archive_trace_enabled() {
            return Self {
                label,
                seq: 0,
                thread,
                archive: String::new(),
                detail: String::new(),
                outcome: String::new(),
            };
        }
        let seq = ARCHIVE_TRACE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        let archive = archive.into();
        let detail = detail.into();
        eprintln!(
            "[binarch-trace] seq={seq} BEGIN label={label} thread={thread:?} \
             archive={archive} detail={detail}"
        );
        Self {
            label,
            seq,
            thread,
            archive,
            detail,
            outcome: String::from("incomplete"),
        }
    }

    pub(crate) fn set_outcome(&mut self, outcome: &str) {
        if self.seq != 0 {
            outcome.clone_into(&mut self.outcome);
        }
    }
}

impl Drop for BinaryArchiveTraceGuard {
    fn drop(&mut self) {
        if self.seq == 0 {
            return;
        }
        eprintln!(
            "[binarch-trace] seq={} END label={} thread={:?} archive={} \
             outcome={} detail={}",
            self.seq, self.label, self.thread, self.archive, self.outcome, self.detail
        );
    }
}

/// Comma-separated underlying-object identities for `archives`, or `-`
/// for an empty slice. For trace details only.
pub(crate) fn archive_trace_identities(archives: &[PipelineBinaryArchive]) -> String {
    if !binary_archive_trace_enabled() {
        return String::new();
    }
    if archives.is_empty() {
        return String::from("-");
    }
    archives
        .iter()
        .map(|archive| archive.trace_identity())
        .collect::<Vec<_>>()
        .join(",")
}

/// Serialized-once gate for [`PipelineBinaryArchive::save_to_path`]: an
/// archive object whose `serializeToURL` was already attempted (the flag
/// is set immediately before the Metal call, so a successful serialize
/// followed by a failed validation/sync/rename also counts) must never
/// be serialized again. The attached-archive paths replace the object
/// with a reopened copy after every successful save
/// (`NativeCompute::replace_archive_after_save` in `compute.rs`), so a
/// rejection here means a failed save left the already-serialized object
/// attached, or replacement itself failed; the recovery is to detach and
/// reopen/reattach a fresh archive object.
fn ensure_not_serialized(serialized: bool) -> Result<(), MetalError> {
    if serialized {
        return Err(MetalError::new(
            "serializeToURL",
            "binary archive object was already serialized; \
             reopen or reattach a fresh archive object instead of serializing it twice",
        ));
    }
    Ok(())
}

/// Telemetry recorded for a [`PipelineBinaryArchive`] instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BinaryArchiveStats {
    /// Whether an existing archive file on disk was loaded when opening.
    pub opened_existing: bool,
    /// Number of compute pipeline builds that searched this archive.
    pub archive_lookups: u64,
    /// Number of render pipeline builds that searched this archive.
    pub render_lookups: u64,
    /// Number of functions explicitly added into this archive.
    pub recorded_functions: u64,
    /// Number of harvests refused by admission (already-serialized
    /// object, per-object count cap, or the estimated-size harvest
    /// budget in [`harvest_admission`]). Each refusal is a skipped add,
    /// correctness-neutral because creation already succeeded before
    /// harvest; the function simply recompiles on a later run.
    pub skipped_harvests: u64,
    /// Number of successful atomic saves performed via [`PipelineBinaryArchive::save_to_path`].
    pub save_count: u64,
    /// Number of asynchronous saves successfully enqueued for this shard
    /// object via [`PipelineBinaryArchive::enqueue_save_to_path`]. A queued
    /// save may still fail on the writer thread (then no `save_count` is
    /// recorded for it); coalesced and dropped enqueues are not counted here.
    pub queued_saves: u64,
    /// Number of asynchronous save enqueues dropped because the bounded
    /// writer queue was full ([`MAX_PENDING_ARCHIVE_SAVES`]). A drop loses
    /// no harvested functions -- the shard object stays unserialized and
    /// the next autosave interval retries -- it only defers persistence.
    pub dropped_saves: u64,
    /// Total bytes installed by successful saves (the sum of the written
    /// file lengths). With `recorded_functions` this gives the average
    /// bytes written per harvested pipeline.
    pub bytes_written: u64,
    /// Last measured serialized bytes per newly harvested pipeline:
    /// `(written_len - base) / adds since the previous save`, taken on the
    /// save that measured it. Zero until a save with adds has measured one.
    pub measured_bytes_per_harvest: u64,
    /// Cumulative wall time spent inside `serializeToURL` calls (autosave
    /// and inline finish-time saves alike).
    pub serialize_nanos: u64,
    /// Cumulative time spent waiting for this shard's lock in the save
    /// path: the persistence lock-contention figure.
    pub save_lock_wait_nanos: u64,
    /// Cumulative wall time of `MTLBinaryArchive` opens (lazy
    /// materialization and eager attach): archive load latency.
    pub load_nanos: u64,
    /// Number of archive opens measured in [`Self::load_nanos`].
    pub load_count: u64,
    /// Finish-time saves that skipped rewriting a shard whose file on disk
    /// already holds every harvested function: the unchanged-shard
    /// write-amplification figure.
    pub unchanged_save_skips: u64,
}

/// Adds every cumulative counter of `from` into `into`, OR-ing the
/// opened-from-disk latch. `queued_saves`/`dropped_saves` are excluded:
/// they are cumulative atomics on the inner, never folded (see
/// [`ArchiveState::stats_base`]).
fn merge_archive_stats(into: &mut BinaryArchiveStats, from: BinaryArchiveStats) {
    into.opened_existing |= from.opened_existing;
    into.archive_lookups = into.archive_lookups.saturating_add(from.archive_lookups);
    into.render_lookups = into.render_lookups.saturating_add(from.render_lookups);
    into.recorded_functions = into
        .recorded_functions
        .saturating_add(from.recorded_functions);
    into.skipped_harvests = into.skipped_harvests.saturating_add(from.skipped_harvests);
    into.save_count = into.save_count.saturating_add(from.save_count);
    into.bytes_written = into.bytes_written.saturating_add(from.bytes_written);
    into.measured_bytes_per_harvest = into
        .measured_bytes_per_harvest
        .max(from.measured_bytes_per_harvest);
    into.serialize_nanos = into.serialize_nanos.saturating_add(from.serialize_nanos);
    into.save_lock_wait_nanos = into
        .save_lock_wait_nanos
        .saturating_add(from.save_lock_wait_nanos);
    into.load_nanos = into.load_nanos.saturating_add(from.load_nanos);
    into.load_count = into.load_count.saturating_add(from.load_count);
    into.unchanged_save_skips = into
        .unchanged_save_skips
        .saturating_add(from.unchanged_save_skips);
}

/// Outcome of one finished asynchronous save, recorded on the shard by the
/// writer thread before the job is marked complete in the queue, so a
/// flush waiter that observes completion always sees this record.
/// Write-once: the first record for an object wins (a duplicate job for
/// the same already-serialized object must not overwrite the outcome of
/// the save that actually wrote the file).
pub(crate) struct CompletedArchiveSave {
    pub(crate) path: PathBuf,
    /// Bytes written on success, or `(operation, detail)` on failure --
    /// the same pair [`MetalError`] carries, kept as data so the record
    /// stays plain owned values.
    pub(crate) outcome: Result<u64, (&'static str, String)>,
}

/// Records `record` as the object's completed-save outcome unless one is
/// already present. Returns whether the record was stored.
fn record_completed_save(state: &mut ArchiveState, record: CompletedArchiveSave) -> bool {
    if state.completed_save.is_some() {
        return false;
    }
    state.completed_save = Some(record);
    true
}

/// Takes the save record the finish-time flush should answer from: a pending
/// completion the writer has not applied yet takes precedence, else the one
/// the writer already applied (see [`apply_completed_save_on_writer`]).
fn take_flushable_save(state: &mut ArchiveState) -> Option<CompletedArchiveSave> {
    state
        .completed_save
        .take()
        .or_else(|| state.applied_save.take())
}

/// Clones the shard's live archive object handle (brief lock; callers drop
/// the clone's lock before any Metal call on it). `None` when the shard is
/// lazily deferred/detached and has not been materialized yet: callers that
/// hold the shard lock materialize first (see `ensure_archive_object`);
/// lock-free callers (trace identities, `archives_array` under an already
/// held search guard) treat `None` as "not resident".
fn clone_archive_object(
    inner: &ArchiveInner,
) -> Option<Retained<ProtocolObject<dyn MTLBinaryArchive>>> {
    inner
        .archive
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|live| Retained::clone(&live.object))
}

type ArchiveArray = Retained<NSArray<ProtocolObject<dyn MTLBinaryArchive>>>;

/// A singleton search array belongs to exactly one live object. Swapping
/// the slot on detach or writer completion invalidates both together.
struct LiveArchive {
    object: Retained<ProtocolObject<dyn MTLBinaryArchive>>,
    search: Option<ArchiveArray>,
}

impl LiveArchive {
    fn new(object: Retained<ProtocolObject<dyn MTLBinaryArchive>>) -> Self {
        Self {
            object,
            search: None,
        }
    }
}

fn singleton_search_array(inner: &ArchiveInner) -> Option<ArchiveArray> {
    let mut slot = inner
        .archive
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let live = slot.as_mut()?;
    Some(Retained::clone(live.search.get_or_insert_with(|| {
        NSArray::from_retained_slice(std::slice::from_ref(&live.object))
    })))
}

/// Installs (`Some`) or drops (`None`) the shard's live archive object,
/// keeping the process-wide residency gauge in step with the slot. Every
/// mutation of [`ArchiveInner::archive`] goes through here (or is the
/// construction site), so the gauge counts resident `MTLBinaryArchive`
/// objects exactly.
fn install_archive_object(
    inner: &ArchiveInner,
    value: Option<Retained<ProtocolObject<dyn MTLBinaryArchive>>>,
) {
    let mut slot = inner
        .archive
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let was = slot.is_some();
    let is = value.is_some();
    let retired = std::mem::replace(&mut *slot, value.map(LiveArchive::new));
    drop(slot);
    drop(retired);
    if was != is {
        note_archive_residency(is);
    }
}

/// Result of [`open_or_create_archive_object`]: the archive object,
/// whether an existing file was loaded, and that file's length (zero
/// when none was loaded) for the caller's size-estimate base.
type OpenedArchiveObject = (Retained<ProtocolObject<dyn MTLBinaryArchive>>, bool, u64);

/// Opens (or creates, when `path` is absent/`None`) one bare
/// `MTLBinaryArchive` object, returning it, whether an existing file was
/// loaded, and that file's length (zero when none was loaded) for the
/// caller's size-estimate base. Same leaf/size validation as
/// [`PipelineBinaryArchive::open`]. A failure carries the quarantine
/// classification derived from the same evidence (see
/// [`ArchiveOpenFailure`]).
fn open_or_create_archive_object(
    device: &ProtocolObject<dyn MTLDevice>,
    path: Option<&Path>,
) -> Result<OpenedArchiveObject, ArchiveOpenFailure> {
    let mut opened_existing = false;
    let mut base_len = 0u64;
    autoreleasepool(|_| {
        let descriptor = MTLBinaryArchiveDescriptor::new();
        if let Some(archive_path) = path {
            let meta = inspect_leaf_path(archive_path, "open_or_create_archive")
                .map_err(|error| ArchiveOpenFailure::from_path_error(archive_path, error))?;
            if let Some(meta) = meta {
                if meta.len() > MAX_ARCHIVE_BYTES {
                    return Err(ArchiveOpenFailure {
                        error: MetalError::new(
                            "open_or_create_archive",
                            format!(
                                "archive file ({} bytes) exceeds {}-byte bound",
                                meta.len(),
                                MAX_ARCHIVE_BYTES
                            ),
                        ),
                        // Oversize is a policy refusal, not proof of
                        // corruption: never quarantined.
                        kind: OpenFailureKind::Unclassified,
                    });
                }
                let url = path_to_file_url(archive_path, "open_or_create_archive")
                    .map_err(|error| ArchiveOpenFailure::from_path_error(archive_path, error))?;
                descriptor.setUrl(Some(&url));
                opened_existing = true;
                base_len = meta.len();
            }
        }
        let archive = device
            .newBinaryArchiveWithDescriptor_error(&descriptor)
            .map_err(|error| {
                ArchiveOpenFailure::from_metal_error(&error, opened_existing.then_some(base_len))
            })?;
        Ok((archive, opened_existing, base_len))
    })
}

/// Materializes the shard's `MTLBinaryArchive` object from its remembered
/// source path when it is currently deferred/detached. Must be called with
/// `state` held: that lock is the singleflight (other searchers either
/// block on it in `lock_for_search` or skip this shard via try-lock), and
/// no other lock is taken before the leaf `archive` mutex on install.
/// Opening runs under `state` exactly like the reopen in
/// `apply_completed_periodic_save`. Failures latch `lazy_open_failed` (one
/// log line, no per-build retry) and leave the shard unloaded; searches
/// then miss on this shard and compile from source.
///
/// A failure classified as corruption (or an unclassifiable one that
/// already repeated [`OPEN_FAILURE_QUARANTINE_THRESHOLD`] times across
/// restarts) quarantines the shard file instead of only latching: the file
/// is renamed aside, a fresh empty archive is installed, and the original
/// path stays the save target so functions compiled on demand are harvested
/// into a rebuilt shard. A transient I/O failure never quarantines.
fn ensure_archive_object(inner: &ArchiveInner, state: &mut ArchiveState) -> bool {
    state.last_search = Instant::now();
    if inner
        .archive
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
    {
        return true;
    }
    if state.lazy_open_failed {
        return false;
    }
    let source = inner
        .source_path
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let started = Instant::now();
    let opened = open_or_create_archive_object(&inner.device, source.as_deref());
    state.stats.load_nanos = state
        .stats
        .load_nanos
        .saturating_add(elapsed_nanos(started.elapsed()));
    state.stats.load_count = state.stats.load_count.saturating_add(1);
    match opened {
        Ok((archive, opened_existing, base_len)) => {
            if let Some(path) = source.as_deref() {
                // A shard that opens is healthy again: forget any earlier
                // unclassified failure count so it cannot cause a later
                // quarantine.
                write_open_failure_count(path, 0);
            }
            state.stats.opened_existing |= opened_existing;
            state.base_len = base_len;
            state.quarantined = false;
            install_archive_object(inner, Some(archive));
            true
        }
        Err(failure) => {
            eprintln!(
                "xenora-metal: lazy binary archive open failed for {}: {} ({})",
                source
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<empty archive>".to_string()),
                failure.error,
                match failure.kind {
                    OpenFailureKind::Transient =>
                        "transient I/O failure; shard stays unloaded this session, file kept",
                    OpenFailureKind::Corrupt => "confirmed corrupt",
                    OpenFailureKind::Unclassified => "unclassified failure",
                }
            );
            let quarantined = source.as_deref().is_some_and(|path| {
                maybe_quarantine_after_open_failure(path, failure.kind, SystemTime::now())
            });
            if quarantined && let Some(fresh) = create_empty_archive_object(&inner.device) {
                install_archive_object(inner, Some(fresh));
                *inner
                    .source_path
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = source;
                state.base_len = 0;
                state.serialized = false;
                state.lazy_open_failed = false;
                state.quarantined = true;
                return true;
            }
            state.lazy_open_failed = true;
            false
        }
    }
}

/// Folds this object's counters into [`ArchiveState::stats_base`] and
/// resets them for the replacement object installed by a self-replacement
/// after a periodic save, so [`PipelineBinaryArchive::stats`] totals stay
/// monotonic. The queued/dropped counters are not folded: they are
/// cumulative atomics on the inner (see [`ArchiveState::stats_base`]).
fn fold_stats_for_replacement(state: &mut ArchiveState) {
    merge_archive_stats(&mut state.stats_base, state.stats);
    state.stats = BinaryArchiveStats {
        opened_existing: true,
        ..BinaryArchiveStats::default()
    };
}

/// Reopens the archive file at `path` on `device`, returning the fresh
/// (never-serialized) archive object. Same leaf/size validation as
/// [`PipelineBinaryArchive::open`].
fn reopen_archive_object(
    device: &ProtocolObject<dyn MTLDevice>,
    path: &Path,
) -> Result<Retained<ProtocolObject<dyn MTLBinaryArchive>>, MetalError> {
    let meta = inspect_leaf_path(path, "reopen_binary_archive_after_save")?.ok_or_else(|| {
        MetalError::new(
            "reopen_binary_archive_after_save",
            "archive file does not exist",
        )
    })?;
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(MetalError::new(
            "reopen_binary_archive_after_save",
            format!(
                "archive file ({} bytes) exceeds {}-byte bound",
                meta.len(),
                MAX_ARCHIVE_BYTES
            ),
        ));
    }
    autoreleasepool(|_| {
        let descriptor = MTLBinaryArchiveDescriptor::new();
        let url = path_to_file_url(path, "reopen_binary_archive_after_save")?;
        descriptor.setUrl(Some(&url));
        device
            .newBinaryArchiveWithDescriptor_error(&descriptor)
            .map_err(|error| {
                MetalError::new(
                    "newBinaryArchiveWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            })
    })
}

/// Collects a finished periodic save recorded on this shard, if any,
/// performing the serialize-once replacement in place: on success the
/// live archive object is swapped for a reopened copy of the file just
/// written (or a fresh empty archive if reopening fails, leaving the
/// harvested functions in the file on disk), counters are folded, and
/// harvesting resumes on the fresh object. On failure the shard is
/// latched `autosave_failed` and its (serialized) object stays attached,
/// exactly as a failed compute autosave behaves.
///
/// Must be called with `state` held. Reopening runs under that lock; it
/// happens at most once per periodic interval ∨ per shard, and builds on
/// other shards are unaffected while builds on this shard skip via
/// try-lock. Returns whether a completed save was collected.
fn apply_completed_periodic_save(inner: &ArchiveInner, state: &mut ArchiveState) -> bool {
    let Some(record) = state.completed_save.take() else {
        return false;
    };
    let saved_path = record.path.clone();
    match record.outcome {
        Ok(saved_len) => {
            // The replacement's size-estimate base: the just-written
            // file's length when the reopen succeeds, zero for the
            // fresh-empty fallback below (the file's functions are not
            // in that object).
            let mut replacement_base_len = 0u64;
            let replacement = match reopen_archive_object(&inner.device, &record.path) {
                Ok(fresh) => {
                    replacement_base_len = saved_len;
                    Some(fresh)
                }
                Err(error) => {
                    eprintln!(
                        "xenora-metal: reopening just-saved binary archive at {} failed: \
                         {error}; attaching a fresh empty archive instead",
                        record.path.display()
                    );
                    match PipelineBinaryArchive::create_empty(&inner.device) {
                        Ok(fresh) => clone_archive_object_from(&fresh.inner),
                        Err(error) => {
                            eprintln!(
                                "xenora-metal: creating a fresh binary archive failed too: \
                                 {error}; keeping the already-serialized archive attached \
                                 (periodic saves disabled for this shard)"
                            );
                            None
                        }
                    }
                }
            };
            if let Some(fresh) = replacement {
                fold_stats_for_replacement(state);
                state.serialized = false;
                state.base_len = replacement_base_len;
                state.quarantined = false;
                install_archive_object(inner, Some(fresh));
                *inner
                    .source_path
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(saved_path.clone());
            } else {
                state.autosave_failed = true;
            }
        }
        Err((operation, detail)) => {
            eprintln!(
                "xenora-metal: binary archive periodic save failed at {}: {} \
                 (periodic saves disabled for this shard until reattach)",
                record.path.display(),
                MetalError::new(operation, detail)
            );
            state.autosave_failed = true;
            // Release the dead shard's memory: the last successful save
            // on disk is intact (failed saves discard their temp file),
            // so install a fresh empty object instead of retaining the
            // full serialized archive in RAM with no persistence path.
            // Periodic saves stay disabled via latch above, but
            // harvesting must resume on the fresh object: fold+reset
            // the counters exactly like the success path, otherwise
            // the stale `recorded_functions` keeps `harvest_admission`
            // at SkipFull forever (fresh object, base 0, estimate from
            // the failed save) and even the finish-time save is
            // refused on the stale count -- the shard could never
            // persist again within the session.
            if let Ok(fresh) = PipelineBinaryArchive::create_empty(&inner.device) {
                let obj = clone_archive_object_from(&fresh.inner);
                fold_stats_for_replacement(state);
                state.serialized = false;
                state.base_len = 0;
                install_archive_object(inner, obj);
                *inner
                    .source_path
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
    }
    true
}

/// One bare, empty `MTLBinaryArchive` object for `device`, or `None` when
/// Metal refuses to create one.
fn create_empty_archive_object(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Option<Retained<ProtocolObject<dyn MTLBinaryArchive>>> {
    PipelineBinaryArchive::create_empty(device)
        .ok()
        .and_then(|fresh| clone_archive_object(&fresh.inner))
}

/// Applies a finished save on the writer thread: reopens the just-written
/// shard without holding any shard lock, then installs the replacement under
/// it.
///
/// This is the load that [`apply_completed_periodic_save`] used to run under
/// the search guard on a creation thread. The save job records its outcome and
/// calls this before clearing `save_pending`, so other threads keep coalescing
/// on the pending save until the fresh object is installed. The record moves to
/// [`ArchiveState::applied_save`], which the finish-time flush reads; the
/// autosave poll reads only `completed_save`, so it never reopens a shard this
/// function already replaced.
fn apply_completed_save_on_writer(inner: &ArchiveInner) {
    let record = {
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.completed_save.take()
    };
    let Some(record) = record else {
        return;
    };
    let saved_len = record.outcome.as_ref().ok().copied();
    // Reopen (or build the fallback) with no shard lock held.
    let replacement = match saved_len {
        Some(saved_len) => match reopen_archive_object(&inner.device, &record.path) {
            Ok(fresh) => Some((fresh, saved_len)),
            Err(error) => {
                eprintln!(
                    "xenora-metal: reopening just-saved binary archive at {} failed: \
                     {error}; attaching a fresh empty archive instead",
                    record.path.display()
                );
                create_empty_archive_object(&inner.device).map(|fresh| (fresh, 0))
            }
        },
        None => create_empty_archive_object(&inner.device).map(|fresh| (fresh, 0)),
    };
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match replacement {
        Some((fresh, base_len)) => {
            fold_stats_for_replacement(&mut state);
            state.serialized = false;
            state.base_len = base_len;
            state.quarantined = false;
            install_archive_object(inner, Some(fresh));
            *inner
                .source_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                saved_len.is_some().then(|| record.path.clone());
        }
        None => {
            eprintln!(
                "xenora-metal: creating a fresh binary archive failed too; keeping the \
                 already-serialized archive attached (periodic saves disabled for this shard)"
            );
            state.autosave_failed = true;
        }
    }
    if let Err((operation, detail)) = &record.outcome {
        eprintln!(
            "xenora-metal: binary archive periodic save failed at {}: {} \
             (periodic saves disabled for this shard until reattach)",
            record.path.display(),
            MetalError::new(*operation, detail.clone())
        );
        state.autosave_failed = true;
    }
    state.applied_save = Some(record);
}

/// Clone of a just-created archive object's handle (self-replacement
/// fallback path above).
fn clone_archive_object_from(
    inner: &ArchiveInner,
) -> Option<Retained<ProtocolObject<dyn MTLBinaryArchive>>> {
    clone_archive_object(inner)
}

/// Mutable per-shard state, guarded by [`ArchiveInner::state`]'s mutex.
struct ArchiveState {
    last_search: Instant,
    stats: BinaryArchiveStats,
    /// Cumulative telemetry of this shard object before its last
    /// self-replacement after a periodic save (see
    /// [`Self::fold_stats_for_replacement`]); merged back by
    /// [`PipelineBinaryArchive::stats`] so totals stay monotonic across
    /// replacements that happen inside [`ArchiveInner`]. The queued /
    /// dropped save counters are *not* folded here: they live in atomics
    /// on the inner and stay cumulative for its whole life.
    stats_base: BinaryArchiveStats,
    /// A periodic (render) autosave of this shard object failed; no
    /// further periodic saves are attempted for this object. Mirrors the
    /// compute path's per-shard failed flag in `compute.rs`.
    autosave_failed: bool,
    /// Serialized-once latch: set immediately before the (single)
    /// `serializeToURL` Metal call in [`PipelineBinaryArchive::save_to_path`]
    /// and never cleared for this object. Callers that save attached archives
    /// replace the whole wrapper with a reopened copy after a successful
    /// save (see `replace_archive_after_save` in `compute.rs`), so the
    /// replacement starts un-latched; a latched object still attached
    /// means its save failed partway or replacement failed, and a second
    /// serialize attempt is rejected with an error instead of calling
    /// Metal again on an already-serialized archive.
    serialized: bool,
    /// Finished asynchronous save for this object, awaiting collection by
    /// the autosave poll or the finish-time flush in `save_to_path`.
    /// `None` until the writer thread records it.
    completed_save: Option<CompletedArchiveSave>,
    /// Outcome of a completed save whose reopened replacement the writer
    /// thread already installed (see `apply_completed_save_on_writer`).
    /// Kept so the finish-time flush can still answer with the recorded
    /// outcome after the writer consumed `completed_save`; poll consumers
    /// (compute autosave) read only `completed_save` and never see it.
    applied_save: Option<CompletedArchiveSave>,
    /// A lazy (deferred/detached) shard's first materialization failed;
    /// don't retry the Metal open on every build (one log line per
    /// session per shard). Cleared by `detach_loaded_object_keeping_path`.
    lazy_open_failed: bool,
    /// The shard file was quarantined as corrupt and the resident object is
    /// the fresh empty rebuild target (see `ensure_archive_object`). Kept
    /// resident like `lazy_open_failed` shards: the idle trim must not
    /// detach a shard whose on-disk identity is still being rebuilt.
    /// Cleared when a healthy archive is opened or saved again.
    quarantined: bool,
    /// Serialized length of the file this shard object was opened from
    /// (zero for a fresh empty object): the base every size estimate
    /// for this object grows from, because a reopened archive keeps
    /// all previously harvested functions (see
    /// [`serialized_size_estimate`]). Updated on materialization, on
    /// self-replacement after a periodic save (successful reopen: the
    /// written length; fresh-empty fallback: zero), and after a
    /// successful inline save.
    base_len: u64,
    /// Adaptive per-add serialized-size estimate for this shard lineage
    /// (see [`updated_bytes_per_add_estimate`]); survives in-place
    /// self-replacements because it lives here rather than in the
    /// folded telemetry.
    bytes_per_add_estimate: u64,
    /// Whether `bytes_per_add_estimate` has been replaced by a measured
    /// interval at least once. While false the estimate is the
    /// conservative prior and the first measurement may replace it in
    /// either direction; once true, measurements only raise it (see
    /// [`updated_bytes_per_add_estimate`]) and the render path stops
    /// using the shortened unmeasured autosave interval. Note the
    /// compute path replaces whole wrappers after a save
    /// (`replace_archive_after_save` in `compute.rs`), which restarts
    /// both fields at the prior; the conservative prior is what bounds
    /// that path's first object, and no in-file state can survive a
    /// caller-side wrapper swap.
    bytes_per_add_measured: bool,
}

/// Shared inner of one binary-archive shard.
///
/// The wrapper is an `Arc` handle to this inner so a creation path can
/// clone the handle for its one selected shard under the brief global
/// `binary_archives` lock, drop that lock, and then serialize only against
/// threads using the *same* shard (through `state`'s mutex) while other
/// shards build in parallel. `shader_validation` is immutable after
/// construction and is read without the lock.
struct ArchiveInner {
    /// The live `MTLBinaryArchive` object. Behind its own mutex because a
    /// periodic save replaces it in place (with a reopened copy of the
    /// file just written) when a later shard-lock acquisition collects
    /// the writer's finished save; every use clones the `Retained` under
    /// this lock and drops it before calling Metal, so the lock is never
    /// held across a Metal call. Lock order is always `state` before this
    /// mutex (the search/serialize paths hold `state` throughout).
    ///
    /// `None` means lazily deferred/detached: no `MTLBinaryArchive` object
    /// is resident for this shard (see `PipelineBinaryArchive::deferred`
    /// and `detach_loaded_object_keeping_path`) until the next shard-lock
    /// acquisition materializes it from `source_path`. This is the
    /// retention cut: attaching 16 shards no longer makes 16 archives
    /// resident when each render build searches only its FNV-selected one.
    archive: std::sync::Mutex<Option<LiveArchive>>,
    /// File this shard was opened from / last saved to, remembered so a
    /// deferred/detached shard can materialize lazily. `None` for a purely
    /// in-memory archive. Written at construction and by the
    /// periodic-save replacement/detach paths, always under `state` or
    /// before the shard is shared.
    source_path: std::sync::Mutex<Option<PathBuf>>,
    /// Owning device, retained so a self-replacement can reopen the
    /// just-written file without the caller threading a device through
    /// the shard-lock helpers.
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    /// Opt-in periodic-save target for render harvests (see
    /// [`RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS`]); `None` unless the owner
    /// explicitly registered one (attach-from-paths in `compute.rs`).
    periodic_save_path: std::sync::Mutex<Option<PathBuf>>,
    shader_validation: bool,
    state: std::sync::Mutex<ArchiveState>,
    /// An asynchronous save job for this object is queued or running on
    /// the shared writer thread. Kept outside `state`'s mutex so enqueue
    /// never blocks on a shard lock held across a pipeline creation or a
    /// writer-thread serialize: `compare_exchange` failure means the
    /// in-flight save already covers this request (coalesced). Cleared by
    /// the writer job only after it records the completion in `state`.
    save_pending: AtomicBool,
    /// Successful async enqueues for this object (merged into
    /// [`BinaryArchiveStats::queued_saves`] by `stats()`).
    queued_saves: AtomicU64,
    /// Async enqueues dropped on queue overflow for this object (merged
    /// into [`BinaryArchiveStats::dropped_saves`] by `stats()`).
    dropped_saves: AtomicU64,
    /// Debounce stamp of the last periodic (render) autosave enqueue for
    /// this shard lineage, in [`archive_now_ms`] milliseconds (0 = never).
    /// On the inner -- not in `ArchiveState` -- so the floor survives the
    /// in-place self-replacement after a periodic save and needs no lock
    /// on the enqueue path (atomic load/store; a benign race between two
    /// harvests at most enqueues one coalesced extra save).
    last_periodic_save_enqueue_ms: AtomicU64,
}

// SAFETY: the `MTLBinaryArchive` object is only ever used by Metal calls
// made under the `state` mutex (add, serialize, and creation search via
// [`PipelineArchiveSearchGuard`]); the remaining shared accesses read
// fields that never mutate after construction (`archive` pointer identity
// for tracing, `shader_validation`). `state`'s own contents are only
// touched under its lock. `MTLBinaryArchive.h` documents no thread-safety
// of its own, so this interior lock is the serialization contract -- per
// shard, instead of one global mutex held across lookup+create+harvest.
// The cached NSArray is immutable, published under the same slot mutex
// and used with the same shard search lock as its sole archive object.
unsafe impl Send for ArchiveInner {}
unsafe impl Sync for ArchiveInner {}

impl Drop for ArchiveInner {
    fn drop(&mut self) {
        // Keep the process-wide residency gauge balanced for a shard that
        // is dropped while still holding its archive object (the attached
        // set being torn down without an explicit detach).
        let resident = self
            .archive
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if resident {
            note_archive_residency(false);
        }
    }
}

/// Counts one coalesced save request (a duplicate save suppressed by the
/// already queued/running save of the same shard object) and returns the
/// shared outcome value.
fn coalesced_save() -> ArchiveSaveEnqueue {
    RUNTIME_COUNTERS
        .coalesced_saves
        .fetch_add(1, Ordering::Relaxed);
    ArchiveSaveEnqueue::Coalesced
}

/// Result of offering one save to [`AsyncSaveQueue`] (or, by extension, to
/// [`PipelineBinaryArchive::enqueue_save_to_path`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArchiveSaveEnqueue {
    /// The job was accepted; the writer thread will run it.
    Queued,
    /// A job for the same shard object is already queued or running; the
    /// new request dropped into that save (it serializes the object as of
    /// write time, which includes everything harvested up to the latch).
    Coalesced,
    /// The bounded pending queue was full; the job was dropped and counted,
    /// never having run. The shard object was not serialized by it, so a
    /// later retry can still persist the same functions.
    DroppedFull,
}

/// One queued writer job: an opaque unit of work plus the shard-object key
/// it belongs to (the `ArchiveInner` address), used for per-shard
/// coalescing and for flush waits. Production jobs serialize one shard to
/// its path and record the completion on that shard; tests enqueue gated
/// closures to stand in for a slow writer.
struct QueuedArchiveSave {
    key: usize,
    run: Box<dyn FnOnce() + Send + 'static>,
}

#[derive(Default)]
struct AsyncSaveQueueState {
    pending: VecDeque<QueuedArchiveSave>,
    /// Keys with a job queued *or* running (coalescing + flush domain).
    in_flight: std::collections::HashSet<usize>,
    running: Option<usize>,
    spawned: bool,
    closed: bool,
    /// Join handle kept only so tests can `close` their own queue; the
    /// production shared queue's writer is detached for the process and
    /// this handle is never taken there.
    #[allow(dead_code)]
    writer_handle: Option<std::thread::JoinHandle<()>>,
    dropped: u64,
    coalesced: u64,
    finished: u64,
}

/// Single-writer asynchronous save queue.
///
/// One writer thread (spawned lazily on the first enqueue) drains jobs in
/// FIFO order, so shard serializations never run concurrently with each
/// other and a pipeline-build thread never waits on one: `enqueue` only
/// takes the queue mutex briefly. The pending (not-yet-started) count is
/// bounded by `capacity`; beyond it, jobs are dropped and counted rather
/// than blocking the caller. The writer thread is process-lifetime in
/// production (the shared queue below is never closed); `close` exists for
/// tests that build their own queue.
struct AsyncSaveQueue {
    state: std::sync::Mutex<AsyncSaveQueueState>,
    job_available: std::sync::Condvar,
    drained: std::sync::Condvar,
    capacity: usize,
}

impl AsyncSaveQueue {
    fn new(capacity: usize) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(AsyncSaveQueueState::default()),
            job_available: std::sync::Condvar::new(),
            drained: std::sync::Condvar::new(),
            capacity,
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, AsyncSaveQueueState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Offers `run` for `key` without ever blocking on a running job.
    fn enqueue(
        self: &std::sync::Arc<Self>,
        key: usize,
        run: Box<dyn FnOnce() + Send + 'static>,
    ) -> ArchiveSaveEnqueue {
        let mut state = self.lock_state();
        if state.in_flight.contains(&key) {
            state.coalesced = state.coalesced.saturating_add(1);
            return ArchiveSaveEnqueue::Coalesced;
        }
        if state.closed || state.pending.len() >= self.capacity {
            state.dropped = state.dropped.saturating_add(1);
            return ArchiveSaveEnqueue::DroppedFull;
        }
        state.in_flight.insert(key);
        state.pending.push_back(QueuedArchiveSave { key, run });
        if !state.spawned && !state.closed {
            state.spawned = true;
            let queue = std::sync::Arc::clone(self);
            state.writer_handle = Some(
                std::thread::Builder::new()
                    .name("xenora-archive-writer".to_string())
                    .spawn(move || queue.writer_loop())
                    .expect("spawn binary archive writer thread"),
            );
        }
        drop(state);
        self.job_available.notify_one();
        ArchiveSaveEnqueue::Queued
    }

    fn writer_loop(self: &std::sync::Arc<Self>) {
        // Pure background persistence: run the whole-shard serializes at
        // UTILITY QoS so they yield to guest/submitter/present/prewarm
        // threads under load (see `apply_archive_writer_qos`).
        apply_archive_writer_qos();
        loop {
            let job = {
                let mut state = self.lock_state();
                loop {
                    if let Some(job) = state.pending.pop_front() {
                        state.running = Some(job.key);
                        break job;
                    }
                    if state.closed {
                        return;
                    }
                    state = self
                        .job_available
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            let QueuedArchiveSave { key, run } = job;
            // A panicking job must not kill the writer or wedge its key
            // in `in_flight` (flush waiters would hang): count it finished,
            // clear the key, and keep draining. Production jobs record
            // their own outcome before returning, so a panic here means
            // the completion record is simply absent and the finish-time
            // path falls back to its inline attempt.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
            let mut state = self.lock_state();
            state.in_flight.remove(&key);
            state.running = None;
            state.finished = state.finished.saturating_add(1);
            drop(state);
            self.drained.notify_all();
        }
    }

    /// Waits until no job for `key` is queued or running. With `timeout`
    /// `None` this waits for the (finite) running job to finish; with a
    /// deadline it returns `false` when the budget expires first. Returns
    /// `true` when `key` is not in flight (never enqueued, dropped, or done).
    fn wait_for_key(&self, key: usize, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|limit| Instant::now() + limit);
        let mut state = self.lock_state();
        loop {
            if !state.in_flight.contains(&key) {
                return true;
            }
            match deadline {
                None => {
                    state = self
                        .drained
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return !state.in_flight.contains(&key);
                    }
                    let (next, waited) = self
                        .drained
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state = next;
                    if waited.timed_out() {
                        return !state.in_flight.contains(&key);
                    }
                }
            }
        }
    }

    /// Waits until the queue holds no pending job and none is running.
    #[cfg(test)]
    fn wait_for_drain(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|limit| Instant::now() + limit);
        let mut state = self.lock_state();
        loop {
            if state.pending.is_empty() && state.running.is_none() {
                return true;
            }
            match deadline {
                None => {
                    state = self
                        .drained
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return state.pending.is_empty() && state.running.is_none();
                    }
                    let (next, waited) = self
                        .drained
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state = next;
                    if waited.timed_out() {
                        return state.pending.is_empty() && state.running.is_none();
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.lock_state().dropped
    }

    #[cfg(test)]
    fn coalesced(&self) -> u64 {
        self.lock_state().coalesced
    }

    #[cfg(test)]
    fn finished(&self) -> u64 {
        self.lock_state().finished
    }

    /// Stops the writer after queued jobs drain and joins it. Production
    /// never closes the shared queue; tests close their own.
    #[cfg(test)]
    fn close(&self) {
        let handle = {
            let mut state = self.lock_state();
            state.closed = true;
            state.writer_handle.take()
        };
        self.job_available.notify_all();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// The process-wide save queue (capacity [`MAX_PENDING_ARCHIVE_SAVES`]).
/// Its writer thread spawns lazily on the first enqueue and lives for the
/// process: queued jobs hold their shard alive (`Arc<ArchiveInner>`), so
/// dropping the attached-archive set cannot cancel a write in flight, and
/// the explicit finish-time save flushes pending jobs synchronously (see
/// [`PipelineBinaryArchive::save_to_path`]).
fn shared_save_queue() -> std::sync::Arc<AsyncSaveQueue> {
    static QUEUE: std::sync::OnceLock<std::sync::Arc<AsyncSaveQueue>> = std::sync::OnceLock::new();
    std::sync::Arc::clone(QUEUE.get_or_init(|| AsyncSaveQueue::new(MAX_PENDING_ARCHIVE_SAVES)))
}

/// Bounded wrapper around a device-specific `MTLBinaryArchive` shard.
///
/// Cloning is cheap and intentional: clones are handles to the *same*
/// shard (same underlying archive object, same lock, same counters), not
/// independent copies. Creation paths clone the handle of their one
/// FNV-selected shard so they can drop the global archive-set lock before
/// creating, holding only that shard's lock across search+create+harvest.
pub struct PipelineBinaryArchive {
    inner: std::sync::Arc<ArchiveInner>,
}

impl Clone for PipelineBinaryArchive {
    fn clone(&self) -> Self {
        Self {
            inner: std::sync::Arc::clone(&self.inner),
        }
    }
}

/// Per-shard lock held across a creation-time archive search, the pipeline
/// creation that searches it, and the harvest that follows a successful
/// creation. While a guard is held no other thread adds to, serializes, or
/// searches the same shard; other shards are unaffected.
pub(crate) struct PipelineArchiveSearchGuard<'a> {
    archive: &'a PipelineBinaryArchive,
    state: std::sync::MutexGuard<'a, ArchiveState>,
}

impl<'a> PipelineArchiveSearchGuard<'a> {
    /// Records that a pipeline build searched this archive.
    pub(crate) fn record_render_lookup(&mut self) {
        self.state.stats.render_lookups = self.state.stats.render_lookups.saturating_add(1);
    }

    /// Harvests a successfully created render pipeline's functions into
    /// this shard (the caller holds this shard's lock).
    pub(crate) fn add_render_pipeline_functions(
        &mut self,
        descriptor: &MTLRenderPipelineDescriptor,
    ) -> Result<(), MetalError> {
        let identity = self.archive.trace_identity();
        let Some(archive) = clone_archive_object(&self.archive.inner) else {
            // Lazy open failed (latched in lock_for_search); skip harvest.
            return Ok(());
        };
        let result =
            add_render_pipeline_functions_locked(&archive, identity, &mut self.state, descriptor);
        // Periodic render save: this guard holds the shard lock across
        // the enqueue (which never waits on it — its own state check is
        // try-lock and skips while held, and the writer blocks on the
        // lock until the build drops the guard). Decision inputs come
        // from the held state, so no re-lock is attempted. See
        // `enqueue_periodic_save_if_due`.
        if result.is_ok() {
            let (recorded, serialized, failed, measured) = (
                self.state.stats.recorded_functions,
                self.state.serialized,
                self.state.autosave_failed,
                self.state.bytes_per_add_measured,
            );
            if self
                .archive
                .enqueue_periodic_save_if_due(recorded, serialized, failed, measured)
            {
                self.state.autosave_failed = true;
            }
        }
        result
    }
}

/// `add_compute_function` body run with the shard lock already held
/// (`state` is that lock's guard), so search-guard holders can harvest
/// without re-locking their own shard.
fn add_compute_function_locked(
    archive: &Retained<ProtocolObject<dyn MTLBinaryArchive>>,
    state: &mut ArchiveState,
    function: &ProtocolObject<dyn MTLFunction>,
) -> Result<(), MetalError> {
    if harvest_admission(
        state.serialized,
        state.stats.recorded_functions,
        state.base_len,
        state.bytes_per_add_estimate,
    ) != HarvestAdmission::Admit
    {
        state.stats.skipped_harvests = state.stats.skipped_harvests.saturating_add(1);
        return Ok(());
    }
    let identity = format!("{:p}", Retained::as_ptr(archive).cast::<std::ffi::c_void>());
    let mut trace = BinaryArchiveTraceGuard::begin(
        "add_compute",
        identity,
        format!("recorded_before={}", state.stats.recorded_functions),
    );
    let result = autoreleasepool(|_| {
        let descriptor = MTLComputePipelineDescriptor::new();
        descriptor.setComputeFunction(Some(function));
        let added = archive
            .addComputePipelineFunctionsWithDescriptor_error(&descriptor)
            .map_err(|error| {
                MetalError::new(
                    "addComputePipelineFunctionsWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            });
        trace.set_outcome(if added.is_ok() { "ok" } else { "err" });
        added?;
        state.stats.recorded_functions = state.stats.recorded_functions.saturating_add(1);
        Ok(())
    });
    drop(trace);
    result
}

/// `add_render_pipeline_functions` body run with the shard lock already
/// held (`state` is that lock's guard).
fn add_render_pipeline_functions_locked(
    archive: &Retained<ProtocolObject<dyn MTLBinaryArchive>>,
    identity: String,
    state: &mut ArchiveState,
    descriptor: &MTLRenderPipelineDescriptor,
) -> Result<(), MetalError> {
    if harvest_admission(
        state.serialized,
        state.stats.recorded_functions,
        state.base_len,
        state.bytes_per_add_estimate,
    ) != HarvestAdmission::Admit
    {
        state.stats.skipped_harvests = state.stats.skipped_harvests.saturating_add(1);
        return Ok(());
    }
    let mut trace = BinaryArchiveTraceGuard::begin(
        "add_render",
        identity,
        format!("recorded_before={}", state.stats.recorded_functions),
    );
    let result = autoreleasepool(|_| {
        let added = archive
            .addRenderPipelineFunctionsWithDescriptor_error(descriptor)
            .map_err(|error| {
                MetalError::new(
                    "addRenderPipelineFunctionsWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            });
        trace.set_outcome(if added.is_ok() { "ok" } else { "err" });
        added?;
        state.stats.recorded_functions = state.stats.recorded_functions.saturating_add(1);
        Ok(())
    });
    drop(trace);
    result
}

impl PipelineBinaryArchive {
    /// Creates an empty in-memory binary archive for `device`.
    pub fn create_empty(device: &ProtocolObject<dyn MTLDevice>) -> Result<Self, MetalError> {
        Self::open_or_create(device, None)
    }

    /// Opens an existing serialized binary archive from `path` after safety checks.
    pub fn open(device: &ProtocolObject<dyn MTLDevice>, path: &Path) -> Result<Self, MetalError> {
        let meta = inspect_leaf_path(path, "open_binary_archive")?
            .ok_or_else(|| MetalError::new("open_binary_archive", "archive file does not exist"))?;
        if meta.len() > MAX_ARCHIVE_BYTES {
            return Err(MetalError::new(
                "open_binary_archive",
                format!(
                    "archive file ({} bytes) exceeds {}-byte bound",
                    meta.len(),
                    MAX_ARCHIVE_BYTES
                ),
            ));
        }
        Self::open_or_create(device, Some(path))
    }

    /// Opens an existing archive at `path` if present, or creates an empty archive if absent.
    ///
    /// On failure nothing is attached and the error is returned. When the
    /// failure is a confirmed corruption of an existing shard (or an
    /// unclassifiable one that already repeated across restarts) the file
    /// is quarantined first (see [`ensure_archive_object`]), so the next
    /// run starts from a fresh shard instead of retrying the bad one; this
    /// call still fails, it never silently falls back to an empty archive.
    pub fn open_or_create(
        device: &ProtocolObject<dyn MTLDevice>,
        path: Option<&Path>,
    ) -> Result<Self, MetalError> {
        let _signpost = SignpostInterval::begin(c"archive_create");
        let shader_validation = current_shader_validation();
        let started = Instant::now();
        let (archive, opened_existing, base_len) = match open_or_create_archive_object(device, path)
        {
            Ok(opened) => opened,
            Err(failure) => {
                if let Some(path) = path {
                    maybe_quarantine_after_open_failure(path, failure.kind, SystemTime::now());
                }
                return Err(failure.error);
            }
        };
        let load_nanos = elapsed_nanos(started.elapsed());
        let inner = ArchiveInner {
            archive: std::sync::Mutex::new(Some(LiveArchive::new(archive))),
            source_path: std::sync::Mutex::new(path.map(|p| p.to_path_buf())),
            device: device.retain(),
            periodic_save_path: std::sync::Mutex::new(None),
            shader_validation,
            state: std::sync::Mutex::new(ArchiveState {
                last_search: Instant::now(),
                stats: BinaryArchiveStats {
                    opened_existing,
                    load_nanos,
                    load_count: 1,
                    ..BinaryArchiveStats::default()
                },
                stats_base: BinaryArchiveStats::default(),
                autosave_failed: false,
                serialized: false,
                completed_save: None,
                applied_save: None,
                lazy_open_failed: false,
                quarantined: false,
                base_len,
                bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
                bytes_per_add_measured: false,
            }),
            save_pending: AtomicBool::new(false),
            queued_saves: AtomicU64::new(0),
            dropped_saves: AtomicU64::new(0),
            last_periodic_save_enqueue_ms: AtomicU64::new(0),
        };
        // The object is resident from construction until the inner drops.
        note_archive_residency(true);
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// Creates a lazily-deferred shard for `path`: validates the leaf/size
    /// exactly like [`Self::open`] (absent file is fine, it will be created
    /// empty on first use) but does NOT create the `MTLBinaryArchive`
    /// object, so attaching many shards keeps only the eagerly-opened ones
    /// resident. The object materializes on the first shard-lock
    /// acquisition for this shard (`lock_for_search`/`try_lock_for_search`,
    /// direct adds, or a save), via [`ensure_archive_object`]. A Metal-open
    /// failure that eager attach would have surfaced is therefore deferred
    /// to first use, where it is logged once and the shard misses.
    pub(crate) fn deferred(
        device: &ProtocolObject<dyn MTLDevice>,
        path: &Path,
    ) -> Result<Self, MetalError> {
        // The existing file's length is the estimate base for when this
        // shard materializes (see `ensure_archive_object`, which
        // re-reads it then); validated against the bound here exactly
        // like `open`.
        let mut base_len = 0u64;
        if let Some(meta) = inspect_leaf_path(path, "deferred_binary_archive")? {
            if meta.len() > MAX_ARCHIVE_BYTES {
                return Err(MetalError::new(
                    "deferred_binary_archive",
                    format!(
                        "archive file ({} bytes) exceeds {}-byte bound",
                        meta.len(),
                        MAX_ARCHIVE_BYTES
                    ),
                ));
            }
            base_len = meta.len();
        }
        Ok(Self {
            inner: std::sync::Arc::new(ArchiveInner {
                archive: std::sync::Mutex::new(None),
                source_path: std::sync::Mutex::new(Some(path.to_path_buf())),
                device: device.retain(),
                periodic_save_path: std::sync::Mutex::new(None),
                shader_validation: current_shader_validation(),
                state: std::sync::Mutex::new(ArchiveState {
                    last_search: Instant::now(),
                    stats: BinaryArchiveStats::default(),
                    stats_base: BinaryArchiveStats::default(),
                    autosave_failed: false,
                    serialized: false,
                    completed_save: None,
                    applied_save: None,
                    lazy_open_failed: false,
                    quarantined: false,
                    base_len,
                    bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
                    bytes_per_add_measured: false,
                }),
                save_pending: AtomicBool::new(false),
                queued_saves: AtomicU64::new(0),
                dropped_saves: AtomicU64::new(0),
                last_periodic_save_enqueue_ms: AtomicU64::new(0),
            }),
        })
    }

    /// A cold dirty shard first goes through the existing single-writer
    /// queue. On success keep its path and counters without reopening it.
    pub(crate) fn trim_if_idle(&self, pressure: bool) {
        let Ok(mut state) = self.inner.state.try_lock() else {
            return;
        };
        if self.save_pending()
            || (!pressure && state.last_search.elapsed() < Duration::from_secs(15))
        {
            return;
        }
        // A failed lazy open or a quarantined shard is mid-recovery, not
        // idle-clean: keep it resident until it is opened or saved again.
        if state.lazy_open_failed || state.quarantined {
            return;
        }
        let periodic_path = self
            .inner
            .periodic_save_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(path) = periodic_path else {
            // A plain attach clears the periodic target, but the shard still
            // remembers the file it was opened from. A fully clean shard can
            // be detached through that source path: dropping the object
            // loses nothing because there are no unsaved harvests and no
            // pending or awaiting save. Never save to it from here -- only
            // the periodic target may be written by the idle trim.
            if state.serialized
                || state.completed_save.is_some()
                || state.stats.recorded_functions != 0
            {
                return;
            }
            let source = self
                .inner
                .source_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if source.is_none() {
                return;
            }
            install_archive_object(&self.inner, None);
            return;
        };
        if let Some(done) = state.completed_save.as_ref() {
            if done.path != path || done.outcome.is_err() {
                return;
            }
            let saved_len = match done.outcome {
                Ok(bytes) => bytes,
                Err(_) => return,
            };
            state.completed_save = None;
            state.base_len = saved_len;
            fold_stats_for_replacement(&mut state);
            state.serialized = false;
        }
        if state.serialized {
            return;
        }
        if state.stats.recorded_functions != 0 {
            if !state.autosave_failed
                && !binary_archive_autosave_disabled()
                && let Err(error) = self.enqueue_save_to_path(&path)
            {
                state.autosave_failed = true;
                eprintln!("xenora-metal: idle archive save failed: {error}");
            }
            return;
        }
        *self
            .inner
            .source_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
        install_archive_object(&self.inner, None);
    }

    /// Detaches the resident archive object, keeping `path` as the source
    /// to reopen from on next use. Only when clean: no save pending or
    /// awaiting collection and the object was not serialized (i.e. call
    /// it right after a successful save has been collected and the shard
    /// replaced, as the compute autosave poll does). Otherwise a no-op:
    /// dropping the object then would lose unsaved harvests or race the
    /// writer. Takes the shard lock blocking; callers must not already
    /// hold it (the compute poll calls it after its try-lock poll and
    /// wrapper replacement have released it).
    pub(crate) fn detach_loaded_object_keeping_path(&self, path: &Path) {
        let mut state = self.lock_state();
        if state.serialized || state.completed_save.is_some() || self.save_pending() {
            return;
        }
        *self
            .inner
            .source_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path.to_path_buf());
        install_archive_object(&self.inner, None);
        state.lazy_open_failed = false;
    }

    /// Returns whether shader validation was active when this archive was opened.
    pub fn shader_validation(&self) -> bool {
        self.inner.shader_validation
    }

    /// Returns accumulated lookup, recording, and save counters,
    /// including telemetry folded across in-place self-replacements
    /// after periodic saves (see [`ArchiveState::stats_base`]).
    pub fn stats(&self) -> BinaryArchiveStats {
        let state = self.lock_state();
        let mut stats = state.stats;
        merge_archive_stats(&mut stats, state.stats_base);
        drop(state);
        stats.queued_saves = self.inner.queued_saves.load(Ordering::Relaxed);
        stats.dropped_saves = self.inner.dropped_saves.load(Ordering::Relaxed);
        stats
    }

    /// Registers (or clears, with `None`) the periodic-save target for
    /// render harvests into this shard. Opt-in only: the
    /// attach-from-paths setup in `compute.rs` registers one path per
    /// shard; plain attaches clear it. While registered, reaching
    /// [`RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS`] recorded render functions
    /// enqueues an asynchronous whole-shard save (see
    /// [`Self::maybe_enqueue_periodic_render_save`]).
    pub(crate) fn set_periodic_save_path(&self, path: Option<PathBuf>) {
        *self
            .inner
            .periodic_save_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    /// Enqueues a periodic save of this shard when the render harvest
    /// interval has been reached (see [`render_autosave_due`]). Called
    /// after a successful render harvest; never blocks (the enqueue's
    /// shard-lock check is best-effort try-lock, and the writer queue
    /// drops instead of blocking when full) and never fails the build:
    /// enqueue errors latch the shard's `autosave_failed` flag and are
    /// logged. The finished write is collected and the shard reopened
    /// by [`apply_completed_periodic_save`] at the next shard-lock
    /// acquisition ([`Self::lock_for_search`] /
    /// [`Self::try_lock_for_search`]).
    pub(crate) fn maybe_enqueue_periodic_render_save(&self) {
        // Best-effort snapshot: when the shard lock is contended (another
        // build, or the writer mid-serialize) skip this harvest's check;
        // the interval is still crossed and the next harvest retries.
        let Ok(state) = self.inner.state.try_lock() else {
            return;
        };
        let (recorded, serialized, failed, measured) = (
            state.stats.recorded_functions,
            state.serialized,
            state.autosave_failed,
            state.bytes_per_add_measured,
        );
        drop(state);
        self.enqueue_periodic_save_if_due(recorded, serialized, failed, measured);
    }

    /// [`Self::maybe_enqueue_periodic_render_save`] for callers that
    /// already hold the shard lock (the search guard across a render
    /// harvest): the decision inputs are read from the held state, so no
    /// re-lock is attempted.
    /// Returns whether an enqueue was attempted and failed validation
    /// (callers holding the shard lock latch `autosave_failed` from the
    /// held state; uncontended callers latch it via try-lock here).
    pub(crate) fn enqueue_periodic_save_if_due(
        &self,
        recorded_functions: u64,
        serialized: bool,
        autosave_failed: bool,
        bytes_per_add_measured: bool,
    ) -> bool {
        let path = self
            .inner
            .periodic_save_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(path) = path else { return false };
        let due = render_autosave_due(
            recorded_functions,
            serialized,
            self.save_pending(),
            autosave_failed,
            true,
            binary_archive_autosave_disabled(),
            bytes_per_add_measured,
        );
        if !due {
            return false;
        }
        // Debounce (see [`RENDER_ARCHIVE_AUTOSAVE_MIN_INTERVAL_MS`]): the
        // count interval firing is not enough -- a whole-shard serialize
        // enqueues at most once per floor window per shard lineage. The
        // stamp is taken before the enqueue so concurrent harvests see
        // the window closed even while this call is in flight; a skipped
        // harvest retries on the next one after the window opens (the
        // recorded count still satisfies `render_autosave_due`).
        let now_ms = archive_now_ms();
        let last_enqueue_ms = self
            .inner
            .last_periodic_save_enqueue_ms
            .load(Ordering::Relaxed);
        if !periodic_save_debounce_due(last_enqueue_ms, now_ms) {
            return false;
        }
        self.inner
            .last_periodic_save_enqueue_ms
            .store(now_ms.max(1), Ordering::Relaxed);
        match self.enqueue_save_to_path_with(&path, true) {
            Ok(_) => false,
            Err(error) => {
                eprintln!(
                    "xenora-metal: binary archive periodic save enqueue failed at {}: \
                     {error} (periodic saves disabled for this shard until reattach)",
                    path.display()
                );
                // Best-effort latch; a caller holding the shard lock
                // latches from its held state instead (returned `true`).
                if let Ok(mut state) = self.inner.state.try_lock() {
                    state.autosave_failed = true;
                }
                true
            }
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ArchiveState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Locks this shard for a creation-time search: hold the returned guard
    /// across the archive search (pipeline creation), any harvest after a
    /// successful creation, and building/using an `NSArray` containing this
    /// archive for that search. Other shards' guards are independent.
    pub(crate) fn lock_for_search(&self) -> PipelineArchiveSearchGuard<'_> {
        let mut state = self.lock_state();
        // A finished periodic render save is installed by the writer thread
        // (see `apply_completed_save_on_writer`), never here: reopening a
        // saved shard under this guard would stall a creation thread on a
        // disk load. Lazy shards materialize here, under the shard lock
        // (singleflight).
        ensure_archive_object(&self.inner, &mut state);
        PipelineArchiveSearchGuard {
            archive: self,
            state,
        }
    }

    /// Non-blocking form of [`Self::lock_for_search`]: `None` when this
    /// shard's lock is currently held (by a creation search, a harvest, or
    /// the writer thread serializing this shard), so the caller can search
    /// the remaining settled/loaded shards instead of waiting on this one.
    /// Skipping a contended shard is a search miss for that shard only;
    /// pipeline creation itself still proceeds from source.
    pub(crate) fn try_lock_for_search(&self) -> Option<PipelineArchiveSearchGuard<'_>> {
        let mut state = self.inner.state.try_lock().ok()?;
        // Same rule as `lock_for_search`: the writer installs finished saves;
        // this guard only materializes a deferred shard.
        ensure_archive_object(&self.inner, &mut state);
        Some(PipelineArchiveSearchGuard {
            archive: self,
            state,
        })
    }

    /// Locks every shard in slice order (the legacy full-search fallback).
    /// Ascending attach order matches
    /// [`Self::compile_compute_pipeline_with_archives`], so concurrent
    /// multi-shard lockers cannot deadlock each other; single-shard holders
    /// never wait on a second shard while holding theirs.
    pub(crate) fn lock_all_for_search(archives: &[Self]) -> Vec<PipelineArchiveSearchGuard<'_>> {
        archives.iter().map(Self::lock_for_search).collect()
    }

    /// Non-blocking multi-shard form of [`Self::lock_all_for_search`]:
    /// locks, in attach order, only the shards whose lock is free right
    /// now, returning each acquired guard with its shard index. Contended
    /// shards (a search or the writer's serialize in progress on them) are
    /// skipped -- the caller searches the acquired shards only. Because
    /// acquisition never waits, this cannot deadlock against a blocking
    /// locker, and acquired guards keep attach order.
    pub(crate) fn try_lock_all_for_search(
        archives: &[Self],
    ) -> Vec<(usize, PipelineArchiveSearchGuard<'_>)> {
        archives
            .iter()
            .enumerate()
            .filter_map(|(index, archive)| {
                archive.try_lock_for_search().map(|guard| (index, guard))
            })
            .collect()
    }

    /// Underlying `MTLBinaryArchive` object address, stable for this
    /// object across Rust moves of the wrapper (unlike the wrapper's own
    /// address inside a `Vec`). For binary-archive trace lines only.
    pub(crate) fn trace_identity(&self) -> String {
        match clone_archive_object(&self.inner) {
            Some(archive) => format!(
                "{:p}",
                Retained::as_ptr(&archive).cast::<std::ffi::c_void>()
            ),
            None => String::from("lazy"),
        }
    }

    /// Records the compiled machine code for `function` into this archive.
    pub fn add_compute_function(
        &mut self,
        function: &ProtocolObject<dyn MTLFunction>,
    ) -> Result<(), MetalError> {
        let mut state = self.lock_state();
        ensure_archive_object(&self.inner, &mut state);
        let Some(archive) = clone_archive_object(&self.inner) else {
            return Ok(());
        };
        add_compute_function_locked(&archive, &mut state, function)
    }

    /// Records the compiled machine code for the render pipeline described by
    /// `descriptor` into this archive.
    ///
    /// Mirrors [`Self::add_compute_function`]: on success it increments
    /// `recorded_functions`. The prepared-render path harvests through
    /// [`PipelineArchiveSearchGuard::add_render_pipeline_functions`] after a
    /// successful creation, under the shard lock it already holds across
    /// the creation search; render lookups are counted there too, not by
    /// this method.
    pub fn add_render_pipeline_functions(
        &mut self,
        descriptor: &MTLRenderPipelineDescriptor,
    ) -> Result<(), MetalError> {
        let identity = self.trace_identity();
        let mut state = self.lock_state();
        ensure_archive_object(&self.inner, &mut state);
        let Some(archive) = clone_archive_object(&self.inner) else {
            return Ok(());
        };
        let result =
            add_render_pipeline_functions_locked(&archive, identity, &mut state, descriptor);
        drop(state);
        if result.is_ok() {
            self.maybe_enqueue_periodic_render_save();
        }
        result
    }

    /// Returns an `NSArray` containing only this archive, for use with
    /// `MTLPipelineDescriptor::setBinaryArchives`. A caller using the array
    /// for a creation-time search must hold this shard's search lock
    /// ([`Self::lock_for_search`]) across that search.
    pub fn as_archives_array(&self) -> Retained<NSArray<ProtocolObject<dyn MTLBinaryArchive>>> {
        // Only the object slot is locked; callers may hold the state guard.
        singleton_search_array(&self.inner).unwrap_or_else(|| NSArray::from_slice(&[]))
    }

    /// Returns an `NSArray` containing every archive in `archives`, in order,
    /// for use with `MTLPipelineDescriptor::setBinaryArchives`. An empty
    /// slice produces an empty array; callers should only call
    /// `setBinaryArchives` when at least one archive is attached. A caller
    /// using the array for a creation-time search must hold every included
    /// shard's search lock across that search.
    pub fn archives_array(
        archives: &[Self],
    ) -> Retained<NSArray<ProtocolObject<dyn MTLBinaryArchive>>> {
        // The selected-shard render probe needs no temporary vector.
        if let [archive] = archives {
            return archive.as_archives_array();
        }
        // Deferred shards are skipped (search callers hold search guards,
        // which materialized their shards before calling this).
        let archive_objs: Vec<Retained<ProtocolObject<dyn MTLBinaryArchive>>> = archives
            .iter()
            .filter_map(|archive| clone_archive_object(&archive.inner))
            .collect();
        NSArray::from_retained_slice(&archive_objs)
    }

    /// Builds a compute pipeline state searching the archives in `archives`.
    ///
    /// The search is non-blocking per shard: shards whose lock is held
    /// (by a concurrent creation, or by the archive writer serializing
    /// that shard) are skipped for this build and only the acquired
    /// shards are searched, so a build never waits behind a whole-shard
    /// write. When every shard is contended the pipeline is created
    /// without searching any archive -- a miss, compiled from source.
    /// Each *searched* archive records one archive lookup, matching the
    /// single-archive [`Self::compile_compute_pipeline`] counter when the
    /// slice has one element and it is uncontended. Fails without creating
    /// a pipeline when the slice is empty rather than silently compiling
    /// without any archive.
    pub fn compile_compute_pipeline_with_archives(
        device: &ProtocolObject<dyn MTLDevice>,
        function: &ProtocolObject<dyn MTLFunction>,
        archives: &mut [Self],
    ) -> Result<Retained<ProtocolObject<dyn MTLComputePipelineState>>, MetalError> {
        if archives.is_empty() {
            return Err(MetalError::new(
                "compile_compute_pipeline_with_archives",
                "no binary archives attached",
            ));
        }
        autoreleasepool(|_| {
            // Try-lock every shard in attach order (never waits, so no
            // deadlock against blocking lockers); hold the acquired
            // shards' locks across the search as before.
            let mut guards: Vec<(usize, PipelineArchiveSearchGuard<'_>)> =
                Self::try_lock_all_for_search(archives);
            let trace = binary_archive_trace_enabled().then(|| {
                BinaryArchiveTraceGuard::begin(
                    "compute_create",
                    if guards.is_empty() {
                        "-".to_owned()
                    } else {
                        guards
                            .iter()
                            .map(|(_, guard)| guard.archive.trace_identity())
                            .collect::<Vec<_>>()
                            .join(",")
                    },
                    format!("attached={}", guards.len()),
                )
            });
            let descriptor = MTLComputePipelineDescriptor::new();
            descriptor.setComputeFunction(Some(function));
            let ns_archives = if guards.is_empty() {
                None
            } else if let [(_, guard)] = guards.as_slice() {
                let array = guard.archive.as_archives_array();
                descriptor.setBinaryArchives(Some(&array));
                Some(array)
            } else {
                let searched_objs: Vec<Retained<ProtocolObject<dyn MTLBinaryArchive>>> = guards
                    .iter()
                    .filter_map(|(_, guard)| clone_archive_object(&guard.archive.inner))
                    .collect();
                let array = NSArray::from_retained_slice(&searched_objs);
                descriptor.setBinaryArchives(Some(&array));
                Some(array)
            };
            for (_, guard) in guards.iter_mut() {
                guard.state.stats.archive_lookups =
                    guard.state.stats.archive_lookups.saturating_add(1);
            }
            // Archive-hit probe + bounded miss build (the PSO gate split):
            // when at least one shard was searched, first try the same
            // creation with `FailOnBinaryArchiveMiss` and no permit — a
            // hit loads from the archive and stays unthrottled. Any probe
            // error (a miss, or an unrelated creation failure, which the
            // retry below reproduces deterministically) falls through to
            // the build under the miss-build semaphore, still searching
            // the same held shards. When no shard could be searched the
            // creation compiles from source by definition, so it takes
            // the permit directly.
            let create_compute = |options: MTLPipelineOption| {
                device
                    .newComputePipelineStateWithDescriptor_options_reflection_error(
                        &descriptor,
                        options,
                        None,
                    )
                    .map_err(|error| {
                        MetalError::new(
                            "newComputePipelineStateWithDescriptor",
                            error.localizedDescription().to_string(),
                        )
                    })
            };
            let created = if guards.is_empty() {
                // No shard could be searched: this creation compiles from
                // source by definition.
                RUNTIME_COUNTERS
                    .source_compiles
                    .fetch_add(1, Ordering::Relaxed);
                let _miss_permit = acquire_miss_build_permit();
                create_compute(MTLPipelineOption::None)
            } else {
                RUNTIME_COUNTERS.probes.fetch_add(1, Ordering::Relaxed);
                match create_compute(MTLPipelineOption::FailOnBinaryArchiveMiss) {
                    Ok(pipeline) => {
                        RUNTIME_COUNTERS.cache_hits.fetch_add(1, Ordering::Relaxed);
                        Ok(pipeline)
                    }
                    Err(_) => {
                        // The probe is the hit/miss discriminator: a probe
                        // error is treated as a miss and rebuilt from source.
                        RUNTIME_COUNTERS
                            .source_compiles
                            .fetch_add(1, Ordering::Relaxed);
                        let _miss_permit = acquire_miss_build_permit();
                        create_compute(MTLPipelineOption::None)
                    }
                }
            };
            if let Some(mut trace) = trace {
                trace.set_outcome(if created.is_ok() { "ok" } else { "err" });
            }
            drop(ns_archives);
            drop(guards);
            created
        })
    }

    /// Builds a compute pipeline state searching this binary archive first.
    pub fn compile_compute_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        function: &ProtocolObject<dyn MTLFunction>,
    ) -> Result<Retained<ProtocolObject<dyn MTLComputePipelineState>>, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.lock_state();
            apply_completed_periodic_save(&self.inner, &mut state);
            ensure_archive_object(&self.inner, &mut state);
            let descriptor = MTLComputePipelineDescriptor::new();
            descriptor.setComputeFunction(Some(function));
            let archives = singleton_search_array(&self.inner);
            if let Some(archives) = &archives {
                descriptor.setBinaryArchives(Some(archives));
            }
            state.stats.archive_lookups = state.stats.archive_lookups.saturating_add(1);
            // Same hit-probe / bounded-miss split as
            // `compile_compute_pipeline_with_archives`: a searched archive
            // that hits loads without a permit; a miss (or no resident
            // archive object to search) builds from source under the
            // miss-build semaphore. The shard `state` lock stays held
            // across both attempts, preserving the per-shard archive
            // serialization contract; permit acquisition is always after
            // the shard lock, never before it.
            let create_compute = |options: MTLPipelineOption| {
                device
                    .newComputePipelineStateWithDescriptor_options_reflection_error(
                        &descriptor,
                        options,
                        None,
                    )
                    .map_err(|error| {
                        MetalError::new(
                            "newComputePipelineStateWithDescriptor",
                            error.localizedDescription().to_string(),
                        )
                    })
            };
            let created = match archives {
                Some(_) => {
                    RUNTIME_COUNTERS.probes.fetch_add(1, Ordering::Relaxed);
                    match create_compute(MTLPipelineOption::FailOnBinaryArchiveMiss) {
                        Ok(pipeline) => {
                            RUNTIME_COUNTERS.cache_hits.fetch_add(1, Ordering::Relaxed);
                            Ok(pipeline)
                        }
                        Err(_) => {
                            RUNTIME_COUNTERS
                                .source_compiles
                                .fetch_add(1, Ordering::Relaxed);
                            let _miss_permit = acquire_miss_build_permit();
                            create_compute(MTLPipelineOption::None)
                        }
                    }
                }
                None => {
                    RUNTIME_COUNTERS
                        .source_compiles
                        .fetch_add(1, Ordering::Relaxed);
                    let _miss_permit = acquire_miss_build_permit();
                    create_compute(MTLPipelineOption::None)
                }
            };
            drop(state);
            created
        })
    }

    pub(crate) fn same_shard(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Queue key identifying this shard object in the writer queue: the
    /// `ArchiveInner` address, stable across wrapper clones/moves.
    fn inner_key(&self) -> usize {
        std::sync::Arc::as_ptr(&self.inner) as usize
    }

    /// Whether an asynchronous save for this shard object is queued or
    /// running on the writer thread. Lock-free; never waits on the shard.
    pub(crate) fn save_pending(&self) -> bool {
        self.inner.save_pending.load(Ordering::Acquire)
    }

    /// Takes this object's finished asynchronous save, if the writer has
    /// recorded one. Non-blocking (`try_lock`): while the shard lock is
    /// held -- by the writer recording the outcome, or by a concurrent
    /// creation search -- this returns `None` and a later poll collects
    /// the record. The compute autosave poll uses this to perform the
    /// reopen-and-replace step on a build thread *after* the write, so
    /// the write itself never runs on a build thread.
    pub(crate) fn poll_completed_save(&self) -> Option<CompletedArchiveSave> {
        let mut state = self.inner.state.try_lock().ok()?;
        state.completed_save.take()
    }

    /// Enqueues an asynchronous save of this archive to `path` on the
    /// shared writer thread and returns immediately.
    ///
    /// The cheap path checks (leaf symlink refusal, parent directory,
    /// file name) run synchronously here so bad-path errors surface at
    /// enqueue time, exactly as the inline save reported them; the writer
    /// re-validates before writing. Everything expensive -- the shard
    /// lock held across `serializeToURL`, the temp-file sync, and the
    /// rename -- runs on the writer thread and is recorded as a
    /// [`CompletedArchiveSave`] for [`Self::poll_completed_save`] (or for
    /// the finish-time flush in [`Self::save_to_path`]) to collect.
    /// Functions harvested between enqueue and the writer's latch are
    /// included in the write; harvests after the latch are refused by the
    /// usual serialized-once admission rule until the caller replaces
    /// this object with a reopened copy.
    ///
    /// Never blocks on a running write: if a save for this object is
    /// already queued/running the request coalesces into it
    /// ([`ArchiveSaveEnqueue::Coalesced`]); if the bounded writer queue
    /// ([`MAX_PENDING_ARCHIVE_SAVES`]) is full the request is dropped and
    /// counted ([`ArchiveSaveEnqueue::DroppedFull`],
    /// [`BinaryArchiveStats::dropped_saves`]) with the object left
    /// unserialized for a later retry.
    pub(crate) fn enqueue_save_to_path(
        &self,
        path: &Path,
    ) -> Result<ArchiveSaveEnqueue, MetalError> {
        self.enqueue_save_to_path_with(path, false)
    }

    /// [`Self::enqueue_save_to_path`] with `apply_on_writer`: when true, the
    /// writer thread installs the reopened replacement itself after the
    /// serialize (see [`apply_completed_save_on_writer`]) instead of leaving
    /// the reopen to whichever thread next takes the shard lock. Used by the
    /// render periodic save, whose reopen used to run under the search guard
    /// on a creation thread.
    fn enqueue_save_to_path_with(
        &self,
        path: &Path,
        apply_on_writer: bool,
    ) -> Result<ArchiveSaveEnqueue, MetalError> {
        validate_save_target(path)?;
        // A save is already queued/running (or the writer is installing its
        // replacement): coalesce before looking at the shard state. During
        // the writer's unlocked reopen the shard is still latched serialized,
        // so the check below would otherwise report an error for work that
        // this pending save already covers.
        if self.save_pending() {
            return Ok(coalesced_save());
        }
        // Best-effort synchronous short-circuits when the shard lock is
        // free: an already-recorded completion covers this request, and
        // an already-serialized object fails here with the same error the
        // inline save would return. When the lock is contended (creation
        // in progress, or the writer mid-serialize) skip the check -- the
        // writer's own latch/record logic resolves those cases, and the
        // outcome is collected through the completion record.
        if let Ok(state) = self.inner.state.try_lock() {
            if state.completed_save.is_some() {
                return Ok(coalesced_save());
            }
            ensure_not_serialized(state.serialized)?;
        }
        if self
            .inner
            .save_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(coalesced_save());
        }
        let inner = std::sync::Arc::clone(&self.inner);
        let job_path = path.to_path_buf();
        let job: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            let outcome = serialize_shard_to_path(&inner, &job_path)
                .map_err(|error| (error.operation, error.detail));
            {
                let mut state = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                record_completed_save(
                    &mut state,
                    CompletedArchiveSave {
                        path: job_path,
                        outcome,
                    },
                );
            }
            if apply_on_writer {
                apply_completed_save_on_writer(&inner);
            }
            // Clear the pending flag only after the completion record is
            // stored (and any writer-side replacement installed), so flush
            // waiters that observe the flag clearing (or the queue key
            // disappearing right after) always find it.
            inner.save_pending.store(false, Ordering::Release);
        });
        match shared_save_queue().enqueue(self.inner_key(), job) {
            ArchiveSaveEnqueue::Queued => {
                self.inner.queued_saves.fetch_add(1, Ordering::Relaxed);
                Ok(ArchiveSaveEnqueue::Queued)
            }
            ArchiveSaveEnqueue::Coalesced => {
                // Another job for this object is already in flight (the
                // flag CAS normally makes this unreachable); the dropped
                // closure recorded nothing, so clear the flag we set.
                self.inner.save_pending.store(false, Ordering::Release);
                Ok(coalesced_save())
            }
            ArchiveSaveEnqueue::DroppedFull => {
                self.inner.save_pending.store(false, Ordering::Release);
                self.inner.dropped_saves.fetch_add(1, Ordering::Relaxed);
                Ok(ArchiveSaveEnqueue::DroppedFull)
            }
        }
    }

    /// Finish-time flush consumed by [`Self::save_to_path`]: waits for a
    /// pending asynchronous save of this object to complete, then takes
    /// its recorded outcome when it was written to `path`. Returns `None`
    /// when no asynchronous save is outstanding or recorded (the caller
    /// then performs the inline save as before), and the recorded error
    /// when the writer's save to a *different* path already consumed this
    /// object's single serialize.
    fn flush_completed_save_for(&self, path: &Path) -> Option<Result<u64, MetalError>> {
        if self.save_pending() {
            // Finite job (at most one whole-shard serialize): wait without
            // a timeout so the finish-time save keeps its previous
            // complete-the-write semantics.
            let _ = shared_save_queue().wait_for_key(self.inner_key(), None);
        }
        let record = take_flushable_save(&mut self.lock_state())?;
        if record.path != path {
            return Some(Err(MetalError::new(
                "serializeToURL",
                format!(
                    "binary archive was already saved asynchronously to {}; \
                     reopen or reattach a fresh archive object instead of serializing it twice",
                    record.path.display()
                ),
            )));
        }
        Some(
            record
                .outcome
                .map_err(|(operation, detail)| MetalError::new(operation, detail)),
        )
    }

    /// Atomically serializes this archive to `path` via a sibling temp file and rename.
    ///
    /// The serialized temp file is flushed to storage with `sync_all`
    /// (parent-directory fsync is best-effort) before the rename replaces
    /// `path`, so a crash cannot expose a renamed-but-unsynced or partially
    /// written archive. Zero-length serialized output is rejected as an
    /// error rather than installed at `path`.
    ///
    /// If an asynchronous save for this object is pending (see
    /// [`Self::enqueue_save_to_path`]), this first flushes it: the call
    /// waits for the writer to finish that job and returns its outcome
    /// when it targeted the same `path`, so finish-time saves complete
    /// pending writes instead of racing or skipping them.
    ///
    /// Dirty-generation tracking: when nothing was harvested since the
    /// last successful save and `path` still holds exactly the file this
    /// object was opened from (or last saved to), a rewrite would install
    /// byte-identical content. That save is skipped, counted in
    /// [`BinaryArchiveStats::unchanged_save_skips`], and reports the
    /// already-persisted length.
    ///
    /// Serialized-once: each archive object may be serialized at most
    /// once. `serialized` is latched immediately before the
    /// `serializeToURL` call (after all pre-serialize checks, so a call
    /// rejected on path grounds does not consume the one serialize), and
    /// any later `save_to_path` on the same object returns an error
    /// without calling Metal. Attached-archive callers replace the
    /// object with a reopened copy after every successful save, so this
    /// only fires when a save failed partway (including after a
    /// successful serialize) or replacement failed and the
    /// already-serialized object stayed attached; reopen/reattach a
    /// fresh archive object to save again.
    pub fn save_to_path(&mut self, path: &Path) -> Result<u64, MetalError> {
        validate_save_target(path)?;
        if let Some(flushed) = self.flush_completed_save_for(path) {
            return flushed;
        }
        {
            let mut state = self.lock_state();
            let source = self
                .inner
                .source_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let path_len = fs::symlink_metadata(path)
                .ok()
                .filter(|meta| meta.file_type().is_file())
                .map(|meta| meta.len());
            if save_is_redundant(&state, source.as_deref(), path, path_len) {
                state.stats.unchanged_save_skips =
                    state.stats.unchanged_save_skips.saturating_add(1);
                return Ok(state.base_len);
            }
        }
        serialize_shard_to_path(&self.inner, path)
    }
}

/// Whether saving `state`'s object to `path` would rewrite byte-identical
/// content: the object was opened from (or last saved to) exactly `path`,
/// the file there is still `base_len` bytes, nothing was harvested since,
/// and no save is pending, completed, or latched serialized. Pure so the
/// skip decision is testable without a device.
fn save_is_redundant(
    state: &ArchiveState,
    source_path: Option<&Path>,
    path: &Path,
    path_len: Option<u64>,
) -> bool {
    !state.serialized
        && state.completed_save.is_none()
        && state.stats.recorded_functions == 0
        && state.base_len > 0
        && source_path == Some(path)
        && path_len == Some(state.base_len)
}

/// Synchronous save-target checks shared by the inline save, the async
/// enqueue, and the writer thread's re-validation: leaf symlink refusal,
/// an existing parent directory, and a usable UTF-8 file name. Returns
/// the parent directory and file name the temp path is built from.
/// Rejected-on-path-grounds calls never consume the one serialize.
fn validate_save_target(path: &Path) -> Result<(&Path, &str), MetalError> {
    let _ = inspect_leaf_path(path, "save_binary_archive")?;
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            MetalError::new("save_binary_archive", "archive path must name a directory")
        })?;
    let parent_meta = fs::metadata(parent).map_err(|error| {
        MetalError::new(
            "save_binary_archive",
            format!("archive parent directory unavailable: {error}"),
        )
    })?;
    if !parent_meta.is_dir() {
        return Err(MetalError::new(
            "save_binary_archive",
            "archive parent path is not a directory",
        ));
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            MetalError::new(
                "save_binary_archive",
                "archive file name must be valid UTF-8",
            )
        })?;
    Ok((parent, file_name))
}

/// The whole-shard serialize body, run either inline by
/// [`PipelineBinaryArchive::save_to_path`] or on the archive writer
/// thread for an enqueued save. Holds only this shard's lock across the
/// write, exactly as the inline save always has, so no concurrent
/// add/search on this shard interleaves with `serializeToURL` while
/// other shards stay usable; which thread waits on that lock is the only
/// difference between the two callers. The on-disk result (sibling temp
/// file, length validation, `sync_all`, atomic rename) is unchanged.
fn serialize_shard_to_path(inner: &ArchiveInner, path: &Path) -> Result<u64, MetalError> {
    let (parent, file_name) = validate_save_target(path)?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    if fs::symlink_metadata(&temp_path).is_ok() {
        return Err(MetalError::new(
            "save_binary_archive",
            "temporary archive path already exists",
        ));
    }
    let url = path_to_file_url(&temp_path, "save_binary_archive")?;
    // Hold only this shard's lock across the whole save: no concurrent
    // add/search on this shard can interleave with `serializeToURL`,
    // while other shards stay usable.
    let lock_started = Instant::now();
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Persistence lock contention: time this save spent waiting for the
    // shard lock (a creation search, a harvest, or another save on the same
    // shard).
    state.stats.save_lock_wait_nanos = state
        .stats
        .save_lock_wait_nanos
        .saturating_add(elapsed_nanos(lock_started.elapsed()));
    // A deferred/detached shard (e.g. finish-time save of a never-used
    // shard) materializes from its source path under this same lock.
    ensure_archive_object(inner, &mut state);
    let Some(archive_obj) = clone_archive_object(inner) else {
        return Err(MetalError::new(
            "save_binary_archive",
            "binary archive object is not loaded (lazy open failed); cannot serialize",
        ));
    };
    let mut trace = BinaryArchiveTraceGuard::begin(
        "serialize_to_url",
        format!(
            "{:p}",
            Retained::as_ptr(&archive_obj).cast::<std::ffi::c_void>()
        ),
        format!(
            "path={} already_serialized={}",
            path.display(),
            state.serialized
        ),
    );
    if let Err(error) = ensure_not_serialized(state.serialized) {
        trace.set_outcome("rejected_already_serialized");
        drop(trace);
        return Err(error);
    }
    // Nothing-to-serialize skip: an object opened from no file and
    // harvested into never (base zero, no recorded adds) holds no
    // functions, and Metal refuses `serializeToURL` on it outright
    // ("Nothing to serialize", measured on device). Returning that
    // error would abort the caller's sequential multi-shard save at
    // the first unused shard and strand every later shard unsaved,
    // so the skip reports zero bytes written, installs no file, and
    // leaves the latch clear -- the next attach from this path
    // simply opens a fresh empty archive, exactly as it would for an
    // absent file today.
    if state.base_len == 0 && state.stats.recorded_functions == 0 {
        trace.set_outcome("skip_empty");
        drop(trace);
        return Ok(0);
    }
    // Size pre-check, before the latch and before `serializeToURL`
    // ever writes the temp file (see [`serialized_size_estimate`]):
    // a shard object whose estimated serialized length exceeds the
    // per-shard bound is refused here instead of after Metal has
    // written the full oversize file -- at wr114 scale that write was
    // multi-gigabyte before [`validate_serialized_archive_len`]
    // refused it. The refusal consumes nothing: the serialized latch
    // stays clear and no temp file exists, so the error names the
    // estimate, never the already-serialized object.
    let estimate = serialized_size_estimate(
        state.base_len,
        state.stats.recorded_functions,
        state.bytes_per_add_estimate,
    );
    if estimate > MAX_ARCHIVE_BYTES {
        trace.set_outcome("rejected_oversize_estimate");
        drop(trace);
        return Err(MetalError::new(
            "save_binary_archive",
            format!(
                "serialized archive estimate ({estimate} bytes: {} recorded functions at \
                 {} bytes/function over a {}-byte base) exceeds {}-byte bound; \
                 refusing to write oversize temp file",
                state.stats.recorded_functions,
                state.bytes_per_add_estimate,
                state.base_len,
                MAX_ARCHIVE_BYTES
            ),
        ));
    }
    // Latch before the Metal call: from here on this object must
    // never be serialized again, even if serialization succeeds but
    // a later validation/sync/rename step fails.
    state.serialized = true;
    let serialize_started = Instant::now();
    let serialize_result = autoreleasepool(|_| {
        archive_obj.serializeToURL_error(&url).map_err(|error| {
            MetalError::new("serializeToURL", error.localizedDescription().to_string())
        })
    });
    // Autosave serialization duration: the Metal call itself, recorded even
    // when it fails (the time was still spent).
    state.stats.serialize_nanos = state
        .stats
        .serialize_nanos
        .saturating_add(elapsed_nanos(serialize_started.elapsed()));
    trace.set_outcome(if serialize_result.is_ok() {
        "ok"
    } else {
        "err"
    });
    drop(trace);
    if let Err(err) = serialize_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    let written_len = match fs::symlink_metadata(&temp_path) {
        Ok(meta) if meta.file_type().is_file() => meta.len(),
        Ok(_) => {
            let _ = fs::remove_file(&temp_path);
            return Err(MetalError::new(
                "save_binary_archive",
                "serialized archive is not a regular file",
            ));
        }
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(MetalError::new(
                "save_binary_archive",
                format!("failed to stat serialized archive: {error}"),
            ));
        }
    };

    if let Err(error) = validate_serialized_archive_len(written_len) {
        // The estimate undershot the truth by enough to overshoot the
        // bound: the written length is still a measurement, so fold
        // it into the per-add estimate before discarding the temp
        // file. The replacement object installed after this failure
        // (see `apply_completed_periodic_save`) then admits harvests
        // against the measured average instead of the prior that just
        // proved too low.
        if written_len > MAX_ARCHIVE_BYTES {
            apply_measured_bytes_per_add_estimate(&mut state, written_len);
        }
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    // Flush the serialized bytes to storage before the rename so the
    // replacement at `path` is never a renamed-but-unsynced file.
    if let Err(error) = fs::OpenOptions::new()
        .write(true)
        .open(&temp_path)
        .and_then(|file| file.sync_all())
    {
        let _ = fs::remove_file(&temp_path);
        return Err(MetalError::new(
            "save_binary_archive",
            format!("failed to sync serialized archive: {error}"),
        ));
    }
    sync_parent_dir_best_effort(parent);

    fs::rename(&temp_path, path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        MetalError::new(
            "save_binary_archive",
            format!("failed to replace archive file: {error}"),
        )
    })?;
    // Best-effort: make the rename itself durable where the filesystem
    // supports directory fsync.
    sync_parent_dir_best_effort(parent);
    // Measure this interval before the caller replaces the object:
    // the written length over the base it grew from re-derives the
    // per-add estimate (see `updated_bytes_per_add_estimate`), and the
    // written length becomes the base of whichever replacement object
    // carries this lineage forward.
    apply_measured_bytes_per_add_estimate(&mut state, written_len);
    state.base_len = written_len;
    state.stats.save_count = state.stats.save_count.saturating_add(1);
    state.stats.bytes_written = state.stats.bytes_written.saturating_add(written_len);
    drop(state);
    // Bound the whole archive directory (shards + libraries), not just
    // this shard: library metallibs otherwise only ever accumulate.
    maybe_enforce_archive_dir_ceiling(parent, path);
    Ok(written_len)
}

/// Validates the length of a serialized archive temp file: zero-length
/// output (an empty or truncated serialization) and output above
/// [`MAX_ARCHIVE_BYTES`] are errors.
fn validate_serialized_archive_len(written_len: u64) -> Result<(), MetalError> {
    if written_len == 0 {
        return Err(MetalError::new(
            "save_binary_archive",
            "serialized archive is empty (0 bytes)",
        ));
    }
    if written_len > MAX_ARCHIVE_BYTES {
        return Err(MetalError::new(
            "save_binary_archive",
            format!(
                "serialized archive ({written_len} bytes) exceeds {}-byte bound",
                MAX_ARCHIVE_BYTES
            ),
        ));
    }
    Ok(())
}

/// Validates an attach request against the local
/// [`MAX_ATTACHED_BINARY_ARCHIVES`] policy bound. Zero is allowed: an empty
/// attach detaches every archive.
pub(crate) fn validate_attached_archive_count(count: usize) -> Result<(), MetalError> {
    if count > MAX_ATTACHED_BINARY_ARCHIVES {
        return Err(MetalError::new(
            "attach_binary_archives",
            format!(
                "attached archive count ({count}) exceeds {}-archive local policy bound",
                MAX_ATTACHED_BINARY_ARCHIVES
            ),
        ));
    }
    Ok(())
}

/// Best-effort fsync of a directory so a preceding temp-file write or rename
/// in it is durable on filesystems that support directory fsync. Errors are
/// ignored: not every filesystem permits opening or syncing a directory.
fn sync_parent_dir_best_effort(parent: &Path) {
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

/// 64-bit FNV-1a hash over the concatenation of `parts`, with a `0xff`
/// separator byte fed between parts so different part boundaries (for
/// example `["ab", "c"]` versus `["a", "bc"]`) hash differently. The empty
/// part list hashes to the FNV offset basis. This is a pure, stable-across-
/// runs shard selector; it is not a cryptographic hash.
pub(crate) fn fnv1a_64(parts: &[&[u8]]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    let mut hash = OFFSET_BASIS;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hash = fnv1a_byte(hash, 0xff);
        }
        for byte in *part {
            hash = fnv1a_byte(hash, *byte);
        }
    }
    hash
}

#[inline]
fn fnv1a_byte(hash: u64, byte: u8) -> u64 {
    (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
}

/// The persisted shard key stops at the entry name. The in-memory cache
/// additionally keys on validation mode; extend the same hash state.
pub(crate) fn compute_pipeline_keys(source: &str, entry: &str, validation: bool) -> (u64, u64) {
    let shard = fnv1a_64(&[source.as_bytes(), entry.as_bytes()]);
    let content = fnv1a_byte(fnv1a_byte(shard, 0xff), u8::from(validation));
    (shard, content)
}

/// Maps `hash` to a shard index in `0..shard_count`. A count of zero (no
/// archives attached) yields `0`; callers must not index an archive slice
/// with the result unless they have checked it is non-empty.
pub(crate) fn shard_index(hash: u64, shard_count: usize) -> usize {
    if shard_count == 0 {
        return 0;
    }
    usize::try_from(hash % (shard_count as u64)).unwrap_or(0)
}

/// Maximum slug length produced by [`sanitize_device_slug`].
const MAX_DEVICE_SLUG_CHARS: usize = 48;

/// Slug for a device name when sanitization leaves nothing usable.
const UNKNOWN_DEVICE_SLUG: &str = "unknown-device";

/// Filesystem-safe slug for a Metal device name: ASCII-alphanumeric
/// characters are kept (lowercased), every other run becomes a single `-`,
/// leading/trailing dashes are trimmed, and the result is capped at 48
/// characters. A name with no alphanumeric characters (including the empty
/// name) yields `"unknown-device"` rather than an empty component. The
/// output is ASCII-only, so the 48-character cap is also a 48-byte cap.
pub fn sanitize_device_slug(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_DEVICE_SLUG_CHARS);
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        UNKNOWN_DEVICE_SLUG.to_string()
    } else {
        slug
    }
}

/// Manual layout version of the on-disk binary-archive namespace.
///
/// Bump this (by one) whenever a change can make previously harvested
/// archive entries be filed, searched, or compiled under different rules
/// than the pipeline identity Metal itself matches on -- MSL source,
/// entry names, and the pipeline descriptor are matched by Metal, so a
/// translator change that alters the emitted MSL already misses in the
/// archive. What Metal does *not* see in that identity is this crate's
/// `MTLCompileOptions` (see `compile_options` in `compute_parts`), whose
/// scalar fields are folded in by `compile_options_fingerprint`:
/// harvesting under one set of options and hitting under another would
/// silently reuse a binary compiled with the old options.
///
/// The namespace is deliberately *not* keyed by the Xenora package
/// version: a release with no archive-visible change keeps its cache
/// instead of orphaning it. That makes this bump (and
/// [`BINARY_ARCHIVE_ROUTING_VERSION`]) the only protection against
/// stale reuse, so a release that changes archive-visible behavior must
/// bump one of them.
pub const BINARY_ARCHIVE_LAYOUT_VERSION: u32 = 2;

/// Version of the shard routing and naming rules (`shard_index`'s modulo
/// mapping, `shard_file_names`). Folded into the identity namespace beside
/// the layout version so a routing change cannot silently re-route entries
/// filed under the old mapping.
///
/// The shard *count* is a caller topology constant (`BINARY_ARCHIVE_SHARDS`
/// in the CLI runner) that this module cannot observe; changing it also
/// re-routes every entry, so it must bump this version too.
pub const BINARY_ARCHIVE_ROUTING_VERSION: u32 = 1;

/// Fingerprint of the scalar `MTLCompileOptions` fields that can affect
/// generated code, read from the options object this crate actually
/// compiles with (`compile_options` in `compute_parts`) instead of a
/// hand-written label. Any change -- a Xenora edit or an Apple default shift
/// on a field this crate does not set -- changes the cache namespace on its
/// own. The deprecated `fastMathEnabled` is not read (its replacement
/// `mathMode` is); the non-scalar `preprocessorMacros`/`installName` are not
/// part of the fingerprint because the library cache only accepts the
/// in-tree option shape, where they are nil.
fn compile_options_fingerprint() -> String {
    match crate::compute::compile_options() {
        Ok(options) => format!(
            "lv{}-mm{}-fp{}-opt{}-lt{}-pi{}",
            options.languageVersion().0,
            options.mathMode().0,
            options.mathFloatingPointFunctions().0,
            options.optimizationLevel().0,
            options.libraryType().0,
            u8::from(options.preserveInvariance()),
        ),
        Err(error) => format!("unavailable-{}", error.operation),
    }
}

/// The OS build string (`kern.osversion` equivalent, e.g. `23f79`) taken
/// from `NSProcessInfo.operatingSystemVersionString` ("Version 14.5 (Build
/// 23F79)"): macOS major.minor.patch is only a proxy for the Metal compiler
/// generation, while a driver-only update changes the build and keeps the
/// version. Falls back to the sanitized whole string when no build token is
/// present, and to `unknown` when nothing alphanumeric remains.
fn os_build_slug() -> String {
    build_slug_from_version_string(
        &NSProcessInfo::processInfo()
            .operatingSystemVersionString()
            .to_string(),
    )
}

/// Pure parse behind [`os_build_slug`]: the `Build <token>` part of an
/// `operatingSystemVersionString` when present, else the whole text;
/// lowercased ASCII alphanumerics, capped at 16 characters, `unknown` when
/// nothing remains.
fn build_slug_from_version_string(text: &str) -> String {
    let build = text
        .split_once("Build ")
        .map(|(_, tail)| tail.trim_end_matches(')'))
        .unwrap_or(text);
    let slug: String = build
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .take(16)
        .collect();
    if slug.is_empty() {
        String::from("unknown")
    } else {
        slug
    }
}

/// Directory name identifying one binary-archive cache namespace: the
/// sanitized device slug, the low 32 bits of the FNV-1a 64-bit hash of the
/// full device name as eight hex digits, the GPU family (`0` when unknown),
/// the macOS version *and OS build* (`-macos{major}.{minor}.{patch}-b{build}`)
/// as the best available proxy for the OS-bundled Metal compiler generation,
/// the shader-validation mode, and a Xenora fingerprint segment (archive
/// layout version, routing version, and the compile-options fingerprint).
/// Two devices whose names sanitize alike still differ here unless their full
/// names also collide in the low 32 hash bits. This is a cache namespace
/// label, not a claim about the devices involved. A fingerprint-segment
/// change deliberately orphans the previous namespace (its files are left in
/// place, unsearched) rather than risk serving entries harvested under
/// different rules.
///
/// # `XENORA_BINARY_ARCHIVE_DIR` override
///
/// The CLI runner can replace this whole namespace with the directory named
/// by `XENORA_BINARY_ARCHIVE_DIR`. That override is an *unsafe shared
/// namespace*: every segment computed here -- device, GPU family, OS
/// version/build, validation mode -- is discarded, so several devices or OS
/// builds can share one cache root. Shard entries are still matched by
/// Metal against the pipeline identity, but the persisted `libraries/`
/// metallibs are named by `LibraryCacheId`, which carries no device
/// identity (device scoping comes only from this directory name): under the
/// override a metallib compiled for another GPU can be loaded. Use the
/// override only for a directory private to one device and OS build.
pub fn binary_archive_identity_dir(
    device_name: &str,
    os: (isize, isize, isize),
    family: Option<u16>,
    shader_validation: bool,
) -> String {
    let slug = sanitize_device_slug(device_name);
    let fnv8 = fnv1a_64(&[device_name.as_bytes()]) as u32;
    let (major, minor, patch) = os;
    format!(
        "{slug}-{fnv8:08x}-f{}-macos{major}.{minor}.{patch}-b{}-val{}-xv{}.r{}-cc{}",
        family.unwrap_or(0),
        os_build_slug(),
        u8::from(shader_validation),
        BINARY_ARCHIVE_LAYOUT_VERSION,
        BINARY_ARCHIVE_ROUTING_VERSION,
        compile_options_fingerprint(),
    )
}

/// File names for `count` archive shards (`shard-00.metallib`, …). Shard
/// indexes at or above 100 keep their full decimal width.
pub fn shard_file_names(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("shard-{index:02}.metallib"))
        .collect()
}

/// Returns the latched validation mode used to namespace binary archives.
pub fn current_shader_validation() -> bool {
    // Apple latches MTL_SHADER_VALIDATION when the first device is
    // created and enables it for any non-zero value. Snapshot the first
    // read so later environment mutation cannot desynchronize the
    // recorded archive mode from Metal's latched state.
    static LATCHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LATCHED.get_or_init(|| match std::env::var("MTL_SHADER_VALIDATION") {
        Ok(value) => {
            let value = value.trim();
            value
                .parse::<i64>()
                .map(|n| n != 0)
                .unwrap_or_else(|_| !value.is_empty() && value != "0")
        }
        Err(_) => false,
    })
}

fn inspect_leaf_path(path: &Path, op: &'static str) -> Result<Option<fs::Metadata>, MetalError> {
    if path.as_os_str().is_empty() {
        return Err(MetalError::new(op, "archive path must not be empty"));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MetalError::new(
                    op,
                    "refusing symlink at binary archive path",
                ));
            }
            if !meta.file_type().is_file() {
                return Err(MetalError::new(
                    op,
                    "binary archive path is not a regular file",
                ));
            }
            Ok(Some(meta))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(MetalError::new(
            op,
            format!("failed to inspect archive path: {error}"),
        )),
    }
}

fn path_to_file_url(path: &Path, op: &'static str) -> Result<Retained<NSURL>, MetalError> {
    let text = path
        .to_str()
        .ok_or_else(|| MetalError::new(op, "archive path must be valid UTF-8"))?;
    let ns_path = NSString::from_str(text);
    Ok(NSURL::fileURLWithPath(&ns_path))
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_budget_evicts_cold_allocations_and_bypasses_oversized_sources() {
        use std::sync::Arc;
        let mut cache = super::SourceIds::new(4);
        let hot: Arc<str> = "hot".into();
        let cold: Arc<str> = "cold".into();
        let new: Arc<str> = "next".into();
        let large: Arc<str> = "oversize".into();
        for source in [&hot, &cold, &hot, &new, &large] {
            super::remember_source(&mut cache, source, super::msl_content_hasher(source), 7);
        }
        assert_eq!(cache.len(), 2);
        assert_eq!(Arc::strong_count(&hot), 2);
        assert_eq!(Arc::strong_count(&cold), 1);
        assert_eq!(Arc::strong_count(&new), 2);
        assert_eq!(Arc::strong_count(&large), 1);
    }

    use std::path::PathBuf;
    use std::sync::{Arc, atomic::AtomicU64, mpsc};
    use std::time::{Duration, Instant};

    use super::{
        ArchiveSaveEnqueue, ArchiveState, AsyncSaveQueue, BINARY_ARCHIVE_LAYOUT_VERSION,
        BINARY_ARCHIVE_ROUTING_VERSION, BinaryArchiveStats, CachedLibraryLoad,
        CompletedArchiveSave, CountingSemaphore, DEFAULT_ARCHIVE_DIR_MAX_BYTES,
        DEFAULT_BYTES_PER_ADD_ESTIMATE, HARVEST_SIZE_BUDGET_BYTES, HarvestAdmission,
        LIBRARY_CACHE_DIR_NAME, LruCache, MAX_ARCHIVE_BYTES, MAX_ATTACHED_BINARY_ARCHIVES,
        MAX_BYTES_PER_ADD_ESTIMATE, MAX_HARVESTED_FUNCTIONS_PER_SHARD,
        MAX_LIBRARY_COMPILE_PARALLELISM, MAX_MISS_BUILD_PARALLELISM, MIN_BYTES_PER_ADD_ESTIMATE,
        OPEN_FAILURE_QUARANTINE_THRESHOLD, OpenFailureKind, RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS,
        RENDER_ARCHIVE_AUTOSAVE_MIN_INTERVAL_MS, RENDER_ARCHIVE_UNMEASURED_AUTOSAVE_EVERY_ADDS,
        Sha256, apply_measured_bytes_per_add_estimate, archive_dir_max_bytes_from,
        archive_open_failure_kind, archive_writer_qos_keeping_from, binary_archive_identity_dir,
        build_slug_from_version_string, classify_io_error, cleanup_archive_dir_inner,
        compile_options_fingerprint, default_library_compile_parallelism,
        default_miss_build_parallelism, ensure_not_serialized, fnv1a_64,
        fold_stats_for_replacement, harvest_admission, is_quarantined_shard_name,
        is_uuid_metallib_name, library_cache_dir_from_save_path, library_cache_id,
        library_cache_id_from_hasher, library_compile_permits, library_compile_permits_for,
        library_manifest_matches, library_manifest_path, library_metallib_path,
        library_options_cache_eligible, load_cached_library, maybe_quarantine_after_open_failure,
        miss_build_permits_for, msl_content_hasher, msl_content_id_cached, open_failure_count_path,
        os_build_slug, periodic_save_debounce_due, persist_library_metallib, prewarm_worker_count,
        prewarm_worker_count_for, prune_quarantined_copies, quarantine_corrupt_shard,
        read_open_failure_count, record_completed_save, render_autosave_due, sanitize_device_slug,
        save_is_redundant, serialized_size_estimate, shard_file_names, shard_index,
        sorted_library_function_names, stale_temp_pid, take_flushable_save,
        updated_bytes_per_add_estimate, validate_attached_archive_count,
        validate_serialized_archive_len, with_serial_library_compile, write_library_manifest,
        write_open_failure_count,
    };

    #[test]
    fn harvest_admission_refuses_serialized_and_full_objects() {
        // A 1-byte estimate keeps the size bound out of these probes so
        // the count and serialized refusals are exercised on their own.
        let est = 1;
        // Admitted below the bound on a never-serialized object.
        assert_eq!(harvest_admission(false, 0, 0, est), HarvestAdmission::Admit);
        assert_eq!(
            harvest_admission(false, MAX_HARVESTED_FUNCTIONS_PER_SHARD - 1, 0, est),
            HarvestAdmission::Admit
        );
        // Refused at and past the per-object bound.
        assert_eq!(
            harvest_admission(false, MAX_HARVESTED_FUNCTIONS_PER_SHARD, 0, est),
            HarvestAdmission::SkipFull
        );
        assert_eq!(
            harvest_admission(false, u64::MAX, 0, est),
            HarvestAdmission::SkipFull
        );
        // An already-serialized object is refused even when empty, and the
        // serialized refusal dominates the full refusal.
        assert_eq!(
            harvest_admission(true, 0, 0, est),
            HarvestAdmission::SkipSerialized
        );
        assert_eq!(
            harvest_admission(true, MAX_HARVESTED_FUNCTIONS_PER_SHARD, 0, est),
            HarvestAdmission::SkipSerialized
        );
    }

    #[test]
    fn harvest_admission_refuses_at_estimated_size_bound() {
        // The harvest budget is 80% of the archive bound, leaving
        // headroom for estimate error on the last admitted add.
        assert_eq!(HARVEST_SIZE_BUDGET_BYTES, MAX_ARCHIVE_BYTES * 4 / 5);
        // At the default estimate, an empty-base shard admits exactly
        // HARVEST_SIZE_BUDGET_BYTES / DEFAULT adds and refuses the next
        // one: the object stays saveable well inside the bound instead
        // of growing past it (the wr114/v76 overshoot this closes).
        let capacity = HARVEST_SIZE_BUDGET_BYTES / DEFAULT_BYTES_PER_ADD_ESTIMATE;
        assert_eq!(
            harvest_admission(false, capacity - 1, 0, DEFAULT_BYTES_PER_ADD_ESTIMATE),
            HarvestAdmission::Admit,
            "the add that lands exactly on the budget is admitted"
        );
        assert_eq!(
            harvest_admission(false, capacity, 0, DEFAULT_BYTES_PER_ADD_ESTIMATE),
            HarvestAdmission::SkipFull,
            "the add past the budget is refused"
        );
        // A reopened shard's base counts: with half the budget already
        // on disk, only the remaining half admits new harvests.
        let half = HARVEST_SIZE_BUDGET_BYTES / 2;
        assert_eq!(
            harvest_admission(false, 0, half, DEFAULT_BYTES_PER_ADD_ESTIMATE),
            HarvestAdmission::Admit
        );
        assert_eq!(
            harvest_admission(
                false,
                capacity / 2 + 1,
                half,
                DEFAULT_BYTES_PER_ADD_ESTIMATE
            ),
            HarvestAdmission::SkipFull
        );
        // A base already at the bound admits nothing.
        assert_eq!(
            harvest_admission(false, 0, MAX_ARCHIVE_BYTES, DEFAULT_BYTES_PER_ADD_ESTIMATE),
            HarvestAdmission::SkipFull
        );
    }

    #[test]
    fn serialized_size_estimate_sums_base_and_saturates() {
        assert_eq!(serialized_size_estimate(0, 0, 128 * 1024), 0);
        assert_eq!(serialized_size_estimate(100, 3, 10), 130);
        assert_eq!(
            serialized_size_estimate(u64::MAX, u64::MAX, u64::MAX),
            u64::MAX,
            "adversarial counts saturate instead of wrapping under the bound"
        );
        assert_eq!(serialized_size_estimate(0, u64::MAX, 2), u64::MAX);
    }

    #[test]
    fn updated_estimate_uses_measured_average_and_clamps() {
        // No adds measured: the current estimate stands, measured or not.
        assert_eq!(
            updated_bytes_per_add_estimate(123, false, 1000, 5000, 0),
            123
        );
        assert_eq!(
            updated_bytes_per_add_estimate(123, true, 1000, 5000, 0),
            123
        );
        // The first measurement replaces the prior outright: 512 adds
        // grew the file by 512 * 64 KiB, observed 64 KiB gains half
        // again plus 32 KiB slack = 128 KiB, even from a 1-byte prior.
        assert_eq!(
            updated_bytes_per_add_estimate(1, false, 0, 512 * 64 * 1024, 512),
            128 * 1024
        );
        // A base offsets the measurement: only growth counts.
        assert_eq!(
            updated_bytes_per_add_estimate(1, false, 1_000_000, 1_000_000 + 100 * 1024 * 1024, 100),
            1024 * 1024 + 512 * 1024 + 32 * 1024
        );
        // Near-zero observed growth (deduplicated adds) floors at the
        // minimum, and a huge average ceilings at the maximum.
        assert_eq!(
            updated_bytes_per_add_estimate(1, false, 5000, 5000, 10),
            MIN_BYTES_PER_ADD_ESTIMATE
        );
        assert_eq!(
            updated_bytes_per_add_estimate(1, false, 0, u64::MAX / 2, 1),
            MAX_BYTES_PER_ADD_ESTIMATE
        );
        // Once measured, the estimate is monotonic: a later cheap
        // interval (candidate 128 KiB here) never lowers a 1 MiB
        // estimate an earlier expensive interval established...
        assert_eq!(
            updated_bytes_per_add_estimate(1024 * 1024, true, 0, 512 * 64 * 1024, 512),
            1024 * 1024
        );
        // ...but a later expensive interval still raises it.
        assert_eq!(
            updated_bytes_per_add_estimate(100, true, 0, 512 * 64 * 1024, 512),
            128 * 1024
        );
    }

    #[test]
    fn measured_estimate_is_monotonic_and_admission_stays_in_budget() {
        // Simulate two intervals on one lineage through the state
        // helper the save paths use. Interval 1 is expensive: 8 adds
        // grew the file by 8 * 4 MiB (the v76 order of magnitude), so
        // the estimate becomes 4 MiB * 1.5 + 32 KiB and latches measured.
        let mut state = ArchiveState {
            last_search: Instant::now(),
            stats: BinaryArchiveStats::default(),
            stats_base: BinaryArchiveStats::default(),
            autosave_failed: false,
            serialized: false,
            completed_save: None,
            applied_save: None,
            lazy_open_failed: false,
            quarantined: false,
            base_len: 0,
            bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
            bytes_per_add_measured: false,
        };
        state.stats.recorded_functions = 8;
        apply_measured_bytes_per_add_estimate(&mut state, 8 * 4 * 1024 * 1024);
        let expensive = 4 * 1024 * 1024 + 2 * 1024 * 1024 + 32 * 1024;
        assert_eq!(state.bytes_per_add_estimate, expensive);
        assert!(state.bytes_per_add_measured, "first measurement latches");
        // Interval 2 is cheap/deduplicated: the estimate must not fall.
        state.base_len = 8 * 4 * 1024 * 1024;
        state.stats.recorded_functions = 100;
        let cheap_len = state.base_len + 100 * 1024;
        apply_measured_bytes_per_add_estimate(&mut state, cheap_len);
        assert_eq!(
            state.bytes_per_add_estimate, expensive,
            "a cheap interval never lowers the measured estimate"
        );
        // Admission at the monotonic estimate refuses exactly at the
        // harvest budget from an empty base.
        let estimate = state.bytes_per_add_estimate;
        let capacity = HARVEST_SIZE_BUDGET_BYTES / estimate;
        assert!(capacity >= 1, "at least one huge add still admits");
        assert_eq!(
            harvest_admission(false, capacity - 1, 0, estimate),
            HarvestAdmission::Admit
        );
        assert_eq!(
            harvest_admission(false, capacity, 0, estimate),
            HarvestAdmission::SkipFull
        );
        assert!(
            serialized_size_estimate(0, capacity, estimate) <= HARVEST_SIZE_BUDGET_BYTES,
            "admitted estimate stays within the harvest budget"
        );
    }

    #[test]
    fn split_admission_keeps_every_shard_estimate_within_bound() {
        // Synthetic stand-in for the build-path routing, which the
        // production callers drive with `shard_index(fnv1a_64(key), N)`:
        // 20,000 adds with distinct keys across 64 shards at the
        // default estimate admit only while the target shard's total
        // estimate stays within the harvest budget. One shard's budget
        // (80% of 64 MiB) admits just 51 of these adds at the 1 MiB
        // prior, so persistence at this scale requires the split across
        // shards; every shard's estimate must remain saveable throughout.
        let shard_count = MAX_ATTACHED_BINARY_ARCHIVES;
        let mut recorded = vec![0u64; shard_count];
        let mut admitted = 0u64;
        for index in 0..20_000u64 {
            let key = format!("synthetic-pipeline-{index}");
            let shard = shard_index(fnv1a_64(&[key.as_bytes()]), shard_count);
            if harvest_admission(false, recorded[shard], 0, DEFAULT_BYTES_PER_ADD_ESTIMATE)
                == HarvestAdmission::Admit
            {
                recorded[shard] += 1;
                admitted += 1;
            }
        }
        for (shard, count) in recorded.iter().enumerate() {
            assert!(
                serialized_size_estimate(0, *count, DEFAULT_BYTES_PER_ADD_ESTIMATE)
                    <= HARVEST_SIZE_BUDGET_BYTES,
                "shard {shard} estimate exceeds the harvest budget"
            );
        }
        assert!(admitted > 0, "some adds are admitted across the shard set");
    }

    #[test]
    fn render_autosave_due_requires_interval_and_clear_gates() {
        let interval = RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS;
        // Due exactly at the interval with every gate clear (measured
        // lineage, so only the long interval applies).
        assert!(render_autosave_due(
            interval, false, false, false, true, false, true
        ));
        assert!(render_autosave_due(
            interval * 4,
            false,
            false,
            false,
            true,
            false,
            true
        ));
        // Below the interval: not due (harvests since last save count up).
        assert!(!render_autosave_due(
            0, false, false, false, true, false, true
        ));
        assert!(!render_autosave_due(
            interval - 1,
            false,
            false,
            false,
            true,
            false,
            true
        ));
        // Each gate suppresses the save on its own.
        assert!(
            !render_autosave_due(interval, true, false, false, true, false, true),
            "serialized"
        );
        assert!(
            !render_autosave_due(interval, false, true, false, true, false, true),
            "pending"
        );
        assert!(
            !render_autosave_due(interval, false, false, true, true, false, true),
            "failed"
        );
        assert!(
            !render_autosave_due(interval, false, false, false, false, false, true),
            "no path"
        );
        assert!(
            !render_autosave_due(interval, false, false, false, true, true, true),
            "kill switch"
        );
        // An unmeasured lineage (estimate still the prior) saves far
        // earlier so its first true average is measured before a whole
        // long interval can be admitted at the prior's rate.
        let early = RENDER_ARCHIVE_UNMEASURED_AUTOSAVE_EVERY_ADDS;
        assert!(
            render_autosave_due(early, false, false, false, true, false, false),
            "unmeasured lineage is due at the early interval"
        );
        assert!(
            !render_autosave_due(early - 1, false, false, false, true, false, false),
            "unmeasured lineage is not due below the early interval"
        );
        assert!(
            !render_autosave_due(early, false, false, false, true, false, true),
            "a measured lineage keeps the long interval"
        );
        // The gates still dominate the early path.
        assert!(
            !render_autosave_due(early, true, false, false, true, false, false),
            "serialized suppresses the early save too"
        );
    }

    #[test]
    fn periodic_save_debounce_bounds_enqueue_rate() {
        // Never enqueued: always due (the first measurement save must
        // not wait out a window measured from process start).
        assert!(periodic_save_debounce_due(0, 0));
        assert!(periodic_save_debounce_due(0, 5));
        let floor = RENDER_ARCHIVE_AUTOSAVE_MIN_INTERVAL_MS;
        assert_eq!(floor, 1000);
        // Inside the window: not due, even past the count interval.
        assert!(!periodic_save_debounce_due(10_000, 10_000));
        assert!(!periodic_save_debounce_due(10_000, 10_000 + floor - 1));
        // At and past the floor: due again.
        assert!(periodic_save_debounce_due(10_000, 10_000 + floor));
        assert!(periodic_save_debounce_due(10_000, 10_000 + floor * 60));
        // A stamp ahead of the clock (corrupt/backwards reading) is not
        // due and does not saturate into a spurious window opening.
        assert!(!periodic_save_debounce_due(10_000, 9_999));
        assert!(periodic_save_debounce_due(10_000, 10_000 + floor));
        // The host-QoS opt-out mirrors the loader: only "0" keeps the
        // writer at its inherited QoS.
        assert!(!archive_writer_qos_keeping_from(None));
        assert!(!archive_writer_qos_keeping_from(Some("1")));
        assert!(archive_writer_qos_keeping_from(Some("0")));
    }

    #[test]
    fn fold_stats_for_replacement_banks_counters_and_resets() {
        // Two successive self-replacements: totals accumulate in the base
        // while the live counters restart (opened_existing latched true).
        let mut state = ArchiveState {
            last_search: Instant::now(),
            stats: BinaryArchiveStats {
                opened_existing: false,
                archive_lookups: 3,
                render_lookups: 700,
                recorded_functions: 512,
                skipped_harvests: 7,
                save_count: 1,
                queued_saves: 9,
                dropped_saves: 2,
                ..BinaryArchiveStats::default()
            },
            stats_base: BinaryArchiveStats::default(),
            autosave_failed: false,
            serialized: true,
            completed_save: None,
            applied_save: None,
            lazy_open_failed: false,
            quarantined: false,
            base_len: 0,
            bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
            bytes_per_add_measured: false,
        };
        fold_stats_for_replacement(&mut state);
        assert_eq!(
            state.stats,
            BinaryArchiveStats {
                opened_existing: true,
                ..BinaryArchiveStats::default()
            }
        );
        assert_eq!(state.stats_base.render_lookups, 700);
        assert_eq!(state.stats_base.recorded_functions, 512);
        assert_eq!(state.stats_base.skipped_harvests, 7);
        assert_eq!(state.stats_base.archive_lookups, 3);
        assert_eq!(state.stats_base.save_count, 1);
        // Queued/dropped are cumulative atomics, never folded into base.
        assert_eq!(state.stats_base.queued_saves, 0);
        assert_eq!(state.stats_base.dropped_saves, 0);
        state.stats.render_lookups = 5;
        state.stats.recorded_functions = 512;
        state.stats.skipped_harvests = 3;
        fold_stats_for_replacement(&mut state);
        assert_eq!(state.stats_base.render_lookups, 705);
        assert_eq!(state.stats_base.recorded_functions, 1024);
        assert_eq!(state.stats_base.skipped_harvests, 10);
    }

    #[test]
    fn fnv1a_64_matches_published_vectors() {
        // Empty input is the FNV offset basis; "a" is a published FNV-1a
        // 64-bit test vector.
        assert_eq!(fnv1a_64(&[]), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(&[b"a"]), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn compute_keys_preserve_shard_and_validation_boundaries() {
        // Independent FNV-1a vectors for kernel FF entry [FF 00/01].
        assert_eq!(
            super::compute_pipeline_keys("kernel", "entry", false),
            (0xa1df_80ca_01d2_1ef3, 0x2faf_8b9b_d763_73ec)
        );
        assert_eq!(
            super::compute_pipeline_keys("kernel", "entry", true),
            (0xa1df_80ca_01d2_1ef3, 0x2faf_8c9b_d763_759f)
        );
    }

    #[test]
    fn fnv1a_64_separates_part_boundaries() {
        assert_ne!(fnv1a_64(&[b"ab", b"c"]), fnv1a_64(&[b"a", b"bc"]));
        assert_ne!(fnv1a_64(&[b"a"]), fnv1a_64(&[b"a", b""]));
    }

    #[test]
    fn shard_index_is_deterministic_and_bounded() {
        assert_eq!(shard_index(0, 0), 0);
        assert_eq!(shard_index(u64::MAX, 0), 0);
        assert_eq!(shard_index(10, 3), 1);
        assert_eq!(shard_index(u64::MAX, 1), 0);
        // (2^64 - 1) mod 7 == 1, since 2^64 mod 7 == 2.
        assert_eq!(shard_index(u64::MAX, 7), 1);
        for hash in [0_u64, 1, 42, u64::MAX] {
            assert!(shard_index(hash, 5) < 5);
        }
    }

    #[test]
    fn serialized_len_rejects_empty_and_oversized_output() {
        assert!(validate_serialized_archive_len(0).is_err());
        assert!(validate_serialized_archive_len(1).is_ok());
        assert!(validate_serialized_archive_len(MAX_ARCHIVE_BYTES).is_ok());
        assert!(validate_serialized_archive_len(MAX_ARCHIVE_BYTES + 1).is_err());
    }

    #[test]
    fn serialized_once_gate_rejects_second_serialize() {
        // A never-serialized object (freshly opened, or the reopened
        // replacement installed after a successful save) may serialize.
        assert!(ensure_not_serialized(false).is_ok());
        // An already-serialized object must be rejected before any
        // second Metal serialize call, with the serialize operation
        // named so callers/logs can tell it from a path failure.
        let error = ensure_not_serialized(true).expect_err("second serialize must be rejected");
        assert_eq!(error.operation, "serializeToURL");
        assert!(error.detail.contains("already serialized"), "{error}");
    }

    #[test]
    fn attached_count_enforces_local_policy_bound() {
        // Zero detaches all archives and stays valid; the bound itself is
        // allowed and anything above it is rejected.
        assert!(validate_attached_archive_count(0).is_ok());
        assert!(validate_attached_archive_count(MAX_ATTACHED_BINARY_ARCHIVES).is_ok());
        assert!(validate_attached_archive_count(MAX_ATTACHED_BINARY_ARCHIVES + 1).is_err());
    }

    #[test]
    fn stats_default_separates_render_lookups() {
        let stats = BinaryArchiveStats::default();
        assert_eq!(stats.archive_lookups, 0);
        assert_eq!(stats.render_lookups, 0);
        assert_eq!(stats.recorded_functions, 0);
        assert_eq!(stats.skipped_harvests, 0);
        assert_eq!(stats.save_count, 0);
        assert_eq!(stats.queued_saves, 0);
        assert_eq!(stats.dropped_saves, 0);
        assert!(!stats.opened_existing);
    }

    #[test]
    fn completed_save_record_is_write_once_and_preserves_first_outcome() {
        // The writer records exactly one outcome per shard object: a
        // duplicate job for the already-serialized object (which the
        // serialize-once latch rejects) must not overwrite the outcome of
        // the save that actually wrote the file, so the poll/flush that
        // collects it sees the bytes that were saved.
        let mut state = ArchiveState {
            last_search: Instant::now(),
            stats: BinaryArchiveStats::default(),
            stats_base: BinaryArchiveStats::default(),
            autosave_failed: false,
            serialized: false,
            completed_save: None,
            applied_save: None,
            lazy_open_failed: false,
            quarantined: false,
            base_len: 0,
            bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
            bytes_per_add_measured: false,
        };
        assert!(record_completed_save(
            &mut state,
            CompletedArchiveSave {
                path: PathBuf::from("shard-00.metallib"),
                outcome: Ok(4096),
            }
        ));
        assert!(!record_completed_save(
            &mut state,
            CompletedArchiveSave {
                path: PathBuf::from("shard-00.metallib"),
                outcome: Err(("serializeToURL", "boom".to_string())),
            }
        ));
        let record = state.completed_save.expect("first outcome preserved");
        assert_eq!(record.path, PathBuf::from("shard-00.metallib"));
        assert_eq!(record.outcome, Ok(4096));
    }

    #[test]
    fn flushable_save_prefers_pending_then_applied() {
        // The writer moves its record from `completed_save` to `applied_save`
        // after installing the reopened replacement. The finish-time flush
        // must still answer with that outcome, and a not-yet-applied record
        // keeps precedence.
        let mut state = ArchiveState {
            last_search: Instant::now(),
            stats: BinaryArchiveStats::default(),
            stats_base: BinaryArchiveStats::default(),
            autosave_failed: false,
            serialized: false,
            completed_save: Some(CompletedArchiveSave {
                path: PathBuf::from("pending.metallib"),
                outcome: Ok(11),
            }),
            applied_save: Some(CompletedArchiveSave {
                path: PathBuf::from("applied.metallib"),
                outcome: Ok(22),
            }),
            lazy_open_failed: false,
            quarantined: false,
            base_len: 0,
            bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
            bytes_per_add_measured: false,
        };
        let first = take_flushable_save(&mut state).expect("pending record first");
        assert_eq!(first.path, PathBuf::from("pending.metallib"));
        assert_eq!(first.outcome, Ok(11));
        let second = take_flushable_save(&mut state).expect("applied record second");
        assert_eq!(second.path, PathBuf::from("applied.metallib"));
        assert_eq!(second.outcome, Ok(22));
        assert!(take_flushable_save(&mut state).is_none());
        assert!(state.completed_save.is_none() && state.applied_save.is_none());
    }

    #[test]
    fn async_queue_enqueue_does_not_block_on_slow_writer() {
        // Mock slow writer: the running job blocks on a channel until the
        // test releases it. Enqueue must return immediately (this test
        // would hang at the enqueue if it waited on the writer), a
        // bounded flush must report not-drained while the writer is
        // gated, and draining after release completes both jobs.
        let queue = AsyncSaveQueue::new(4);
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let ran = std::sync::Arc::new(AtomicU64::new(0));
        let ran_job = std::sync::Arc::clone(&ran);
        let gated: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            ran_job.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(
            queue.enqueue(1, gated),
            ArchiveSaveEnqueue::Queued,
            "enqueue returns queued without waiting for the gated writer"
        );
        started_rx.recv().expect("writer picked up the gated job");
        // A second key also enqueues behind the slow writer, lock-free.
        let ran_second = std::sync::Arc::new(AtomicU64::new(0));
        let ran_second_job = std::sync::Arc::clone(&ran_second);
        let second: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            ran_second_job.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(queue.enqueue(2, second), ArchiveSaveEnqueue::Queued);
        // Bounded flush times out while the writer is still gated; the
        // gated job has not run to completion yet.
        assert!(!queue.wait_for_key(1, Some(Duration::from_millis(50))));
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 0);
        release_tx.send(()).expect("release the gated writer");
        assert!(queue.wait_for_key(1, None), "flush completes the gated job");
        assert!(queue.wait_for_drain(Some(Duration::from_secs(5))));
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(ran_second.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(queue.finished(), 2);
        queue.close();
    }

    #[test]
    fn async_queue_drops_beyond_capacity_counts_and_recovers() {
        // Capacity 1: with the writer gated on job A and job B pending,
        // a duplicate for B coalesces, a new key C is dropped and counted
        // (its closure never runs), and after draining the same key as a
        // finished job accepts new work again (the settled object's
        // successor save, in queue terms).
        let queue = AsyncSaveQueue::new(1);
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let ran_a = std::sync::Arc::new(AtomicU64::new(0));
        let ran_a_job = std::sync::Arc::clone(&ran_a);
        let job_a: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            ran_a_job.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let counter_job = |counter: &Arc<AtomicU64>| -> Box<dyn FnOnce() + Send + 'static> {
            let counter = std::sync::Arc::clone(counter);
            Box::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let ran_b = std::sync::Arc::new(AtomicU64::new(0));
        let ran_c = std::sync::Arc::new(AtomicU64::new(0));
        assert_eq!(queue.enqueue(1, job_a), ArchiveSaveEnqueue::Queued);
        started_rx.recv().expect("writer gated on job A");
        assert_eq!(
            queue.enqueue(2, counter_job(&ran_b)),
            ArchiveSaveEnqueue::Queued,
            "first pending job fits the capacity"
        );
        assert_eq!(
            queue.enqueue(2, counter_job(&ran_b)),
            ArchiveSaveEnqueue::Coalesced,
            "duplicate key coalesces into the pending job"
        );
        assert_eq!(
            queue.enqueue(3, counter_job(&ran_c)),
            ArchiveSaveEnqueue::DroppedFull,
            "pending queue full: new key is dropped, never blocking"
        );
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.coalesced(), 1);
        release_tx.send(()).expect("release the gated writer");
        assert!(queue.wait_for_drain(Some(Duration::from_secs(5))));
        assert_eq!(ran_a.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(ran_b.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            ran_c.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "dropped job never ran"
        );
        assert_eq!(queue.finished(), 2);
        // After completion the key is free again: a successor save for
        // the same shard object (a reopened replacement, in production)
        // enqueues normally.
        assert_eq!(
            queue.enqueue(1, counter_job(&ran_a)),
            ArchiveSaveEnqueue::Queued
        );
        assert!(queue.wait_for_drain(Some(Duration::from_secs(5))));
        assert_eq!(queue.finished(), 3);
        queue.close();
    }

    #[test]
    fn sanitize_device_slug_sanitizes_edge_cases() {
        assert_eq!(sanitize_device_slug(""), "unknown-device");
        assert_eq!(sanitize_device_slug("!!! ???"), "unknown-device");
        assert_eq!(sanitize_device_slug("Apple M4 Max"), "apple-m4-max");
        assert_eq!(sanitize_device_slug("--A  B__C--"), "a-b-c");
        assert_eq!(sanitize_device_slug("  padded\tname  "), "padded-name");
        // Non-ASCII characters are separators, never kept.
        assert_eq!(sanitize_device_slug("GPU—Pro"), "gpu-pro");
    }

    #[test]
    fn sanitize_device_slug_caps_at_48_without_trailing_dash() {
        let truncated = sanitize_device_slug(&"a".repeat(60));
        assert_eq!(truncated.len(), 48);
        assert!(truncated.chars().all(|ch| ch == 'a'));
        // A separator landing exactly on the cap is trimmed away, not kept.
        let mut name = "a".repeat(47);
        name.push_str("-bcdef");
        assert_eq!(sanitize_device_slug(&name), "a".repeat(47));
    }

    #[test]
    fn binary_archive_identity_dir_is_deterministic_and_distinct() {
        let os = (26, 3, 1);
        let first = binary_archive_identity_dir("Apple M4", os, Some(9), true);
        assert_eq!(
            first,
            binary_archive_identity_dir("Apple M4", os, Some(9), true),
            "identical inputs must produce the identical directory name"
        );
        // The hash component is the low 32 bits of the existing FNV-1a helper.
        let fnv8 = fnv1a_64(&[b"Apple M4"]) as u32;
        assert_eq!(
            first,
            format!(
                "apple-m4-{fnv8:08x}-f9-macos26.3.1-b{}-val1-xv{}.r{}-cc{}",
                os_build_slug(),
                BINARY_ARCHIVE_LAYOUT_VERSION,
                BINARY_ARCHIVE_ROUTING_VERSION,
                compile_options_fingerprint(),
            )
        );
        // Distinct devices differ even when their slugs would collide.
        assert_ne!(
            first,
            binary_archive_identity_dir("Apple M4!", os, Some(9), true)
        );
        assert_ne!(
            first,
            binary_archive_identity_dir("Apple M5", os, Some(9), true)
        );
        // Unknown family and validation-off encodings (the Xenora
        // fingerprint segment still trails the validation component).
        assert!(
            binary_archive_identity_dir("Apple M4", os, None, false).contains("-f0-macos26.3.1-")
        );
        assert!(binary_archive_identity_dir("Apple M4", os, None, false).contains("-val0-xv"));
        assert!(
            binary_archive_identity_dir("???", (0, 0, 0), Some(7), false)
                .starts_with("unknown-device-")
        );
    }

    #[test]
    fn identity_namespace_tracks_compile_options_and_os_build() {
        // The compile-options segment is read from the options object this
        // crate actually compiles with, so a future option change cannot
        // silently reuse stale caches: recompute it and require the namespace
        // to carry exactly that segment.
        let dir = binary_archive_identity_dir("Apple M4", (26, 3, 1), Some(9), true);
        assert!(
            dir.contains(&format!("-cc{}", compile_options_fingerprint())),
            "compile-options namespace component must match the current options: {dir}"
        );
        // The OS build string (not just major.minor.patch) is part of the
        // identity, so a driver-only OS update orphans the cache.
        assert!(
            dir.contains(&format!("-b{}-", os_build_slug())),
            "OS build string must be part of the identity: {dir}"
        );
        // The package version is deliberately absent (pure invalidation
        // cost); the layout/routing/options segments carry correctness.
        assert!(!dir.contains("-pkg"), "{dir}");
    }

    #[test]
    fn os_build_slug_prefers_the_build_token() {
        assert_eq!(
            build_slug_from_version_string("Version 14.5 (Build 23F79)"),
            "23f79"
        );
        // No build token: the whole string is sanitized rather than lost.
        assert_eq!(build_slug_from_version_string("Version 14.5"), "version145");
        assert_eq!(build_slug_from_version_string(""), "unknown");
    }

    #[test]
    fn shard_file_names_are_numbered_and_formatted() {
        assert!(shard_file_names(0).is_empty());
        assert_eq!(shard_file_names(1), ["shard-00.metallib"]);
        assert_eq!(
            shard_file_names(3),
            [
                "shard-00.metallib",
                "shard-01.metallib",
                "shard-02.metallib"
            ]
        );
        let many = shard_file_names(101);
        assert_eq!(many.len(), 101);
        assert_eq!(many[99], "shard-99.metallib");
        assert_eq!(many[100], "shard-100.metallib");
    }

    /// Device-level round trip of the asynchronous autosave: 33 distinct
    /// kernels cross the autosave interval (32 recorded functions), which
    /// now enqueues the write instead of serializing inline. The finish
    /// save must complete the pending write (or the already-polled
    /// replacement), and a cold context must execute the early kernels
    /// from the persisted file. Kernels harvested inside the pending
    /// window past the writer's serialize latch are not asserted
    /// persisted: whether they joined the write is timing-dependent, and
    /// skipping them is the documented harvest semantics.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn async_autosave_enqueue_and_finish_flush_roundtrip_on_device() {
        use crate::compute::NativeCompute;

        let dir = std::env::temp_dir().join(format!(
            "xenora-async-autosave-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shard-00.metallib");
        let inputs = [1u32, 2, 3, 4];
        let expected: Vec<u32> = inputs.iter().map(|v| v ^ 0x5a5a_5a5a).collect();
        let kernel = |index: u32| {
            format!(
                "#include <metal_stdlib>\nusing namespace metal;\n\
                 kernel void k{index}(device const uint *input [[buffer(0)]], \
                 device uint *output [[buffer(1)]], \
                 uint index [[thread_position_in_grid]]) \
                 {{ output[index] = input[index] ^ 0x5a5a5a5au; }}"
            )
        };

        let ctx = NativeCompute::new().expect("Metal context should open");
        ctx.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("attach archive from path");
        for index in 0..33_u32 {
            let entry = format!("k{index}");
            assert_eq!(
                ctx.run_words(&kernel(index), &entry, &inputs)
                    .expect("run distinct kernel"),
                expected,
                "build {index} succeeds while the autosave write is async"
            );
        }
        let stats = ctx.binary_archive_stats().expect("archive stats present");
        assert!(
            stats.queued_saves >= 1,
            "crossing the autosave interval enqueued an async save: {stats:?}"
        );
        let saved = ctx
            .save_binary_archives(std::slice::from_ref(&path))
            .expect("finish save flushes any pending async write");
        assert_eq!(saved.len(), 1);
        assert!(saved[0] > 0, "finish save wrote a non-empty archive");
        assert_eq!(
            std::fs::metadata(&path).expect("archive file exists").len(),
            saved[0]
        );

        let cold = NativeCompute::new().expect("second Metal context should open");
        let reopened = cold
            .open_binary_archive(&path)
            .expect("reopen async-saved archive");
        cold.attach_binary_archive(reopened)
            .expect("attach reopened archive");
        assert_eq!(
            cold.run_words(&kernel(0), "k0", &inputs)
                .expect("cold first kernel"),
            expected
        );
        assert_eq!(
            cold.run_words(&kernel(31), "k31", &inputs)
                .expect("cold kernel at the autosave boundary"),
            expected
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Device-level oversize pre-check: with the per-add estimate forced
    /// past the bound (the wr114 shape, where one shard's cumulative
    /// adds estimated to gigabytes), `save_to_path` must refuse before
    /// `serializeToURL` writes anything -- no temp file, no target
    /// file, and the serialized-once latch untouched, so restoring the
    /// estimate lets the same object save successfully afterwards. A
    /// second save on the saved object then hits the archive-level
    /// already-serialized refusal (the CLI session guard prevents
    /// reaching it at finish time; see `runner_graphics.rs`).
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn oversize_estimate_refuses_before_writing_temp_on_device() {
        use crate::compute::NativeCompute;

        let dir = std::env::temp_dir().join(format!(
            "xenora-oversize-precheck-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shard-00.metallib");
        let inputs = [7u32];
        let kernel = "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void k0(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             { output[index] = input[index] ^ 0x5a5a5a5au; }";

        let ctx = NativeCompute::new().expect("Metal context should open");
        ctx.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("attach archive from path");
        assert_eq!(
            ctx.run_words(kernel, "k0", &inputs)
                .expect("run kernel into the shard"),
            vec![7u32 ^ 0x5a5a_5a5a]
        );
        let mut archives = ctx.detach_binary_archives();
        assert_eq!(archives.len(), 1);
        let archive = &mut archives[0];

        let saved_estimate = {
            let mut state = archive.lock_state();
            let saved = state.bytes_per_add_estimate;
            state.bytes_per_add_estimate = u64::MAX / 2;
            saved
        };
        let error = archive
            .save_to_path(&path)
            .expect_err("oversize estimate must refuse before writing");
        assert!(
            error.detail.contains("estimate"),
            "refusal names the estimate: {error}"
        );
        assert!(
            error
                .detail
                .contains("refusing to write oversize temp file"),
            "refusal states no temp was written: {error}"
        );
        assert!(!path.exists(), "no target file was installed");
        // The libraries/ persist cache legitimately exists (the compile
        // above persisted a metallib); the refusal must leave no TEMP
        // file from the refused save itself.
        let temp_leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("temp dir readable")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            temp_leftovers.is_empty(),
            "no temp file left behind: {temp_leftovers:?}"
        );
        assert!(
            !archive.lock_state().serialized,
            "pre-check refusal must not consume the one serialize"
        );

        archive.lock_state().bytes_per_add_estimate = saved_estimate;
        let saved = archive
            .save_to_path(&path)
            .expect("restored estimate saves successfully");
        assert!(saved > 0 && saved <= MAX_ARCHIVE_BYTES);
        assert_eq!(
            std::fs::metadata(&path).expect("archive file exists").len(),
            saved
        );
        let second = archive
            .save_to_path(&path)
            .expect_err("archive-level second serialize is refused");
        assert!(
            second.detail.contains("already serialized"),
            "second save names the latch: {second}"
        );

        let cold = NativeCompute::new().expect("second Metal context should open");
        cold.attach_binary_archive(
            cold.open_binary_archive(&path)
                .expect("reopen saved archive"),
        )
        .expect("attach reopened archive");
        assert_eq!(
            cold.run_words(kernel, "k0", &inputs)
                .expect("cold kernel runs from the persisted file"),
            vec![7u32 ^ 0x5a5a_5a5a]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Device-level multi-shard round trip: eight distinct kernels
    /// harvested across 64 attached shards (the production shard count)
    /// save through `save_binary_archives` -- every written shard file
    /// within the per-shard bound, never-used shards installing no file
    /// at all (the documented empty-shard skip in
    /// `serialize_shard_to_path`) -- and a cold context attached from
    /// the same paths loads them back and runs every named kernel.
    /// This exercises the split persistence the wr114 single-shard
    /// overshoot prevented: no one shard file carries the whole set.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn multi_shard_save_and_cold_load_roundtrip_on_device() {
        use crate::compute::NativeCompute;

        let dir = std::env::temp_dir().join(format!(
            "xenora-multishard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let paths: Vec<PathBuf> = shard_file_names(MAX_ATTACHED_BINARY_ARCHIVES)
            .iter()
            .map(|name| dir.join(name))
            .collect();
        let inputs = [3u32, 4];
        let expected: Vec<u32> = inputs.iter().map(|v| v ^ 0x5a5a_5a5a).collect();
        let kernel = |index: u32| {
            format!(
                "#include <metal_stdlib>\nusing namespace metal;\n\
                 kernel void k{index}(device const uint *input [[buffer(0)]], \
                 device uint *output [[buffer(1)]], \
                 uint index [[thread_position_in_grid]]) \
                 {{ output[index] = input[index] ^ 0x5a5a5a5au; }}"
            )
        };

        let ctx = NativeCompute::new().expect("Metal context should open");
        ctx.attach_binary_archives_from_paths(&paths)
            .expect("attach 64 shards");
        for index in 0..8_u32 {
            assert_eq!(
                ctx.run_words(&kernel(index), &format!("k{index}"), &inputs)
                    .expect("run kernel into its shard"),
                expected,
                "build {index} succeeds"
            );
        }
        let saved = ctx
            .save_binary_archives(&paths)
            .expect("finish save writes every shard");
        assert_eq!(saved.len(), MAX_ATTACHED_BINARY_ARCHIVES);
        assert!(
            saved.iter().any(|bytes| *bytes > 0),
            "at least one shard harvested a kernel and wrote a file: {saved:?}"
        );
        for (path, bytes) in paths.iter().zip(&saved) {
            assert!(
                *bytes <= MAX_ARCHIVE_BYTES,
                "{} written within bound: {bytes}",
                path.display()
            );
            if *bytes == 0 {
                // Never-used shard: the empty-shard skip installs no
                // file; the next attach from this path opens fresh.
                assert!(
                    !path.exists(),
                    "{} unused shard installs no file",
                    path.display()
                );
            } else {
                assert_eq!(
                    std::fs::metadata(path).expect("shard file exists").len(),
                    *bytes,
                    "{}",
                    path.display()
                );
            }
        }

        let cold = NativeCompute::new().expect("second Metal context should open");
        cold.attach_binary_archives_from_paths(&paths)
            .expect("cold attach from saved paths");
        for index in 0..8_u32 {
            assert_eq!(
                cold.run_words(&kernel(index), &format!("k{index}"), &inputs)
                    .expect("cold kernel runs after load"),
                expected,
                "cold build {index} succeeds from the loaded shards"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn miss_build_permits_for_table() {
        // Legacy kill switches dominate any override.
        assert_eq!(miss_build_permits_for(Some("0"), None), usize::MAX);
        assert_eq!(miss_build_permits_for(Some("0"), Some("3")), usize::MAX);
        assert_eq!(miss_build_permits_for(Some("1"), None), 1);
        assert_eq!(miss_build_permits_for(Some("1"), Some("3")), 1);
        // Bounded default, and the explicit override inside its clamp.
        assert_eq!(
            miss_build_permits_for(None, None),
            default_miss_build_parallelism()
        );
        assert_eq!(miss_build_permits_for(None, Some("3")), 3);
        assert_eq!(miss_build_permits_for(Some(""), Some("4")), 4);
        // Out-of-clamp or unparseable overrides fall back to the default
        // (never to zero, which would deadlock every miss build).
        assert_eq!(
            miss_build_permits_for(None, Some("0")),
            default_miss_build_parallelism()
        );
        assert_eq!(
            miss_build_permits_for(None, Some(&MAX_MISS_BUILD_PARALLELISM.to_string().leak())),
            MAX_MISS_BUILD_PARALLELISM
        );
        assert_eq!(
            miss_build_permits_for(None, Some("999")),
            default_miss_build_parallelism()
        );
        assert_eq!(
            miss_build_permits_for(None, Some("many")),
            default_miss_build_parallelism()
        );
    }

    #[test]
    fn counting_semaphore_bounds_concurrency_and_returns_permits() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let semaphore = Arc::new(CountingSemaphore::new(3));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let semaphore = Arc::clone(&semaphore);
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let completed = Arc::clone(&completed);
                std::thread::spawn(move || {
                    let _permit = semaphore.acquire();
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(now, Ordering::SeqCst);
                    // Widen the race window: without the bound these
                    // spins overlap past the permit count.
                    for _ in 0..20_000 {
                        std::hint::spin_loop();
                    }
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::SeqCst), 8);
        assert!(
            max_in_flight.load(Ordering::SeqCst) <= 3,
            "semaphore admitted more builds than its permits"
        );
        assert_eq!(semaphore.available(), 3, "every permit was returned");
    }

    #[test]
    fn counting_semaphore_unbounded_never_blocks() {
        let semaphore = CountingSemaphore::new(usize::MAX);
        // Five permits held at once: the legacy parallel escape hatch.
        let _permits: Vec<_> = (0..5).map(|_| semaphore.acquire()).collect();
        assert_eq!(semaphore.available(), 0);
    }

    #[test]
    fn library_compile_gate_admits_at_most_its_permits() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // The OnceLock may already be initialized by another test in
        // this process; assert against whatever it resolved to.
        let permits = library_compile_permits();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let completed = Arc::clone(&completed);
                std::thread::spawn(move || {
                    with_serial_library_compile(|| {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(now, Ordering::SeqCst);
                        for _ in 0..20_000 {
                            std::hint::spin_loop();
                        }
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        completed.fetch_add(1, Ordering::SeqCst);
                    });
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::SeqCst), 8);
        assert!(
            max_in_flight.load(Ordering::SeqCst) <= permits.min(8),
            "gate admitted more compiles ({}) than its permits ({permits})",
            max_in_flight.load(Ordering::SeqCst)
        );
        // Values pass through the gate unchanged.
        assert_eq!(with_serial_library_compile(|| 42), 42);
    }

    #[test]
    fn library_compile_permits_table() {
        assert_eq!(
            library_compile_permits_for(None, None),
            default_library_compile_parallelism()
        );
        assert_eq!(library_compile_permits_for(Some("1"), None), 1);
        assert_eq!(library_compile_permits_for(Some("0"), None), usize::MAX);
        assert_eq!(library_compile_permits_for(None, Some("3")), 3);
        assert_eq!(
            library_compile_permits_for(None, Some("0")),
            default_library_compile_parallelism()
        );
        assert_eq!(
            library_compile_permits_for(None, Some("99")),
            default_library_compile_parallelism()
        );
        assert_eq!(library_compile_permits_for(Some("1"), Some("8")), 1);
    }

    #[test]
    fn cold_compile_defaults_track_the_prewarm_worker_count() {
        // The mirrored prewarm pool formula: two cores reserved for the
        // guest and host runtime, capped at six.
        assert_eq!(prewarm_worker_count_for(0), 2);
        assert_eq!(prewarm_worker_count_for(1), 2);
        assert_eq!(prewarm_worker_count_for(2), 2);
        assert_eq!(prewarm_worker_count_for(3), 2);
        assert_eq!(prewarm_worker_count_for(4), 2);
        assert_eq!(prewarm_worker_count_for(7), 5);
        assert_eq!(prewarm_worker_count_for(8), 6);
        assert_eq!(prewarm_worker_count_for(16), 6);
        assert_eq!(prewarm_worker_count_for(usize::MAX), 6);

        // Both cold-compile gates default to this machine's prewarm count,
        // which stays inside their override clamps.
        let prewarm = prewarm_worker_count();
        assert_eq!(default_miss_build_parallelism(), prewarm);
        assert_eq!(default_library_compile_parallelism(), prewarm);
        assert!(prewarm <= MAX_MISS_BUILD_PARALLELISM);
        assert!(prewarm <= MAX_LIBRARY_COMPILE_PARALLELISM);
        assert_eq!(miss_build_permits_for(None, None), prewarm);
        assert_eq!(library_compile_permits_for(None, None), prewarm);

        // An explicit override still wins over the default, and the legacy
        // serial switch still dominates the override.
        assert_eq!(miss_build_permits_for(None, Some("3")), 3);
        assert_eq!(library_compile_permits_for(None, Some("3")), 3);
        assert_eq!(miss_build_permits_for(Some("1"), Some("3")), 1);
        assert_eq!(library_compile_permits_for(Some("1"), Some("3")), 1);
    }

    fn sha256_hex(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn sha256_matches_published_vectors() {
        // FIPS 180-4 examples.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Streaming in odd-sized chunks (crossing block boundaries) agrees
        // with the one-shot digest, including the 56-byte padding edge.
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut hasher = Sha256::new();
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        let streamed: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(streamed, sha256_hex(&data));
        let edge = [b'a'; 56];
        let mut hasher = Sha256::new();
        hasher.update(&edge[..55]);
        hasher.update(&edge[55..]);
        let mut one_shot = Sha256::new();
        one_shot.update(&edge);
        assert_eq!(hasher.finalize(), one_shot.finalize());
    }

    #[test]
    fn library_cache_id_separates_source_and_options() {
        use objc2_foundation::NSString;
        use objc2_metal::{MTLCompileOptions, MTLMathFloatingPointFunctions, MTLMathMode};
        let first = MTLCompileOptions::new();
        first.setMathMode(MTLMathMode::Safe);
        first.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
        let same = MTLCompileOptions::new();
        same.setMathMode(MTLMathMode::Safe);
        same.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
        assert_eq!(
            library_cache_id("kernel void a() {}", &first),
            library_cache_id("kernel void a() {}", &same),
            "identical source+options digest identically"
        );
        assert_ne!(
            library_cache_id("kernel void a() {}", &first),
            library_cache_id("kernel void b() {}", &first),
            "source text changes the digest"
        );
        let relaxed = MTLCompileOptions::new();
        relaxed.setMathMode(MTLMathMode::Relaxed);
        relaxed.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
        assert_ne!(
            library_cache_id("kernel void a() {}", &first),
            library_cache_id("kernel void a() {}", &relaxed),
            "math mode changes the digest"
        );
        assert!(library_options_cache_eligible(&first));
        first.setInstallName(Some(&NSString::from_str("@loader_path/x.dylib")));
        assert!(
            !library_options_cache_eligible(&first),
            "install name makes options hashed-path ineligible"
        );
    }

    #[test]
    fn library_cache_id_split_matches_one_shot() {
        use objc2_metal::{MTLCompileOptions, MTLMathFloatingPointFunctions, MTLMathMode};
        let options = MTLCompileOptions::new();
        options.setMathMode(MTLMathMode::Safe);
        options.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
        for source in [
            "",
            "kernel void a() {}",
            "fragment float4 ps() { return float4(1); }",
        ] {
            assert_eq!(
                library_cache_id_from_hasher(msl_content_hasher(source), &options),
                library_cache_id(source, &options),
                "splitting the hasher at the option boundary is byte-identical"
            );
        }
    }

    #[test]
    fn msl_content_id_is_content_addressed_and_memoized_by_allocation() {
        let first: std::sync::Arc<str> = std::sync::Arc::from("kernel void a() {}");
        let second: std::sync::Arc<str> = std::sync::Arc::from("kernel void a() {}");
        // Distinct allocations with equal contents agree (content addressing),
        // and a repeat on the same allocation is served from the memo.
        assert_eq!(
            msl_content_id_cached(&first),
            msl_content_id_cached(&second)
        );
        assert_eq!(msl_content_id_cached(&first), msl_content_id_cached(&first));
        let other: std::sync::Arc<str> = std::sync::Arc::from("kernel void b() {}");
        assert_ne!(msl_content_id_cached(&first), msl_content_id_cached(&other));
    }

    #[test]
    fn library_cache_paths_reuse_archive_root_conventions() {
        use std::path::Path;
        let id = crate::archive::LibraryCacheId([0xab; 32]);
        let root = library_cache_dir_from_save_path(Path::new("/cache/identity/shard-00.metallib"))
            .expect("absolute shard path yields a cache dir");
        assert_eq!(root, Path::new("/cache/identity/libraries"));
        assert_eq!(
            library_metallib_path(&root, &id),
            Path::new(&format!(
                "/cache/identity/libraries/{}.metallib",
                "ab".repeat(32)
            ))
        );
        assert!(
            library_manifest_path(&root, &id)
                .to_string_lossy()
                .ends_with(".funcs")
        );
        // A bare relative shard file names no root: disk cache stays off.
        assert_eq!(
            library_cache_dir_from_save_path(Path::new("shard-00.metallib")),
            None
        );
    }

    #[test]
    fn hashed_library_lru_hit_refreshes_recency() {
        let mut cache = LruCache::new(2);
        assert_eq!(cache.insert(1, "one"), None);
        assert_eq!(cache.insert(2, "two"), None);
        // Touching 1 makes 2 the least recently used entry.
        assert_eq!(cache.get(&1), Some(&"one"));
        assert_eq!(cache.insert(3, "three"), Some("two"));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), Some(&"one"));
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&3), Some(&"three"));
    }

    #[test]
    fn hashed_library_lru_insert_at_cap_evicts_least_recent() {
        let mut cache = LruCache::new(2);
        cache.insert(1, "one");
        cache.insert(2, "two");
        // No hit intervenes: insertion order is recency order, so 1 goes.
        assert_eq!(cache.insert(3, "three"), Some("one"));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get(&2), Some(&"two"));
        assert_eq!(cache.get(&3), Some(&"three"));
    }

    #[test]
    fn hashed_library_lru_existing_key_wins() {
        let mut cache = LruCache::new(2);
        assert_eq!(cache.insert(1, "first"), None);
        assert_eq!(cache.insert(1, "second"), None);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&1), Some(&"first"));
    }

    #[test]
    fn library_manifest_matches_only_the_exact_name_set() {
        let dir = std::env::temp_dir().join(format!(
            "xenora-libmanifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let manifest = dir.join("entry.funcs");
        write_library_manifest(&manifest, &["probe_k".to_string(), "probe_v".to_string()])
            .expect("write manifest");
        assert!(library_manifest_matches(
            &manifest,
            &["probe_v".to_string(), "probe_k".to_string()]
        ));
        assert!(!library_manifest_matches(
            &manifest,
            &["probe_k".to_string()]
        ));
        assert!(!library_manifest_matches(&dir.join("missing.funcs"), &[]));
        assert!(library_manifest_matches(
            &manifest,
            &["probe_k".to_string(), "probe_v".to_string()]
        ));
        assert!(!library_manifest_matches(
            &manifest,
            &["probe_k".to_string(), "probe_k".to_string()]
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On-device round-trip: compile a kernel+vertex+fragment library from
    /// source, persist it as a metallib, load it back with no source compile
    /// (and no serial gate -- this path never touches it), and prove the
    /// loaded functions create working compute and render pipelines. A
    /// tampered manifest turns the load `Invalid`, never a wrong serve.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn persisted_metallib_roundtrip_loads_and_runs() {
        use objc2_foundation::NSString;
        use objc2_metal::{
            MTLBuffer as _, MTLCommandBuffer as _, MTLCommandEncoder as _, MTLCommandQueue as _,
            MTLCompileOptions, MTLComputeCommandEncoder as _, MTLCreateSystemDefaultDevice,
            MTLDevice as _, MTLLibrary as _, MTLMathFloatingPointFunctions, MTLMathMode,
            MTLPixelFormat, MTLRenderPipelineDescriptor, MTLSize,
        };

        let device = MTLCreateSystemDefaultDevice().expect("Metal device should open");
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let source = format!(
            "#include <metal_stdlib>\nusing namespace metal;\n// libcache roundtrip {unique}\n\
             kernel void rt_k(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] ^ 0x5a5a5a5au; }}\n\
             vertex float4 rt_v(uint vid [[vertex_id]]) \
             {{ return float4(float3(float(vid)), 1.0); }}\n\
             fragment float4 rt_f() {{ return float4(1.0, 0.0, 0.0, 1.0); }}"
        );
        let options = MTLCompileOptions::new();
        options.setMathMode(MTLMathMode::Safe);
        options.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(&source), Some(&options))
            .expect("compile library from source");
        let expected_names = sorted_library_function_names(&library);
        assert_eq!(
            expected_names.len(),
            3,
            "kernel+vertex+fragment: {expected_names:?}"
        );

        let dir = std::env::temp_dir().join(format!(
            "xenora-libroundtrip-{}-{unique}",
            std::process::id()
        ));
        let cache_dir = dir.join("libraries");
        let id = library_cache_id(&source, &options);
        let metallib_path = library_metallib_path(&cache_dir, &id);
        let manifest_path = library_manifest_path(&cache_dir, &id);
        let persist_start = Instant::now();
        let written = persist_library_metallib(&device, &library, &metallib_path, &manifest_path)
            .expect("persist metallib");
        let persist_seconds = persist_start.elapsed().as_secs_f64();
        assert!(written > 0, "persist installed a non-empty metallib");
        assert!(metallib_path.exists() && manifest_path.exists());

        let load_start = Instant::now();
        let loaded = match load_cached_library(&device, &cache_dir, &id) {
            CachedLibraryLoad::Hit(library) => library,
            CachedLibraryLoad::Miss => panic!("persisted metallib must load, got miss"),
            CachedLibraryLoad::Invalid(detail) => panic!("persisted metallib invalid: {detail}"),
        };
        let load_seconds = load_start.elapsed().as_secs_f64();
        assert_eq!(sorted_library_function_names(&loaded), expected_names);
        eprintln!(
            "libcache timings: persist={persist_seconds:.6}s disk-load={load_seconds:.6}s \
             metallib={written} bytes (no source compile, no serial gate on load)"
        );

        // Compute pipeline + dispatch from the loaded kernel.
        let kernel = loaded
            .newFunctionWithName(&NSString::from_str("rt_k"))
            .expect("loaded kernel");
        let pipeline = device
            .newComputePipelineStateWithFunction_error(&kernel)
            .expect("compute pipeline from loaded function");
        let inputs: [u32; 4] = [1, 2, 3, 4];
        let make_buffer = |bytes: &[u32]| {
            // SAFETY: `bytes` outlives the newBuffer call copy.
            unsafe {
                device.newBufferWithBytes_length_options(
                    std::ptr::NonNull::new(bytes.as_ptr() as *mut std::ffi::c_void)
                        .expect("non-null"),
                    bytes.len() * 4,
                    objc2_metal::MTLResourceOptions::StorageModeShared,
                )
            }
            .expect("buffer")
        };
        let input_buffer = make_buffer(&inputs);
        let output_buffer = make_buffer(&inputs);
        let queue = device.newCommandQueue().expect("command queue");
        let command = queue.commandBuffer().expect("command buffer");
        let encoder = command.computeCommandEncoder().expect("compute encoder");
        encoder.setComputePipelineState(&pipeline);
        // SAFETY: buffers are device-local, offsets zero, both live to wait.
        unsafe {
            encoder.setBuffer_offset_atIndex(Some(&input_buffer), 0, 0);
            encoder.setBuffer_offset_atIndex(Some(&output_buffer), 0, 1);
        }
        encoder.dispatchThreads_threadsPerThreadgroup(
            MTLSize {
                width: 4,
                height: 1,
                depth: 1,
            },
            MTLSize {
                width: 4,
                height: 1,
                depth: 1,
            },
        );
        encoder.endEncoding();
        command.commit();
        command.waitUntilCompleted();
        // SAFETY: output buffer holds four initialized u32s after completion.
        let output = unsafe {
            std::slice::from_raw_parts(output_buffer.contents().as_ptr().cast::<u32>(), 4)
        };
        let expected: Vec<u32> = inputs.iter().map(|v| v ^ 0x5a5a_5a5a).collect();
        assert_eq!(
            output,
            expected.as_slice(),
            "loaded kernel computes correctly"
        );

        // Render pipeline from the loaded vertex+fragment pair.
        let vertex = loaded
            .newFunctionWithName(&NSString::from_str("rt_v"))
            .expect("loaded vertex");
        let fragment = loaded
            .newFunctionWithName(&NSString::from_str("rt_f"))
            .expect("loaded fragment");
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment index 0 is in range for the fixed 8-attachment array.
        unsafe {
            descriptor
                .colorAttachments()
                .objectAtIndexedSubscript(0)
                .setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        }
        device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .expect("render pipeline from loaded functions");

        // Tampered manifest => Invalid (cold fallback), restored => Hit.
        let manifest_text = std::fs::read_to_string(&manifest_path).expect("read manifest");
        std::fs::write(&manifest_path, format!("{manifest_text}bogus_entry\n"))
            .expect("tamper manifest");
        assert!(
            matches!(
                load_cached_library(&device, &cache_dir, &id),
                CachedLibraryLoad::Invalid(_)
            ),
            "manifest mismatch must not serve the metallib"
        );
        std::fs::write(&manifest_path, &manifest_text).expect("restore manifest");
        assert!(
            matches!(
                load_cached_library(&device, &cache_dir, &id),
                CachedLibraryLoad::Hit(_)
            ),
            "restored manifest serves the metallib again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn archive_cleanup_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xenora-archive-cleanup-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn archive_dir_ceiling_env_parse_table() {
        assert_eq!(
            archive_dir_max_bytes_from(None),
            Some(DEFAULT_ARCHIVE_DIR_MAX_BYTES)
        );
        assert_eq!(archive_dir_max_bytes_from(Some("0")), None);
        assert_eq!(archive_dir_max_bytes_from(Some(" 12345 ")), Some(12345));
        assert_eq!(
            archive_dir_max_bytes_from(Some("junk")),
            Some(DEFAULT_ARCHIVE_DIR_MAX_BYTES)
        );
        assert_eq!(
            archive_dir_max_bytes_from(Some("-1")),
            Some(DEFAULT_ARCHIVE_DIR_MAX_BYTES)
        );
    }

    #[test]
    fn archive_temp_and_uuid_name_classification() {
        assert_eq!(stale_temp_pid(".shard-00.metallib.tmp.4242.7"), Some(4242));
        assert_eq!(stale_temp_pid(".abc.funcs.tmp.99.0"), Some(99));
        // Not our temp shape: user files and malformed lookalikes stay.
        assert_eq!(stale_temp_pid("shard-00.metallib.tmp.1.2"), None);
        assert_eq!(stale_temp_pid(".shard-00.metallib.tmp.x.2"), None);
        assert_eq!(stale_temp_pid(".hidden"), None);
        assert_eq!(stale_temp_pid(".DS_Store"), None);

        assert!(is_uuid_metallib_name(
            "4763F7A8-FF63-41EB-8EE3-9D15C8563CFE.metallib"
        ));
        assert!(is_uuid_metallib_name(
            "4763f7a8-ff63-41eb-8ee3-9d15c8563cfe.metallib"
        ));
        assert!(!is_uuid_metallib_name("shard-00.metallib"));
        assert!(!is_uuid_metallib_name(
            "4763F7A8-FF63-41EB-8EE3-9D15C8563CF.metallib"
        ));
        assert!(!is_uuid_metallib_name(
            "4763F7A8-FF63-41EB-8EE3-9D15C8563CFE.funcs"
        ));
    }

    #[test]
    fn archive_cleanup_removes_stale_only_and_never_user_files() {
        let dir = archive_cleanup_test_dir("stale");
        let libraries = dir.join(LIBRARY_CACHE_DIR_NAME);
        std::fs::create_dir_all(&libraries).expect("create libraries dir");
        // Stranded temp from a dead pid, a UUID scratch file, and a
        // live own-pid temp that must be kept.
        let dead_temp = dir.join(".shard-00.metallib.tmp.999999.3");
        let uuid_scratch = dir.join("4763F7A8-FF63-41EB-8EE3-9D15C8563CFE.metallib");
        let own_temp = dir.join(format!(".shard-01.metallib.tmp.{}.0", std::process::id()));
        let user_file = dir.join("notes.txt");
        let foreign_metallib = dir.join("keep.metallib");
        for path in [
            &dead_temp,
            &uuid_scratch,
            &own_temp,
            &user_file,
            &foreign_metallib,
        ] {
            std::fs::write(path, b"x").expect("seed file");
        }
        let lib_temp = libraries.join(".deadbeef.metallib.tmp.999999.1");
        std::fs::write(&lib_temp, b"x").expect("seed library temp");

        let now = std::time::SystemTime::now();
        // A one-hour grace keeps every just-written file (live-run
        // protection) even though the dead temp's pid is gone.
        let recent = cleanup_archive_dir_inner(&dir, None, Duration::from_secs(3600), &[], now);
        assert_eq!(
            recent.stale_files_removed, 0,
            "recent grace keeps all files"
        );
        assert!(dead_temp.exists() && uuid_scratch.exists());

        // Zero grace: dead-pid temps and UUID scratch go, own-pid temp
        // and non-cache-pattern files stay.
        let stats = cleanup_archive_dir_inner(&dir, None, Duration::ZERO, &[], now);
        assert_eq!(stats.stale_files_removed, 3);
        assert!(!dead_temp.exists(), "dead temp removed");
        assert!(!uuid_scratch.exists(), "uuid scratch removed");
        assert!(!lib_temp.exists(), "library temp removed");
        assert!(own_temp.exists(), "own-pid temp kept");
        assert!(user_file.exists(), "user file kept");
        assert!(foreign_metallib.exists(), "foreign metallib kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_cleanup_evicts_oldest_first_to_ceiling_with_library_pair() {
        let dir = archive_cleanup_test_dir("evict");
        let libraries = dir.join(LIBRARY_CACHE_DIR_NAME);
        std::fs::create_dir_all(&libraries).expect("create libraries dir");
        // The library pair is created first (oldest), then shards in
        // order shard-00 .. shard-02. Equal mtimes break ties by path.
        let hex = "a".repeat(64);
        let lib_metallib = libraries.join(format!("{hex}.metallib"));
        let lib_manifest = libraries.join(format!("{hex}.funcs"));
        std::fs::write(&lib_metallib, vec![0u8; 50]).expect("seed library");
        std::fs::write(&lib_manifest, b"f\n").expect("seed manifest");
        for name in [
            "shard-00.metallib",
            "shard-01.metallib",
            "shard-02.metallib",
        ] {
            std::fs::write(dir.join(name), vec![0u8; 100]).expect("seed shard");
        }
        let user_file = dir.join("notes.txt");
        std::fs::write(&user_file, vec![0u8; 10_000]).expect("seed user file");

        // Accounted total is 352 bytes; a 202-byte ceiling must evict
        // the oldest shard (100) plus the library pair (52) and stop,
        // leaving the two newest shards untouched.
        let protected = dir.join("shard-02.metallib");
        let stats = cleanup_archive_dir_inner(
            &dir,
            Some(202),
            Duration::ZERO,
            std::slice::from_ref(&protected),
            std::time::SystemTime::now(),
        );
        assert!(
            stats.remaining_bytes <= 202,
            "ceiling met, remaining={}",
            stats.remaining_bytes
        );
        assert!(!lib_metallib.exists(), "oldest library evicted");
        assert!(!lib_manifest.exists(), "library manifest evicted with it");
        assert!(!dir.join("shard-00.metallib").exists(), "oldest evicted");
        assert!(
            dir.join("shard-01.metallib").exists(),
            "newer shard survives once the ceiling is met"
        );
        assert!(protected.exists(), "protected shard survives");
        assert!(user_file.exists(), "user file never evicted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end corruption recovery: a garbage shard file is quarantined
    /// when the lazy shard first opens, the session keeps running by
    /// recompiling from source into a rebuilt shard, and the rebuilt shard
    /// serves a cold context afterwards.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn corrupt_shard_is_quarantined_and_rebuilt_on_device() {
        use crate::compute::NativeCompute;

        let dir = std::env::temp_dir().join(format!(
            "xenora-corrupt-shard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shard-00.metallib");
        std::fs::write(&path, b"this is not a metal binary archive").expect("seed corrupt shard");
        // Backdate past the recent-file grace, otherwise the live-run guard
        // deliberately defers the quarantine to a later run.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open shard");
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .expect("backdate shard");
        drop(file);

        let inputs = [7u32];
        let expected = vec![7u32 ^ 0x5a5a_5a5a];
        let kernel = "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void k0(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             { output[index] = input[index] ^ 0x5a5a5a5au; }";

        let ctx = NativeCompute::new().expect("Metal context should open");
        ctx.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("attach corrupt shard path");
        assert_eq!(
            ctx.run_words(kernel, "k0", &inputs)
                .expect("the session rebuilds from source instead of failing"),
            expected
        );
        assert!(
            !path.exists(),
            "the corrupt shard was renamed aside, not retried"
        );
        assert!(
            std::fs::read_dir(&dir)
                .expect("dir readable")
                .flatten()
                .any(|entry| entry
                    .file_name()
                    .to_str()
                    .is_some_and(is_quarantined_shard_name)),
            "a quarantined copy is preserved"
        );

        let saved = ctx
            .save_binary_archives(std::slice::from_ref(&path))
            .expect("the rebuilt shard saves");
        assert_eq!(saved.len(), 1);
        assert!(saved[0] > 0, "rebuilt shard is non-empty");
        assert!(path.exists(), "the rebuilt shard is installed again");

        let cold = NativeCompute::new().expect("second Metal context should open");
        cold.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("cold attach from rebuilt shard");
        assert_eq!(
            cold.run_words(kernel, "k0", &inputs)
                .expect("cold kernel runs from the rebuilt shard"),
            expected
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Write-amplification regression: a shard attached from a valid file and
    /// never used is not rewritten at shutdown. Before dirty-generation
    /// tracking, the finish-time save loaded the whole shard and serialized
    /// identical bytes back over it (a full-file write per untouched shard);
    /// now the save is skipped and reports the already-persisted length.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn unchanged_shard_is_not_rewritten_at_shutdown_on_device() {
        use crate::compute::NativeCompute;

        let dir = std::env::temp_dir().join(format!(
            "xenora-unchanged-shard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shard-00.metallib");
        let inputs = [3u32];
        let kernel = "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void k0(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             { output[index] = input[index] ^ 0x5a5a5a5au; }";

        // Produce a real shard first.
        let warm = NativeCompute::new().expect("Metal context should open");
        warm.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("attach");
        warm.run_words(kernel, "k0", &inputs).expect("harvest k0");
        let written = warm
            .save_binary_archives(std::slice::from_ref(&path))
            .expect("first save writes the shard");
        assert!(written[0] > 0, "the harvested shard is non-empty");
        drop(warm);

        let before = std::fs::metadata(&path).expect("shard exists");
        let before_len = before.len();
        let before_modified = before.modified().expect("mtime");
        assert_eq!(before_len, written[0]);

        // Cold attach, no pipeline work at all: the shutdown save has
        // nothing new to persist.
        let cold = NativeCompute::new().expect("second Metal context should open");
        cold.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("cold attach");
        let saved = cold
            .save_binary_archives(std::slice::from_ref(&path))
            .expect("unchanged save succeeds");
        assert_eq!(
            saved,
            vec![before_len],
            "the unchanged save reports the persisted length"
        );
        let after = std::fs::metadata(&path).expect("shard still exists");
        assert_eq!(
            after.modified().expect("mtime"),
            before_modified,
            "the unchanged shard file was not rewritten ({before_len} bytes kept)"
        );
        assert_eq!(after.len(), before_len);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Device-gated: a clean, idle shard whose periodic-save target was
    /// cleared (a plain attach) still detaches through its remembered source
    /// path. The trim only detaches -- it never writes that path, because it
    /// was not the periodic target.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn idle_trim_detaches_clean_shard_through_source_path_without_periodic_target() {
        use objc2_metal::MTLCreateSystemDefaultDevice;

        let device = MTLCreateSystemDefaultDevice().expect("Metal device should open");
        let dir = archive_cleanup_test_dir("trim");
        let path = dir.join("shard-00.metallib");
        let archive =
            super::PipelineBinaryArchive::deferred(&device, &path).expect("deferred shard");
        // Materialize it from the remembered source path under the shard lock.
        drop(archive.lock_for_search());
        let first = archive.as_archives_array();
        let alias = archive.clone();
        assert!(archive.same_shard(&alias));
        assert_eq!(first.len(), 1);
        assert!(std::ptr::eq(&*first, &*alias.as_archives_array()));
        let replacement = super::PipelineBinaryArchive::deferred(&device, &path).unwrap();
        assert!(!archive.same_shard(&replacement));
        assert!(
            archive
                .inner
                .archive
                .lock()
                .expect("archive slot")
                .is_some(),
            "the search lock materialized the deferred shard"
        );
        // A plain attach leaves no periodic-save target.
        archive.set_periodic_save_path(None);
        {
            let mut state = archive.inner.state.lock().expect("shard state");
            state.last_search = Instant::now() - Duration::from_secs(60);
        }
        archive.trim_if_idle(true);
        assert!(alias.as_archives_array().is_empty());
        assert!(
            archive
                .inner
                .archive
                .lock()
                .expect("archive slot")
                .is_none(),
            "clean idle shard is detached through its source path"
        );
        assert!(
            !path.exists(),
            "the trim detaches without writing the non-periodic source path"
        );
        drop(alias.lock_for_search());
        let reopened = archive.as_archives_array();
        assert_eq!(reopened.len(), 1);
        assert!(!std::ptr::eq(&*first, &*reopened));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_failure_classification_separates_corruption_from_transient_errors() {
        use OpenFailureKind::{Corrupt, Transient, Unclassified};

        // Explicit corruption wording on an existing file: quarantine.
        assert_eq!(
            archive_open_failure_kind(Some(4096), "Invalid binary archive", None),
            Corrupt
        );
        assert_eq!(
            archive_open_failure_kind(Some(4096), "The archive is truncated", None),
            Corrupt
        );
        assert_eq!(
            archive_open_failure_kind(Some(4096), "unsupported archive version", None),
            Corrupt
        );
        // A zero-length existing file can never be an archive this crate
        // wrote (zero-length output is refused on save): confirmed corrupt.
        assert_eq!(archive_open_failure_kind(Some(0), "opaque", None), Corrupt);
        // ... but an explicit transient signal still wins over the length.
        assert_eq!(
            archive_open_failure_kind(Some(0), "permission denied", Some(13)),
            Transient
        );

        // Transient errno and wording: never quarantine.
        for code in [
            1,  /* EPERM */
            5,  /* EIO */
            13, /* EACCES */
            28, /* ENOSPC */
            12, /* ENOMEM */
        ] {
            assert_eq!(
                archive_open_failure_kind(Some(4096), "opaque", Some(code)),
                Transient,
                "errno {code} is an environment failure"
            );
        }
        assert_eq!(
            archive_open_failure_kind(Some(4096), "Input/output error", None),
            Transient
        );
        assert_eq!(
            archive_open_failure_kind(Some(4096), "No space left on device", None),
            Transient
        );
        assert_eq!(
            archive_open_failure_kind(None, "The file does not exist", None),
            Transient
        );

        // Nothing recognizable: retried, counted, quarantined only after
        // the threshold.
        assert_eq!(
            archive_open_failure_kind(Some(4096), "MTLCompilerErrorDomain Code=1", None),
            Unclassified
        );
        // EINVAL on an already-validated path points at the contents.
        assert_eq!(
            archive_open_failure_kind(Some(4096), "opaque", Some(22)),
            Corrupt
        );

        // Filesystem errors use the same split.
        assert_eq!(
            classify_io_error(&std::io::Error::from_raw_os_error(13)),
            Transient
        );
        assert_eq!(
            classify_io_error(&std::io::Error::from_raw_os_error(28)),
            Transient
        );
        assert_eq!(
            classify_io_error(&std::io::Error::from_raw_os_error(5)),
            Transient
        );
        assert_eq!(
            classify_io_error(&std::io::Error::from_raw_os_error(2)),
            Transient,
            "a vanished file is not a corrupt one"
        );
        assert_eq!(
            classify_io_error(&std::io::Error::from_raw_os_error(22)),
            Corrupt
        );
        assert_eq!(
            classify_io_error(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            Transient
        );
    }

    #[test]
    fn quarantine_renames_only_the_corrupt_shard_and_preserves_healthy_ones() {
        let dir = archive_cleanup_test_dir("quarantine");
        let corrupt = dir.join("shard-00.metallib");
        let healthy = dir.join("shard-01.metallib");
        let second = dir.join("shard-02.metallib");
        std::fs::write(&corrupt, b"definitely not a metallib").expect("seed corrupt shard");
        std::fs::write(&healthy, b"healthy shard bytes").expect("seed healthy shard");
        std::fs::write(&second, b"another healthy shard").expect("seed second shard");

        let quarantined = quarantine_corrupt_shard(&corrupt, 1_700_000_000).expect("quarantine");
        assert_eq!(
            quarantined.file_name().and_then(|n| n.to_str()),
            Some("shard-00.metallib.corrupt-1700000000")
        );
        assert!(!corrupt.exists(), "the corrupt shard path is now absent");
        assert_eq!(
            std::fs::read(&quarantined).expect("quarantined bytes"),
            b"definitely not a metallib",
            "quarantine preserves the bytes exactly"
        );
        assert_eq!(
            std::fs::read(&healthy).expect("healthy shard"),
            b"healthy shard bytes",
            "a healthy shard is untouched"
        );
        assert_eq!(
            std::fs::read(&second).expect("second shard"),
            b"another healthy shard"
        );
        assert!(is_quarantined_shard_name(
            "shard-00.metallib.corrupt-1700000000"
        ));
        assert!(!is_quarantined_shard_name("shard-01.metallib"));

        // A second corruption within the same second gets a unique name.
        std::fs::write(&corrupt, b"corrupt again").expect("reseed corrupt shard");
        let again = quarantine_corrupt_shard(&corrupt, 1_700_000_000).expect("second quarantine");
        assert_eq!(
            again.file_name().and_then(|n| n.to_str()),
            Some("shard-00.metallib.corrupt-1700000000-1")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_length_truncated_shard_is_confirmed_corrupt_and_quarantined() {
        let dir = archive_cleanup_test_dir("truncated");
        let truncated = dir.join("shard-03.metallib");
        std::fs::write(&truncated, b"").expect("seed truncated shard");
        assert_eq!(
            archive_open_failure_kind(Some(0), "unreadable", None),
            OpenFailureKind::Corrupt,
            "a zero-length shard is structurally impossible"
        );
        let quarantined = quarantine_corrupt_shard(&truncated, 42).expect("quarantine truncated");
        assert!(!truncated.exists());
        assert_eq!(
            std::fs::metadata(&quarantined)
                .expect("quarantined exists")
                .len(),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quarantine_prunes_oldest_copies_beyond_retention() {
        let dir = archive_cleanup_test_dir("prune");
        let shard = dir.join("shard-00.metallib");
        for stamp in 1..=6u64 {
            std::fs::write(dir.join(format!("shard-00.metallib.corrupt-{stamp}")), b"x")
                .expect("seed quarantine copy");
        }
        // Unrelated files are never pruned.
        let unrelated = dir.join("shard-00.metallib.backup");
        std::fs::write(&unrelated, b"keep").expect("seed unrelated");
        prune_quarantined_copies(&shard, 4);
        for stamp in 1..=2u64 {
            assert!(
                !dir.join(format!("shard-00.metallib.corrupt-{stamp}"))
                    .exists(),
                "oldest copy {stamp} pruned"
            );
        }
        for stamp in 3..=6u64 {
            assert!(
                dir.join(format!("shard-00.metallib.corrupt-{stamp}"))
                    .exists(),
                "newest copies kept ({stamp})"
            );
        }
        assert!(unrelated.exists(), "non-quarantine names are never pruned");

        // Quarantine copies count toward the directory ceiling: a one-byte
        // ceiling evicts the oldest copies first (the four copies are one
        // byte each), so corruption evidence can never grow the cache
        // without bound.
        let stats = cleanup_archive_dir_inner(
            &dir,
            Some(1),
            Duration::ZERO,
            &[],
            std::time::SystemTime::now(),
        );
        assert_eq!(stats.evicted_files, 3, "{stats:?}");
        assert!(stats.remaining_bytes <= 1);
        assert!(dir.join("shard-00.metallib.corrupt-6").exists());
        assert!(unrelated.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_write_temp_is_cleaned_and_shard_untouched() {
        let dir = archive_cleanup_test_dir("interrupted");
        let shard = dir.join("shard-00.metallib");
        std::fs::write(&shard, b"healthy archive").expect("seed shard");
        // A killed run's stranded temp: our own shape, another pid.
        let stranded = dir.join(".shard-00.metallib.tmp.999999.4");
        std::fs::write(&stranded, b"partial write").expect("seed stranded temp");
        // A live run's temp (own pid) must be kept.
        let live = dir.join(format!(".shard-00.metallib.tmp.{}.5", std::process::id()));
        std::fs::write(&live, b"in flight").expect("seed live temp");

        let stats = cleanup_archive_dir_inner(
            &dir,
            None,
            Duration::ZERO,
            &[],
            std::time::SystemTime::now(),
        );
        assert_eq!(stats.stale_files_removed, 1);
        assert!(!stranded.exists(), "interrupted write is removed");
        assert!(live.exists(), "a live run's temp is kept");
        assert_eq!(
            std::fs::read(&shard).expect("shard survives"),
            b"healthy archive",
            "the healthy shard is untouched by cleanup"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unclassified_open_failures_quarantine_after_threshold() {
        let dir = archive_cleanup_test_dir("threshold");
        let shard = dir.join("shard-05.metallib");
        std::fs::write(&shard, b"mystery bytes").expect("seed shard");
        // Past the recent-file grace, so quarantine is not deferred.
        let now = std::time::SystemTime::now() + Duration::from_secs(3600);

        // A transient failure never quarantines and never counts.
        assert!(!maybe_quarantine_after_open_failure(
            &shard,
            OpenFailureKind::Transient,
            now
        ));
        assert_eq!(read_open_failure_count(&shard), 0);
        assert!(shard.exists());

        // Unclassified failures accumulate across "restarts" (the sidecar
        // is the cross-process state) and quarantine on the threshold-th.
        for attempt in 1..OPEN_FAILURE_QUARANTINE_THRESHOLD {
            assert!(
                !maybe_quarantine_after_open_failure(&shard, OpenFailureKind::Unclassified, now),
                "attempt {attempt} below threshold"
            );
            assert_eq!(read_open_failure_count(&shard), attempt);
            assert!(shard.exists());
        }
        assert!(maybe_quarantine_after_open_failure(
            &shard,
            OpenFailureKind::Unclassified,
            now
        ));
        assert!(!shard.exists(), "quarantined at the threshold");
        assert_eq!(
            read_open_failure_count(&shard),
            0,
            "the failure count is cleared after quarantine"
        );
        assert!(
            std::fs::read_dir(&dir)
                .expect("dir readable")
                .flatten()
                .any(|entry| entry
                    .file_name()
                    .to_str()
                    .is_some_and(is_quarantined_shard_name)),
            "the shard was renamed aside"
        );

        // Confirmed corruption quarantines on the first failure, but never
        // a file a concurrent run may still own (recent mtime).
        let other = dir.join("shard-06.metallib");
        std::fs::write(&other, b"bad").expect("seed other shard");
        assert!(!maybe_quarantine_after_open_failure(
            &other,
            OpenFailureKind::Corrupt,
            std::time::SystemTime::now()
        ));
        assert!(other.exists(), "recent shard is left to the next run");
        assert!(maybe_quarantine_after_open_failure(
            &other,
            OpenFailureKind::Corrupt,
            now
        ));
        assert!(!other.exists());

        // A successful open clears a stale count.
        let third = dir.join("shard-07.metallib");
        write_open_failure_count(&third, 2);
        assert_eq!(read_open_failure_count(&third), 2);
        write_open_failure_count(&third, 0);
        assert_eq!(read_open_failure_count(&third), 0);
        assert!(!open_failure_count_path(&third).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_is_redundant_only_for_unchanged_persisted_shard() {
        let path = PathBuf::from("/tmp/shard-00.metallib");
        // A clean shard object opened from a 100-byte file at `path`.
        let clean_state = || ArchiveState {
            last_search: Instant::now(),
            stats: BinaryArchiveStats::default(),
            stats_base: BinaryArchiveStats::default(),
            autosave_failed: false,
            serialized: false,
            completed_save: None,
            applied_save: None,
            lazy_open_failed: false,
            quarantined: false,
            base_len: 100,
            bytes_per_add_estimate: DEFAULT_BYTES_PER_ADD_ESTIMATE,
            bytes_per_add_measured: true,
        };
        assert!(save_is_redundant(
            &clean_state(),
            Some(&path),
            &path,
            Some(100)
        ));
        // Anything harvested since the last save makes the rewrite meaningful.
        let mut dirty = clean_state();
        dirty.stats.recorded_functions = 1;
        assert!(!save_is_redundant(&dirty, Some(&path), &path, Some(100)));
        // A serialized object must never be considered clean.
        let mut latched = clean_state();
        latched.serialized = true;
        assert!(!save_is_redundant(&latched, Some(&path), &path, Some(100)));
        // The file on disk must still be the recorded one.
        assert!(!save_is_redundant(
            &clean_state(),
            Some(&path),
            &path,
            Some(99)
        ));
        assert!(!save_is_redundant(&clean_state(), Some(&path), &path, None));
        // A different target, or none at all, is not redundant.
        let other = PathBuf::from("/tmp/shard-01.metallib");
        assert!(!save_is_redundant(
            &clean_state(),
            Some(&path),
            &other,
            Some(100)
        ));
        assert!(!save_is_redundant(&clean_state(), None, &path, Some(100)));
        // An empty object has nothing persisted to keep.
        let mut empty = clean_state();
        empty.base_len = 0;
        assert!(!save_is_redundant(&empty, Some(&path), &path, Some(0)));
    }
}
