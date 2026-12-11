// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic guest COM surface for the public Windows DirectStorage
//! subset.
//!
//! The binary layouts, interface identifiers, vtable order, HRESULT values and
//! field widths below are taken from the MIT-licensed public
//! `dstorage.h`/`dstorageerr.h` headers shipped with Microsoft DirectStorage
//! and from the public Microsoft Learn pages for `IDStorageFactory`,
//! `IDStorageQueue`, `IDStorageFile` and `IDStorageStatusArray`.
//!
//! Only memory destinations fed by memory or synthetic-VFS file sources are
//! accepted. Completion is deterministic at `Submit`: the caller-driven host
//! model in `xenora-streaming` decodes each request on the CPU, and this
//! module copies the result into guest memory or a live resource, completes
//! status entries and signals guest event objects. Destinations may be live
//! COM `ID3D12Resource` objects or legacy `xenora_graphics.dll` handles; a
//! value known to the D3D12 COM registry is never reinterpreted as an opaque
//! graphics handle. No Xbox `IDStorage*X`
//! interface or vtable is invented; `xcrdapi.dll!DStorageGetFactory` remains a
//! bounded `E_NOTIMPL` stub.
//!
//! The public Windows header has no `IDStorageFactory::CreateErrorEvent`.
//! The error event belongs to the queue (`IDStorageQueue::GetErrorEvent`), and
//! that is the surface implemented here.
//!
//! Compression formats ZLIB and LZ4 are not Windows DirectStorage built-ins.
//! Xenora exposes them only through the documented application-defined custom
//! range (`DSTORAGE_CUSTOM_COMPRESSION_0 + 1` onward) so a synthetic witness
//! can exercise the existing bounded decoders. They are not claimed to be
//! interoperable with the Windows runtime.

use super::ServicesState;
use super::events::{self, GuestEvent};
use super::files::{self, GuestFileError};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use xenora_streaming::asset_file::AssetReadError;
use xenora_streaming::dstorage::{
    Compression, MAX_STATUS_ARRAY_CAPACITY, MAX_STORAGE_OUTPUT_BYTES, MAX_STORAGE_QUEUE_CAPACITY,
    SourceType, StorageCompletion, StorageError, StorageFactory, StorageFailure, StorageFile,
    StorageQueueDesc, StorageQueueId, StorageRequest,
};
use xenora_streaming::queue::Priority;

const PUBLIC: &str = "dstorage.dll";
const CORE: &str = "dstoragecore.dll";
const INTERNAL: &str = "xenora_dstorage_internal.dll";
const XCRDAPI: &str = "xcrdapi.dll";

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_OUTOFMEMORY: u64 = 0x8007_000e;
const E_FAIL: u64 = 0x8000_4005;
const E_PENDING: u64 = 0x8000_000a;
const HR_FILE_NOT_FOUND: u64 = 0x8007_0002;
const E_DSTORAGE_INVALID_QUEUE_CAPACITY: u64 = 0x8924_0003;
const E_DSTORAGE_END_OF_FILE: u64 = 0x8924_0007;
const E_DSTORAGE_REQUEST_TOO_LARGE: u64 = 0x8924_0008;
const E_DSTORAGE_ACCESS_VIOLATION: u64 = 0x8924_0009;
const E_DSTORAGE_FILE_NOT_OPEN: u64 = 0x8924_000b;
const E_DSTORAGE_INVALID_DESTINATION_SIZE: u64 = 0x8924_000f;
const E_DSTORAGE_QUEUE_CLOSED: u64 = 0x8924_0010;
const E_DSTORAGE_TOO_MANY_QUEUES: u64 = 0x8924_0012;
const E_DSTORAGE_INVALID_QUEUE_PRIORITY: u64 = 0x8924_0013;
const E_DSTORAGE_INDEX_BOUND: u64 = 0x8924_0015;
const E_DSTORAGE_INVALID_FILE_OFFSET: u64 = 0x8924_001a;
const E_DSTORAGE_INVALID_SOURCE_TYPE: u64 = 0x8924_001b;
const E_DSTORAGE_STAGING_BUFFER_LOCKED: u64 = 0x8924_001f;
const E_DSTORAGE_INVALID_STAGING_BUFFER_SIZE: u64 = 0x8924_0020;
const E_DSTORAGE_STAGING_BUFFER_TOO_SMALL: u64 = 0x8924_0021;
const E_DSTORAGE_INVALID_STATUS_ARRAY: u64 = 0x8924_0023;
const E_DSTORAGE_DECOMPRESSION_ERROR: u64 = 0x8924_0030;

const COMPRESSION_NONE: u8 = 0;
const COMPRESSION_GDEFLATE: u8 = 1;
const COMPRESSION_ZSTD: u8 = 2;
/// `DSTORAGE_CUSTOM_COMPRESSION_0 + 1`, the first additional
/// application-defined format slot in the public header.
const XENORA_COMPRESSION_ZLIB: u8 = 0x81;
/// `DSTORAGE_CUSTOM_COMPRESSION_0 + 2`.
const XENORA_COMPRESSION_LZ4_BLOCK: u8 = 0x82;
/// `DSTORAGE_CUSTOM_COMPRESSION_0 + 3`.
const XENORA_COMPRESSION_LZ4_FRAME: u8 = 0x83;

const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_FACTORY: [u8; 16] = [
    0x0c, 0xea, 0x24, 0x69, 0xcd, 0xc3, 0x26, 0x48, 0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1,
];
const IID_QUEUE: [u8; 16] = [
    0x3f, 0xd8, 0xdb, 0xcf, 0x06, 0x9e, 0xda, 0x4f, 0x8e, 0xa5, 0x69, 0x04, 0x21, 0x37, 0xf4, 0x9b,
];
const IID_QUEUE1: [u8; 16] = [
    0x2c, 0x48, 0x2f, 0xdd, 0xff, 0x5e, 0xe8, 0x41, 0x9c, 0x9e, 0xd2, 0x37, 0x4b, 0x27, 0x81, 0x28,
];
const IID_FILE: [u8; 16] = [
    0x7b, 0x5e, 0xe9, 0x5d, 0x5a, 0x95, 0x68, 0x48, 0xa7, 0x3c, 0x24, 0x3b, 0x29, 0xf4, 0xb8, 0xda,
];
const IID_STATUS: [u8; 16] = [
    0x87, 0x75, 0x39, 0x82, 0xd5, 0x7c, 0x3b, 0x45, 0xa0, 0x2e, 0x31, 0x37, 0x9b, 0xd6, 0x46, 0x56,
];

const DSTORAGE_QUEUE_DESC_BYTES: usize = 32;
const DSTORAGE_REQUEST_BYTES: usize = 120;
const DSTORAGE_QUEUE_INFO_BYTES: usize = 40;
const DSTORAGE_ERROR_RECORD_BYTES: usize = 720;
const BY_HANDLE_FILE_INFORMATION_BYTES: usize = 52;
const DSTORAGE_CONFIGURATION_BYTES: usize = 28;
const DSTORAGE_REQUEST_MAX_NAME: usize = 64;
const MAX_OBJECTS: usize = 1024;
const MAX_QUEUE_NAME: usize = 256;
const MAX_STATUS_NAME: usize = 256;
const MIN_QUEUE_CAPACITY: u16 = 0x80;
const MAX_CONFIGURATION_THREADS: u32 = 64;
const WIDE_FILENAME_UNITS: usize = 260;

const COMMAND_REQUEST: i32 = 0;
const COMMAND_STATUS: i32 = 1;
const COMMAND_SIGNAL: i32 = 2;
const COMMAND_EVENT: i32 = 3;

const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const VOLUME_SERIAL: u32 = 0x5845_4e4f;

#[derive(Clone, Copy, Default)]
struct ComTrampolines {
    factory: [u64; 8],
    file: [u64; 5],
    status: [u64; 5],
    queue: [u64; 13],
}

pub(crate) struct DStorage {
    heap: Option<u64>,
    factory_object: Option<u64>,
    host_factory: StorageFactory,
    trampolines: Option<ComTrampolines>,
    objects: BTreeMap<u64, Object>,
    next_file_index: u64,
    staging_size: usize,
}

impl Default for DStorage {
    fn default() -> Self {
        Self {
            heap: None,
            factory_object: None,
            host_factory: StorageFactory::new(),
            trampolines: None,
            objects: BTreeMap::new(),
            next_file_index: 1,
            staging_size: xenora_streaming::dstorage::DEFAULT_STAGING_BUFFER_SIZE,
        }
    }
}

struct FactoryObject {
    refs: u32,
    released: bool,
    debug_flags: u32,
}

struct FileObject {
    refs: u32,
    released: bool,
    file: StorageFile,
    path: String,
    size: u64,
    times: [u64; 3],
    index: u64,
    closed: bool,
}

#[derive(Clone, Copy)]
enum StatusEntry {
    NeverUsed,
    Pending,
    Complete(u64),
}

struct StatusObject {
    refs: u32,
    released: bool,
    entries: Vec<StatusEntry>,
}

struct QueueObject {
    refs: u32,
    released: bool,
    id: StorageQueueId,
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: u64,
    closed: bool,
    error_event: u64,
    errors: GuestErrorRecord,
    failure_since_status: Option<u64>,
    mirror: VecDeque<GuestCommand>,
}

enum Object {
    Factory(FactoryObject),
    File(FileObject),
    Status(StatusObject),
    Queue(Box<QueueObject>),
}

#[derive(Default)]
struct GuestErrorRecord {
    failure_count: u32,
    first: Option<GuestFailure>,
}

struct GuestFailure {
    hresult: u64,
    command: i32,
    parameters: FailureParameters,
}

enum FailureParameters {
    Request {
        raw: [u8; DSTORAGE_REQUEST_BYTES],
        filename: Option<String>,
        name: Option<String>,
    },
    Status {
        array: u64,
        index: u32,
    },
    Signal {
        fence: u64,
        value: u64,
    },
    Event {
        handle: u64,
    },
}

