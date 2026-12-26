// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded DirectStorage-style host request queues.
//!
//! This is an original safe-Rust middleware model informed by the public
//! DirectStorage documentation. It is not a COM implementation, does not use
//! Microsoft vtables or a console ABI, and supports memory destinations only.
//! Work is staged, explicitly or automatically submitted, and completed by the
//! owner calling [`StorageFactory::process_next`] in the default mode. That step is
//! deterministic: requests in one queue complete FIFO, while queues are chosen
//! by priority and then submission sequence. Real DirectStorage permits
//! requests to complete in any order, so this stricter order is a Xenora
//! testing choice rather than a compatibility claim. The opt-in worker path
//! dispatches by the same priority and submission sequence and publishes in
//! queue order through [`StorageFactory::poll_next`]. Workers may execute
//! consecutive requests from one queue in parallel, up to its next marker.
//!
//! A full queue refuses work instead of blocking. Compressed file sources
//! require a 16-byte-aligned file offset, matching the public console-facing
//! documentation. Cancellation uses the documented `(tag & mask) == value`
//! relation and is not counted as failure.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{fmt, io};

use crate::asset_file::{AssetFile, AssetReadError, MAX_ASSET_READ_BYTES};
use crate::decode;
use crate::gdeflate::{GDeflateError, MAX_GDEFLATE_OUTPUT_BYTES, decode_gdeflate};
use crate::lz4frame::{Lz4FrameError, MAX_LZ4_FRAME_OUTPUT_BYTES, decode_lz4_frame};
use crate::queue::Priority;
use crate::signal::{EventMode, StreamEvent, StreamFence, WaitError};

pub const MAX_STORAGE_QUEUE_CAPACITY: usize = 256;
pub const MAX_STORAGE_QUEUES: usize = 16;
pub const MAX_STORAGE_WORKERS: usize = 4;
pub const MAX_STORAGE_PENDING_SOURCE_BYTES: usize = MAX_ASSET_READ_BYTES;
pub const MAX_STORAGE_PENDING_OUTPUT_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_STORAGE_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_STATUS_ARRAY_CAPACITY: usize = 1024;
pub const DEFAULT_STAGING_BUFFER_SIZE: usize = 32 * 1024 * 1024;
const MAX_REQUEST_NAME_BYTES: usize = 256;
// The extra byte per worker is the existing deflate overflow sentinel.
const MAX_WORKER_OUTPUT_BYTES: usize = MAX_STORAGE_PENDING_OUTPUT_BYTES + MAX_STORAGE_WORKERS;

static NEXT_STORAGE_QUEUE_ID: AtomicU64 = AtomicU64::new(1);

/// Idle capacity the per-thread file read buffer may retain. A larger
/// transfer shrinks back to this bound when it finishes, while smaller reads
/// keep reusing the warm allocation without reallocating.
const FILE_READ_BUFFER_MAX_IDLE_BYTES: usize = 8 * 1024 * 1024;

thread_local! {
    /// Per-thread source buffer for compressed file requests. Each storage
    /// worker (and the inline caller) keeps one warm allocation across jobs
    /// instead of zero-filling a fresh `Vec` per read; the positioned read
    /// overwrites exactly the requested prefix.
    static FILE_READ_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Compression applied to one independent request payload.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Compression {
    None,
    Zlib,
    Deflate,
    Lz4Block,
    Lz4Frame,
    GDeflate,
}

/// Source kind a queue accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceType {
    File,
    Memory,
}

/// An opened regular file shared by storage requests.
#[derive(Clone)]
pub struct StorageFile {
    file: Arc<AssetFile>,
}

impl StorageFile {
    pub fn from_file(file: std::fs::File) -> Result<Self, AssetReadError> {
        Ok(Self {
            file: Arc::new(AssetFile::from_file(file)?),
        })
    }

    pub fn len(&self) -> u64 {
        self.file.len()
    }

    pub fn is_empty(&self) -> bool {
        self.file.is_empty()
    }
}

/// Source bytes selected by a request.
#[derive(Clone)]
pub enum RequestSource {
    File { file: StorageFile, offset: u64 },
    Memory { bytes: Arc<[u8]>, offset: usize },
}

/// One independent read/decompression request. `source_len` is the encoded or
/// plain input size; `uncompressed_size` is the required destination size.
#[derive(Clone)]
pub struct StorageRequest {
    pub source: RequestSource,
    pub source_len: usize,
    pub compression: Compression,
    pub uncompressed_size: usize,
    pub cancellation_tag: u64,
    pub name: Option<String>,
}

impl StorageRequest {
    pub fn file(
        file: StorageFile,
        offset: u64,
        source_len: usize,
        compression: Compression,
        uncompressed_size: usize,
    ) -> Self {
        Self {
            source: RequestSource::File { file, offset },
            source_len,
            compression,
            uncompressed_size,
            cancellation_tag: 0,
            name: None,
        }
    }

    pub fn memory(
        bytes: Arc<[u8]>,
        offset: usize,
        source_len: usize,
        compression: Compression,
        uncompressed_size: usize,
    ) -> Self {
        Self {
            source: RequestSource::Memory { bytes, offset },
            source_len,
            compression,
            uncompressed_size,
            cancellation_tag: 0,
            name: None,
        }
    }

    pub fn with_cancellation_tag(mut self, tag: u64) -> Self {
        self.cancellation_tag = tag;
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
}

/// Queue creation properties for the memory-only host model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageQueueDesc {
    pub source_type: SourceType,
    pub capacity: usize,
    pub priority: Priority,
}

/// Process-unique queue identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct StorageQueueId(u64);

/// Live occupancy of one queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageQueueInfo {
    pub source_type: SourceType,
    pub priority: Priority,
    pub capacity: usize,
    pub staged: usize,
    pub submitted: usize,
}

/// Control-plane refusal. No state changes when these are returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageError {
    InvalidCapacity,
    QueueLimit,
    UnknownQueue,
    QueueFull,
    SourceTypeMismatch,
    InvalidRequest(&'static str),
    InvalidRange(AssetReadError),
    SourceByteBudget,
    OutputByteBudget,
    StatusLimit,
    StatusIndex,
    StatusBusy,
    SequenceOverflow,
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCapacity => f.write_str("invalid storage queue capacity"),
            Self::QueueLimit => f.write_str("storage queue count limit reached"),
            Self::UnknownQueue => f.write_str("unknown storage queue"),
            Self::QueueFull => f.write_str("storage queue is full"),
            Self::SourceTypeMismatch => f.write_str("request source does not match queue type"),
            Self::InvalidRequest(reason) => write!(f, "invalid storage request: {reason}"),
            Self::InvalidRange(error) => error.fmt(f),
            Self::SourceByteBudget => f.write_str("pending storage source-byte budget reached"),
            Self::OutputByteBudget => f.write_str("pending storage output-byte budget reached"),
            Self::StatusLimit => f.write_str("status array capacity limit reached"),
            Self::StatusIndex => f.write_str("status array index out of range"),
            Self::StatusBusy => f.write_str("status array entry is still incomplete"),
            Self::SequenceOverflow => f.write_str("storage queue identifier or sequence exhausted"),
        }
    }
}

impl std::error::Error for StorageError {}

/// Failure while executing one submitted request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageFailure {
    Read(AssetReadError),
    ZlibOrDeflate,
    Lz4Block,
    Lz4Frame(Lz4FrameError),
    GDeflate(GDeflateError),
    SizeMismatch,
    Allocation,
    WorkerPanicked,
}

impl fmt::Display for StorageFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::ZlibOrDeflate => f.write_str("zlib or DEFLATE stream did not decode exactly"),
            Self::Lz4Block => f.write_str("LZ4 block did not decode exactly"),
            Self::Lz4Frame(error) => error.fmt(f),
            Self::GDeflate(error) => error.fmt(f),
            Self::SizeMismatch => {
                f.write_str("decoded size differs from the request destination size")
            }
            Self::Allocation => f.write_str("could not allocate a bounded storage request buffer"),
            Self::WorkerPanicked => {
                f.write_str("storage worker panicked while executing a request")
            }
        }
    }
}

impl std::error::Error for StorageFailure {}

/// Diagnostic identity of one failed request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageRequestFailure {
    pub cancellation_tag: u64,
    pub name: Option<String>,
    pub error: StorageFailure,
}

/// The first failure and number of failed requests since the last retrieval.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StorageErrorRecord {
    pub failure_count: u64,
    pub first_failure: Option<StorageRequestFailure>,
}

/// Read-only queue error event.
pub struct StorageErrorEvent(StreamEvent);

impl StorageErrorEvent {
    pub fn is_set(&self) -> bool {
        self.0.is_set()
    }

    pub fn wait(&self, timeout: Duration) -> Result<bool, WaitError> {
        self.0.wait(timeout)
    }
}

#[derive(Clone)]
enum StatusEntry {
    NeverUsed,
    Pending,
    Complete { failure: Option<StorageFailure> },
}

/// Snapshot of one status entry. `failure` is meaningful when complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusSnapshot {
    pub complete: bool,
    pub failure: Option<StorageFailure>,
}

/// Bounded status array shared between the caller and submitted queue markers.
pub struct StatusArray {
    entries: Mutex<Vec<StatusEntry>>,
}

