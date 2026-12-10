// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest Import Table Binder and Host Service Dispatch Boundary for Xenora X15.
//!
//! Maps guest PE IAT (Import Address Table) entries to synthetic dispatch thunks,
//! validating the Windows x64 ABI calling convention and dispatching calls to typed
//! guest services without exposing raw host function pointers.

use crate::cpu::{CpuState, ExitReason, Register};
use crate::import_table::{ImportKind, ImportName, ImportTableError, MAX_NAME_LEN, parse_imports};
use crate::memory::{GuestMemory, MemoryError};
use crate::pe::ParsedPe;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

/// Base virtual address range reserved for synthetic guest import dispatch trampolines.
pub const IMPORT_TRAMPOLINE_BASE_VA: u64 = 0x0000_0007_F000_0000;
pub const IMPORT_TRAMPOLINE_STRIDE: u64 = 16;
const SERVICE_PROVENANCE_CAP: usize = 32;

fn service_provenance_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_NULL_FAULT_TRACE").is_some()
            || std::env::var_os("XENORA_FAULT_TRACE").is_some()
    })
}

/// Opt-in trace flags are enabled by any present value except exactly "0";
/// unset or "0" means off. Parsed once and cached so the per-service-call
/// dispatch path pays one atomic load instead of an environment lookup.
fn trace_flag_enabled(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| value.as_os_str() != "0")
}

fn service_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| trace_flag_enabled("XENORA_SERVICE_TRACE"))
}

fn cxciii_graphics_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| trace_flag_enabled("XENORA_CXCIII_GRAPHICS_TRACE"))
}

fn config_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| trace_flag_enabled("XENORA_CONFIG_TRACE"))
}

fn fault_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| trace_flag_enabled("XENORA_FAULT_TRACE"))
}

std::thread_local! {
    static SERVICE_PROVENANCE_RING: std::cell::RefCell<std::collections::VecDeque<String>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
}

fn record_service_provenance(
    module: &str,
    symbol: &str,
    ret_addr: u64,
    args: &Win64Args,
    rax: u64,
) {
    if !service_provenance_enabled() {
        return;
    }
    SERVICE_PROVENANCE_RING.with(|ring| {
        let mut ring = ring.borrow_mut();
        if ring.len() == SERVICE_PROVENANCE_CAP {
            ring.pop_front();
        }
        ring.push_back(format!(
            "module={module} symbol={symbol} ret={ret_addr:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} rax={rax:#x}",
            args.rcx, args.rdx, args.r8, args.r9
        ));
    });
}

pub(crate) fn dump_service_provenance() -> Vec<String> {
    SERVICE_PROVENANCE_RING.with(|ring| ring.borrow().iter().cloned().collect())
}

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
#[derive(Clone, Default)]
pub struct ImportDiagnosticLog(Arc<Mutex<Vec<ImportDiagnostic>>>);

impl ImportDiagnosticLog {
    /// Snapshot the recorded diagnostics in observation order.
    pub fn snapshot(&self) -> Vec<ImportDiagnostic> {
        self.0.lock().expect("import diagnostics").clone()
    }

    /// Remove recorded diagnostics; registrations are unaffected.
    pub fn clear(&self) {
        self.0.lock().expect("import diagnostics").clear();
    }

