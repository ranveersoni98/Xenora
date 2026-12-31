// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest Import Table Binder and Host Service Dispatch Boundary for Xenora X15.
//!
//! Maps guest PE IAT (Import Address Table) entries to synthetic dispatch thunks,
//! validating the Windows x64 ABI calling convention and dispatching calls to typed
//! guest services without exposing raw host function pointers.

use crate::cpu::{CpuState, ExitReason, Register};
use crate::import_table::{ImportKind, ImportName, ImportTableError, MAX_NAME_LEN, parse_imports};
use crate::memory::{GuestMemory, MemoryError, SharedMemory};
use crate::pe::ParsedPe;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Base virtual address range reserved for synthetic guest import dispatch trampolines.
pub const IMPORT_TRAMPOLINE_BASE_VA: u64 = 0x0000_0007_F000_0000;
pub const IMPORT_TRAMPOLINE_STRIDE: u64 = 16;
include!("imports_parts/trace_flags.rs");

/// Typed error resulting from import resolution or service dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportError {
    Table(ImportTableError),
    UnresolvedImport { module: String, symbol: String },
    Memory(MemoryError),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Table(e) => write!(f, "malformed PE imports: {e}"),
            Self::UnresolvedImport { module, symbol } => {
                write!(f, "unresolved import dependency: {module}!{symbol}")
            }
            Self::Memory(e) => write!(f, "guest memory error binding imports: {e}"),
        }
    }
}

impl std::error::Error for ImportError {}

/// Why a service could not be added to the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// The module identity was reserved for a provisioned guest image.
    ImageProviderSelected {
        module: String,
        symbol: String,
    },
    /// The key already names a different service.
    Duplicate {
        module: String,
        symbol: String,
    },
    /// An alias names a service that does not exist.
    UnknownTarget {
        module: String,
        symbol: String,
    },
    InvalidName {
        module: String,
        symbol: String,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (problem, module, symbol) = match self {
            Self::ImageProviderSelected { module, symbol } => (
                "is owned by a selected guest image provider",
                module,
                symbol,
            ),
            Self::Duplicate { module, symbol } => ("is already registered", module, symbol),
            Self::UnknownTarget { module, symbol } => ("is not registered", module, symbol),
            Self::InvalidName { module, symbol } => ("is not a valid name", module, symbol),
        };
        write!(f, "import {module}!{symbol} {problem}")
    }
}

impl std::error::Error for RegistryError {}

impl From<MemoryError> for ImportError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

/// Windows x64 Calling Convention Argument Extractor.
///
/// In Microsoft x64 ABI:
/// - Arg 0: RCX
/// - Arg 1: RDX
/// - Arg 2: R8
/// - Arg 3: R9
/// - Arg 4+: Stack [RSP + 40 + (n-4)*8] (accounting for return address [RSP] and 32-byte shadow space [RSP+8..RSP+40]).
#[derive(Clone, Copy)]
pub struct Win64Args {
    pub rcx: u64,
    pub rdx: u64,
    pub r8: u64,
    pub r9: u64,
    pub rsp: u64,
}

impl Win64Args {
    #[inline]
    pub fn new(cpu: &CpuState) -> Self {
        Self {
            rcx: cpu.get(Register::Rcx),
            rdx: cpu.get(Register::Rdx),
            r8: cpu.get(Register::R8),
            r9: cpu.get(Register::R9),
            rsp: cpu.get(Register::Rsp),
        }
    }

    pub fn get(&self, index: usize, memory: &GuestMemory) -> Result<u64, MemoryError> {
        match index {
            0 => Ok(self.rcx),
            1 => Ok(self.rdx),
            2 => Ok(self.r8),
            3 => Ok(self.r9),
            n => {
                let stack_offset = ((n - 4) as u64)
                    .checked_mul(8)
                    .and_then(|offset| offset.checked_add(40))
                    .ok_or(MemoryError::Overflow)?;
                let addr = self
                    .rsp
                    .checked_add(stack_offset)
                    .ok_or(MemoryError::Overflow)?;
                memory.read_u64(addr)
            }
        }
    }
}

/// Drop the leading interface object (`this`) from a method call.
///
/// The four register arguments shift left by one; the stack pointer advances
/// by one slot so later stack arguments stay aligned with the shared handler.
/// `arity` is the number of arguments the shared handler consumes, so the
/// first stack argument is read only when the handler actually takes a fifth
/// argument. A call that passes fewer arguments than the handler requires is
/// never zero-filled: the read faults and the fault reaches the caller.
fn method_arguments(
    args: &Win64Args,
    memory: &GuestMemory,
    arity: u8,
) -> Result<Win64Args, ExitReason> {
    let r9 = if arity >= 4 {
        args.get(4, memory).map_err(ExitReason::MemoryFault)?
    } else {
        // No handler argument lives here. Clear it so an object pointer from
        // the method frame never reaches a shared handler by accident.
        0
    };
    Ok(Win64Args {
        rcx: args.rdx,
        rdx: args.r8,
        r8: args.r9,
        r9,
        rsp: args
            .rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
    })
}