impl StatusArray {
    fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(vec![StatusEntry::NeverUsed; capacity]),
        }
    }

    pub fn capacity(&self) -> usize {
        self.entries.lock().expect("storage status array").len()
    }

    pub fn snapshot(&self, index: usize) -> Option<StatusSnapshot> {
        match self
            .entries
            .lock()
            .expect("storage status array")
            .get(index)?
        {
            StatusEntry::NeverUsed | StatusEntry::Pending => Some(StatusSnapshot {
                complete: false,
                failure: None,
            }),
            StatusEntry::Complete { failure } => Some(StatusSnapshot {
                complete: true,
                failure: failure.clone(),
            }),
        }
    }

    pub fn is_complete(&self, index: usize) -> Option<bool> {
        self.snapshot(index).map(|snapshot| snapshot.complete)
    }

    fn mark_pending(&self, index: usize) -> Result<(), StorageError> {
        let mut entries = self.entries.lock().expect("storage status array");
        let entry = entries.get_mut(index).ok_or(StorageError::StatusIndex)?;
        if matches!(entry, StatusEntry::Pending) {
            return Err(StorageError::StatusBusy);
        }
        *entry = StatusEntry::Pending;
        Ok(())
    }

    fn complete(&self, index: usize, failure: Option<StorageFailure>) {
        let mut entries = self.entries.lock().expect("storage status array");
        if let Some(entry) = entries.get_mut(index) {
            *entry = StatusEntry::Complete { failure };
        }
    }
}

/// A queued status marker owns its array slot until completion or discard.
struct StatusReservation {
    array: Arc<StatusArray>,
    index: usize,
    pending: bool,
}

impl StatusReservation {
    fn new(array: Arc<StatusArray>, index: usize) -> Result<Self, StorageError> {
        array.mark_pending(index)?;
        Ok(Self {
            array,
            index,
            pending: true,
        })
    }

    fn complete(mut self, failure: Option<StorageFailure>) -> usize {
        // Disarm before publishing so drop cannot clear a later reservation.
        self.pending = false;
        self.array.complete(self.index, failure);
        self.index
    }
}

impl Drop for StatusReservation {
    fn drop(&mut self) {
        if self.pending
            && let Ok(mut entries) = self.array.entries.lock()
            && let Some(entry @ StatusEntry::Pending) = entries.get_mut(self.index)
        {
            *entry = StatusEntry::NeverUsed;
        }
    }
}

enum Command {
    Request(StorageRequest),
    Signal { fence: Arc<StreamFence>, value: u64 },
    SetEvent(Arc<StreamEvent>),
    Status(StatusReservation),
}

impl Command {
    fn request_costs(&self) -> (usize, usize) {
        match self {
            Self::Request(request) => (request.source_len, request.uncompressed_size),
            _ => (0, 0),
        }
    }
}

struct Submitted {
    sequence: u64,
    command: Command,
}

struct Queue {
    source_type: SourceType,
    priority: Priority,
    capacity: usize,
    staged: VecDeque<Command>,
    submitted: VecDeque<Submitted>,
    in_flight: usize,
    errors: StorageErrorRecord,
    error_event: Arc<StorageErrorEvent>,
    failure_since_status: Option<StorageFailure>,
}

impl Queue {
    fn new(desc: StorageQueueDesc) -> Self {
        Self {
            source_type: desc.source_type,
            priority: desc.priority,
            capacity: desc.capacity,
            staged: VecDeque::with_capacity(desc.capacity),
            submitted: VecDeque::with_capacity(desc.capacity),
            in_flight: 0,
            errors: StorageErrorRecord::default(),
            error_event: Arc::new(StorageErrorEvent(StreamEvent::new(
                EventMode::ManualReset,
                false,
            ))),
            failure_since_status: None,
        }
    }

    fn occupied(&self) -> usize {
        self.staged.len() + self.submitted.len() + self.in_flight
    }

    fn record_failure(&mut self, request: &StorageRequest, error: &StorageFailure) {
        self.errors.failure_count = self.errors.failure_count.saturating_add(1);
        if self.errors.first_failure.is_none() {
            self.errors.first_failure = Some(StorageRequestFailure {
                cancellation_tag: request.cancellation_tag,
                name: request.name.clone(),
                error: error.clone(),
            });
        }
        if self.failure_since_status.is_none() {
            self.failure_since_status = Some(error.clone());
        }
        self.error_event.0.set();
    }
}

/// Result of one caller-driven scheduling step.
#[derive(Debug)]
pub enum StorageCompletion {
    Request {
        queue: StorageQueueId,
        tag: u64,
        result: Result<Vec<u8>, StorageFailure>,
    },
    Fence {
        queue: StorageQueueId,
        value: u64,
    },
    Event {
        queue: StorageQueueId,
    },
    Status {
        queue: StorageQueueId,
        index: usize,
        failed: bool,
    },
}

type RequestResult = Result<Vec<u8>, StorageFailure>;
type Work = (u64, StorageRequest);

struct InFlight {
    queue: StorageQueueId,
    request: StorageRequest,
    cancelled: bool,
    result: Option<RequestResult>,
}

struct StorageWorkers {
    work: Option<mpsc::SyncSender<Work>>,
    // The owner reads through get_mut. The mutex also preserves StorageFactory's Sync bound.
    results: Mutex<mpsc::Receiver<(u64, RequestResult)>>,
    threads: Vec<JoinHandle<()>>,
    flights: BTreeMap<u64, InFlight>,
}

impl StorageWorkers {
    fn new(count: usize, decode_cache: Arc<SharedDecodeCache>) -> io::Result<Self> {
        let (send_work, receive_work) = mpsc::sync_channel::<Work>(count);
        let (send_result, receive_result) = mpsc::sync_channel(count);
        let receive_work = Arc::new(Mutex::new(receive_work));
        let mut pool = Self {
            work: Some(send_work),
            results: Mutex::new(receive_result),
            threads: Vec::with_capacity(count),
            flights: BTreeMap::new(),
        };
        for index in 0..count {
            let input = Arc::clone(&receive_work);
            let output = send_result.clone();
            let cache = Arc::clone(&decode_cache);
            pool.threads.push(
                thread::Builder::new()
                    .name(format!("xenora-storage-{index}"))
                    .spawn(move || {
                        loop {
                            let next = input.lock().expect("storage work channel").recv();
                            let Ok((sequence, request)) = next else { break };
                            let result = std::panic::catch_unwind(|| {
                                StorageFactory::execute_request(&request, &cache)
                            })
                            .unwrap_or(Err(StorageFailure::WorkerPanicked));
                            drop(request);
                            if output.send((sequence, result)).is_err() {
                                break;
                            }
                        }
                    })?,
            );
        }
        Ok(pool)
    }
}

impl Drop for StorageWorkers {
    fn drop(&mut self) {
        drop(self.work.take());
        // One result per flight fits even if the owner stops polling before drop.
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Default byte budget of the in-memory decoded-storage cache: the decoded
/// payloads (plus the compressed source slices they pin) retained for repeat
/// requests. Small on purpose; the cache is a decode-avoidance hint, not a
/// second content cache.
pub const DEFAULT_DECODE_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Largest byte budget [`StorageFactory::set_decode_cache_budget`] accepts.
pub const MAX_DECODE_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// One decoded entry larger than this is not retained, whatever the budget.
const MAX_DECODE_CACHE_ENTRY_BYTES: usize = 16 * 1024 * 1024;

fn decode_cache_budget_from_env() -> usize {
    match std::env::var("XENORA_DS_DECODE_CACHE_MB") {
        Ok(value) => value
            .trim()
            .parse::<usize>()
            .map_or(DEFAULT_DECODE_CACHE_BYTES, |mb| {
                mb.min(MAX_DECODE_CACHE_BYTES >> 20) << 20
            }),
        Err(_) => DEFAULT_DECODE_CACHE_BYTES,
    }
}

/// Observable counters of the decoded-storage cache. Operation counts only:
/// they say how often a decode was avoided, not how much wall time that saved.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DecodeCacheStats {
    /// Requests answered from a completed entry.
    pub hits: u64,
    /// Requests that had to start a decode (no entry and no decode in flight).
    pub misses: u64,
    /// Requests that waited for another request's in-progress decode instead
    /// of starting a second decode of the same bytes.
    pub shared: u64,
    pub evictions: u64,
    pub bytes: usize,
    pub entries: usize,
    pub budget: usize,
}

/// Identity of one cacheable request: the exact source allocation (held, so
/// its address cannot be reused while the entry lives), the selected range and
/// the decode parameters. Content is immutable behind `Arc<[u8]>`, so address
/// equality is byte equality; holding the `Arc` is what keeps that true.
#[derive(Clone)]
struct DecodedKey {
    source: Arc<[u8]>,
    offset: usize,
    source_len: usize,
    compression: Compression,
    uncompressed_size: usize,
}

impl DecodedKey {
    fn source_ptr(&self) -> *const u8 {
        self.source.as_ref().as_ptr()
    }

    fn source_bytes(&self) -> usize {
        self.source_len
    }
}

impl PartialEq for DecodedKey {
    fn eq(&self, other: &Self) -> bool {
        self.source_ptr() == other.source_ptr()
            && self.offset == other.offset
            && self.source_len == other.source_len
            && self.compression == other.compression
            && self.uncompressed_size == other.uncompressed_size
    }
}

impl Eq for DecodedKey {}

impl std::hash::Hash for DecodedKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.source_ptr().hash(state);
        self.offset.hash(state);
        self.source_len.hash(state);
        self.compression.hash(state);
        self.uncompressed_size.hash(state);
    }
}