    fn record(&self, diagnostic: ImportDiagnostic) {
        self.0.lock().expect("import diagnostics").push(diagnostic);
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
pub(crate) struct DynamicTrampolines(Arc<RwLock<HashMap<u64, usize>>>);

impl DynamicTrampolines {
    pub(crate) fn revoke(&self, indices: impl Iterator<Item = usize>) {
        let mut entries = self.0.write().expect("dynamic service trampolines");
        for index in indices {
            entries.remove(&trampoline_address(index));
        }
    }

    pub(crate) fn expose(&self, index: usize) -> u64 {
        let address = trampoline_address(index);
        self.0
            .write()
            .expect("dynamic service trampolines")
            .insert(address, index);
        address
    }

    fn get(&self, address: u64) -> Option<usize> {
        if address < IMPORT_TRAMPOLINE_BASE_VA {
            return None;
        }
        self.0
            .read()
            .expect("dynamic service trampolines")
            .get(&address)
            .copied()
    }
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

fn callback_depth(memory: &GuestMemory, teb: u64) -> usize {
    memory
        .callback_frames
        .range((teb, 0)..=(teb, u64::MAX))
        .count()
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
    scratch.checked_sub(TASK_SCRATCH - 40).ok_or(MemoryError::Overflow)
}

#[derive(Clone)]
pub(crate) struct CallbackFrame {
    resume: u64,
    preserved: Nonvolatile,
    task: Option<Arc<Mutex<Box<dyn CallbackTask>>>>,
    /// RSP to restore when a task returns to its caller.
    after: u64,
}

/// Registry for resolving and binding import symbols to guest trampoline VAs.
pub struct ImportRegistry {
    image_providers: std::collections::BTreeSet<String>,
    /// Set by the standard services so a call can end the caller's turn.
    pub(crate) hooks: Option<Arc<crate::services::threads::SchedulerHooks>>,
    // (lower-case module, name) -> service index. Symbol names keep their case.
    services: HashMap<(String, ImportName), usize>,
    handlers: Vec<ServiceDescriptor>,
    callback_tasks: HashMap<usize, TaskStart>,
    /// Interface-slot services: their first guest argument is an interface
    /// object (`this`). Dispatch validates that object, removes the argument,
    /// then runs the shared named-export handler, so one implementation backs
    /// both entry points without a second copy.
    method_services: HashMap<usize, MethodEntry>,
    /// Services that set the whole CPU state themselves, such as exception
    /// dispatch entering a guest handler or installing an unwind target.
    context_services: std::collections::HashSet<usize>,
    /// Services that are data objects, not functions: binding writes the
    /// variable cell's address into the IAT slot instead of a trampoline.
    data_providers: HashMap<usize, DataProvider>,
    runtime_data_providers: HashMap<usize, RuntimeDataProvider>,
    dynamic_trampolines: DynamicTrampolines,
    trampoline_to_service: HashMap<u64, usize>, // Trampoline VA -> service_index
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
            callback_tasks: HashMap::new(),
            method_services: Default::default(),
            context_services: Default::default(),
            data_providers: HashMap::new(),
            runtime_data_providers: HashMap::new(),
            trampoline_to_service: HashMap::new(),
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
    pub(crate) fn xcviii_register_or_replace_stub<F>(&mut self, module: &str, symbol: &str, handler: F) -> bool
    where F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason> + Send + Sync + 'static {
        let name = ImportName::Name(symbol.to_owned());
        if self.check_provider(module, &name).is_err() { return false; }
        if let Some(index) = self.service_index(module, symbol) {
            let d = &self.handlers[index];
            if d.module != module.to_ascii_lowercase() || d.symbol != symbol || d.status != ServiceStatus::Stub
                || !d.status_explicit || d.data_import || d.context_service
                || self.method_services.contains_key(&index) || self.context_services.contains(&index)
                || self.callback_tasks.contains_key(&index) {
                return false;
            }
            let d = &mut self.handlers[index];
            d.handler = Arc::new(handler);
            d.status = ServiceStatus::Partial;
            d.status_explicit = true;
            true
        } else {
            self.try_register(module, name, ServiceStatus::Partial, Arc::new(handler)).is_ok()
        }
    }

    /// Describe the canonical binding behind an import without calling it.
    pub fn binding(&self, module: &str, symbol: &str) -> Option<&ServiceDescriptor> {
        self.service_index(module, symbol)
            .map(|index| &self.handlers[index])
    }

    /// Resolve an exact typed import key to its service descriptor.
    pub fn binding_key(&self, module: &str, name: &ImportName) -> Option<&ServiceDescriptor> {
        self.index(module, name).map(|index| &self.handlers[index])
    }

    /// Service index of one resolution key, for runtime callers that bind
    /// through the shared dynamic-trampoline table instead of the registry.
    pub(crate) fn resolution_index(&self, module: &str, name: &ImportName) -> Option<usize> {
        self.index(module, name)
    }

    /// Test support: invoke the start closure of a callback-task service
    /// directly. Production dispatch goes through the frame machinery in
    /// [`ImportRegistry::dispatch`], which needs a guest stack; unit tests of
    /// service semantics only need the closure itself.
    #[cfg(test)]
    pub(crate) fn start_callback_task(
        &self,
        module: &str,
        name: &ImportName,
        args: &Win64Args,
        teb: u64,
        memory: &mut GuestMemory,
        scratch: u64,
    ) -> Result<CallbackStart, ExitReason> {
        let index = self.index(module, name).expect("callback task service");
        let start = self
            .callback_tasks
            .get(&index)
            .expect("registered callback task");
        start(args, teb, memory, scratch)
    }

    /// Iterate all canonical registered (module, symbol, status) tuples.
    ///
    /// Each entry is returned exactly once regardless of how many API-set alias
    /// keys point at the same underlying handler.
    pub fn iter_registered(&self) -> impl Iterator<Item = (&str, &str, ServiceStatus)> {
        self.handlers
            .iter()
            .map(|d| (d.module.as_str(), d.symbol.as_str(), d.status))
    }

    /// Iterate every canonical service descriptor exactly once. Unlike
    /// [`Self::iter_registered`], this exposes the descriptor's metadata, including
    /// whether its status was explicit.
    pub fn iter_service_descriptors(&self) -> impl Iterator<Item = &ServiceDescriptor> {
        self.handlers.iter()
    }

    /// Iterate every key that can resolve an import: canonical keys, named
    /// cross-module aliases, same-module aliases and ordinal aliases. The
    /// descriptor is the canonical service the key resolves to.
    pub fn iter_resolution_keys(
        &self,
    ) -> impl Iterator<Item = (&str, &ImportName, &ServiceDescriptor)> {
        self.services
            .iter()
            .map(|((module, name), &index)| (module.as_str(), name, &self.handlers[index]))
    }

    /// Return (alias_module_lowercase, symbol) pairs that resolve to a canonical handler
    /// in a different module.
    pub fn iter_aliases(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        // `services` maps (module_lc, symbol) -> handler_index.
        // An alias exists when module_lc != handlers[index].module.to_lowercase().
        self.services.iter().filter_map(|((mod_lc, name), &idx)| {
            let ImportName::Name(sym) = name else {
                return None;
            };
            let canonical_mod = self.handlers[idx].module.to_ascii_lowercase();
            if *mod_lc != canonical_mod {
                Some((
                    mod_lc.as_str(),
                    sym.as_str(),
                    self.handlers[idx].module.as_str(),
                ))
            } else {
                None
            }
        })
    }

    pub fn set_status(&mut self, module: &str, symbol: &str, status: ServiceStatus) {
        let index = self
            .service_index(module, symbol)
            .expect("registered service");
        self.handlers[index].status = status;
        self.handlers[index].status_explicit = true;
    }

    /// Register a named service with an explicit implementation status.
    ///
    /// # Panics
    ///
    /// As [`Self::register`].
    pub fn register_with_status<F>(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: F,
    ) where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
            + Send
            + Sync
            + 'static,
    {
        let name = ImportName::Name(symbol.to_owned());
        if let Err(error) = self.try_register(module, name, status, Arc::new(handler)) {
            panic!("{error}");
        }
    }

    /// Register a guest interface-slot entry that reuses the handler and
    /// callback task of an existing named export.
    ///
    /// The guest passes the interface object as the first argument. Dispatch
    /// validates that object with `guard`, removes the argument, then runs the
    /// shared handler, so the named export and the interface slot execute
    /// exactly the same implementation. `arity` is how many arguments the
    /// shared handler consumes after `this`. Returns the new service index.
    pub(crate) fn register_method_alias(
        &mut self,
        module: &str,
        symbol: &str,
        target_module: &str,
        target_symbol: &str,
        arity: u8,
        guard: MethodGuard,
    ) -> Result<usize, RegistryError> {
        let target = self
            .service_index(target_module, target_symbol)
            .ok_or_else(|| RegistryError::UnknownTarget {
                module: target_module.to_owned(),
                symbol: target_symbol.to_owned(),
            })?;
        let name = ImportName::Name(symbol.to_owned());
        Self::check_key(module, &name)?;
        self.check_provider(module, &name)?;
        let key = (module.to_ascii_lowercase(), name);
        if self.services.contains_key(&key) {
            return Err(RegistryError::Duplicate {
                module: key.0,
                symbol: key.1.to_string(),
            });
        }
        let descriptor = &self.handlers[target];
        let handler = Arc::clone(&descriptor.handler);
        let status = descriptor.status;
        let status_explicit = descriptor.status_explicit;
        let context_service = descriptor.context_service;
        let index = self.handlers.len();
        self.handlers.push(ServiceDescriptor {
            module: key.0.clone(),
            symbol: key.1.to_string(),
            kind: ImportKind::Name,
            handler,
            status,
            status_explicit,
            data_import: false,
            context_service,
        });
        self.services.insert(key, index);
        if let Some(start) = self.callback_tasks.get(&target) {
            let start = Arc::clone(start);
            self.callback_tasks.insert(index, start);
        }
        if context_service {
            self.context_services.insert(index);
        }
        self.method_services
            .insert(index, MethodEntry { arity, guard });
        Ok(index)
    }

    /// Make `module` resolve `symbol` to the service registered as
    /// `target!symbol`, sharing its trampoline.
    pub(crate) fn alias(&mut self, module: &str, target: &str, symbol: &str) {
        self.try_alias(module, target, symbol)
            .expect("valid built-in service alias");
    }

    pub fn try_alias(
        &mut self,
        module: &str,
        target: &str,
        symbol: &str,
    ) -> Result<(), RegistryError> {
        self.alias_key(module, target, symbol, ImportName::Name(symbol.to_owned()))
    }

    /// Publish a documented ordinal for a named export in its canonical module.
    pub fn try_ordinal_alias(
        &mut self,
        module: &str,
        symbol: &str,
        ordinal: u16,
    ) -> Result<(), RegistryError> {
        self.alias_key(module, module, symbol, ImportName::Ordinal(ordinal))
    }

    fn alias_key(
        &mut self,
        module: &str,
        target: &str,
        symbol: &str,
        key: ImportName,
    ) -> Result<(), RegistryError> {
        Self::check_key(module, &key)?;
        self.check_provider(module, &key)?;
        let index =
            self.service_index(target, symbol)
                .ok_or_else(|| RegistryError::UnknownTarget {
                    module: target.to_owned(),
                    symbol: symbol.to_owned(),
                })?;
        let previous = *self
            .services
            .entry((module.to_ascii_lowercase(), key.clone()))
            .or_insert(index);
        if previous == index {
            Ok(())
        } else {
            Err(RegistryError::Duplicate {
                module: module.to_owned(),
                symbol: key.to_string(),
            })
        }
    }

    /// Register a data import: a symbol the exporting module documents as a
    /// variable, not a function. The IAT slot of a bound image then holds the
    /// variable cell's guest address, as it does on Windows. The registered
    /// handler exists only so inspection and reports resolve the symbol like
    /// any other; nothing ever calls it, because the slot is not a trampoline,
    /// and it stops the guest as a runtime-limit fault if somehow reached.
    pub(crate) fn register_data(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        provider: impl Fn(&mut GuestMemory) -> Result<u64, MemoryError> + Send + Sync + 'static,
    ) {
        self.register_with_status(module, symbol, status, |_, _, _| {
            Err(ExitReason::IllegalInstruction(0xff))
        });
        let index = self
            .service_index(module, symbol)
            .expect("registered data service");
        self.handlers[index].data_import = true;
        self.data_providers.insert(index, Box::new(provider));
    }

    pub(crate) fn register_runtime_data(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        provider: RuntimeDataProvider,
    ) {
        self.register_data(module, symbol, status, provider);
        let index = self.service_index(module, symbol).expect("registered runtime data");
        self.runtime_data_providers.insert(index, provider);
    }

    pub(crate) fn runtime_data_providers(&self) -> HashMap<usize, RuntimeDataProvider> {
        self.runtime_data_providers.clone()
    }

    /// Bind one import slot to the service registered for `module` and `name`.
    ///
    /// This is the single-slot form used by the multi-module startup path,
    /// where in-package exports and host services share one image's import
    /// table. Resolution and the guest memory write happen together: an
    /// unresolved key or an unmapped slot changes nothing. Data imports write
    /// the provider's variable-cell address instead of a dispatch trampoline.
    pub fn bind_slot(
        &mut self,
        module: &str,
        name: &ImportName,
        slot_address: u64,
        memory: &mut GuestMemory,
    ) -> Result<SlotBinding, ImportError> {
        let Some(index) = self.index(module, name) else {
            self.record_diagnostic(ImportDiagnostic {
                module: module.to_owned(),
                symbol: name.to_string(),
                kind: name.kind(),
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::Missing,
            });
            return Err(ImportError::UnresolvedImport {
                module: module.to_owned(),
                symbol: name.to_string(),
            });
        };
        // The loader writes slots regardless of page permissions, so only
        // mapping is checked here.
        memory.read_u64_bypass(slot_address)?;
        if let Some(provider) = self.data_providers.get(&index) {
            let cell = provider(memory)?;
            memory.write_u64_bypass(slot_address, cell)?;
            return Ok(SlotBinding::Data {
                address: cell,
                service_index: index,
            });
        }
        let trampoline = IMPORT_TRAMPOLINE_BASE_VA + (index as u64) * IMPORT_TRAMPOLINE_STRIDE;
        memory.write_u64_bypass(slot_address, trampoline)?;
        self.trampoline_to_service.insert(trampoline, index);
        Ok(SlotBinding::Function {
            trampoline,
            service_index: index,
        })
    }

    /// Bind the PE's Import Address Table (IAT) in guest memory to synthetic trampoline VAs.
    pub fn bind_imports(
        &mut self,
        pe: &ParsedPe,
        bytes: &[u8],
        loaded_base: u64,
        memory: &mut GuestMemory,
    ) -> Result<usize, ImportError> {
        let Some((rva, size)) = find_import_directory(bytes) else {
            return Ok(0);
        };
        let (entries, error) = parse_imports(bytes, rva, size, |rva| pe.rva_to_file_offset(rva));
        if let Some(error) = error {
            return Err(ImportError::Table(error));
        }

        // Report every unresolved slot before touching guest memory. Retain the
        // first error for callers depending on the original error contract.
        let mut first_missing = None;
        for entry in &entries {
            if self.index(&entry.module, &entry.name).is_none() {
                self.record_diagnostic(ImportDiagnostic {
                    module: entry.module.clone(),
                    symbol: entry.name.to_string(),
                    kind: entry.name.kind(),
                    image: None,
                    iat_rva: Some(entry.iat_rva),
                    status: ImportDiagnosticStatus::Missing,
                });
                if first_missing.is_none() {
                    first_missing = Some(ImportError::UnresolvedImport {
                        module: entry.module.clone(),
                        symbol: entry.name.to_string(),
                    });
                }
            }
        }
        if let Some(error) = first_missing {
            return Err(error);
        }
        // Preflight all mapped slots before performing any binding.
        let mut slots = Vec::with_capacity(entries.len());
        for entry in entries {
            let address = loaded_base
                .checked_add(u64::from(entry.iat_rva))
                .ok_or(MemoryError::Overflow)?;
            // The loader writes slots regardless of page permissions, so only
            // mapping is checked here.
            memory.read_u64_bypass(address)?;
            slots.push((address, entry.module, entry.name));
        }
        for (address, module, name) in &slots {
            self.bind_slot(module, name, *address, memory)?;
        }
        Ok(slots.len())
    }

    /// Register a service that may call guest code before returning. `start`
    /// receives the arguments, the caller's TEB, guest memory and the address
    /// of the service's 16-byte stack scratch area.
    pub(crate) fn register_callback_task(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        start: impl Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
        + Send
        + Sync
        + 'static,
    ) {
        self.register_callback_task_with_handler(
            module,
            symbol,
            status,
            |_, _, _| Err(ExitReason::IllegalInstruction(0xff)),
            start,
        );
    }


    /// Nonmutating preflight for optional callback registration groups.
    pub(crate) fn can_attach_phoenix_callback(&self, module: &str, symbol: &str) -> bool {
        self.service_index(module, symbol).is_some_and(|index| !self.callback_tasks.contains_key(&index))
    }

    /// Add a callback task to an already registered, ordinary service.
    /// Its direct handler remains available for non-dispatch unit probes.
    pub(crate) fn attach_phoenix_callback(
        &mut self, module: &str, symbol: &str,
        start: impl Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
            + Send + Sync + 'static,
    ) {
        let index = self.service_index(module, symbol).expect("existing service");
        assert!(!self.callback_tasks.contains_key(&index), "callback already installed");
        self.callback_tasks.insert(index, Arc::new(start));
    }

    /// A callback task with a direct host handler for invocations that need
    /// no guest callback. Engine execution always uses the task start.
    pub(crate) fn register_callback_task_with_handler(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: impl Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
        + Send
        + Sync
        + 'static,
        start: impl Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
        + Send
        + Sync
        + 'static,
    ) {
        self.register_with_status(module, symbol, status, handler);
        let index = self
            .service_index(module, symbol)
            .expect("registered callback task");
        self.callback_tasks.insert(index, Arc::new(start));
    }

    /// Register a service that leaves the CPU in the state it chooses: the
    /// dispatcher neither returns to the caller nor checks preserved registers.
    pub(crate) fn register_context_service(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<(), ExitReason>,
    ) {
        self.register_context_service_with(module, symbol, status, handler);
    }

    /// Register a context service whose handler captures per-registry state,
    /// such as the trampoline addresses of helper services.
    pub(crate) fn register_context_service_with<F>(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: F,
    ) where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<(), ExitReason>
            + Send
            + Sync
            + 'static,
    {
        self.register_with_status(module, symbol, status, move |args, cpu, memory| {
            handler(args, cpu, memory).map(|()| 0)
        });
        let index = self
            .service_index(module, symbol)
            .expect("registered context service");
        self.context_services.insert(index);
        self.handlers[index].context_service = true;
    }

    /// Enter a guest callback from the task frame whose return slot is `slot`.
    fn enter_task_callback(
        &self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        frame: CallbackFrame,
        slot: u64,
        entry: u64,
        args: [u64; 4],
    ) -> Result<(), ExitReason> {
        let key = (cpu.gs_base, slot + 8);
        if callback_depth(memory, cpu.gs_base) >= MAX_CALLBACK_DEPTH
            || memory.callback_frames.contains_key(&key)
        {
            return Err(ExitReason::ServiceAbiViolation);
        }
        // A callback entry can be an imported function's resolved address:
        // the mingw runtime registers WSACleanup through `_onexit` this way
        // after WSAStartup, which is valid on Windows because the pointer
        // the import address table holds is the callable function. Service
        // trampolines are synthetic and have no guest bytes to pre-flight;
        // the dispatcher recognizes them when execution reaches them. Any
        // other entry must be backed by guest memory, exactly as jumping to
        // unmapped memory faults on Windows.
        let trampoline = self.trampoline_to_service.contains_key(&entry)
            || self.dynamic_trampolines.get(entry).is_some();
        if !trampoline {
            memory
                .fetch_instruction_byte(entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        memory
            .write_u64(slot, CALLBACK_RETURN)
            .map_err(ExitReason::MemoryFault)?;
        // Write any Win64 stack arguments the task queued for this call.
        // The fixed task frame reserves five stack-argument slots at
        // slot+40..slot+80; more is an ABI violation rather than a
        // silently spilled argument.
        if let Some(task) = &frame.task {
            let task = task.lock().expect("guest callback task");
            let stack_arguments = task.stack_arguments();
            if stack_arguments.len() > 5 {
                return Err(ExitReason::ServiceAbiViolation);
            }
            for (index, argument) in stack_arguments.iter().enumerate() {
                memory
                    .write_u64(slot + 40 + index as u64 * 8, *argument)
                    .map_err(ExitReason::MemoryFault)?;
            }
        }
        memory.callback_frames.insert(key, frame);
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, value);
        }
        cpu.set(Register::Rsp, slot);
        cpu.rip = entry;
        Ok(())
    }

    /// Check if target RIP matches a synthetic service trampoline.
    pub fn is_service_trampoline(&self, rip: u64) -> bool {
        rip == CALLBACK_RETURN
            || rip == ENTRY_RETURN
            || rip == crate::exceptions::EXCEPTION_RETURN
            || rip == crate::exceptions::SCOPE_RETURN
            || rip == crate::exceptions::FILTER_RETURN
            || rip == crate::exceptions::EH3_RETURN
            || rip == crate::exceptions::EH3_CATCH
            || rip == crate::tls::TLS_CALLBACK_RETURN
            || rip == crate::services::threads::THREAD_RETURN
            || self.trampoline_to_service.contains_key(&rip)
            || self.dynamic_trampolines.get(rip).is_some()
    }

    /// Dispatch a service call when guest RIP hits a service trampoline.
    pub fn dispatch(
        &self,
        rip: u64,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        if rip == ENTRY_RETURN {
            // The entry point returned. Its result is the exit status, and it
            // goes through ExitProcess when that is registered so both ways of
            // ending do the same cleanup.
            let status = cpu.get(Register::Rax) as u32;
            let exit = ExitReason::ProcessExit(status);
            let Some(index) = self.index("kernel32.dll", &ImportName::Name("ExitProcess".into()))
            else {
                return Err(exit);
            };
            if self.callback_tasks.contains_key(&index) {
                // RET popped the root return slot. Restore the Win64 call
                // frame so a callback-driven ExitProcess can use the same
                // dispatch path as an explicit guest call.
                let rsp = cpu
                    .get(Register::Rsp)
                    .checked_sub(8)
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
                memory
                    .write_u64(rsp, ENTRY_RETURN)
                    .map_err(ExitReason::MemoryFault)?;
                cpu.set(Register::Rsp, rsp);
                cpu.set(Register::Rcx, u64::from(status));
                return self.dispatch_service(index, cpu, memory);
            }
            let mut args = Win64Args::new(cpu);
            args.rcx = u64::from(status);
            return Err((self.handlers[index].handler)(&args, cpu, memory)
                .err()
                .unwrap_or(exit));
        }
        if rip == crate::exceptions::EXCEPTION_RETURN {
            return crate::exceptions::resume(cpu, memory);
        }
        if rip == crate::exceptions::SCOPE_RETURN {
            return crate::exceptions::scope_resume(cpu, memory);
        }
        if rip == crate::exceptions::FILTER_RETURN {
            return crate::exceptions::filter_resume(cpu, memory);
        }
        if rip == crate::exceptions::EH3_RETURN {
            return crate::exceptions::eh3_resume(cpu, memory);
        }
        if rip == crate::exceptions::EH3_CATCH {
            return crate::exceptions::eh3_catch(cpu, memory);
        }
        if rip == crate::tls::TLS_CALLBACK_RETURN || rip == crate::services::threads::THREAD_RETURN
        {
            return Err(ExitReason::CallbackReturned);
        }
        if rip == CALLBACK_RETURN {
            let key = (cpu.gs_base, cpu.get(Register::Rsp));
            let frame = memory
                .callback_frames
                .remove(&key)
                .ok_or(ExitReason::IllegalInstruction(0xff))?;
            if Nonvolatile::of(cpu) != frame.preserved {
                return Err(ExitReason::ServiceAbiViolation);
            }
            let Some(task) = frame.task.clone() else {
                cpu.set(Register::Rax, 1);
                cpu.rip = frame.resume;
                return Ok(());
            };
            let result = cpu.get(Register::Rax);
            let step =
                task.lock()
                    .expect("guest callback task")
                    .resume(result, cpu.gs_base, memory)?;
            return match step {
                CallbackStep::Call { entry, args } => {
                    let slot = key.1 - 8;
                    self.enter_task_callback(cpu, memory, frame, slot, entry, args)
                }
                CallbackStep::Return(value) => {
                    cpu.set(Register::Rax, value);
                    cpu.set(Register::Rsp, frame.after);
                    cpu.rip = frame.resume;
                    self.end_call()
                }
            };
        }
        let service_idx = self
            .trampoline_to_service
            .get(&rip)
            .copied()
            .or_else(|| self.dynamic_trampolines.get(rip))
            .ok_or(ExitReason::IllegalInstruction(0xFF))?;
        let descriptor = &self.handlers[service_idx];

        let cxciii_trace = cxciii_graphics_trace_enabled()
            && (
                descriptor.module.contains("d3d12")
                || descriptor.module.contains("dxgi")
                || descriptor.module.contains("D3D12")
                || descriptor.module.contains("DXGI")
                || descriptor.module.contains("xmem")
            );

        if service_trace_enabled() || cxciii_trace {
            if cxciii_trace {
                eprintln!(
                    "[CXCIII] module={} symbol={:?} caller={:x?} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} context={:x?}",
                    descriptor.module,
                    descriptor.symbol,
                    memory.read_u64(cpu.get(Register::Rsp)).ok(),
                    cpu.get(Register::Rcx),
                    cpu.get(Register::Rdx),
                    cpu.get(Register::R8),
                    cpu.get(Register::R9),
                    memory.read_u64(0x1575d59c0).ok(),
                );
            }
            eprintln!(
                "[service-enter] module={} symbol={:?} status={:?}",
                descriptor.module, descriptor.symbol, descriptor.status,
            );
            let phoenix_lv_trace = config_trace_enabled();
            let phoenix_lv_rsp = cpu.get(Register::Rsp);
            let phoenix_lv_caller = if phoenix_lv_trace {
                memory.read_u64(phoenix_lv_rsp).ok()
            } else {
                None
            };
            if phoenix_lv_trace {
                eprintln!(
                    "[phoenix-lv-call] module={} symbol={:?} teb={:#x} caller={:?} rsp={:#x}",
                    descriptor.module, descriptor.symbol, cpu.gs_base,
                    phoenix_lv_caller, phoenix_lv_rsp,
                );
            }
            let result = self.dispatch_service(service_idx, cpu, memory);

            if cxciii_trace {
                eprintln!(
                    "[CXCIII-return] module={} symbol={:?} result={result:?} rax={:#x} context={:x?}",
                    descriptor.module,
                    descriptor.symbol,
                    cpu.get(Register::Rax),
                    memory.read_u64(0x1575d59c0).ok(),
                );
            }

            if phoenix_lv_trace {
                let returned = phoenix_lv_caller == Some(cpu.rip)
                    && phoenix_lv_rsp.checked_add(8) == Some(cpu.get(Register::Rsp));
                eprintln!(
                    "[phoenix-lv-return] module={} symbol={:?} teb={:#x} direct_return={} next_rip={:#x} raw_rax={:#x} result={result:?}",
                    descriptor.module, descriptor.symbol, cpu.gs_base,
                    returned, cpu.rip, cpu.get(Register::Rax),
                );
            }
            eprintln!(
                "[service-leave] result={result:?} rax={:#x}",
                cpu.get(Register::Rax),
            );
            return result;
        }
        let result = self.dispatch_service(service_idx, cpu, memory);
        if let Err(reason) = &result {
            if fault_trace_enabled()
                && !matches!(reason, ExitReason::GuestYield | ExitReason::GuestBlocked | ExitReason::ProcessExit(_)) {
                let descriptor = &self.handlers[service_idx];
                let rsp = cpu.get(Register::Rsp);
                eprintln!("[xcviii-service-fail] module={} symbol={:?} status={:?} reason={reason:?} rip={:#x} stack_top={:?} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                    descriptor.module, descriptor.symbol, descriptor.status, cpu.rip,
                    memory.read_u64(rsp).ok(), cpu.get(Register::Rcx), cpu.get(Register::Rdx),
                    cpu.get(Register::R8), cpu.get(Register::R9));
            }
        }
        result
    }

    fn dispatch_service(
        &self,
        service_idx: usize,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        let descriptor = &self.handlers[service_idx];
        if descriptor.status == ServiceStatus::Stub && descriptor.status_explicit {
            // Record the invocation without changing the call: the registered
            // handler still decides whether to refuse, and no return value is
            // synthesized for a contract we do not implement.
            self.record_diagnostic(ImportDiagnostic {
                module: descriptor.module.clone(),
                symbol: descriptor.symbol.clone(),
                kind: descriptor.kind,
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::UnsupportedStub,
            });
        }

        // Read the return address first, so a call that cannot return has no effect.
        let rsp = cpu.get(Register::Rsp);
        let ret_addr = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        let after = rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;

        let mut args = Win64Args::new(cpu);
        if let Some(entry) = self.method_services.get(&service_idx) {
            if let Err(value) = (entry.guard)(args.rcx, memory) {
                cpu.set(Register::Rax, value);
                cpu.set(Register::Rsp, after);
                cpu.rip = ret_addr;
                return self.end_call();
            }
            args = method_arguments(&args, memory, entry.arity)?;
        }
        if self.context_services.contains(&service_idx) {
            return (descriptor.handler)(&args, cpu, memory).map(|_| ());
        }
        let preserved = Nonvolatile::of(cpu);
        if let Some(start) = self.callback_tasks.get(&service_idx) {
            let slot = after
                .checked_sub(TASK_FRAME)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            memory
                .check_write(slot, (TASK_FRAME - 8) as usize)
                .map_err(ExitReason::MemoryFault)?;
            match start(&args, cpu.gs_base, memory, slot + TASK_SCRATCH)? {
                CallbackStart::Return(value) => {
                    record_service_provenance(
                        &descriptor.module,
                        &descriptor.symbol,
                        ret_addr,
                        &args,
                        value,
                    );
                    cpu.set(Register::Rax, value);
                    cpu.set(Register::Rsp, after);
                    cpu.rip = ret_addr;
                    return self.end_call();
                }
                CallbackStart::Call { task, entry, args } => {
                    let mut preserved = preserved;
                    preserved.gpr[4] = slot + 8;
                    let frame = CallbackFrame {
                        resume: ret_addr,
                        preserved,
                        task: Some(Arc::new(Mutex::new(task))),
                        after,
                    };
                    self.enter_task_callback(cpu, memory, frame, slot, entry, args)?;
                }
            }
            return Ok(());
        }
        let value = (descriptor.handler)(&args, cpu, memory)?;
        if Nonvolatile::of(cpu) != preserved {
            return Err(ExitReason::ServiceAbiViolation);
        }
        record_service_provenance(
            &descriptor.module,
            &descriptor.symbol,
            ret_addr,
            &args,
            value,
        );

        cpu.set(Register::Rax, value);
        cpu.set(Register::Rsp, after);
        cpu.rip = ret_addr;
        self.end_call()
    }

    /// Stop a guest thread whose completed call asked the scheduler for a turn.
    fn end_call(&self) -> Result<(), ExitReason> {
        if self.hooks.as_ref().is_some_and(|h| h.switch_requested()) {
            return Err(ExitReason::GuestYield);
        }
        Ok(())
    }
}

/// Registers a Win64 callee must preserve (Microsoft x64 calling convention).
#[derive(Clone, PartialEq, Eq)]
struct Nonvolatile {
    gpr: [u64; 9],
    xmm: [u128; 10],
}

impl Nonvolatile {
    fn of(cpu: &CpuState) -> Self {
        use Register::{R12, R13, R14, R15, Rbp, Rbx, Rdi, Rsi, Rsp};
        let mut xmm = [0; 10];
        xmm.copy_from_slice(&cpu.xmm[6..]);
        Self {
            gpr: [Rbx, Rbp, Rdi, Rsi, Rsp, R12, R13, R14, R15].map(|register| cpu.get(register)),
            xmm,
        }
    }
}

/// RVA and size of the import directory, if the image has one.
pub(crate) fn find_import_directory(bytes: &[u8]) -> Option<(u32, u32)> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn win64_arguments_follow_register_and_stack_layout() {
        let args = Win64Args {
            rcx: 11,
            rdx: 12,
            r8: 13,
            r9: 14,
            rsp: 0x1000,
        };
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 56, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(0x1028, 15).unwrap();
        memory.write_u64(0x1030, 16).unwrap();
        for (index, expected) in (11..=16).enumerate() {
            assert_eq!(args.get(index, &memory), Ok(expected));
        }
        assert_eq!(
            args.get(6, &memory),
            Err(MemoryError::UnmappedAddress(0x1038))
        );
    }

    #[test]
    fn win64_stack_arguments_reject_overflow_in_offsets_and_addresses() {
        let mut args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x1000,
        };
        let memory = GuestMemory::new();
        assert_eq!(args.get(usize::MAX, &memory), Err(MemoryError::Overflow));
        assert_eq!(
            args.get(usize::MAX / 8 + 4, &memory),
            Err(MemoryError::Overflow)
        );
        args.rsp = u64::MAX - 39;
        assert_eq!(args.get(4, &memory), Err(MemoryError::Overflow));
    }