/// Handler for a typed guest service.
/// Returns Ok(ret_val) to be placed into RAX, or Err(reason) to halt/fault execution.
///
/// Handlers are shared so an interface-slot entry can reuse the exact same
/// implementation as its named export without duplicating the closure.
pub type ServiceHandler = Arc<
    dyn Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason> + Send + Sync,
>;

/// Handler for a service that touches guest memory only through the
/// region-locked [`SharedMemory`] accessors. When a descriptor has one,
/// dispatch runs it without an exclusive window, so other guest slices keep
/// executing; a service that mutates the region table must stay on
/// [`ServiceHandler`].
pub(crate) type SharedServiceHandler = Arc<
    dyn for<'a> Fn(&Win64Args, &mut CpuState, &SharedMemory<'a>) -> Result<u64, ExitReason>
        + Send
        + Sync,
>;

/// Checks the interface object a slot was called on before dispatch.
///
/// `Ok(())` admits the call. `Err(value)` is placed in RAX and returned to the
/// caller without running the shared handler, so an interface object this
/// service does not own can never reach a named-export implementation.
pub(crate) type MethodGuard = Arc<dyn Fn(u64, &GuestMemory) -> Result<(), u64> + Send + Sync>;

/// One interface-slot binding: how many arguments follow `this`, and the check
/// that the object belongs to this service.
pub(crate) struct MethodEntry {
    pub(crate) arity: u8,
    pub(crate) guard: MethodGuard,
}

/// The guest-visible value written for one import slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotBinding {
    /// A dispatch trampoline the engine intercepts before execution.
    Function {
        trampoline: u64,
        service_index: usize,
    },
    /// The address of a service-owned variable cell.
    Data { address: u64, service_index: usize },
}

impl SlotBinding {
    /// The eight-byte value stored in the import slot.
    pub fn address(self) -> u64 {
        match self {
            Self::Function { trampoline, .. } => trampoline,
            Self::Data { address, .. } => address,
        }
    }
}

/// Provider of the guest address of a data import's variable cell. The CRT
/// variables live behind the same state the modern accessors use, so the
/// provider allocates or finds the cell through it; the address is stable
/// once handed out, and the cell's content can still change as the CRT
/// startup runs.
pub type DataProvider = Box<dyn Fn(&mut GuestMemory) -> Result<u64, MemoryError> + Send + Sync>;
/// Opt-in providers whose entire allocation/cache state lives in GuestMemory.
/// A function pointer avoids sharing closure-captured host caches across a
/// transactional runtime preparation. Implementations must not mutate globals.
pub(crate) type RuntimeDataProvider = fn(&mut GuestMemory) -> Result<u64, MemoryError>;

/// Scope of a registered handler's implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceStatus {
    Implemented,
    Partial,
    Stub,
}

impl ServiceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Partial => "partial",
            Self::Stub => "stub",
        }
    }
}

/// Why an import was recorded as a diagnostic. This reports unsupported
/// contracts; it is deliberately not a service status and never contributes to
/// implemented-service coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportDiagnosticStatus {
    /// No binding exists for the exact import key.
    Missing,
    /// An explicitly registered unsupported service was invoked. Its own
    /// handler still decides the guest result; no value is synthesized here.
    UnsupportedStub,
}

impl ImportDiagnosticStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::UnsupportedStub => "unsupported-stub",
        }
    }
}

/// One structured import diagnostic, recorded separately from the service
/// registry so coverage accounting stays independent of observed failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDiagnostic {
    /// Requested module spelling, exactly as written in the import descriptor.
    pub module: String,
    /// Requested symbol display: a name or an `Ordinal#n` spelling.
    pub symbol: String,
    /// Whether the request was a name or an ordinal.
    pub kind: ImportKind,
    /// Owning image file name when the consuming image is known. A standalone
    /// PE has no package identity, so this is `None` in that path.
    pub image: Option<String>,
    /// Import address table RVA when the entry came from a PE import table.
    pub iat_rva: Option<u32>,
    /// Why the import was recorded.
    pub status: ImportDiagnosticStatus,
}

/// Shareable log of structured import diagnostics. A caller can keep a handle
/// while moving the registry into startup, then read what the loader observed.
#[derive(Default)]
struct ImportDiagnosticState {
    entries: Vec<Arc<ImportDiagnostic>>,
    /// One immutable diagnostic per stub service index. Its fields never
    /// change, so repeats share the allocation instead of cloning both name
    /// strings on every call.
    stubs: HashMap<usize, Arc<ImportDiagnostic>>,
}

#[derive(Clone, Default)]
pub struct ImportDiagnosticLog(Arc<Mutex<ImportDiagnosticState>>);