/// One decode in progress, shared by every identical concurrent request.
/// Waiters take the shared result and copy it after releasing the flight lock;
/// the decode itself runs without any cache lock held.
struct DecodeFlight {
    result: Mutex<Option<Result<Arc<Vec<u8>>, StorageFailure>>>,
    ready: Condvar,
}

impl DecodeFlight {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn wait(&self) -> Result<Vec<u8>, StorageFailure> {
        // Leave the flight lock before copying the payload out.
        let shared = {
            let mut result = self
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(done) = result.as_ref() {
                    break done.clone();
                }
                result = self
                    .ready
                    .wait(result)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        shared.map(|bytes| bytes.as_ref().clone())
    }

    fn complete(&self, result: &Result<Arc<Vec<u8>>, StorageFailure>) {
        *self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
        self.ready.notify_all();
    }
}

/// Bounded oldest-first cache of decoded request payloads.
///
/// Only compressed memory-source requests are cacheable: a file source can
/// change on disk between reads, and an uncompressed request saves no decode.
/// A hit returns a copy of the decoded bytes, so callers still own their
/// result. Entries are charged the decoded length plus the compressed source
/// slice they pin; the oldest entry is evicted until the budget holds.
/// `flights` holds decodes in progress so identical concurrent requests share
/// one decode instead of repeating it.
struct DecodedCache {
    budget: usize,
    bytes: usize,
    entries: HashMap<DecodedKey, Arc<Vec<u8>>>,
    order: VecDeque<DecodedKey>,
    flights: HashMap<DecodedKey, Arc<DecodeFlight>>,
    hits: u64,
    misses: u64,
    shared: u64,
    evictions: u64,
}

impl DecodedCache {
    fn new(budget: usize) -> Self {
        Self {
            budget: budget.min(MAX_DECODE_CACHE_BYTES),
            bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
            flights: HashMap::new(),
            hits: 0,
            misses: 0,
            shared: 0,
            evictions: 0,
        }
    }

    fn stats(&self) -> DecodeCacheStats {
        DecodeCacheStats {
            hits: self.hits,
            misses: self.misses,
            shared: self.shared,
            evictions: self.evictions,
            bytes: self.bytes,
            entries: self.entries.len(),
            budget: self.budget,
        }
    }

    fn set_budget(&mut self, budget: usize) {
        self.budget = budget.min(MAX_DECODE_CACHE_BYTES);
        self.trim();
    }

    fn insert(&mut self, key: &DecodedKey, value: Arc<Vec<u8>>) {
        let charge = value.len().saturating_add(key.source_bytes());
        if self.budget == 0 || charge > self.budget || value.len() > MAX_DECODE_CACHE_ENTRY_BYTES {
            return;
        }
        if let Some(previous) = self.entries.remove(key) {
            self.bytes = self
                .bytes
                .saturating_sub(previous.len().saturating_add(key.source_bytes()));
            self.order.retain(|held| held != key);
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key.clone());
        self.bytes = self.bytes.saturating_add(charge);
        self.trim();
    }

    fn trim(&mut self) {
        while self.bytes > self.budget {
            let Some(oldest) = self.order.pop_front() else {
                self.bytes = 0;
                break;
            };
            if let Some(dropped) = self.entries.remove(&oldest) {
                self.bytes = self
                    .bytes
                    .saturating_sub(dropped.len().saturating_add(oldest.source_bytes()));
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    /// Release every cached payload but keep in-progress `flights`, so a
    /// waiter still resolves and an allocation retry can reclaim the cache's
    /// memory. Payloads already handed out as `Arc` copies stay valid.
    fn release_all(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

/// Outcome of starting a cacheable request.
enum CacheLookup<'a> {
    /// A completed entry answered the request. The payload is copied after
    /// the cache lock is released.
    Hit(Arc<Vec<u8>>),
    /// An identical decode is already running; wait for its result.
    Joined(Arc<DecodeFlight>),
    /// This request owns the decode and must publish it.
    Lead(DecodeLeader<'a>),
}

/// Owns an in-progress decode until it publishes a result. If the decode
/// unwinds, `Drop` resolves waiters with a failure instead of leaving them
/// blocked forever.
struct DecodeLeader<'a> {
    cache: &'a SharedDecodeCache,
    key: DecodedKey,
    flight: Arc<DecodeFlight>,
    finished: bool,
}

impl Drop for DecodeLeader<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut cache = self.cache.lock();
        if cache
            .flights
            .get(&self.key)
            .is_some_and(|held| Arc::ptr_eq(held, &self.flight))
        {
            cache.flights.remove(&self.key);
        }
        self.flight.complete(&Err(StorageFailure::WorkerPanicked));
        drop(cache);
    }
}

/// The decoded-request cache shared by the scheduler and its workers.
///
/// `budget` mirrors the cache budget so a disabled cache costs no lock at
/// all. Entries and in-progress decodes live under one mutex, which is held
/// only for bookkeeping: decompression always runs outside it.
struct SharedDecodeCache {
    budget: AtomicUsize,
    cache: Mutex<DecodedCache>,
    #[cfg(test)]
    acquisitions: AtomicU64,
}

impl SharedDecodeCache {
    fn new(budget: usize) -> Self {
        let cache = DecodedCache::new(budget);
        Self {
            budget: AtomicUsize::new(cache.budget),
            cache: Mutex::new(cache),
            #[cfg(test)]
            acquisitions: AtomicU64::new(0),
        }
    }

    fn from_env() -> Self {
        Self::new(decode_cache_budget_from_env())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DecodedCache> {
        #[cfg(test)]
        self.acquisitions.fetch_add(1, Ordering::Relaxed);
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// False when the cache is disabled (zero budget), so callers can decode
    /// without touching the lock.
    fn enabled(&self) -> bool {
        self.budget.load(Ordering::Relaxed) != 0
    }

    fn stats(&self) -> DecodeCacheStats {
        self.lock().stats()
    }

    fn set_budget(&self, budget: usize) {
        let mut cache = self.lock();
        cache.set_budget(budget);
        self.budget.store(cache.budget, Ordering::Relaxed);
    }

    /// Drop the cache's payload ownership under allocation pressure. The
    /// budget is unchanged and flights stay registered, so the cache refills
    /// normally and identical concurrent requests still share a decode.
    fn release_all(&self) {
        if !self.enabled() {
            return;
        }
        self.lock().release_all();
    }

    fn begin(&self, key: &DecodedKey) -> CacheLookup<'_> {
        let mut cache = self.lock();
        if let Some(bytes) = cache.entries.get(key).cloned() {
            cache.hits = cache.hits.saturating_add(1);
            return CacheLookup::Hit(bytes);
        }
        let joined = cache.flights.get(key).cloned();
        if let Some(flight) = joined {
            cache.shared = cache.shared.saturating_add(1);
            return CacheLookup::Joined(flight);
        }
        cache.misses = cache.misses.saturating_add(1);
        let flight = Arc::new(DecodeFlight::new());
        cache.flights.insert(key.clone(), Arc::clone(&flight));
        CacheLookup::Lead(DecodeLeader {
            cache: self,
            key: key.clone(),
            flight,
            finished: false,
        })
    }

    fn complete(&self, leader: &mut DecodeLeader<'_>, result: &Result<Vec<u8>, StorageFailure>) {
        // Copy the payload once, before taking the lock; the entry and the
        // flight then share it instead of each cloning the bytes.
        let shared = match result {
            Ok(bytes) => Ok(Arc::new(bytes.clone())),
            Err(error) => Err(error.clone()),
        };
        let mut cache = self.lock();
        if cache
            .flights
            .get(&leader.key)
            .is_some_and(|held| Arc::ptr_eq(held, &leader.flight))
        {
            cache.flights.remove(&leader.key);
        }
        if let Ok(bytes) = &shared {
            cache.insert(&leader.key, Arc::clone(bytes));
        }
        // Publish while the cache lock is still held, so a request arriving
        // after the flight disappears can only find the completed entry.
        leader.flight.complete(&shared);
        drop(cache);
        leader.finished = true;
    }
}

/// The cacheable identity of `request`, or `None` when the request must not be
/// cached (uncompressed, file-backed or out-of-range source).
fn decode_cache_key(request: &StorageRequest) -> Option<DecodedKey> {
    if request.compression == Compression::None {
        return None;
    }
    let RequestSource::Memory { bytes, offset } = &request.source else {
        return None;
    };
    let end = offset.checked_add(request.source_len)?;
    bytes.get(*offset..end)?;
    Some(DecodedKey {
        source: Arc::clone(bytes),
        offset: *offset,
        source_len: request.source_len,
        compression: request.compression,
        uncompressed_size: request.uncompressed_size,
    })
}

/// Factory and sole scheduler owner for bounded host storage queues.
pub struct StorageFactory {
    queues: BTreeMap<StorageQueueId, Queue>,
    next_sequence: u64,
    pending_source_bytes: usize,
    pending_output_bytes: usize,
    staging_buffer_size: usize,
    /// Shared with the async workers, so an inline and a worker decode of the
    /// same request see one cache and one in-progress decode.
    decode_cache: Arc<SharedDecodeCache>,
    workers: Option<StorageWorkers>,
}

impl Default for StorageFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageFactory {
    pub fn new() -> Self {
        Self {
            queues: BTreeMap::new(),
            next_sequence: 0,
            pending_source_bytes: 0,
            pending_output_bytes: 0,
            staging_buffer_size: DEFAULT_STAGING_BUFFER_SIZE,
            decode_cache: Arc::new(SharedDecodeCache::from_env()),
            workers: None,
        }
    }

    /// Create an opt-in asynchronous factory with one to four worker threads.
    /// Submitting dispatches work without waiting for the worker. The owner
    /// retrieves all results and publishes markers by polling.
    pub fn new_async(worker_count: usize) -> io::Result<Self> {
        if !(1..=MAX_STORAGE_WORKERS).contains(&worker_count) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage worker count outside the bounded range",
            ));
        }
        let decode_cache = Arc::new(SharedDecodeCache::from_env());
        Ok(Self {
            workers: Some(StorageWorkers::new(
                worker_count,
                Arc::clone(&decode_cache),
            )?),
            decode_cache,
            ..Self::new()
        })
    }

