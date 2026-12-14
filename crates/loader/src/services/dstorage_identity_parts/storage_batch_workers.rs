use super::super::events::{EVENT_MODIFY_STATE, Waitable};
use super::super::{GuestObject, ServicesState};
use super::*;
use crate::imports::Win64Args;
use crate::tasks::{QOS_CLASS_UTILITY, apply_host_qos};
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

/// Upper bound on file workers, env-configured or default. The drain's
/// per-slot arrays are sized by this constant, so the default count
/// below must never exceed it.
const MAX_FILE_WORKERS: usize = 12;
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
    /// capped at `min(parallelism - 2, MAX_FILE_WORKERS)` so two cores
    /// stay free for the guest/drain thread, inline when that leaves
    /// no worker or parallelism is unavailable.
    fn default_config() -> Self {
        match std::thread::available_parallelism() {
            Ok(parallelism) => match parallelism.get().saturating_sub(2).min(MAX_FILE_WORKERS) {
                0 => Self::Inline,
                count => Self::Parallel(count),
            },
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

struct FileJob {
    source: Arc<ReadSource>,
    offset: u64,
    input: usize,
    output: usize,
    zlib: bool,
    bcpack: u8,
    intermediate: usize,
    scratch: Vec<u8>,
    decoded_pool: Arc<DecodedPool>,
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
            // `read_at` fills every byte or errors (host_read.rs), so the
            // scratch needs no zero-fill before the read; see `fill_input`.
            let result = {
                let source = &self.source;
                let offset = self.offset;
                fill_input(scratch, self.input, |buf| {
                    source.read_at(offset, buf).map_err(|e| ds_read_hr(&e))
                })
            };
            io.read_time = start.elapsed();
            io.input_growths = u64::from(scratch.capacity() > previous_capacity);
            result?;
            io.read_bytes = self.input as u64;
            if !self.zlib && self.bcpack == 0 {
                return Ok(FileData::Plain);
            }
            let start = Instant::now();
            let result = decode_worker_pooled(
                scratch,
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
    results: Receiver<FileResult>,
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
                    // Take the scratch out of the job so the unwind
                    // guard can recover its allocation on panic (see
                    // `run_job_guarded`); a successful run takes it
                    // into the result, leaving both buffers empty here.
                    let mut scratch = std::mem::take(&mut job.scratch);
                    let result = run_job_guarded(&mut scratch, |scratch| job.run(scratch));
                    if send_results.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(send_jobs),
            results,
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
    ) -> Result<(), Vec<u8>> {
        let Source::File(source, offset) = &transfer.source else {
            return Err(scratch);
        };
        let Some(jobs) = self.jobs.as_ref() else {
            return Err(scratch);
        };
        jobs.send(FileJob {
            source: Arc::clone(source),
            offset: *offset,
            input: transfer.input,
            output: transfer.output,
            zlib: transfer.zlib,
            bcpack: transfer.bcpack,
            intermediate: transfer.intermediate,
            scratch,
            decoded_pool,
        })
        .map_err(|error| error.0.scratch)
    }
}

impl Drop for FileWorker {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct FileWorkers {
    workers: Vec<FileWorker>,
    decoded_pool: Arc<DecodedPool>,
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
            workers,
            decoded_pool: Arc::new(DecodedPool::new()),
        })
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
        match self.workers.get(slot) {
            Some(worker) => worker.submit(transfer, scratch, Arc::clone(&self.decoded_pool)),
            None => Err(scratch),
        }
    }

    /// Block for the outstanding result of worker `slot`. Completion
    /// order across slots is the caller's business: results may be
    /// consumed in any slot order, but at most one is ever
    /// outstanding per slot, so a finished early result simply waits
    /// in its channel until the caller asks for that slot.
    fn wait(&self, slot: usize) -> Result<FileResult, u64> {
        self.workers
            .get(slot)
            .ok_or(FAIL)?
            .results
            .recv()
            .map_err(|_| FAIL)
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
// - Worker plain file: file -> reused scratch (1 read), scratch ->
//   guest (1 copy). The scratch bounce remains because worker threads
//   own no `GuestMemory` handle; the drain thread owns `&mut
//   GuestMemory` and lands the bytes. No second staging buffer exists.
// - Worker decoded: file -> scratch, decode -> decoded Vec (the decode
//   write itself), decoded Vec -> guest (1 copy). Before this change
//   the BCPack output Vec was additionally zero-filled (`vec![0;
//   output]` in the shared decoder) even though `decode_bcp` writes
//   every destination byte; `decode_worker_bytes` below decodes into
//   uninitialized capacity instead. A zlib stage before BCPack still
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

/// Grow `input` to `size` bytes by filling its spare capacity directly,
/// without zero-filling bytes the filler is about to overwrite. The
/// filler must overwrite every byte of the slice or return `Err`.
/// On `Err`, `input` keeps length 0 (capacity retained for reuse), so
/// no uninitialized byte is ever observed through the Vec.
fn fill_input(
    input: &mut Vec<u8>,
    size: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<(), u64>,
) -> Result<(), u64> {
    input.clear();
    input.try_reserve_exact(size).map_err(|_| E_OUTOFMEMORY)?;
    let spare = input.spare_capacity_mut();
    debug_assert!(spare.len() >= size);
    // SAFETY: `try_reserve_exact(size)` on the cleared Vec guarantees at
    // least `size` writable spare slots. The Vec stays at length 0 and
    // is not read, moved, or dropped while `fill` runs; on failure it
    // remains length 0, so no uninitialized byte is observed.
    let buf = unsafe { std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), size) };
    fill(buf)?;
    // SAFETY: `fill` returned `Ok`, and its contract is that every byte
    // of the slice was overwritten (`read_at` reads exactly or errors).
    unsafe { input.set_len(size) };
    Ok(())
}

/// Worker-path decode with the shared decoder's stage order (zlib
/// inflation first, BCPack second), but the BCPack output is decoded
/// straight into uninitialized capacity: `decode_bcp` writes every
/// destination byte on success (plain packs fill each block range;
/// BC6/BC7 copy a full 16-byte block), so the zero-fill the shared
/// decoder applied was a whole-output memset thrown away immediately.
/// Zlib-only streams delegate to the same owned-Vec decoder as before
/// (it builds output by pushing, no zero-fill). The zlib->BCPack
/// inflated intermediate remains allocated for the reason given in the
/// audit comment above.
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
    let spare = decoded.spare_capacity_mut();
    debug_assert!(spare.len() >= output);
    // SAFETY: as in `fill_input`, `decoded` stays at length 0 while the
    // decoder runs; a decode error leaves it at length 0 unread.
    let buf = unsafe { std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), output) };
    decode_bcp(bcpack, stage_src, buf).map_err(|_| DS_INVALID_DATA)?;
    // SAFETY: `decode_bcp` returned `Ok`, which requires every block of
    // the destination to have been rebuilt (see above), so all `output`
    // bytes are initialized.
    unsafe { decoded.set_len(output) };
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
            FileWorkerConfig::parse("13"),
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
                |parallelism| match parallelism.get().saturating_sub(2).min(MAX_FILE_WORKERS) {
                    0 => (false, 0),
                    count => (true, count),
                },
            );
        assert_eq!(shape(FileWorkerConfig::default_config()), expected);
    }

    #[test]
    fn fill_input_overwrites_without_zero_fill_and_fails_at_len_zero() {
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
}