enum GuestCommand {
    Request(Box<RequestMeta>),
    Status { address: u64, index: usize },
    Event(GuestEvent),
    Signal { fence: u64, value: u64 },
}

/// Where one decoded request payload lands. Memory destinations are guest
/// addresses; resource destinations carry the opaque `xenora_graphics.dll`
/// handle value exactly as the guest received it. Xenora models no
/// `ID3D12Resource` COM objects, so the documented `Resource` field of the
/// public destination structs transports that handle value instead.
#[derive(Clone)]
enum GuestDestination {
    Memory {
        address: u64,
        size: usize,
    },
    Buffer {
        resource: u64,
        offset: u64,
        size: usize,
    },
    TextureRegion {
        resource: u64,
        subresource: u32,
        region: [u32; 6],
        size: usize,
    },
    MultipleSubresources {
        resource: u64,
        first_subresource: u32,
        size: usize,
    },
}

impl GuestDestination {
    fn size(&self) -> usize {
        match self {
            Self::Memory { size, .. }
            | Self::Buffer { size, .. }
            | Self::TextureRegion { size, .. }
            | Self::MultipleSubresources { size, .. } => *size,
        }
    }
}

struct RequestMeta {
    raw: [u8; DSTORAGE_REQUEST_BYTES],
    destination: GuestDestination,
    tag: u64,
    filename: Option<String>,
    name: Option<String>,
}

struct EnqueueReject {
    hresult: u64,
    raw: Option<[u8; DSTORAGE_REQUEST_BYTES]>,
    filename: Option<String>,
    name: Option<String>,
}

impl EnqueueReject {
    const fn plain(hresult: u64) -> Self {
        Self {
            hresult,
            raw: None,
            filename: None,
            name: None,
        }
    }
}

impl Object {
    fn released(&self) -> bool {
        match self {
            Self::Factory(object) => object.released,
            Self::File(object) => object.released,
            Self::Status(object) => object.released,
            Self::Queue(object) => object.released,
        }
    }

    fn refs(&self) -> u32 {
        match self {
            Self::Factory(object) => object.refs,
            Self::File(object) => object.refs,
            Self::Status(object) => object.refs,
            Self::Queue(object) => object.refs,
        }
    }

    fn refs_mut(&mut self) -> &mut u32 {
        match self {
            Self::Factory(object) => &mut object.refs,
            Self::File(object) => &mut object.refs,
            Self::Status(object) => &mut object.refs,
            Self::Queue(object) => &mut object.refs,
        }
    }

    fn set_released(&mut self) {
        match self {
            Self::Factory(object) => object.released = true,
            Self::File(object) => object.released = true,
            Self::Status(object) => object.released = true,
            Self::Queue(object) => object.released = true,
        }
    }

    /// Add one reference. A zero reference count is the released tombstone and
    /// cannot be revived by `AddRef`; only `DStorageGetFactory` revives the
    /// static factory object.
    fn addref(&mut self) -> bool {
        if self.released() || self.refs() == 0 || self.refs() == u32::MAX {
            return false;
        }
        *self.refs_mut() += 1;
        true
    }

    fn release(&mut self) -> u32 {
        if self.released() || self.refs() == 0 {
            return 0;
        }
        let refs = self.refs_mut();
        *refs -= 1;
        let remaining = *refs;
        if remaining == 0 {
            self.set_released();
        }
        remaining
    }
}

fn fault_free_read(memory: &GuestMemory, address: u64, bytes: &mut [u8]) -> Option<()> {
    memory.read_bytes(address, bytes).ok()
}

fn fault_free_write(memory: &mut GuestMemory, address: u64, bytes: &[u8]) -> Option<()> {
    memory.write_bytes(address, bytes).ok()
}

fn read_guid(memory: &GuestMemory, address: u64) -> Option<[u8; 16]> {
    if address == 0 {
        return None;
    }
    let mut guid = [0u8; 16];
    fault_free_read(memory, address, &mut guid)?;
    Some(guid)
}

fn write_output(memory: &mut GuestMemory, address: u64, value: u64) -> bool {
    address != 0 && memory.write_u64(address, value).is_ok()
}

fn read_bounded_ascii(
    memory: &GuestMemory,
    address: u64,
    maximum: usize,
) -> Result<Option<String>, ()> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    for index in 0..=maximum {
        let at = address.checked_add(index as u64).ok_or(())?;
        let byte = memory.read_u8(at).map_err(|_| ())?;
        if byte == 0 {
            return Ok(Some(String::from_utf8(bytes).map_err(|_| ())?));
        }
        if index == maximum {
            return Err(());
        }
        bytes.push(byte);
    }
    Err(())
}

fn write_wide_filename(target: &mut [u8], path: Option<&str>) {
    let Some(path) = path else {
        return;
    };
    let mut at = 0usize;
    for unit in path.encode_utf16().take(WIDE_FILENAME_UNITS - 1) {
        let bytes = unit.to_le_bytes();
        if at + 2 > target.len() {
            break;
        }
        target[at..at + 2].copy_from_slice(&bytes);
        at += 2;
    }
}

fn write_request_name(target: &mut [u8], name: Option<&str>) {
    let Some(name) = name else {
        return;
    };
    let bytes = name.as_bytes();
    let len = bytes.len().min(target.len().saturating_sub(1));
    target[..len].copy_from_slice(&bytes[..len]);
}

fn compression_for(format: u8) -> Result<Compression, u64> {
    match format {
        COMPRESSION_NONE => Ok(Compression::None),
        COMPRESSION_GDEFLATE => Ok(Compression::GDeflate),
        COMPRESSION_ZSTD => Ok(Compression::Zstd),
        XENORA_COMPRESSION_ZLIB => Ok(Compression::Zlib),
        XENORA_COMPRESSION_LZ4_BLOCK => Ok(Compression::Lz4Block),
        XENORA_COMPRESSION_LZ4_FRAME => Ok(Compression::Lz4Frame),
        _ => Err(E_INVALIDARG),
    }
}

fn priority_for(value: i8) -> Option<Priority> {
    match value {
        -1 => Some(Priority::Low),
        0 => Some(Priority::Normal),
        1 => Some(Priority::High),
        2 => Some(Priority::Realtime),
        _ => None,
    }
}

fn storage_error(error: StorageError) -> u64 {
    match error {
        StorageError::InvalidCapacity => E_DSTORAGE_INVALID_QUEUE_CAPACITY,
        StorageError::QueueLimit => E_DSTORAGE_TOO_MANY_QUEUES,
        StorageError::UnknownQueue => E_INVALIDARG,
        // The public enqueue operation blocks on a full queue. Xenora refuses
        // instead of blocking and reports the bounded refusal through the
        // queue error record.
        StorageError::QueueFull => E_OUTOFMEMORY,
        StorageError::SourceTypeMismatch => E_DSTORAGE_INVALID_SOURCE_TYPE,
        StorageError::InvalidRequest(reason) => {
            if reason.contains("offset") {
                E_DSTORAGE_INVALID_FILE_OFFSET
            } else if reason.contains("destination") || reason.contains("sizes differ") {
                E_DSTORAGE_INVALID_DESTINATION_SIZE
            } else {
                E_DSTORAGE_REQUEST_TOO_LARGE
            }
        }
        StorageError::InvalidRange(_) => E_DSTORAGE_END_OF_FILE,
        StorageError::SourceByteBudget | StorageError::OutputByteBudget => {
            E_DSTORAGE_REQUEST_TOO_LARGE
        }
        StorageError::StatusLimit | StorageError::StatusBusy => E_DSTORAGE_INVALID_STATUS_ARRAY,
        StorageError::StatusIndex => E_DSTORAGE_INDEX_BOUND,
        StorageError::SequenceOverflow => E_OUTOFMEMORY,
    }
}

fn storage_failure(error: &StorageFailure) -> u64 {
    match error {
        StorageFailure::Read(_) => E_DSTORAGE_ACCESS_VIOLATION,
        StorageFailure::ZlibOrDeflate
        | StorageFailure::Lz4Block
        | StorageFailure::Lz4Frame(_)
        | StorageFailure::GDeflate(_)
        | StorageFailure::Zstd(_)
        | StorageFailure::SizeMismatch => E_DSTORAGE_DECOMPRESSION_ERROR,
        StorageFailure::Allocation => E_OUTOFMEMORY,
        // A panicked worker completes no reads; surface a generic failure
        // rather than pretending the queue data is coherent.
        StorageFailure::WorkerPanicked => E_FAIL,
    }
}

fn file_error(error: GuestFileError) -> u64 {
    match error {
        GuestFileError::InvalidPath => E_INVALIDARG,
        GuestFileError::NotFound => HR_FILE_NOT_FOUND,
        GuestFileError::Memory(MemoryError::UnmappedAddress(_)) => E_DSTORAGE_ACCESS_VIOLATION,
        GuestFileError::Memory(_) => E_POINTER,
    }
}

fn queue_address_for(d: &DStorage, id: StorageQueueId) -> Option<u64> {
    d.objects
        .iter()
        .find_map(|(&address, object)| match object {
            Object::Queue(queue) if !queue.released && queue.id == id => Some(address),
            _ => None,
        })
}

fn live_queue(d: &mut DStorage, address: u64) -> Result<&mut QueueObject, u64> {
    match d.objects.get_mut(&address) {
        Some(Object::Queue(queue)) if !queue.released && queue.refs > 0 => Ok(queue),
        _ => Err(E_INVALIDARG),
    }
}

fn live_file(d: &mut DStorage, address: u64) -> Result<&mut FileObject, u64> {
    match d.objects.get_mut(&address) {
        Some(Object::File(file)) if !file.released && file.refs > 0 => Ok(file),
        _ => Err(E_INVALIDARG),
    }
}

fn live_status(d: &mut DStorage, address: u64) -> Result<&mut StatusObject, u64> {
    match d.objects.get_mut(&address) {
        Some(Object::Status(status)) if !status.released && status.refs > 0 => Ok(status),
        _ => Err(E_INVALIDARG),
    }
}