    /// Requests dispatched to workers and still charged to the factory.
    /// Includes completed results awaiting polling and discarded jobs awaiting reap.
    pub fn in_flight_requests(&self) -> usize {
        self.workers.as_ref().map_or(0, |pool| pool.flights.len())
    }

    pub fn open_file(&self, file: std::fs::File) -> Result<StorageFile, AssetReadError> {
        StorageFile::from_file(file)
    }

    pub fn create_status_array(&self, capacity: usize) -> Result<Arc<StatusArray>, StorageError> {
        if !(1..=MAX_STATUS_ARRAY_CAPACITY).contains(&capacity) {
            return Err(StorageError::StatusLimit);
        }
        Ok(Arc::new(StatusArray::new(capacity)))
    }

    pub fn staging_buffer_size(&self) -> usize {
        self.staging_buffer_size
    }

    pub fn set_staging_buffer_size(&mut self, size: usize) -> Result<(), StorageError> {
        if !(1..=MAX_STORAGE_OUTPUT_BYTES).contains(&size) {
            return Err(StorageError::InvalidRequest(
                "staging buffer outside the bounded size range",
            ));
        }
        self.staging_buffer_size = size;
        Ok(())
    }

    /// Counters of the in-memory decoded-request cache: repeated compressed
    /// memory-source requests with identical bytes, range and parameters are
    /// decoded once and served from memory afterwards.
    pub fn decode_cache_stats(&self) -> DecodeCacheStats {
        self.decode_cache.stats()
    }

    /// Resize (or disable, with zero) the decoded-request cache. Evicts
    /// oldest entries immediately when the new budget is smaller.
    pub fn set_decode_cache_budget(&mut self, bytes: usize) {
        self.decode_cache.set_budget(bytes);
    }

    pub fn create_queue(&mut self, desc: StorageQueueDesc) -> Result<StorageQueueId, StorageError> {
        if !(1..=MAX_STORAGE_QUEUE_CAPACITY).contains(&desc.capacity) {
            return Err(StorageError::InvalidCapacity);
        }
        if self.queues.len() == MAX_STORAGE_QUEUES {
            return Err(StorageError::QueueLimit);
        }
        let id = StorageQueueId(
            NEXT_STORAGE_QUEUE_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| StorageError::SequenceOverflow)?,
        );
        self.queues.insert(id, Queue::new(desc));
        Ok(id)
    }

    pub fn query_queue(&self, id: StorageQueueId) -> Result<StorageQueueInfo, StorageError> {
        let queue = self.queues.get(&id).ok_or(StorageError::UnknownQueue)?;
        Ok(StorageQueueInfo {
            source_type: queue.source_type,
            priority: queue.priority,
            capacity: queue.capacity,
            staged: queue.staged.len(),
            submitted: queue.submitted.len() + queue.in_flight,
        })
    }

    pub const fn pending_source_bytes(&self) -> usize {
        self.pending_source_bytes
    }

    pub const fn pending_output_bytes(&self) -> usize {
        self.pending_output_bytes
    }

    fn validate_request(
        &self,
        source_type: SourceType,
        request: &StorageRequest,
    ) -> Result<(), StorageError> {
        let matches = matches!(
            (&request.source, source_type),
            (RequestSource::File { .. }, SourceType::File)
                | (RequestSource::Memory { .. }, SourceType::Memory)
        );
        if !matches {
            return Err(StorageError::SourceTypeMismatch);
        }
        if request.source_len > MAX_ASSET_READ_BYTES {
            return Err(StorageError::InvalidRequest(
                "source length exceeds the bounded request limit",
            ));
        }
        if request.uncompressed_size > self.staging_buffer_size.min(MAX_STORAGE_OUTPUT_BYTES) {
            return Err(StorageError::InvalidRequest(
                "destination exceeds the staging buffer bound",
            ));
        }
        if request.compression == Compression::None
            && request.source_len != request.uncompressed_size
        {
            return Err(StorageError::InvalidRequest(
                "uncompressed source and destination sizes differ",
            ));
        }
        if request
            .name
            .as_ref()
            .is_some_and(|name| name.len() > MAX_REQUEST_NAME_BYTES)
        {
            return Err(StorageError::InvalidRequest(
                "request name exceeds 256 bytes",
            ));
        }
        match &request.source {
            RequestSource::File { file, offset } => {
                if request.compression != Compression::None && offset % 16 != 0 {
                    return Err(StorageError::InvalidRequest(
                        "compressed file offset is not 16-byte aligned",
                    ));
                }
                file.file
                    .validate_range(*offset, request.source_len)
                    .map_err(StorageError::InvalidRange)?;
            }
            RequestSource::Memory { bytes, offset } => {
                if offset
                    .checked_add(request.source_len)
                    .is_none_or(|end| end > bytes.len())
                {
                    return Err(StorageError::InvalidRequest(
                        "memory source range is outside the buffer",
                    ));
                }
            }
        }
        Ok(())
    }

    fn enqueue_command(
        &mut self,
        id: StorageQueueId,
        command: Command,
    ) -> Result<(), StorageError> {
        let queue = self.queues.get_mut(&id).ok_or(StorageError::UnknownQueue)?;
        if queue.occupied() == queue.capacity {
            return Err(StorageError::QueueFull);
        }
        queue.staged.push_back(command);
        Ok(())
    }

    pub fn enqueue_request(
        &mut self,
        id: StorageQueueId,
        request: StorageRequest,
    ) -> Result<(), StorageError> {
        let queue = self.queues.get(&id).ok_or(StorageError::UnknownQueue)?;
        let source_type = queue.source_type;
        let capacity = queue.capacity;
        let occupied = queue.occupied();
        self.validate_request(source_type, &request)?;
        if occupied == capacity {
            return Err(StorageError::QueueFull);
        }
        let source_total = self
            .pending_source_bytes
            .checked_add(request.source_len)
            .filter(|&bytes| bytes <= MAX_STORAGE_PENDING_SOURCE_BYTES)
            .ok_or(StorageError::SourceByteBudget)?;
        let output_total = self
            .pending_output_bytes
            .checked_add(request.uncompressed_size)
            .filter(|&bytes| bytes <= MAX_STORAGE_PENDING_OUTPUT_BYTES)
            .ok_or(StorageError::OutputByteBudget)?;
        let auto_submit = occupied + 1 >= capacity.div_ceil(2);
        if auto_submit {
            let staged_after_push = queue.staged.len() + 1;
            self.next_sequence
                .checked_add(staged_after_push as u64)
                .ok_or(StorageError::SequenceOverflow)?;
        }
        let queue = self.queues.get_mut(&id).expect("validated queue exists");
        queue.staged.push_back(Command::Request(request));
        self.pending_source_bytes = source_total;
        self.pending_output_bytes = output_total;
        if auto_submit {
            self.submit(id)?;
        }
        Ok(())
    }

    pub fn enqueue_signal(
        &mut self,
        id: StorageQueueId,
        fence: Arc<StreamFence>,
        value: u64,
    ) -> Result<(), StorageError> {
        self.enqueue_command(id, Command::Signal { fence, value })
    }

    pub fn enqueue_set_event(
        &mut self,
        id: StorageQueueId,
        event: Arc<StreamEvent>,
    ) -> Result<(), StorageError> {
        self.enqueue_command(id, Command::SetEvent(event))
    }

    pub fn enqueue_status(
        &mut self,
        id: StorageQueueId,
        array: Arc<StatusArray>,
        index: usize,
    ) -> Result<(), StorageError> {
        let queue = self.queues.get(&id).ok_or(StorageError::UnknownQueue)?;
        if queue.occupied() == queue.capacity {
            return Err(StorageError::QueueFull);
        }
        let reservation = StatusReservation::new(array, index)?;
        self.queues
            .get_mut(&id)
            .expect("validated queue exists")
            .staged
            .push_back(Command::Status(reservation));
        Ok(())
    }