    #[test]
    fn service_status_explicitness_is_tracked_without_changing_the_status() {
        let mut registry = ImportRegistry::new();
        registry.register("kernel32.dll", "Defaulted", |_, _, _| Ok(0));
        let defaulted = registry
            .binding("KERNEL32.DLL", "Defaulted")
            .expect("defaulted service");
        assert_eq!(defaulted.status, ServiceStatus::Implemented);
        assert!(!defaulted.status_explicit);

        registry.set_status("kernel32.dll", "Defaulted", ServiceStatus::Implemented);
        let reviewed = registry
            .binding("kernel32.dll", "Defaulted")
            .expect("reviewed service");
        assert_eq!(reviewed.status, ServiceStatus::Implemented);
        assert!(reviewed.status_explicit);

        registry.register_with_status("kernel32.dll", "Stopped", ServiceStatus::Stub, |_, _, _| {
            Ok(0)
        });
        assert!(
            registry
                .binding("kernel32.dll", "Stopped")
                .expect("explicit service")
                .status_explicit
        );

        registry
            .try_register(
                "xenora.dll",
                ImportName::Name("Direct".to_owned()),
                ServiceStatus::Partial,
                Arc::new(|_, _, _| Ok(0)),
            )
            .expect("direct registration");
        assert!(
            registry
                .binding("xenora.dll", "Direct")
                .expect("try_register service")
                .status_explicit
        );
    }