fn queue_has_room(queue: &QueueObject) -> bool {
    queue.mirror.len() < usize::from(queue.capacity)
}

fn allocate_bytes(d: &mut DStorage, memory: &mut GuestMemory, bytes: &[u8]) -> Result<u64, u64> {
    let heap = match d.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let heap = memory.create_private_heap(0).ok_or(E_OUTOFMEMORY)?;
            d.heap = Some(heap);
            heap
        }
    };
    let address = memory
        .map_heap_allocation(heap, bytes.len())
        .map_err(|_| E_OUTOFMEMORY)?;
    memory
        .write_bytes(address, bytes)
        .map_err(|_| E_OUTOFMEMORY)?;
    Ok(address)
}

fn allocate_object(d: &mut DStorage, memory: &mut GuestMemory, vtable: &[u64]) -> Result<u64, u64> {
    if d.objects.len() >= MAX_OBJECTS {
        return Err(E_OUTOFMEMORY);
    }
    let heap = match d.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let heap = memory.create_private_heap(0).ok_or(E_OUTOFMEMORY)?;
            d.heap = Some(heap);
            heap
        }
    };
    let size = 8usize
        .checked_add(vtable.len().checked_mul(8).ok_or(E_OUTOFMEMORY)?)
        .ok_or(E_OUTOFMEMORY)?;
    let address = memory
        .map_heap_allocation(heap, size)
        .map_err(|_| E_OUTOFMEMORY)?;
    let mut bytes = vec![0u8; size];
    bytes[..8].copy_from_slice(&(address + 8).to_le_bytes());
    for (index, entry) in vtable.iter().enumerate() {
        let at = 8 + index * 8;
        bytes[at..at + 8].copy_from_slice(&entry.to_le_bytes());
    }
    memory
        .write_bytes(address, &bytes)
        .map_err(|_| E_OUTOFMEMORY)?;
    Ok(address)
}

fn query_interface(
    d: &mut DStorage,
    object_address: u64,
    riid_address: u64,
    ppv: u64,
    supported: &[[u8; 16]],
    memory: &mut GuestMemory,
) -> u64 {
    if ppv == 0 {
        return E_POINTER;
    }
    if !write_output(memory, ppv, 0) {
        return E_POINTER;
    }
    let Some(riid) = read_guid(memory, riid_address) else {
        return E_POINTER;
    };
    let Some(object) = d.objects.get_mut(&object_address) else {
        return E_INVALIDARG;
    };
    if object.released() || object.refs() == 0 {
        return E_INVALIDARG;
    }
    if !supported.contains(&riid) {
        return E_NOINTERFACE;
    }
    if !object.addref() {
        return E_OUTOFMEMORY;
    }
    if !write_output(memory, ppv, object_address) {
        object.release();
        return E_POINTER;
    }
    S_OK
}

fn object_addref(d: &mut DStorage, address: u64) -> u64 {
    let Some(object) = d.objects.get_mut(&address) else {
        return 0;
    };
    if !object.addref() {
        return 0;
    }
    u64::from(object.refs())
}

fn record_failure(
    d: &mut DStorage,
    state: &ServicesState,
    queue_address: u64,
    hresult: u64,
    command: i32,
    parameters: FailureParameters,
) {
    let handle = {
        let Ok(queue) = live_queue(d, queue_address) else {
            return;
        };
        queue.errors.failure_count = queue.errors.failure_count.saturating_add(1);
        if queue.errors.first.is_none() {
            queue.errors.first = Some(GuestFailure {
                hresult,
                command,
                parameters,
            });
        }
        queue.error_event
    };
    if let Ok(event) = events::resolve_event_handle(state, handle) {
        event.signal(&state.hooks);
    }
}

fn record_request_failure(
    d: &mut DStorage,
    state: &ServicesState,
    queue_address: u64,
    hresult: u64,
    raw: [u8; DSTORAGE_REQUEST_BYTES],
    filename: Option<String>,
    name: Option<String>,
) {
    record_failure(
        d,
        state,
        queue_address,
        hresult,
        COMMAND_REQUEST,
        FailureParameters::Request {
            raw,
            filename,
            name,
        },
    );
}

fn complete_status(d: &mut DStorage, address: u64, index: usize, hresult: u64) {
    let Some(Object::Status(status)) = d.objects.get_mut(&address) else {
        return;
    };
    if let Some(entry) = status.entries.get_mut(index) {
        *entry = StatusEntry::Complete(hresult);
    }
    if status.refs > 0 {
        status.refs -= 1;
        if status.refs == 0 {
            status.released = true;
        }
    }
}

fn d3d12_knows_object(state: &ServicesState, address: u64) -> bool {
    state
        .d3d12
        .lock()
        .map(|d3d12| d3d12.has_live_object(address))
        .unwrap_or(false)
}

fn process_markers(d: &mut DStorage, state: &ServicesState, queue_address: u64) {
    loop {
        let command = {
            let Ok(queue) = live_queue(d, queue_address) else {
                return;
            };
            match queue.mirror.front() {
                Some(GuestCommand::Status { .. })
                | Some(GuestCommand::Event(_))
                | Some(GuestCommand::Signal { .. }) => queue.mirror.pop_front(),
                _ => None,
            }
        };
        match command {
            Some(GuestCommand::Status { address, index }) => {
                let hresult = live_queue(d, queue_address)
                    .ok()
                    .and_then(|queue| queue.failure_since_status.take())
                    .unwrap_or(S_OK);
                complete_status(d, address, index, hresult);
            }
            Some(GuestCommand::Event(event)) => {
                event.signal(&state.hooks);
            }
            Some(GuestCommand::Signal { fence, value }) => {
                let signaled = if d3d12_knows_object(state, fence) {
                    state.d3d12.lock().map_err(|_| ()).and_then(|mut d3d12| {
                        d3d12
                            .signal_fence_object(state, fence, value)
                            .map_err(|_| ())
                    })
                } else {
                    state
                        .graphics
                        .lock()
                        .map_err(|_| ())
                        .and_then(|mut graphics| {
                            graphics
                                .signal_fence_direct(
                                    crate::graphics::GraphicsHandle::from_u64(fence),
                                    value,
                                )
                                .map_err(|_| ())
                        })
                };
                if signaled.is_err() {
                    record_failure(
                        d,
                        state,
                        queue_address,
                        E_INVALIDARG,
                        COMMAND_SIGNAL,
                        FailureParameters::Signal { fence, value },
                    );
                }
            }
            _ => return,
        }
    }
}

fn write_gpu_destination(
    state: &ServicesState,
    memory: &mut GuestMemory,
    write: impl FnOnce(
        &mut crate::graphics::GraphicsContext,
        &mut GuestMemory,
    ) -> Result<(), crate::graphics::GraphicsError>,
) -> u64 {
    use crate::graphics::GraphicsError;
    let mut graphics = match state.graphics.lock() {
        Ok(graphics) => graphics,
        Err(_) => return E_FAIL,
    };
    match write(&mut graphics, memory) {
        Ok(()) => S_OK,
        Err(GraphicsError::Memory(_)) => E_DSTORAGE_ACCESS_VIOLATION,
        Err(
            GraphicsError::InvalidResourceHandle
            | GraphicsError::CopyOutOfRange
            | GraphicsError::Unsupported(_)
            | GraphicsError::IndexOutOfRange,
        ) => E_INVALIDARG,
        Err(_) => E_FAIL,
    }
}

fn complete_request(
    d: &mut DStorage,
    state: &ServicesState,
    memory: &mut GuestMemory,
    queue_address: u64,
    result: Result<Vec<u8>, StorageFailure>,
) {
    let meta = {
        let Ok(queue) = live_queue(d, queue_address) else {
            return;
        };
        match queue.mirror.front() {
            Some(GuestCommand::Request(_)) => match queue.mirror.pop_front() {
                Some(GuestCommand::Request(meta)) => Some(*meta),
                _ => None,
            },
            _ => None,
        }
    };
    let Some(meta) = meta else {
        return;
    };
    let hresult = match result {
        Ok(bytes) => {
            if bytes.len() != meta.destination.size() {
                E_DSTORAGE_INVALID_DESTINATION_SIZE
            } else {
                match &meta.destination {
                    GuestDestination::Memory { address, .. } => {
                        if memory.write_bytes(*address, &bytes).is_err() {
                            E_DSTORAGE_ACCESS_VIOLATION
                        } else {
                            S_OK
                        }
                    }
                    GuestDestination::Buffer {
                        resource, offset, ..
                    } => {
                        if d3d12_knows_object(state, *resource) {
                            match state.d3d12.lock() {
                                Ok(mut d3d12) => {
                                    match d3d12.write_resource_buffer(*resource, *offset, &bytes) {
                                        Ok(()) => S_OK,
                                        Err(_) => E_INVALIDARG,
                                    }
                                }
                                Err(_) => E_FAIL,
                            }
                        } else {
                            write_gpu_destination(state, memory, |graphics, memory| {
                                graphics.write_buffer_data(
                                    crate::graphics::GraphicsHandle::from_u64(*resource),
                                    *offset,
                                    &bytes,
                                    memory,
                                )
                            })
                        }
                    }
                    GuestDestination::TextureRegion {
                        resource,
                        subresource,
                        region,
                        ..
                    } => {
                        if d3d12_knows_object(state, *resource) {
                            match state.d3d12.lock() {
                                Ok(mut d3d12) => match d3d12.write_texture_region(
                                    *resource,
                                    *subresource,
                                    *region,
                                    &bytes,
                                ) {
                                    Ok(()) => S_OK,
                                    Err(_) => E_INVALIDARG,
                                },
                                Err(_) => E_FAIL,
                            }
                        } else {
                            write_gpu_destination(state, memory, |graphics, memory| {
                                graphics.write_texture_region(
                                    crate::graphics::GraphicsHandle::from_u64(*resource),
                                    *subresource,
                                    *region,
                                    &bytes,
                                    memory,
                                )
                            })
                        }
                    }
                    GuestDestination::MultipleSubresources {
                        resource,
                        first_subresource,
                        ..
                    } => {
                        if d3d12_knows_object(state, *resource) {
                            match state.d3d12.lock() {
                                Ok(mut d3d12) => match d3d12.write_texture_subresources(
                                    *resource,
                                    *first_subresource,
                                    &bytes,
                                ) {
                                    Ok(()) => S_OK,
                                    Err(_) => E_INVALIDARG,
                                },
                                Err(_) => E_FAIL,
                            }
                        } else {
                            write_gpu_destination(state, memory, |graphics, memory| {
                                graphics.write_texture_subresources(
                                    crate::graphics::GraphicsHandle::from_u64(*resource),
                                    *first_subresource,
                                    &bytes,
                                    memory,
                                )
                            })
                        }
                    }
                }
            }
        }
        Err(error) => storage_failure(&error),
    };
    if hresult == S_OK {
        return;
    }
    if let Ok(queue) = live_queue(d, queue_address) {
        queue.failure_since_status.get_or_insert(hresult);
    }
    record_request_failure(
        d,
        state,
        queue_address,
        hresult,
        meta.raw,
        meta.filename,
        meta.name,
    );
}