    pub fn submit(&mut self, id: StorageQueueId) -> Result<usize, StorageError> {
        let end = {
            let queue = self.queues.get(&id).ok_or(StorageError::UnknownQueue)?;
            let count = queue.staged.len();
            self.next_sequence
                .checked_add(count as u64)
                .ok_or(StorageError::SequenceOverflow)?
        };
        let queue = self.queues.get_mut(&id).expect("validated queue exists");
        let count = queue.staged.len();
        // Advise provisioning ranges now, while the requests wait to be
        // dispatched/executed, so the kernel can prefetch ahead of the
        // `pread` in `execute_request`. Purely advisory; errors ignored.
        for command in &queue.staged {
            if let Command::Request(request) = command
                && let RequestSource::File { file, offset } = &request.source
            {
                file.file.advise_range(*offset, request.source_len as u64);
            }
        }
        for (sequence, command) in (self.next_sequence..end).zip(queue.staged.drain(..)) {
            queue.submitted.push_back(Submitted { sequence, command });
        }
        self.next_sequence = end;
        self.dispatch_workers();
        Ok(count)
    }

    /// Cancel matching staged and submitted requests. A dispatched request
    /// keeps its capacity and byte charges until its worker result is reaped.
    /// Discarded results do not become completions or failures.
    pub fn cancel_requests_with_tag(
        &mut self,
        id: StorageQueueId,
        mask: u64,
        value: u64,
    ) -> Result<usize, StorageError> {
        let queue = self.queues.get_mut(&id).ok_or(StorageError::UnknownQueue)?;
        let mut cancelled = 0usize;
        let mut released_source = 0usize;
        let mut released_output = 0usize;
        let mut matches = |command: &Command| match command {
            Command::Request(request) if request.cancellation_tag & mask == value => {
                cancelled += 1;
                released_source += request.source_len;
                released_output += request.uncompressed_size;
                false
            }
            _ => true,
        };
        queue.staged.retain(&mut matches);
        queue
            .submitted
            .retain(|submitted| matches(&submitted.command));
        self.pending_source_bytes -= released_source;
        self.pending_output_bytes -= released_output;
        if let Some(pool) = &mut self.workers {
            for flight in pool.flights.values_mut() {
                if flight.queue == id
                    && !flight.cancelled
                    && flight.request.cancellation_tag & mask == value
                {
                    flight.cancelled = true;
                    cancelled += 1;
                }
            }
        }
        Ok(cancelled)
    }

    /// Close a queue immediately, discarding all staged and submitted work.
    /// A discarded status marker frees its slot without completing it.
    /// Dispatched requests keep their factory byte charges until polled.
    pub fn close_queue(&mut self, id: StorageQueueId) -> Result<(), StorageError> {
        let queue = self.queues.remove(&id).ok_or(StorageError::UnknownQueue)?;
        for command in queue
            .staged
            .iter()
            .chain(queue.submitted.iter().map(|entry| &entry.command))
        {
            let (source, output) = command.request_costs();
            self.pending_source_bytes -= source;
            self.pending_output_bytes -= output;
        }
        Ok(())
    }

    pub fn error_event(&self, id: StorageQueueId) -> Result<Arc<StorageErrorEvent>, StorageError> {
        Ok(Arc::clone(
            &self
                .queues
                .get(&id)
                .ok_or(StorageError::UnknownQueue)?
                .error_event,
        ))
    }

    pub fn retrieve_error_record(
        &mut self,
        id: StorageQueueId,
    ) -> Result<StorageErrorRecord, StorageError> {
        let queue = self.queues.get_mut(&id).ok_or(StorageError::UnknownQueue)?;
        let record = std::mem::take(&mut queue.errors);
        queue.error_event.0.reset();
        Ok(record)
    }

    /// Select a submitted queue head that has not been dispatched. In worker
    /// mode this does not report ready results or available worker capacity.
    /// Use `poll_next` to retrieve worker-mode completions.
    pub fn next_ready_queue(&self) -> Option<StorageQueueId> {
        self.next_queued(|queue, command| {
            queue.in_flight == 0 || matches!(command, Command::Request(_))
        })
        .map(|(id, _, _)| id)
    }

    fn next_queued(
        &self,
        include: impl Fn(&Queue, &Command) -> bool,
    ) -> Option<(StorageQueueId, Priority, u64)> {
        self.queues
            .iter()
            .filter_map(|(&id, queue)| {
                let front = queue.submitted.front()?;
                include(queue, &front.command).then_some((id, queue.priority, front.sequence))
            })
            .max_by_key(|&(_, priority, sequence)| (priority, Reverse(sequence)))
    }

    fn pop_command(&mut self, id: StorageQueueId) -> Submitted {
        self.queues
            .get_mut(&id)
            .expect("selected queue exists")
            .submitted
            .pop_front()
            .expect("selected submitted command exists")
    }

    fn dispatch_workers(&mut self) {
        let Some(mut pool) = self.workers.take() else {
            return;
        };
        let mut available_output = MAX_WORKER_OUTPUT_BYTES
            - pool
                .flights
                .values()
                .map(|flight| worker_output_charge(&flight.request))
                .sum::<usize>();
        while pool.flights.len() < pool.threads.len() {
            let Some((id, _, _)) = self.next_queued(|_, command| {
                matches!(command, Command::Request(request) if worker_output_charge(request) <= available_output)
            }) else {
                break;
            };
            let Submitted { sequence, command } = self.pop_command(id);
            let Command::Request(request) = command else {
                unreachable!("selected storage request");
            };
            assert!(
                pool.work
                    .as_ref()
                    .expect("storage work sender")
                    .try_send((sequence, request.clone()))
                    .is_ok(),
                "bounded storage worker has an available slot"
            );
            available_output -= worker_output_charge(&request);
            pool.flights.insert(
                sequence,
                InFlight {
                    queue: id,
                    request,
                    cancelled: false,
                    result: None,
                },
            );
            self.queues
                .get_mut(&id)
                .expect("selected queue exists")
                .in_flight += 1;
        }
        self.workers = Some(pool);
    }

    fn release_request(&mut self, request: &StorageRequest) {
        self.pending_source_bytes -= request.source_len;
        self.pending_output_bytes -= request.uncompressed_size;
    }

    fn finish_request(
        &mut self,
        id: StorageQueueId,
        request: StorageRequest,
        result: RequestResult,
    ) -> StorageCompletion {
        self.release_request(&request);
        if let Err(error) = &result {
            self.queues
                .get_mut(&id)
                .expect("processing queue exists")
                .record_failure(&request, error);
        }
        StorageCompletion::Request {
            queue: id,
            tag: request.cancellation_tag,
            result,
        }
    }

    /// Publish at most one completion without waiting for worker I/O or decode.
    /// Returns None when no command is ready to publish or this factory uses
    /// the inline scheduler. Continue polling to reap discarded worker jobs.
    pub fn poll_next(&mut self) -> Option<StorageCompletion> {
        let mut pool = self.workers.take()?;
        while let Ok((sequence, result)) =
            pool.results.get_mut().expect("storage results").try_recv()
        {
            pool.flights
                .get_mut(&sequence)
                .expect("active storage request")
                .result = Some(result);
        }
        pool.flights.retain(|_, flight| {
            if flight.result.is_none()
                || (!flight.cancelled && self.queues.contains_key(&flight.queue))
            {
                return true;
            }
            if let Some(queue) = self.queues.get_mut(&flight.queue) {
                queue.in_flight -= 1;
            }
            self.release_request(&flight.request);
            false
        });

        let ready_request = pool.flights.iter().filter_map(|(&sequence, flight)| {
            let queue = self.queues.get(&flight.queue)?;
            flight.result.as_ref()?;
            // At most four flights exist. Only the oldest live request for
            // this queue may publish, even if a later result arrived first.
            if pool
                .flights
                .range(..sequence)
                .any(|(_, earlier)| earlier.queue == flight.queue && !earlier.cancelled)
            {
                return None;
            }
            Some((flight.queue, queue.priority, sequence, true))
        });
        let ready_marker = self
            .next_queued(|queue, command| {
                queue.in_flight == 0 && !matches!(command, Command::Request(_))
            })
            .map(|(id, priority, sequence)| (id, priority, sequence, false));
        let next = ready_request
            .chain(ready_marker)
            .max_by_key(|&(_, priority, sequence, _)| (priority, Reverse(sequence)));
        let completion = next.map(|(id, _, sequence, request)| {
            if request {
                let flight = pool
                    .flights
                    .remove(&sequence)
                    .expect("completed storage request");
                self.queues
                    .get_mut(&id)
                    .expect("selected queue exists")
                    .in_flight -= 1;
                self.finish_request(
                    id,
                    flight.request,
                    flight.result.expect("ready storage result"),
                )
            } else {
                let command = self.pop_command(id).command;
                self.finish_command(id, command)
            }
        });
        self.workers = Some(pool);
        self.dispatch_workers();
        completion
    }

    fn execute_request(
        request: &StorageRequest,
        decode_cache: &SharedDecodeCache,
    ) -> Result<Vec<u8>, StorageFailure> {
        let cache_key = decode_cache_key(request);
        let mut leader = None;
        if let Some(key) = &cache_key
            && decode_cache.enabled()
        {
            match decode_cache.begin(key) {
                CacheLookup::Hit(bytes) => return Ok(bytes.as_ref().clone()),
                CacheLookup::Joined(flight) => return flight.wait(),
                CacheLookup::Lead(guard) => leader = Some(guard),
            }
        }
        let decoded = Self::decode_with_cache_retry(decode_cache, cache_key.is_some(), || {
            Self::decode_request(request)
        });
        if let Some(mut guard) = leader {
            decode_cache.complete(&mut guard, &decoded);
        }
        decoded
    }

