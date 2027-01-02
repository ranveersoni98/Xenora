use super::super::events::{EVENT_MODIFY_STATE, Waitable};
use super::super::{GuestObject, ServicesState};
use super::*;
use crate::imports::Win64Args;
use crate::tasks::{QOS_CLASS_BACKGROUND, QOS_CLASS_UTILITY, apply_host_qos};
use std::collections::{BTreeMap, VecDeque};
use std::ops::Deref;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PENDING: u64 = 0x8000000a;
const ABORT: u64 = 0x80004004;
const NOT_IMPL: u64 = 0x80004001;
const FAIL: u64 = 0x80004005;
// Transfer-failure HRESULT shapes carried in-order to the next status
// marker (larpcity/larp dstorage.rs `END_OF_FILE` / `INVALID_DATA`,
// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)` / `(ERROR_INVALID_DATA)`):
// a short file read is not a generic failure, and a bad compressed
// stream is not E_FAIL. Guest-memory access and refused destinations
// answer `CIV_INVALIDARG`; host allocation failure answers
// `E_OUTOFMEMORY`; a panicking worker or a lost result channel keeps
// `FAIL`, exactly as upstream's `WORKER_PANICKED = E_FAIL`.
const DS_EOF: u64 = 0x8007_0026;
const DS_INVALID_DATA: u64 = 0x8007_000d;

/// Map a host file-read error to the status HRESULT a transfer reports.
fn ds_read_hr(error: &std::io::Error) -> u64 {
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => DS_EOF,
        std::io::ErrorKind::InvalidInput => CIV_INVALIDARG,
        _ => error
            .raw_os_error()
            .map_or(FAIL, |code| 0x8007_0000 | (code as u64 & 0xffff)),
    }
}
const STATUS_SPAN: usize = 48;
const QUEUE_SPAN: usize = 120;
const MAX_STATUS: usize = 1024;
const MAX_QUEUE: usize = 8192;
const MAX_LIVE_QUEUES: usize = 64;
const MAX_LIVE_STATUS_ARRAYS: usize = 128;
// Queued descriptors do not hold input/output allocations. Charge only
// conservative metadata; per-transfer scratch is separately bounded by MAX_COPY.
const PENDING_REQUEST_BYTES: usize = 256;
const MAX_BYTES: usize = MAX_QUEUE * PENDING_REQUEST_BYTES;
const MAX_COPY: usize = 16 * 1024 * 1024;
// Bounded retention for decoded worker buffers, kept-mip style: decoded
// outputs are large and repeatedly re-allocated per job, so a finished
// buffer returns to a shared pool instead of being freed. Retention is
// capped by total capacity bytes (the host cost) and by entry count, and
// trimming is batched with hysteresis: crossing the high-water mark
// evicts oldest-first down to the low-water mark in one pass, rather
// than shedding exactly one buffer per insert at the cap (which would
// thrash the buffer the next same-size chunk is about to need). A single
// buffer larger than the high-water mark is never retained.
const MAX_RETAINED_DECODED_BYTES: usize = 64 * 1024 * 1024;
const RETAINED_DECODED_LOW_WATER: usize = 48 * 1024 * 1024;
const MAX_RETAINED_DECODED_BUFFERS: usize = 64;

/// Upper bound on file workers, env-configured. The drain's per-slot
/// arrays are sized by this constant, so no count may exceed it.
///
/// 64 (up from 16): the completion path is latency-bound on small
/// reads over the SMB-backed stream — a streaming batch's copies
/// average ~175 KB per read (the 711 MiB stream pool drains through
/// ~4200 completions in the w2-nokeys run), so by Little's law the
/// cohort's throughput ceiling is in-flight bytes per round trip.
/// At the measured 73 MB/s link that ceiling saturates the link
/// only when the round trip is at most ~38 ms with 16 workers
/// (16 × 175 KB ≈ 2.8 MB in flight), ~77 ms at 32 (5.6 MB), or
/// ~150 ms at 64 (11.2 MB). Network-share round trips can exceed
/// 38 ms, which is why the env override now reaches 64:
/// `XENORA_DS_FILE_WORKERS` is the explicit opt-in for a
/// high-latency share, the same knob other emulators expose for
/// network storage. Where the link/server is the true cap the
/// extra slots simply queue behind it.
///
/// In-flight *bytes* stay bounded by the staging budget regardless
/// of slot count: the drain charges each copy's staging bytes
/// (file input, plus the zlib intermediate when present) before
/// submitting it and stops priming on a refusal, so beyond the
/// first charge admitted at empty staging, in-flight staged bytes
/// stay within the budget (32 MiB by default) however deep the
/// cohort is; slots past that point just stay free. That makes
/// staging, not cohort size, the memory bound — and sets the
/// default cap below: at 32 workers staging already binds for
/// ≥1 MiB average charges (32 × 1 MiB = the 32 MiB budget), while
/// at the measured ~175 KB average even 64 workers hold only
/// ~11 MB (the budget fits ~190 such reads), so the slot count
/// binds and 64 is left as the env opt-in rather than the default
/// for local disks. Each slot still carries at most one
/// outstanding job over capacity-1 channels.
const MAX_FILE_WORKERS: usize = 64;
/// Default-count cap (before the `parallelism - 2` limit in
/// `default_config`): doubling the old 16-worker cohort raises the
/// break-even round trip from ~38 ms to ~77 ms at the measured
/// 73 MB/s / ~175 KB average, without paying for a 64-thread pool
/// on local storage where round trips are sub-millisecond and the
/// extra slots cannot help.
const DEFAULT_MAX_FILE_WORKERS: usize = 32;
type ReadSource = super::super::files::PhoenixReadSource;

#[derive(Clone, Copy, Default)]
pub(super) enum FileWorkerConfig {
    #[default]
    Inline,
    Parallel(usize),
    Invalid,
}

impl FileWorkerConfig {
    pub(super) fn from_env() -> Self {
        match std::env::var("XENORA_DS_FILE_WORKERS") {
            Ok(value) => Self::parse(&value),
            Err(std::env::VarError::NotPresent) => Self::default_config(),
            Err(_) => Self::Invalid,
        }
    }

    /// Default when the env var is unset: parallel workers past inline,
    /// capped at `min(parallelism - 2, DEFAULT_MAX_FILE_WORKERS)` so two
    /// cores stay free for the guest/drain thread, inline when that
    /// leaves no worker or parallelism is unavailable. The env var
    /// bypasses both caps up to `MAX_FILE_WORKERS` (see its note).
    fn default_config() -> Self {
        match std::thread::available_parallelism() {
            Ok(parallelism) => {
                match parallelism.get().saturating_sub(2).min(DEFAULT_MAX_FILE_WORKERS) {
                    0 => Self::Inline,
                    count => Self::Parallel(count),
                }
            }
            Err(_) => Self::Inline,
        }
    }

    fn parse(value: &str) -> Self {
        match value.parse::<usize>() {
            Ok(0) => Self::Inline,
            Ok(count) if count <= MAX_FILE_WORKERS => Self::Parallel(count),
            _ => Self::Invalid,
        }
    }
}

/// Apple `QOS_CLASS_DEFAULT` raw value (`<sys/qos.h>`), mirroring
/// PSO's local `SLOT86_QOS_CLASS_DEFAULT` (pso.rs): local because
/// `tasks.rs` exports only BACKGROUND/UTILITY, and promotion sets
/// through `apply_host_qos`, which already honors
/// `XENORA_HOST_QOS=0`.
const DS_QOS_CLASS_DEFAULT: u32 = 0x15;
/// Apple `QOS_CLASS_USER_INITIATED` raw value (`<sys/qos.h>`).
const DS_QOS_CLASS_USER_INITIATED: u32 = 0x19;
/// Apple `QOS_CLASS_USER_INTERACTIVE` raw value (`<sys/qos.h>`).
const DS_QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
/// Apple `QOS_CLASS_UNSPECIFIED` raw value (`<sys/qos.h>`).
const DS_QOS_CLASS_UNSPECIFIED: u32 = 0x00;

