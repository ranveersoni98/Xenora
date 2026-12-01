// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded native Metal I/O roundtrip for original, caller-supplied asset bytes.
//!
//! Metal's compressor writes its own chunked file format. This is separate
//! from decoding arbitrary RFC 1950/1951 streams or raw LZ4 blocks. The native
//! command queue reads that file into a shared Metal buffer and signals a
//! shared event after all loads. This optional path requires macOS 14 or later
//! and queries native device capabilities at runtime. Metal does not identify
//! the hardware unit executing decompression through this API. No guest file
//! paths or console ABI are used.

use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use objc2::{rc::autoreleasepool, runtime::ProtocolObject, sel};
use objc2_foundation::{NSObjectProtocol, NSURL};
use objc2_metal::{
    MTLBuffer, MTLCreateSystemDefaultDevice, MTLDevice, MTLIOCommandBuffer, MTLIOCommandQueue,
    MTLIOCommandQueueDescriptor, MTLIOCommandQueueType, MTLIOCompressionContextAppendData,
    MTLIOCompressionContextDefaultChunkSize, MTLIOCompressionMethod, MTLIOCompressionStatus,
    MTLIOCreateCompressionContext, MTLIOFlushAndDestroyCompressionContext, MTLIOPriority,
    MTLIOStatus, MTLResourceOptions, MTLSharedEvent,
};

use crate::signal::{EventMode, StreamEvent};

pub const MAX_METAL_IO_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_METAL_IO_REQUESTS: usize = 16;
const MAX_PACK_BYTES: u64 = 16 * 1024 * 1024;
const MAX_COMMANDS: usize = 256;
const COMPLETION_LIMIT: Duration = Duration::from_secs(10);
static ACTIVE_REQUESTS: AtomicUsize = AtomicUsize::new(0);
static NEXT_ARTIFACT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetalIoCodec {
    Zlib,
    Lz4,
}

impl MetalIoCodec {
    fn native(self) -> MTLIOCompressionMethod {
        match self {
            Self::Zlib => MTLIOCompressionMethod::Zlib,
            Self::Lz4 => MTLIOCompressionMethod::LZ4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetalIoPriority {
    High,
    Normal,
    Low,
}

impl MetalIoPriority {
    fn native(self) -> MTLIOPriority {
        match self {
            Self::High => MTLIOPriority::High,
            Self::Normal => MTLIOPriority::Normal,
            Self::Low => MTLIOPriority::Low,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum MetalIoError {
    InvalidSize,
    Busy,
    Unsupported(&'static str),
    Io(String),
    Compression(String),
    Metal(String),
    Timeout,
}

impl std::fmt::Display for MetalIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSize => write!(f, "invalid asset size"),
            Self::Busy => write!(f, "native Metal I/O request limit reached"),
            Self::Unsupported(reason) => write!(f, "Metal I/O unavailable: {reason}"),
            Self::Io(detail) => write!(f, "asset file: {detail}"),
            Self::Compression(detail) => write!(f, "Metal file compression: {detail}"),
            Self::Metal(detail) => write!(f, "Metal I/O: {detail}"),
            Self::Timeout => write!(f, "Metal I/O completion timed out"),
        }
    }
}

impl std::error::Error for MetalIoError {}

/// Readback after successful native I/O and shared-event completion.
#[derive(Debug)]
pub struct MetalIoReadback {
    pub bytes: Vec<u8>,
    pub compressed_bytes: u64,
    pub chunk_bytes: usize,
    pub commands: usize,
    pub event_value: u64,
}

// Keep an admission slot until native work reaches its completion handler,
// including after a timed-out caller requests cancellation.
struct RequestSlot;

impl RequestSlot {
    fn acquire() -> Result<Self, MetalIoError> {
        ACTIVE_REQUESTS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < MAX_METAL_IO_REQUESTS).then_some(active + 1)
            })
            .map_err(|_| MetalIoError::Busy)?;
        Ok(Self)
    }
}

impl Drop for RequestSlot {
    fn drop(&mut self) {
        ACTIVE_REQUESTS.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ArtifactDirectory(PathBuf);

impl ArtifactDirectory {
    fn create() -> Result<Self, MetalIoError> {
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        for _ in 0..32 {
            let id = NEXT_ARTIFACT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("xenora-metal-io-{}-{id}", std::process::id()));
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(MetalIoError::Io(error.to_string())),
            }
        }
        Err(MetalIoError::Io(
            "could not create a private temporary directory".into(),
        ))
    }
}

impl Drop for ArtifactDirectory {
    fn drop(&mut self) {
        // This directory was created exclusively for this invocation and has
        // exactly one intended file. Cleanup errors cannot change an I/O result.
        let _ = fs::remove_file(self.0.join("asset.pack"));
        let _ = fs::remove_dir(&self.0);
    }
}

fn write_compressed(
    path: &Path,
    payload: &[u8],
    codec: MetalIoCodec,
    chunk_bytes: usize,
) -> Result<u64, MetalIoError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|error| MetalIoError::Io(error.to_string()))?;
    let path_ptr = NonNull::new(c_path.as_ptr().cast_mut()).expect("CString pointer is non-null");
    // SAFETY: The path is NUL-terminated and retained for the call; the codec
    // is one of Metal's documented choices, and chunk_bytes uses its default.
    let context = unsafe { MTLIOCreateCompressionContext(path_ptr, codec.native(), chunk_bytes) };
    if context.is_null() {
        return Err(MetalIoError::Compression("could not create context".into()));
    }
    for chunk in payload.chunks(chunk_bytes) {
        let data = NonNull::from(chunk).cast::<u8>().cast();
        // SAFETY: Each populated chunk is valid for exactly chunk.len() bytes;
        // the context is live and only operated on by this invocation.
        unsafe { MTLIOCompressionContextAppendData(context, data, chunk.len()) };
    }
    // SAFETY: The context is live and is destroyed exactly once here.
    let status = unsafe { MTLIOFlushAndDestroyCompressionContext(context) };
    if status != MTLIOCompressionStatus::Complete {
        return Err(MetalIoError::Compression(format!("status {status:?}")));
    }
    let bytes = fs::metadata(path)
        .map_err(|error| MetalIoError::Io(error.to_string()))?
        .len();
    if bytes == 0 || bytes > MAX_PACK_BYTES {
        return Err(MetalIoError::Compression("pack size outside budget".into()));
    }
    Ok(bytes)
}