    /// Decode with at most one retry after releasing the decode cache.
    ///
    /// Only an allocation failure is retried: the cache may hold reclaimable
    /// decoded payloads, so dropping them can let the retry succeed. A codec,
    /// size or range error is deterministic and would fail again. A request
    /// that is not cacheable, or a disabled cache, can reclaim nothing.
    fn decode_with_cache_retry(
        decode_cache: &SharedDecodeCache,
        cacheable: bool,
        mut decode: impl FnMut() -> Result<Vec<u8>, StorageFailure>,
    ) -> Result<Vec<u8>, StorageFailure> {
        match decode() {
            Err(StorageFailure::Allocation) if cacheable && decode_cache.enabled() => {
                decode_cache.release_all();
                decode()
            }
            result => result,
        }
    }

    /// Decode one request without touching the cache. A compressed memory
    /// source is decoded in place instead of first being copied; an
    /// uncompressed result is always owned because it becomes the completion
    /// payload.
    fn decode_request(request: &StorageRequest) -> Result<Vec<u8>, StorageFailure> {
        if request.compression == Compression::None {
            return match &request.source {
                RequestSource::File { file, offset } => {
                    // Purely advisory; errors ignored, `pread` unchanged.
                    file.file.advise_range(*offset, request.source_len as u64);
                    file.file
                        .read_range(*offset, request.source_len)
                        .map_err(StorageFailure::Read)
                }
                RequestSource::Memory { bytes, offset } => {
                    let slice = memory_range(bytes, *offset, request.source_len)?;
                    let mut copied = Vec::new();
                    copied
                        .try_reserve_exact(slice.len())
                        .map_err(|_| StorageFailure::Allocation)?;
                    copied.extend_from_slice(slice);
                    Ok(copied)
                }
            };
        }
        match &request.source {
            RequestSource::File { file, offset } => {
                // Re-advise immediately before the read: pages primed at
                // submit may have aged out while the request waited.
                // Purely advisory; errors ignored, `pread` unchanged.
                file.file.advise_range(*offset, request.source_len as u64);
                // The encoded bytes only have to outlive the decode, so a
                // worker's warm read buffer serves every job it runs.
                FILE_READ_BUFFER.with(|buffer| {
                    let mut buffer = buffer.borrow_mut();
                    let decoded =
                        match file
                            .file
                            .read_range_into(*offset, request.source_len, &mut buffer)
                        {
                            Ok(encoded) => Self::decode_compressed(request, encoded),
                            Err(error) => Err(StorageFailure::Read(error)),
                        };
                    // Keep the warm allocation for steady-state small reads,
                    // but release everything above the idle bound after a
                    // large transfer so one big job does not pin its capacity
                    // on this thread forever.
                    if buffer.capacity() > FILE_READ_BUFFER_MAX_IDLE_BYTES {
                        buffer.truncate(FILE_READ_BUFFER_MAX_IDLE_BYTES);
                        buffer.shrink_to(FILE_READ_BUFFER_MAX_IDLE_BYTES);
                    }
                    decoded
                })
            }
            RequestSource::Memory { bytes, offset } => {
                let encoded = memory_range(bytes, *offset, request.source_len)?;
                Self::decode_compressed(request, encoded)
            }
        }
    }

    /// Decode one compressed payload. `encoded` may borrow a caller's
    /// reusable read buffer; the decoded result is always owned.
    fn decode_compressed(
        request: &StorageRequest,
        encoded: &[u8],
    ) -> Result<Vec<u8>, StorageFailure> {
        match request.compression {
            Compression::None => unreachable!("uncompressed requests return before this"),
            Compression::Zlib | Compression::Deflate => {
                let mut output = allocate(request.uncompressed_size + 1)?;
                if !decode::inflate(
                    encoded,
                    &mut output,
                    matches!(request.compression, Compression::Zlib),
                ) {
                    return Err(StorageFailure::ZlibOrDeflate);
                }
                output.truncate(request.uncompressed_size);
                Ok(output)
            }
            Compression::Lz4Block => {
                let mut output = allocate(request.uncompressed_size)?;
                if !decode::lz4(encoded, &mut output) {
                    return Err(StorageFailure::Lz4Block);
                }
                Ok(output)
            }
            Compression::Lz4Frame => {
                let output = decode_lz4_frame(encoded).map_err(StorageFailure::Lz4Frame)?;
                if output.len() != request.uncompressed_size {
                    return Err(StorageFailure::SizeMismatch);
                }
                Ok(output)
            }
            Compression::GDeflate => {
                let output = decode_gdeflate(encoded).map_err(StorageFailure::GDeflate)?;
                if output.len() != request.uncompressed_size {
                    return Err(StorageFailure::SizeMismatch);
                }
                Ok(output)
            }
        }
    }

    /// Complete the next submitted command. Payloads are returned to the
    /// scheduler owner. An asynchronous factory instead polls without waiting.
    pub fn process_next(&mut self) -> Option<StorageCompletion> {
        if self.workers.is_some() {
            return self.poll_next();
        }
        let id = self.next_ready_queue()?;
        let command = self.pop_command(id).command;
        Some(self.finish_command(id, command))
    }

    fn finish_command(&mut self, id: StorageQueueId, command: Command) -> StorageCompletion {
        match command {
            Command::Request(request) => {
                let result = Self::execute_request(&request, &self.decode_cache);
                self.finish_request(id, request, result)
            }
            Command::Signal { fence, value } => {
                fence.signal(value);
                StorageCompletion::Fence { queue: id, value }
            }
            Command::SetEvent(event) => {
                event.set();
                StorageCompletion::Event { queue: id }
            }
            Command::Status(reservation) => {
                let failure = self
                    .queues
                    .get_mut(&id)
                    .expect("processing queue exists")
                    .failure_since_status
                    .take();
                let failed = failure.is_some();
                let index = reservation.complete(failure);
                StorageCompletion::Status {
                    queue: id,
                    index,
                    failed,
                }
            }
        }
    }
}

fn worker_output_charge(request: &StorageRequest) -> usize {
    match request.compression {
        // A container can declare or produce more bytes than the request.
        // Reserve the codec's full output bound before starting the job.
        Compression::Lz4Frame => MAX_LZ4_FRAME_OUTPUT_BYTES,
        Compression::GDeflate => MAX_GDEFLATE_OUTPUT_BYTES,
        Compression::Zlib | Compression::Deflate => request.uncompressed_size + 1,
        Compression::None | Compression::Lz4Block => request.uncompressed_size,
    }
}

/// The checked source range of a memory-backed request.
fn memory_range(bytes: &[u8], offset: usize, len: usize) -> Result<&[u8], StorageFailure> {
    offset
        .checked_add(len)
        .and_then(|end| bytes.get(offset..end))
        .ok_or(StorageFailure::Read(AssetReadError::Range))
}

