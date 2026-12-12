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

const MAX_FILE_WORKERS: usize = 4;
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
            Err(std::env::VarError::NotPresent) => Self::Inline,
            Err(_) => Self::Invalid,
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

#[derive(Default)]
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
            reserve_input(&mut self.scratch, self.input)?;
            io.input_growths = u64::from(self.scratch.capacity() > previous_capacity);
            let start = Instant::now();
            let result = self
                .source
                .read_at(self.offset, &mut self.scratch)
                .map_err(|_| ());
            io.read_time = start.elapsed();
            result?;
            io.read_bytes = self.input as u64;
            if !self.zlib && self.bcpack == 0 {
                return Ok(FileData::Plain);
            }
            let start = Instant::now();
            let result = decode_transfer_bytes(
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

    fn submit(&self, transfer: &Transfer, scratch: Vec<u8>) -> Result<(), ()> {
        let Source::File(source, offset) = &transfer.source else {
            return Err(());
        };
        self.jobs
            .as_ref()
            .ok_or(())?
            .send(FileJob {
                source: Arc::clone(source),
                offset: *offset,
                input: transfer.input,
                output: transfer.output,
                zlib: transfer.zlib,
                bcpack: transfer.bcpack,
                intermediate: transfer.intermediate,
                scratch,
            })
            .map_err(|_| ())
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
        (0..count)
            .map(FileWorker::start)
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }

    fn read_batch(
        &self,
        transfers: &[Transfer],
        inputs: &mut [Vec<u8>; MAX_FILE_WORKERS],
    ) -> [Result<FileResult, ()>; MAX_FILE_WORKERS] {
        debug_assert!(transfers.len() <= self.0.len());
        // Start the whole group before waiting for any individual result.
        // Receives are ordered by request, independent of host scheduling.
        let mut admitted = [false; MAX_FILE_WORKERS];
        for (index, (worker, transfer)) in self.0.iter().zip(transfers).enumerate() {
            let input = std::mem::take(&mut inputs[index]);
            admitted[index] = worker.submit(transfer, input).is_ok();
        }
        std::array::from_fn(|index| {
            if !admitted[index] {
                return Err(());
            }
            self.0[index].results.recv().map_err(|_| ())
        })
    }
}

fn reserve_input(input: &mut Vec<u8>, size: usize) -> Result<(), ()> {
    input
        .try_reserve_exact(size.saturating_sub(input.len()))
        .map_err(|_| ())?;
    input.resize(size, 0);
    Ok(())
}
