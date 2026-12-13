use super::super::events::{EVENT_MODIFY_STATE, Waitable};
use super::super::{GuestObject, ServicesState};
use super::*;
use crate::imports::Win64Args;
use crate::tasks::{QOS_CLASS_UTILITY, apply_host_qos};
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PENDING: u64 = 0x8000000a;
const ABORT: u64 = 0x80004004;
const NOT_IMPL: u64 = 0x80004001;
const FAIL: u64 = 0x80004005;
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

/// Upper bound on file workers, env-configured or default. The drain's
/// per-slot arrays are sized by this constant, so the default count
/// below must never exceed it.
const MAX_FILE_WORKERS: usize = 6;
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
    Decoded(Vec<u8>),
}

struct FileResult {
    scratch: Vec<u8>,
    data: Result<FileData, ()>,
    io: IoStats,
}

impl FileJob {
    fn run(mut self) -> FileResult {
        let mut io = IoStats::default();
        let data = (|| {
            let previous_capacity = self.scratch.capacity();
            let start = Instant::now();
            // `read_at` fills every byte or errors (host_read.rs), so the
            // scratch needs no zero-fill before the read; see `fill_input`.
            let result = {
                let source = &self.source;
                let offset = self.offset;
                fill_input(&mut self.scratch, self.input, |buf| {
                    source.read_at(offset, buf).map_err(|_| ())
                })
            };
            io.read_time = start.elapsed();
            io.input_growths = u64::from(self.scratch.capacity() > previous_capacity);
            result?;
            io.read_bytes = self.input as u64;
            if !self.zlib && self.bcpack == 0 {
                return Ok(FileData::Plain);
            }
            let start = Instant::now();
            let result = decode_worker_bytes(
                &self.scratch,
                self.output,
                self.zlib,
                self.bcpack,
                self.intermediate,
            );
            io.decode_time = start.elapsed();
            if let Ok(data) = &result {
                io.decoded_bytes = data.len() as u64;
            }
            result.map(FileData::Decoded)
        })();
        FileResult {
            scratch: self.scratch,
            data,
            io,
        }
    }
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
                while let Ok(job) = jobs.recv() {
                    // Return exactly one result even when a decoder unwinds. The
                    // drain waits for this slot before publishing later markers.
                    let result =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()))
                            .unwrap_or_else(|_| FileResult {
                                scratch: Vec::new(),
                                data: Err(()),
                                io: IoStats::default(),
                            });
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
    fn submit(&self, transfer: &Transfer, scratch: Vec<u8>) -> Result<(), Vec<u8>> {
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

struct FileWorkers(Vec<FileWorker>);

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
        Ok(Self(workers))
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Submit one transfer to worker `slot`. At most one job per slot
    /// may be outstanding: the caller must `wait` that slot (which
    /// consumes its result) before submitting to it again, matching
    /// the capacity-1 job/result channels in `FileWorker::start`.
    /// On failure the scratch buffer is returned for reuse.
    fn submit(&self, slot: usize, transfer: &Transfer, scratch: Vec<u8>) -> Result<(), Vec<u8>> {
        match self.0.get(slot) {
            Some(worker) => worker.submit(transfer, scratch),
            None => Err(scratch),
        }
    }

    /// Block for the outstanding result of worker `slot`. Completion
    /// order across slots is the caller's business: results may be
    /// consumed in any slot order, but at most one is ever
    /// outstanding per slot, so a finished early result simply waits
    /// in its channel until the caller asks for that slot.
    fn wait(&self, slot: usize) -> Result<FileResult, ()> {
        self.0.get(slot).ok_or(())?.results.recv().map_err(|_| ())
    }
}

fn reserve_input(input: &mut Vec<u8>, size: usize) -> Result<(), ()> {
    input
        .try_reserve_exact(size.saturating_sub(input.len()))
        .map_err(|_| ())?;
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
//   somewhere host-side. The decoded Vec itself cannot be reused across
//   jobs from here: ownership passes to the drain, which only returns
//   the input scratch to the per-worker pool.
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
    fill: impl FnOnce(&mut [u8]) -> Result<(), ()>,
) -> Result<(), ()> {
    input.clear();
    input.try_reserve_exact(size).map_err(|_| ())?;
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
) -> Result<Vec<u8>, ()> {
    if bcpack == 0 {
        return crate::zlib::decompress_zlib_at_most(input, output).map_err(|_| ());
    }
    let inflated;
    let stage_src: &[u8] = if zlib {
        inflated = crate::zlib::decompress_zlib_at_most(input, intermediate).map_err(|_| ())?;
        &inflated
    } else {
        input
    };
    let mut decoded = Vec::new();
    decoded.try_reserve_exact(output).map_err(|_| ())?;
    let spare = decoded.spare_capacity_mut();
    debug_assert!(spare.len() >= output);
    // SAFETY: as in `fill_input`, `decoded` stays at length 0 while the
    // decoder runs; a decode error drops it at length 0 unread.
    let buf = unsafe { std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), output) };
    decode_bcp(bcpack, stage_src, buf)?;
    // SAFETY: `decode_bcp` returned `Ok`, which requires every block of
    // the destination to have been rebuilt (see above), so all `output`
    // bytes are initialized.
    unsafe { decoded.set_len(output) };
    Ok(decoded)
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
            FileWorkerConfig::parse("7"),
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
        assert_eq!(fill_input(&mut buf, 3, |_| Err(())), Err(()));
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
}
