// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded host file/archive queue for a future guest storage adapter.
//!
//! The independent contract uses explicitly opened files, manual submission,
//! nonblocking bounded enqueue, and one caller-driven completion at a time.
//! Higher-priority submitted queues run first; equal-priority work is ordered
//! by submission sequence. Each queue completes in FIFO order, so a marker
//! follows every earlier request, including failed requests.
//!
//! Public conceptual reference: Microsoft's DirectStorage Developer Guidance,
//! <https://github.com/microsoft/DirectStorage/blob/1a68f632f0c88cb69d393b02343d0f5bddc932a7/Docs/DeveloperGuidance.md#queues-and-operations>.
//! The scheduler is an original host contract; it does not expose guest COM,
//! infer console ABI details, or create a background worker.

use std::cmp::Reverse;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::asset_file::{AssetFile, AssetReadError, MAX_ASSET_READ_BYTES};
use crate::signal::{EventMode, StreamEvent, StreamFence, WaitError};
use crate::{DecodeError, decode_archive};

pub const MAX_QUEUE_CAPACITY: usize = 256;
pub const MAX_QUEUES: usize = 16;
pub const MAX_PENDING_ENCODED_BYTES: usize = MAX_ASSET_READ_BYTES;

static NEXT_QUEUE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Priority {
    Low,
    Normal,
    High,
    Realtime,
}

/// A process-unique queue identifier. An identifier from another factory or
/// a closed queue cannot select a live queue in this factory.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
pub struct QueueId(u64);

/// One complete synthetic archive stored at an explicit file range.
/// The tag is opaque to the scheduler and is returned with completion.
pub struct ArchiveRequest {
    pub file: Arc<AssetFile>,
    pub offset: u64,
    pub encoded_len: usize,
    pub tag: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueInfo {
    pub priority: Priority,
    pub capacity: usize,
    pub staged: usize,
    pub submitted: usize,
}

/// Control-operation refusal. A refused enqueue or submission changes no
/// queue entries, byte accounting, or request-error history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueError {
    InvalidCapacity,
    QueueLimit,
    UnknownQueue,
    QueueFull,
    ByteBudget,
    InvalidRange(AssetReadError),
    QueueBusy,
    SequenceOverflow,
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCapacity => f.write_str("invalid archive queue capacity"),
            Self::QueueLimit => f.write_str("archive queue count limit reached"),
            Self::UnknownQueue => f.write_str("unknown archive queue"),
            Self::QueueFull => f.write_str("archive queue is full"),
            Self::ByteBudget => f.write_str("pending encoded archive limit reached"),
            Self::InvalidRange(error) => error.fmt(f),
            Self::QueueBusy => f.write_str("archive queue still contains work"),
            Self::SequenceOverflow => f.write_str("archive queue identifier or sequence exhausted"),
        }
    }
}

impl std::error::Error for QueueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidRange(error) => Some(error),
            _ => None,
        }
    }
}

/// Failure while processing a submitted request. There is no decoder fallback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestError {
    Read(AssetReadError),
    Decode(DecodeError),
    Native {
        operation: &'static str,
        detail: String,
    },
    GpuStatus {
        chunk: usize,
        status: u32,
    },
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::Decode(error) => error.fmt(f),
            Self::Native { operation, detail } => write!(f, "{operation}: {detail}"),
            Self::GpuStatus { chunk, status } => {
                write!(
                    f,
                    "unexpected Metal codec status {status} for chunk {chunk}"
                )
            }
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Decode(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailedRequest {
    pub tag: u64,
    pub error: RequestError,
}

/// Error count and first failed submitted request since the last retrieval.
/// The count saturates at `u64::MAX`; the earliest failure stays recorded.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ErrorRecord {
    pub failure_count: u64,
    pub first_failure: Option<FailedRequest>,
}

/// Read-only observation of whether a queue has unretrieved failures.
/// The factory is the only owner allowed to set or reset this event. A handle
/// retained after its queue closes keeps its last signal state and receives
/// no further updates.
pub struct ErrorEvent(StreamEvent);

impl ErrorEvent {
    pub fn is_set(&self) -> bool {
        self.0.is_set()
    }

    pub fn wait(&self, timeout: Duration) -> Result<bool, WaitError> {
        self.0.wait(timeout)
    }
}

/// Result of a single processing step. Successful payloads are owned by the
/// caller; failed requests expose no partial destination. A marker completes
/// even if an earlier request failed; error history is retrieved separately.
pub enum Completion<T> {
    Request {
        queue: QueueId,
        tag: u64,
        result: Result<T, RequestError>,
    },
    Fence {
        queue: QueueId,
        value: u64,
    },
    Event {
        queue: QueueId,
    },
}

enum Command {
    Request(ArchiveRequest),
    Signal { fence: Arc<StreamFence>, value: u64 },
    SetEvent(Arc<StreamEvent>),
}