    #[test]
    fn resolution_keys_cover_canonical_named_and_ordinal_bindings() {
        let mut registry = ImportRegistry::new();
        registry.register("kernel32.dll", "SyntheticExport", |_, _, _| Ok(0));
        registry
            .try_alias(
                "api-ms-win-core-test-l1-1-0.dll",
                "kernel32.dll",
                "SyntheticExport",
            )
            .expect("named alias");
        registry
            .try_ordinal_alias("kernel32.dll", "SyntheticExport", 42)
            .expect("ordinal alias");

        let rows: Vec<(String, String, ImportKind, String, String, ImportKind)> = registry
            .iter_resolution_keys()
            .map(|(module, name, descriptor)| {
                (
                    module.to_owned(),
                    name.to_string(),
                    name.kind(),
                    descriptor.module.clone(),
                    descriptor.symbol.clone(),
                    descriptor.kind,
                )
            })
            .collect();
        assert_eq!(rows.len(), 3);
        for (module, symbol, kind) in [
            ("kernel32.dll", "SyntheticExport", ImportKind::Name),
            (
                "api-ms-win-core-test-l1-1-0.dll",
                "SyntheticExport",
                ImportKind::Name,
            ),
            ("kernel32.dll", "Ordinal#42", ImportKind::Ordinal),
        ] {
            assert!(
                rows.iter().any(|row| {
                    row.0 == module
                        && row.1 == symbol
                        && row.2 == kind
                        && row.3 == "kernel32.dll"
                        && row.4 == "SyntheticExport"
                        && row.5 == ImportKind::Name
                }),
                "missing resolution key {module}!{symbol}"
            );
        }
    }