fn submit_queue(
    d: &mut DStorage,
    state: &ServicesState,
    memory: &mut GuestMemory,
    queue_address: u64,
) -> u64 {
    let (id, closed) = match live_queue(d, queue_address) {
        Ok(queue) => (queue.id, queue.closed),
        Err(error) => return error,
    };
    if closed {
        return S_OK;
    }
    // Markers before the first request complete as soon as the queue is
    // submitted: they have no preceding request to wait for.
    process_markers(d, state, queue_address);
    if let Err(error) = d.host_factory.submit(id) {
        let hresult = storage_error(error);
        record_request_failure(
            d,
            state,
            queue_address,
            hresult,
            [0; DSTORAGE_REQUEST_BYTES],
            None,
            None,
        );
        return S_OK;
    }
    while let Some(completion) = d.host_factory.process_next() {
        if let StorageCompletion::Request { queue, result, .. } = completion
            && let Some(address) = queue_address_for(d, queue)
        {
            complete_request(d, state, memory, address, result);
            process_markers(d, state, address);
        }
    }
    process_markers(d, state, queue_address);
    S_OK
}

fn close_queue(d: &mut DStorage, queue_address: u64) {
    let (id, pending) = {
        let Ok(queue) = live_queue(d, queue_address) else {
            return;
        };
        if queue.closed {
            return;
        }
        queue.closed = true;
        (queue.id, queue.mirror.drain(..).collect::<Vec<_>>())
    };
    let _ = d.host_factory.close_queue(id);
    for command in pending {
        if let GuestCommand::Status { address, index } = command {
            complete_status(d, address, index, E_DSTORAGE_QUEUE_CLOSED);
        }
    }
}

fn release_queue(d: &mut DStorage, state: &ServicesState, queue_address: u64) {
    let Some(object) = d.objects.get_mut(&queue_address) else {
        return;
    };
    if object.released() {
        return;
    }
    let remaining = object.release();
    if remaining != 0 {
        return;
    }
    let (closed, id, mirror, error_event) = match object {
        Object::Queue(queue) => (
            queue.closed,
            queue.id,
            std::mem::take(&mut queue.mirror),
            queue.error_event,
        ),
        _ => return,
    };
    if !closed {
        let _ = d.host_factory.close_queue(id);
    }
    for command in mirror {
        if let GuestCommand::Status { address, index } = command {
            complete_status(d, address, index, E_DSTORAGE_QUEUE_CLOSED);
        }
    }
    if error_event != 0 {
        events::remove_runtime_handle(state, error_event);
    }
}

fn parse_request(
    d: &DStorage,
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
) -> Result<(StorageRequest, RequestMeta), Box<EnqueueReject>> {
    if address == 0 {
        return Err(Box::new(EnqueueReject::plain(E_POINTER)));
    }
    let mut raw = [0u8; DSTORAGE_REQUEST_BYTES];
    if fault_free_read(memory, address, &mut raw).is_none() {
        return Err(Box::new(EnqueueReject::plain(E_DSTORAGE_ACCESS_VIOLATION)));
    }
    let fail = |hresult| {
        Box::new(EnqueueReject {
            hresult,
            raw: Some(raw),
            filename: None,
            name: None,
        })
    };
    let options = u64::from_le_bytes(raw[0..8].try_into().expect("option bytes"));
    let format = (options & 0xff) as u8;
    if options >> 8 != 0 {
        return Err(fail(E_INVALIDARG));
    }
    let options1 = u64::from_le_bytes(raw[8..16].try_into().expect("option bytes"));
    let source_type = (options1 & 1) as u8;
    let destination_type = ((options1 >> 1) & 0x7f) as u8;
    if options1 >> 8 != 0 {
        return Err(fail(E_INVALIDARG));
    }
    if destination_type > 4 {
        return Err(fail(E_INVALIDARG));
    }
    if destination_type == 4 {
        // Tiled resources are outside this surface.
        return Err(fail(E_NOTIMPL));
    }
    let resource = u64::from_le_bytes(raw[40..48].try_into().expect("destination"));
    let uncompressed =
        u32::from_le_bytes(raw[96..100].try_into().expect("uncompressed size")) as usize;
    let tag = u64::from_le_bytes(raw[104..112].try_into().expect("tag"));
    let name_pointer = u64::from_le_bytes(raw[112..120].try_into().expect("name"));
    let name = read_bounded_ascii(memory, name_pointer, DSTORAGE_REQUEST_MAX_NAME)
        .map_err(|_| fail(E_INVALIDARG))?;
    let compression = compression_for(format).map_err(fail)?;
    let destination = match destination_type {
        // DSTORAGE_REQUEST_DESTINATION_MEMORY
        0 => {
            let size =
                u32::from_le_bytes(raw[48..52].try_into().expect("destination size")) as usize;
            if resource == 0 || size == 0 {
                return Err(fail(E_INVALIDARG));
            }
            if memory.validate_access(resource, size, "write").is_err() {
                return Err(fail(E_DSTORAGE_ACCESS_VIOLATION));
            }
            GuestDestination::Memory {
                address: resource,
                size,
            }
        }
        // DSTORAGE_REQUEST_DESTINATION_BUFFER
        1 => {
            let offset = u64::from_le_bytes(raw[48..56].try_into().expect("buffer offset"));
            let size = u32::from_le_bytes(raw[56..60].try_into().expect("buffer size")) as usize;
            if resource == 0 || size == 0 {
                return Err(fail(E_INVALIDARG));
            }
            if d3d12_knows_object(state, resource) {
                let d3d12 = state.d3d12.lock().map_err(|_| fail(E_FAIL))?;
                d3d12
                    .validate_resource_buffer_write(resource, offset, size)
                    .map_err(|_| fail(E_INVALIDARG))?;
                drop(d3d12);
            } else {
                let graphics = state.graphics.lock().map_err(|_| fail(E_FAIL))?;
                let len = graphics
                    .buffer_len(crate::graphics::GraphicsHandle::from_u64(resource))
                    .map_err(|_| fail(E_INVALIDARG))?;
                if offset
                    .checked_add(size as u64)
                    .is_none_or(|end| end > len as u64)
                {
                    return Err(fail(E_INVALIDARG));
                }
                drop(graphics);
            }
            GuestDestination::Buffer {
                resource,
                offset,
                size,
            }
        }
        // DSTORAGE_REQUEST_DESTINATION_TEXTURE_REGION
        2 => {
            let subresource =
                u32::from_le_bytes(raw[48..52].try_into().expect("subresource index"));
            let mut region = [0u32; 6];
            for (index, cell) in region.iter_mut().enumerate() {
                let at = 52 + 4 * index;
                *cell = u32::from_le_bytes(raw[at..at + 4].try_into().expect("region"));
            }
            if resource == 0 {
                return Err(fail(E_INVALIDARG));
            }
            let size = if d3d12_knows_object(state, resource) {
                let d3d12 = state.d3d12.lock().map_err(|_| fail(E_FAIL))?;
                let size = d3d12
                    .texture_region_byte_count(resource, subresource, region)
                    .map_err(|_| fail(E_INVALIDARG))?;
                drop(d3d12);
                size
            } else {
                let graphics = state.graphics.lock().map_err(|_| fail(E_FAIL))?;
                let size = graphics
                    .texture_region_byte_count(
                        crate::graphics::GraphicsHandle::from_u64(resource),
                        subresource,
                        region,
                    )
                    .map_err(|_| fail(E_INVALIDARG))?;
                drop(graphics);
                size
            };
            if size == 0 {
                return Err(fail(E_INVALIDARG));
            }
            GuestDestination::TextureRegion {
                resource,
                subresource,
                region,
                size,
            }
        }
        // DSTORAGE_REQUEST_DESTINATION_MULTIPLE_SUBRESOURCES
        3 => {
            let first_subresource =
                u32::from_le_bytes(raw[48..52].try_into().expect("first subresource"));
            if resource == 0 {
                return Err(fail(E_INVALIDARG));
            }
            let size = if d3d12_knows_object(state, resource) {
                let d3d12 = state.d3d12.lock().map_err(|_| fail(E_FAIL))?;
                let size = d3d12
                    .texture_subresources_byte_count(resource, first_subresource)
                    .map_err(|_| fail(E_INVALIDARG))?;
                drop(d3d12);
                size
            } else {
                let graphics = state.graphics.lock().map_err(|_| fail(E_FAIL))?;
                let size = graphics
                    .texture_subresources_byte_count(
                        crate::graphics::GraphicsHandle::from_u64(resource),
                        first_subresource,
                    )
                    .map_err(|_| fail(E_INVALIDARG))?;
                drop(graphics);
                size
            };
            if size == 0 {
                return Err(fail(E_INVALIDARG));
            }
            GuestDestination::MultipleSubresources {
                resource,
                first_subresource,
                size,
            }
        }
        _ => unreachable!("destination type is range-checked above"),
    };
    let destination_size = destination.size();
    let staging = d.staging_size;
    if staging == 0 {
        if compression != Compression::None
            || source_type != 1
            || destination_size > MAX_STORAGE_OUTPUT_BYTES
        {
            return Err(fail(E_DSTORAGE_STAGING_BUFFER_TOO_SMALL));
        }
    } else if destination_size > staging.min(MAX_STORAGE_OUTPUT_BYTES) {
        return Err(fail(E_DSTORAGE_STAGING_BUFFER_TOO_SMALL));
    }
    let size = match source_type {
        // DSTORAGE_REQUEST_SOURCE_FILE
        0 => u32::from_le_bytes(raw[32..36].try_into().expect("file size")) as usize,
        // DSTORAGE_REQUEST_SOURCE_MEMORY
        1 => u32::from_le_bytes(raw[24..28].try_into().expect("memory size")) as usize,
        _ => return Err(fail(E_DSTORAGE_INVALID_SOURCE_TYPE)),
    };
    if size == 0 {
        return Err(fail(E_INVALIDARG));
    }
    if size > xenora_streaming::asset_file::MAX_ASSET_READ_BYTES {
        return Err(fail(E_DSTORAGE_REQUEST_TOO_LARGE));
    }
    let expected = match compression {
        Compression::None => {
            if uncompressed != 0 && uncompressed != destination_size {
                return Err(fail(E_DSTORAGE_INVALID_DESTINATION_SIZE));
            }
            if size != destination_size {
                return Err(fail(E_DSTORAGE_INVALID_DESTINATION_SIZE));
            }
            destination_size
        }
        _ => {
            if uncompressed == 0 || uncompressed != destination_size {
                return Err(fail(E_DSTORAGE_INVALID_DESTINATION_SIZE));
            }
            destination_size
        }
    };
    let mut filename = None;
    let request = match source_type {
        0 => {
            let source = u64::from_le_bytes(raw[16..24].try_into().expect("file pointer"));
            let offset = u64::from_le_bytes(raw[24..32].try_into().expect("file offset"));
            if source == 0 {
                return Err(fail(E_POINTER));
            }
            let file = match d.objects.get(&source) {
                Some(Object::File(file)) if !file.released && file.refs > 0 && !file.closed => file,
                _ => return Err(fail(E_DSTORAGE_FILE_NOT_OPEN)),
            };
            if compression != Compression::None && offset % 16 != 0 {
                return Err(fail(E_DSTORAGE_INVALID_FILE_OFFSET));
            }
            if offset
                .checked_add(size as u64)
                .is_none_or(|end| end > file.file.len())
            {
                return Err(fail(E_DSTORAGE_END_OF_FILE));
            }
            filename = Some(file.path.clone());
            StorageRequest::file(file.file.clone(), offset, size, compression, expected)
        }
        1 => {
            let source = u64::from_le_bytes(raw[16..24].try_into().expect("memory pointer"));
            if source == 0 {
                return Err(fail(E_POINTER));
            }
            if memory.validate_access(source, size, "read").is_err() {
                return Err(fail(E_DSTORAGE_ACCESS_VIOLATION));
            }
            let mut bytes = vec![0u8; size];
            if fault_free_read(memory, source, &mut bytes).is_none() {
                return Err(fail(E_DSTORAGE_ACCESS_VIOLATION));
            }
            StorageRequest::memory(
                Arc::from(bytes.into_boxed_slice()),
                0,
                size,
                compression,
                expected,
            )
        }
        _ => return Err(fail(E_DSTORAGE_INVALID_SOURCE_TYPE)),
    };
    let request = request.with_cancellation_tag(tag);
    let request = match &name {
        Some(name) => request.with_name(name.clone()),
        None => request,
    };
    Ok((
        request,
        RequestMeta {
            raw,
            destination,
            tag,
            filename,
            name,
        },
    ))
}