/// Produce a native compressed Metal file and load it through Metal I/O.
///
/// Payloads are bounded to 8 MiB. The native command buffer contains one
/// load per chunk, then a barrier and a shared-event signal. The result is
/// exposed only after Metal reports completion and the event is signaled.
/// Runtime unavailability and command failures are returned explicitly. The
/// ten-second limit bounds the completion-handler wait. At most 16 native
/// requests may be active, including requests still pending cancellation.
/// Native compression and resource-creation calls are synchronous.
pub fn roundtrip_compressed(
    payload: &[u8],
    codec: MetalIoCodec,
    priority: MetalIoPriority,
) -> Result<MetalIoReadback, MetalIoError> {
    if payload.is_empty() || payload.len() > MAX_METAL_IO_BYTES {
        return Err(MetalIoError::InvalidSize);
    }
    let slot = RequestSlot::acquire()?;
    autoreleasepool(|_| {
        let device =
            MTLCreateSystemDefaultDevice().ok_or(MetalIoError::Unsupported("no device"))?;
        if !device.hasUnifiedMemory() {
            return Err(MetalIoError::Unsupported("shared unified memory required"));
        }
        if !device.respondsToSelector(sel!(newIOCommandQueueWithDescriptor:error:))
            || !device.respondsToSelector(sel!(newIOFileHandleWithURL:compressionMethod:error:))
            || !device.respondsToSelector(sel!(newSharedEvent))
        {
            return Err(MetalIoError::Unsupported(
                "required device selectors missing",
            ));
        }
        // The native compression API is available on the OS versions that
        // expose the Metal I/O queue API checked above.
        let chunk_bytes = MTLIOCompressionContextDefaultChunkSize();
        if chunk_bytes == 0 || chunk_bytes > MAX_METAL_IO_BYTES {
            return Err(MetalIoError::Unsupported("invalid native chunk size"));
        }
        let commands = payload.len().div_ceil(chunk_bytes);
        if commands > MAX_COMMANDS {
            return Err(MetalIoError::Unsupported(
                "native chunk size exceeds command budget",
            ));
        }

        let descriptor = MTLIOCommandQueueDescriptor::new();
        descriptor.setPriority(priority.native());
        descriptor.setType(MTLIOCommandQueueType::Serial);
        let queue = device
            .newIOCommandQueueWithDescriptor_error(&descriptor)
            .map_err(|error| MetalIoError::Metal(error.to_string()))?;
        let event = device
            .newSharedEvent()
            .ok_or(MetalIoError::Unsupported("shared event allocation"))?;
        let destination = device
            .newBufferWithLength_options(payload.len(), MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| MetalIoError::Metal("could not allocate destination".into()))?;

        let artifact = ArtifactDirectory::create()?;
        let path = artifact.0.join("asset.pack");
        let compressed_bytes = write_compressed(&path, payload, codec, chunk_bytes)?;
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|error| MetalIoError::Io(error.to_string()))?;
        let path_ptr =
            NonNull::new(c_path.as_ptr().cast_mut()).expect("CString pointer is non-null");
        // SAFETY: The path is a valid NUL-terminated pathname, retained until
        // the NSURL is constructed. The file was created above.
        let url = unsafe {
            NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
                path_ptr, false, None,
            )
        };
        let source = device
            .newIOFileHandleWithURL_compressionMethod_error(&url, codec.native())
            .map_err(|error| MetalIoError::Metal(error.to_string()))?;
        let command = queue.commandBuffer();
        for offset in (0..payload.len()).step_by(chunk_bytes) {
            let count = chunk_bytes.min(payload.len() - offset);
            // SAFETY: The source file has the exact decoded range encoded by
            // our compressor. The same checked non-overlapping range is fully
            // inside destination. The ordinary commandBuffer retains resources
            // referenced by its commands until completion.
            unsafe {
                command.loadBuffer_offset_size_sourceHandle_sourceHandleOffset(
                    &destination,
                    offset,
                    count,
                    &source,
                    offset,
                );
            }
        }
        command.addBarrier();
        command.signalEvent_value(&event, 1);
        // A pending native command can outlive the bounded caller wait. Move
        // the private artifact into the completion block, so even a timed-out
        // call followed by unsuccessful cancellation keeps its source file
        // live until Metal actually completes the command. The block captures
        // only thread-safe state, and can be invoked on a Metal worker thread.
        let pending_resources = Mutex::new(Some((artifact, slot)));
        let finished = Arc::new(StreamEvent::new(EventMode::ManualReset, false));
        let completion_event = Arc::clone(&finished);
        let completion = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLIOCommandBuffer>>| {
            let resources = pending_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(resources);
            completion_event.set();
        });
        // SAFETY: The block has the exact MTLIOCommandBufferHandler signature,
        // owned 'static state protected by a mutex, and can be called on any
        // thread. Metal retains the block as a completion handler.
        unsafe { command.addCompletedHandler(RcBlock::as_ptr(&completion)) };
        command.commit();
        if !finished
            .wait(COMPLETION_LIMIT)
            .map_err(|error| MetalIoError::Metal(error.to_string()))?
        {
            command.tryCancel();
            // The completion block retains both the private source file and
            // its admission slot while asynchronous cancellation is pending.
            return Err(MetalIoError::Timeout);
        }
        let status = command.status();
        if status != MTLIOStatus::Complete {
            let detail = command
                .error()
                .map_or_else(|| format!("status {status:?}"), |error| error.to_string());
            return Err(MetalIoError::Metal(detail));
        }
        let event_value = event.signaledValue();
        if event_value != 1 {
            return Err(MetalIoError::Metal(format!(
                "unexpected event value {event_value}"
            )));
        }
        // SAFETY: The shared buffer has payload.len() allocated bytes, no
        // other writers, and the native command has reached Complete; the
        // barrier/event orders all writes before this readback. Copy out the
        // bytes so no native buffer lifetime escapes.
        let bytes = unsafe {
            std::slice::from_raw_parts(destination.contents().cast::<u8>().as_ptr(), payload.len())
        }
        .to_vec();
        Ok(MetalIoReadback {
            bytes,
            compressed_bytes,
            chunk_bytes,
            commands,
            event_value,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_slots_are_bounded_and_reusable() {
        let mut slots: Vec<_> = (0..MAX_METAL_IO_REQUESTS)
            .map(|_| RequestSlot::acquire().expect("available native I/O slot"))
            .collect();
        assert!(matches!(RequestSlot::acquire(), Err(MetalIoError::Busy)));
        drop(slots.pop());
        slots.push(RequestSlot::acquire().expect("released native I/O slot"));
        assert!(matches!(RequestSlot::acquire(), Err(MetalIoError::Busy)));
        drop(slots);
        assert_eq!(ACTIVE_REQUESTS.load(Ordering::Relaxed), 0);
    }
}