    #[test]
    fn canonical_identity_distinguishes_a_name_spelled_like_an_ordinal() {
        let mut registry = ImportRegistry::new();
        registry.register("collision.dll", "Ordinal#7", |_, _, _| Ok(1));
        registry
            .try_register(
                "collision.dll",
                ImportName::Ordinal(7),
                ServiceStatus::Partial,
                Arc::new(|_, _, _| Ok(2)),
            )
            .expect("ordinal registration");

        let named = registry
            .resolve("collision.dll", &ImportName::Name("Ordinal#7".into()))
            .expect("named service");
        let ordinal = registry
            .resolve("collision.dll", &ImportName::Ordinal(7))
            .expect("ordinal service");
        assert!(!std::ptr::eq(named, ordinal));
        assert_eq!(named.kind, ImportKind::Name);
        assert_eq!(ordinal.kind, ImportKind::Ordinal);
        assert_eq!(named.symbol, "Ordinal#7");
        assert_eq!(ordinal.symbol, "Ordinal#7");

        let identities: Vec<_> = registry
            .iter_service_descriptors()
            .map(|service| {
                (
                    service.module.as_str(),
                    service.kind,
                    service.symbol.as_str(),
                )
            })
            .collect();
        assert_eq!(
            identities,
            [
                ("collision.dll", ImportKind::Name, "Ordinal#7"),
                ("collision.dll", ImportKind::Ordinal, "Ordinal#7"),
            ]
        );
        let mut resolution_rows: Vec<_> = registry
            .iter_resolution_keys()
            .map(|(module, name, descriptor)| (module.to_owned(), name.clone(), descriptor.kind))
            .collect();
        resolution_rows.sort();
        assert_eq!(
            resolution_rows,
            [
                (
                    "collision.dll".to_owned(),
                    ImportName::Name("Ordinal#7".to_owned()),
                    ImportKind::Name,
                ),
                (
                    "collision.dll".to_owned(),
                    ImportName::Ordinal(7),
                    ImportKind::Ordinal,
                ),
            ]
        );
    }