fn enqueue_request(
    d: &mut DStorage,
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
) -> u64 {
    let queue_address = args.rcx;
    let (id, closed) = match live_queue(d, queue_address) {
        Ok(queue) => (queue.id, queue.closed),
        Err(error) => return error,
    };
    if closed {
        return S_OK;
    }
    if !live_queue(d, queue_address).is_ok_and(|queue| queue_has_room(queue)) {
        record_request_failure(
            d,
            state,
            queue_address,
            E_OUTOFMEMORY,
            [0; DSTORAGE_REQUEST_BYTES],
            None,
            None,
        );
        return S_OK;
    }
    let (request, meta) = match parse_request(d, state, memory, args.rdx) {
        Ok(parsed) => parsed,
        Err(reject) => {
            let (raw, filename, name) = match reject.raw {
                Some(raw) => (raw, reject.filename, reject.name),
                None => ([0; DSTORAGE_REQUEST_BYTES], None, None),
            };
            record_request_failure(d, state, queue_address, reject.hresult, raw, filename, name);
            return S_OK;
        }
    };
    if let Ok(queue) = live_queue(d, queue_address) {
        queue
            .mirror
            .push_back(GuestCommand::Request(Box::new(meta)));
    } else {
        return E_INVALIDARG;
    }
    if let Err(error) = d.host_factory.enqueue_request(id, request) {
        if let Ok(queue) = live_queue(d, queue_address) {
            queue.mirror.pop_back();
        }
        record_request_failure(
            d,
            state,
            queue_address,
            storage_error(error),
            [0; DSTORAGE_REQUEST_BYTES],
            None,
            None,
        );
    }
    S_OK
}

fn enqueue_status(d: &mut DStorage, state: &ServicesState, args: &Win64Args) -> u64 {
    let queue_address = args.rcx;
    let status_address = args.rdx;
    let index = (args.r8 & 0xffff_ffff) as usize;
    match live_queue(d, queue_address) {
        Ok(queue) if !queue.closed => {}
        Ok(_) => return S_OK,
        Err(error) => return error,
    }
    let has_room = live_queue(d, queue_address).is_ok_and(|queue| queue_has_room(queue));
    if !has_room {
        record_failure(
            d,
            state,
            queue_address,
            E_OUTOFMEMORY,
            COMMAND_STATUS,
            FailureParameters::Status {
                array: status_address,
                index: index as u32,
            },
        );
        return S_OK;
    }
    let capacity = match live_status(d, status_address) {
        Ok(status) => status.entries.len(),
        Err(_) => {
            record_failure(
                d,
                state,
                queue_address,
                E_DSTORAGE_INVALID_STATUS_ARRAY,
                COMMAND_STATUS,
                FailureParameters::Status {
                    array: status_address,
                    index: index as u32,
                },
            );
            return S_OK;
        }
    };
    if index >= capacity {
        record_failure(
            d,
            state,
            queue_address,
            E_DSTORAGE_INDEX_BOUND,
            COMMAND_STATUS,
            FailureParameters::Status {
                array: status_address,
                index: index as u32,
            },
        );
        return S_OK;
    }
    let status = match live_status(d, status_address) {
        Ok(status) => status,
        Err(_) => return E_INVALIDARG,
    };
    if matches!(status.entries[index], StatusEntry::Pending) {
        record_failure(
            d,
            state,
            queue_address,
            E_DSTORAGE_INVALID_STATUS_ARRAY,
            COMMAND_STATUS,
            FailureParameters::Status {
                array: status_address,
                index: index as u32,
            },
        );
        return S_OK;
    }
    if status.refs == u32::MAX {
        return E_OUTOFMEMORY;
    }
    status.refs += 1;
    status.entries[index] = StatusEntry::Pending;
    if let Ok(queue) = live_queue(d, queue_address) {
        queue.mirror.push_back(GuestCommand::Status {
            address: status_address,
            index,
        });
    }
    S_OK
}

fn enqueue_event(d: &mut DStorage, state: &ServicesState, args: &Win64Args) -> u64 {
    let queue_address = args.rcx;
    match live_queue(d, queue_address) {
        Ok(queue) if !queue.closed => {}
        Ok(_) => return S_OK,
        Err(error) => return error,
    }
    let handle = args.rdx;
    let has_room = live_queue(d, queue_address).is_ok_and(|queue| queue_has_room(queue));
    if !has_room {
        record_failure(
            d,
            state,
            queue_address,
            E_OUTOFMEMORY,
            COMMAND_EVENT,
            FailureParameters::Event { handle },
        );
        return S_OK;
    }
    let event = match events::resolve_event_handle(state, handle) {
        Ok(event) if event.can_modify() => event,
        _ => {
            record_failure(
                d,
                state,
                queue_address,
                E_INVALIDARG,
                COMMAND_EVENT,
                FailureParameters::Event { handle },
            );
            return S_OK;
        }
    };
    if let Ok(queue) = live_queue(d, queue_address) {
        queue.mirror.push_back(GuestCommand::Event(event));
    }
    S_OK
}