/// Whether host QoS mutation is opted out via `XENORA_HOST_QOS=0`
/// (read once), mirroring `tasks.rs::host_qos_disabled` (private
/// there) and the timeline/present-window local copies. Off
/// macOS ARM64 this returns false; the get helper is a no-op there.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn ds_host_qos_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var("XENORA_HOST_QOS").is_ok_and(|value| value == "0"))
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn ds_host_qos_disabled() -> bool {
    false
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    /// `pthread_get_qos_class_np(pthread_t, qos_class_t*, int*)` from
    /// libSystem (`<pthread/qos.h>`, macOS 10.10+).
    fn pthread_get_qos_class_np(
        thread: *mut std::ffi::c_void,
        qos_class: *mut u32,
        relative_priority: *mut i32,
    ) -> i32;
    /// `pthread_self()` from libSystem.
    fn pthread_self() -> *mut std::ffi::c_void;
}

/// Current thread's QoS class, or `None` when it cannot be read
/// (non-macOS ARM64 host, `XENORA_HOST_QOS=0`, or a get failure):
/// promotion is then skipped rather than guessed. Timeline pattern
/// (`crates/metal/src/timeline.rs` `pthread_get_qos_class_np` read).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn ds_current_host_qos() -> Option<u32> {
    if ds_host_qos_disabled() {
        return None;
    }
    let mut current = DS_QOS_CLASS_UNSPECIFIED;
    // SAFETY: `pthread_self` returns the calling thread handle; the
    // output pointers refer to live stack variables for the call.
    let error =
        unsafe { pthread_get_qos_class_np(pthread_self(), &mut current, std::ptr::null_mut()) };
    if error == 0 {
        Some(current)
    } else {
        None
    }
}

/// No-op counterpart of `ds_current_host_qos` off macOS ARM64.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn ds_current_host_qos() -> Option<u32> {
    None
}

/// Promotion target for a thread parked below DEFAULT (timeline
/// pattern, pure so the table is testable without touching a real
/// thread): DEFAULT from UNSPECIFIED/BACKGROUND/UTILITY only.
/// DEFAULT itself, USER_INITIATED, USER_INTERACTIVE and unknown
/// classes are left untouched (never downgrade), as is everything
/// under the `XENORA_HOST_QOS=0` opt-out.
fn ds_worker_qos_promotion(current: u32, disabled: bool) -> Option<u32> {
    if disabled {
        return None;
    }
    match current {
        DS_QOS_CLASS_UNSPECIFIED | QOS_CLASS_BACKGROUND | QOS_CLASS_UTILITY => {
            Some(DS_QOS_CLASS_DEFAULT)
        }
        _ => None,
    }
}

/// QoS class to restore after a promoted job: the saved previous
/// class when it is a known SDK class, else UTILITY (this pool's
/// baseline, as in PSO's demote-to-UTILITY).
fn ds_worker_qos_restore(previous: u32) -> u32 {
    match previous {
        QOS_CLASS_BACKGROUND
        | QOS_CLASS_UTILITY
        | DS_QOS_CLASS_DEFAULT
        | DS_QOS_CLASS_USER_INITIATED
        | DS_QOS_CLASS_USER_INTERACTIVE => previous,
        _ => QOS_CLASS_UTILITY,
    }
}

/// RAII promote-on-wait guard (PSO priority-lane pattern,
/// pso.rs `apply_host_qos` promote/demote): raises the calling
/// thread to DEFAULT for one job and restores its saved previous
/// QoS on drop, on the panic path too. A drain submits file jobs
/// and then blocks receiving their results while holding the
/// Factory mutex, so leaving the workers at UTILITY inverts
/// priority against the waiting guest thread (srt54558 #262
/// lesson). DEFAULT, not USER_INITIATED: bulk file IO must not
/// outrank interactive guest work, only stop starving behind it.
/// No-op when the current class is already at/above DEFAULT, when
/// `XENORA_HOST_QOS=0`, or off macOS ARM64.
struct DsQosGuard {
    previous: Option<u32>,
}

impl DsQosGuard {
    fn promote() -> Self {
        let Some(current) = ds_current_host_qos() else {
            return Self { previous: None };
        };
        match ds_worker_qos_promotion(current, ds_host_qos_disabled()) {
            Some(target) => {
                apply_host_qos(target);
                Self {
                    previous: Some(current),
                }
            }
            None => Self { previous: None },
        }
    }
}

impl Drop for DsQosGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            apply_host_qos(ds_worker_qos_restore(previous));
        }
    }
}