impl ImportDiagnosticLog {
    /// Snapshot the recorded diagnostics in observation order.
    pub fn snapshot(&self) -> Vec<ImportDiagnostic> {
        self.0
            .lock()
            .expect("import diagnostics")
            .entries
            .iter()
            .map(|diagnostic| (**diagnostic).clone())
            .collect()
    }

    /// Remove recorded diagnostics; registrations are unaffected.
    pub fn clear(&self) {
        self.0.lock().expect("import diagnostics").entries.clear();
    }

    fn record(&self, diagnostic: ImportDiagnostic) {
        self.record_shared(Arc::new(diagnostic));
    }

    /// Record an already built diagnostic. A repeated observation shares one
    /// immutable entry, so the per-call path clones a refcount.
    fn record_shared(&self, diagnostic: Arc<ImportDiagnostic>) {
        self.0
            .lock()
            .expect("import diagnostics")
            .entries
            .push(diagnostic);
    }

    /// Record an explicit-unsupported-stub invocation. The diagnostic is
    /// built on the first call for `index` and shared afterwards, so the hot
    /// stub path performs no string allocation.
    fn record_stub(&self, index: usize, descriptor: &ServiceDescriptor) {
        let mut state = self.0.lock().expect("import diagnostics");
        let diagnostic = {
            let entry = state.stubs.entry(index).or_insert_with(|| {
                Arc::new(ImportDiagnostic {
                    module: descriptor.module.clone(),
                    symbol: descriptor.symbol.clone(),
                    kind: descriptor.kind,
                    image: None,
                    iat_rva: None,
                    status: ImportDiagnosticStatus::UnsupportedStub,
                })
            });
            Arc::clone(entry)
        };
        state.entries.push(diagnostic);
    }
}

/// Registration entry for an imported symbol.
pub struct ServiceDescriptor {
    pub module: String,
    /// Display form of the canonical symbol. Use [`Self::kind`] together with
    /// this field for identity: a name spelled `Ordinal#7` and ordinal 7 have
    /// the same display form but are different imports.
    pub symbol: String,
    /// Whether the canonical registration key is a symbolic name or an ordinal.
    pub kind: ImportKind,
    pub handler: ServiceHandler,
    /// Optional region-locked implementation of the same service. Dispatch
    /// uses it instead of taking an exclusive window; only services that
    /// never mutate the region table may set it.
    pub(crate) shared_handler: Option<SharedServiceHandler>,
    pub status: ServiceStatus,
    /// Whether the status came from an explicit status argument or a later
    /// [`ImportRegistry::set_status`] call. [`ImportRegistry::register`] uses
    /// `implemented` as its default and leaves this false so audits can tell
    /// that default apart from a reviewed status.
    pub status_explicit: bool,
    /// Whether binding writes the address of a data cell rather than a dispatch
    /// trampoline. This metadata does not change how a function is dispatched.
    pub data_import: bool,
    /// Whether dispatch hands control flow to the service instead of returning
    /// through the ordinary Win64 nonvolatile-register contract.
    pub context_service: bool,
}