struct Submitted {
    sequence: u64,
    command: Command,
}

struct Queue {
    priority: Priority,
    capacity: usize,
    staged: VecDeque<Command>,
    submitted: VecDeque<Submitted>,
    errors: ErrorRecord,
    error_event: Arc<ErrorEvent>,
}

impl Queue {
    fn new(priority: Priority, capacity: usize) -> Self {
        Self {
            priority,
            capacity,
            staged: VecDeque::with_capacity(capacity),
            submitted: VecDeque::with_capacity(capacity),
            errors: ErrorRecord::default(),
            error_event: Arc::new(ErrorEvent(StreamEvent::new(EventMode::ManualReset, false))),
        }
    }

    fn record_failure(&mut self, tag: u64, error: &RequestError) {
        self.errors.failure_count = self.errors.failure_count.saturating_add(1);
        if self.errors.first_failure.is_none() {
            self.errors.first_failure = Some(FailedRequest {
                tag,
                error: error.clone(),
            });
        }
        self.error_event.0.set();
    }
}

/// Owns the staged and submitted work. There is one scheduler owner, which
/// can pump from its own worker. Fence/event handles can be shared with waiter
/// threads independently. Dropping the factory releases all pending commands.
pub struct ArchiveQueueFactory {
    queues: BTreeMap<QueueId, Queue>,
    next_sequence: u64,
    pending_encoded_bytes: usize,
}

impl Default for ArchiveQueueFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveQueueFactory {
    pub fn new() -> Self {
        Self {
            queues: BTreeMap::new(),
            next_sequence: 0,
            pending_encoded_bytes: 0,
        }
    }