fn allocate(len: usize) -> Result<Vec<u8>, StorageFailure> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| StorageFailure::Allocation)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_poll_holds_later_results_behind_live_head_without_blocking_other_queues() {
        let (send, results) = mpsc::sync_channel(MAX_STORAGE_WORKERS);
        let mut factory = StorageFactory {
            workers: Some(StorageWorkers {
                work: None,
                results: Mutex::new(results),
                threads: Vec::new(),
                flights: BTreeMap::new(),
            }),
            ..StorageFactory::new()
        };
        let queue = factory
            .create_queue(StorageQueueDesc {
                source_type: SourceType::Memory,
                capacity: 8,
                priority: Priority::High,
            })
            .unwrap();
        let other = factory
            .create_queue(StorageQueueDesc {
                source_type: SourceType::Memory,
                capacity: 8,
                priority: Priority::Low,
            })
            .unwrap();
        for tag in [1, 2] {
            factory
                .enqueue_request(
                    queue,
                    StorageRequest::memory(
                        Arc::from([tag as u8].as_slice()),
                        0,
                        1,
                        Compression::None,
                        1,
                    )
                    .with_cancellation_tag(tag),
                )
                .unwrap();
        }
        let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));
        factory
            .enqueue_set_event(queue, Arc::clone(&event))
            .unwrap();
        factory.submit(queue).unwrap();
        let array = factory.create_status_array(1).unwrap();
        factory
            .enqueue_status(other, Arc::clone(&array), 0)
            .unwrap();
        factory.submit(other).unwrap();

        // Start with two dispatched requests and inject only the newer
        // result. Real worker dispatch is exercised by the file integration test.
        let sequences = [(); 2].map(|()| {
            let Submitted { sequence, command } = factory.pop_command(queue);
            let Command::Request(request) = command else {
                panic!("expected request");
            };
            factory.workers.as_mut().unwrap().flights.insert(
                sequence,
                InFlight {
                    queue,
                    request,
                    cancelled: false,
                    result: None,
                },
            );
            factory.queues.get_mut(&queue).unwrap().in_flight += 1;
            sequence
        });
        send.send((sequences[1], Ok(vec![2]))).unwrap();
        assert!(matches!(
            factory.poll_next(),
            Some(StorageCompletion::Status { queue, index: 0, failed: false }) if queue == other
        ));
        assert_eq!(array.is_complete(0), Some(true));
        assert!(factory.poll_next().is_none());
        assert_eq!(factory.pending_output_bytes(), 2);
        assert!(!event.is_set());

        send.send((sequences[0], Ok(vec![1]))).unwrap();
        for expected in [1, 2] {
            assert!(matches!(
                factory.poll_next(),
                Some(StorageCompletion::Request { tag, result: Ok(bytes), .. })
                    if tag == expected && bytes == [expected as u8]
            ));
            assert!(!event.is_set());
        }
        assert!(matches!(
            factory.poll_next(),
            Some(StorageCompletion::Event { .. })
        ));
        assert!(event.is_set());
        assert_eq!(factory.pending_output_bytes(), 0);
    }

    /// A zlib stream for `b"xenora decoded storage cache payload " * 8`
    /// (296 decoded bytes), produced once and pinned here so the cache tests
    /// need no encoder dependency.
    const ZLIB_SOURCE: &[u8] = &[
        0x78, 0xda, 0xab, 0x48, 0xcd, 0xcb, 0x2f, 0x4a, 0x54, 0x48, 0x49, 0x4d, 0xce, 0x4f, 0x49,
        0x4d, 0x51, 0x28, 0x2e, 0x01, 0xf2, 0xd2, 0x53, 0x15, 0x92, 0x13, 0x93, 0x33, 0x52, 0x15,
        0x0a, 0x12, 0x2b, 0x73, 0xf2, 0x13, 0x53, 0x14, 0x2a, 0x46, 0x15, 0x01, 0x00, 0x28, 0x60,
        0x6e, 0x41,
    ];
    const ZLIB_DECODED_LEN: usize = 296;

    fn zlib_payload() -> Vec<u8> {
        b"xenora decoded storage cache payload ".repeat(8)
    }

    fn memory_queue(factory: &mut StorageFactory) -> StorageQueueId {
        factory
            .create_queue(StorageQueueDesc {
                source_type: SourceType::Memory,
                capacity: 8,
                priority: Priority::Normal,
            })
            .unwrap()
    }

    fn zlib_request(source: &Arc<[u8]>) -> StorageRequest {
        StorageRequest::memory(
            Arc::clone(source),
            0,
            source.len(),
            Compression::Zlib,
            ZLIB_DECODED_LEN,
        )
    }

    fn run_inline(
        factory: &mut StorageFactory,
        queue: StorageQueueId,
        request: StorageRequest,
    ) -> Result<Vec<u8>, StorageFailure> {
        factory.enqueue_request(queue, request).unwrap();
        factory.submit(queue).unwrap();
        match factory.process_next() {
            Some(StorageCompletion::Request { result, .. }) => result,
            other => panic!("unexpected completion: {other:?}"),
        }
    }

    #[test]
    fn repeated_compressed_memory_request_decodes_once() {
        let mut factory = StorageFactory::new();
        factory.set_decode_cache_budget(DEFAULT_DECODE_CACHE_BYTES);
        let queue = memory_queue(&mut factory);
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);

        let first = run_inline(&mut factory, queue, zlib_request(&source)).unwrap();
        assert_eq!(first, zlib_payload());
        let stats = factory.decode_cache_stats();
        assert_eq!((stats.hits, stats.misses, stats.entries), (0, 1, 1));
        assert_eq!(stats.bytes, ZLIB_DECODED_LEN + ZLIB_SOURCE.len());

        // A second request over the same allocation and range is answered
        // from memory: one decode served both.
        let second = run_inline(&mut factory, queue, zlib_request(&source)).unwrap();
        assert_eq!(second, first);
        let stats = factory.decode_cache_stats();
        assert_eq!((stats.hits, stats.misses), (1, 1));
    }

    #[test]
    fn equal_bytes_in_a_distinct_allocation_are_a_miss() {
        let mut factory = StorageFactory::new();
        factory.set_decode_cache_budget(DEFAULT_DECODE_CACHE_BYTES);
        let queue = memory_queue(&mut factory);
        let first_source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        let second_source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        assert_ne!(
            first_source.as_ref().as_ptr(),
            second_source.as_ref().as_ptr()
        );
        run_inline(&mut factory, queue, zlib_request(&first_source)).unwrap();
        run_inline(&mut factory, queue, zlib_request(&second_source)).unwrap();
        let stats = factory.decode_cache_stats();
        // Identity, not content: two allocations with the same bytes are two
        // entries (a released allocation's address must never serve stale
        // bytes, and holding the source in the key is what guarantees that).
        assert_eq!((stats.hits, stats.misses, stats.entries), (0, 2, 2));
    }

    #[test]
    fn decode_cache_evicts_oldest_entry_over_budget() {
        let mut factory = StorageFactory::new();
        let one_entry = ZLIB_DECODED_LEN + ZLIB_SOURCE.len();
        factory.set_decode_cache_budget(one_entry);
        let queue = memory_queue(&mut factory);
        let first_source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        let second_source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        run_inline(&mut factory, queue, zlib_request(&first_source)).unwrap();
        run_inline(&mut factory, queue, zlib_request(&second_source)).unwrap();
        let stats = factory.decode_cache_stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.evictions, 1);
        assert!(stats.bytes <= stats.budget);
        // The evicted source decodes again rather than hitting a stale slot.
        run_inline(&mut factory, queue, zlib_request(&first_source)).unwrap();
        let stats = factory.decode_cache_stats();
        assert_eq!((stats.hits, stats.misses), (0, 3));
    }

    #[test]
    fn allocation_failure_releases_the_decode_cache_and_retries_once() {
        let cache = SharedDecodeCache::new(DEFAULT_DECODE_CACHE_BYTES);
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        let key = decode_cache_key(&zlib_request(&source)).unwrap();
        {
            let mut held = cache.lock();
            held.insert(&key, Arc::new(zlib_payload()));
            assert!(held.bytes > 0);
        }
        let mut attempts = 0;
        let decoded = StorageFactory::decode_with_cache_retry(&cache, true, || {
            attempts += 1;
            if attempts == 1 {
                // The retry is only useful because the cache held bytes.
                assert!(cache.stats().bytes > 0);
                Err(StorageFailure::Allocation)
            } else {
                assert_eq!(cache.stats().bytes, 0);
                Ok(vec![7])
            }
        })
        .unwrap();
        assert_eq!(decoded, vec![7]);
        assert_eq!(attempts, 2);
    }

    #[test]
    fn allocation_retry_is_skipped_without_a_cacheable_request_or_cache() {
        for (cache_budget, cacheable) in [(0, true), (DEFAULT_DECODE_CACHE_BYTES, false)] {
            let cache = SharedDecodeCache::new(cache_budget);
            let mut attempts = 0;
            let result = StorageFactory::decode_with_cache_retry(&cache, cacheable, || {
                attempts += 1;
                Err(StorageFailure::Allocation)
            });
            assert_eq!(result, Err(StorageFailure::Allocation));
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn a_second_allocation_failure_is_reported_after_one_retry() {
        let cache = SharedDecodeCache::new(DEFAULT_DECODE_CACHE_BYTES);
        let mut attempts = 0;
        let result = StorageFactory::decode_with_cache_retry(&cache, true, || {
            attempts += 1;
            Err(StorageFailure::Allocation)
        });
        assert_eq!(result, Err(StorageFailure::Allocation));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn decode_cache_keys_skip_uncompressed_and_file_sources() {
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        assert!(
            decode_cache_key(&StorageRequest::memory(
                Arc::clone(&source),
                0,
                source.len(),
                Compression::None,
                source.len(),
            ))
            .is_none()
        );
        // A source range past the allocation cannot decode; it is not keyed.
        assert!(
            decode_cache_key(&StorageRequest::memory(
                Arc::clone(&source),
                source.len() - 1,
                16,
                Compression::Zlib,
                16,
            ))
            .is_none()
        );

        let dir = std::env::temp_dir().join(format!("xenora-ds-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source.bin");
        std::fs::write(&path, ZLIB_SOURCE).unwrap();
        let factory = StorageFactory::new();
        let file = factory
            .open_file(std::fs::File::open(&path).unwrap())
            .unwrap();
        // File contents can change between reads; file sources are never
        // cached.
        assert!(
            decode_cache_key(&StorageRequest::file(
                file,
                0,
                ZLIB_SOURCE.len(),
                Compression::Zlib,
                ZLIB_DECODED_LEN,
            ))
            .is_none()
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn compressed_file_reads_reuse_one_thread_buffer() {
        let dir = std::env::temp_dir().join(format!("xenora-ds-readbuf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source.bin");
        std::fs::write(&path, ZLIB_SOURCE).unwrap();
        let factory = StorageFactory::new();
        let file = factory
            .open_file(std::fs::File::open(&path).unwrap())
            .unwrap();
        let request = StorageRequest::file(
            file,
            0,
            ZLIB_SOURCE.len(),
            Compression::Zlib,
            ZLIB_DECODED_LEN,
        );
        let cache = SharedDecodeCache::new(0);
        assert_eq!(
            StorageFactory::execute_request(&request, &cache).unwrap(),
            zlib_payload()
        );
        let (warmed, warmed_capacity) = FILE_READ_BUFFER.with(|buffer| {
            let buffer = buffer.borrow();
            (buffer.as_ptr(), buffer.capacity())
        });
        assert!(warmed_capacity >= ZLIB_SOURCE.len());
        assert_eq!(
            StorageFactory::execute_request(&request, &cache).unwrap(),
            zlib_payload()
        );
        FILE_READ_BUFFER.with(|buffer| {
            let buffer = buffer.borrow();
            assert_eq!(buffer.as_ptr(), warmed, "the second read reallocated");
            assert_eq!(buffer.capacity(), warmed_capacity);
        });
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    fn adler32(bytes: &[u8]) -> u32 {
        let mut a: u32 = 1;
        let mut b: u32 = 0;
        for &byte in bytes {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    /// A zlib stream made of stored (uncompressed) DEFLATE blocks, so the test
    /// needs no encoder dependency. Each block carries at most 65 535 bytes.
    fn stored_zlib(bytes: &[u8]) -> Vec<u8> {
        let mut stream = vec![0x78, 0x01];
        let mut chunks = bytes.chunks(65_535).peekable();
        while let Some(chunk) = chunks.next() {
            let last = chunks.peek().is_none();
            stream.push(u8::from(last));
            let len = chunk.len() as u16;
            stream.extend_from_slice(&len.to_le_bytes());
            stream.extend_from_slice(&(!len).to_le_bytes());
            stream.extend_from_slice(chunk);
        }
        if bytes.is_empty() {
            stream.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
        }
        stream.extend_from_slice(&adler32(bytes).to_be_bytes());
        stream
    }

    #[test]
    fn large_file_transfer_shrinks_the_read_buffer_to_the_idle_bound() {
        const LARGE: usize = 16 * 1024 * 1024;
        let dir =
            std::env::temp_dir().join(format!("xenora-ds-readbuf-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let large_path = dir.join("large.bin");
        let small_path = dir.join("small.bin");
        let large_payload = vec![0x5a_u8; LARGE];
        std::fs::write(&large_path, stored_zlib(&large_payload)).unwrap();
        std::fs::write(&small_path, ZLIB_SOURCE).unwrap();

        let factory = StorageFactory::new();
        let cache = SharedDecodeCache::new(0);
        let large_file = factory
            .open_file(std::fs::File::open(&large_path).unwrap())
            .unwrap();
        let large_source_len = std::fs::metadata(&large_path).unwrap().len() as usize;
        let large_request =
            StorageRequest::file(large_file, 0, large_source_len, Compression::Zlib, LARGE);
        assert_eq!(
            StorageFactory::execute_request(&large_request, &cache).unwrap(),
            large_payload
        );
        let bounded = FILE_READ_BUFFER.with(|buffer| buffer.borrow().capacity());
        assert!(
            bounded <= FILE_READ_BUFFER_MAX_IDLE_BYTES,
            "capacity {bounded} after a 16 MiB transfer"
        );

        let small_file = factory
            .open_file(std::fs::File::open(&small_path).unwrap())
            .unwrap();
        let small_request = StorageRequest::file(
            small_file,
            0,
            ZLIB_SOURCE.len(),
            Compression::Zlib,
            ZLIB_DECODED_LEN,
        );
        for _ in 0..64 {
            assert_eq!(
                StorageFactory::execute_request(&small_request, &cache).unwrap(),
                zlib_payload()
            );
            let capacity = FILE_READ_BUFFER.with(|buffer| buffer.borrow().capacity());
            assert!(capacity <= FILE_READ_BUFFER_MAX_IDLE_BYTES);
            assert_eq!(
                capacity, bounded,
                "a small transfer reallocated the read buffer"
            );
        }
        std::fs::remove_file(large_path).unwrap();
        std::fs::remove_file(small_path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn async_workers_share_the_factory_decode_cache() {
        let mut factory = StorageFactory::new_async(1).unwrap();
        factory.set_decode_cache_budget(DEFAULT_DECODE_CACHE_BYTES);
        let queue = memory_queue(&mut factory);
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        for _ in 0..2 {
            factory
                .enqueue_request(queue, zlib_request(&source))
                .unwrap();
        }
        factory.submit(queue).unwrap();
        let mut results = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while results.len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "workers did not settle"
            );
            if let Some(StorageCompletion::Request { result, .. }) = factory.poll_next() {
                results.push(result.unwrap());
            } else {
                std::thread::yield_now();
            }
        }
        assert_eq!(results[0], zlib_payload());
        assert_eq!(results[1], results[0]);
        let stats = factory.decode_cache_stats();
        assert_eq!((stats.hits, stats.misses), (1, 1));
    }

    #[test]
    fn disabled_decode_cache_never_locks() {
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        let cache = SharedDecodeCache::new(0);
        let decoded = StorageFactory::execute_request(&zlib_request(&source), &cache).unwrap();
        assert_eq!(decoded, zlib_payload());
        // A zero budget is checked before the lock: the miss path decodes
        // without entering the cache at all.
        assert_eq!(cache.acquisitions.load(Ordering::Relaxed), 0);
        let stats = cache.stats();
        assert_eq!(stats, DecodeCacheStats::default());
    }

    #[test]
    fn cacheable_miss_takes_only_lookup_and_publish_locks() {
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        let cache = SharedDecodeCache::new(DEFAULT_DECODE_CACHE_BYTES);
        StorageFactory::execute_request(&zlib_request(&source), &cache).unwrap();
        // One acquisition to look up (and register the flight), one to
        // publish. No lock spans the decompression itself.
        assert_eq!(cache.acquisitions.load(Ordering::Relaxed), 2);
        StorageFactory::execute_request(&zlib_request(&source), &cache).unwrap();
        assert_eq!(cache.acquisitions.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn uncacheable_requests_never_touch_the_cache() {
        let cache = SharedDecodeCache::new(DEFAULT_DECODE_CACHE_BYTES);
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        // Uncompressed: there is no decode to save.
        let plain = StorageRequest::memory(
            Arc::clone(&source),
            0,
            source.len(),
            Compression::None,
            source.len(),
        );
        StorageFactory::execute_request(&plain, &cache).unwrap();

        // File-backed: contents can change between reads.
        let dir = std::env::temp_dir().join(format!("xenora-ds-flight-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source.bin");
        std::fs::write(&path, ZLIB_SOURCE).unwrap();
        let factory = StorageFactory::new();
        let file = factory
            .open_file(std::fs::File::open(&path).unwrap())
            .unwrap();
        StorageFactory::execute_request(
            &StorageRequest::file(
                file,
                0,
                ZLIB_SOURCE.len(),
                Compression::Zlib,
                ZLIB_DECODED_LEN,
            ),
            &cache,
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();

        assert_eq!(cache.acquisitions.load(Ordering::Relaxed), 0);
        assert_eq!(
            cache.stats(),
            DecodeCacheStats {
                budget: DEFAULT_DECODE_CACHE_BYTES,
                ..DecodeCacheStats::default()
            }
        );
    }

    #[test]
    fn identical_concurrent_worker_requests_decode_once() {
        let workers = MAX_STORAGE_WORKERS;
        let mut factory = StorageFactory::new_async(workers).unwrap();
        factory.set_decode_cache_budget(DEFAULT_DECODE_CACHE_BYTES);
        let queue = memory_queue(&mut factory);
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        for _ in 0..workers {
            factory
                .enqueue_request(queue, zlib_request(&source))
                .unwrap();
        }
        factory.submit(queue).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut results = Vec::new();
        while results.len() < workers {
            assert!(
                std::time::Instant::now() < deadline,
                "workers did not settle"
            );
            if let Some(StorageCompletion::Request { result, .. }) = factory.poll_next() {
                results.push(result.unwrap());
            } else {
                std::thread::yield_now();
            }
        }
        assert!(results.iter().all(|bytes| bytes == &zlib_payload()));
        let stats = factory.decode_cache_stats();
        // Exactly one decode ran; the other workers either joined it or hit
        // its published entry.
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits + stats.shared, (workers - 1) as u64);
    }

    #[test]
    fn failed_decode_is_not_cached_and_leaves_no_flight() {
        let cache = SharedDecodeCache::new(DEFAULT_DECODE_CACHE_BYTES);
        let bad = StorageRequest::memory(
            Arc::from(b"not zlib".as_slice()),
            0,
            8,
            Compression::Zlib,
            19,
        );
        assert!(StorageFactory::execute_request(&bad, &cache).is_err());
        let stats = cache.stats();
        assert_eq!((stats.entries, stats.misses), (0, 1));
        assert!(cache.lock().flights.is_empty());
        // A later attempt decodes again instead of joining a stale flight.
        assert!(StorageFactory::execute_request(&bad, &cache).is_err());
        assert_eq!(cache.stats().misses, 2);
    }

    /// Timing benchmark, not a correctness test: run with
    /// `cargo test -p xenora-streaming --release --lib decode_cache_timing -- --ignored --nocapture`.
    /// One small stream understates a real request's decode cost; the ratio
    /// here is the fixed inflate setup plus copy that a hit avoids.
    #[test]
    #[ignore = "timing benchmark"]
    fn decode_cache_timing() {
        let source: Arc<[u8]> = Arc::from(ZLIB_SOURCE);
        let request = zlib_request(&source);
        let reps = 20_000;
        let uncached = {
            let cache = SharedDecodeCache::new(0);
            let start = std::time::Instant::now();
            for _ in 0..reps {
                StorageFactory::execute_request(&request, &cache).unwrap();
            }
            start.elapsed()
        };
        let cached = {
            let cache = SharedDecodeCache::new(DEFAULT_DECODE_CACHE_BYTES);
            let start = std::time::Instant::now();
            for _ in 0..reps {
                StorageFactory::execute_request(&request, &cache).unwrap();
            }
            start.elapsed()
        };
        println!(
            "decode_cache_timing: {reps} identical zlib requests: uncached {uncached:?}, cached {cached:?} ({:.2}x)",
            uncached.as_secs_f64() / cached.as_secs_f64()
        );
    }
}