fn retrieve_error_record(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> u64 {
    let queue_address = args.rcx;
    let record_address = args.rdx;
    if record_address != 0
        && memory
            .validate_access(record_address, DSTORAGE_ERROR_RECORD_BYTES, "write")
            .is_err()
    {
        return E_POINTER;
    }
    let (record, handle) = match live_queue(d, queue_address) {
        Ok(queue) => (std::mem::take(&mut queue.errors), queue.error_event),
        Err(error) => return error,
    };
    if record_address != 0 {
        let mut bytes = [0u8; DSTORAGE_ERROR_RECORD_BYTES];
        bytes[0..4].copy_from_slice(&record.failure_count.to_le_bytes());
        if let Some(failure) = &record.first {
            bytes[8..12].copy_from_slice(&(failure.hresult as u32).to_le_bytes());
            bytes[12..16].copy_from_slice(&failure.command.to_le_bytes());
            match &failure.parameters {
                FailureParameters::Request {
                    raw,
                    filename,
                    name,
                } => {
                    write_wide_filename(
                        &mut bytes[16..16 + WIDE_FILENAME_UNITS * 2],
                        filename.as_deref(),
                    );
                    write_request_name(&mut bytes[536..600], name.as_deref());
                    bytes[600..720].copy_from_slice(raw);
                }
                FailureParameters::Status { array, index } => {
                    bytes[16..24].copy_from_slice(&array.to_le_bytes());
                    bytes[24..28].copy_from_slice(&index.to_le_bytes());
                }
                FailureParameters::Signal { fence, value } => {
                    bytes[16..24].copy_from_slice(&fence.to_le_bytes());
                    bytes[24..32].copy_from_slice(&value.to_le_bytes());
                }
                FailureParameters::Event { handle } => {
                    bytes[16..24].copy_from_slice(&handle.to_le_bytes());
                }
            }
        }
        if fault_free_write(memory, record_address, &bytes).is_none() {
            return E_POINTER;
        }
    }
    if let Ok(event) = events::resolve_event_handle(state, handle) {
        event.reset();
    }
    S_OK
}

fn query_queue_info(d: &mut DStorage, args: &Win64Args, memory: &mut GuestMemory) -> u64 {
    let queue_address = args.rcx;
    let info_address = args.rdx;
    let (source_type, capacity, priority, name, closed) = match live_queue(d, queue_address) {
        Ok(queue) => (
            queue.source_type,
            queue.capacity,
            queue.priority,
            queue.name,
            queue.closed,
        ),
        Err(error) => return error,
    };
    let occupied = if closed {
        0
    } else {
        live_queue(d, queue_address).map_or(0, |queue| queue.mirror.len())
    };
    if info_address == 0 {
        return E_POINTER;
    }
    let mut bytes = [0u8; DSTORAGE_QUEUE_INFO_BYTES];
    bytes[0..8].copy_from_slice(&source_type.to_le_bytes());
    bytes[8..10].copy_from_slice(&capacity.to_le_bytes());
    bytes[10] = priority as u8;
    bytes[16..24].copy_from_slice(&name.to_le_bytes());
    // bytes[24..32] is the null ID3D12Device*: memory destinations only.
    let empty = usize::from(capacity)
        .saturating_sub(1)
        .saturating_sub(occupied);
    let until_auto = usize::from(capacity).div_ceil(2).saturating_sub(occupied);
    bytes[32..34].copy_from_slice(&(empty as u16).to_le_bytes());
    bytes[34..36].copy_from_slice(&(until_auto as u16).to_le_bytes());
    if fault_free_write(memory, info_address, &bytes).is_none() {
        return E_POINTER;
    }
    S_OK
}

fn create_queue(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let riid = match read_guid(memory, args.r8) {
        Some(riid) => riid,
        None => return E_POINTER,
    };
    let ppv = args.r9;
    if ppv == 0 || !write_output(memory, ppv, 0) {
        return E_POINTER;
    }
    if riid != IID_QUEUE && riid != IID_QUEUE1 && riid != IID_UNKNOWN {
        return E_NOINTERFACE;
    }
    let desc_address = args.rdx;
    if desc_address == 0 {
        return E_POINTER;
    }
    let mut desc = [0u8; DSTORAGE_QUEUE_DESC_BYTES];
    if fault_free_read(memory, desc_address, &mut desc).is_none() {
        return E_DSTORAGE_ACCESS_VIOLATION;
    }
    let source_type = u64::from_le_bytes(desc[0..8].try_into().expect("source type"));
    let capacity = u16::from_le_bytes(desc[8..10].try_into().expect("capacity"));
    let priority_value = desc[10] as i8;
    let name_pointer = u64::from_le_bytes(desc[16..24].try_into().expect("name"));
    let device = u64::from_le_bytes(desc[24..32].try_into().expect("device"));
    if device != 0 {
        // The device field is typed as `ID3D12Device *` by the public header.
        // Accept exactly a live COM device; arbitrary foreign pointers remain
        // invalid rather than being treated as a feature selection hint.
        let typed_live = d3d12_knows_object(state, device)
            && state
                .d3d12
                .lock()
                .map(|d3d12| d3d12.is_live_device(device))
                .unwrap_or(false);
        // Devices created through the legacy Xbox-flavored `d3d12.dll`
        // implementation live in its own COM registry rather than the typed
        // object model; both implementations create valid queue devices.
        let legacy_live = state
            .d3d12_com
            .get()
            .is_some_and(|objects| super::d3d12_device::knows_live_device(objects, device));
        if !typed_live && !legacy_live {
            return E_INVALIDARG;
        }
    }
    if !(MIN_QUEUE_CAPACITY..=MAX_STORAGE_QUEUE_CAPACITY as u16).contains(&capacity) {
        return E_DSTORAGE_INVALID_QUEUE_CAPACITY;
    }
    let Some(priority) = priority_for(priority_value) else {
        return E_DSTORAGE_INVALID_QUEUE_PRIORITY;
    };
    let name_text = match read_bounded_ascii(memory, name_pointer, MAX_QUEUE_NAME) {
        Ok(name) => name,
        Err(()) => return E_INVALIDARG,
    };
    let source = match source_type {
        0 => SourceType::File,
        1 => SourceType::Memory,
        _ => return E_DSTORAGE_INVALID_SOURCE_TYPE,
    };
    let id = match d.host_factory.create_queue(StorageQueueDesc {
        source_type: source,
        capacity: usize::from(capacity),
        priority,
    }) {
        Ok(id) => id,
        Err(error) => return storage_error(error),
    };
    let error_event = match events::create_runtime_event(state, cpu.gs_base) {
        Ok(handle) => handle,
        Err(_) => {
            let _ = d.host_factory.close_queue(id);
            return E_OUTOFMEMORY;
        }
    };
    let name = match name_text {
        Some(name) => {
            let mut bytes = name.into_bytes();
            bytes.push(0);
            match allocate_bytes(d, memory, &bytes) {
                Ok(address) => address,
                Err(error) => {
                    let _ = d.host_factory.close_queue(id);
                    events::remove_runtime_handle(state, error_event);
                    return error;
                }
            }
        }
        None => 0,
    };
    let vtable = match d.trampolines {
        Some(t) => t.queue,
        None => {
            let _ = d.host_factory.close_queue(id);
            events::remove_runtime_handle(state, error_event);
            return E_OUTOFMEMORY;
        }
    };
    let address = match allocate_object(d, memory, &vtable) {
        Ok(address) => address,
        Err(error) => {
            let _ = d.host_factory.close_queue(id);
            events::remove_runtime_handle(state, error_event);
            return error;
        }
    };
    d.objects.insert(
        address,
        Object::Queue(Box::new(QueueObject {
            refs: 1,
            released: false,
            id,
            source_type,
            capacity,
            priority: priority_value,
            name,
            closed: false,
            error_event,
            errors: GuestErrorRecord::default(),
            failure_since_status: None,
            mirror: VecDeque::new(),
        })),
    );
    if !write_output(memory, ppv, address) {
        let _ = d.host_factory.close_queue(id);
        events::remove_runtime_handle(state, error_event);
        return E_POINTER;
    }
    S_OK
}

fn open_file(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> u64 {
    let riid = match read_guid(memory, args.r8) {
        Some(riid) => riid,
        None => return E_POINTER,
    };
    let ppv = args.r9;
    if ppv == 0 || !write_output(memory, ppv, 0) {
        return E_POINTER;
    }
    if riid != IID_FILE && riid != IID_UNKNOWN {
        return E_NOINTERFACE;
    }
    let path_address = args.rdx;
    if path_address == 0 {
        return E_POINTER;
    }
    let (path, bytes) = match files::read_guest_file(state, memory, path_address) {
        Ok(file) => file,
        Err(error) => return file_error(error),
    };
    let file = match StorageFile::from_bytes(Arc::from(bytes.into_boxed_slice())) {
        Ok(file) => file,
        Err(AssetReadError::SizeLimit) => return E_DSTORAGE_REQUEST_TOO_LARGE,
        Err(_) => return E_DSTORAGE_ACCESS_VIOLATION,
    };
    let vtable = match d.trampolines {
        Some(t) => t.file,
        None => return E_OUTOFMEMORY,
    };
    let address = match allocate_object(d, memory, &vtable) {
        Ok(address) => address,
        Err(error) => return error,
    };
    let now = state.clock.now_filetime();
    let index = d.next_file_index;
    d.next_file_index = index.wrapping_add(1).max(1);
    let size = file.len();
    d.objects.insert(
        address,
        Object::File(FileObject {
            refs: 1,
            released: false,
            file,
            path,
            size,
            times: [now; 3],
            index,
            closed: false,
        }),
    );
    if !write_output(memory, ppv, address) {
        return E_POINTER;
    }
    S_OK
}

fn create_status_array(d: &mut DStorage, args: &Win64Args, memory: &mut GuestMemory) -> u64 {
    let capacity = (args.rdx & 0xffff_ffff) as usize;
    let riid = match read_guid(memory, args.r9) {
        Some(riid) => riid,
        None => return E_POINTER,
    };
    let ppv = match args.get(4, memory) {
        Ok(value) => value,
        Err(_) => return E_POINTER,
    };
    if ppv == 0 || !write_output(memory, ppv, 0) {
        return E_POINTER;
    }
    if riid != IID_STATUS && riid != IID_UNKNOWN {
        return E_NOINTERFACE;
    }
    if capacity == 0 || capacity > MAX_STATUS_ARRAY_CAPACITY {
        return E_DSTORAGE_INVALID_STATUS_ARRAY;
    }
    if read_bounded_ascii(memory, args.r8, MAX_STATUS_NAME).is_err() {
        return E_INVALIDARG;
    }
    let vtable = match d.trampolines {
        Some(t) => t.status,
        None => return E_OUTOFMEMORY,
    };
    let address = match allocate_object(d, memory, &vtable) {
        Ok(address) => address,
        Err(error) => return error,
    };
    d.objects.insert(
        address,
        Object::Status(StatusObject {
            refs: 1,
            released: false,
            entries: vec![StatusEntry::NeverUsed; capacity],
        }),
    );
    if !write_output(memory, ppv, address) {
        return E_POINTER;
    }
    S_OK
}

fn write_file_information(
    size: u64,
    times: [u64; 3],
    index: u64,
    address: u64,
    memory: &mut GuestMemory,
) -> u64 {
    if address == 0 {
        return E_POINTER;
    }
    let mut bytes = [0u8; BY_HANDLE_FILE_INFORMATION_BYTES];
    bytes[0..4].copy_from_slice(&FILE_ATTRIBUTE_NORMAL.to_le_bytes());
    bytes[4..12].copy_from_slice(&times[0].to_le_bytes());
    bytes[12..20].copy_from_slice(&times[1].to_le_bytes());
    bytes[20..28].copy_from_slice(&times[2].to_le_bytes());
    bytes[28..32].copy_from_slice(&VOLUME_SERIAL.to_le_bytes());
    bytes[32..36].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[40..44].copy_from_slice(&1u32.to_le_bytes());
    bytes[44..48].copy_from_slice(&((index >> 32) as u32).to_le_bytes());
    bytes[48..52].copy_from_slice(&(index as u32).to_le_bytes());
    if fault_free_write(memory, address, &bytes).is_none() {
        return E_POINTER;
    }
    S_OK
}

fn set_configuration(d: &mut DStorage, args: &Win64Args, memory: &GuestMemory) -> u64 {
    let address = args.rcx;
    if address == 0 {
        return E_POINTER;
    }
    let mut bytes = [0u8; DSTORAGE_CONFIGURATION_BYTES];
    if fault_free_read(memory, address, &mut bytes).is_none() {
        return E_POINTER;
    }
    // The public contract allows configuration only before the first factory
    // is obtained and while no queue or file is open. Execution here is
    // synchronous and CPU-only, so a validated configuration has no further
    // effect rather than being silently reported as applied.
    if d.factory_object.is_some() || d.has_live_objects() {
        return E_DSTORAGE_STAGING_BUFFER_LOCKED;
    }
    let submit_threads = u32::from_le_bytes(bytes[0..4].try_into().expect("threads"));
    let decompression_threads = i32::from_le_bytes(bytes[4..8].try_into().expect("threads"));
    if submit_threads > MAX_CONFIGURATION_THREADS
        || decompression_threads < -1
        || decompression_threads as u32 > MAX_CONFIGURATION_THREADS
    {
        return E_INVALIDARG;
    }
    for index in 0..5 {
        let value = u32::from_le_bytes(
            bytes[8 + index * 4..12 + index * 4]
                .try_into()
                .expect("configuration flag"),
        );
        if value > 1 {
            return E_INVALIDARG;
        }
    }
    S_OK
}

impl DStorage {
    fn has_live_objects(&self) -> bool {
        self.objects.values().any(|object| {
            !object.released() && matches!(object, Object::Queue(_) | Object::File(_))
        })
    }

    fn set_staging_buffer_size(&mut self, size: u32) -> u64 {
        if self.has_live_objects() {
            return E_DSTORAGE_STAGING_BUFFER_LOCKED;
        }
        let size = size as usize;
        if size > MAX_STORAGE_OUTPUT_BYTES {
            return E_DSTORAGE_INVALID_STAGING_BUFFER_SIZE;
        }
        // A zero public staging size still permits uncompressed
        // memory-to-memory copies. The host model has no zero-size staging
        // mode, so it keeps its maximum bound while the loader refuses
        // compressed or file-backed work above.
        let host_size = if size == 0 {
            MAX_STORAGE_OUTPUT_BYTES
        } else {
            size
        };
        if self
            .host_factory
            .set_staging_buffer_size(host_size)
            .is_err()
        {
            return E_DSTORAGE_INVALID_STAGING_BUFFER_SIZE;
        }
        self.staging_size = size;
        S_OK
    }
}

fn get_factory(d: &mut DStorage, args: &Win64Args, memory: &mut GuestMemory) -> u64 {
    let riid = match read_guid(memory, args.rcx) {
        Some(riid) => riid,
        None => return E_POINTER,
    };
    let ppv = args.rdx;
    if ppv == 0 || !write_output(memory, ppv, 0) {
        return E_POINTER;
    }
    if riid != IID_FACTORY && riid != IID_UNKNOWN {
        return E_NOINTERFACE;
    }
    if let Some(address) = d.factory_object {
        let Some(object) = d.objects.get_mut(&address) else {
            return E_OUTOFMEMORY;
        };
        if object.released() {
            let Object::Factory(factory) = object else {
                return E_OUTOFMEMORY;
            };
            factory.released = false;
            factory.refs = 1;
        } else if !object.addref() {
            return E_OUTOFMEMORY;
        }
        if !write_output(memory, ppv, address) {
            object.release();
            return E_POINTER;
        }
        return S_OK;
    }
    let vtable = match d.trampolines {
        Some(t) => t.factory,
        None => return E_OUTOFMEMORY,
    };
    let address = match allocate_object(d, memory, &vtable) {
        Ok(address) => address,
        Err(error) => return error,
    };
    d.objects.insert(
        address,
        Object::Factory(FactoryObject {
            refs: 1,
            released: false,
            debug_flags: 0,
        }),
    );
    d.factory_object = Some(address);
    if !write_output(memory, ppv, address) {
        return E_POINTER;
    }
    S_OK
}

fn factory_qi(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    query_interface(
        d,
        args.rcx,
        args.rdx,
        args.r8,
        &[IID_UNKNOWN, IID_FACTORY],
        memory,
    )
}

fn factory_addref(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    object_addref(d, args.rcx)
}

fn factory_release(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let Some(object) = d.objects.get_mut(&args.rcx) else {
        return 0;
    };
    u64::from(object.release())
}

fn factory_create_queue(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    create_queue(d, state, args, cpu, memory)
}

fn factory_open_file(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    open_file(d, state, args, memory)
}

fn factory_create_status_array(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    create_status_array(d, args, memory)
}

fn factory_set_debug_flags(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let Some(Object::Factory(factory)) = d.objects.get_mut(&args.rcx) else {
        return E_INVALIDARG;
    };
    if factory.released {
        return E_INVALIDARG;
    }
    factory.debug_flags = args.rdx as u32;
    S_OK
}

fn factory_set_staging_buffer_size(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    match d.objects.get(&args.rcx) {
        Some(Object::Factory(factory)) if !factory.released && factory.refs > 0 => {}
        _ => return E_INVALIDARG,
    }
    d.set_staging_buffer_size(args.rdx as u32)
}

fn file_qi(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    query_interface(
        d,
        args.rcx,
        args.rdx,
        args.r8,
        &[IID_UNKNOWN, IID_FILE],
        memory,
    )
}

fn file_addref(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    object_addref(d, args.rcx)
}

fn file_release(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let Some(object) = d.objects.get_mut(&args.rcx) else {
        return 0;
    };
    u64::from(object.release())
}

fn file_close(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    match live_file(d, args.rcx) {
        Ok(file) => {
            file.closed = true;
            S_OK
        }
        Err(error) => error,
    }
}

fn file_get_information(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let file = match live_file(d, args.rcx) {
        Ok(file) if !file.closed => file,
        Ok(_) => return E_DSTORAGE_FILE_NOT_OPEN,
        Err(error) => return error,
    };
    write_file_information(file.size, file.times, file.index, args.rdx, memory)
}

fn status_qi(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    query_interface(
        d,
        args.rcx,
        args.rdx,
        args.r8,
        &[IID_UNKNOWN, IID_STATUS],
        memory,
    )
}

fn status_addref(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    object_addref(d, args.rcx)
}

fn status_release(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let Some(object) = d.objects.get_mut(&args.rcx) else {
        return 0;
    };
    u64::from(object.release())
}

fn status_is_complete(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let index = (args.rdx & 0xffff_ffff) as usize;
    let Ok(status) = live_status(d, args.rcx) else {
        return 0;
    };
    match status.entries.get(index) {
        Some(StatusEntry::Complete(_)) => 1,
        Some(StatusEntry::NeverUsed | StatusEntry::Pending) | None => 0,
    }
}

fn status_get_hresult(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let index = (args.rdx & 0xffff_ffff) as usize;
    let Ok(status) = live_status(d, args.rcx) else {
        return E_INVALIDARG;
    };
    match status.entries.get(index) {
        Some(StatusEntry::Complete(hresult)) => *hresult,
        Some(StatusEntry::NeverUsed | StatusEntry::Pending) => E_PENDING,
        None => E_DSTORAGE_INDEX_BOUND,
    }
}

fn queue_qi(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    query_interface(
        d,
        args.rcx,
        args.rdx,
        args.r8,
        &[IID_UNKNOWN, IID_QUEUE, IID_QUEUE1],
        memory,
    )
}

fn queue_addref(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    object_addref(d, args.rcx)
}

fn queue_release(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let Some(object) = d.objects.get(&args.rcx) else {
        return 0;
    };
    if object.released() || object.refs() == 0 {
        return 0;
    }
    let remaining = object.refs().saturating_sub(1);
    release_queue(d, state, args.rcx);
    u64::from(remaining)
}

fn queue_enqueue_request(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    enqueue_request(d, state, memory, args)
}

fn queue_enqueue_status(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    enqueue_status(d, state, args)
}

fn queue_enqueue_signal(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let queue_address = args.rcx;
    match live_queue(d, queue_address) {
        Ok(queue) if !queue.closed => {}
        Ok(_) => return S_OK,
        Err(error) => return error,
    }
    let fence = args.rdx;
    let value = args.r8;
    // A live COM object has precedence: it must be exactly an
    // `ID3D12Fence`. Values unknown to the COM registry retain the legacy
    // `xenora_graphics.dll` opaque-handle interpretation.
    let valid = value != u64::MAX
        && if d3d12_knows_object(state, fence) {
            state
                .d3d12
                .lock()
                .map(|d3d12| d3d12.is_live_fence(fence))
                .unwrap_or(false)
        } else {
            state
                .graphics
                .lock()
                .map(|graphics| {
                    graphics.fence_exists(crate::graphics::GraphicsHandle::from_u64(fence))
                })
                .unwrap_or(false)
        };
    if !valid {
        record_failure(
            d,
            state,
            queue_address,
            E_INVALIDARG,
            COMMAND_SIGNAL,
            FailureParameters::Signal { fence, value },
        );
        return S_OK;
    }
    let has_room = live_queue(d, queue_address).is_ok_and(|queue| queue_has_room(queue));
    if !has_room {
        record_failure(
            d,
            state,
            queue_address,
            E_OUTOFMEMORY,
            COMMAND_SIGNAL,
            FailureParameters::Signal { fence, value },
        );
        return S_OK;
    }
    if let Ok(queue) = live_queue(d, queue_address) {
        queue
            .mirror
            .push_back(GuestCommand::Signal { fence, value });
    }
    S_OK
}

fn queue_submit(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    submit_queue(d, state, memory, args.rcx)
}

fn queue_cancel(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    let (id, closed) = match live_queue(d, args.rcx) {
        Ok(queue) => (queue.id, queue.closed),
        Err(error) => return error,
    };
    if closed {
        return S_OK;
    }
    let mask = args.rdx;
    let value = args.r8;
    if d.host_factory
        .cancel_requests_with_tag(id, mask, value)
        .is_err()
    {
        return E_INVALIDARG;
    }
    if let Ok(queue) = live_queue(d, args.rcx) {
        queue.mirror.retain(|command| match command {
            GuestCommand::Request(meta) => meta.tag & mask != value,
            GuestCommand::Status { .. } | GuestCommand::Event(_) | GuestCommand::Signal { .. } => {
                true
            }
        });
    }
    S_OK
}

fn queue_close(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    close_queue(d, args.rcx);
    S_OK
}

fn queue_get_error_event(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    match live_queue(d, args.rcx) {
        Ok(queue) => queue.error_event,
        Err(_) => 0,
    }
}

fn queue_retrieve_error_record(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    retrieve_error_record(d, state, args, memory)
}

fn queue_query(
    d: &mut DStorage,
    _state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    query_queue_info(d, args, memory)
}

fn queue_enqueue_event(
    d: &mut DStorage,
    state: &ServicesState,
    args: &Win64Args,
    _cpu: &mut crate::cpu::CpuState,
    _memory: &mut GuestMemory,
) -> u64 {
    enqueue_event(d, state, args)
}

type Method = fn(
    &mut DStorage,
    &ServicesState,
    &Win64Args,
    &mut crate::cpu::CpuState,
    &mut GuestMemory,
) -> u64;

fn expose(
    registry: &mut ImportRegistry,
    name: &str,
    state: &Arc<ServicesState>,
    method: Method,
) -> u64 {
    let shared = Arc::clone(state);
    registry.register_with_status(
        INTERNAL,
        name,
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut crate::cpu::CpuState, memory: &mut GuestMemory| {
            let mut d = shared.dstorage.lock().expect("DirectStorage state");
            let value = method(&mut d, &shared, args, cpu, memory);
            Ok::<u64, ExitReason>(value)
        },
    );
    let index = registry
        .service_index(INTERNAL, name)
        .expect("registered DirectStorage method");
    registry.dynamic_trampolines().expose(index)
}

/// Register the public exports, their `dstoragecore.dll` aliases, the bounded
/// console stub and the internal COM vtable trampolines.
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let shared = Arc::clone(state);
    registry.register_with_status(
        PUBLIC,
        "DStorageGetFactory",
        ServiceStatus::Partial,
        move |args: &Win64Args, _cpu: &mut crate::cpu::CpuState, memory: &mut GuestMemory| {
            let mut d = shared.dstorage.lock().expect("DirectStorage state");
            Ok::<u64, ExitReason>(get_factory(&mut d, args, memory))
        },
    );
    let shared = Arc::clone(state);
    registry.register_with_status(
        PUBLIC,
        "DStorageSetConfiguration",
        ServiceStatus::Partial,
        move |args: &Win64Args, _cpu: &mut crate::cpu::CpuState, memory: &mut GuestMemory| {
            let mut d = shared.dstorage.lock().expect("DirectStorage state");
            Ok::<u64, ExitReason>(set_configuration(&mut d, args, memory))
        },
    );
    registry.alias(CORE, PUBLIC, "DStorageGetFactory");
    registry.alias(CORE, PUBLIC, "DStorageSetConfiguration");
    // The Xbox console import is an explicit refusal unless the bounded
    // console-factory surface installed it first: dstorage_identity registers
    // the real implementation when XENORA_DSTORAGE_FACTORY_X=1 selects it.
    if registry.binding(XCRDAPI, "DStorageGetFactory").is_none() {
        registry.register_with_status(
            XCRDAPI,
            "DStorageGetFactory",
            ServiceStatus::Stub,
            |_args: &Win64Args, _cpu: &mut crate::cpu::CpuState, _memory: &mut GuestMemory| {
                Ok::<u64, ExitReason>(E_NOTIMPL)
            },
        );
    }

    let mut trampolines = ComTrampolines::default();
    trampolines.factory[0] = expose(registry, "FactoryQueryInterface", state, factory_qi);
    trampolines.factory[1] = expose(registry, "FactoryAddRef", state, factory_addref);
    trampolines.factory[2] = expose(registry, "FactoryRelease", state, factory_release);
    trampolines.factory[3] = expose(registry, "FactoryCreateQueue", state, factory_create_queue);
    trampolines.factory[4] = expose(registry, "FactoryOpenFile", state, factory_open_file);
    trampolines.factory[5] = expose(
        registry,
        "FactoryCreateStatusArray",
        state,
        factory_create_status_array,
    );
    trampolines.factory[6] = expose(
        registry,
        "FactorySetDebugFlags",
        state,
        factory_set_debug_flags,
    );
    trampolines.factory[7] = expose(
        registry,
        "FactorySetStagingBufferSize",
        state,
        factory_set_staging_buffer_size,
    );

    trampolines.file[0] = expose(registry, "FileQueryInterface", state, file_qi);
    trampolines.file[1] = expose(registry, "FileAddRef", state, file_addref);
    trampolines.file[2] = expose(registry, "FileRelease", state, file_release);
    trampolines.file[3] = expose(registry, "FileClose", state, file_close);
    trampolines.file[4] = expose(registry, "FileGetInformation", state, file_get_information);

    trampolines.status[0] = expose(registry, "StatusQueryInterface", state, status_qi);
    trampolines.status[1] = expose(registry, "StatusAddRef", state, status_addref);
    trampolines.status[2] = expose(registry, "StatusRelease", state, status_release);
    trampolines.status[3] = expose(registry, "StatusIsComplete", state, status_is_complete);
    trampolines.status[4] = expose(registry, "StatusGetHResult", state, status_get_hresult);

    trampolines.queue[0] = expose(registry, "QueueQueryInterface", state, queue_qi);
    trampolines.queue[1] = expose(registry, "QueueAddRef", state, queue_addref);
    trampolines.queue[2] = expose(registry, "QueueRelease", state, queue_release);
    trampolines.queue[3] = expose(
        registry,
        "QueueEnqueueRequest",
        state,
        queue_enqueue_request,
    );
    trampolines.queue[4] = expose(registry, "QueueEnqueueStatus", state, queue_enqueue_status);
    trampolines.queue[5] = expose(registry, "QueueEnqueueSignal", state, queue_enqueue_signal);
    trampolines.queue[6] = expose(registry, "QueueSubmit", state, queue_submit);
    trampolines.queue[7] = expose(registry, "QueueCancelRequestsWithTag", state, queue_cancel);
    trampolines.queue[8] = expose(registry, "QueueClose", state, queue_close);
    trampolines.queue[9] = expose(registry, "QueueGetErrorEvent", state, queue_get_error_event);
    trampolines.queue[10] = expose(
        registry,
        "QueueRetrieveErrorRecord",
        state,
        queue_retrieve_error_record,
    );
    trampolines.queue[11] = expose(registry, "QueueQuery", state, queue_query);
    trampolines.queue[12] = expose(registry, "QueueEnqueueSetEvent", state, queue_enqueue_event);

    state
        .dstorage
        .lock()
        .expect("DirectStorage state")
        .trampolines = Some(trampolines);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_interface_identifiers_match_the_header_layout() {
        assert_eq!(IID_FACTORY.len(), 16);
        assert_eq!(IID_QUEUE.len(), 16);
        assert_eq!(IID_QUEUE1.len(), 16);
        assert_eq!(IID_FILE.len(), 16);
        assert_eq!(IID_STATUS.len(), 16);
        assert_eq!(IID_FACTORY[0..4], [0x0c, 0xea, 0x24, 0x69]);
        assert_eq!(IID_QUEUE[0..4], [0x3f, 0xd8, 0xdb, 0xcf]);
        assert_eq!(IID_QUEUE1[0..4], [0x2c, 0x48, 0x2f, 0xdd]);
        assert_eq!(IID_FILE[0..4], [0x7b, 0x5e, 0xe9, 0x5d]);
        assert_eq!(IID_STATUS[0..4], [0x87, 0x75, 0x39, 0x82]);
        assert_eq!(IID_UNKNOWN[8..], [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    }

    #[test]
    fn public_struct_sizes_match_win64_layout() {
        assert_eq!(DSTORAGE_QUEUE_DESC_BYTES, 32);
        assert_eq!(DSTORAGE_REQUEST_BYTES, 120);
        assert_eq!(DSTORAGE_QUEUE_INFO_BYTES, 40);
        assert_eq!(DSTORAGE_ERROR_RECORD_BYTES, 720);
        assert_eq!(BY_HANDLE_FILE_INFORMATION_BYTES, 52);
        assert_eq!(DSTORAGE_CONFIGURATION_BYTES, 28);
    }
}