    #[test]
    fn missing_import_diagnostic_keeps_exact_key_and_kind() {
        let mut registry = ImportRegistry::new();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x2000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        let ordinal = ImportName::Ordinal(42);
        let error = registry
            .bind_slot("absent.dll", &ordinal, 0x2000, &mut memory)
            .unwrap_err();
        // Normal rejection is unchanged.
        assert_eq!(
            error,
            ImportError::UnresolvedImport {
                module: "absent.dll".to_owned(),
                symbol: "Ordinal#42".to_owned(),
            }
        );
        assert_eq!(
            registry.diagnostics(),
            vec![ImportDiagnostic {
                module: "absent.dll".to_owned(),
                symbol: "Ordinal#42".to_owned(),
                kind: ImportKind::Ordinal,
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::Missing,
            }]
        );
        // A named spelling that looks like an ordinal stays a name.
        registry.clear_diagnostics();
        let named = ImportName::Name("Ordinal#42".to_owned());
        let _ = registry
            .bind_slot("absent.dll", &named, 0x2000, &mut memory)
            .unwrap_err();
        assert_eq!(registry.diagnostics()[0].kind, ImportKind::Name);
        assert!(
            registry
                .diagnostics()
                .iter()
                .all(|d| d.image.is_none() && d.iat_rva.is_none())
        );
    }