impl ServiceDescriptor {
    /// Reconstruct the exact typed canonical import key for this descriptor.
    pub fn import_name(&self) -> ImportName {
        match self.kind {
            ImportKind::Name => ImportName::Name(self.symbol.clone()),
            ImportKind::Ordinal => ImportName::Ordinal(
                self.symbol
                    .strip_prefix("Ordinal#")
                    .and_then(|digits| digits.parse::<u16>().ok())
                    .expect("ordinal descriptor symbol"),
            ),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct DynamicTrampolines(Arc<TrampolineTable>);

impl DynamicTrampolines {
    pub(crate) fn revoke(&self, indices: impl Iterator<Item = usize>) {
        for index in indices {
            self.0.revoke(index);
        }
    }

    pub(crate) fn expose(&self, index: usize) -> u64 {
        self.0.expose(index);
        trampoline_address(index)
    }

    fn contains_index(&self, index: usize) -> bool {
        self.0.contains(index)
    }

    fn get(&self, address: u64) -> Option<usize> {
        let index = trampoline_index(address)?;
        self.contains_index(index).then_some(index)
    }

    /// Test hook: how many times a writer took the table's write lock.
    #[cfg(test)]
    pub(crate) fn write_acquisitions(&self) -> usize {
        self.0
            .write_acquisitions
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Whether a service index was handed out as a dispatch trampoline.
///
/// Every trampoline address is `IMPORT_TRAMPOLINE_BASE_VA + index *
/// IMPORT_TRAMPOLINE_STRIDE` for a service index, so the address is not
/// stored: the index is derived from the offset and this dense table records
/// whether that index was exposed. Service indices only grow, so the table is
/// a bitmap that readers load without any lock; writers are serialized
/// separately and publish bits with atomics.
///
/// Storage is a linked list of fixed chunks that are never freed while the
/// table lives. A writer may append a chunk, but a reader that already holds
/// a chunk pointer can always finish its lookup, and a bit it reads is either
/// the old or the new value, never torn. Chunks are released only when the
/// whole table drops, after every reader's `Arc` is gone.
pub(crate) struct TrampolineTable {
    head: AtomicPtr<TrampolineChunk>,
    write: Mutex<WriterState>,
    /// Test hook: writer lock acquisitions, so a test can prove that the
    /// per-call lookup path never takes one.
    #[cfg(test)]
    write_acquisitions: std::sync::atomic::AtomicUsize,
}

struct WriterState {
    /// Address of the last published chunk (0 when none), so appending is O(1).
    tail: usize,
    chunks: usize,
}

const TRAMPOLINE_CHUNK_WORDS: usize = 256;
const TRAMPOLINE_CHUNK_BITS: usize = TRAMPOLINE_CHUNK_WORDS * 64;

struct TrampolineChunk {
    words: [AtomicU64; TRAMPOLINE_CHUNK_WORDS],
    next: AtomicPtr<TrampolineChunk>,
}

impl TrampolineChunk {
    fn allocate() -> *mut Self {
        Box::into_raw(Box::new(Self {
            words: std::array::from_fn(|_| AtomicU64::new(0)),
            next: AtomicPtr::new(std::ptr::null_mut()),
        }))
    }
}

impl Default for TrampolineTable {
    fn default() -> Self {
        Self {
            head: AtomicPtr::new(std::ptr::null_mut()),
            write: Mutex::new(WriterState { tail: 0, chunks: 0 }),
            #[cfg(test)]
            write_acquisitions: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl Drop for TrampolineTable {
    fn drop(&mut self) {
        let mut chunk = *self.head.get_mut();
        while !chunk.is_null() {
            // SAFETY: drop has exclusive access, so no reader or writer can
            // still observe the list; each chunk was allocated by
            // `TrampolineChunk::allocate` and is freed exactly once here.
            let next = unsafe { (*chunk).next.load(Ordering::Relaxed) };
            unsafe { drop(Box::from_raw(chunk)) };
            chunk = next;
        }
    }
}

impl TrampolineTable {
    fn lock_writer(&self) -> std::sync::MutexGuard<'_, WriterState> {
        #[cfg(test)]
        self.write_acquisitions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.write.lock().expect("dynamic service trampolines")
    }

    /// The bit word holding `index`, if its chunk has been published.
    fn word(&self, index: usize) -> Option<&AtomicU64> {
        let word = index / 64;
        let chunk_index = word / TRAMPOLINE_CHUNK_WORDS;
        let mut chunk = self.head.load(Ordering::Acquire);
        for _ in 0..chunk_index {
            if chunk.is_null() {
                return None;
            }
            // SAFETY: chunks live as long as the table, and `next` is
            // published with a release store before a reader can reach it.
            chunk = unsafe { (*chunk).next.load(Ordering::Acquire) };
        }
        if chunk.is_null() {
            return None;
        }
        // SAFETY: as above; the chunk list is append-only until drop.
        Some(unsafe { &(*chunk).words[word % TRAMPOLINE_CHUNK_WORDS] })
    }

    /// Append chunks until `index` has storage. Caller holds the write lock.
    fn ensure_chunk(&self, index: usize, writer: &mut WriterState) {
        let needed = index / TRAMPOLINE_CHUNK_BITS + 1;
        while writer.chunks < needed {
            let chunk = TrampolineChunk::allocate();
            if writer.tail == 0 {
                self.head.store(chunk, Ordering::Release);
            } else {
                // SAFETY: `tail` is a chunk owned by this table and the write
                // lock keeps it alive while we link the new one.
                unsafe {
                    (*(writer.tail as *mut TrampolineChunk))
                        .next
                        .store(chunk, Ordering::Release)
                };
            }
            writer.tail = chunk as usize;
            writer.chunks += 1;
        }
    }

    fn expose(&self, index: usize) {
        {
            let mut writer = self.lock_writer();
            self.ensure_chunk(index, &mut writer);
        }
        let word = self.word(index).expect("chunk published for index");
        word.fetch_or(1u64 << (index % 64), Ordering::Release);
    }

    fn revoke(&self, index: usize) {
        let _writer = self.lock_writer();
        if let Some(word) = self.word(index) {
            word.fetch_and(!(1u64 << (index % 64)), Ordering::Release);
        }
    }

    fn contains(&self, index: usize) -> bool {
        self.word(index)
            .is_some_and(|word| word.load(Ordering::Acquire) & (1u64 << (index % 64)) != 0)
    }

    fn get(&self, address: u64) -> Option<usize> {
        let index = trampoline_index(address)?;
        self.contains(index).then_some(index)
    }
}

/// Service index encoded by `address`, when it is trampoline-shaped.
fn trampoline_index(address: u64) -> Option<usize> {
    let offset = address.checked_sub(IMPORT_TRAMPOLINE_BASE_VA)?;
    if offset % IMPORT_TRAMPOLINE_STRIDE != 0 {
        return None;
    }
    usize::try_from(offset / IMPORT_TRAMPOLINE_STRIDE).ok()
}

fn trampoline_address(index: usize) -> u64 {
    IMPORT_TRAMPOLINE_BASE_VA + index as u64 * IMPORT_TRAMPOLINE_STRIDE
}

pub(crate) const CALLBACK_RETURN: u64 = IMPORT_TRAMPOLINE_BASE_VA - IMPORT_TRAMPOLINE_STRIDE;
/// Return address placed under a process entry point. Reaching it ends the
/// process with EAX as its exit status.
pub const ENTRY_RETURN: u64 = CALLBACK_RETURN - IMPORT_TRAMPOLINE_STRIDE;
/// The 4 KiB page that holds [`ENTRY_RETURN`] and the callback return
/// address. The engine intercepts those two addresses before it executes
/// anything there, so startup reserves the page: guest code mapped over it
/// would never run.
pub const RETURN_SENTINEL_PAGE: u64 = ENTRY_RETURN & !0xFFF;
const _: () = assert!(CALLBACK_RETURN & !0xFFF == RETURN_SENTINEL_PAGE);
/// Nested guest callbacks allowed in one guest thread.
const MAX_CALLBACK_DEPTH: usize = 32;

fn callback_depth_limit_reached(memory: &GuestMemory, teb: u64) -> bool {
    // The total bounds every thread's depth, even with nested callbacks.
    let frames = &memory.callback_frames;
    frames.len() >= MAX_CALLBACK_DEPTH
        && frames
            .range((teb, 0)..=(teb, u64::MAX))
            .nth(MAX_CALLBACK_DEPTH - 1)
            .is_some()
}

#[derive(Clone, Copy)]
pub(crate) struct GuestCallback {
    pub(crate) entry: u64,
    pub(crate) context: u64,
    pub(crate) cancelled: bool,
}

/// What a callback-driven service does next.
pub(crate) enum CallbackStep {
    /// Call guest code at `entry` with the four Win64 integer register arguments.
    Call { entry: u64, args: [u64; 4] },
    /// Return `value` in RAX to the service's caller.
    Return(u64),
}

/// A service that calls guest code one or more times before it returns.
pub(crate) trait CallbackTask: Send {
    /// True only if every call for the task's lifetime uses registers alone.
    /// The dispatcher caches this before sharing the task across frames.
    fn register_only(&self) -> bool {
        false
    }

    /// Additional Win64 integer argument slots for the next guest call.
    /// Existing tasks use only the four register arguments; the fixed task
    /// frame reserves five stack-argument slots (bytes 40..80).
    fn stack_arguments(&self) -> &[u64] {
        &[]
    }

    /// Continue after the previous guest callback returned `result` in RAX.
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason>;
}

/// How a callback-driven service begins: return at once, or call guest code
/// and continue in a task.
pub(crate) enum CallbackStart {
    Return(u64),
    Call {
        task: Box<dyn CallbackTask>,
        entry: u64,
        args: [u64; 4],
    },
}

/// Starts a callback service. The last argument is the address of 16 bytes of
/// guest stack the service owns until it returns.
type TaskStart = Arc<
    dyn Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
        + Send
        + Sync,
>;

/// Stack the dispatcher reserves below the caller's return address for a
/// callback frame: the callback's return address, its 32-byte home area,
/// five Win64 stack arguments and 32 bytes of service scratch. 120 keeps the
/// callback entry RSP at 8 modulo 16, as after a CALL.
const TASK_FRAME: u64 = 120;
const TASK_SCRATCH: u64 = 80;

/// Resolve the first Win64 callback stack argument from the service scratch address.
pub(crate) fn callback_first_stack_argument(scratch: u64) -> Result<u64, MemoryError> {
    scratch
        .checked_sub(TASK_SCRATCH - 40)
        .ok_or(MemoryError::Overflow)
}

// Comparator callbacks repeatedly remove and reinsert the same frame. Keep
// the saved registers in the task allocation so the tree moves one pointer.
pub(crate) type CallbackFrame = Arc<CallbackState>;

pub(crate) struct CallbackState {
    register_only: bool,
    resume: u64,
    preserved: Nonvolatile,
    task: Option<Mutex<Box<dyn CallbackTask>>>,
    /// RSP to restore when a task returns to its caller.
    after: u64,
}

impl CallbackState {
    /// Diagnostics: the guest context this frame resumes and the RSP it
    /// restores, as the dispatcher applies them on a task return.
    pub(crate) fn resume_context(&self) -> (u64, u64) {
        (self.resume, self.after)
    }
}

/// Registry for resolving and binding import symbols to guest trampoline VAs.
pub struct ImportRegistry {
    image_providers: std::collections::BTreeSet<String>,
    /// Set by the standard services so a call can end the caller's turn.
    pub(crate) hooks: Option<Arc<crate::services::threads::SchedulerHooks>>,
    // (lower-case module, name) -> service index. Symbol names keep their case.
    services: HashMap<(String, ImportName), usize>,
    handlers: Vec<ServiceDescriptor>,
    /// Callback-task start per service index; `None` for ordinary services.
    callback_tasks: Vec<Option<TaskStart>>,
    /// Interface-slot services: their first guest argument is an interface
    /// object (`this`). Dispatch validates that object, removes the argument,
    /// then runs the shared named-export handler, so one implementation backs
    /// both entry points without a second copy. Indexed like `handlers`.
    method_services: Vec<Option<MethodEntry>>,
    /// Services that set the whole CPU state themselves, such as exception
    /// dispatch entering a guest handler or installing an unwind target.
    /// One flag per service index.
    context_services: Vec<bool>,
    /// Services that are data objects, not functions: binding writes the
    /// variable cell's address into the IAT slot instead of a trampoline.
    data_providers: HashMap<usize, DataProvider>,
    runtime_data_providers: HashMap<usize, RuntimeDataProvider>,
    dynamic_trampolines: DynamicTrampolines,
    trampoline_to_service: TrampolineTable, // service index -> bound trampoline
    /// Module identity/export catalog owned by this service registry. Kernel32
    /// initializes its built-in portion during service registration; the
    /// dynamic half is crate-internal and per registry, not process-global.
    pub(crate) module_catalog: crate::services::modules::ModuleCatalog,
    /// Structured import diagnostics observed through this registry. Kept
    /// separate from `handlers` so an observed failure never counts as a
    /// registered or implemented service.
    diagnostics: ImportDiagnosticLog,
}

impl Default for ImportRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ImportRegistry {
    pub fn new() -> Self {
        Self {
            image_providers: Default::default(),
            hooks: None,
            services: HashMap::new(),
            handlers: Vec::new(),
            callback_tasks: Vec::new(),
            method_services: Default::default(),
            context_services: Default::default(),
            data_providers: HashMap::new(),
            runtime_data_providers: HashMap::new(),
            trampoline_to_service: TrampolineTable::default(),
            dynamic_trampolines: DynamicTrampolines::default(),
            module_catalog: crate::services::modules::ModuleCatalog::default(),
            diagnostics: ImportDiagnosticLog::default(),
        }
    }

    /// Construct a registry with explicit guest-image ownership.
    ///
    /// Reservations must be chosen before host service registration,
    /// module catalog construction, or import binding. The caller must
    /// still admit the actual image into the provisioned module store.
    pub fn with_image_providers(
        modules: &[&str],
    ) -> Result<Self, crate::module_graph::FileNameError> {
        let mut registry = Self::new();

        for module in modules {
            crate::module_graph::validate_file_name(module)?;
            registry.image_providers.insert(module.to_ascii_lowercase());
        }

        Ok(registry)
    }

    pub fn is_image_provider(&self, module: &str) -> bool {
        self.image_providers.contains(&module.to_ascii_lowercase())
    }

    fn check_provider(&self, module: &str, name: &ImportName) -> Result<(), RegistryError> {
        if self.is_image_provider(module) {
            return Err(RegistryError::ImageProviderSelected {
                module: module.to_owned(),
                symbol: name.to_string(),
            });
        }

        Ok(())
    }

    fn record_diagnostic(&self, diagnostic: ImportDiagnostic) {
        self.diagnostics.record(diagnostic);
    }

    /// Record one explicit-unsupported-stub invocation. The diagnostic is
    /// built once per service index and then shared, so the hot stub path
    /// does no string allocation; only a snapshot materializes owned copies.
    fn record_stub_diagnostic(&self, index: usize, descriptor: &ServiceDescriptor) {
        self.diagnostics.record_stub(index, descriptor);
    }

    /// Snapshot of structured import diagnostics recorded by this registry, in
    /// observation order. Missing imports are recorded at binding time; an
    /// explicitly registered unsupported service is recorded when invoked.
    /// Diagnostics are not service registrations and do not change binding.
    pub fn diagnostics(&self) -> Vec<ImportDiagnostic> {
        self.diagnostics.snapshot()
    }

    /// Shareable handle to the same diagnostics. Keep it before moving the
    /// registry into startup to inspect what the loader observed afterwards.
    pub fn diagnostic_log(&self) -> ImportDiagnosticLog {
        self.diagnostics.clone()
    }

    /// Remove previously recorded diagnostics. A later binding attempt starts
    /// with a clean observation log; service registrations are unaffected.
    pub fn clear_diagnostics(&self) {
        self.diagnostics.clear();
    }

    /// The one lookup used by binding, inspection and reports. Module names
    /// compare without case, as Windows does; symbol names are exact. API sets
    /// resolve only through registered aliases.
    pub fn resolve(&self, module: &str, name: &ImportName) -> Option<&ServiceDescriptor> {
        self.index(module, name).map(|index| &self.handlers[index])
    }

    fn index(&self, module: &str, name: &ImportName) -> Option<usize> {
        self.services
            .get(&(module.to_ascii_lowercase(), name.clone()))
            .copied()
    }

    /// Callback-task start registered for a service index.
    fn callback_task(&self, index: usize) -> Option<&TaskStart> {
        self.callback_tasks.get(index).and_then(Option::as_ref)
    }

    fn has_callback_task(&self, index: usize) -> bool {
        self.callback_task(index).is_some()
    }

    fn set_callback_task(&mut self, index: usize, start: TaskStart) {
        if self.callback_tasks.len() <= index {
            self.callback_tasks.resize_with(index + 1, || None);
        }
        self.callback_tasks[index] = Some(start);
    }

    /// Interface-slot binding registered for a service index.
    fn method_entry(&self, index: usize) -> Option<&MethodEntry> {
        self.method_services.get(index).and_then(Option::as_ref)
    }

    fn set_method_entry(&mut self, index: usize, entry: MethodEntry) {
        if self.method_services.len() <= index {
            self.method_services.resize_with(index + 1, || None);
        }
        self.method_services[index] = Some(entry);
    }

    fn is_context_service(&self, index: usize) -> bool {
        self.context_services.get(index).copied().unwrap_or(false)
    }

    fn mark_context_service(&mut self, index: usize) {
        if self.context_services.len() <= index {
            self.context_services.resize(index + 1, false);
        }
        self.context_services[index] = true;
    }

    pub(crate) fn dynamic_trampolines(&self) -> DynamicTrampolines {
        self.dynamic_trampolines.clone()
    }

    #[cfg(test)]
    pub(crate) fn descriptor_at_trampoline(&self, address: u64) -> Option<&ServiceDescriptor> {
        let index = self.dynamic_trampolines.get(address)?;
        self.handlers.get(index)
    }

    pub(crate) fn service_index(&self, module: &str, symbol: &str) -> Option<usize> {
        self.index(module, &ImportName::Name(symbol.to_owned()))
    }

    /// Named aliases that `module` holds for services of other modules.
    pub(crate) fn aliased_exports(
        &self,
        module: &str,
    ) -> impl Iterator<Item = (&ImportName, usize)> {
        self.services
            .iter()
            .filter_map(move |((key, name), &index)| {
                let descriptor = &self.handlers[index];
                (key == module
                    && descriptor.module != *key
                    && descriptor.status != ServiceStatus::Stub)
                    .then_some((name, index))
            })
    }

    pub(crate) fn canonical_exports(
        &self,
        module: &str,
    ) -> impl Iterator<Item = (&ImportName, usize)> {
        self.services
            .iter()
            .filter_map(move |((key, name), &index)| {
                let descriptor = &self.handlers[index];
                (key == module
                    && descriptor.module == *key
                    && descriptor.status != ServiceStatus::Stub)
                    .then_some((name, index))
            })
    }

    fn check_key(module: &str, name: &ImportName) -> Result<(), RegistryError> {
        let printable = |text: &str| {
            !text.is_empty()
                && text.len() <= MAX_NAME_LEN
                && text.bytes().all(|b| b.is_ascii_graphic())
        };
        let valid = printable(module)
            && match name {
                ImportName::Name(symbol) => printable(symbol),
                ImportName::Ordinal(_) => true,
            };
        if valid {
            Ok(())
        } else {
            Err(RegistryError::InvalidName {
                module: module.to_owned(),
                symbol: name.to_string(),
            })
        }
    }

    /// Check whether the exact import key has a binding, including stub handlers.
    pub fn has_binding(&self, module: &str, symbol: &str) -> bool {
        self.service_index(module, symbol).is_some()
    }

    /// Check whether an exact typed import key has a binding. Unlike
    /// [`Self::has_binding`], this preserves the distinction between an ordinal
    /// and a named export that happens to be spelled like an ordinal.
    pub fn has_binding_key(&self, module: &str, name: &ImportName) -> bool {
        self.index(module, name).is_some()
    }

    /// Register a host-provided guest service under a name or an ordinal.
    /// The caller passes a status explicitly, so it is marked as such.
    pub fn try_register(
        &mut self,
        module: &str,
        name: ImportName,
        status: ServiceStatus,
        handler: ServiceHandler,
    ) -> Result<(), RegistryError> {
        self.try_register_inner(module, name, status, true, handler)
    }

    fn try_register_inner(
        &mut self,
        module: &str,
        name: ImportName,
        status: ServiceStatus,
        status_explicit: bool,
        handler: ServiceHandler,
    ) -> Result<(), RegistryError> {
        Self::check_key(module, &name)?;
        self.check_provider(module, &name)?;
        let key = (module.to_ascii_lowercase(), name);
        if self.services.contains_key(&key) {
            return Err(RegistryError::Duplicate {
                module: key.0,
                symbol: key.1.to_string(),
            });
        }
        let index = self.handlers.len();
        self.handlers.push(ServiceDescriptor {
            module: key.0.clone(),
            symbol: key.1.to_string(),
            kind: key.1.kind(),
            handler,
            shared_handler: None,
            status,
            status_explicit,
            data_import: false,
            context_service: false,
        });
        self.services.insert(key, index);
        Ok(())
    }

    /// Register a named service.
    ///
    /// The status defaults to `implemented` and is marked as implicit. Use
    /// [`Self::register_with_status`] or [`Self::set_status`] to record a
    /// reviewed status.
    ///
    /// # Panics
    ///
    /// If the name is invalid or already registered, so that one host module
    /// cannot silently replace another's service.
    pub fn register<F>(&mut self, module: &str, symbol: &str, handler: F)
    where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
            + Send
            + Sync
            + 'static,
    {
        self.register_inner(module, symbol, ServiceStatus::Implemented, false, handler);
    }

    fn register_inner<F>(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        status_explicit: bool,
        handler: F,
    ) where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
            + Send
            + Sync
            + 'static,
    {
        let name = ImportName::Name(symbol.to_owned());
        if let Err(error) =
            self.try_register_inner(module, name, status, status_explicit, Arc::new(handler))
        {
            panic!("{error}");
        }
    }

    // PHOENIX XCVIII: replace only an exact plain synthetic stub, never a
    // working service, alias, data export, callback or selected image provider.
    pub(crate) fn xcviii_register_or_replace_stub<F>(
        &mut self,
        module: &str,
        symbol: &str,
        handler: F,
    ) -> bool
    where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
            + Send
            + Sync
            + 'static,
    {
        let name = ImportName::Name(symbol.to_owned());
        if self.check_provider(module, &name).is_err() {
            return false;
        }
        if let Some(index) = self.service_index(module, symbol) {
            let d = &self.handlers[index];
            if d.module != module.to_ascii_lowercase()
                || d.symbol != symbol
                || d.status != ServiceStatus::Stub
                || !d.status_explicit
                || d.data_import
                || d.context_service
                || self.method_entry(index).is_some()
                || self.is_context_service(index)
                || self.has_callback_task(index)
            {
                return false;
            }
            let d = &mut self.handlers[index];
            d.handler = Arc::new(handler);
            d.status = ServiceStatus::Partial;
            d.status_explicit = true;
            true
        } else {
            self.try_register(module, name, ServiceStatus::Partial, Arc::new(handler))
                .is_ok()
        }
    }
}

include!("imports_parts/registration.rs");

include!("imports_parts/binding.rs");

include!("imports_parts/dispatch.rs");

/// Registers a Win64 callee must preserve (Microsoft x64 calling convention).
#[derive(Clone, PartialEq, Eq)]
struct Nonvolatile {
    gpr: [u64; 9],
    xmm: [u128; 10],
}

impl Nonvolatile {
    #[inline]
    fn of(cpu: &CpuState) -> Self {
        use Register::{R12, R13, R14, R15, Rbp, Rbx, Rdi, Rsi, Rsp};
        let mut xmm = [0; 10];
        xmm.copy_from_slice(&cpu.xmm[6..]);
        Self {
            gpr: [Rbx, Rbp, Rdi, Rsi, Rsp, R12, R13, R14, R15].map(|register| cpu.get(register)),
            xmm,
        }
    }

    /// Compare against the live CPU without materializing a second copy.
    #[inline]
    fn matches(&self, cpu: &CpuState) -> bool {
        use Register::{R12, R13, R14, R15, Rbp, Rbx, Rdi, Rsi, Rsp};
        self.gpr == [Rbx, Rbp, Rdi, Rsi, Rsp, R12, R13, R14, R15].map(|register| cpu.get(register))
            && self.xmm == cpu.xmm[6..]
    }
}

/// RVA and size of the import directory, if the image has one.
pub fn find_import_directory(bytes: &[u8]) -> Option<(u32, u32)> {
    let field = |offset: usize, len: usize| bytes.get(offset..offset.checked_add(len)?);
    let u32_at = |offset| Some(u32::from_le_bytes(field(offset, 4)?.try_into().ok()?));
    let coff = (u32_at(0x3C)? as usize).checked_add(4)?;
    let optional = coff.checked_add(20)?;
    let optional_len = u16::from_le_bytes(field(coff + 16, 2)?.try_into().ok()?);
    // The import directory is data directory 1, at offset 120.
    if optional_len < 128 || u32_at(optional.checked_add(108)?)? < 2 {
        return None;
    }
    let rva = u32_at(optional.checked_add(120)?)?;
    let size = u32_at(optional.checked_add(124)?)?;
    (rva != 0).then_some((rva, size))
}

include!("imports_parts/tests.rs");