std::thread_local! {
    /// True only on the held-batch watchdog thread while it runs
    /// its lock+drain section (set by `DsWatchdogDrainGuard` in
    /// storage_batch_register.rs). Job submission reads it on the
    /// draining thread: jobs submitted from any other thread come
    /// from a guest-triggered drain whose guest thread blocks on
    /// the result under the Factory mutex, so those workers
    /// promote per job; watchdog-submitted jobs stay at UTILITY
    /// and only the watchdog thread itself promotes (register.rs).
    static DS_DRAIN_ON_WATCHDOG: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

fn ds_drain_on_watchdog() -> bool {
    DS_DRAIN_ON_WATCHDOG.with(|on_watchdog| on_watchdog.get())
}

/// Watchdog drain-section guard: marks this thread as the watchdog
/// drainer for job classification and promotes it to DEFAULT for
/// the lock+drain section only. Drop clears the marker and
/// restores the previous QoS (normally UTILITY, where the 1 s
/// watchdog sleep stays).
struct DsWatchdogDrainGuard {
    _qos: DsQosGuard,
}

impl DsWatchdogDrainGuard {
    fn enter() -> Self {
        DS_DRAIN_ON_WATCHDOG.with(|on_watchdog| on_watchdog.set(true));
        Self {
            _qos: DsQosGuard::promote(),
        }
    }
}

impl Drop for DsWatchdogDrainGuard {
    fn drop(&mut self) {
        // `try_with`: the thread-local may already be destroyed if
        // this guard is dropped during thread teardown.
        let _ = DS_DRAIN_ON_WATCHDOG.try_with(|on_watchdog| on_watchdog.set(false));
    }
}

// Shared only by already charged jobs from one submission pass. A failed
// wider read cannot determine which individual ranges remain readable.
struct ReadGroup {
    start: u64,
    len: usize,
    data: std::sync::OnceLock<Option<Vec<u8>>>,
}

impl ReadGroup {
    // Keep at least half the cohort available for outstanding work.
    // Larger cohorts can collect longer runs without splitting at eight.
    fn refill_limit(workers: usize) -> usize {
        (workers / 2).clamp(8, 16)
    }

    fn refill_ready(
        free: usize,
        limit: usize,
        mut ranges: impl Iterator<Item = (u64, usize)>,
    ) -> bool {
        if free == 0 || free >= limit {
            return free != 0;
        }
        let Some((start, len)) = ranges.next() else {
            return false;
        };
        let mut end = start.saturating_add(len as u64);
        for _ in 0..free {
            let Some((offset, len)) = ranges.next() else {
                return true;
            };
            let Some(next) = Self::extend(start, end, offset, len) else {
                return true;
            };
            end = next;
        }
        false
    }

    fn extend(start: u64, end: u64, offset: u64, len: usize) -> Option<u64> {
        let gap = offset.checked_sub(end)?;
        let next = offset.checked_add(len as u64)?;
        (gap <= 4096 && len != 0 && next.checked_sub(start)? <= 256 * 1024).then_some(next)
    }

    fn range(
        &self,
        offset: u64,
        len: usize,
        fetch: impl FnOnce(u64, &mut [u8]) -> std::io::Result<()>,
    ) -> Option<&[u8]> {
        let pos = usize::try_from(offset.checked_sub(self.start)?).ok()?;
        let end = pos.checked_add(len)?;
        if end > self.len {
            return None;
        }
        let data = self.data.get_or_init(|| {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(self.len).ok()?;
            bytes.resize(self.len, 0);
            fetch(self.start, &mut bytes).ok()?;
            Some(bytes)
        }).as_ref()?;
        data.get(pos..end)
    }
}

#[test]
fn grouped_read_fetches_once_and_keeps_failed_output_private() {
    let new_group = || ReadGroup { start: 42, len: 8, data: std::sync::OnceLock::new() };
    let group = new_group();
    let tail = group.range(48, 2, |start, buf| {
        assert_eq!(start, 42);
        buf.copy_from_slice(b"abcdefgh");
        Ok(())
    }).unwrap();
    assert_eq!(tail, b"gh");
    let head = group.range(42, 2, |_, _| panic!("second host read")).unwrap();
    assert_eq!(head, b"ab");
    assert_eq!(tail.as_ptr(), head.as_ptr().wrapping_add(6));
    assert!(group.range(49, 2, |_, _| unreachable!()).is_none());
    assert!(group.range(41, 2, |_, _| unreachable!()).is_none());
    let failed = new_group();
    assert!(failed.range(42, 2, |_, buf| {
        buf[0] = 1;
        Err(std::io::ErrorKind::UnexpectedEof.into())
    }).is_none());
    assert!(failed.range(48, 2, |_, _| panic!("retried entire group")).is_none());
    assert_eq!(head, b"ab");
}

#[test]
fn grouped_read_refills_at_span_boundary_or_eight_slots() {
    let limit = ReadGroup::refill_limit(16);
    assert_eq!(limit, 8);
    let ranges = (0..3676).map(|i| (i * 38 * 1024, 36 * 1024));
    assert!(!ReadGroup::refill_ready(5, limit, ranges.clone()));
    assert!(ReadGroup::refill_ready(6, limit, ranges.clone()));
    assert!(ReadGroup::refill_ready(2, limit, ranges.take(2)));
    let tiny = (0..32).map(|i| (i, 1));
    assert!(!ReadGroup::refill_ready(7, limit, tiny.clone()));
    assert!(ReadGroup::refill_ready(8, limit, tiny));

    // Synthetic uniform spacing, six reads per 256 KiB span. Both
    // schedulers start with 64 slots and refill after ordered landings.
    let spans = |adaptive: bool| {
        let mut remaining = 3676usize - 64;
        let mut reads = 64usize.div_ceil(6);
        while remaining > 0 {
            let free = (1..=8)
                .find(|&free| {
                    free == 8 || (adaptive && ReadGroup::refill_ready(
                        free,
                        limit,
                        (0..remaining as u64).map(|i| (i * 38 * 1024, 36 * 1024)),
                    ))
                })
                .unwrap();
            let batch = free.min(remaining);
            reads += batch.div_ceil(6);
            remaining -= batch;
        }
        reads
    };
    assert_eq!(spans(false), 914);
    assert_eq!(spans(true), 613);
}

#[test]
fn grouped_read_large_cohort_collects_dense_runs_only() {
    let limit = ReadGroup::refill_limit(64);
    assert_eq!(limit, 16);
    let dense = (0..32).map(|i| (i * 16384, 16384));
    assert!(!ReadGroup::refill_ready(8, limit, dense.clone()));
    assert!(ReadGroup::refill_ready(16, limit, dense));
    assert!(ReadGroup::refill_ready(1, limit, [(0, 16), (8192, 16)].into_iter()));
    assert!(ReadGroup::refill_ready(1, limit, [(0, 16)].into_iter()));
}

#[cfg(test)]
#[test]
fn grouped_read_limits_forward_gaps_and_span() {
    assert_eq!(ReadGroup::extend(0, 10, 4106, 20), Some(4126));
    assert_eq!(ReadGroup::extend(0, 10, 4107, 20), None);
    assert_eq!(ReadGroup::extend(0, 10, 9, 20), None);
    assert_eq!(ReadGroup::extend(0, 262144, 262144, 1), None);
    assert_eq!(ReadGroup::extend(0, u64::MAX, u64::MAX, 1), None);
}

struct FileJob {
    group: Option<Arc<ReadGroup>>,
    source: Arc<ReadSource>,
    offset: u64,
    input: usize,
    output: usize,
    zlib: bool,
    bcpack: u8,
    intermediate: usize,
    scratch: Vec<u8>,
    decoded_pool: Arc<DecodedPool>,
    /// Priority-lane flag (PSO pattern): true when a guest-triggered
    /// drain submitted this job, so the worker promotes to DEFAULT
    /// while running it and demotes back after (see `DsQosGuard`).
    guest_triggered: bool,
}

/// Shared retention pool for decoded worker output buffers (see the
/// `MAX_RETAINED_DECODED_BYTES` note). One pool per `FileWorkers` set,
/// so parallel worker threads reuse each other's finished buffers;
/// the lock is held only to take/return a `Vec` header, never across
/// a read or decode.
struct DecodedPool {
    state: Mutex<DecodedPoolState>,
    high_water: usize,
    low_water: usize,
    max_buffers: usize,
}

#[derive(Default)]
struct DecodedPoolState {
    // Oldest retained buffer at the front; eviction pops from there.
    retained: VecDeque<Vec<u8>>,
    // Sum of retained capacities: capacity, not length, is what a
    // retained buffer costs the host.
    bytes: usize,
}

impl DecodedPool {
    fn new() -> Self {
        Self::with_limits(
            MAX_RETAINED_DECODED_BYTES,
            RETAINED_DECODED_LOW_WATER,
            MAX_RETAINED_DECODED_BUFFERS,
        )
    }

    fn with_limits(high_water: usize, low_water: usize, max_buffers: usize) -> Self {
        Self {
            state: Mutex::new(DecodedPoolState::default()),
            high_water,
            low_water: low_water.min(high_water),
            max_buffers,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DecodedPoolState> {
        // A poisoned pool lock must not strand decoded buffers (or
        // panic a landing drop): the retained buffers are plain Vecs
        // whose contents are never read while pooled, so recovering
        // the guard is safe.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take the smallest retained buffer whose capacity covers
    /// `capacity`, or a fresh empty Vec when none fits. Best-fit keeps
    /// a large retained buffer available for a later large chunk
    /// instead of spending it on a small one.
    fn take(&self, capacity: usize) -> Vec<u8> {
        let mut state = self.lock_state();
        let mut best: Option<usize> = None;
        for (index, buf) in state.retained.iter().enumerate() {
            if buf.capacity() >= capacity
                && best.is_none_or(|current| buf.capacity() < state.retained[current].capacity())
            {
                best = Some(index);
                if buf.capacity() == capacity {
                    break;
                }
            }
        }
        match best {
            Some(index) => {
                let buf = state.retained.remove(index).expect("best-fit index");
                state.bytes -= buf.capacity();
                buf
            }
            None => Vec::new(),
        }
    }

    /// Return a finished decoded buffer to the pool for reuse, subject
    /// to the retention bounds. Oversized buffers are dropped instead
    /// of retained. When the high-water mark is crossed, oldest
    /// buffers are evicted in one batch down to the low-water mark.
    fn retain(&self, mut buf: Vec<u8>) {
        let capacity = buf.capacity();
        if capacity == 0 || capacity > self.high_water {
            return;
        }
        buf.clear();
        let mut state = self.lock_state();
        state.retained.push_back(buf);
        state.bytes += capacity;
        if state.bytes > self.high_water || state.retained.len() > self.max_buffers {
            while !state.retained.is_empty()
                && (state.bytes > self.low_water || state.retained.len() > self.max_buffers)
            {
                let evicted = state.retained.pop_front().expect("non-empty checked");
                state.bytes -= evicted.capacity();
                // `evicted` is a plain Vec: dropping it only frees its
                // allocation, it cannot re-enter this pool.
            }
        }
    }
}

/// A decoded worker result buffer. Ownership passes to the drain
/// exactly as the plain `Vec<u8>` did; on drop (after the landing has
/// consumed the bytes) the buffer returns to its pool for reuse
/// instead of being freed, subject to the pool's retention bounds.
/// Derefs to the underlying `Vec<u8>`, so landing code reads it
/// identically.
struct PooledBytes {
    buf: Vec<u8>,
    pool: Option<Arc<DecodedPool>>,
}

impl PooledBytes {
    fn new(buf: Vec<u8>, pool: Arc<DecodedPool>) -> Self {
        Self {
            buf,
            pool: Some(pool),
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf
    }
}

impl Deref for PooledBytes {
    type Target = Vec<u8>;

    fn deref(&self) -> &Vec<u8> {
        &self.buf
    }
}

impl Drop for PooledBytes {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.retain(std::mem::take(&mut self.buf));
        }
    }
}

#[derive(Clone, Copy, Default)]
struct IoStats {
    read_bytes: u64,
    decoded_bytes: u64,
    input_growths: u64,
    read_time: Duration,
    decode_time: Duration,
}

impl IoStats {
    fn add(&mut self, other: Self) {
        self.read_bytes += other.read_bytes;
        self.decoded_bytes += other.decoded_bytes;
        self.input_growths += other.input_growths;
        self.read_time += other.read_time;
        self.decode_time += other.decode_time;
    }
}

enum FileData {
    Plain,
    Grouped(Arc<ReadGroup>, std::ops::Range<usize>),
    Decoded(PooledBytes),
}

struct FileResult {
    scratch: Vec<u8>,
    /// `Err` is the HRESULT the transfer reports through its marker.
    data: Result<FileData, u64>,
    io: IoStats,
}

impl FileJob {
    /// Run the read/decode stages into `scratch` (taken out of the job
    /// by the worker loop so a panic can still recover it; see
    /// `run_job_guarded`). On success the returned `FileResult` owns
    /// the scratch buffer via `take`, leaving `scratch` empty.
    fn run(&mut self, scratch: &mut Vec<u8>) -> FileResult {
        let mut io = IoStats::default();
        let data = (|| {
            let previous_capacity = scratch.capacity();
            let start = Instant::now();
            let grouped = self.group.as_ref().and_then(|group| {
                group.range(self.offset, self.input, |start, span| self.source.read_at(start, span))
            });
            // Keep the immutable group alive through a plain landing.
            // Decoders only borrow the slice while this worker is running.
            let compressed = self.zlib || self.bcpack != 0;
            let result = if grouped.is_some() {
                Ok(())
            } else {
                fill_input(scratch, self.input, |buf| {
                    self.source.read_at(self.offset, buf).map_err(|e| ds_read_hr(&e))
                })
            };
            io.read_time = start.elapsed();
            io.input_growths = u64::from(scratch.capacity() > previous_capacity);
            result?;
            io.read_bytes = self.input as u64;
            if !compressed {
                if let (Some(bytes), Some(group)) = (grouped, &self.group) {
                    let start = (self.offset - group.start) as usize;
                    return Ok(FileData::Grouped(Arc::clone(group), start..start + bytes.len()));
                }
                return Ok(FileData::Plain);
            }
            let start = Instant::now();
            let result = decode_worker_pooled(
                grouped.unwrap_or(scratch.as_slice()),
                self.output,
                self.zlib,
                self.bcpack,
                self.intermediate,
                &self.decoded_pool,
            );
            io.decode_time = start.elapsed();
            if let Ok(data) = &result {
                io.decoded_bytes = data.len() as u64;
            }
            result.map(|bytes| {
                FileData::Decoded(PooledBytes::new(bytes, Arc::clone(&self.decoded_pool)))
            })
        })();
        FileResult {
            scratch: std::mem::take(scratch),
            data,
            io,
        }
    }
}

/// Run one job under an unwind guard, mirroring larpcity/larp#4370 /
/// #4371 ("fail a panicking request instead of losing its worker"):
/// the drain waits for exactly one result per submitted slot before
/// publishing later markers, so a job whose read/decode panics must
/// still produce its `Err` result and the worker thread must survive
/// for the next job. `scratch` is borrowed across the guard (the
/// caller took it out of the job), so on panic its allocation is
/// recovered into the failure result instead of being dropped with
/// the unwound job — the drain retains the buffer even on failure,
/// and discarding a warm multi-MB scratch here would force a fresh
/// allocation for the next job on this slot. The recovered buffer's
/// contents are never read as output: the failure result carries
/// `Err`, and the next job's `fill_input` overwrites before any read.
fn run_job_guarded(
    scratch: &mut Vec<u8>,
    run: impl FnOnce(&mut Vec<u8>) -> FileResult,
) -> FileResult {
    // Return exactly one result even when a decoder unwinds. The
    // drain waits for this slot before publishing later markers.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(scratch))).unwrap_or_else(|_| {
        FileResult {
            scratch: std::mem::take(scratch),
            // A panic is our fault, not the request's: E_FAIL, as
            // upstream's `WORKER_PANICKED`.
            data: Err(FAIL),
            io: IoStats::default(),
        }
    })
}

struct FileWorker {
    jobs: Option<SyncSender<FileJob>>,
    /// `Some` while the worker is usable. `Drop` closes it before
    /// joining (see there): a worker parked handing back a result is
    /// woken by the disconnect, not left blocked forever.
    results: Option<Receiver<FileResult>>,
    thread: Option<JoinHandle<()>>,
}

impl FileWorker {
    fn start(index: usize) -> std::io::Result<Self> {
        // The caller submits at most one job per worker before receiving
        // that worker's result. The channels can hold one item each.
        let (send_jobs, jobs) = mpsc::sync_channel::<FileJob>(1);
        let (send_results, results) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name(format!("xenora-storage-{index}"))
            .spawn(move || {
                apply_host_qos(QOS_CLASS_UTILITY);
                while let Ok(mut job) = jobs.recv() {
                    // Promote-on-wait: a guest-triggered drain blocks
                    // on this result under the Factory mutex, so run
                    // the job at DEFAULT instead of UTILITY and
                    // demote back before blocking on `recv` again.
                    // Watchdog-submitted jobs stay at UTILITY (the
                    // watchdog promotes its own thread instead; see
                    // `DsWatchdogDrainGuard`).
                    let qos_guard = job.guest_triggered.then(DsQosGuard::promote);
                    // Take the scratch out of the job so the unwind
                    // guard can recover its allocation on panic (see
                    // `run_job_guarded`); a successful run takes it
                    // into the result, leaving both buffers empty here.
                    let mut scratch = std::mem::take(&mut job.scratch);
                    let result = run_job_guarded(&mut scratch, |scratch| job.run(scratch));
                    drop(qos_guard);
                    if send_results.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(send_jobs),
            results: Some(results),
            thread: Some(thread),
        })
    }

    /// Send one job to this worker. On failure the scratch buffer is
    /// returned so the caller can retain its capacity for reuse.
    fn submit(
        &self,
        transfer: &Transfer,
        scratch: Vec<u8>,
        decoded_pool: Arc<DecodedPool>,
        group: Option<Arc<ReadGroup>>,
    ) -> Result<(), Vec<u8>> {
        let Source::File(source, offset) = &transfer.source else {
            return Err(scratch);
        };
        let Some(jobs) = self.jobs.as_ref() else {
            return Err(scratch);
        };
        jobs.send(FileJob {
            group,
            source: Arc::clone(source),
            offset: *offset,
            input: transfer.input,
            output: transfer.output,
            zlib: transfer.zlib,
            bcpack: transfer.bcpack,
            intermediate: transfer.intermediate,
            scratch,
            decoded_pool,
            guest_triggered: !ds_drain_on_watchdog(),
        })
        .map_err(|error| error.0.scratch)
    }
}

impl Drop for FileWorker {
    fn drop(&mut self) {
        // Close both ends before joining. Dropping the job sender wakes a
        // worker parked in `recv`; dropping the result receiver wakes one
        // parked in `send` (a result the drain never collected). Joining
        // while the receiver was still alive would wait forever on the
        // second, because nothing else can consume that buffered result.
        drop(self.jobs.take());
        drop(self.results.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// Keep potentially blocking filesystem advice off the factory lock. The
// bounded queue holds no file handles, guest addresses or staging buffers.
#[cfg(target_os = "macos")]
struct ReadAhead {
    send: SyncSender<(std::sync::Weak<ReadSource>, u64, usize)>,
    thread: JoinHandle<()>,
}

#[cfg(target_os = "macos")]
impl ReadAhead {
    fn merged_len(start: u64, len: usize, offset: u64, size: usize) -> Option<usize> {
        if len == 0 || size == 0 || offset < start || offset > start.checked_add(len as u64)? {
            return None;
        }
        let end = offset.checked_add(size as u64)?;
        let merged = len.max(usize::try_from(end - start).ok()?);
        (merged <= 256 * 1024).then_some(merged)
    }

    fn start() -> std::io::Result<Self> {
        let (send, receive) = mpsc::sync_channel::<(std::sync::Weak<ReadSource>, u64, usize)>(4096);
        let thread = thread::Builder::new()
            .name("xenora-storage-advice".into())
            .spawn(move || {
                let mut pending = None;
                while let Some((source, offset, mut len)) = pending.take().or_else(|| receive.recv().ok()) {
                    // Consume only hints already queued. Bound the work per
                    // syscall even if a producer repeats the same range.
                    for _ in 0..31 {
                        let Ok(next) = receive.try_recv() else { break };
                        if source.ptr_eq(&next.0)
                            && let Some(total) = Self::merged_len(offset, len, next.1, next.2)
                        {
                            len = total;
                        } else {
                            pending = Some(next);
                            break;
                        }
                    }
                    if let Some(source) = source.upgrade() {
                        let _ = source.advise(offset, len);
                    }
                }
            })?;
        Ok(Self { send, thread })
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn storage_advice_merges_only_contiguous_bounded_ranges() {
    assert_eq!(ReadAhead::merged_len(4096, 4096, 8192, 4096), Some(8192));
    assert_eq!(ReadAhead::merged_len(4096, 4096, 6144, 4096), Some(6144));
    assert_eq!(ReadAhead::merged_len(4096, 4096, 8193, 1), None);
    assert_eq!(ReadAhead::merged_len(0, 262144, 262144, 1), None);
    assert_eq!(ReadAhead::merged_len(u64::MAX - 1, 1, u64::MAX, 1), None);
}

struct FileWorkers {
    #[cfg(target_os = "macos")]
    advice: Option<ReadAhead>,
    workers: Vec<FileWorker>,
    decoded_pool: Arc<DecodedPool>,
}

#[cfg(target_os = "macos")]
impl Drop for FileWorkers {
    fn drop(&mut self) {
        if let Some(advice) = self.advice.take() {
            drop(advice.send);
            let _ = advice.thread.join();
        }
    }
}

impl FileWorkers {
    fn new(count: usize) -> std::io::Result<Self> {
        // A spawn failure after at least one worker started degrades
        // to the smaller pool (the drain sizes its slots from `len()`)
        // instead of failing queue creation; only a pool that could
        // not start at all is an error.
        let mut workers = Vec::with_capacity(count);
        for index in 0..count {
            match FileWorker::start(index) {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    if workers.is_empty() {
                        return Err(error);
                    }
                    break;
                }
            }
        }
        Ok(Self {
            #[cfg(target_os = "macos")]
            advice: ReadAhead::start().ok(),
            workers,
            decoded_pool: Arc::new(DecodedPool::new()),
        })
    }

    #[cfg(target_os = "macos")]
    fn advise(&self, transfer: &Transfer) {
        if let Source::File(source, offset) = &transfer.source
            && let Some(advice) = &self.advice
        {
            // Skip hints under backpressure. Never wait for a hint or
            // change the staging or publication order.
            let _ = advice
                .send
                .try_send((Arc::downgrade(source), *offset, transfer.input));
        }
    }

    fn len(&self) -> usize {
        self.workers.len()
    }

    fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }

    /// Submit one transfer to worker `slot`. At most one job per slot
    /// may be outstanding: the caller must `wait` that slot (which
    /// consumes its result) before submitting to it again, matching
    /// the capacity-1 job/result channels in `FileWorker::start`.
    /// On failure the scratch buffer is returned for reuse.
    fn submit(&self, slot: usize, transfer: &Transfer, scratch: Vec<u8>) -> Result<(), Vec<u8>> {
        self.submit_group(slot, transfer, scratch, None)
    }

    fn submit_group(&self, slot: usize, transfer: &Transfer, scratch: Vec<u8>, group: Option<Arc<ReadGroup>>) -> Result<(), Vec<u8>> {
        match self.workers.get(slot) {
            Some(worker) => worker.submit(transfer, scratch, Arc::clone(&self.decoded_pool), group),
            None => Err(scratch),
        }
    }

    /// Block for the outstanding result of worker `slot`. Completion
    /// order across slots is the caller's business: results may be
    /// consumed in any slot order, but at most one is ever
    /// outstanding per slot, so a finished early result simply waits
    /// in its channel until the caller asks for that slot.
    ///
    /// A worker read that never returns would stall the whole drain
    /// (the drain holds the Factory mutex while waiting) with no
    /// witness at all, so the wait names itself every
    /// `REPEAT_REPORT` past the first `FIRST_REPORT` while still
    /// blocked, then keeps waiting. The timeout changes no behavior
    /// (the same result is still consumed, disconnect still fails)
    /// and costs one deadline per wait on the healthy path.
    fn wait(&self, slot: usize) -> Result<FileResult, u64> {
        const FIRST_REPORT: Duration = Duration::from_secs(10);
        const REPEAT_REPORT: Duration = Duration::from_secs(30);
        let worker = self.workers.get(slot).ok_or(FAIL)?;
        let results = worker.results.as_ref().ok_or(FAIL)?;
        let started = Instant::now();
        let mut report_in = FIRST_REPORT;
        loop {
            match results.recv_timeout(report_in) {
                Ok(result) => return Ok(result),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    eprintln!(
                        "[DS-WORKER-STALL] slot={slot} waited_ms={} workers={}",
                        started.elapsed().as_millis(),
                        self.workers.len(),
                    );
                    report_in = REPEAT_REPORT;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(FAIL),
            }
        }
    }
}

fn reserve_input(input: &mut Vec<u8>, size: usize) -> Result<(), u64> {
    input
        .try_reserve_exact(size.saturating_sub(input.len()))
        .map_err(|_| E_OUTOFMEMORY)?;
    input.resize(size, 0);
    Ok(())
}

// Landing-copy audit for the paths that pass through this file
// (guest-visible destination = guest-memory backing, bulk slice writes
// only: `Transfer::write_output` -> one `GuestMemory::write_bytes` per
// landing, no per-byte loops on any path):
//
// - Grouped file: one shared span -> guest or decoder via a checked slice.
// - Worker plain file: file -> reused scratch (1 read), scratch ->
//   guest (1 copy). The scratch bounce remains because worker threads
//   own no `GuestMemory` handle; the drain thread owns `&mut
//   GuestMemory` and lands the bytes. No second staging buffer exists.
// - Worker decoded: file -> scratch, decode -> decoded Vec (the decode
//   write itself), decoded Vec -> guest (1 copy). A zlib stage before BCPack still
//   allocates its inflated intermediate: `decode_bcp` consumes a whole
//   `&[u8]` before rebuilding blocks, and the zlib decoder only hands
//   back an owned `Vec`, so the inflated bytes must exist contiguously
//   somewhere host-side. The decoded Vec passes to the drain wrapped
//   in `PooledBytes`; once the landing has consumed it, its drop
//   returns the allocation to the bounded `DecodedPool` for reuse by a
//   later decoded job instead of freeing it (the drain still returns
//   only the input scratch to the per-worker pool, as before).
// - Inline memory/file paths (`Transfer::execute`, in
//   storage_batch_create.rs) still stage through `reserve_input` above:
//   guest/file -> input Vec -> guest (plain), plus a decoded Vec when
//   compressed. The Vec bounce gives read-before-write overlap semantics
//   for memory sources whose spans overlap, and a contiguous decode
//   source; `reserve_input`'s `resize` zero-fill only touches the growth
//   delta, not the whole span, once the buffer is warm.
// - Metal note: sampled textures live-read the guest-memory backing at
//   draw time, so the guest write above IS the publication (the drain
//   release-fences it before status/fence/event publication). There is
//   no `MTLTexture` destination in this layer, so `MTLIOCommandQueue`
//   `loadTexture:` into a Private texture (zero-copy on unified memory,
//   MTLIOCommandBuffer.h) does not apply here: DirectStorage
//   destinations are guest virtual addresses, not Metal resources, and
//   this service has no `MTLDevice`. Shared-buffer coherence at
//   command-buffer boundaries likewise never arises host-side.

/// Reuse initialized bytes and clear the visible length on a failed read.
fn fill_input(
    input: &mut Vec<u8>,
    size: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<(), u64>,
) -> Result<(), u64> {
    input.truncate(size);
    if input.try_reserve_exact(size - input.len()).is_err() {
        input.clear();
        return Err(E_OUTOFMEMORY);
    }
    input.resize(size, 0);
    if let Err(error) = fill(input) {
        input.clear();
        return Err(error);
    }
    Ok(())
}

/// Decode in stage order, inflating zlib before BCPack.
fn decode_worker_bytes(
    input: &[u8],
    output: usize,
    zlib: bool,
    bcpack: u8,
    intermediate: usize,
) -> Result<Vec<u8>, u64> {
    let mut decoded = Vec::new();
    decode_worker_into(&mut decoded, input, output, zlib, bcpack, intermediate)?;
    Ok(decoded)
}

/// Worker-path decode into a pooled buffer: the BCPack stage reuses a
/// retained allocation from `pool` when one fits `output`; the
/// zlib-only stage returns the shared decoder's fresh owned Vec (its
/// decoder builds output by pushing, so there is no pooled allocation
/// to reuse on that path — the caller still wraps the result in
/// `PooledBytes`, so it is retained for later BCPack stages on drop).
/// Bytes and failure behavior are identical to `decode_worker_bytes`.
fn decode_worker_pooled(
    input: &[u8],
    output: usize,
    zlib: bool,
    bcpack: u8,
    intermediate: usize,
    pool: &DecodedPool,
) -> Result<Vec<u8>, u64> {
    if bcpack == 0 {
        return crate::zlib::decompress_zlib_at_most(input, output)
            .map_err(|_| DS_INVALID_DATA);
    }
    let mut decoded = pool.take(output);
    decode_worker_into(&mut decoded, input, output, zlib, bcpack, intermediate)?;
    Ok(decoded)
}

/// Decode into `decoded`, reusing its capacity. On error `decoded`
/// may hold a cleared or partially decoded buffer; callers either
/// drop it or retain it in the pool, where `retain` clears it before
/// any reuse, so no stale byte is ever observed as decoded output.
fn decode_worker_into(
    decoded: &mut Vec<u8>,
    input: &[u8],
    output: usize,
    zlib: bool,
    bcpack: u8,
    intermediate: usize,
) -> Result<(), u64> {
    decoded.clear();
    if bcpack == 0 {
        *decoded =
            crate::zlib::decompress_zlib_at_most(input, output).map_err(|_| DS_INVALID_DATA)?;
        return Ok(());
    }
    let inflated;
    let stage_src: &[u8] = if zlib {
        inflated =
            crate::zlib::decompress_zlib_at_most(input, intermediate).map_err(|_| DS_INVALID_DATA)?;
        &inflated
    } else {
        input
    };
    decoded.try_reserve_exact(output).map_err(|_| E_OUTOFMEMORY)?;
    decoded.resize(output, 0);
    if decode_bcp(bcpack, stage_src, decoded).is_err() {
        decoded.clear();
        return Err(DS_INVALID_DATA);
    }
    Ok(())
}

#[cfg(test)]
mod worker_copy_tests {
    use super::*;

    fn from_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // BC4 vector from the drain tests: two blocks, packed then
    // zlib-chained, both decoding to this plaintext.
    const PACKED: &str = "000000000000000005050505040404040101010110101010020100000000000000001405d890ece4030302022c2c2c2c020000000000000000000000040404041010101000000000d890ece42c2c2c2c0000000000000000";
    const CHAINED: &str = "78da63608000562060010246201000022646a8048308eb8d096f9e30333331e9000113030280d483d482d820352079981c00217e08b1";
    const EXPECTED: &str = "8a7dd0583fd0583f8b7e1aeb071aeb07";

    #[test]
    fn bcpack_decode_into_uninit_matches_shared_decoder() {
        let packed = from_hex(PACKED);
        let expected = from_hex(EXPECTED);
        let got = decode_worker_bytes(&packed, 16, false, 4, 0).unwrap();
        assert_eq!(got, expected);
        assert_eq!(
            got,
            decode_transfer_bytes(&packed, 16, false, 4, 0).unwrap()
        );
    }

    #[test]
    fn zlib_bcpack_chain_matches_shared_decoder() {
        let packed = from_hex(PACKED);
        let chained = from_hex(CHAINED);
        let expected = from_hex(EXPECTED);
        let got = decode_worker_bytes(&chained, 16, true, 4, packed.len()).unwrap();
        assert_eq!(got, expected);
        assert_eq!(
            got,
            decode_transfer_bytes(&chained, 16, true, 4, packed.len()).unwrap()
        );
    }

    #[test]
    fn zlib_only_matches_shared_decoder() {
        let chained = from_hex(CHAINED);
        let packed = from_hex(PACKED);
        let got = decode_worker_bytes(&chained, packed.len(), true, 0, 0).unwrap();
        assert_eq!(got, packed);
        assert_eq!(
            got,
            decode_transfer_bytes(&chained, packed.len(), true, 0, 0).unwrap()
        );
    }

    #[test]
    fn read_error_shapes_match_upstream_hresults() {
        // Short file read: HRESULT_FROM_WIN32(ERROR_HANDLE_EOF).
        let eof = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        assert_eq!(ds_read_hr(&eof), 0x8007_0026);
        assert_eq!(ds_read_hr(&eof), DS_EOF);
        // Bad compressed stream shape is a distinct constant.
        assert_eq!(DS_INVALID_DATA, 0x8007_000d);
        assert_ne!(DS_EOF, FAIL);
        assert_ne!(DS_INVALID_DATA, FAIL);
    }

    #[test]
    fn worker_config_parse_bounds() {
        assert!(matches!(
            FileWorkerConfig::parse("0"),
            FileWorkerConfig::Inline
        ));
        assert!(matches!(
            FileWorkerConfig::parse("1"),
            FileWorkerConfig::Parallel(1)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("6"),
            FileWorkerConfig::Parallel(6)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("12"),
            FileWorkerConfig::Parallel(12)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("16"),
            FileWorkerConfig::Parallel(16)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("17"),
            FileWorkerConfig::Parallel(17)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("32"),
            FileWorkerConfig::Parallel(32)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("64"),
            FileWorkerConfig::Parallel(64)
        ));
        assert!(matches!(
            FileWorkerConfig::parse("65"),
            FileWorkerConfig::Invalid
        ));
        assert!(matches!(
            FileWorkerConfig::parse("workers"),
            FileWorkerConfig::Invalid
        ));
    }

    #[test]
    fn default_worker_config_caps_at_parallelism_minus_two() {
        let shape = |config: FileWorkerConfig| match config {
            FileWorkerConfig::Inline => (false, 0),
            FileWorkerConfig::Parallel(count) => (true, count),
            FileWorkerConfig::Invalid => (true, usize::MAX),
        };
        let expected =
            std::thread::available_parallelism().map_or(
                (false, 0),
                |parallelism| match parallelism
                    .get()
                    .saturating_sub(2)
                    .min(DEFAULT_MAX_FILE_WORKERS)
                {
                    0 => (false, 0),
                    count => (true, count),
                },
            );
        assert_eq!(shape(FileWorkerConfig::default_config()), expected);
    }

    #[test]
    fn fill_input_reuses_storage_and_fails_at_len_zero() {
        let mut buf = vec![9u8; 4];
        fill_input(&mut buf, 6, |b| {
            b.fill(7);
            Ok(())
        })
        .unwrap();
        assert_eq!(buf, [7u8; 6]);
        // A failed fill publishes nothing: length drops to 0 rather than
        // exposing partially written or uninitialized bytes.
        assert_eq!(fill_input(&mut buf, 3, |_| Err(DS_EOF)), Err(DS_EOF));
        assert_eq!(buf.len(), 0);
        // Reuse after failure still works and keeps the capacity.
        let capacity = buf.capacity();
        fill_input(&mut buf, 2, |b| {
            b.copy_from_slice(b"ab");
            Ok(())
        })
        .unwrap();
        assert_eq!(buf, b"ab");
        assert!(buf.capacity() >= capacity);
    }

    fn sized_buffer(size: usize) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(size).unwrap();
        buf.resize(size, 0xAB);
        buf
    }

    fn pool_accounting(pool: &DecodedPool) -> (usize, usize) {
        let state = pool.lock_state();
        (state.retained.len(), state.bytes)
    }

    #[test]
    fn decoded_pool_exact_fit_preserves_oldest_tie() {
        let pool = DecodedPool::with_limits(1024, 512, 8);
        pool.retain(sized_buffer(64));
        let first = sized_buffer(32);
        let address = first.as_ptr();
        pool.retain(first);
        pool.retain(sized_buffer(32));
        let taken = pool.take(32);
        assert_eq!(taken.as_ptr(), address);
        assert_eq!(pool_accounting(&pool), (2, 96));
    }

    #[test]
    fn decoded_pool_take_is_best_fit_and_accounts_bytes() {
        let pool = DecodedPool::with_limits(1024, 512, 8);
        for size in [10usize, 50, 30] {
            pool.retain(sized_buffer(size));
        }
        assert_eq!(pool_accounting(&pool), (3, 90));
        // Smallest retained capacity covering 25 is the 30-byte buffer:
        // larger buffers stay available for larger chunks.
        let taken = pool.take(25);
        assert_eq!(taken.capacity(), 30);
        assert_eq!(pool_accounting(&pool), (2, 60));
        // Nothing fits 1000: a fresh empty Vec, pool untouched.
        let fresh = pool.take(1000);
        assert_eq!(fresh.capacity(), 0);
        assert_eq!(pool_accounting(&pool), (2, 60));
    }

    #[test]
    fn decoded_pool_trims_in_batch_to_low_water_oldest_first() {
        let pool = DecodedPool::with_limits(100, 60, 8);
        pool.retain(sized_buffer(40));
        pool.retain(sized_buffer(40));
        assert_eq!(pool_accounting(&pool), (2, 80));
        // Crossing the high-water mark (120 > 100) evicts oldest-first
        // in one batch down to at/below the low-water mark, not by one.
        pool.retain(sized_buffer(40));
        assert_eq!(pool_accounting(&pool), (1, 40));
        let kept = pool.take(40);
        assert_eq!(kept.capacity(), 40);
        assert_eq!(pool_accounting(&pool), (0, 0));
    }

    #[test]
    fn decoded_pool_refuses_oversize_and_caps_count() {
        let pool = DecodedPool::with_limits(100, 60, 2);
        pool.retain(sized_buffer(101));
        assert_eq!(pool_accounting(&pool), (0, 0));
        pool.retain(sized_buffer(10));
        pool.retain(sized_buffer(10));
        pool.retain(sized_buffer(10));
        assert_eq!(pool_accounting(&pool), (2, 20));
    }

    #[test]
    fn pooled_bytes_drop_returns_buffer_to_pool() {
        let pool = Arc::new(DecodedPool::with_limits(1024, 512, 8));
        {
            let pooled = PooledBytes::new(sized_buffer(48), Arc::clone(&pool));
            assert_eq!(pooled.as_slice(), &[0xABu8; 48][..]);
            assert_eq!(pooled.len(), 48);
        }
        assert_eq!(pool_accounting(&pool), (1, 48));
        // Retained cleared: the reused buffer reads empty until the
        // next decode fills it, and carries no stale decoded bytes.
        let taken = pool.take(48);
        assert_eq!(taken.capacity(), 48);
        assert!(taken.is_empty());
    }

    #[test]
    fn decode_into_reused_buffer_matches_fresh_decode() {
        let packed = from_hex(PACKED);
        let expected = from_hex(EXPECTED);
        // Dirty oversized buffer from a previous job: reuse must clear
        // and refill it exactly, for both the BCPack and zlib paths.
        let mut reused = vec![0xFFu8; 64];
        decode_worker_into(&mut reused, &packed, 16, false, 4, 0).unwrap();
        assert_eq!(reused, expected);
        let chained = from_hex(CHAINED);
        decode_worker_into(&mut reused, &chained, packed.len(), true, 0, 0).unwrap();
        assert_eq!(reused, packed);
        // A failed decode (truncated pack) into a reused buffer
        // publishes nothing: length stays 0, bytes stay pooled-side.
        assert_eq!(
            decode_worker_into(&mut reused, &packed[..4], 16, false, 4, 0),
            Err(DS_INVALID_DATA)
        );
        assert!(reused.is_empty());
    }

    #[test]
    fn decode_pooled_reuses_retained_buffer_and_matches() {
        let pool = DecodedPool::new();
        pool.retain(sized_buffer(16));
        let packed = from_hex(PACKED);
        let got = decode_worker_pooled(&packed, 16, false, 4, 0, &pool).unwrap();
        assert_eq!(got, from_hex(EXPECTED));
        // The retained buffer was consumed by the decode.
        assert_eq!(pool_accounting(&pool), (0, 0));
    }

    #[test]
    fn panicked_job_recovers_scratch_and_fails_result() {
        // A read/decode panic must still yield exactly one failure
        // result (larpcity/larp#4370/#4371), and the slot's warm
        // scratch allocation must survive for the next job instead
        // of being dropped with the unwound job.
        let mut scratch = sized_buffer(64);
        let result = run_job_guarded(&mut scratch, |scratch| {
            scratch.clear();
            scratch.extend_from_slice(&[1, 2, 3]);
            panic!("simulated decoder panic");
        });
        assert!(matches!(result.data, Err(FAIL)));
        assert_eq!(result.scratch.capacity(), 64);
        // The guard took the buffer out of the caller's slot.
        assert_eq!(scratch.capacity(), 0);
    }

    #[test]
    fn successful_job_result_passes_through_guard() {
        let mut scratch = sized_buffer(32);
        let result = run_job_guarded(&mut scratch, |scratch| FileResult {
            scratch: std::mem::take(scratch),
            data: Ok(FileData::Plain),
            io: IoStats {
                read_bytes: 32,
                ..IoStats::default()
            },
        });
        assert!(matches!(result.data, Ok(FileData::Plain)));
        assert_eq!(result.scratch.capacity(), 32);
        assert_eq!(result.io.read_bytes, 32);
    }

    fn plain_result() -> FileResult {
        FileResult {
            scratch: Vec::new(),
            data: Ok(FileData::Plain),
            io: IoStats::default(),
        }
    }

    /// Pool shutdown must wake a worker parked in its result send, not
    /// just one parked in `recv`. A worker whose result the drain never
    /// collected blocks on the capacity-1 result channel; `Drop` used
    /// to join it while the receiver was still alive, and nothing could
    /// ever consume the buffered result, so the join hung. Closing the
    /// receiver first turns that send into a disconnect and the worker
    /// exits. The synthetic worker below reproduces exactly that park.
    #[test]
    fn dropping_a_worker_with_an_unread_result_wakes_the_parked_sender() {
        let (jobs, _jobs_rx) = mpsc::sync_channel::<FileJob>(1);
        let (results_tx, results) = mpsc::sync_channel::<FileResult>(1);
        let (filled_tx, filled_rx) = mpsc::channel::<()>();
        let (exited_tx, exited_rx) = mpsc::channel::<()>();
        let worker_thread = thread::spawn(move || {
            // Fill the one-slot result buffer...
            results_tx.send(plain_result()).expect("first result");
            filled_tx.send(()).expect("filled");
            // ...then park exactly like a worker whose earlier result
            // was never collected by the drain.
            let _ = results_tx.send(plain_result());
            let _ = exited_tx.send(());
        });
        filled_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker buffered its first result");
        let worker = FileWorker {
            jobs: Some(jobs),
            results: Some(results),
            thread: Some(worker_thread),
        };
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let dropper = thread::spawn(move || {
            drop(worker);
            let _ = dropped_tx.send(());
        });
        dropped_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("dropping the worker must not join a sender nothing can wake");
        exited_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker must observe the closed result channel and exit");
        dropper.join().unwrap();
    }

    #[test]
    fn ds_worker_qos_promotion_table_and_restore_targets() {
        // SDK raw values (`<sys/qos.h>`), pinned so a transcription
        // slip fails here instead of setting a wrong class. UTILITY
        // is imported from `tasks.rs`; pin it too.
        assert_eq!(DS_QOS_CLASS_DEFAULT, 0x15);
        assert_eq!(DS_QOS_CLASS_USER_INITIATED, 0x19);
        assert_eq!(DS_QOS_CLASS_USER_INTERACTIVE, 0x21);
        assert_eq!(DS_QOS_CLASS_UNSPECIFIED, 0x00);
        assert_eq!(QOS_CLASS_UTILITY, 0x11);
        assert_eq!(QOS_CLASS_BACKGROUND, 0x09);
        for below in [
            DS_QOS_CLASS_UNSPECIFIED,
            QOS_CLASS_BACKGROUND,
            QOS_CLASS_UTILITY,
        ] {
            assert_eq!(
                ds_worker_qos_promotion(below, false),
                Some(DS_QOS_CLASS_DEFAULT),
                "class {below:#x} must promote to DEFAULT"
            );
            assert_eq!(
                ds_worker_qos_promotion(below, true),
                None,
                "XENORA_HOST_QOS=0 opt-out must promote nothing"
            );
        }
        // Already at/above DEFAULT, or unknown: never touched, so a
        // pooled thread is never downgraded by the promote path.
        for at_or_above in [
            DS_QOS_CLASS_DEFAULT,
            DS_QOS_CLASS_USER_INITIATED,
            DS_QOS_CLASS_USER_INTERACTIVE,
            0x99,
        ] {
            assert_eq!(
                ds_worker_qos_promotion(at_or_above, false),
                None,
                "class {at_or_above:#x} must be left alone"
            );
        }
        // Restore: known previous classes round-trip; UNSPECIFIED or
        // unknown restores to this pool's UTILITY baseline.
        for known in [
            QOS_CLASS_BACKGROUND,
            QOS_CLASS_UTILITY,
            DS_QOS_CLASS_DEFAULT,
            DS_QOS_CLASS_USER_INITIATED,
            DS_QOS_CLASS_USER_INTERACTIVE,
        ] {
            assert_eq!(ds_worker_qos_restore(known), known);
        }
        assert_eq!(
            ds_worker_qos_restore(DS_QOS_CLASS_UNSPECIFIED),
            QOS_CLASS_UTILITY
        );
        assert_eq!(ds_worker_qos_restore(0x99), QOS_CLASS_UTILITY);
    }

    /// The promote/restore path executes for real on a spawned
    /// worker-like thread (no mock seam exists for `apply_host_qos`):
    /// baseline UTILITY, guard promotes to the pure decision's
    /// target, drop restores the previous class. Off macOS ARM64 or
    /// under `XENORA_HOST_QOS=0` the get helper returns `None` and
    /// only the no-error/restore halves are observable.
    #[test]
    fn ds_qos_guard_promotion_executes_and_restores_on_spawned_thread() {
        let (before, during, promoted, after) = std::thread::spawn(|| {
            apply_host_qos(QOS_CLASS_UTILITY);
            let before = ds_current_host_qos();
            let (during, promoted) = {
                let guard = DsQosGuard::promote();
                let during = ds_current_host_qos();
                let promoted = guard.previous.is_some();
                (during, promoted)
            };
            let after = ds_current_host_qos();
            (before, during, promoted, after)
        })
        .join()
        .unwrap();
        assert_eq!(after, before, "drop must restore the previous QoS");
        if let Some(current) = before {
            match ds_worker_qos_promotion(current, ds_host_qos_disabled()) {
                Some(target) => {
                    assert!(promoted, "class {current:#x} must have promoted");
                    assert_eq!(during, Some(target));
                }
                None => assert!(!promoted, "class {current:#x} must be left alone"),
            }
        }
    }

    /// The watchdog marker classifies drains: inside the watchdog
    /// guard, submissions on this thread are not guest-triggered;
    /// after drop they are again, and the QoS is restored.
    #[test]
    fn ds_watchdog_drain_guard_toggles_marker_and_restores() {
        assert!(!ds_drain_on_watchdog());
        let before = ds_current_host_qos();
        {
            let _guard = DsWatchdogDrainGuard::enter();
            assert!(ds_drain_on_watchdog());
        }
        assert!(!ds_drain_on_watchdog());
        assert_eq!(ds_current_host_qos(), before);
    }
}