    #[test]
    fn bind_imports_records_missing_import_with_iat_rva() {
        let bytes = include_bytes!("../../../fixtures/pe/trusted-runner.exe");
        let pe = ParsedPe::parse(bytes).unwrap();
        let mut memory = pe.load_into_memory(bytes).unwrap().memory;
        let mut registry = ImportRegistry::new();
        let error = registry
            .bind_imports(&pe, bytes, pe.image_base, &mut memory)
            .unwrap_err();
        assert!(matches!(error, ImportError::UnresolvedImport { .. }));
        let missing = registry
            .diagnostics()
            .into_iter()
            .find(|diagnostic| diagnostic.symbol == "fixture_draw")
            .expect("the fixture's unregistered draw import is reported");
        assert_eq!(missing.module.to_ascii_lowercase(), "xenora.dll");
        assert_eq!(missing.kind, ImportKind::Name);
        assert!(missing.iat_rva.is_some());
        assert_eq!(missing.status, ImportDiagnosticStatus::Missing);
        // No successful slot binding is reported for an unresolved image.
        assert!(
            registry
                .diagnostics()
                .iter()
                .all(|d| d.kind == ImportKind::Name)
        );
    }

    #[test]
    fn explicit_unsupported_stub_invocation_is_recorded_without_a_value() {
        let mut registry = ImportRegistry::new();
        registry.register_with_status("trap.dll", "RefuseMe", ServiceStatus::Stub, |_, _, _| {
            Err(ExitReason::IllegalInstruction(0xFE))
        });
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x3000, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(0x3000, 0x4000).unwrap(); // return address
        let slot = 0x3010;
        let binding = registry
            .bind_slot(
                "trap.dll",
                &ImportName::Name("RefuseMe".to_owned()),
                slot,
                &mut memory,
            )
            .unwrap();
        let SlotBinding::Function { trampoline, .. } = binding else {
            panic!("a function stub binds as a function import");
        };
        assert!(registry.diagnostics().is_empty());

        let mut cpu = CpuState::new(trampoline, 0x3000);
        assert_eq!(
            registry.dispatch(trampoline, &mut cpu, &mut memory),
            Err(ExitReason::IllegalInstruction(0xFE))
        );
        assert_eq!(
            registry.diagnostics(),
            vec![ImportDiagnostic {
                module: "trap.dll".to_owned(),
                symbol: "RefuseMe".to_owned(),
                kind: ImportKind::Name,
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::UnsupportedStub,
            }]
        );
        // The handler did not complete: no return address was consumed and no
        // value was fabricated by the diagnostic layer.
        assert_eq!(cpu.get(Register::Rsp), 0x3000);
    }
}