    pub fn create_queue(
        &mut self,
        priority: Priority,
        capacity: usize,
    ) -> Result<QueueId, QueueError> {
        if !(1..=MAX_QUEUE_CAPACITY).contains(&capacity) {
            return Err(QueueError::InvalidCapacity);
        }
        if self.queues.len() == MAX_QUEUES {
            return Err(QueueError::QueueLimit);
        }
        let id = QueueId(
            NEXT_QUEUE_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| QueueError::SequenceOverflow)?,
        );
        self.queues.insert(id, Queue::new(priority, capacity));
        Ok(id)
    }

    pub fn query_queue(&self, id: QueueId) -> Result<QueueInfo, QueueError> {
        let queue = self.queues.get(&id).ok_or(QueueError::UnknownQueue)?;
        Ok(QueueInfo {
            priority: queue.priority,
            capacity: queue.capacity,
            staged: queue.staged.len(),
            submitted: queue.submitted.len(),
        })
    }

    pub fn pending_encoded_bytes(&self) -> usize {
        self.pending_encoded_bytes
    }

    /// Release an idle queue, discarding any unretrieved error record.
    pub fn close_queue(&mut self, id: QueueId) -> Result<(), QueueError> {
        let queue = self.queues.get(&id).ok_or(QueueError::UnknownQueue)?;
        if !queue.staged.is_empty() || !queue.submitted.is_empty() {
            return Err(QueueError::QueueBusy);
        }
        self.queues.remove(&id);
        Ok(())
    }

    fn enqueue(&mut self, id: QueueId, command: Command) -> Result<(), QueueError> {
        let queue = self.queues.get_mut(&id).ok_or(QueueError::UnknownQueue)?;
        if queue.staged.len() + queue.submitted.len() == queue.capacity {
            return Err(QueueError::QueueFull);
        }
        let encoded_len = if let Command::Request(request) = &command {
            if request.encoded_len == 0 {
                return Err(QueueError::InvalidRange(AssetReadError::Range));
            }
            request
                .file
                .validate_range(request.offset, request.encoded_len)
                .map_err(QueueError::InvalidRange)?;
            request.encoded_len
        } else {
            0
        };
        let new_pending = self
            .pending_encoded_bytes
            .checked_add(encoded_len)
            .filter(|&bytes| bytes <= MAX_PENDING_ENCODED_BYTES)
            .ok_or(QueueError::ByteBudget)?;
        queue.staged.push_back(command);
        self.pending_encoded_bytes = new_pending;
        Ok(())
    }

    pub fn enqueue_request(
        &mut self,
        id: QueueId,
        request: ArchiveRequest,
    ) -> Result<(), QueueError> {
        self.enqueue(id, Command::Request(request))
    }

    pub fn enqueue_signal(
        &mut self,
        id: QueueId,
        fence: Arc<StreamFence>,
        value: u64,
    ) -> Result<(), QueueError> {
        self.enqueue(id, Command::Signal { fence, value })
    }

    pub fn enqueue_set_event(
        &mut self,
        id: QueueId,
        event: Arc<StreamEvent>,
    ) -> Result<(), QueueError> {
        self.enqueue(id, Command::SetEvent(event))
    }

    /// Publish every staged operation as one batch. Returns the number made
    /// submitted. Work is not executed until the scheduler owner pumps it.
    pub fn submit(&mut self, id: QueueId) -> Result<usize, QueueError> {
        let queue = self.queues.get_mut(&id).ok_or(QueueError::UnknownQueue)?;
        let count = queue.staged.len();
        let end = self
            .next_sequence
            .checked_add(count as u64)
            .ok_or(QueueError::SequenceOverflow)?;
        for (sequence, command) in (self.next_sequence..end).zip(queue.staged.drain(..)) {
            queue.submitted.push_back(Submitted { sequence, command });
        }
        self.next_sequence = end;
        Ok(count)
    }

    pub fn error_event(&self, id: QueueId) -> Result<Arc<ErrorEvent>, QueueError> {
        let queue = self.queues.get(&id).ok_or(QueueError::UnknownQueue)?;
        Ok(Arc::clone(&queue.error_event))
    }

    pub fn retrieve_error_record(&mut self, id: QueueId) -> Result<ErrorRecord, QueueError> {
        let queue = self.queues.get_mut(&id).ok_or(QueueError::UnknownQueue)?;
        let record = std::mem::take(&mut queue.errors);
        queue.error_event.0.reset();
        Ok(record)
    }

    /// Inspect the queue selected by the next processing step. An adapter
    /// can use its own destination-mode metadata to choose the CPU, GPU or
    /// UMA processing entry point. The exclusive owner controls submission
    /// and processing, so the selection remains stable until it mutates work.
    pub fn next_ready_queue(&self) -> Option<QueueId> {
        self.queues
            .iter()
            .filter_map(|(&id, queue)| {
                queue
                    .submitted
                    .front()
                    .map(|front| (id, queue.priority, front.sequence))
            })
            .max_by_key(|&(_, priority, sequence)| (priority, Reverse(sequence)))
            .map(|(id, _, _)| id)
    }

    fn process_next_with<T>(
        &mut self,
        decode: impl FnOnce(&[u8]) -> Result<T, RequestError>,
    ) -> Option<Completion<T>> {
        let id = self.next_ready_queue()?;
        let command = self
            .queues
            .get_mut(&id)
            .expect("selected queue exists")
            .submitted
            .pop_front()
            .expect("selected submitted command exists")
            .command;
        match command {
            Command::Request(request) => {
                self.pending_encoded_bytes -= request.encoded_len;
                let result = request
                    .file
                    .read_range(request.offset, request.encoded_len)
                    .map_err(RequestError::Read)
                    .and_then(|input| decode(&input));
                if let Err(error) = &result {
                    self.queues
                        .get_mut(&id)
                        .expect("processing queue exists")
                        .record_failure(request.tag, error);
                }
                Some(Completion::Request {
                    queue: id,
                    tag: request.tag,
                    result,
                })
            }
            Command::Signal { fence, value } => {
                fence.signal(value);
                Some(Completion::Fence { queue: id, value })
            }
            Command::SetEvent(event) => {
                event.set();
                Some(Completion::Event { queue: id })
            }
        }
    }

    /// Complete the next submitted command using native CPU archive decoding.
    pub fn process_next_cpu(&mut self) -> Option<Completion<Vec<u8>>> {
        self.process_next_with(|input| decode_archive(input).map_err(RequestError::Decode))
    }

    /// Complete the next command with actual Metal Compute decompression.
    #[cfg(feature = "metal-codecs")]
    pub fn process_next_gpu(
        &mut self,
        compute: &xenora_metal::NativeCompute,
    ) -> Option<Completion<Vec<u8>>> {
        use crate::gpu_decode::{GpuDecodeError, decode_archive_on_gpu};
        self.process_next_with(|input| {
            decode_archive_on_gpu(compute, input).map_err(|error| match error {
                GpuDecodeError::Archive(error) => RequestError::Decode(error),
                GpuDecodeError::Metal(error) => RequestError::Native {
                    operation: error.operation,
                    detail: error.detail,
                },
                GpuDecodeError::InvalidStatus { chunk, status } => {
                    RequestError::GpuStatus { chunk, status }
                }
            })
        })
    }

    /// Complete the next command into an owned native UMA buffer.
    #[cfg(feature = "metal-staging")]
    pub fn process_next_uma(
        &mut self,
        compute: &xenora_metal::NativeCompute,
    ) -> Option<Completion<xenora_metal::UmaSharedBuffer>> {
        use crate::staging::{StagingError, decode_archive_to_uma};
        self.process_next_with(|input| {
            decode_archive_to_uma(compute, input).map_err(|error| match error {
                StagingError::Archive(error) => RequestError::Decode(error),
                StagingError::Metal(error) => RequestError::Native {
                    operation: error.operation,
                    detail: error.detail,
                },
            })
        })
    }
}