#[cfg(test)]
mod wave78_provider_tests {
    use super::*;

    #[test]
    fn wave78_default_registry_preserves_host_provider() {
        let mut registry = ImportRegistry::new();

        registry.register("xenora_provider_test.dll", "Probe", |_, _, _| Ok(78));

        assert!(registry.has_binding("xenora_provider_test.dll", "Probe"));
    }

    #[test]
    fn wave78_selected_image_rejects_host_registration() {
        let mut registry =
            ImportRegistry::with_image_providers(&["xenora_provider_test.dll"]).unwrap();

        let result = registry.try_register(
            "XENORA_PROVIDER_TEST.DLL",
            ImportName::Name("Probe".to_owned()),
            ServiceStatus::Implemented,
            Arc::new(|_, _, _| Ok(78)),
        );

        assert!(matches!(
            result,
            Err(RegistryError::ImageProviderSelected { .. })
        ));

        assert!(!registry.has_binding("xenora_provider_test.dll", "Probe"));

        assert!(registry.is_image_provider("XENORA_PROVIDER_TEST.DLL"));
    }

    #[test]
    fn wave78_alias_cannot_override_image_provider() {
        let mut registry =
            ImportRegistry::with_image_providers(&["xenora_provider_test.dll"]).unwrap();

        registry.register("xenora_host_test.dll", "Probe", |_, _, _| Ok(78));

        let result =
            registry.try_alias("xenora_provider_test.dll", "xenora_host_test.dll", "Probe");

        assert!(matches!(
            result,
            Err(RegistryError::ImageProviderSelected { .. })
        ));

        assert!(registry.has_binding("xenora_host_test.dll", "Probe"));

        assert!(!registry.has_binding("xenora_provider_test.dll", "Probe"));
    }
}
