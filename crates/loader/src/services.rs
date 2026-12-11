// SPDX-License-Identifier: GPL-3.0-or-later

//! Standard Windows and Xbox Scarlett Host Services Implementation for Xenora X15.
//!
//! Provides verifiable guest implementations of Windows NT and Xbox Scarlett APIs:
//! - Time: UTC file time and a monotonic performance counter
//! - Process and thread identity and guest process priority boost policy
//! - Error slots: `GetLastError`, `SetLastError`
//! - Virtual memory: `VirtualAlloc`, `VirtualFree`, `VirtualProtect`, `VirtualQuery`
//! - Xbox physical memory: `XMemAlloc`, `XMemFree`

mod advapi;
mod apu_memory;
mod audio_hal_fixture;
mod bink_allocator;
mod bink_container;
mod bink_playback_fixture;
mod bink_workers;
mod bvh_fixture_bridge;
mod cabinet;
mod chad_dsp;
mod codepages;
mod com;
mod com_ext;
pub mod com_fixture;
pub mod com_local_server;
pub mod com_provider;
mod compare;
mod console;
pub(crate) mod crt;
mod crt_arguments;
mod crt_callbacks;
mod crt_clock;
mod crt_ctype;
mod crt_files;
mod crt_float;
mod crt_format;
mod crt_fpenv;
mod crt_jump;
mod crt_legacy;
mod crt_math;
mod crt_probe_strings;
mod crt_scan;
mod crt_startup;
mod crt_streams;
mod crt_wcstok;
mod crt_wformat;
mod crt_wide;
pub(crate) mod crypt32;
mod cxx;
mod cxx_abi;
pub mod d2d1;
pub mod d3d11;
mod d3d12;
mod d3d12_device;
mod d3d12_xs_fixture;
pub mod d3d9;
mod d3d_root_blob;
mod d3dcompiler;
mod datetime;
mod dbghelp;
mod delayload;
mod dinput8;
pub mod dsound;
mod dstorage;
mod dstorage_identity;
pub mod dwrite;
mod dxgi;
mod environment;
mod errors;
mod eventing;
mod events;
mod ffx_loader_public;
pub(crate) mod fibers;
mod file_mapping;
mod files;
mod gameinput_v0;
pub mod gaming_runtime;
pub mod gdi32;
pub(crate) mod gdk_queue;
mod graphics;
mod graphics_frame;
mod graphics_raytracing;
mod heap;
mod hid;
mod http_request;
mod iocp;
pub(crate) mod jobs;
mod legacy_audio;
mod locale;
mod media_foundation;
mod mf_attributes;
mod mfreadwrite;
pub(crate) mod modules;
mod msvc_basic_ios;
mod msvc_condition;
mod msvc_ctype;
mod msvc_exception_data;
mod msvc_exception_query;
mod msvc_ios_lifecycle;
mod msvc_ios_storage;
mod msvc_istream_extract;
mod msvc_istream_float_ptr;
mod msvc_locale;
mod msvc_lockit;
mod msvc_math;
mod msvc_mutex;
mod msvc_ostream_insert;
mod msvc_ostream_lifecycle;
mod msvc_rtti;
mod msvc_stl;
mod msvc_streambuf;
mod msvc_thread;
mod msvc_thread_create;
mod msvc_xnotify;
mod msvc_xtime;
mod msvc_yarn;
mod named_pipes;
mod names;
mod ncrypt;
mod network;
mod nls;
pub(crate) mod ntdll_abi;
mod ole_storage;
mod oleauto;
mod phoenix_cert_wnf;
mod phoenix_clxiv_xmem;
mod phoenix_desktop_queries;
mod phoenix_final_queries;
mod phoenix_final_services;
mod phoenix_private_crt;
mod phoenix_provider_services;
mod platform_fixture;
mod pointer;
mod process;
mod propsys;
mod psapi;
mod registry;
mod rpc;
mod secur32;
mod session_namespace;
pub(crate) mod session_schedule;
mod setupapi;
mod shell_paths;
mod snapshot;
mod startup_info;
mod static_cxx;
mod synch;
pub mod sysinfo;
mod task_fixture;
mod texture_layout_fixture;
pub(crate) mod threadpool;
pub(crate) mod threads;
mod user32;
pub mod wasapi;
mod win32_compat_batch194;
mod win32_compat_batch196;
mod win32_compat_batch197;
mod win32_compat_batch198;
mod win32_compat_batch199;
mod win32_compat_batch200;
mod win32_compat_batch201;
mod win32_compat_batch202;
mod win32_compat_batch204;
mod win32_compat_batch208;
mod win32_compat_batch210;
mod win32_compat_batch212;
mod win32_compat_batch213;
mod wincodec;
mod winhttp;
mod winmm;
mod winrt;
mod winrt_activation;
mod winrt_system;
mod winsock;
mod wintrust;
pub mod x3daudio;
mod xapu_queue;
mod xasync;
pub mod xaudio2;
mod xaudio2_effects;
mod xaudio2_engine;
mod xaudio2_source;
mod xaudio2_voice;
mod xg_linear;
mod xg_linear_computer;
mod xgamesave;
mod xinput;
mod xnetworking;
mod xsystem_runtime;
mod xuser;

use crate::runtime::HResult;
pub use crt_arguments::{MAX_PROGRAM_ARGUMENT_BYTES, ProgramArgumentsError};
pub use crt_streams::MAX_CAPTURED_OUTPUT;
pub use files::overlay_mount::{
    MAX_PACKAGE_CACHED_BYTES, MAX_PACKAGE_CACHED_FILES, PACKAGE_DRIVE, PackageDriveConfig,
    PackageDriveError,
};
pub use ncrypt::NcryptProfile;
pub use startup_info::{ProcessStartupInfo, StartupInfoError};
pub use winmm::JoystickState;
pub use xinput::{XInputBatteryChargeState, XInputBatteryState, XInputControllerState};

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{
    ALLOCATION_GRANULARITY, GuestMemory, MemoryError, MemoryPermissions, ProtectionError,
    SparsePageStorage, USER_MAX_END, USER_MIN_ADDRESS, VirtualError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::Instant;

const CURRENT_PROCESS: u64 = u64::MAX;
const CURRENT_THREAD: u64 = u64::MAX - 1;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_ALREADY_FIBER: u32 = 1280;
const ERROR_NOT_FIBER: u32 = 1281;
const ERROR_NOT_SUPPORTED: u32 = 50;
/// Locking a range that overlaps an existing lock fails with this error.
pub(crate) const ERROR_LOCK_VIOLATION: u32 = 33;
pub(crate) const ERROR_NOT_LOCKED: u32 = 158;
const ERROR_INVALID_PARAMETER: u32 = 87;
/// ERROR_ENVVAR_NOT_FOUND (winerror.h).
const ERROR_ENVVAR_NOT_FOUND: u32 = 203;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_INVALID_ADDRESS: u32 = 487;
const THREAD_QUERY_RIGHTS: u32 = 0x0040 | 0x0800;
const THREAD_SET_RIGHTS: u32 = 0x0020 | 0x0400;
const THREAD_SUPPORTED_RIGHTS: u32 = THREAD_QUERY_RIGHTS | THREAD_SET_RIGHTS | 0x0010_0000;
const THREAD_PRIORITY_ERROR_RETURN: u64 = 0x7fff_ffff;
const MAX_OBJECT_HANDLES: usize = 1024;
const DUPLICATE_SAME_ACCESS: u32 = 2;
const HANDLE_API: &str = "api-ms-win-core-handle-l1-1-0.dll";
const PAGE_SIZE: u64 = 4096;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_COMMIT_RESERVE: u32 = 0x3000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_GUARD: u32 = 0x0100;
const ERROR_NOACCESS: u32 = 998;
const KERNEL32: &str = "kernel32.dll";
const SYSINFO_API: &str = "api-ms-win-core-sysinfo-l1-1-0.dll";
const PROCESS_THREADS_V1: &str = "api-ms-win-core-processthreads-l1-1-0.dll";

const PERFORMANCE_FREQUENCY: u64 = 10_000_000;
const MAX_PERFORMANCE_COUNT: u64 = i64::MAX as u64;

/// Clock trait for injecting deterministic time in tests or host time in production.
pub trait Clock: Send + Sync {
    /// Return Windows 100-nanosecond intervals since January 1, 1601 (UTC).
    fn now_filetime(&self) -> u64;

    /// Return elapsed monotonic time in 100-nanosecond ticks, capped at `i64::MAX`.
    fn performance_count(&self) -> u64 {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let ticks = ORIGIN.get_or_init(Instant::now).elapsed().as_nanos() / 100;
        ticks.min(u128::from(MAX_PERFORMANCE_COUNT)) as u64
    }

    /// Suspend the calling guest thread for `intervals` 100-nanosecond ticks.
    fn sleep(&self, intervals: u64) {
        std::thread::sleep(std::time::Duration::from_nanos(
            intervals.saturating_mul(100),
        ));
    }

    /// Advance deterministic time by host-elapsed intervals in opt-in parallel
    /// execution. Clocks whose performance count already tracks host time
    /// override this as a no-op; deterministic test clocks normally advance by
    /// the same amount through their `sleep` implementation.
    fn advance_parallel(&self, intervals: u64) {
        self.sleep(intervals);
    }
}

/// Deterministic test clock.
pub struct MockClock {
    current: AtomicU64,
    performance_count: AtomicU64,
}

impl MockClock {
    pub fn new(initial_filetime: u64) -> Self {
        Self {
            current: AtomicU64::new(initial_filetime),
            performance_count: AtomicU64::new(0),
        }
    }

    /// Move both readings forward by `intervals` 100-nanosecond ticks. Each
    /// stops at its maximum, so neither ever runs backwards.
    pub fn advance(&self, intervals: u64) {
        self.current
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_add(intervals))
            })
            .expect("clock update always returns a value");
        self.performance_count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                Some(count.saturating_add(intervals).min(MAX_PERFORMANCE_COUNT))
            })
            .expect("clock update always returns a value");
    }
}

impl Clock for MockClock {
    fn now_filetime(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    fn performance_count(&self) -> u64 {
        self.performance_count.load(Ordering::SeqCst)
    }

    /// Sleeping advances the mock clock instead of waiting.
    fn sleep(&self, intervals: u64) {
        self.advance(intervals);
    }
}

/// Host system UTC clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn advance_parallel(&self, _intervals: u64) {
        // SystemClock::performance_count already tracks host elapsed time.
    }

    fn now_filetime(&self) -> u64 {
        // Windows FILETIME epoch is 1601-01-01 00:00:00 UTC.
        // Unix epoch is 1970-01-01 00:00:00 UTC (difference = 11,644,473,600 seconds).
        const WINDOWS_TICK: u64 = 10_000_000;
        const SEC_TO_UNIX_EPOCH: u64 = 11_644_473_600;
        let now = std::time::SystemTime::now();
        let dur = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let unix_secs = dur.as_secs();
        let nanos = dur.subsec_nanos() as u64;
        let windows_secs = unix_secs + SEC_TO_UNIX_EPOCH;
        windows_secs * WINDOWS_TICK + (nanos / 100)
    }
}

enum GuestObject {
    Thread(u32),
    File(files::OpenFile),
    Hid(hid::OpenHid),
    Search(files::Search),
    Waitable {
        state: Arc<Mutex<events::Waitable>>,
        access: u32,
    },
    FileMapping {
        size: u64,
        backing: Arc<Mutex<SparsePageStorage>>,
        protection: u32,
        access: u64,
        section: Option<Arc<file_mapping::NamedMapping>>,
        path: Option<Arc<str>>,
    },
    Job {
        state: jobs::JobHandle,
        access: u32,
    },
    NamedPipe(Arc<named_pipes::Endpoint>),
    CompletionPort(Arc<Mutex<iocp::CompletionPort>>),
    Pipe {
        state: Arc<Mutex<files::PipeState>>,
        write: bool,
    },
    /// A toolhelp snapshot: the lists captured when the handle was created
    /// and the cursors that walk them.
    Snapshot(Arc<Mutex<snapshot::Snapshot>>),
    ConsoleBuffer(Arc<Mutex<console::ScreenBuffer>>),
    /// A handle to the machine's one process, opened through OpenProcess.
    Process,
    ChildProcess(Arc<ChildProcess>),
}

/// Process identity, exit status and wait signal shared by every handle.
struct ChildProcess {
    id: u32,
    parent_id: u32,
    /// The image name the child was launched as; empty when the launch path
    /// did not name one, in which case the parent's name stands in.
    image_name: String,
    status: AtomicU32,
    ended: AtomicBool,
    signal: Arc<Mutex<events::Waitable>>,
    job: Arc<jobs::Process>,
    runtime: Mutex<Option<Weak<ServicesState>>>,
}

impl ChildProcess {
    fn status(&self) -> u32 {
        self.status.load(Ordering::Acquire)
    }

    fn complete(&self, status: u32) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        self.status.store(status, Ordering::Release);
        self.job.finish();
        let mut signal = self.signal.lock().expect("child process signal");
        if let events::Waitable::Event { signaled, .. } = &mut *signal {
            *signaled = true;
        }
    }
}

pub(super) struct MappingViewEntry {
    pub(super) length: u64,
    pub(super) _backing: Arc<Mutex<SparsePageStorage>>,
    _section: Option<Arc<file_mapping::NamedMapping>>,
    pub(super) path: Option<Arc<str>>,
}

/// The live views of file mappings machine-wide: guest base address to
/// view length, the object's backing store and whether the view is copy-on-write.
type MappingViews = BTreeMap<u64, MappingViewEntry>;

#[derive(Default)]
struct ObjectState {
    active_screen_buffer: u64,
    last_handle: u64,
    handles: BTreeMap<u64, GuestObject>,
    active_process: u32,
    handle_owners: BTreeMap<u64, u32>,
    last_process_id: u32,
    pipe_owners: BTreeMap<(u64, u32), u32>,
    /// Pending launches and open handles own the process objects.
    object_security: advapi::object_security::ObjectSecurity,
    power_requests200: BTreeMap<u64, (u32, [u32; 4])>,
    named_events200: BTreeMap<(u32, String), Weak<Mutex<events::Waitable>>>,
    named_mappings203: BTreeMap<(u32, String), (u64, Weak<Mutex<SparsePageStorage>>, u32)>,
    /// Pending launches and open handles own the process objects.
    child_processes: BTreeMap<u32, Weak<ChildProcess>>,
    files: BTreeMap<String, Arc<Mutex<SparsePageStorage>>>,
    // PHOENIX_CXIII_STREAM: metadata entries share the existing name/handle
    // model; actual bytes are obtained only through the admitted descriptor.
    cxiii_streams: BTreeMap<String, std::fs::File>,
    /// Per-file times as Windows FILETIMEs: creation, access, write. An
    /// entry appears when the file does and moves with it; a file without
    /// one reports the fixed Unix epoch, the answer of a drive that does
    /// not know.
    file_times: BTreeMap<String, [u64; 3]>,
    directories: BTreeSet<String>,
    /// Locked byte ranges per file path, as (owning handle, offset, length, exclusive).
    locks: BTreeMap<String, Vec<(u64, u64, u64, bool)>>,
    /// Files the CRT `_wchmod` made read-only. Writes, truncation and
    /// deletion of one fail; `_wstat` and `_access` report the mode.
    readonly: BTreeSet<String>,
    /// Hard links as alias to canonical name: every alias names a key of
    /// `files`, and content, times, attributes and locks live only under
    /// the canonical name, exactly as the one file behind several directory
    /// entries does on Windows. Deleting the canonical name while aliases
    /// survive promotes one of them, as the file dies only with its last
    /// name.
    hardlinks: BTreeMap<String, String>,
    /// Symbolic links as link name to target text exactly as written:
    /// absolute targets anchor at the volume root, relative ones resolve
    /// against the link's parent directory at follow time, never the
    /// working directory. Content operations follow them, operations on
    /// the names themselves do not - the matrix Windows applies between
    /// opening a file and unlinking it.
    symlinks: BTreeMap<String, String>,
    next_temp: u32,
    /// The package directory a host mounted on `P:`, if any.
    package: Option<files::overlay_mount::PackageDrive>,
    /// Machine-wide pipe end references by handle value, standing in for
    /// the per-process handle tables the machine-wide object table is not.
    pipe_refs: BTreeMap<u64, u32>,
    /// The clock file times stamp from: the process clock inside the
    /// machine, none in a bare drive as the tests build one - file times
    /// then stamp at the fixed Unix epoch, exactly the answer they report
    /// for a file no write ever timed.
    clock: Option<Arc<dyn Clock>>,
}

impl ObjectState {
    /// Machine-wide pipe end references, by handle value. The handle tables
    /// of Windows are per-process, which the machine-wide object table is
    /// not: the count stands in for them, so the object lives exactly as
    /// long as some process's descriptor or handle names it.
    pub(crate) fn pipe_ref_add(&mut self, handle: u64) {
        self.pipe_ref_add_for(handle, self.active_process);
    }

    fn pipe_ref_add_for(&mut self, handle: u64, pid: u32) {
        *self.pipe_refs.entry(handle).or_insert(0) += 1;
        *self.pipe_owners.entry((handle, pid)).or_insert(0) += 1;
    }

    fn has_pipe_reference(&self, handle: u64, pid: u32) -> bool {
        self.pipe_owners.contains_key(&(handle, pid))
            || (!self.pipe_refs.contains_key(&handle)
                && self.handle_owners.get(&handle) == Some(&pid))
    }

    /// True if the final reference to this numeric handle was released.
    pub(crate) fn pipe_ref_release(&mut self, handle: u64) -> bool {
        let key = (handle, self.active_process);
        if let Some(owner_count) = self.pipe_owners.get_mut(&key) {
            *owner_count -= 1;
            if *owner_count == 0 {
                self.pipe_owners.remove(&key);
            }
        } else if self.pipe_refs.contains_key(&handle) {
            return false;
        } else {
            return self.handle_owners.get(&handle) == Some(&self.active_process);
        }
        let count = self.pipe_refs.get_mut(&handle).expect("pipe reference");
        *count -= 1;
        if *count == 0 {
            self.pipe_refs.remove(&handle);
            true
        } else {
            false
        }
    }

    pub(super) fn close_pipe_handle(&mut self, handle: u64) -> Option<GuestObject> {
        if !self.pipe_ref_release(handle) {
            return None;
        }
        let removed = self.handles.remove(&handle)?;
        self.handle_owners.remove(&handle);
        if let GuestObject::Pipe { state, write } = &removed
            && !self.handles.values().any(|object| {
                matches!(object, GuestObject::Pipe { state: other, write: direction }
                    if write == direction && Arc::ptr_eq(state, other))
            })
        {
            let mut pipe = state.lock().expect("pipe state");
            if *write {
                pipe.write_open = false;
            } else {
                pipe.read_open = false;
            }
        }
        Some(removed)
    }

    /// Process ownership is recorded at handle creation, even though values
    /// are unique within the session. Inherited pipe descriptors additionally
    /// own references to the same numeric handle.
    fn close_process_handles(&mut self, pid: u32) {
        let previous = std::mem::replace(&mut self.active_process, pid);
        let pipes: Vec<_> = self
            .handles
            .iter()
            .filter_map(|(&handle, object)| {
                (matches!(object, GuestObject::Pipe { .. } | GuestObject::NamedPipe(_))
                    && self.has_pipe_reference(handle, pid))
                .then_some(handle)
            })
            .collect();
        for handle in pipes {
            while self.has_pipe_reference(handle, pid) {
                self.close_pipe_handle(handle);
            }
        }
        let owned: Vec<_> = self
            .handle_owners
            .iter()
            .filter_map(|(&handle, &owner)| {
                (owner == pid && !self.pipe_refs.contains_key(&handle)).then_some(handle)
            })
            .collect();
        for handle in owned {
            if let Some(GuestObject::File(file)) = self.handles.remove(&handle) {
                if let Some(ranges) = self.locks.get_mut(&file.path) {
                    ranges.retain(|&(owner, ..)| owner != handle);
                }
                let _ = self.file_closed(&file.path);
            }
            self.handle_owners.remove(&handle);
        }
        self.active_process = previous;
    }

    fn owned_handle(&self, handle: u64, pid: u32) -> Option<&GuestObject> {
        let object = self.handles.get(&handle)?;
        let owned = if matches!(object, GuestObject::Pipe { .. } | GuestObject::NamedPipe(_)) {
            self.has_pipe_reference(handle, pid)
        } else {
            self.handle_owners.get(&handle) == Some(&pid)
        };
        owned.then_some(object)
    }

    fn next_process_id(&mut self) -> u32 {
        self.last_process_id = self
            .last_process_id
            .max(0x4100)
            .checked_add(8)
            .expect("bounded process identifiers");
        self.last_process_id
    }

    fn next_handle(&self) -> Option<u64> {
        self.handle_after(1)
    }

    fn handle_after(&self, count: usize) -> Option<u64> {
        if count
            > MAX_OBJECT_HANDLES.saturating_sub(
                self.handles
                    .len()
                    .saturating_add(self.power_requests200.len()),
            )
        {
            return None;
        }
        self.last_handle.checked_add(4 * count as u64)
    }

    fn insert_handle(&mut self, handle: u64, object: GuestObject) {
        if self.handle_owners.len() >= MAX_OBJECT_HANDLES * 2 {
            self.handle_owners
                .retain(|handle, _| self.handles.contains_key(handle));
        }
        self.handles.insert(handle, object);
        self.handle_owners.insert(handle, self.active_process);
        self.last_handle = handle;
    }

    fn insert_child_process(
        &mut self,
        handle: u64,
        status: u32,
        signaled: bool,
        image_name: String,
    ) -> Arc<ChildProcess> {
        let child = Arc::new(ChildProcess {
            id: self.next_process_id(),
            parent_id: self.active_process,
            image_name,
            status: AtomicU32::new(status),
            ended: AtomicBool::new(signaled),
            job: Arc::new(jobs::Process::new()),
            runtime: Mutex::default(),
            signal: Arc::new(Mutex::new(events::Waitable::Event {
                manual_reset: true,
                signaled,
            })),
        });
        if signaled {
            child.job.finish();
        }
        self.child_processes
            .retain(|_, process| process.strong_count() != 0);
        self.child_processes
            .insert(child.id, Arc::downgrade(&child));
        self.insert_handle(handle, GuestObject::ChildProcess(Arc::clone(&child)));
        child
    }

    fn check_access(&self, handle: u64, required: u32) -> Result<(), u32> {
        if handle == CURRENT_THREAD {
            return Ok(());
        }
        match self.handles.get(&handle) {
            Some(GuestObject::Thread(access)) if access & required != 0 => Ok(()),
            Some(GuestObject::Thread(_)) => Err(ERROR_ACCESS_DENIED),
            _ => Err(ERROR_INVALID_HANDLE),
        }
    }
}

/// Launch state that owns the process until deferred execution completes.
/// A zero standard handle selects inherited wiring.
pub(crate) struct PendingChild {
    pub argv: Vec<String>,
    process: Arc<ChildProcess>,
    standard_handles: [u64; 3],
    inherit_crt: bool,
    /// An explicit `lpEnvironment` block, or none for the inheritance the
    /// child state's clone of the parent's environment already provides.
    pub environment: Option<Vec<(String, String)>>,
}

#[derive(Default)]
pub(crate) struct GameInputVirtual {
    keyboard_device: Option<xenora_gameinput::DeviceId>,
    mouse_device: Option<xenora_gameinput::DeviceId>,
    keyboard: xenora_gameinput::KeyboardState,
    mouse: xenora_gameinput::MouseState,
}

pub struct ServicesState {
    pub clock: Arc<dyn Clock>,
    clock_origin: u64,
    pub process_id: u32,
    parent_process_id: u32,
    /// The highest committed byte count and private byte count this process
    /// has reported, behind PeakWorkingSetSize and PeakPagefileUsage.
    peak_working_set: AtomicU64,
    peak_private_usage: AtomicU64,
    break_on_termination: AtomicBool,
    main_thread_priority: AtomicI32,
    priority_boost_disabled: AtomicBool,
    pub thread_id: u32,
    /// Characteristics the guest is told it runs on. These are simulated and
    /// independent of the host; see [`sysinfo::HostCapabilities`] for the host.
    pub guest_profile: sysinfo::GuestSystemProfile,
    /// Kernel objects and the synthetic drive. Behind an Arc so a spawned
    /// child process shares the one machine-wide filesystem with its parent
    /// while every other piece of process state is its own.
    objects: Arc<Mutex<ObjectState>>,
    session: Arc<session_namespace::SessionNamespace>,
    mapping_views: Mutex<MappingViews>,
    pub(crate) session_schedule: Arc<session_schedule::SessionSchedule>,
    job_process: Arc<jobs::Process>,
    child_control: Option<Arc<ChildProcess>>,
    pub(crate) managed_child: bool,
    child_interpreted: AtomicBool,
    child_quantum: AtomicUsize,
    windows: Arc<Mutex<user32::WindowState>>,
    provisioned_modules: Mutex<Option<Arc<crate::module_store::ProvisionedModuleStore>>>,
    last_errors: Mutex<BTreeMap<u64, u32>>,
    error_mode: Mutex<u32>,
    /// The mode reported by AreFileApisANSI. The synthetic drive keeps its
    /// UTF-8 narrow paths in either mode.
    file_apis_ansi: AtomicBool,
    crt_arguments: Mutex<crt_arguments::CrtArguments>,
    /// Live guest `_create_locale` handles and their bounded encoding choice.
    pub(crate) crt_format_locales: Mutex<BTreeMap<u64, crt_format::GuestEncoding>>,
    console: Mutex<ConsoleState>,
    /// The COM apartment of each guest thread and the task allocator.
    com: Mutex<com::Com>,
    com_providers: Mutex<std::collections::BTreeMap<[u8; 16], com_provider::Entry>>,
    com_fixture: Mutex<com_fixture::Fixture>,
    /// Process-local Media Foundation startup accounting and COM identities.
    mf_startup_count: Mutex<u32>,
    mf_readwrite: mfreadwrite::Shared,
    d3dcompiler: d3dcompiler::Shared,
    runtime_dll_provider: Mutex<gaming_runtime::RuntimeDllProviderSlot>,
    pub(crate) com_ext: Mutex<com_ext::ComExt>,
    dbghelp: Mutex<dbghelp::DebugHelpState>,
    pub(crate) oleauto: Mutex<oleauto::OleAuto>,
    pub(crate) ole_storage: Mutex<ole_storage::OleStorage>,
    /// The in-memory property stores and their guest-visible vtables.
    propsys: Mutex<propsys::PropSys>,
    pub(crate) network: Mutex<network::Network>,
    pub(crate) eventing: Mutex<eventing::Eventing>,
    pub(crate) rpc_binding: Mutex<rpc::binding::BindingState>,
    pub(crate) rpc_context: Mutex<rpc::context::ContextState>,
    pub(crate) rpc_mes: Mutex<rpc::mes::MesState>,
    /// The process-local DirectStorage COM objects and host queue factory.
    /// Nothing here is global or shared between two `ServicesState` values.
    pub(crate) dstorage: Mutex<dstorage::DStorage>,
    pub(crate) d2d1: Mutex<d2d1::D2D1>,
    pub(crate) d3d11: Mutex<d3d11::D3d11>,
    pub(crate) d3d12: Mutex<d3d12::D3d12>,
    /// The Xbox-flavored COM object registry backing the legacy `d3d12.dll`
    /// device implementation. Registration publishes it once so sibling
    /// services can validate object liveness across the two implementations.
    pub(crate) d3d12_com: OnceLock<Arc<Mutex<d3d12_device::Objects>>>,
    pub(crate) d3d9: Mutex<d3d9::D3d9>,
    pub(crate) gdi32: Mutex<gdi32::GdiState>,
    pub(crate) dwrite: Mutex<dwrite::DWrite>,
    pub(crate) dxgi: Mutex<dxgi::DxgiState>,
    pub(crate) wic: Mutex<wincodec::WicState>,
    user32_windows: Arc<Mutex<user32::WindowState>>,
    user32_messages: Arc<Mutex<user32::MessageState>>,
    phoenix_wnf: Mutex<BTreeMap<u64, (u32, Vec<u8>)>>,
    phoenix_providers: Mutex<phoenix_provider_services::Providers>,
    phoenix_certificates: Mutex<phoenix_cert_wnf::Certificates>,
    phoenix_wnf_subscriptions: Mutex<phoenix_cert_wnf::Subscriptions>,
    phoenix_dialog: Mutex<Option<phoenix_final_services::DialogHandler>>,
    pub(crate) winrt: Mutex<winrt::WinRt>,
    winrt_system: Mutex<winrt_system::System>,
    startup: Mutex<startup_info::StartupState>,
    synch: Mutex<synch::Synch>,
    pub(crate) fibers: Mutex<fibers::FiberSet>,
    crt_streams: Mutex<crt_streams::StandardStreams>,
    /// Process-local winpthreads key values and default mutex ownership.
    pub(crate) pthreads: Mutex<static_cxx::Pthreads>,
    guest_registry: Mutex<registry::GuestRegistry>,
    security_tokens: Mutex<advapi::token_state::TokenState>,
    /// The per-session timezone and geolocation state of the NLS services.
    pub(crate) nls: Mutex<nls::NlsState>,
    /// Lazy guest cells for the four codecvt locale identifiers.
    codecvt_ids: Mutex<[Option<u64>; 4]>,
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// The shared scan position of `strtok`, one per CRT instance exactly as
    /// the CRT documents — the reason the CRT later grew `strtok_s`.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live cryptographic provider tokens of the process, as a token
    /// lifecycle in the process table exactly as the API models it.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// The shared scan position of `strtok`, one per CRT instance exactly as
    /// the CRT documents — the reason the CRT later grew `strtok_s`.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The private backing heap behind the movable local-memory handles,
    /// shared with the public heap services so they never accept it.
    pub(crate) local_heap_backing: Arc<std::sync::atomic::AtomicU64>,
    /// The lazy private heap owning the narrow environment-block copies, so
    /// neither the wide release nor a process-heap free can release them.
    pub(crate) narrow_environment_heap: Mutex<Option<u64>>,
    pub(crate) crypto_providers: Mutex<advapi::CryptoProviders>,
    pub(crate) crypt32: Mutex<crypt32::Crypt32State>,
    pub(crate) secur32: Mutex<secur32::SspiState>,
    pub(crate) wintrust: Mutex<wintrust::WinTrustState>,
    pub(crate) cabinet: Mutex<cabinet::CabinetState>,
    /// The legacy CRT's `rand` seeds per thread, independent of the UCRT's —
    /// the two libraries are separate CRT instances on Windows.
    pub(crate) crt_rand_legacy: crt_legacy::RandState,
    /// The UCRT's `rand` seeds per thread.
    pub(crate) crt_rand_ucrt: crt_legacy::RandState,
    /// The legacy CRT's file creation mask: state without effect today,
    /// which is what makes `_umask` partial.
    pub(crate) crt_umask: Mutex<u64>,
    /// The live CNG random-generation provider tokens of the process. The
    /// token values come from a machine-wide atomic so a handle from one
    /// process can never equal a handle in another's table.
    pub(crate) cng: Mutex<advapi::CngState>,
    pub(crate) ncrypt: Mutex<ncrypt::NcryptState>,
    pub(crate) ncrypt_profile: NcryptProfile,
    pub(crate) crt_strtok_position: Mutex<u64>,
    /// The scan position of `wcstok` called with a null context, which is the
    /// path the UCRT header's `_wcstok` inline takes. The secure export and
    /// the context-bearing form never read it.
    pub(crate) crt_wcstok_position: Mutex<u64>,
    pub(crate) safer_levels: Mutex<advapi::SaferLevels>,
    pub(crate) msvc_lockit_slots: Mutex<Option<u64>>,
    /// Per-process locale and sparse iostream state.
    pub(crate) msvc_locale_shared: msvc_locale::Shared,
    pub(crate) msvc_ios_storage: Arc<msvc_ios_storage::Storage>,
    /// The MSVC classic ctype canonical table fallback, lazily allocated in
    /// guest memory exactly as the handwritten provider allocated it.
    pub(crate) msvc_ctype_canonical: Mutex<Option<u64>>,
    /// The MSVC ios_base::Init machinery: the initialization count cell and
    /// the two standard ostream object slots, lazily allocated in guest
    /// memory exactly as the handwritten providers allocated them. The
    /// ostream slots are shared Arc-wise with the still-handwritten flush
    /// and write registrations until those migrate in turn.
    pub(crate) ios_init_count: Mutex<Option<u64>>,
    pub(crate) msvc_standard_ostreams: Arc<Mutex<[Option<u64>; 2]>>,
    crt_clock: Mutex<crt_clock::ClockServices>,
    pub(crate) threads: Mutex<threads::ThreadTable>,
    pub(crate) hooks: Arc<threads::SchedulerHooks>,
    /// Functions registered with `atexit`, run in reverse order by `_cexit`.
    atexit: Mutex<Vec<u64>>,
    exe_tls_exit: Mutex<(bool, Option<u64>)>,
    /// The process environment the kernel32 services maintain, insertion
    /// ordered with the original name casing preserved. Lookups are
    /// case-insensitive, as the Windows environment is. Starts empty: no
    /// host variable passes through. The C runtime's `_environ` does not
    /// follow it, which is the real Windows behaviour: the CRT keeps its own
    /// copy, and only `_putenv` would update that one.
    pub(crate) environment: Mutex<Vec<(String, String)>>,
    /// The C runtime's own environment copy, separate from the kernel32
    /// block as it is on Windows: only `_putenv` writes it, and `getenv`
    /// reads it. Each entry is the variable's original name casing and the
    /// guest address of the CRT-owned `NAME=VALUE` string copy.
    pub(crate) crt_environment: Mutex<Vec<(String, u64)>>,
    /// The entry executable's image bytes, kept so a `_spawnve` of the
    /// program itself can load the child without the host file. Set once by
    /// the runner before the run; empty in tests that never spawn.
    spawn_image: Mutex<Option<(String, Arc<Vec<u8>>)>>,
    /// Finished `_P_NOWAIT` children by synthetic process handle: the child
    /// ran to completion inside the spawn, so the handle only ever waits on
    /// a status already known.
    spawn_children: Mutex<BTreeSet<u64>>,
    /// Microsoft STL condition notifications registered for thread exit,
    /// in registration order. See `msvc_xnotify`.
    pub(crate) exit_notifications: Mutex<Vec<msvc_xnotify::ExitNotification>>,
    /// `CreateProcess` children not yet run: the machine has no concurrent
    /// processes, so the child executes when the parent waits on it - the
    /// point where the synchronous world can no longer proceed without it.
    /// The spec is everything the execution needs, captured at creation.
    pub(crate) pending_children: Mutex<BTreeMap<u32, PendingChild>>,
    /// Emulated thread-local storage: the block each guest thread owns for
    /// each thread-local variable, keyed by the guest thread and then by the
    /// address of the variable's descriptor.
    pub(crate) emutls: Mutex<BTreeMap<u64, BTreeMap<u64, u64>>>,
    /// Itanium C++ ABI guard variables for thread-safe function-local statics.
    pub(crate) cxx_guards: Mutex<cxx_abi::GuardTable>,
    /// The status the guest process exited with. Set once.
    exit_status: Mutex<Option<u32>>,
    shutdown_status: Mutex<Option<u32>>,
    /// How many process write-barrier points the guest has requested. It is
    /// Xenora's observable record of `FlushProcessWriteBuffers`, not a model
    /// of an interprocessor interrupt or other hardware write queues.
    pub(crate) process_barrier_epoch: AtomicU64,
    // A spawned child shares the machine-wide object table: its exit must
    // not wipe objects the parent and siblings still reference. The root
    // process owns the table and closes everything when it ends.
    shares_object_table: bool,
    crt_startup: Mutex<crt_startup::CrtStartup>,
    winhttp: Mutex<winhttp::WinHttpHandles>,
    winmm: Mutex<winmm::WinmmState>,
    dsound: Mutex<dsound::DirectSound>,
    legacy_audio: Mutex<legacy_audio::LegacyAudio>,
    messages202: Mutex<win32_compat_batch202::Messages202>,
    tokens208: Mutex<win32_compat_batch208::Tokens208>,
    providers212: Mutex<win32_compat_batch212::Providers212>,
    rpc213: Mutex<win32_compat_batch213::Rpc213>,
    xinput: Mutex<xinput::Slots>,
    pub(crate) xusers: Mutex<xuser::XUsers>,
    pub(crate) xgamesaves: Mutex<xgamesave::XGameSaves>,
    xinput_enabled: AtomicBool,
    /// Deterministic GameInput-style host device/reading model shared by the
    /// guest v0 ABI. The four XInput slots mirror into it through stable IDs.
    pub(crate) gameinput: xenora_gameinput::GameInputHost,
    gameinput_xinput: Mutex<[Option<xenora_gameinput::DeviceId>; 4]>,
    /// Reading sequences whose true publication timestamp is zero micros. The
    /// host model reserves timestamp zero, so the XInput mirror publishes those
    /// snapshots at one micros and records them here; the v0 service reports
    /// and ages them at their true zero timestamp.
    pub(crate) gameinput_zero_timestamps: Mutex<BTreeSet<u64>>,
    gameinput_virtual: Mutex<GameInputVirtual>,
    hid: Mutex<hid::HidState>,
    dinput8: Mutex<dinput8::Shared>,
    winsock: Mutex<winsock::Winsock>,
    task_fixture: Mutex<task_fixture::TaskFixture>,
    platform_fixture: Mutex<platform_fixture::PlatformFixture>,
    gdk_queues: Mutex<gdk_queue::QueueHandles>,
    xasync_ops: Mutex<xasync::AsyncOperations>,
    gdk_queue_changed: Condvar,
    winsock_changed: Condvar,
    threadpool: Mutex<threadpool::ThreadpoolState>,
    pub next_alloc_addr: AtomicU64,
    pub graphics: Arc<Mutex<crate::graphics::GraphicsContext>>,
    /// The WASAPI endpoint objects of the guest process.
    wasapi: Mutex<wasapi::Wasapi>,
    /// The XAudio2 objects of the guest process.
    xaudio2: Mutex<xaudio2::XAudio2>,
    x3daudio: Mutex<x3daudio::X3daudio>,
    /// Static TLS templates of the initial package images, captured once the
    /// package preparation assigns the process-global indexes. Every created
    /// worker replicates them into independent per-thread storage; empty in
    /// synthetic startup and module-free runs.
    static_tls_templates: std::sync::Arc<Mutex<Vec<crate::module_tls::StaticTlsTemplate>>>,
}

/// The console state: the mode bits round-tripping per handle and the
/// redirected standard handles, package 8 first part of #459. The defaults
/// are the fixed pseudo-handles of `services/console.rs`.
#[derive(Default)]
struct ConsoleState {
    input_handle: Option<u64>,
    output_handle: Option<u64>,
    error_handle: Option<u64>,
    input_mode: u32,
    output_mode: u32,
    initialized: bool,
    /// The console title as wide characters, empty until set. The narrow
    /// forms convert with the console code page, which is UTF-8.
    title: Vec<u16>,
}

/// The image name a process reports: the loaded executable's name, or the
/// guest harness's conventional name when none was recorded. Toolhelp32,
/// PSAPI and the module catalog must agree on this single fact.
pub(super) fn process_handle_ok(state: &ServicesState, process: u64) -> bool {
    if process == CURRENT_PROCESS {
        return true;
    }
    let objects = state.objects.lock().expect("guest object state");
    matches!(objects.handles.get(&process), Some(GuestObject::Process))
}

pub(super) fn image_name(state: &ServicesState) -> String {
    let name = state.spawn_image_name();
    if name.is_empty() {
        "xenora-guest.exe".to_owned()
    } else {
        name
    }
}

impl ServicesState {
    /// Install fixture bytes as a synthetic drive file for witnesses that
    /// load content through the guest file services.
    pub fn install_drive_file(&self, path: &str, bytes: &[u8]) {
        self.objects
            .lock()
            .expect("guest object state")
            .install_drive_file(path, bytes);
    }

    /// Select the host root below which local XGameSave providers persist.
    ///
    /// The root is host configuration, never a guest path. It may be changed
    /// only before any save provider, container or update exists. Returns
    /// whether the root was installed.
    /// Select the host root below which local XGameSave providers persist.
    ///
    /// This overrides the host's `XENORA_SAVE_ROOT` setting and never reads
    /// the guest environment. The root may be changed only while no save
    /// provider, container or update exists. Returns whether it was installed.
    pub fn set_save_root(&self, root: impl Into<std::path::PathBuf>) -> bool {
        let mut saves = self.xgamesaves.lock().expect("XGameSave state");
        if saves.has_open_objects() {
            return false;
        }
        saves.root = Some(root.into());
        true
    }

    pub(crate) fn threadpool(&self) -> &Mutex<threadpool::ThreadpoolState> {
        &self.threadpool
    }

    pub(crate) fn winsock(&self) -> std::sync::MutexGuard<'_, winsock::Winsock> {
        self.winsock.lock().expect("Winsock state")
    }

    /// Record the static TLS templates of the initial package images.
    /// Replacing an earlier batch is correct because a state object belongs
    /// to one package run at a time.
    pub(crate) fn set_static_tls_templates(
        &self,
        templates: Vec<crate::module_tls::StaticTlsTemplate>,
    ) {
        *self
            .static_tls_templates
            .lock()
            .expect("static TLS template state") = templates;
    }

    /// The templates every created worker replicates, in package order.
    /// Shared handle to the replication list, for callback tasks that must
    /// withdraw templates when a load fails after publication.
    pub(crate) fn static_tls_templates_shared(
        &self,
    ) -> std::sync::Arc<Mutex<Vec<crate::module_tls::StaticTlsTemplate>>> {
        self.static_tls_templates.clone()
    }

    /// Append runtime-loaded module templates so workers created afterwards
    /// replicate correct static TLS storage. Publication ordering matches the
    /// catalog: templates appear only after the whole preparation succeeded.
    pub(crate) fn append_static_tls_templates(
        &self,
        templates: Vec<crate::module_tls::StaticTlsTemplate>,
    ) {
        self.static_tls_templates
            .lock()
            .expect("static TLS templates")
            .extend(templates);
    }

    /// Drop every template owned by one module image base, so workers created
    /// after an unload never replicate storage into released image memory.
    pub(crate) fn remove_static_tls_templates_for(&self, owner_base: u64) {
        self.static_tls_templates
            .lock()
            .expect("static TLS templates")
            .retain(|template| template.owner_base != owner_base || owner_base == 0);
    }

    pub(crate) fn static_tls_templates(&self) -> Vec<crate::module_tls::StaticTlsTemplate> {
        self.static_tls_templates
            .lock()
            .expect("static TLS template state")
            .clone()
    }
}

impl ConsoleState {
    fn handle(&mut self, kind: u32) -> Option<u64> {
        self.initialize();
        match kind {
            console::STD_INPUT => Some(self.input_handle.unwrap()),
            console::STD_OUTPUT => Some(self.output_handle.unwrap()),
            console::STD_ERROR => Some(self.error_handle.unwrap()),
            _ => None,
        }
    }

    fn initialize(&mut self) {
        if self.initialized {
            return;
        }
        self.input_handle = Some(console::INPUT_HANDLE);
        self.output_handle = Some(console::OUTPUT_HANDLE);
        self.error_handle = Some(console::ERROR_HANDLE);
        self.input_mode = console::DEFAULT_INPUT_MODE;
        self.output_mode = console::DEFAULT_OUTPUT_MODE;
        self.initialized = true;
    }
}

impl ServicesState {
    /// Attach explicit protected profile storage before starting the guest.
    /// Fresh processes have separate live handles even when sharing a profile.
    pub fn with_ncrypt_profile(mut self, profile: NcryptProfile) -> Self {
        self.ncrypt_profile = profile;
        self
    }

    /// Return the owned synthetic key-storage profile for another startup.
    pub fn ncrypt_profile(&self) -> NcryptProfile {
        self.ncrypt_profile.clone()
    }

    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let objects_clock = Arc::clone(&clock);
        // DXGI swapchain creation sizes itself from the client extent of the
        // window the guest actually created through user32. Both fields must
        // therefore be one shared table, not two parallel instances.
        let shared_windows: Arc<Mutex<user32::WindowState>> = Arc::default();
        Self {
            clock_origin: clock.performance_count(),
            clock,
            priority_boost_disabled: AtomicBool::new(false),
            process_id: 0x4100, // Synthetic process ID
            parent_process_id: 0,
            peak_working_set: AtomicU64::new(0),
            peak_private_usage: AtomicU64::new(0),
            break_on_termination: AtomicBool::new(false),
            main_thread_priority: AtomicI32::new(0),
            thread_id: 0x4104, // Synthetic main thread ID
            guest_profile: sysinfo::GuestSystemProfile::default(),
            objects: {
                let objects = ObjectState {
                    clock: Some(objects_clock),
                    active_process: 0x4100,
                    last_process_id: 0x4100,
                    ..ObjectState::default()
                };
                Arc::new(Mutex::new(objects))
            },
            session: Arc::default(),
            mapping_views: Mutex::default(),
            session_schedule: Arc::default(),
            job_process: Arc::new(jobs::Process::new()),
            child_control: None,
            managed_child: false,
            child_interpreted: AtomicBool::new(false),
            child_quantum: AtomicUsize::new(crate::scheduler::DEFAULT_QUANTUM),
            local_heap_backing: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            narrow_environment_heap: Mutex::new(None),
            crypto_providers: Mutex::new(advapi::CryptoProviders::default()),
            crypt32: Mutex::new(crypt32::Crypt32State::default()),
            secur32: Mutex::default(),
            wintrust: Mutex::default(),
            cabinet: Mutex::default(),
            cng: Mutex::default(),
            ncrypt: Mutex::default(),
            ncrypt_profile: NcryptProfile::default(),
            crt_rand_legacy: crt_legacy::RandState::default(),
            crt_rand_ucrt: crt_legacy::RandState::default(),
            crt_umask: Mutex::new(0),
            crt_strtok_position: Mutex::new(0),
            crt_wcstok_position: Mutex::new(0),
            safer_levels: Mutex::new(advapi::SaferLevels::default()),
            provisioned_modules: Mutex::new(None),
            last_errors: Mutex::default(),
            error_mode: Mutex::new(0),
            file_apis_ansi: AtomicBool::new(true),
            crt_arguments: Mutex::default(),
            crt_format_locales: Mutex::default(),
            startup: Mutex::default(),
            synch: Mutex::default(),
            fibers: Mutex::default(),
            crt_streams: Mutex::default(),
            pthreads: Mutex::default(),
            guest_registry: Mutex::default(),
            security_tokens: Mutex::default(),
            nls: Mutex::default(),
            codecvt_ids: Mutex::new([None; 4]),
            msvc_lockit_slots: Mutex::new(None),
            msvc_locale_shared: msvc_locale::shared_state(),
            msvc_ios_storage: msvc_ios_storage::Storage::new(),
            msvc_ctype_canonical: Mutex::new(None),
            ios_init_count: Mutex::new(None),
            msvc_standard_ostreams: Arc::new(Mutex::new([None; 2])),
            crt_clock: Mutex::default(),
            exit_notifications: Mutex::new(Vec::new()),
            console: Mutex::default(),
            com: Mutex::default(),
            com_providers: Mutex::default(),
            com_fixture: Mutex::default(),
            mf_startup_count: Mutex::default(),
            mf_readwrite: Arc::default(),
            d3dcompiler: Arc::default(),
            dbghelp: Mutex::default(),
            runtime_dll_provider: Mutex::default(),
            com_ext: Mutex::default(),
            oleauto: Mutex::default(),
            ole_storage: Mutex::default(),
            propsys: Mutex::default(),
            network: Mutex::default(),
            eventing: Mutex::default(),
            rpc_binding: Mutex::default(),
            rpc_context: Mutex::default(),
            rpc_mes: Mutex::default(),
            dstorage: Mutex::default(),
            d2d1: Mutex::default(),
            d3d11: Mutex::default(),
            d3d12: Mutex::default(),
            d3d12_com: OnceLock::new(),
            d3d9: Mutex::default(),
            gdi32: Mutex::default(),
            dwrite: Mutex::default(),
            dxgi: Mutex::default(),
            wic: Mutex::default(),
            user32_windows: Arc::clone(&shared_windows),
            user32_messages: Arc::default(),
            phoenix_wnf: Mutex::default(),
            phoenix_providers: Mutex::default(),
            phoenix_certificates: Mutex::default(),
            phoenix_wnf_subscriptions: Mutex::default(),
            phoenix_dialog: Mutex::default(),
            winrt: Mutex::default(),
            winrt_system: Mutex::default(),
            threads: Mutex::default(),
            hooks: Arc::default(),
            atexit: Mutex::default(),
            exe_tls_exit: Mutex::default(),
            environment: Mutex::default(),
            crt_environment: Mutex::default(),
            spawn_image: Mutex::new(None),
            spawn_children: Mutex::default(),
            pending_children: Mutex::default(),
            emutls: Mutex::default(),
            cxx_guards: Mutex::default(),
            exit_status: Mutex::default(),
            shutdown_status: Mutex::default(),
            process_barrier_epoch: AtomicU64::new(0),
            shares_object_table: false,
            crt_startup: Mutex::default(),
            winhttp: Mutex::default(),
            winmm: Mutex::default(),
            dsound: Mutex::default(),
            legacy_audio: Mutex::default(),
            messages202: Mutex::default(),
            tokens208: Mutex::default(),
            providers212: Mutex::default(),
            rpc213: Mutex::default(),
            xinput: Mutex::default(),
            xusers: Mutex::default(),
            xgamesaves: Mutex::default(),
            xinput_enabled: AtomicBool::new(true),
            gameinput: xenora_gameinput::GameInputHost::new(),
            gameinput_xinput: Mutex::default(),
            gameinput_zero_timestamps: Mutex::default(),
            gameinput_virtual: Mutex::default(),
            hid: Mutex::default(),
            dinput8: Mutex::default(),
            winsock: Mutex::default(),
            task_fixture: Mutex::default(),
            platform_fixture: Mutex::default(),
            gdk_queues: Mutex::default(),
            xasync_ops: Mutex::default(),
            gdk_queue_changed: Condvar::new(),
            winsock_changed: Condvar::new(),
            threadpool: Mutex::default(),
            next_alloc_addr: AtomicU64::new(0x0000_0002_0000_0000), // 8GB guest heap
            windows: shared_windows,
            graphics: Arc::new(Mutex::new(crate::graphics::GraphicsContext::new())),
            wasapi: Mutex::default(),
            xaudio2: Mutex::default(),
            x3daudio: Mutex::default(),
            static_tls_templates: std::sync::Arc::new(Mutex::default()),
        }
    }

    /// Consume the next 48 kHz stereo frames from started WASAPI render streams.
    pub fn drain_wasapi_pcm(&self, frames: usize) -> Vec<f32> {
        self.drain_wasapi_pcm_wide(frames)
            .into_iter()
            .map(|sample| sample.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32)
            .collect()
    }

    pub(crate) fn drain_wasapi_pcm_wide(&self, frames: usize) -> Vec<f64> {
        let now = self.clock.performance_count();
        self.wasapi.lock().expect("WASAPI state").drain(frames, now)
    }

    /// Whether a WASAPI render or capture stream is currently started.
    pub fn has_started_wasapi(&self) -> bool {
        self.wasapi.lock().expect("WASAPI state").has_started()
    }

    /// The XAudio2 objects of the guest process.
    pub(crate) fn xaudio2(&self) -> std::sync::MutexGuard<'_, xaudio2::XAudio2> {
        self.xaudio2.lock().expect("XAudio2 state")
    }

    pub(crate) fn x3daudio(&self) -> std::sync::MutexGuard<'_, x3daudio::X3daudio> {
        self.x3daudio.lock().expect("X3DAudio state")
    }

    /// The diagnostics of the XAudio2 model.
    ///
    /// The counters describe the model only. They say nothing about audio
    /// that a guest would hear.
    pub fn xaudio2_diagnostics(&self) -> xenora_xaudio2::Diagnostics {
        self.xaudio2().runtime.diagnostics()
    }

    /// The counters of the XAudio2 calls the loader refused.
    pub fn xaudio2_call_diagnostics(&self) -> xaudio2::Diagnostics {
        self.xaudio2().diagnostics
    }

    /// The version argument a guest recorded when it created an engine.
    pub fn xaudio2_engine_version(&self, address: u64) -> Option<u32> {
        self.xaudio2()
            .objects
            .get(&address)
            .map(|object| object.version)
    }
    /// Give a hosted C program the arguments its `main` receives in `argv`,
    /// program name first. Call it before running the guest: the C runtime's
    /// startup code builds `argv` once, and a call after that, or after the
    /// guest has read its command line, is refused.
    ///
    /// The strings reach the guest as their bytes; no code page is applied.
    /// A host that never calls this gives the program one argument, the empty
    /// string. An empty slice gives it none.
    /// Give a hosted C program the bytes it reads from `stdin`, before the
    /// run. Text mode is applied when they are stored: CR LF pairs become
    /// one line feed. Calling it after the guest started has no effect on
    /// what it already read, so hosts should call it before running.
    /// Admit the closed-world provisioned module store for runtime loading.
    /// The host calls this once before execution; `LoadLibrary` never turns a
    /// guest string into a host path, it only ever names one of these images.
    pub fn set_provisioned_modules(&self, store: crate::module_store::ProvisionedModuleStore) {
        *self
            .provisioned_modules
            .lock()
            .expect("provisioned modules") = Some(Arc::new(store));
    }

    /// The provisioned module store, if the host admitted one.
    pub(crate) fn provisioned_modules(
        &self,
    ) -> Option<Arc<crate::module_store::ProvisionedModuleStore>> {
        self.provisioned_modules
            .lock()
            .expect("provisioned modules")
            .clone()
    }

    pub fn set_standard_input(&self, bytes: &[u8]) {
        self.crt_streams().set_input(bytes);
    }

    pub fn set_program_arguments(&self, arguments: &[&str]) -> Result<(), ProgramArgumentsError> {
        self.crt_arguments().supply(arguments)
    }

    fn crt_arguments(&self) -> std::sync::MutexGuard<'_, crt_arguments::CrtArguments> {
        self.crt_arguments.lock().expect("program arguments")
    }

    /// Keep the entry executable's image bytes for a later `_spawnve` of the
    /// program itself. The runner calls this once before the run. The image
    /// is provisioned into the synthetic drive at the same time, because it
    /// honestly exists in the guest world: a CRT that probes the module path
    /// with `GetFileAttributesEx`, as the win32 fork emulation does before
    /// re-executing the program, or one that reads the image bytes, sees
    /// exactly what was started. Provisioning is all-or-nothing inside the
    /// drive's ordinary bounds: an image that does not fit stays absent
    /// rather than truncated, which would answer reads wrongly.
    pub fn set_spawn_image(&self, name: &str, bytes: &[u8]) {
        *self.spawn_image.lock().expect("spawn image") =
            Some((name.to_owned(), Arc::new(bytes.to_vec())));
        if let Some(key) = ObjectState::drive_path(name.as_bytes()) {
            let mut objects = self.objects.lock().expect("guest object state");
            if objects.drive_file_len(&key).is_none()
                && objects.drive_create(&key)
                && objects.drive_write(&key, 0, bytes) != Some(true)
            {
                objects.drive_remove(&key);
            }
        }
    }

    /// The kept entry image, when the runner stored one.
    pub(crate) fn spawn_image(&self) -> Option<Arc<Vec<u8>>> {
        self.spawn_image
            .lock()
            .expect("spawn image")
            .as_ref()
            .map(|(_, bytes)| Arc::clone(bytes))
    }

    /// Register a finished `_P_NOWAIT` child, returning its synthetic
    /// process handle. Public for the integration tests that dispatch the
    /// wait services directly, exactly as `set_spawn_image` is public for
    /// the spawn fixtures.
    pub fn finish_spawn_child(&self, status: u32) -> u64 {
        // The child becomes a real object-table handle: waitable, closeable
        // and re-openable through OpenProcess like any Windows process.
        let mut objects = self.objects.lock().expect("guest object state");
        // At the object-table cap the fallback number keeps the CRT wait
        // working, one machine-limit over the documented count.
        let handle = objects.next_handle().unwrap_or(0x5100);
        objects.insert_child_process(handle, status, true, String::new());
        self.spawn_children
            .lock()
            .expect("spawn children")
            .insert(handle);
        handle
    }

    /// Collect a finished child, as `waitpid`/`_cwait` do: the status, once,
    /// or nothing when the handle is not a child of this process.
    pub(crate) fn collect_spawn_child(&self, handle: u64) -> Option<u32> {
        if !self
            .spawn_children
            .lock()
            .expect("spawn children")
            .remove(&handle)
        {
            return None;
        }
        let objects = self.objects.lock().expect("guest object state");
        match objects.owned_handle(handle, self.process_id) {
            Some(GuestObject::ChildProcess(child)) => Some(child.status()),
            _ => None,
        }
    }

    /// The file name the kept image was loaded as, for the spawn match.
    pub(crate) fn spawn_image_name(&self) -> String {
        self.spawn_image
            .lock()
            .expect("spawn image")
            .as_ref()
            .map(|(name, _)| name.clone())
            .unwrap_or_default()
    }

    /// Append a finished child's captured output to this process's own
    /// capture, as inherited standard handles would have produced it. The
    /// parent was suspended for the whole `_P_WAIT`, so nothing interleaves;
    /// stderr follows stdout here only because the two captures are separate.
    pub(crate) fn forward_child_output(&self, stdout: &[u8], stderr: &[u8]) {
        let mut streams = self.crt_streams();
        streams.console_write(false, stdout);
        streams.console_write(true, stderr);
    }

    /// The process state of a spawned child: everything a process owns is
    /// fresh, except the machine-wide filesystem and kernel object table,
    /// which the child shares with its parent, and the clock, which is the
    /// one machine clock. The environment and the current directory copy at
    /// spawn time, as they do on Windows; either process changing its own
    /// afterwards does not move the other's.
    pub(crate) fn child_for_spawn(&self) -> Arc<Self> {
        let pid = self
            .objects
            .lock()
            .expect("guest object state")
            .next_process_id();
        self.child_with_identity(pid, Arc::new(jobs::Process::new()), None, false, true)
    }

    fn child_for_process(
        &self,
        process: &Arc<ChildProcess>,
        managed: bool,
        inherit_crt: bool,
    ) -> Arc<Self> {
        let child = self.child_with_identity(
            process.id,
            Arc::clone(&process.job),
            Some(Arc::clone(process)),
            managed,
            inherit_crt,
        );
        *process.runtime.lock().expect("child runtime") = Some(Arc::downgrade(&child));
        child
    }

    fn child_with_identity(
        &self,
        pid: u32,
        job_process: Arc<jobs::Process>,
        child_control: Option<Arc<ChildProcess>>,
        managed_child: bool,
        inherit_crt: bool,
    ) -> Arc<Self> {
        // The machine-wide filesystem and object table is the parent's own:
        // files the parent wrote are visible to the child and vice versa.
        Arc::new(ServicesState {
            process_id: pid,
            parent_process_id: self.process_id,
            thread_id: pid + 4,
            objects: Arc::clone(&self.objects),
            session: Arc::clone(&self.session),
            session_schedule: if managed_child {
                Arc::clone(&self.session_schedule)
            } else {
                Arc::default()
            },
            job_process,
            child_control: child_control.clone(),
            managed_child,
            child_interpreted: AtomicBool::new(self.child_interpreted.load(Ordering::Relaxed)),
            child_quantum: AtomicUsize::new(self.child_quantum.load(Ordering::Relaxed)),
            provisioned_modules: Mutex::new(
                self.provisioned_modules
                    .lock()
                    .expect("provisioned modules")
                    .clone(),
            ),
            environment: Mutex::new(
                self.environment
                    .lock()
                    .expect("process environment")
                    .clone(),
            ),
            // The CRT descriptor wiring inherits, as a `_spawnve` child's
            // does on Windows: the pipes the parent created are the child's
            // own descriptors, which the shell redirection needs.
            crt_streams: Mutex::new(if inherit_crt {
                self.crt_streams().inherit_for_spawn()
            } else {
                crt_streams::StandardStreams::default()
            }),
            guest_registry: Mutex::default(),
            security_tokens: Mutex::default(),
            nls: Mutex::default(),
            // The image travels too: a spawn child is itself able to spawn,
            // as any Windows process is. Without it a shell re-executed as a
            // child could not run another command of its own multi-call
            // binary, which is exactly the nested `sh` case.
            spawn_image: Mutex::new(self.spawn_image.lock().expect("spawn image").clone()),
            shares_object_table: true,
            ncrypt_profile: self.ncrypt_profile.clone(),
            ..ServicesState::new(Arc::clone(&self.clock))
        })
    }

    pub(crate) fn xinput_input_enabled(&self) -> bool {
        self.xinput_enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_xinput_input_enabled(&self, enabled: bool) {
        self.xinput_enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn file_apis_use_ansi(&self) -> bool {
        self.file_apis_ansi.load(Ordering::Relaxed)
    }

    pub(crate) fn set_file_apis_ansi(&self, ansi: bool) {
        self.file_apis_ansi.store(ansi, Ordering::Relaxed);
    }

    /// Exchange the process error mode, returning the previous one. The
    /// mode controls error dialogs that do not exist here; it is stored so
    /// programs that propagate it - a parent passing it to children, say -
    /// behave coherently.
    pub(crate) fn exchange_error_mode(&self, mode: u32) -> u32 {
        let mut guard = self.error_mode.lock().expect("error mode");
        let previous = *guard;
        *guard = mode;
        previous
    }

    fn uptime_millis(&self) -> u64 {
        let ticks = self
            .clock
            .performance_count()
            .saturating_sub(self.clock_origin);
        ticks / (PERFORMANCE_FREQUENCY / 1_000)
    }

    /// The scheduling policy recorded for the synthetic process.
    pub fn priority_boost_disabled(&self) -> bool {
        self.priority_boost_disabled.load(Ordering::SeqCst)
    }

    /// The status the guest process exited with, once it has exited.
    pub fn exit_status(&self) -> Option<u32> {
        *self.exit_status.lock().expect("guest exit status")
    }

    /// Record one synthetic process write-barrier request and return the new
    /// generation. The sequential-consistency fence orders host-visible guest
    /// memory operations; no host processor is asked to flush a write queue.
    pub(crate) fn flush_process_write_buffers(&self) -> u64 {
        std::sync::atomic::fence(Ordering::SeqCst);
        self.process_barrier_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// How many guest handles are open: kernel objects, WinHTTP objects,
    /// sockets and task queues, which are kept in four separate tables.
    /// Record a working-set observation and answer the highest one seen.
    pub(crate) fn record_working_set(&self, bytes: u64) -> u64 {
        Self::record_peak(&self.peak_working_set, bytes)
    }

    /// Record a private-usage observation and answer the highest one seen.
    pub(crate) fn record_private_usage(&self, bytes: u64) -> u64 {
        Self::record_peak(&self.peak_private_usage, bytes)
    }

    fn record_peak(cell: &AtomicU64, bytes: u64) -> u64 {
        let mut peak = cell.load(Ordering::Relaxed);
        while bytes > peak {
            match cell.compare_exchange_weak(peak, bytes, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return bytes,
                Err(current) => peak = current,
            }
        }
        peak
    }

    /// How many guest handles are open across the kernel object, WinHTTP,
    /// socket, task queue, local user and save tables.
    pub fn open_handle_count(&self) -> usize {
        let objects = self
            .objects
            .lock()
            .expect("guest object state")
            .handles
            .len();
        let internet = self
            .winhttp
            .lock()
            .expect("WinHTTP handle table")
            .open_count();
        let sockets = self
            .winsock
            .lock()
            .expect("guest Winsock state")
            .open_count();
        let queues = self
            .gdk_queues
            .lock()
            .expect("GDK queue handle table")
            .open_count();
        let users = self
            .xusers
            .lock()
            .expect("XUser state")
            .active_runtime_resources();
        let saves = self
            .xgamesaves
            .lock()
            .expect("XGameSave state")
            .active_runtime_resources();
        objects + internet + sockets + queues + users + saves
    }

    /// A file on the synthetic `C:` drive, named as the guest names it.
    pub fn file_contents(&self, path: &str) -> Option<Vec<u8>> {
        let path = path.replace('/', "\\").to_ascii_lowercase();
        let name = path.strip_prefix("c:\\").unwrap_or(&path);
        self.objects
            .lock()
            .expect("guest object state")
            .drive_file_bytes(name)
    }

    /// Reserve the first status before entering guest shutdown callbacks.
    /// The boolean identifies the caller that first began shutdown.
    pub(crate) fn reserve_process_shutdown(&self, status: u32) -> (u32, bool) {
        let mut requested = self.shutdown_status.lock().expect("guest shutdown status");
        if let Some(first) = *requested {
            (first, false)
        } else {
            *requested = Some(status);
            (status, true)
        }
    }

    pub(crate) fn process_shutdown_started(&self) -> bool {
        self.shutdown_status
            .lock()
            .expect("guest shutdown status")
            .is_some()
    }

    /// End the guest process. The first exit decides the status; a later one
    /// reports it again and changes nothing.
    ///
    /// Every guest handle is closed: kernel objects, sockets and task queues.
    /// What closed handles left cached on a mounted package drive is written to
    /// its overlay; a refusal stays pending for
    /// [`Self::sync_package_drive`] to report.
    /// Files stay on the synthetic drive and the main image remains available
    /// to the host. Explicit Win32 process shutdown releases runtime images
    /// before reaching this point; direct CRT callers still bypass image
    /// release. This method does not run `atexit` functions.
    pub(crate) fn exit_process(&self, status: u32) -> u32 {
        let status = self.reserve_process_shutdown(status).0;
        let mut exited = self.exit_status.lock().expect("guest exit status");
        if let Some(first) = *exited {
            return first;
        }
        *exited = Some(status);
        drop(exited);
        self.abandon_process_mutexes();
        {
            let mut streams = self.crt_streams();
            let mut objects = self.objects.lock().expect("guest object state");
            let previous = std::mem::replace(&mut objects.active_process, self.process_id);
            streams.close_pipe_ends_for_exit(&mut objects);
            objects.close_process_handles(self.process_id);
            objects.active_process = previous;
            if !self.shares_object_table
                && let Some(package) = &objects.package
            {
                let _pending = package.sync();
            }
        }
        self.mapping_views
            .lock()
            .expect("guest mapping views")
            .clear();
        self.job_process.finish();
        if let Some(child) = &self.child_control {
            child.complete(status);
        }
        self.winhttp
            .lock()
            .expect("WinHTTP handle table")
            .close_all();
        self.winsock
            .lock()
            .expect("guest Winsock state")
            .close_all();
        self.winsock_changed.notify_all();
        self.gdk_queues
            .lock()
            .expect("GDK queue handle table")
            .close_all();
        self.gdk_queue_changed.notify_all();
        self.xasync_ops
            .lock()
            .expect("XAsync operation table")
            .clear();
        status
    }

    fn reserve_child_launch(&self) -> bool {
        self.session
            .process_launches
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 1024).then_some(count + 1)
            })
            .is_ok()
    }

    pub(crate) fn cancel_session_children(&self) {
        let children: Vec<_> = self
            .objects
            .lock()
            .expect("guest object state")
            .child_processes
            .values()
            .filter_map(Weak::upgrade)
            .filter(|child| self.session_schedule.registered(child.id))
            .collect();
        for child in children {
            child.job.request_exit(3);
        }
        self.reap_requested_processes();
    }

    pub(crate) fn attach_job_memory(&self, memory: &mut GuestMemory) -> bool {
        memory.attach_job_process(Arc::clone(&self.job_process))
    }

    pub(crate) fn update_job_memory(&self, memory: &GuestMemory) {
        self.job_process.record_memory_usage(memory.usage().0);
    }

    pub(crate) fn is_session_root(&self) -> bool {
        !self.managed_child
    }

    pub(crate) fn activate_process(&self) {
        self.objects
            .lock()
            .expect("guest object state")
            .active_process = self.process_id;
    }

    pub(crate) fn set_child_execution_mode(&self, interpreted: bool, quantum: usize) {
        self.child_interpreted.store(interpreted, Ordering::Relaxed);
        self.child_quantum.store(quantum, Ordering::Relaxed);
    }

    pub(crate) fn record_process_instructions(&self, instructions: u64) {
        self.job_process.record_instructions(instructions);
    }

    pub(crate) fn requested_process_exit(&self) -> Option<u32> {
        self.job_process.requested_exit()
    }

    fn job_process(&self, handle: u64) -> Option<Arc<jobs::Process>> {
        if handle == CURRENT_PROCESS {
            return Some(Arc::clone(&self.job_process));
        }
        let objects = self.objects.lock().expect("guest object state");
        match objects.owned_handle(handle, self.process_id) {
            Some(GuestObject::Process) => Some(Arc::clone(&self.job_process)),
            Some(GuestObject::ChildProcess(child)) => Some(Arc::clone(&child.job)),
            _ => None,
        }
    }

    /// Reap requested child exits between guest turns, or synchronously from
    /// TerminateProcess and job APIs. The first exit status wins.
    pub(crate) fn reap_requested_processes(&self) {
        loop {
            let children: Vec<_> = self
                .objects
                .lock()
                .expect("guest object state")
                .child_processes
                .values()
                .filter_map(Weak::upgrade)
                .filter(|child| {
                    !child.ended.load(Ordering::Acquire) && child.job.requested_exit().is_some()
                })
                .collect();
            if children.is_empty() {
                break;
            }
            for child in children {
                let code = child.job.requested_exit().expect("requested child exit");
                let runtime = child
                    .runtime
                    .lock()
                    .expect("child runtime")
                    .as_ref()
                    .and_then(Weak::upgrade);
                if let Some(runtime) = runtime {
                    runtime.exit_process(code);
                } else {
                    self.objects
                        .lock()
                        .expect("guest object state")
                        .close_process_handles(child.id);
                    child.complete(code);
                }
            }
        }
        if self.job_process.requested_exit().is_some() {
            self.hooks.signal();
        }
    }

    /// Everything the guest has written to `stdout`, as the bytes a text-mode
    /// stream hands the operating system: each line feed the program wrote is
    /// a carriage return and a line feed here.
    pub fn standard_output(&self) -> Vec<u8> {
        self.crt_streams().output().to_vec()
    }

    /// Everything the guest has written to `stderr`, in the same form as
    /// [`Self::standard_output`].
    pub fn standard_error(&self) -> Vec<u8> {
        self.crt_streams().error().to_vec()
    }

    fn crt_streams(&self) -> std::sync::MutexGuard<'_, crt_streams::StandardStreams> {
        self.crt_streams.lock().expect("standard streams")
    }

    /// The process-local synthetic registry. Fresh sessions and spawned children start empty.
    pub(crate) fn guest_registry(&self) -> &Mutex<registry::GuestRegistry> {
        &self.guest_registry
    }

    fn console(&self) -> std::sync::MutexGuard<'_, ConsoleState> {
        self.console.lock().expect("console state")
    }

    /// The current standard input handle exactly as `GetStdHandle` answers
    /// it, after any `SetStdHandle` replacement.
    pub(crate) fn standard_input_handle(&self) -> u64 {
        let mut console = self.console();
        console.initialize();
        console.input_handle.expect("initialized input handle")
    }

    /// Bytes read from the captured standard input for the Win32 handle
    /// layer; empty once the finite captured input is consumed.
    pub(crate) fn read_standard_input(&self, count: usize) -> Vec<u8> {
        self.crt_streams().stdin_bytes(count)
    }

    fn com(&self) -> std::sync::MutexGuard<'_, com::Com> {
        self.com.lock().expect("COM state")
    }

    /// Read the last-error value for a guest thread's TEB.
    pub fn last_error(&self, teb: u64) -> u32 {
        self.last_errors
            .lock()
            .expect("guest last-error state")
            .get(&teb)
            .copied()
            .unwrap_or(0)
    }

    /// Forget the last-error value of a guest thread that has ended, so a
    /// later thread given the same TEB address starts at zero. Returns
    /// whether a nonzero value was dropped.
    ///
    /// Each service call names its own TEB and the values sit behind one
    /// lock, so calls for different threads may run concurrently. Retire a
    /// TEB only once no service call for that thread is still running.
    pub fn retire_thread_last_error(&self, teb: u64) -> bool {
        self.last_errors
            .lock()
            .expect("guest last-error state")
            .remove(&teb)
            .is_some()
    }

    pub(crate) fn set_last_error(&self, teb: u64, error: u32) {
        let mut errors = self.last_errors.lock().expect("guest last-error state");
        if error == 0 {
            errors.remove(&teb);
        } else {
            errors.insert(teb, error);
        }
    }

    fn crt_startup(&self) -> std::sync::MutexGuard<'_, crt_startup::CrtStartup> {
        self.crt_startup.lock().expect("C runtime startup state")
    }

    /// The application type the guest passed to `_set_app_type`, zero until it
    /// does. Nothing in the runtime depends on it.
    pub fn crt_app_type(&self) -> i32 {
        self.crt_startup().app_type()
    }

    /// The guest function passed to `__setusermatherr`, zero until one is. It
    /// is never called.
    pub fn crt_user_math_error(&self) -> u64 {
        self.crt_startup().user_math_error()
    }

    /// The value of an environment variable, resolved case-insensitively.
    pub fn environment_variable_value(&self, name: &str) -> Option<String> {
        self.environment
            .lock()
            .expect("guest environment")
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    /// Set or delete one environment variable, keeping the insertion order
    /// and the original casing of a first insertion.
    pub fn set_environment_variable(&self, name: &str, value: Option<&str>) {
        let mut environment = self.environment.lock().expect("guest environment");
        match value {
            Some(value) => {
                if let Some(entry) = environment
                    .iter_mut()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                {
                    entry.1 = value.to_owned();
                } else {
                    environment.push((name.to_owned(), value.to_owned()));
                }
            }
            None => environment.retain(|(key, _)| !key.eq_ignore_ascii_case(name)),
        }
    }

    /// The variables of the environment block, sorted upper-case first.
    pub fn environment_block_entries(&self) -> Vec<(String, String)> {
        let mut entries = self.environment.lock().expect("guest environment").clone();
        entries.sort_by_key(|entry| entry.0.to_uppercase());
        entries
    }

    /// Record a guest error and return the documented failure value.
    pub(crate) fn fail<T>(&self, teb: u64, error: u32, value: T) -> Result<T, ExitReason> {
        self.set_last_error(teb, error);
        Ok(value)
    }

    fn is_current_process(&self, teb: u64, handle: u64) -> bool {
        if handle == CURRENT_PROCESS {
            return true;
        }
        self.set_last_error(teb, ERROR_INVALID_HANDLE);
        false
    }
}

/// Extract the memory error of a variable-cell operation. The cell providers
/// only fail through memory faults, so any other exit reason is unreachable;
/// it maps to `Overflow` rather than panic because a loader must not crash on
/// guest state corruption.
fn cell_memory(result: Result<u64, ExitReason>) -> Result<u64, MemoryError> {
    result.map_err(|error| match error {
        ExitReason::MemoryFault(memory) => memory,
        _ => MemoryError::Overflow,
    })
}

/// Register the services generated from `runtime/services.txt` and the
/// hand-written fixture services.
pub fn register_standard_services(registry: &mut ImportRegistry, state: Arc<ServicesState>) {
    registry.process_state = Some(Arc::clone(&state));
    // Model the default terminate/abort path only, never return to the caller.
    let wave12_terminate = Arc::clone(&state);
    registry.register_with_status(
        "vcruntime140.dll",
        "__std_terminate",
        crate::imports::ServiceStatus::Partial,
        move |_, _, _| {
            Err(crate::cpu::ExitReason::ProcessExit(
                wave12_terminate.exit_process(3),
            ))
        },
    );

    msvc_exception_query::register(registry);
    msvc_exception_data::register(registry);
    msvc_rtti::register(registry);
    crate::runtime_table::register(registry, &state);
    xuser::register(registry, &state);
    xgamesave::register(registry, &state);
    com_ext::register_object_methods(registry, &state);
    ole_storage::register_object_methods(registry, &state);
    propsys::register_object_methods(registry, &state);
    winrt_system::register_object_methods(registry, &state);
    xaudio2::register(registry, &state);
    wasapi::register(registry, &state);
    dsound::register(registry, &state);
    legacy_audio::register(registry, &state);
    bink_workers::register(registry);
    bink_playback_fixture::register(registry, &state);
    apu_memory::register(registry);
    chad_dsp::register(registry);
    xapu_queue::register(registry);
    audio_hal_fixture::register(registry);
    gameinput_v0::register(registry, &state);
    dinput8::register(registry, &state);
    d3d_root_blob::register(registry);
    d3dcompiler::register(registry, &state);
    let d3d_objects = d3d12_device::register_objects(registry, &state);
    let _ = state.d3d12_com.set(Arc::clone(&d3d_objects));
    d3d12_xs_fixture::register_with_objects(registry, &state, &d3d_objects);
    dxgi::register(registry, &state, &d3d_objects);
    xg_linear_computer::register(registry);
    bvh_fixture_bridge::register_with_device_context(registry, &state, &d3d_objects);
    if registry
        .service_index("d3d12_xs.dll", "D3D12SerializeVersionedRootSignature")
        .is_none()
    {
        registry.alias(
            "d3d12_xs.dll",
            "d3d12.dll",
            "D3D12SerializeVersionedRootSignature",
        );
    }
    registry.hooks = Some(Arc::clone(&state.hooks));
    threads::register(registry, &state);
    fibers::register(registry, &state);
    static_cxx::register(registry, Arc::clone(&state));
    msvc_stl::register(registry, &state);
    msvc_thread::register(registry, &state);
    msvc_mutex::register(registry, &state);
    msvc_condition::register(registry, &state);
    msvc_thread_create::register(registry, &state);
    msvc_xnotify::register(registry, &state);
    let locale_state = Arc::clone(&state.msvc_locale_shared);
    let ios_storage = Arc::clone(&state.msvc_ios_storage);
    msvc_ios_lifecycle::register_vftables(registry, &ios_storage);
    msvc_locale::register(registry, Arc::clone(&locale_state));
    msvc_ostream_lifecycle::register(registry, Arc::clone(&locale_state), &ios_storage);
    msvc_ostream_insert::register_wide(registry);
    msvc_streambuf::register(registry, locale_state);
    crate::exceptions::register(registry);
    delayload::register(registry, &state);
    crt_jump::register(registry);

    let s = state.clone();
    registry.register(KERNEL32, "GetThreadId", move |args, cpu, mem| {
        let handle = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        if handle == CURRENT_THREAD {
            return Ok(u64::from(s.thread_id_of(cpu.gs_base)));
        }
        let thread = s.objects.lock().expect("guest object state");
        if let Some(GuestObject::Waitable { state, access }) = thread.handles.get(&handle)
            && let events::Waitable::Thread { id, .. } =
                &*state.lock().expect("guest waitable state")
        {
            return if access & THREAD_QUERY_RIGHTS == 0 {
                s.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0)
            } else {
                Ok(u64::from(*id))
            };
        }
        if let Err(error) = thread.check_access(handle, THREAD_QUERY_RIGHTS) {
            return s.fail(cpu.gs_base, error, 0);
        }
        Ok(u64::from(s.thread_id))
    });

    registry.alias(PROCESS_THREADS_V1, KERNEL32, "GetThreadId");
    registry.set_status(KERNEL32, "GetThreadId", ServiceStatus::Partial);

    let s = state.clone();
    registry.register(KERNEL32, "DuplicateHandle", move |args, cpu, mem| {
        let source_process = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        let source = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
        let target_process = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
        let output = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
        let desired = args.get(4, mem).map_err(ExitReason::MemoryFault)? as u32;
        let inherit = args.get(5, mem).map_err(ExitReason::MemoryFault)? as u32;
        let options = args.get(6, mem).map_err(ExitReason::MemoryFault)? as u32;

        if source_process != CURRENT_PROCESS || target_process != CURRENT_PROCESS {
            return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        if inherit != 0 || options & !DUPLICATE_SAME_ACCESS != 0 || source == CURRENT_PROCESS {
            return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
        }
        if let Some(result) = s
            .security_tokens
            .lock()
            .expect("guest tokens")
            .duplicate_handle(
                s.process_id,
                source,
                desired,
                options & DUPLICATE_SAME_ACCESS != 0,
                mem,
                output,
            )
        {
            return match result {
                Ok(()) => Ok(1),
                Err(error) => s.fail(cpu.gs_base, error, 0),
            };
        }
        let worker = s.current_worker(cpu.gs_base);
        let mut thread = s.objects.lock().expect("guest object state");
        let (granted, mut object) = if let (CURRENT_THREAD, Some(state)) = (source, worker) {
            let access = threads::THREAD_ALL_ACCESS;
            (access, GuestObject::Waitable { state, access })
        } else if source == CURRENT_THREAD {
            (
                THREAD_SUPPORTED_RIGHTS,
                GuestObject::Thread(THREAD_SUPPORTED_RIGHTS),
            )
        } else {
            match thread.owned_handle(source, s.process_id) {
                Some(GuestObject::Thread(rights)) => (*rights, GuestObject::Thread(*rights)),
                Some(GuestObject::Process) => (0, GuestObject::Process),
                Some(GuestObject::Waitable { state, access }) => (
                    *access,
                    GuestObject::Waitable {
                        state: Arc::clone(state),
                        access: *access,
                    },
                ),
                Some(GuestObject::File(file)) => (file.access, GuestObject::File(file.clone())),
                Some(GuestObject::Pipe { state, write }) => (
                    0,
                    GuestObject::Pipe {
                        state: Arc::clone(state),
                        write: *write,
                    },
                ),
                Some(GuestObject::ChildProcess(process)) => {
                    (0, GuestObject::ChildProcess(Arc::clone(process)))
                }
                Some(GuestObject::Job { state, access }) => (
                    *access,
                    GuestObject::Job {
                        state: state.clone(),
                        access: *access,
                    },
                ),
                Some(GuestObject::NamedPipe(endpoint)) => {
                    (0, GuestObject::NamedPipe(Arc::clone(endpoint)))
                }
                Some(GuestObject::CompletionPort(port)) => {
                    (0, GuestObject::CompletionPort(Arc::clone(port)))
                }
                Some(
                    GuestObject::Search(_)
                    | GuestObject::Hid(_)
                    | GuestObject::FileMapping { .. }
                    | GuestObject::Snapshot(_)
                    | GuestObject::ConsoleBuffer(_),
                ) => {
                    return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
                }
                None => return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0),
            }
        };
        let access = if options & DUPLICATE_SAME_ACCESS != 0 {
            granted
        } else if desired & !granted == 0 {
            desired
        } else {
            return s.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0);
        };
        let Some(handle) = thread.next_handle() else {
            return s.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        if output == 0 || mem.write_u64(output, handle).is_err() {
            return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        match &mut object {
            GuestObject::Thread(rights)
            | GuestObject::Waitable { access: rights, .. }
            | GuestObject::Job { access: rights, .. } => *rights = access,
            GuestObject::File(file) => file.access = access,
            // A pipe end's rights are positional: its read or write end decides
            // what the handle can do, not the duplication rights. An exited
            // child's rights are as fixed: terminated processes stay waitable
            // and readable however the handle is duplicated.
            GuestObject::Pipe { .. }
            | GuestObject::NamedPipe(_)
            | GuestObject::ChildProcess(_)
            | GuestObject::CompletionPort(_) => {}
            GuestObject::Search(_)
            | GuestObject::Hid(_)
            | GuestObject::FileMapping { .. }
            | GuestObject::Snapshot(_)
            | GuestObject::ConsoleBuffer(_)
            | GuestObject::Process => unreachable!("these handles cannot be duplicated"),
        }
        let pipe = matches!(object, GuestObject::Pipe { .. } | GuestObject::NamedPipe(_));
        thread.insert_handle(handle, object);
        if pipe {
            thread.pipe_ref_add(handle);
        }
        Ok(1)
    });
    registry.alias(HANDLE_API, KERNEL32, "DuplicateHandle");
    registry.set_status(KERNEL32, "DuplicateHandle", ServiceStatus::Partial);

    synch::register(registry, &state);
    graphics::register(registry, &state);
    graphics_frame::register(registry, &state);
    graphics_raytracing::register(registry, &state);
    ffx_loader_public::register(registry);
    dstorage_identity::register(registry, &state);
    dstorage::register(registry, &state);
    xg_linear::register(registry);
    texture_layout_fixture::register(registry);
    msvc_stl::register_vcruntime_memory(registry);
    crt::register_heap(registry, &state);
    crt_float::register(registry);

    crt::register_utilities(registry);
    files::register(registry, &state);
    crt_fpenv::register(registry);
    crt::register_directories(registry, &state);
    crt_callbacks::register(registry, &state);
    errors::register(registry, &state);
    user32::register(registry, &state);
    d3d11::register(registry, &state);
    d3d12::register(registry, &state);
    d3d9::register(registry, &state);
    dwrite::register(registry, &state);
    d2d1::register(registry, &state);
    wincodec::register(registry, &state);
    xinput::register(registry, &state);
    iocp::register(registry, &state);
    // The legacy CRT's printf family, which the variadic calling convention
    // keeps out of the typed table (#459).
    crt_streams::register_legacy(registry, &state);
    crt_legacy::register(registry, &state);
    heap::register(registry, &state);
    cxx::register(registry, &state);

    let s = state.clone();
    registry.register(
        KERNEL32,
        "QueryPerformanceCounter",
        move |args, cpu, mem| {
            let ptr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            if ptr == 0 || mem.write_u64(ptr, s.clock.performance_count()).is_err() {
                return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            Ok(1)
        },
    );

    let s = state.clone();
    registry.register(
        KERNEL32,
        "QueryPerformanceFrequency",
        move |args, cpu, mem| {
            let ptr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            if ptr == 0 || mem.write_u64(ptr, PERFORMANCE_FREQUENCY).is_err() {
                return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            Ok(1)
        },
    );

    for symbol in ["QueryPerformanceCounter", "QueryPerformanceFrequency"] {
        registry.alias("api-ms-win-core-profile-l1-1-0.dll", KERNEL32, symbol);
    }

    let s = state.clone();
    registry.register(KERNEL32, "GetTickCount", move |_, _, _| {
        Ok(u64::from(s.uptime_millis() as u32))
    });

    let s = state.clone();
    registry.register(KERNEL32, "GetTickCount64", move |_, _, _| {
        Ok(s.uptime_millis())
    });

    for symbol in ["GetTickCount", "GetTickCount64"] {
        registry.alias(SYSINFO_API, KERNEL32, symbol);
    }

    // 8. XMemAlloc(dwSize, dwAllocAttributes) -> LPVOID (Xbox Scarlett allocator in xmem.dll)
    let s = state.clone();
    let handler = move |args: &crate::imports::Win64Args,
                        _cpu: &mut crate::cpu::CpuState,
                        mem: &mut GuestMemory|
          -> Result<u64, ExitReason> {
        let size = args.get(0, mem).map_err(ExitReason::MemoryFault)? as usize;
        let _attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;

        if size == 0 {
            return Ok(0);
        }

        let page_size = 4096usize;
        // Huge or overflowing sizes fail closed. Unbounded map_region would
        // try to malloc multi-gigabyte host buffers (libFuzzer OOM on
        // ~3.7 GiB); route through the virtual budget instead.
        let Some(aligned_size) = size
            .checked_add(page_size - 1)
            .map(|rounded| rounded & !(page_size - 1))
            .filter(|&aligned| aligned != 0)
        else {
            return Ok(0);
        };
        let alloc_addr = s
            .next_alloc_addr
            .fetch_add(aligned_size as u64, Ordering::SeqCst);

        Ok(mem
            .map_xmem_allocation(alloc_addr, aligned_size, MemoryPermissions::READ_WRITE)
            .unwrap_or(0))
    };
    registry.register("xmem.dll", "XMemAlloc", handler);
    registry.set_status("xmem.dll", "XMemAlloc", ServiceStatus::Partial);

    // 9. XMemFree(pAddress, dwAllocAttributes) -> VOID (Xbox Scarlett in xmem.dll)
    // The public contract has no error return. Xenora therefore releases only
    // the exact base of an allocation its XMemAlloc service created; any other
    // ownership claim is a runtime-limit violation rather than a silent no-op
    // that could hide use-after-free corruption. Attribute bits are not yet
    // interpreted because allocation attributes themselves remain unsupported.
    let handler = move |args: &crate::imports::Win64Args,
                        _cpu: &mut crate::cpu::CpuState,
                        mem: &mut GuestMemory|
          -> Result<u64, ExitReason> {
        let addr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        let _attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
        if !mem.release_xmem_allocation(addr) {
            return Err(ExitReason::IllegalInstruction(0xFE));
        }
        Ok(0)
    };
    registry.register("xmem.dll", "XMemFree", handler);
    registry.set_status("xmem.dll", "XMemFree", ServiceStatus::Partial);

    // Probe 220445 bounded XMem surface: partial/synthetic, no physical page backing,
    // no tools memory, no scatter-map semantics beyond explicit failure.
    let xmem_s = state.clone();
    registry.register_with_status(
        "xmem.dll",
        "XMemAllocDefault",
        ServiceStatus::Partial,
        move |args, _cpu, mem| {
            let size = args.get(0, mem).map_err(ExitReason::MemoryFault)? as usize;
            let attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
            if size == 0 {
                return Ok(0);
            }
            let page_size = 4096usize;
            let Some(aligned_size) = size
                .checked_add(page_size - 1)
                .map(|r| r & !(page_size - 1))
                .filter(|&a| a != 0)
            else {
                return Ok(0);
            };
            if std::env::var_os("XENORA_CLXVI_RESOURCE_ARENA").is_some_and(|v| v == "1") {
                let usage = mem.usage();

                let result = mem.map_xmem_allocation(
                    0,
                    aligned_size,
                    MemoryPermissions::READ_WRITE,
                );

                return Ok(match result {
                    Ok(base) => {
                        eprintln!(
                            "[CLXVII] XMemAllocDefault mapped base={base:#x} size={aligned_size:#x} attr={attr:#x} usage_before={usage:?}"
                        );
                        base
                    }
                    Err(error) => {
                        eprintln!(
                            "[CLXVII] XMemAllocDefault failed size={aligned_size:#x} attr={attr:#x} usage={usage:?} error={error:?}"
                        );
                        0
                    }
                });
            }

            let alloc_addr = xmem_s.next_alloc_addr
                .fetch_add(aligned_size as u64, Ordering::SeqCst);
            Ok(mem
                .map_xmem_allocation(alloc_addr, aligned_size, MemoryPermissions::READ_WRITE)
                .unwrap_or(0))
        },
    );
    let xmem_s = state.clone();
    registry.register_with_status(
        "xmem.dll",
        "XMemFreeDefault",
        ServiceStatus::Partial,
        move |args, _cpu, mem| {
            let addr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let _attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
            if !mem.release_xmem_allocation(addr) {
                return Err(ExitReason::IllegalInstruction(0xFE));
            }
            let _ = &xmem_s;
            Ok(0)
        },
    );
    phoenix_clxiv_xmem::register(registry, &state);
    d3d12_device::clxvi_register_arena(registry, &state, &d3d_objects);
    registry.register_with_status(
        "xmem.dll",
        "XMemIsToolsMemAvailable",
        ServiceStatus::Partial,
        |_args, _cpu, _mem| Ok(0),
    );
    registry.register_with_status(
        "xmem.dll",
        "XMemGetWorkingSetStatistics",
        ServiceStatus::Partial,
        move |args, _cpu, mem| {
            let ptr = args.rcx;
            let size = args.rdx as usize;
            if ptr == 0 || size < 8 {
                return Ok(0);
            }
            // Zero struct as bounded/unknown. The caller supplies the byte
            // count, so validate the complete span before entering the loop:
            // an enormous count or a pointer near the top of the address
            // space must fault instead of wrapping host pointer arithmetic.
            mem.validate_access(ptr, size, "write")
                .map_err(ExitReason::MemoryFault)?;
            for i in 0..size {
                let address = ptr.checked_add(i as u64).ok_or(ExitReason::MemoryFault(
                    crate::memory::MemoryError::Overflow,
                ))?;
                mem.write_u8(address, 0).map_err(ExitReason::MemoryFault)?;
            }
            Ok(1)
        },
    );
    // CXIV: opt-in, guest-owned physical-page descriptors. No native GPU mappings.
    if std::env::var_os("XENORA_CXIV_PHYSICAL_PAGES").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        let s = state.clone();
        registry.register_with_status(
            "xmem.dll",
            "XMemAllocatePhysicalPages",
            ServiceStatus::Partial,
            move |a, c, m| match m.cxiv_allocate_pages(a.rcx, a.rdx, a.r8) {
                Ok(n) => {
                    eprintln!(
                        "[phoenix-cxiv] allocate flags={:#x} pages={} bytes={}",
                        a.rcx,
                        n,
                        n * 65536
                    );
                    Ok(1)
                }
                Err(e) => {
                    eprintln!(
                        "[phoenix-cxiv] allocate rejected flags={:#x} error={}",
                        a.rcx, e
                    );
                    s.fail(c.gs_base, e, 0)
                }
            },
        );
        let s = state.clone();
        registry.register_with_status(
            "xmem.dll",
            "XMemFreePhysicalPages",
            ServiceStatus::Partial,
            move |a, c, m| match m.cxiv_free_pages(a.rcx, a.rdx) {
                Ok(()) => {
                    eprintln!("[phoenix-cxiv] free pages={}", a.rcx);
                    Ok(1)
                }
                Err(e) => s.fail(c.gs_base, e, 0),
            },
        );
    } else {
        for sym in ["XMemAllocatePhysicalPages", "XMemFreePhysicalPages"] {
            registry.register_with_status(
                "xmem.dll",
                sym,
                ServiceStatus::Partial,
                |_args, _cpu, _mem| Err(ExitReason::IllegalInstruction(0xFE)),
            );
        }
    }
    if std::env::var_os("XENORA_CXXVII_PHYSICAL_MAP").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        let s = state.clone();
        registry.register_with_status("xmem.dll", "XMemMapPhysicalPages", ServiceStatus::Partial,
            move |a, c, m| {
                // Observed three-argument ABI: destination, 64 KiB page count,
                // PFN array. R9 is not used by this call contract.
                match m.cxxvii_map_physical_pages(a.rcx, a.rdx, a.r8) {
                    Ok(base) => {
                        let (logical, resident) = m.wave50_xmem_usage();
                        eprintln!("[phoenix-cxxvii] mapped base={:#x} pages={} bytes={} logical={} resident={}",
                            base, a.rdx, a.rdx * 65536, logical, resident);
                        Ok(base)
                    }
                    Err(e) => {
                        eprintln!("[phoenix-cxxvii] map rejected base={:#x} pages={} array={:#x} error={}",
                            a.rcx, a.rdx, a.r8, e);
                        s.fail(c.gs_base, e, 0)
                    }
                }
            });
    } else {
        registry.register_with_status(
            "xmem.dll",
            "XMemMapPhysicalPages",
            ServiceStatus::Partial,
            |_args, _cpu, _mem| Err(ExitReason::IllegalInstruction(0xFE)),
        );
    }
    {
        let shared = state.clone();

        registry.register_with_status(
            "xmem.dll",
            "XMemMapPhysicalPagesScatter",
            ServiceStatus::Partial,
            move |a, c, m| {
                if std::env::var_os("XENORA_EXPERIMENTAL_SCATTER").is_none_or(|v| v != "1") {
                    return Err(ExitReason::IllegalInstruction(0xFE));
                }

                eprintln!(
                    "[XMEM-SCATTER] addresses={:#x} count={} pages={:#x}",
                    a.rcx, a.rdx, a.r8
                );

                match m.phoenix_scatter_map(a.rcx, a.rdx, a.r8) {
                    Ok(()) => Ok(1),
                    Err(error) => {
                        eprintln!("[XMEM-SCATTER] rejected error={error}");
                        shared.fail(c.gs_base, error, 0)
                    }
                }
            },
        );
    }

    for sym in ["XMemTransferMemory"] {
        registry.register_with_status(
            "xmem.dll",
            sym,
            ServiceStatus::Partial,
            |_args, _cpu, _mem| Err(ExitReason::IllegalInstruction(0xFE)),
        );
    }

    registry.register_with_status(
        "xmem.dll",
        "XMemVirtualAlloc",
        ServiceStatus::Partial,
        |a, _, m| {
            let fifth = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            eprintln!(
                "[xmem-alloc] addr={:#x} size={:#x} type={:#x} attr={:#x} protect={:#x}",
                a.rcx, a.rdx, a.r8, a.r9, fifth
            );

            if std::env::var_os("XENORA_CXXVI_PLACEHOLDERS").is_some()
                && a.r8 == 0x20406000 && a.r9 == 0x27
                && matches!(fifth, 0x1004 | 0x1404 | 0x8404 | 0x2404 | 0x2004)
            {
                let result = m.cxxvi_replace_placeholder(a.rcx, a.rdx, fifth);
                eprintln!("[phoenix-cxxvi] replace base={:#x} size={:#x} protect={:#x} result={:?}",
                    a.rcx, a.rdx, fifth, result);
                return Ok(result.unwrap_or(0));
            }
            if a.rcx != 0 {
                return Err(ExitReason::IllegalInstruction(0xFE));
            }
            if let Some(result) = phoenix_cxvi_small_commit(
                m, a.rcx, a.rdx, a.r8, a.r9, fifth,
                std::env::var_os("XENORA_CXVI_SMALL_COMMIT").is_some(),
            ) {
                let (logical, resident) = m.wave50_xmem_usage();
                eprintln!(
                    "[phoenix-cxvi] small-commit size={:#x} result={:#x} logical={} resident={}",
                    a.rdx, result, logical, resident
                );
                return Ok(result);
            }
            if let Some(result) = phoenix_cxxv_noaccess_reserve(
                m, a.rcx, a.rdx, a.r8, a.r9, fifth,
                std::env::var_os("XENORA_CXXV_NOACCESS_RESERVE").is_some(),
            ) {
                let (logical, resident) = m.wave50_xmem_usage();
                eprintln!(
                    "[phoenix-cxxv] noaccess-reserve size={:#x} result={:#x} logical={} resident={}",
                    a.rdx, result, logical, resident
                );
                return Ok(result);
            }

            // CLXXXV: attributed physical-memory reservation.
            if let Some(result) = phoenix_clxxxv_reserve(
                m,
                a.rcx,
                a.rdx,
                a.r8,
                a.r9,
                fifth,
                std::env::var_os(
                    "XENORA_CLXXXV_PHYSICAL_RESERVE"
                ).is_some_and(|v| v == "1"),
            ) {
                let (logical, resident) =
                    m.wave50_xmem_usage();

                eprintln!(
                    "[CLXXXV] physical reserve size={:#x} base={result:#x} attributes={:#x} protection={fifth:#x} logical={logical} resident={resident}",
                    a.rdx,
                    a.r9,
                );

                return Ok(result);
            }

            match (a.r8 as u32, a.r9 as u32, fifth) {
                (0x20402000, 0x21, 4) | (0x20402000, 3, 0x801) => {
                    Ok(m.wave48_reserve_gpu_va(0, a.rdx).unwrap_or(0))
                }
                (0x20003000, 0x183, 0x22004)
                | (0x20003000, 0x283, 0x2404)
                | (0x20403000, 0x181, 4) => {
                    // Wave 52: the last tuple is a bounded reserve+commit
                    // software compatibility mode. All three use the same
                    // demand-backed allocator, alignment, logical budget and
                    // resident-payload accounting. Native page attributes,
                    // cache behavior and GPU visibility are not modeled.
                    let result = m.wave49_commit_gpu_va(a.rdx).unwrap_or(0);
                    if std::env::var_os("XENORA_MEMORY_TRACE").is_some() {
                        let (logical, resident) = m.wave50_xmem_usage();
                        eprintln!(
                            "[xmem-budget] result={:#x} logical_bytes={} resident_payload_bytes={}",
                            result, logical, resident
                        );
                    }
                    Ok(result)
                }
                _ => Err(ExitReason::IllegalInstruction(0xFE)),
            }
        },
    );

    if !registry.is_image_provider("xenora_fixture.dll") {
        // 10. Synthetic Test Graphics Device Creation (xenora_fixture.dll)
        // Prototype graphics device creation for original integration fixtures.
        // In guest ABI: ppDevice is Arg 3 (R9). Writes generation-checked device handle.
        let s_gfx = state.graphics.clone();
        let handler = move |args: &crate::imports::Win64Args,
                            _cpu: &mut crate::cpu::CpuState,
                            mem: &mut GuestMemory|
              -> Result<u64, ExitReason> {
            let pp_device = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
            if pp_device == 0 {
                return Ok(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
            }
            let mut gfx = s_gfx
                .lock()
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            match gfx.create_device() {
                Ok(handle) => {
                    mem.write_u64(pp_device, handle.to_u64())
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(HResult::OK.guest_return())
                }
                Err(_) => Ok(HResult::FAIL.guest_return()),
            }
        };
        registry.register("xenora_fixture.dll", "CreateGraphicsDevice", handler);
        registry.set_status(
            "xenora_fixture.dll",
            "CreateGraphicsDevice",
            ServiceStatus::Implemented,
        );

        // 11. Synthetic Test Command Submission & Presentation (xenora_fixture.dll)
        // Prototype graphics submission service:
        // Arg 0 (RCX): Guest address of vertex buffer (12 x f32 coordinates)
        // Arg 1 (RDX): Clear color packed as RGBA u32 or pointer to 4 floats
        // Arg 2 (R8): Viewport dimensions (width in lower 32 bits, height in upper 32 bits)
        // Arg 3 (R9): Optional guest output pointer for readback status or frame index
        let s_gfx = state.graphics.clone();
        let handler = move |args: &crate::imports::Win64Args,
                            _cpu: &mut crate::cpu::CpuState,
                            mem: &mut GuestMemory|
              -> Result<u64, ExitReason> {
            let vtx_addr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            if vtx_addr == 0 {
                return Ok(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
            }
            let clear_raw = args.get(1, mem).map_err(ExitReason::MemoryFault)? as u32;
            let clear_color = [
                (clear_raw & 0xFF) as u8,
                ((clear_raw >> 8) & 0xFF) as u8,
                ((clear_raw >> 16) & 0xFF) as u8,
                ((clear_raw >> 24) & 0xFF) as u8,
            ];
            let dims_raw = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
            let width = (dims_raw as u32) as usize;
            let height = ((dims_raw >> 32) as u32) as usize;
            let (vp_w, vp_h) = if width > 0 && height > 0 {
                (width, height)
            } else {
                (4, 3)
            };

            let mut gfx = s_gfx
                .lock()
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            // Build and execute guest command list through GraphicsContext
            let dev = gfx
                .create_device()
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            let queue = gfx
                .create_command_queue(dev, crate::graphics::CommandListType::Direct)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            let alloc = gfx
                .create_command_allocator(dev, crate::graphics::CommandListType::Direct)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            let list = gfx
                .create_command_list(dev, alloc, crate::graphics::CommandListType::Direct)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            let vb_desc = crate::graphics::ResourceDesc {
                dimension: crate::graphics::ResourceDimension::Buffer,
                width: 48,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            };
            let vb = gfx
                .create_committed_resource(
                    dev,
                    vb_desc,
                    crate::graphics::ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                    Some(vtx_addr),
                )
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            gfx.cmd_set_viewport(list, vp_w, vp_h)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.cmd_set_render_targets(list, None, clear_color)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.cmd_set_vertex_buffer(list, vb, 0, 16)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.cmd_draw_instanced(list, 3, 1, 0, 0)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.close_command_list(list)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            let outcome = gfx.execute_command_list(queue, list, mem).map_err(|e| {
                ExitReason::IllegalInstruction(match e {
                    crate::graphics::GraphicsError::NativeMetalRequired => 0xFE,
                    _ => 0xFF,
                })
            })?;

            let pp_out = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
            if pp_out != 0 {
                mem.write_u64(pp_out, outcome.pixels.len() as u64)
                    .map_err(ExitReason::MemoryFault)?;
            }

            Ok(HResult::OK.guest_return())
        };
        registry.register("xenora_fixture.dll", "SubmitGuestDraw", handler);
        registry.set_status(
            "xenora_fixture.dll",
            "SubmitGuestDraw",
            ServiceStatus::Implemented,
        );
    }
    winsock::register(registry, &state);
    winhttp::register(registry, &state);
    http_request::register(registry, &state);
    mfreadwrite::register(registry, &state);
    mf_attributes::register(registry, &state);
    gdk_queue::register(registry, &state);
    xasync::register(registry, &state);
    process::register(registry, &state);
    threadpool::register(registry, &state);
    // Last: the module catalog lists every service registered before it.
    wave87_register_api_sets(registry);
    wave87b_crt::register(registry);
    dbghelp::register(registry, &state);
    register_msvcp_win_aliases(registry);

    // PHOENIX II: Wave 110 API-set recovery
    registry.alias(
        "api-ms-win-core-com-l1-1-0.dll",
        "combase.dll",
        "CoWaitForMultipleHandles",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "RoTransformError",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "RoOriginateError",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "SetRestrictedErrorInfo",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "GetRestrictedErrorInfo",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "RoOriginateErrorW",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "combase.dll",
        "RoGetMatchingRestrictedErrorInfo",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "combase.dll",
        "IsErrorPropagationEnabled",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "combase.dll",
        "RoReportFailedDelegate",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventUnregister",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventSetInformation",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventWriteTransfer",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventRegister",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventActivityIdControl",
    );
    registry.alias(
        "api-ms-win-core-winrt-l1-1-0.dll",
        "combase.dll",
        "RoActivateInstance",
    );
    registry.alias(
        "api-ms-win-core-winrt-l1-1-0.dll",
        "combase.dll",
        "RoGetActivationFactory",
    );
    registry.alias(
        "api-ms-win-core-winrt-robuffer-l1-1-0.dll",
        "wintypes.dll",
        "RoGetBufferMarshaler",
    );

    // PHOENIX II: Wave 111 OLE ordinal recovery
    registry
        .try_ordinal_alias("oleaut32.dll", "SysAllocString", 2)
        .expect("OLE ordinal 2");
    registry
        .try_ordinal_alias("oleaut32.dll", "SysAllocStringLen", 4)
        .expect("OLE ordinal 4");
    registry
        .try_ordinal_alias("oleaut32.dll", "SysFreeString", 6)
        .expect("OLE ordinal 6");
    registry
        .try_ordinal_alias("oleaut32.dll", "SysStringLen", 7)
        .expect("OLE ordinal 7");
    registry
        .try_ordinal_alias("oleaut32.dll", "VariantInit", 8)
        .expect("OLE ordinal 8");
    registry
        .try_ordinal_alias("oleaut32.dll", "VariantClear", 9)
        .expect("OLE ordinal 9");
    // PHOENIX: Wave 113 bounded scalar SAFEARRAY support.
    com_fixture::register_standard_arrays(registry);
    #[cfg(feature = "native-xsd")]
    if std::env::var("XENORA_PUBLIC_MSXML").as_deref() == Ok("1") {
        com_fixture::register_public_msxml(registry, &state);
    }

    for (ordinal, symbol) in [
        (19, "SafeArrayGetUBound"),
        (20, "SafeArrayGetLBound"),
        (25, "SafeArrayGetElement"),
        (26, "SafeArrayPutElement"),
        (411, "SafeArrayCreateVector"),
    ] {
        registry
            .try_ordinal_alias("oleaut32.dll", symbol, ordinal)
            .expect("SAFEARRAY ordinal");
    }

    // PHOENIX: Wave 114 private CRT batch A
    {
        const PRIVATE: &str = "api-ms-win-crt-private-l1-1-0.dll";

        registry.register_with_status(
            PRIVATE,
            "_o_toupper",
            ServiceStatus::Partial,
            |args, cpu, memory| crt_ctype::toupper(memory, cpu.gs_base, args.rcx),
        );

        registry.register_with_status(
            PRIVATE,
            "_o__stricmp",
            ServiceStatus::Partial,
            |args, _, memory| crt::crt_stricmp(memory, args.rcx, args.rdx, u64::MAX),
        );

        registry.register_with_status(
            PRIVATE,
            "_o__wcsnicmp",
            ServiceStatus::Partial,
            |args, _, memory| {
                if args.r8 > 1_048_576 {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                crt_wide::wcsnicmp(memory, args.rcx, args.rdx, args.r8)
            },
        );

        let private_random = crt_legacy::RandState::default();
        let private_state = Arc::clone(&state);

        registry.register_with_status(
            PRIVATE,
            "_o_rand",
            ServiceStatus::Partial,
            move |_, cpu, _| crt_legacy::rand_typed(&private_state, &private_random, cpu.gs_base),
        );
    }

    phoenix_private_crt::register(registry);

    // PHOENIX: Mega Batch 116-118
    crt::register_private_integer(registry);

    // Preserve the existing context-aware C++ EH dispatcher.
    for symbol in ["_CxxThrowException", "__CxxFrameHandler3"] {
        registry
            .try_alias(
                "api-ms-win-crt-private-l1-1-0.dll",
                "vcruntime140.dll",
                symbol,
            )
            .expect("private CRT exception binding");
    }

    registry
        .try_alias(
            "msvcp_win.dll",
            "msvcp140.dll",
            "?snextc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        )
        .expect("MSVCP snextc");

    // ios_base::operator bool is equivalent to !fail().
    registry.register_with_status(
        "msvcp_win.dll",
        "??Bios_base@std@@QEBA_NXZ",
        ServiceStatus::Partial,
        |args, _, memory| {
            let failed = msvc_stl::ios_fail_typed(memory, args.rcx)?;

            Ok(u64::from(failed == 0))
        },
    );

    // PHOENIX: Batch 119-124
    phoenix_private_crt::register_batch(registry, &state);
    for symbol in ["__std_type_info_compare", "__std_terminate"] {
        registry
            .try_alias(
                "api-ms-win-crt-private-l1-1-0.dll",
                "vcruntime140.dll",
                symbol,
            )
            .expect("private CRT exact VCRT export");
    }
    // PHOENIX: Batch 125-130
    crt_streams::register_phoenix_private_format(registry);
    crt_callbacks::register_phoenix_private_cleanup(registry);
    msvc_exception_data::register_phoenix_private_exception(registry);
    crt_arguments::register_phoenix_private_startup(registry, &state);
    // PHOENIX: Batch 131-136
    phoenix_private_crt::register_phoenix_multibyte(registry, &state);
    registry::register_phoenix_registry(registry, &state);
    registry.register_with_status(
        "msvcp_win.dll",
        "??0_Locinfo@std@@QEAA@PEBD@Z",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx == 0 || a.rdx == 0 {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            m.validate_access(a.rcx, 64, "write")
                .map_err(ExitReason::MemoryFault)?;
            let first = m.read_u8(a.rdx).map_err(ExitReason::MemoryFault)?;
            if first != 0
                && (first != b'C'
                    || m.read_u8(a.rdx.checked_add(1).ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?)
                    .map_err(ExitReason::MemoryFault)?
                        != 0)
            {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            msvc_lockit::locinfo_ctor_typed(m, a.rcx, 0, a.rdx)
        },
    );
    let once_state = Arc::clone(&state);
    registry.register_callback_task(
        "msvcp_win.dll",
        "?_Execute_once@std@@YAHAEAUonce_flag@1@P6AHPEAX1PEAPEAX@Z1@Z",
        ServiceStatus::Partial,
        move |a, teb, m, scratch| {
            synch::init_once_execute_once(&once_state, m, teb, scratch, a.rcx, a.rdx, a.r8, 0)
        },
    );
    // PHOENIX: Batch 137-142
    msvc_locale::register_phoenix_collation(registry);
    msvc_ctype::register_phoenix_ctype(registry);
    files::register_phoenix_search(registry, &state);
    phoenix_private_crt::register_phoenix_new_handler(registry);
    {
        let st = Arc::clone(&state);
        registry.register_with_status(
            "api-ms-win-security-sddl-l1-1-0.dll",
            "ConvertSidToStringSidW",
            ServiceStatus::Partial,
            move |a, c, m| {
                if a.rcx == 0 || a.rdx == 0 {
                    return st.fail(c.gs_base, 87, 0);
                }
                let mut head = [0u8; 8];
                m.read_bytes(a.rcx, &mut head)
                    .map_err(ExitReason::MemoryFault)?;
                if head[0] != 1 || head[1] > 15 {
                    return st.fail(c.gs_base, 1337, 0);
                }
                let authority = head[2..8]
                    .iter()
                    .fold(0u64, |v, b| (v << 8) | u64::from(*b));
                let auth = if authority > u32::MAX as u64 {
                    format!("0x{authority:012x}")
                } else {
                    authority.to_string()
                };
                let mut text = format!("S-1-{auth}");
                for i in 0..u64::from(head[1]) {
                    let p = a.rcx.checked_add(8 + i * 4).ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                    let value = m.read_u32(p).map_err(ExitReason::MemoryFault)?;
                    text.push_str(&format!("-{value}"));
                }
                let mut bytes = Vec::new();
                for v in text.encode_utf16().chain([0]) {
                    bytes.extend(v.to_le_bytes());
                }
                m.validate_access(a.rdx, 8, "write")
                    .map_err(ExitReason::MemoryFault)?;
                let Ok(p) = m.map_heap_allocation(crate::memory::PROCESS_HEAP, bytes.len()) else {
                    return st.fail(c.gs_base, 8, 0);
                };
                if let Err(e) = m.write_bytes(p, &bytes).and_then(|_| m.write_u64(a.rdx, p)) {
                    m.release_heap_allocation(crate::memory::PROCESS_HEAP, p);
                    return Err(ExitReason::MemoryFault(e));
                }
                Ok(1)
            },
        );
        registry.register_with_status(
            "api-ms-win-shcore-unicodeansi-l1-1-0.dll",
            "SHUnicodeToAnsi",
            ServiceStatus::Partial,
            |a, _, m| {
                let cap = a.r8 as u32 as i32;
                if cap <= 0 || a.rcx == 0 || a.rdx == 0 {
                    return Ok(0);
                }
                if cap > 1_048_576 {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                let mut units = Vec::new();
                let mut ended = false;
                for i in 0..1_048_576u64 {
                    let p = a.rcx.checked_add(i * 2).ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                    let v = m.read_u16(p).map_err(ExitReason::MemoryFault)?;
                    if v == 0 {
                        ended = true;
                        break;
                    }
                    units.push(v);
                }
                if !ended {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                // Existing Xenora ACP is UTF-8; preserve complete scalar sequences.
                let text = String::from_utf16_lossy(&units);
                let mut n = text.len().min(cap as usize - 1);
                while !text.is_char_boundary(n) {
                    n -= 1;
                }
                let mut bytes = text.as_bytes()[..n].to_vec();
                bytes.push(0);
                m.write_bytes(a.rdx, &bytes)
                    .map_err(ExitReason::MemoryFault)?;
                Ok(bytes.len() as u64)
            },
        );
    }
    // PHOENIX: Batch 143-148
    phoenix_final_queries::register(registry, &state);
    advapi::register_phoenix_account_lookup(registry, &state);
    // PHOENIX: Batch 149-154
    phoenix_desktop_queries::register(registry);
    // PHOENIX: Batch 155-160
    phoenix_final_services::register(registry, &state);
    // PHOENIX: Batch 161-172 provider-backed desktop services.
    phoenix_provider_services::register(registry, &state);
    // PHOENIX: Batch 173-179
    phoenix_cert_wnf::register(registry, &state);
    modules::register(registry, &state);
    win32_compat_batch194::register(registry, &state);
    win32_compat_batch196::register(registry, &state);
    win32_compat_batch197::register(registry, &state);
    registry::register_batch197(registry, &state);
    win32_compat_batch198::register(registry, &state);
    win32_compat_batch199::register(registry, &state);
    win32_compat_batch200::register(registry, &state);
    phoenix_cert_wnf::register_stores200(registry, &state);
    events::register_named_event200(registry, &state);
    win32_compat_batch201::register(registry, &state);
    phoenix_cert_wnf::register_metadata201(registry, &state);
    win32_compat_batch202::register(registry, &state);
    com_ext::register_file_stream202(registry, &state);
    file_mapping::register_named_mapping203(registry, &state);
    win32_compat_batch204::register(registry, &state);
    eventing::register_batch199(registry, &state);
    crt_streams::register_batch199(registry);
    phoenix_cert_wnf::register_batch198(registry, &state);
    advapi::register_asym209(registry, &state);
    win32_compat_batch208::register(registry, &state);
    phoenix_cert_wnf::register_find208(registry, &state);
    win32_compat_batch212::register(registry, &state);
    win32_compat_batch213::register(registry, &state);
    win32_compat_batch210::register(registry, &state);
    // PHOENIX_PUBLIC_RTL_DISOWN: Application Verifier is not modeled.
    // Microsoft documents this notification as a no-op without Verifier.
    // Do not free, transfer, or modify any guest heap allocation here.
    if !registry.has_binding("ntdll.dll", "RtlDisownModuleHeapAllocation") {
        registry.register_with_status(
            "ntdll.dll",
            "RtlDisownModuleHeapAllocation",
            crate::imports::ServiceStatus::Partial,
            |_, _, _| Ok(0),
        );
    }
    modules::finalize_catalog214(registry);
}

// msvcp_win.dll is the Windows-shipped import name for the same documented
// MSVC STL ABI implemented by the existing msvcp140 services.  Alias only
// symbols with a concrete implementation; unsupported exports remain errors.
fn register_msvcp_win_aliases(registry: &mut ImportRegistry) {
    let symbols = [
        // PHOENIX: Wave 112 MSVCP recovery
        "?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z",
        "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z",
        "?_Xout_of_range@std@@YAXPEBD@Z",
        "?_Xinvalid_argument@std@@YAXPEBD@Z",
        "?_Xbad_function_call@std@@YAXXZ",
        "?_Xbad_alloc@std@@YAXXZ",
        "?_Throw_C_error@std@@YAXH@Z",
        "?_Xlength_error@std@@YAXPEBD@Z",
        "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ",
        "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z",
        "??Bid@locale@std@@QEAA_KXZ",
        "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z",
        "?_Syserror_map@std@@YAPEBDH@Z",
        "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
        "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
        "?gbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z",
        "?pptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ",
        "?gptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ",
        "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        "?_Incref@facet@locale@std@@UEAAXXZ",
        "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ",
        "?c_str@?$_Yarn@D@std@@QEBAPEBDXZ",
        "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        "??1_Locinfo@std@@QEAA@XZ",
        "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z",
        "??1_Lockit@std@@QEAA@XZ",
        "??0_Lockit@std@@QEAA@H@Z",
        "_Cnd_broadcast",
        "_Cnd_wait",
        "_Cnd_destroy_in_situ",
        "_Cnd_init_in_situ",
        "_Mtx_unlock",
        "_Mtx_lock",
        "_Mtx_destroy_in_situ",
        "?_Decref@facet@locale@std@@UEAAPEAV_Facet_base@3@XZ",
        "_Mtx_init_in_situ",
        "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z",
    ];
    for symbol in symbols {
        registry.alias("msvcp_win.dll", "msvcp140.dll", symbol);
    }
}

/// Implementations behind the generated adapters. A failure the guest can
/// observe sets its last error; `Err` stops the guest.
pub(crate) mod handlers {
    pub(crate) use super::advapi::asymmetric::{
        bcrypt_derive_key, bcrypt_destroy_secret, bcrypt_export_key, bcrypt_finalize_key_pair,
        bcrypt_generate_key_pair, bcrypt_import_key_pair, bcrypt_secret_agreement,
        bcrypt_sign_hash, bcrypt_verify_signature,
    };
    pub(crate) use super::advapi::lookup::{
        lookup_account_name_a, lookup_account_name_w, lookup_account_sid_a, lookup_account_sid_w,
        lookup_privilege_name_a, lookup_privilege_name_w, lookup_privilege_value_a,
        lookup_privilege_value_w, map_generic_mask,
    };
    pub(crate) use super::advapi::security::handlers::*;
    pub(crate) use super::advapi::token_state::{
        access_check, adjust_token_groups, adjust_token_privileges, check_token_membership,
        create_restricted_token, duplicate_token, duplicate_token_ex, get_token_information,
        impersonate_logged_on_user, impersonate_self, is_token_restricted, open_process_token,
        open_thread_token, privilege_check, revert_to_self, set_thread_token,
        set_token_information,
    };
    pub(crate) use super::cabinet::{
        close_compressor, close_decompressor, compress, create_compressor, create_decompressor,
        decompress, fdi_copy, fdi_create, fdi_destroy, fdi_is_cabinet,
        query_compressor_information, query_decompressor_information, reset_compressor,
        reset_decompressor, set_compressor_information, set_decompressor_information,
    };
    pub(crate) use super::crypt32::{
        cert_free_certificate_chain, cert_get_certificate_chain, cert_get_name_string_a,
        cert_get_name_string_w, cert_verify_certificate_chain_policy,
        crypt_verify_detached_message_signature, crypt_verify_message_signature,
        xenora_attach_tls_private_key,
    };
    pub(crate) use super::crypt32::{
        crypt_acquire_certificate_private_key, crypt_decrypt_message, crypt_encrypt_message,
        crypt_export_public_key_info_from_bcrypt_key_handle, crypt_find_certificate_key_prov_info,
        crypt_import_public_key_info_ex2, crypt_sign_message, pfx_export_cert_store,
        pfx_export_cert_store_ex, pfx_import_cert_store, pfx_is_pfx_blob, pfx_verify_password,
    };
    pub(crate) use super::d3dcompiler::{
        d3d_compile, d3d_compile_from_file, d3d_compile2, d3d_create_blob, d3d_disassemble,
        d3d_get_blob_part, d3d_preprocess, d3d_reflect, d3d_strip_shader,
    };
    pub(crate) use super::dinput8::direct_input8_create;
    pub(crate) use super::hid::{
        hid_flush_queue, hid_free_preparsed, hid_get_attributes, hid_get_buffers, hid_get_feature,
        hid_get_guid, hid_get_indexed_string, hid_get_input_report, hid_get_manufacturer,
        hid_get_preparsed, hid_get_product, hid_get_serial, hid_set_buffers, hid_set_feature,
        hid_set_output_report, hidp_get_button_caps, hidp_get_caps, hidp_get_scaled_usage_value,
        hidp_get_usage_value, hidp_get_usages, hidp_get_usages_ex, hidp_get_value_caps,
        hidp_initialize_report, hidp_max_usage_list, hidp_set_usage_value, hidp_set_usages,
        hidp_unset_usages,
    };
    pub(crate) use super::media_foundation::{mf_get_system_time, mf_shutdown, mf_startup};
    pub(crate) use super::mfreadwrite::{
        mf_create_aligned_memory_buffer, mf_create_file, mf_create_memory_buffer, mf_create_sample,
        mf_create_source_reader_from_byte_stream, mf_create_source_reader_from_url,
    };
    pub(crate) use super::ncrypt::{
        ncrypt_create_persisted_key, ncrypt_decrypt, ncrypt_delete_key, ncrypt_derive_key,
        ncrypt_encrypt, ncrypt_enum_algorithms, ncrypt_enum_keys, ncrypt_enum_storage_providers,
        ncrypt_export_key, ncrypt_finalize_key, ncrypt_free_buffer, ncrypt_free_object,
        ncrypt_get_property, ncrypt_import_key, ncrypt_is_alg_supported, ncrypt_is_key_handle,
        ncrypt_open_key, ncrypt_open_storage_provider, ncrypt_secret_agreement,
        ncrypt_set_property, ncrypt_sign_hash, ncrypt_translate_handle, ncrypt_verify_signature,
    };
    pub(crate) use super::nls::handlers::*;
    pub(crate) use super::ntdll_abi::rtl::{
        ldr_add_ref_dll, ldr_get_dll_handle, ldr_get_procedure_address, rtl_compare_unicode_string,
        rtl_create_unicode_string, rtl_equal_unicode_string, rtl_free_ansi_string,
        rtl_free_unicode_string, rtl_get_version, rtl_init_ansi_string, rtl_init_unicode_string,
        rtl_nt_status_to_dos_error, rtl_unicode_string_to_ansi_string, rtl_verify_version_info,
    };
    pub(crate) use super::ntdll_abi::{
        nt_allocate_virtual_memory, nt_free_virtual_memory, nt_protect_virtual_memory,
        nt_query_information_process, nt_query_information_thread, nt_query_system_information,
        nt_query_virtual_memory, nt_set_information_process,
    };
    pub(crate) use super::ole_storage::{
        create_ilockbytes_on_hglobal, get_hglobal_from_ilockbytes, read_class_stg,
        read_fmt_user_type_stg, stg_create_docfile, stg_create_docfile_on_ilockbytes,
        stg_create_storage_ex, stg_is_storage_file, stg_is_storage_ilockbytes, stg_open_storage,
        stg_open_storage_ex, stg_open_storage_on_ilockbytes, stg_set_times, write_class_stg,
        write_fmt_user_type_stg,
    };
    pub(crate) use super::secur32::{
        accept_security_context, acquire_credentials_handle_a, acquire_credentials_handle_w,
        apply_control_token, decrypt_message, delete_security_context, encrypt_message,
        free_context_buffer, free_credentials_handle, initialize_security_context_a,
        initialize_security_context_w, query_context_attributes_a, query_context_attributes_w,
    };
    pub(crate) use super::setupapi::{
        setup_destroy_list, setup_enum_device_info, setup_enum_interfaces, setup_get_class_devs,
        setup_get_detail_a, setup_get_detail_w, setup_get_property_a, setup_get_property_w,
    };
    pub(crate) use super::winsock::{
        ioctl_socket, wsa_enum_network_events, wsa_event_select, wsa_poll,
        wsa_wait_for_multiple_events,
    };
    pub(crate) use super::wintrust::win_verify_trust;

    pub(crate) use super::delayload::{resolve_delay_loaded_api, resolve_delay_loads_from_dll};

    pub(crate) use super::dsound::{
        direct_sound_capture_create, direct_sound_capture_create8,
        direct_sound_capture_enumerate_a, direct_sound_capture_enumerate_w, direct_sound_create,
        direct_sound_create8, direct_sound_enumerate_a, direct_sound_enumerate_w,
        direct_sound_full_duplex_create, direct_sound_full_duplex_create8, get_device_id,
    };
    pub(crate) use super::winmm::{
        mmio_advance, mmio_ascend, mmio_close, mmio_descend, mmio_get_info, mmio_open_a,
        mmio_open_w, mmio_read, mmio_seek, mmio_set_info, mmio_string_to_fourcc_a,
        mmio_string_to_fourcc_w, wave_in_add_buffer, wave_in_close, wave_in_get_dev_caps_a,
        wave_in_get_dev_caps_w, wave_in_get_position, wave_in_open, wave_in_prepare_header,
        wave_in_reset, wave_in_start, wave_in_stop, wave_in_unprepare_header, wave_out_close,
        wave_out_get_dev_caps_a, wave_out_get_dev_caps_w, wave_out_get_error_text_a,
        wave_out_get_error_text_w, wave_out_get_position, wave_out_get_volume, wave_out_open,
        wave_out_pause, wave_out_prepare_header, wave_out_reset, wave_out_restart,
        wave_out_set_volume, wave_out_unprepare_header, wave_out_write,
    };

    pub(crate) use super::winmm::{
        aux_get_num_devs, joy_get_pos_ex, midi_in_get_num_devs, midi_out_get_num_devs,
        time_begin_period, time_end_period, time_get_dev_caps, time_get_system_time, time_get_time,
        time_kill_event, time_set_event, wave_in_get_num_devs, wave_out_get_num_devs,
    };

    pub(crate) use super::modules::{
        disable_thread_library_calls, get_module_file_name_a, get_module_file_name_w,
        get_module_handle_a, get_module_handle_ex_a, get_module_handle_ex_w, get_module_handle_w,
        get_proc_address, k32_get_module_information, ldr_load_dll, ldr_unload_dll,
        rtl_pc_to_file_header,
    };

    pub(crate) use super::psapi::{
        empty_working_set, enum_device_drivers, enum_page_files, enum_process_modules,
        enum_process_modules_ex, enum_processes, get_device_driver_base_name_a,
        get_device_driver_base_name_w, get_device_driver_file_name_a,
        get_device_driver_file_name_w, get_mapped_file_name_a, get_mapped_file_name_w,
        get_module_base_name_a, get_module_base_name_w, get_module_file_name_ex_a,
        get_module_file_name_ex_w, get_performance_info, get_process_image_file_name_a,
        get_process_image_file_name_w, get_process_memory_info, get_ws_changes, get_ws_changes_ex,
        initialize_process_for_ws_watch, query_working_set, query_working_set_ex,
    };

    pub(crate) use super::snapshot::{
        create_toolhelp32_snapshot, heap32_first, heap32_list_first, heap32_list_next, heap32_next,
        module32_first, module32_first_w, module32_next, module32_next_w, process32_first,
        process32_first_w, process32_next, process32_next_w, thread32_first, thread32_next,
        toolhelp32_read_process_memory,
    };

    pub fn get_current_directory_a(
        context: &mut ServiceContext<'_>,
        capacity: u32,
        buffer: u64,
    ) -> Outcome<u32> {
        super::crt::get_current_directory_typed(
            context.state,
            context.memory,
            context.teb,
            capacity,
            buffer,
            false,
        )
    }

    pub fn get_current_directory_w(
        context: &mut ServiceContext<'_>,
        capacity: u32,
        buffer: u64,
    ) -> Outcome<u32> {
        super::crt::get_current_directory_typed(
            context.state,
            context.memory,
            context.teb,
            capacity,
            buffer,
            true,
        )
    }

    pub fn set_current_directory_a(context: &mut ServiceContext<'_>, path: u64) -> Outcome<bool> {
        super::crt::set_current_directory_typed(
            context.state,
            context.memory,
            context.teb,
            path,
            false,
        )
    }

    pub fn set_current_directory_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<bool> {
        super::crt::set_current_directory_typed(
            context.state,
            context.memory,
            context.teb,
            path,
            true,
        )
    }

    /// GetProcessHeap answers the process heap handle.
    pub fn get_process_heap(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::heap::get_process_heap_typed()
    }

    /// HeapAlloc allocates from a public heap.
    pub fn heap_alloc(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        size: u64,
    ) -> Outcome<u64> {
        super::heap::heap_alloc_typed(context.state, context.memory, handle, flags, size)
    }

    /// HeapReAlloc resizes a live allocation of a public heap.
    pub fn heap_realloc(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        address: u64,
        size: u64,
    ) -> Outcome<u64> {
        super::heap::heap_realloc_typed(context.state, context.memory, handle, flags, address, size)
    }

    /// HeapCompact answers zero: there is no free-block list to compact.
    pub fn heap_compact(
        _context: &mut ServiceContext<'_>,
        _handle: u64,
        _flags: u64,
    ) -> Outcome<u64> {
        super::heap::heap_compact_typed()
    }

    /// HeapValidate checks the heap handle or the exact live block.
    pub fn heap_validate(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _flags: u64,
        address: u64,
    ) -> Outcome<u64> {
        super::heap::heap_validate_typed(context.state, context.memory, handle, address)
    }

    /// HeapSize answers the size of a live allocation.
    pub fn heap_size(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        address: u64,
    ) -> Outcome<u64> {
        super::heap::heap_size_typed(context.state, context.memory, handle, flags, address)
    }

    /// HeapCreate creates a private heap.
    pub fn heap_create(
        context: &mut ServiceContext<'_>,
        flags: u64,
        initial: u64,
        maximum: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::heap_create_typed(context.state, context.memory, teb, flags, initial, maximum)
    }

    /// HeapDestroy destroys a private heap.
    pub fn heap_destroy(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::heap_destroy_typed(context.state, context.memory, teb, handle)
    }

    /// HeapFree releases a live allocation of a public heap.
    pub fn heap_free(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        address: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::heap_free_typed(context.state, context.memory, teb, handle, flags, address)
    }

    /// GlobalAlloc allocates a fixed block of the process heap.
    pub fn global_alloc(context: &mut ServiceContext<'_>, flags: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::global_alloc_typed(context.state, context.memory, teb, flags, size)
    }

    /// GlobalFree releases a fixed process-heap block.
    pub fn global_free(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::global_free_typed(context.state, context.memory, teb, handle)
    }

    /// EncodePointer answers the reversibly encoded form of the process cookie.
    pub fn encode_pointer(context: &mut ServiceContext<'_>, value: u64) -> Outcome<u64> {
        Ok(super::pointer::encode_pointer_typed(context.state, value))
    }

    /// DecodePointer reverses the encoding of the process cookie.
    pub fn decode_pointer(context: &mut ServiceContext<'_>, value: u64) -> Outcome<u64> {
        Ok(super::pointer::decode_pointer_typed(context.state, value))
    }

    /// OpenFixturePlatform: flip the lifecycle flag open.
    pub fn open_fixture_platform(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::set_fixture_platform_active(context.state, context.teb, true)
    }

    /// CloseFixturePlatform: flip the lifecycle flag closed.
    pub fn close_fixture_platform(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::set_fixture_platform_active(context.state, context.teb, false)
    }

    /// GetFixtureApplicationId: the fixture application identifier while open.
    pub fn get_fixture_application_id(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::get_fixture_application_id(context.state, context.teb)
    }

    /// SetFixtureSetting: store one setting value.
    pub fn set_fixture_setting(
        context: &mut ServiceContext<'_>,
        key: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::set_fixture_setting(context.state, context.teb, key, value)
    }

    /// GetFixtureSetting: read one setting value through the out pointer.
    pub fn get_fixture_setting(
        context: &mut ServiceContext<'_>,
        key: u64,
        output: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::get_fixture_setting(
            context.state,
            context.memory,
            context.teb,
            key,
            output,
        )
    }

    /// GetFixturePlatformCapabilities: the local capability bits while open.
    pub fn get_fixture_platform_capabilities(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::get_fixture_platform_capabilities(context.state, context.teb)
    }

    /// GetFixtureSaveQuota: the byte quota and the bytes in use.
    pub fn get_fixture_save_quota(context: &mut ServiceContext<'_>, output: u64) -> Outcome<u64> {
        super::platform_fixture::get_fixture_save_quota(
            context.state,
            context.memory,
            context.teb,
            output,
        )
    }

    /// WriteFixtureSave: store one slot payload within the quotas.
    pub fn write_fixture_save(
        context: &mut ServiceContext<'_>,
        slot: u64,
        source: u64,
        size: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::write_fixture_save(
            context.state,
            context.memory,
            context.teb,
            slot,
            source,
            size,
        )
    }

    /// GetFixtureSaveSize: the payload byte count.
    pub fn get_fixture_save_size(context: &mut ServiceContext<'_>, slot: u64) -> Outcome<u64> {
        super::platform_fixture::get_fixture_save_size(context.state, context.teb, slot)
    }

    /// ReadFixtureSave: copy the slot payload into the caller's buffer.
    pub fn read_fixture_save(
        context: &mut ServiceContext<'_>,
        slot: u64,
        output: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::read_fixture_save(
            context.state,
            context.memory,
            context.teb,
            slot,
            output,
            capacity,
        )
    }

    /// DeleteFixtureSave: drop the slot.
    pub fn delete_fixture_save(context: &mut ServiceContext<'_>, slot: u64) -> Outcome<u64> {
        super::platform_fixture::delete_fixture_save(context.state, context.teb, slot)
    }

    /// CreateFixtureProfile: mint the next profile identifier.
    pub fn create_fixture_profile(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::create_fixture_profile(context.state, context.teb)
    }

    /// SelectFixtureProfile: select an existing profile.
    pub fn select_fixture_profile(context: &mut ServiceContext<'_>, next: u64) -> Outcome<u64> {
        super::platform_fixture::select_fixture_profile(context.state, context.teb, next)
    }

    /// GetSelectedFixtureProfile: the current selection.
    pub fn get_selected_fixture_profile(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::get_selected_fixture_profile(context.state, context.teb)
    }

    /// PollFixtureProfileChange: deliver the oldest queued change record.
    pub fn poll_fixture_profile_change(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::poll_fixture_profile_change(
            context.state,
            context.memory,
            context.teb,
            output,
        )
    }

    pub fn crypt_acquire_context_a(
        context: &mut ServiceContext<'_>,
        output: u64,
        _container: u64,
        _provider: u64,
        provider_type: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::crypt_acquire_context_a_typed(
            context.state,
            context.memory,
            teb,
            output,
            provider_type,
            flags,
        )
    }

    /// CryptReleaseContext destroys a live provider token.
    pub fn crypt_release_context(context: &mut ServiceContext<'_>, provider: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::crypt_release_context_typed(context.state, teb, provider)
    }

    /// CryptGenRandom fills the buffer with real host entropy.
    pub fn crypt_gen_random(
        context: &mut ServiceContext<'_>,
        provider: u64,
        length: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::crypt_gen_random_typed(
            context.state,
            context.memory,
            teb,
            provider,
            length,
            buffer,
        )
    }

    /// SystemFunction036 is RtlGenRandom, the unexported-by-name form.
    pub fn system_function_036(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        length: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::system_function_036_typed(context.state, context.memory, teb, buffer, length)
    }

    /// GetUserNameA answers the machine's one fixed user.
    pub fn get_user_name_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::get_user_name_a_typed(context.state, context.memory, teb, buffer, size)
    }

    /// SetErrorMode exchanges the error mode, answering the previous one.
    pub fn set_error_mode(context: &mut ServiceContext<'_>, mode: u64) -> Outcome<u64> {
        super::errors::set_error_mode_typed(context.state, mode)
    }

    /// IsDebuggerPresent observes the synthetic guest PEB's debugger byte.
    pub fn is_debugger_present(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let peb = crate::peb::address(context.memory);
        if peb == 0 {
            return super::errors::is_debugger_present_typed();
        }
        context
            .memory
            .read_u8(peb + 2)
            .map(|value| u64::from(value != 0))
            .map_err(ExitReason::MemoryFault)
    }

    /// CheckRemoteDebuggerPresent works on owned synthetic process handles.
    pub fn check_remote_debugger_present(
        context: &mut ServiceContext<'_>,
        process: u64,
        output: u64,
    ) -> Outcome<bool> {
        let debugged = if context.state.is_current_process(context.teb, process) {
            is_debugger_present(context)? as u32
        } else {
            let objects = context.state.objects.lock().expect("guest object state");
            if !matches!(
                objects.owned_handle(process, context.state.process_id),
                Some(GuestObject::ChildProcess(_))
            ) {
                return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
            }
            0
        };
        if !context.memory.can_write(output, 4) {
            return context.state.fail(context.teb, ERROR_NOACCESS, false);
        }
        context
            .memory
            .write_u32(output, debugged)
            .map_err(ExitReason::MemoryFault)?;
        Ok(true)
    }

    /// OutputDebugStringA drops the narrow text with no debugger attached.
    pub fn output_debug_string_a(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::errors::output_debug_string_typed(context.memory, text, 1)
    }

    /// OutputDebugStringW drops the wide text with no debugger attached.
    pub fn output_debug_string_w(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::errors::output_debug_string_typed(context.memory, text, 2)
    }

    /// wcsrchr: the last occurrence of the wide character, scanning the
    /// string once within its unit budget.
    pub fn wcsrchr(context: &mut ServiceContext<'_>, input: u64, wanted: u32) -> Outcome<u64> {
        super::crt_legacy::wcsrchr_typed(context.memory, input, wanted)
    }

    /// __iob_func: the legacy CRT's array of three stream objects.
    pub fn iob_func(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::iob_func_typed(context.state, context.memory)
    }

    /// _time64 (msvcrt): the seconds since the Unix epoch, optionally stored.
    pub fn time64_legacy(context: &mut ServiceContext<'_>, destination: u64) -> Outcome<u64> {
        super::crt_legacy::time64_legacy_typed(context.state, context.memory, destination)
    }

    /// _time64 (UCRT): the same read, clamped at the documented maximum.
    pub fn time64_ucrt(context: &mut ServiceContext<'_>, destination: u64) -> Outcome<u64> {
        super::crt_legacy::time64_ucrt_typed(context.state, context.memory, destination)
    }

    /// _mkgmtime64: compose a UTC calendar value from a caller-owned `tm`.
    pub fn mkgmtime64(context: &mut ServiceContext<'_>, time: u64) -> Outcome<u64> {
        super::crt_legacy::mkgmtime64_typed(context.state, context.memory, context.teb, time)
    }

    /// _tzset: nothing to compute in the hosted UTC environment.
    pub fn tzset(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::tzset_typed()
    }

    /// _getpid: the same identifier as GetCurrentProcessId.
    pub fn getpid(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::getpid_typed(context.state)
    }

    pub(crate) fn queue_user_work_item(
        context: &mut ServiceContext<'_>,
        callback: u64,
        parameter: u64,
        flags: u32,
    ) -> Outcome<bool> {
        super::threadpool::queue_user_work_item_service(
            context.state,
            context.memory,
            context.teb,
            callback,
            parameter,
            flags,
        )
    }

    // Legacy timer-queue services share the cooperative threadpool pump but
    // retain their distinct queue handles, WAITORTIMERCALLBACK ABI and
    // deletion-completion rules.
    pub(crate) fn create_timer_queue(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::threadpool::create_timer_queue_service(context.state, context.teb)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_timer_queue_timer(
        context: &mut ServiceContext<'_>,
        out_timer: u64,
        queue: u64,
        callback: u64,
        parameter: u64,
        due_ms: u32,
        period_ms: u32,
        flags: u32,
    ) -> Outcome<bool> {
        super::threadpool::create_timer_queue_timer_service(
            context.state,
            context.memory,
            context.teb,
            out_timer,
            queue,
            callback,
            parameter,
            due_ms,
            period_ms,
            flags,
        )
    }

    pub(crate) fn change_timer_queue_timer(
        context: &mut ServiceContext<'_>,
        queue: u64,
        timer: u64,
        due_ms: u32,
        period_ms: u32,
    ) -> Outcome<bool> {
        super::threadpool::change_timer_queue_timer_service(
            context.state,
            context.teb,
            queue,
            timer,
            due_ms,
            period_ms,
        )
    }

    pub(crate) fn delete_timer_queue(
        context: &mut ServiceContext<'_>,
        queue: u64,
    ) -> Outcome<bool> {
        super::threadpool::delete_timer_queue_service(context.state, context.teb, queue)
    }

    pub(crate) fn delete_timer_queue_ex(
        context: &mut ServiceContext<'_>,
        queue: u64,
        completion_event: u64,
    ) -> Outcome<bool> {
        super::threadpool::delete_timer_queue_ex_service(
            context.state,
            context.teb,
            queue,
            completion_event,
        )
    }

    pub(crate) fn delete_timer_queue_timer(
        context: &mut ServiceContext<'_>,
        queue: u64,
        timer: u64,
        completion_event: u64,
    ) -> Outcome<bool> {
        super::threadpool::delete_timer_queue_timer_service(
            context.state,
            context.teb,
            queue,
            timer,
            completion_event,
        )
    }

    pub(crate) fn std_create_threadpool_work(
        context: &mut ServiceContext<'_>,
        callback: u64,
        context_argument: u64,
        environment: u64,
    ) -> Outcome<u64> {
        super::threadpool::std_create_threadpool_work(
            context.state,
            context.memory,
            context.teb,
            callback,
            context_argument,
            environment,
        )
    }

    pub(crate) fn std_submit_threadpool_work(
        context: &mut ServiceContext<'_>,
        work: u64,
    ) -> Outcome<()> {
        super::threadpool::std_submit_threadpool_work(context.state, context.teb, work)
    }

    pub(crate) fn std_bulk_submit_threadpool_work(
        context: &mut ServiceContext<'_>,
        work: u64,
        count: u64,
    ) -> Outcome<()> {
        super::threadpool::std_bulk_submit_threadpool_work(context.state, context.teb, work, count)
    }

    pub(crate) fn std_close_threadpool_work(
        context: &mut ServiceContext<'_>,
        work: u64,
    ) -> Outcome<()> {
        super::threadpool::std_close_threadpool_work(context.state, context.teb, work)
    }

    pub(crate) fn std_wait_for_threadpool_work_callbacks(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        work: u64,
        cancel: bool,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::threadpool::std_wait_for_threadpool_work_callbacks(state, work, cancel)
    }

    // Win32 threadpool services. The generated adapters remain thin: object
    // membership, instances, deadlines and callback scheduling all live in
    // services::threadpool.
    pub(crate) fn create_threadpool(
        context: &mut ServiceContext<'_>,
        reserved: u64,
    ) -> Outcome<u64> {
        super::threadpool::create_pool_service(context.state, context.teb, reserved)
    }

    pub(crate) fn close_threadpool(context: &mut ServiceContext<'_>, pool: u64) -> Outcome<()> {
        super::threadpool::close_pool_service(context.state, pool);
        Ok(())
    }

    pub(crate) fn set_threadpool_thread_maximum(
        context: &mut ServiceContext<'_>,
        pool: u64,
        maximum: u32,
    ) -> Outcome<()> {
        super::threadpool::set_pool_maximum_service(context.state, context.teb, pool, maximum)
    }

    pub(crate) fn set_threadpool_thread_minimum(
        context: &mut ServiceContext<'_>,
        pool: u64,
        minimum: u32,
    ) -> Outcome<bool> {
        super::threadpool::set_pool_minimum_service(context.state, context.teb, pool, minimum)
    }

    pub(crate) fn create_threadpool_cleanup_group(
        context: &mut ServiceContext<'_>,
    ) -> Outcome<u64> {
        super::threadpool::create_cleanup_group_service(context.state, context.teb)
    }

    pub(crate) fn close_threadpool_cleanup_group(
        context: &mut ServiceContext<'_>,
        group: u64,
    ) -> Outcome<()> {
        super::threadpool::close_cleanup_group_service(context.state, group);
        Ok(())
    }

    pub(crate) fn close_threadpool_cleanup_group_members(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        teb: u64,
        _scratch: u64,
        group: u64,
        cancel: bool,
        cleanup_context: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::threadpool::start_close_cleanup_group_members_typed(
            state,
            group,
            cancel,
            cleanup_context,
            teb,
        )
    }

    pub(crate) fn try_submit_threadpool_callback(
        context: &mut ServiceContext<'_>,
        callback: u64,
        callback_context: u64,
        environment: u64,
    ) -> Outcome<bool> {
        super::threadpool::try_submit_callback_service(
            context.state,
            context.memory,
            context.teb,
            callback,
            callback_context,
            environment,
        )
    }

    pub(crate) fn create_threadpool_work(
        context: &mut ServiceContext<'_>,
        callback: u64,
        callback_context: u64,
        environment: u64,
    ) -> Outcome<u64> {
        super::threadpool::create_work_service(
            context.state,
            context.memory,
            context.teb,
            callback,
            callback_context,
            environment,
        )
    }

    pub(crate) fn submit_threadpool_work(
        context: &mut ServiceContext<'_>,
        work: u64,
    ) -> Outcome<()> {
        super::threadpool::submit_work_service(context.state, context.teb, work)
    }

    pub(crate) fn wait_for_threadpool_work_callbacks(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        work: u64,
        cancel: bool,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::threadpool::start_work_wait_typed(state, work, cancel)
    }

    pub(crate) fn close_threadpool_work(
        context: &mut ServiceContext<'_>,
        work: u64,
    ) -> Outcome<()> {
        super::threadpool::close_work_service(context.state, context.teb, work)
    }

    pub(crate) fn create_threadpool_timer(
        context: &mut ServiceContext<'_>,
        callback: u64,
        callback_context: u64,
        environment: u64,
    ) -> Outcome<u64> {
        super::threadpool::create_timer_service(
            context.state,
            context.memory,
            context.teb,
            callback,
            callback_context,
            environment,
        )
    }

    pub(crate) fn set_threadpool_timer(
        context: &mut ServiceContext<'_>,
        timer: u64,
        due_filetime: u64,
        period_ms: u32,
        _window_ms: u32,
    ) -> Outcome<()> {
        super::threadpool::set_timer_service(
            context.state,
            context.memory,
            context.teb,
            timer,
            due_filetime,
            period_ms,
        )
    }

    pub(crate) fn set_threadpool_timer_ex(
        context: &mut ServiceContext<'_>,
        timer: u64,
        due_filetime: u64,
        period_ms: u32,
        _window_ms: u32,
    ) -> Outcome<bool> {
        super::threadpool::set_timer_ex_service(
            context.state,
            context.memory,
            context.teb,
            timer,
            due_filetime,
            period_ms,
        )
    }

    pub(crate) fn is_threadpool_timer_set(
        context: &mut ServiceContext<'_>,
        timer: u64,
    ) -> Outcome<bool> {
        super::threadpool::is_timer_set_service(context.state, context.teb, timer)
    }

    pub(crate) fn wait_for_threadpool_timer_callbacks(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        teb: u64,
        _scratch: u64,
        timer: u64,
        cancel: bool,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::threadpool::start_timer_wait_typed(state, timer, cancel, teb)
    }

    pub(crate) fn close_threadpool_timer(
        context: &mut ServiceContext<'_>,
        timer: u64,
    ) -> Outcome<()> {
        super::threadpool::close_timer_service(context.state, context.teb, timer)
    }

    pub(crate) fn create_threadpool_wait(
        context: &mut ServiceContext<'_>,
        callback: u64,
        callback_context: u64,
        environment: u64,
    ) -> Outcome<u64> {
        super::threadpool::create_wait_service(
            context.state,
            context.memory,
            context.teb,
            callback,
            callback_context,
            environment,
        )
    }

    pub(crate) fn set_threadpool_wait(
        context: &mut ServiceContext<'_>,
        wait: u64,
        handle: u64,
        timeout_filetime: u64,
    ) -> Outcome<()> {
        super::threadpool::set_wait_service(
            context.state,
            context.memory,
            context.teb,
            wait,
            handle,
            timeout_filetime,
        )
    }

    pub(crate) fn set_threadpool_wait_ex(
        context: &mut ServiceContext<'_>,
        wait: u64,
        handle: u64,
        timeout_filetime: u64,
        reserved: u64,
    ) -> Outcome<bool> {
        super::threadpool::set_wait_ex_service(
            context.state,
            context.memory,
            context.teb,
            wait,
            handle,
            timeout_filetime,
            reserved,
        )
    }

    pub(crate) fn wait_for_threadpool_wait_callbacks(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        teb: u64,
        _scratch: u64,
        wait: u64,
        cancel: bool,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::threadpool::start_wait_wait_typed(state, wait, cancel, teb)
    }

    pub(crate) fn close_threadpool_wait(
        context: &mut ServiceContext<'_>,
        wait: u64,
    ) -> Outcome<()> {
        super::threadpool::close_wait_service(context.state, context.teb, wait)
    }

    pub(crate) fn set_event_when_callback_returns(
        context: &mut ServiceContext<'_>,
        instance: u64,
        event: u64,
    ) -> Outcome<()> {
        super::threadpool::add_instance_finalizer_service(
            context.state,
            context.teb,
            instance,
            super::threadpool::Finalizer::Event(event),
        )
    }

    pub(crate) fn release_mutex_when_callback_returns(
        context: &mut ServiceContext<'_>,
        instance: u64,
        mutex: u64,
    ) -> Outcome<()> {
        super::threadpool::add_instance_finalizer_service(
            context.state,
            context.teb,
            instance,
            super::threadpool::Finalizer::Mutex(mutex),
        )
    }

    pub(crate) fn release_semaphore_when_callback_returns(
        context: &mut ServiceContext<'_>,
        instance: u64,
        semaphore: u64,
        count: u32,
    ) -> Outcome<()> {
        super::threadpool::add_instance_finalizer_service(
            context.state,
            context.teb,
            instance,
            super::threadpool::Finalizer::Semaphore(semaphore, count),
        )
    }

    pub(crate) fn leave_critical_section_when_callback_returns(
        context: &mut ServiceContext<'_>,
        instance: u64,
        critical_section: u64,
    ) -> Outcome<()> {
        super::threadpool::add_instance_finalizer_service(
            context.state,
            context.teb,
            instance,
            super::threadpool::Finalizer::CriticalSection(critical_section),
        )
    }

    pub(crate) fn free_library_when_callback_returns(
        context: &mut ServiceContext<'_>,
        instance: u64,
        module: u64,
    ) -> Outcome<()> {
        super::threadpool::add_instance_finalizer_service(
            context.state,
            context.teb,
            instance,
            super::threadpool::Finalizer::Library(module),
        )
    }

    pub(crate) fn callback_may_run_long(
        context: &mut ServiceContext<'_>,
        instance: u64,
    ) -> Outcome<bool> {
        super::threadpool::callback_may_run_long_service(context.state, context.teb, instance)
    }

    pub(crate) fn disassociate_current_thread_from_callback(
        context: &mut ServiceContext<'_>,
        instance: u64,
    ) -> Outcome<()> {
        super::threadpool::disassociate_current_thread_service(context.state, context.teb, instance)
    }

    pub(crate) use super::static_cxx::{
        getenv_impl, getenv_s_impl, memchr_impl, pthread_getspecific, pthread_key_create,
        pthread_mutex_destroy, pthread_mutex_init, pthread_mutex_lock, pthread_mutex_unlock,
        pthread_setspecific, putenv_impl, rand_s_impl, strchr_impl,
    };

    /// strrchr finds the last occurrence.
    pub fn crt_strrchr(context: &mut ServiceContext<'_>, text: u64, wanted: u64) -> Outcome<u64> {
        super::crt::crt_strrchr(context.memory, text, wanted)
    }

    /// _strlwr folds to lowercase in place.
    pub fn crt_strlwr(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strcase(context.memory, text, false)
    }

    /// _strupr folds to uppercase in place.
    pub fn crt_strupr(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strcase(context.memory, text, true)
    }

    /// _strrev reverses in place.
    pub fn crt_strrev(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strrev(context.memory, text)
    }

    /// strcoll collates byte-wise in the C locale.
    pub fn crt_strcoll(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_strcoll(context.memory, left, right)
    }

    /// wcscoll collates unit-wise in the C locale.
    pub fn crt_wcscoll(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_wcscoll(context.memory, left, right)
    }

    /// strxfrm is the identity transformation in the C locale.
    pub fn crt_strxfrm(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strxfrm(context.memory, dest, source, count)
    }

    /// wcsxfrm is the wide identity transformation in the C locale.
    pub fn crt_wcsxfrm(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_wcsxfrm(context.memory, dest, source, count)
    }

    /// memcpy_s copies with the Annex K constraints.
    pub fn crt_memcpy_s(
        context: &mut ServiceContext<'_>,
        dest: u64,
        dest_size: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_memcpy_s(context.memory, teb, dest, dest_size, source, count, false)
    }

    /// memmove_s copies with overlap tolerance and the Annex K constraints.
    pub fn crt_memmove_s(
        context: &mut ServiceContext<'_>,
        dest: u64,
        dest_size: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_memcpy_s(context.memory, teb, dest, dest_size, source, count, true)
    }

    /// _itoa formats the 32-bit signed integer.
    pub fn crt_itoa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 32, true)
    }

    /// _ltoa formats the 32-bit signed long.
    pub fn crt_ltoa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 32, true)
    }

    /// _i64toa formats the 64-bit signed integer.
    pub fn crt_i64toa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 64, true)
    }

    /// _ultoa formats the 32-bit unsigned integer.
    pub fn crt_ultoa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 32, false)
    }

    /// _ui64toa formats the 64-bit unsigned integer.
    pub fn crt_ui64toa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 64, false)
    }

    /// _itoa_s formats with the Annex K buffer constraint.
    pub fn crt_itoa_s(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        size: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_itoa_s(context.memory, teb, value, buffer, size, radix)
    }

    /// strcpy copies with the terminator.
    pub fn crt_strcpy(context: &mut ServiceContext<'_>, dest: u64, source: u64) -> Outcome<u64> {
        super::crt::crt_strcpy(context.memory, dest, source)
    }

    /// strncpy copies zero-padded to the count.
    pub fn crt_strncpy(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strncpy(context.memory, dest, source, count)
    }

    /// strcat appends at the end.
    pub fn crt_strcat(context: &mut ServiceContext<'_>, dest: u64, source: u64) -> Outcome<u64> {
        super::crt::crt_strcat(context.memory, dest, source)
    }

    /// strncat appends at most the count and always terminates.
    pub fn crt_strncat(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strncat(context.memory, dest, source, count)
    }

    /// strstr finds the needle.
    pub fn crt_strstr(
        context: &mut ServiceContext<'_>,
        haystack: u64,
        needle: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strstr(context.memory, haystack, needle)
    }

    /// strcspn measures the leading run outside the reject set.
    pub fn crt_strcspn(
        context: &mut ServiceContext<'_>,
        text: u64,
        reject_set: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strcspn(context.memory, text, reject_set)
    }

    /// strspn measures the leading run inside the accept set.
    pub fn crt_strspn(
        context: &mut ServiceContext<'_>,
        text: u64,
        accept_set: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strspn(context.memory, text, accept_set)
    }

    /// strpbrk finds the first byte inside the accept set.
    pub fn crt_strpbrk(
        context: &mut ServiceContext<'_>,
        text: u64,
        accept_set: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strpbrk(context.memory, text, accept_set)
    }

    /// strtok tokenizes with the shared scan position.
    pub fn crt_strtok(
        context: &mut ServiceContext<'_>,
        text: u64,
        delimiters: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strtok(context.state, context.memory, text, delimiters)
    }

    /// _stricmp compares case-folded.
    pub fn crt_stricmp(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_stricmp(context.memory, left, right, u64::MAX)
    }

    /// _strnicmp compares case-folded up to the count.
    pub fn crt_strnicmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_stricmp(context.memory, left, right, count)
    }

    /// XNetworkingGetConnectivityHint answers the bounded loopback truth.
    pub fn xnetworking_get_connectivity_hint(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        Ok(super::xnetworking::connectivity_hint_typed(
            context.memory,
            output,
        ))
    }

    /// XNetworkingQueryStatistics answers the honestly zeroed counters.
    pub fn xnetworking_query_statistics(
        context: &mut ServiceContext<'_>,
        statistics_type: u32,
        output: u64,
    ) -> Outcome<u64> {
        Ok(super::xnetworking::query_statistics_typed(
            context.memory,
            statistics_type,
            output,
        ))
    }

    /// XNetworkingQueryConfigurationSetting answers the exact machine limit.
    pub fn xnetworking_query_configuration_setting(
        context: &mut ServiceContext<'_>,
        setting: u32,
        output: u64,
    ) -> Outcome<u64> {
        Ok(super::xnetworking::query_configuration_setting_typed(
            context.memory,
            setting,
            output,
        ))
    }

    /// XNetworkingQueryPreferredLocalUdpMultiplayerPort answers the fixed loopback default.
    pub fn xnetworking_query_preferred_local_udp_multiplayer_port(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        Ok(
            super::xnetworking::query_preferred_local_udp_multiplayer_port_typed(
                context.memory,
                output,
            ),
        )
    }

    pub(crate) use super::gdk_queue::{
        xtask_queue_close_handle, xtask_queue_create, xtask_queue_create_composite,
        xtask_queue_duplicate_handle, xtask_queue_get_current_process, xtask_queue_get_port,
        xtask_queue_set_current_process,
    };

    pub fn safer_create_level(
        context: &mut ServiceContext<'_>,
        scope: u64,
        level: u64,
        flags: u64,
        output: u64,
        reserved: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::safer_create_level_typed(
            context.state,
            context.memory,
            teb,
            scope,
            level,
            flags,
            output,
            reserved,
        )
    }

    /// Compute a handle for the bounded guest token identity.
    pub fn safer_compute_token_from_level(
        context: &mut ServiceContext<'_>,
        level: u64,
        token: u64,
        output: u64,
        flags: u64,
        reserved: u64,
    ) -> Outcome<u64> {
        if !super::advapi::safer_level_is_live(context.state, level) {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, 0);
        }
        if flags != 0 || reserved != 0 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        super::advapi::token_state::safer_token(context, token, output)
    }

    /// SaferCloseLevel ends the handle's life.
    pub fn safer_close_level(context: &mut ServiceContext<'_>, level: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::safer_close_level_typed(context.state, teb, level)
    }

    /// AreFileApisANSI answers the selected file API mode.
    pub fn are_file_apis_ansi(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::files::are_file_apis_ansi_typed(context.state)
    }

    /// SetFileApisToANSI selects the ANSI mode.
    pub fn set_file_apis_to_ansi(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::files::set_file_apis_to_ansi_typed(context.state)
    }

    /// SetFileApisToOEM selects the OEM mode.
    pub fn set_file_apis_to_oem(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::files::set_file_apis_to_oem_typed(context.state)
    }

    /// IsDBCSLeadByteEx answers false: no double-byte codepage exists here.
    pub fn is_dbcs_lead_byte_ex(
        context: &mut ServiceContext<'_>,
        _test_char: u64,
        _codepage: u64,
    ) -> Outcome<u64> {
        let _ = context;
        super::files::is_dbcs_lead_byte_ex_typed()
    }

    /// LocalFileTimeToFileTime converts through the session zone.
    pub fn local_filetime_to_filetime(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::local_filetime_to_filetime_typed(
            context.state,
            context.memory,
            teb,
            input,
            output,
        )
    }

    /// GetFileType answers the documented type of the handle.
    pub fn get_file_type(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_type_typed(context.state, teb, handle)
    }

    // The probe string and conversion services; `crt_probe_strings.rs`
    // documents the secure-copy and tokenizing contracts.
    pub use super::crt_probe_strings::{
        atoll_s, strcat_s_s, strcpy_s_s, strncpy_s_s, strtof_s, strtok_s_s, wcscat_s_s, wcsicoll_s,
        wcsncpy_s,
    };
    use super::*;
    use crate::runtime::{Float32, Float64, OutPtr, ServiceContext};
    use crate::softfloat::{Control, F32, F64, square_root};

    type Outcome<T> = Result<T, ExitReason>;

    // The startup-information forms live in `services/startup_info.rs` next
    // to the command-line storage they expose.
    pub(crate) use super::startup_info::{
        get_command_line_a, get_command_line_w, get_narrow_winmain, get_startup_info_a,
        get_startup_info_w, get_wide_winmain,
    };

    // The COM base surface lives in `services/com.rs` so its state and its
    // handlers stay together; the generated adapters still reach them here.
    pub(crate) use super::com::{
        clsid_from_string, co_create_guid, co_create_instance, co_create_instance_ex,
        co_get_class_object, co_get_current_process, co_get_ps_clsid, co_initialize,
        co_initialize_ex, co_register_ps_clsid, co_task_mem_alloc, co_task_mem_free,
        co_task_mem_realloc, co_uninitialize, iid_from_string, string_from_guid2,
    };

    // The property system: `PROPERTYKEY` text, `PROPVARIANT` helpers, the
    // serialized property storage and the in-memory property store. Its
    // `PropVariantClear` extends the COM base implementation.
    pub(crate) use super::d2d1::d2d1_create_factory_typed;
    pub(crate) use super::d3d9::dxva2::dxva2_create_direct3d_device_manager9;
    pub(crate) use super::d3d9::{
        d3dperf_begin_event, d3dperf_end_event, d3dperf_get_status, d3dperf_set_marker,
        d3dperf_set_options, direct3d_create9, direct3d_create9_ex,
    };
    pub(crate) use super::d3d11::{d3d11_create_device, d3d11_create_device_and_swapchain};
    pub(crate) use super::gdi32::api::*;
    pub(crate) use super::user32::paint::{
        begin_paint, end_paint, get_dc, get_dc_ex, get_update_rect, get_update_rgn, get_window_dc,
        invalidate_rect, invalidate_rgn, redraw_window, release_dc, update_window, validate_rect,
        validate_rgn,
    };

    pub(crate) use super::dwrite::dwrite_create_factory_typed;
    pub(crate) use super::propsys::{
        init_prop_variant_from_int32_vector, init_prop_variant_from_string_as_vector,
        prop_variant_change_type, prop_variant_clear, prop_variant_compare_ex, prop_variant_copy,
        prop_variant_to_boolean, prop_variant_to_double, prop_variant_to_int32,
        prop_variant_to_int64, prop_variant_to_string_alloc, prop_variant_to_uint32,
        prop_variant_to_variant, ps_create_memory_property_store,
        ps_get_property_from_property_storage, ps_property_key_from_string,
        ps_string_from_property_key, sh_str_dup_w, variant_to_prop_variant,
    };

    pub(crate) use super::wincodec::{wic_convert_bitmap_source, wic_create_imaging_factory};

    // Event tracing and UUID services.
    pub(crate) use super::eventing::{
        event_activity_id_control, event_enabled, event_provider_enabled, event_register,
        event_set_information, event_unregister, event_write, event_write_string,
        event_write_transfer,
    };

    // Process-local DCE/RPC, NDR and MES services.
    pub(crate) use super::rpc::binding::*;
    pub(crate) use super::rpc::context::*;
    pub(crate) use super::rpc::*;

    // Controlled networking and IP Helper services.
    pub(crate) use super::network::{
        convert_interface_alias_to_luid, convert_interface_guid_to_luid,
        convert_interface_index_to_luid, convert_interface_luid_to_alias,
        convert_interface_luid_to_guid, convert_interface_luid_to_index,
        convert_interface_luid_to_name_a, convert_interface_luid_to_name_w,
        convert_interface_name_to_luid_a, convert_interface_name_to_luid_w,
        convert_ipv4_mask_to_length, convert_length_to_ipv4_mask, free_addr_info_w, free_mib_table,
        get_adapter_index, get_adapters_addresses, get_addr_info_w, get_best_interface,
        get_best_interface_ex, get_extended_udp_table, get_friendly_if_index, get_if_entry,
        get_if_table, get_ip_addr_table, get_ip_net_table, get_name_info_w,
        get_number_of_interfaces, if_indextoname, if_nametoindex,
        initialize_unicast_ip_address_entry, rtl_ethernet_address_to_string_a,
        rtl_ethernet_address_to_string_w, rtl_ethernet_string_to_address_a,
        rtl_ethernet_string_to_address_w, rtl_ipv4_address_to_string_a,
        rtl_ipv4_address_to_string_ex_a, rtl_ipv4_address_to_string_ex_w,
        rtl_ipv4_address_to_string_w, rtl_ipv4_string_to_address_a,
        rtl_ipv4_string_to_address_ex_a, rtl_ipv4_string_to_address_ex_w,
        rtl_ipv4_string_to_address_w, rtl_ipv6_address_to_string_a,
        rtl_ipv6_address_to_string_ex_a, rtl_ipv6_address_to_string_ex_w,
        rtl_ipv6_address_to_string_w, rtl_ipv6_string_to_address_a,
        rtl_ipv6_string_to_address_ex_a, rtl_ipv6_string_to_address_ex_w,
        rtl_ipv6_string_to_address_w,
    };

    // OLE Automation string services.
    pub(crate) use super::oleauto::{
        dos_date_time_to_variant_time, sys_add_ref_string, sys_alloc_string,
        sys_alloc_string_byte_len, sys_alloc_string_len, sys_free_string, sys_realloc_string,
        sys_realloc_string_len, sys_release_string, sys_string_byte_len, sys_string_len,
        system_time_to_variant_time, variant_change_type, variant_change_type_ex, variant_clear,
        variant_copy, variant_copy_ind, variant_init, variant_time_to_dos_date_time,
        variant_time_to_system_time,
    };

    // OLE Automation array services.
    pub(crate) use super::oleauto::safearray::{
        safe_array_access_data, safe_array_alloc_data, safe_array_alloc_descriptor,
        safe_array_alloc_descriptor_ex, safe_array_copy, safe_array_copy_data, safe_array_create,
        safe_array_create_ex, safe_array_create_vector, safe_array_create_vector_ex,
        safe_array_destroy, safe_array_destroy_data, safe_array_destroy_descriptor,
        safe_array_get_dim, safe_array_get_element, safe_array_get_elemsize, safe_array_get_lbound,
        safe_array_get_ubound, safe_array_get_vartype, safe_array_lock, safe_array_ptr_of_index,
        safe_array_put_element, safe_array_redim, safe_array_unaccess_data, safe_array_unlock,
    };

    // Extended COM infrastructure services.
    pub(crate) use super::com_ext::{
        co_create_free_threaded_marshaler, co_decrement_mta_usage, co_disconnect_object,
        co_get_apartment_type, co_get_interface_and_release_stream, co_get_marshal_size_max,
        co_increment_mta_usage, co_marshal_inter_thread_interface_in_stream, co_marshal_interface,
        co_release_marshal_data, co_unmarshal_interface, co_wait_for_multiple_handles,
        create_stream_on_hglobal, ro_get_agile_reference,
    };

    // COM call-context services. Their guest-object paths use the existing
    // Phoenix callback task machinery rather than a fabricated security token.
    pub(crate) use super::win32_compat_batch210::{co_get_call_context, co_switch_call_context};

    // WinRT activation and restricted-error services.
    pub(crate) use super::winrt_activation::{
        get_restricted_error_info, is_error_propagation_enabled, ro_activate_instance,
        ro_get_activation_factory, ro_get_buffer_marshaler, ro_get_matching_restricted_error_info,
        ro_initialize, ro_originate_error, ro_originate_error_w, ro_report_failed_delegate,
        ro_transform_error, ro_uninitialize, set_restricted_error_info,
    };

    // WinRT HSTRING services.
    pub(crate) use super::winrt::{
        windows_compare_string_ordinal, windows_concat_string, windows_create_string,
        windows_create_string_reference, windows_delete_string, windows_delete_string_buffer,
        windows_duplicate_string, windows_get_string_len, windows_get_string_raw_buffer,
        windows_is_string_empty, windows_preallocate_string_buffer, windows_promote_string_buffer,
        windows_replace_string, windows_string_has_embedded_null, windows_substring,
        windows_substring_with_specified_length, windows_trim_string_end,
        windows_trim_string_start,
    };

    /// The XInput controller-state services; ordinal 100 stays handwritten.
    pub(crate) use super::xinput::{
        xinput_enable, xinput_get_audio_device_ids, xinput_get_battery_information,
        xinput_get_capabilities, xinput_get_dsound_audio_device_guids, xinput_get_keystroke,
        xinput_get_state, xinput_set_state,
    };

    /// __std_atomic_wait_get_deadline: the uptime deadline for a relative timeout.
    pub fn atomic_wait_get_deadline(
        context: &mut ServiceContext<'_>,
        timeout: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::atomic_wait_get_deadline_typed(context.state, timeout)
    }

    /// __std_atomic_wait_get_remaining_timeout: remaining milliseconds to a deadline.
    pub fn atomic_wait_get_remaining_timeout(
        context: &mut ServiceContext<'_>,
        deadline: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::atomic_wait_get_remaining_timeout_typed(context.state, deadline)
    }

    /// ios_base constructor.
    pub fn ios_base_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::ios_base_ctor_typed(context.state, context.memory, object)
    }

    /// basic_ios constructor, narrow and wide spellings.
    pub fn basic_ios_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_ios_ctor_typed(context.state, context.memory, object)
    }

    /// basic_ios::init, binding the stream buffer.
    pub fn basic_ios_init(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        noinit: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_ios_init_typed(
            context.state,
            context.memory,
            object,
            buffer,
            noinit,
        )
    }

    /// ios_base destructor, releasing the sparse storage nodes.
    pub fn ios_base_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::ios_base_dtor_typed(context.state, context.memory, object)
    }

    /// basic_ios destructor, narrow and wide spellings.
    pub fn basic_ios_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_ios_dtor_typed(context.state, context.memory, object)
    }

    /// basic_istream constructor.
    pub fn basic_istream_ctor(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        noinit: u64,
        vbase: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_istream_ctor_typed(
            context.state,
            context.memory,
            object,
            buffer,
            noinit,
            vbase,
        )
    }

    /// basic_istream destructor.
    pub fn basic_istream_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_istream_dtor_typed(context.state, context.memory, object)
    }

    /// basic_istream virtual-base destructor.
    pub fn basic_istream_vbase_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_istream_vbase_dtor_typed(
            context.state,
            context.memory,
            object,
        )
    }

    /// basic_iostream constructor, narrow spelling.
    pub fn basic_iostream_ctor(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_iostream_ctor_typed(
            context.state,
            context.memory,
            object,
            buffer,
        )
    }

    /// basic_iostream constructor, wide spelling.
    pub fn wide_basic_iostream_ctor(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        most_derived: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::wide_basic_iostream_ctor_typed(
            context.state,
            context.memory,
            object,
            buffer,
            most_derived,
        )
    }

    /// basic_iostream destructor, narrow and wide spellings.
    pub fn basic_iostream_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_iostream_dtor_typed(context.state, context.memory, object)
    }

    /// Wide basic_iostream destructor: optional compiler-adjusted base ABI.
    pub fn wide_basic_iostream_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::wide_basic_iostream_dtor_typed(
            context.state,
            context.memory,
            object,
        )
    }

    /// rdbuf query.
    pub fn ios_rdbuf_get(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::rdbuf_get_typed(context.state, context.memory, object)
    }

    /// rdbuf replacement.
    pub fn ios_rdbuf_set(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::rdbuf_set_typed(context.state, context.memory, object, buffer)
    }

    /// set_rdbuf overwrite.
    pub fn ios_set_rdbuf(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::set_rdbuf_typed(context.state, context.memory, object, buffer)
    }

    /// strtol parses the integer and reports through errno.
    pub fn crt_strtol(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtol(context.memory, teb, text, end, radix)
    }

    /// strtoul parses the integer and reports through errno.
    pub fn crt_strtoul(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoul(context.memory, teb, text, end, radix)
    }

    /// wcstol parses the integer and reports through errno.
    pub fn crt_wcstol(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstol(context.memory, teb, text, end, radix)
    }

    /// wcstoul parses the integer and reports through errno.
    pub fn crt_wcstoul(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoul(context.memory, teb, text, end, radix)
    }

    /// strtoll parses the integer and reports through errno.
    pub fn crt_strtoll(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoll(context.memory, teb, text, end, radix)
    }

    /// strtoull parses the integer and reports through errno.
    pub fn crt_strtoull(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoull(context.memory, teb, text, end, radix)
    }

    /// wcstoll parses the integer and reports through errno.
    pub fn crt_wcstoll(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoll(context.memory, teb, text, end, radix)
    }

    /// wcstoull parses the integer and reports through errno.
    pub fn crt_wcstoull(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoull(context.memory, teb, text, end, radix)
    }

    /// _strtoi64 parses the integer and reports through errno.
    pub fn crt_strtoi64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoi64(context.memory, teb, text, end, radix)
    }

    /// _strtoui64 parses the integer and reports through errno.
    pub fn crt_strtoui64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoui64(context.memory, teb, text, end, radix)
    }

    /// _wcstoi64 parses the integer and reports through errno.
    pub fn crt_wcstoi64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoi64(context.memory, teb, text, end, radix)
    }

    /// _wcstoui64 parses the integer and reports through errno.
    pub fn crt_wcstoui64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoui64(context.memory, teb, text, end, radix)
    }

    /// _errno answers the thread errno address.
    pub fn crt_errno(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_errno_address_typed(context.memory, teb)
    }

    /// _set_errno stores the errno value.
    pub fn crt_set_errno(context: &mut ServiceContext<'_>, value: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_set_errno_typed(context.memory, teb, value)
    }

    /// _get_errno copies the errno value through the out pointer.
    pub fn crt_get_errno(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_get_errno_typed(context.memory, teb, out)
    }

    /// _getcwd answers the working directory.
    pub fn crt_getcwd(context: &mut ServiceContext<'_>, buffer: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_getcwd(context.state, context.memory, teb, buffer, size)
    }

    /// _chdir changes the working directory.
    pub fn crt_chdir(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_chdir(context.state, context.memory, teb, path)
    }

    /// _getch stops the guest honestly: no keyboard exists.
    pub fn crt_getch(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt::crt_console_key()
    }

    /// _getche stops the guest honestly: no keyboard exists.
    pub fn crt_getche(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt::crt_console_key()
    }

    /// _umask: set the file creation mask, answering the previous one.
    pub fn umask(context: &mut ServiceContext<'_>, mask: u64) -> Outcome<u64> {
        super::crt_legacy::umask_typed(context.state, mask)
    }

    /// rand (msvcrt): advance the legacy CRT's per-thread seed.
    pub fn rand_legacy(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::rand_typed(context.state, &context.state.crt_rand_legacy, context.teb)
    }

    /// srand (msvcrt): reset the legacy CRT's per-thread seed.
    pub fn srand_legacy(context: &mut ServiceContext<'_>, seed: u64) -> Outcome<u64> {
        super::crt_legacy::srand_typed(
            context.state,
            &context.state.crt_rand_legacy,
            context.teb,
            seed,
        )
    }

    /// rand (UCRT): advance the UCRT's per-thread seed.
    pub fn rand_ucrt(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::rand_typed(context.state, &context.state.crt_rand_ucrt, context.teb)
    }

    /// srand (UCRT): reset the UCRT's per-thread seed.
    pub fn srand_ucrt(context: &mut ServiceContext<'_>, seed: u64) -> Outcome<u64> {
        super::crt_legacy::srand_typed(
            context.state,
            &context.state.crt_rand_ucrt,
            context.teb,
            seed,
        )
    }

    /// Sleep suspends the calling thread for the requested milliseconds.
    pub fn sleep(context: &mut ServiceContext<'_>, millis: u32) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::sleep_typed(context.state, teb, millis)
    }

    /// SleepEx is the alertable form; no APCs can be queued, so it always
    /// runs to completion exactly as documented.
    pub fn sleep_ex(
        context: &mut ServiceContext<'_>,
        millis: u32,
        _alertable: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::sleep_typed(context.state, teb, millis)
    }

    /// FlushProcessWriteBuffers records one synthetic barrier of hardware
    /// memory ordering.
    pub fn flush_process_write_buffers(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::process::flush_process_write_buffers_typed(context.state)
    }

    /// BCryptOpenAlgorithmProvider opens the RNG provider.
    pub fn bcrypt_open_algorithm_provider(
        context: &mut ServiceContext<'_>,
        output: u64,
        algorithm: u64,
        implementation: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_open_algorithm_provider_typed(
            context.state,
            context.memory,
            output,
            algorithm,
            implementation,
            flags,
        )
    }

    /// CryptBinaryToStringA encodes binary data into an ANSI string.
    pub fn crypt_binary_to_string_a(
        context: &mut ServiceContext<'_>,
        binary: u64,
        binary_len: u32,
        flags: u32,
        string: u64,
        string_len: u64,
    ) -> Outcome<bool> {
        super::crypt32::crypt_binary_to_string_a_typed(
            context.state,
            context.memory,
            context.teb,
            binary,
            binary_len as u64,
            flags as u64,
            string,
            string_len,
        )
    }

    /// CryptBinaryToStringW encodes binary data into a wide string.
    pub fn crypt_binary_to_string_w(
        context: &mut ServiceContext<'_>,
        binary: u64,
        binary_len: u32,
        flags: u32,
        string: u64,
        string_len: u64,
    ) -> Outcome<bool> {
        super::crypt32::crypt_binary_to_string_w_typed(
            context.state,
            context.memory,
            context.teb,
            binary,
            binary_len as u64,
            flags as u64,
            string,
            string_len,
        )
    }

    /// CryptStringToBinaryA decodes an ANSI string into binary data.
    #[allow(clippy::too_many_arguments)]
    pub fn crypt_string_to_binary_a(
        context: &mut ServiceContext<'_>,
        string: u64,
        string_len: u32,
        flags: u32,
        binary: u64,
        binary_len: u64,
        skip: u64,
        out_flags: u64,
    ) -> Outcome<bool> {
        super::crypt32::crypt_string_to_binary_a_typed(
            context.state,
            context.memory,
            context.teb,
            string,
            string_len as u64,
            flags as u64,
            binary,
            binary_len,
            skip,
            out_flags,
        )
    }

    /// CryptStringToBinaryW decodes a wide string into binary data.
    #[allow(clippy::too_many_arguments)]
    pub fn crypt_string_to_binary_w(
        context: &mut ServiceContext<'_>,
        string: u64,
        string_len: u32,
        flags: u32,
        binary: u64,
        binary_len: u64,
        skip: u64,
        out_flags: u64,
    ) -> Outcome<bool> {
        super::crypt32::crypt_string_to_binary_w_typed(
            context.state,
            context.memory,
            context.teb,
            string,
            string_len as u64,
            flags as u64,
            binary,
            binary_len,
            skip,
            out_flags,
        )
    }

    /// CryptProtectData encrypts caller data with the local session key.
    #[allow(clippy::too_many_arguments)]
    pub fn crypt_protect_data(
        context: &mut ServiceContext<'_>,
        input: u64,
        descr: u64,
        entropy: u64,
        reserved: u64,
        prompt: u64,
        flags: u32,
        output: u64,
    ) -> Outcome<bool> {
        super::crypt32::crypt_protect_data_typed(
            context.state,
            context.memory,
            context.teb,
            input,
            descr,
            entropy,
            reserved,
            prompt,
            flags as u64,
            output,
        )
    }

    /// CryptUnprotectData decrypts a Xenora DPAPI envelope.
    #[allow(clippy::too_many_arguments)]
    pub fn crypt_unprotect_data(
        context: &mut ServiceContext<'_>,
        input: u64,
        descr_out: u64,
        entropy: u64,
        reserved: u64,
        prompt: u64,
        flags: u32,
        output: u64,
    ) -> Outcome<bool> {
        super::crypt32::crypt_unprotect_data_typed(
            context.state,
            context.memory,
            context.teb,
            input,
            descr_out,
            entropy,
            reserved,
            prompt,
            flags as u64,
            output,
        )
    }

    /// CryptProtectMemory obfuscates aligned in-process memory.
    pub fn crypt_protect_memory(
        context: &mut ServiceContext<'_>,
        data: u64,
        len: u32,
        flags: u32,
    ) -> Outcome<bool> {
        super::crypt32::crypt_protect_memory_typed(
            context.state,
            context.memory,
            context.teb,
            data,
            len as u64,
            flags as u64,
        )
    }

    /// CryptUnprotectMemory reverses CryptProtectMemory in place.
    pub fn crypt_unprotect_memory(
        context: &mut ServiceContext<'_>,
        data: u64,
        len: u32,
        flags: u32,
    ) -> Outcome<bool> {
        super::crypt32::crypt_unprotect_memory_typed(
            context.state,
            context.memory,
            context.teb,
            data,
            len as u64,
            flags as u64,
        )
    }

    /// CertOpenStore opens a bounded memory certificate store.
    pub fn cert_open_store(
        context: &mut ServiceContext<'_>,
        provider: u64,
        encoding: u32,
        crypt_prov: u64,
        flags: u32,
        para: u64,
    ) -> Outcome<u64> {
        super::crypt32::cert_open_store_typed(
            context.state,
            context.memory,
            context.teb,
            provider,
            encoding as u64,
            crypt_prov,
            flags as u64,
            para,
        )
    }

    /// CertCloseStore closes a certificate store handle.
    pub fn cert_close_store(
        context: &mut ServiceContext<'_>,
        store: u64,
        flags: u32,
    ) -> Outcome<bool> {
        // Batch200 system-store handles close through their own table.
        if super::phoenix_cert_wnf::is_store200(context.state, store) {
            return super::phoenix_cert_wnf::cert_close_store200(
                context.state,
                context.teb,
                store,
                u64::from(flags),
            )
            .map(|v| v != 0);
        }
        super::crypt32::cert_close_store_typed(
            context.state,
            context.memory,
            context.teb,
            store,
            flags as u64,
        )
    }

    /// CertAddEncodedCertificateToStore validates and stores a DER certificate.
    #[allow(clippy::too_many_arguments)]
    pub fn cert_add_encoded_certificate_to_store(
        context: &mut ServiceContext<'_>,
        store: u64,
        encoding: u32,
        encoded: u64,
        encoded_len: u32,
        disposition: u32,
        context_out: u64,
    ) -> Outcome<bool> {
        super::crypt32::cert_add_encoded_certificate_to_store_typed(
            context.state,
            context.memory,
            context.teb,
            store,
            encoding as u64,
            encoded,
            encoded_len as u64,
            disposition as u64,
            context_out,
        )
    }

    /// CertEnumCertificatesInStore walks a memory store, consuming the previous context.
    pub fn cert_enum_certificates_in_store(
        context: &mut ServiceContext<'_>,
        store: u64,
        prev: u64,
    ) -> Outcome<u64> {
        super::crypt32::cert_enum_certificates_in_store_typed(
            context.state,
            context.memory,
            context.teb,
            store,
            prev,
        )
    }

    /// CertFindCertificateInStore implements CERT_FIND_ANY and CERT_FIND_SHA1_HASH.
    #[allow(clippy::too_many_arguments)]
    pub fn cert_find_certificate_in_store(
        context: &mut ServiceContext<'_>,
        store: u64,
        encoding: u32,
        find_flags: u32,
        find_type: u32,
        find_para: u64,
        prev: u64,
    ) -> Outcome<u64> {
        // System stores opened through the batch200 surface live in their
        // own certificate tables; answer those handles there and leave the
        // typed store implementation to the handles it created.
        if super::phoenix_cert_wnf::is_store200(context.state, store) {
            return super::phoenix_cert_wnf::cert_find_in_store200(
                context.state,
                context.teb,
                context.memory,
                store,
                u64::from(encoding),
                u64::from(find_flags),
                u64::from(find_type),
                find_para,
                prev,
            );
        }
        super::crypt32::cert_find_certificate_in_store_typed(
            context.state,
            context.memory,
            context.teb,
            store,
            encoding as u64,
            find_flags as u64,
            find_type as u64,
            find_para,
            prev,
        )
    }

    /// CertDuplicateCertificateContext increments the context reference count.
    pub fn cert_duplicate_certificate_context(
        context: &mut ServiceContext<'_>,
        cert_context: u64,
    ) -> Outcome<u64> {
        if super::phoenix_cert_wnf::is_phoenix_cert(context.state, cert_context) {
            return super::phoenix_cert_wnf::duplicate_context200(
                context.state,
                context.teb,
                context.memory,
                cert_context,
            );
        }
        super::crypt32::cert_duplicate_certificate_context_typed(
            context.state,
            context.teb,
            cert_context,
        )
    }

    /// CertFreeCertificateContext decrements the reference count.
    pub fn cert_free_certificate_context(
        context: &mut ServiceContext<'_>,
        cert_context: u64,
    ) -> Outcome<bool> {
        // Certificates provisioned or opened through the phoenix surface are
        // reference-counted in their own table, never in the crypt32 one.
        if super::phoenix_cert_wnf::is_phoenix_cert(context.state, cert_context) {
            return super::phoenix_cert_wnf::free_context(
                context.state,
                context.teb,
                context.memory,
                cert_context,
            )
            .map(|v| v != 0);
        }
        super::crypt32::cert_free_certificate_context_typed(
            context.state,
            context.memory,
            cert_context,
        )
    }

    /// BCryptGenRandom fills the buffer with real host entropy.
    pub fn bcrypt_gen_random(
        context: &mut ServiceContext<'_>,
        provider: u64,
        buffer: u64,
        length: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_gen_random_typed(
            context.state,
            context.memory,
            provider,
            buffer,
            length,
            flags,
        )
    }

    /// BCryptCloseAlgorithmProvider ends the provider's life.
    pub fn bcrypt_close_algorithm_provider(
        context: &mut ServiceContext<'_>,
        provider: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_close_algorithm_provider_typed(context.state, provider, flags)
    }

    /// BCryptCreateHash creates independent incremental hash state.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_create_hash(
        context: &mut ServiceContext<'_>,
        algorithm: u64,
        output: u64,
        object: u64,
        object_length: u32,
        secret: u64,
        secret_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_create_hash_typed(
            context.state,
            context.memory,
            algorithm,
            output,
            object,
            object_length,
            secret,
            secret_length,
            flags,
        )
    }

    /// BCryptHash performs one complete hash or MAC operation.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_hash(
        context: &mut ServiceContext<'_>,
        algorithm: u64,
        secret: u64,
        secret_length: u32,
        input: u64,
        input_length: u32,
        output: u64,
        output_length: u32,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_hash_typed(
            context.state,
            context.memory,
            algorithm,
            secret,
            secret_length,
            input,
            input_length,
            output,
            output_length,
        )
    }

    /// BCryptDuplicateHash clones all state of an existing hash object.
    pub fn bcrypt_duplicate_hash(
        context: &mut ServiceContext<'_>,
        hash: u64,
        output: u64,
        object: u64,
        object_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_duplicate_hash_typed(
            context.state,
            context.memory,
            hash,
            output,
            object,
            object_length,
            flags,
        )
    }

    /// BCryptHashData appends bytes to a live hash.
    pub fn bcrypt_hash_data(
        context: &mut ServiceContext<'_>,
        hash: u64,
        input: u64,
        input_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_hash_data_typed(
            context.state,
            context.memory,
            hash,
            input,
            input_length,
            flags,
        )
    }

    /// BCryptFinishHash writes the exact digest length.
    pub fn bcrypt_finish_hash(
        context: &mut ServiceContext<'_>,
        hash: u64,
        output: u64,
        output_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_finish_hash_typed(
            context.state,
            context.memory,
            hash,
            output,
            output_length,
            flags,
        )
    }

    /// BCryptDestroyHash destroys one hash handle.
    pub fn bcrypt_destroy_hash(context: &mut ServiceContext<'_>, hash: u64) -> Outcome<u64> {
        super::advapi::bcrypt_destroy_hash_typed(context.state, context.memory, hash)
    }

    /// BCryptGetProperty reports documented CNG properties.
    pub fn bcrypt_get_property(
        context: &mut ServiceContext<'_>,
        object: u64,
        property: u64,
        output: u64,
        output_length: u32,
        result_length: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_get_property_typed(
            context.state,
            context.memory,
            object,
            property,
            output,
            output_length,
            result_length,
            flags,
        )
    }

    /// BCryptSetProperty sets the authenticated chaining mode on an AES provider.
    pub fn bcrypt_set_property(
        context: &mut ServiceContext<'_>,
        object: u64,
        property: u64,
        input: u64,
        input_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_set_property_typed(
            context.state,
            context.memory,
            object,
            property,
            input,
            input_length,
            flags,
        )
    }

    /// BCryptGenerateSymmetricKey creates one bounded AES key object.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_generate_symmetric_key(
        context: &mut ServiceContext<'_>,
        algorithm: u64,
        output: u64,
        object: u64,
        object_length: u32,
        secret: u64,
        secret_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_generate_symmetric_key_typed(
            context.state,
            context.memory,
            algorithm,
            output,
            object,
            object_length,
            secret,
            secret_length,
            flags,
        )
    }

    /// BCryptEncrypt encrypts with the key's AES chaining mode.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_encrypt(
        context: &mut ServiceContext<'_>,
        key: u64,
        input: u64,
        input_length: u32,
        padding: u64,
        iv: u64,
        iv_length: u32,
        output: u64,
        output_length: u32,
        result: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_encrypt_typed(
            context.state,
            context.memory,
            key,
            input,
            input_length,
            padding,
            iv,
            iv_length,
            output,
            output_length,
            result,
            flags,
        )
    }

    /// BCryptDecrypt reverses BCryptEncrypt, verifying the tag under GCM.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_decrypt(
        context: &mut ServiceContext<'_>,
        key: u64,
        input: u64,
        input_length: u32,
        padding: u64,
        iv: u64,
        iv_length: u32,
        output: u64,
        output_length: u32,
        result: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_decrypt_typed(
            context.state,
            context.memory,
            key,
            input,
            input_length,
            padding,
            iv,
            iv_length,
            output,
            output_length,
            result,
            flags,
        )
    }

    /// BCryptDestroyKey destroys one key handle.
    pub fn bcrypt_destroy_key(context: &mut ServiceContext<'_>, key: u64) -> Outcome<u64> {
        super::advapi::bcrypt_destroy_key_typed(context.state, context.memory, key)
    }

    /// BCryptDeriveKeyPBKDF2 derives a key with an HMAC algorithm provider.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_derive_key_pbkdf2(
        context: &mut ServiceContext<'_>,
        prf: u64,
        password: u64,
        password_length: u32,
        salt: u64,
        salt_length: u32,
        iterations: u64,
        derived: u64,
        derived_length: u32,
        flags: u32,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_derive_key_pbkdf2_typed(
            context.state,
            context.memory,
            prf,
            password,
            password_length,
            salt,
            salt_length,
            iterations,
            derived,
            derived_length,
            flags,
        )
    }

    /// ExpandEnvironmentStringsW resolves the percent tokens in the wide width.
    pub fn expand_environment_strings_w(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        super::environment::expand_environment_strings_typed(
            context.state,
            context.memory,
            source,
            target,
            capacity,
            true,
        )
    }

    /// ExpandEnvironmentStringsA resolves the percent tokens in the narrow width.
    pub fn expand_environment_strings_a(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        super::environment::expand_environment_strings_typed(
            context.state,
            context.memory,
            source,
            target,
            capacity,
            false,
        )
    }

    /// GetEnvironmentStringsW hands the caller its own copy of the block.
    pub fn get_environment_strings_w(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::environment::get_environment_strings_w_typed(context.state, context.memory)
    }

    /// The narrow GetEnvironmentStrings hands copies from their own owner.
    pub fn get_environment_strings_narrow(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::get_environment_strings_narrow_typed(context.state, context.memory, teb)
    }

    /// FreeEnvironmentStringsW releases the block copy.
    pub fn free_environment_strings_w(
        context: &mut ServiceContext<'_>,
        block: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::free_environment_strings_w_typed(
            context.state,
            context.memory,
            teb,
            block,
        )
    }

    /// FreeEnvironmentStringsA releases a narrow block copy.
    pub fn free_environment_strings_a(
        context: &mut ServiceContext<'_>,
        block: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::free_environment_strings_a_typed(
            context.state,
            context.memory,
            teb,
            block,
        )
    }

    /// SetEnvironmentVariableW sets and deletes variables in the wide width.
    pub fn set_environment_variable_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        value: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::set_environment_variable_typed(
            context.state,
            context.memory,
            teb,
            name,
            value,
            true,
        )
    }

    /// SetEnvironmentVariableA sets and deletes variables in the narrow width.
    pub fn set_environment_variable_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        value: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::set_environment_variable_typed(
            context.state,
            context.memory,
            teb,
            name,
            value,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn format_message_w(
        context: &mut ServiceContext<'_>,
        flags: u64,
        source: u64,
        identifier: u64,
        language: u64,
        buffer: u64,
        size: u64,
        arguments: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = language;
        super::errors::format_message(
            context.state,
            teb,
            context.memory,
            flags as u32,
            source,
            identifier as u32,
            buffer,
            size as u32,
            arguments,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn format_message_a(
        context: &mut ServiceContext<'_>,
        flags: u64,
        source: u64,
        identifier: u64,
        language: u64,
        buffer: u64,
        size: u64,
        arguments: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = language;
        super::errors::format_message(
            context.state,
            teb,
            context.memory,
            flags as u32,
            source,
            identifier as u32,
            buffer,
            size as u32,
            arguments,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_remote_thread(
        context: &mut ServiceContext<'_>,
        process: u64,
        security: u64,
        stack: u64,
        start: u64,
        parameter: u64,
        flags: u64,
        id_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (process, security, stack, start, parameter, flags, id_out);
        super::process::cross_process_unsupported_typed(context.state, teb)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn read_directory_changes_w(
        context: &mut ServiceContext<'_>,
        directory: u64,
        buffer: u64,
        length: u64,
        subtree: u64,
        filter: u64,
        returned: u64,
        overlapped: u64,
        completion: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (
            directory, buffer, length, subtree, filter, returned, overlapped, completion,
        );
        super::process::cross_process_unsupported_typed(context.state, teb)
    }

    /// Normalize a local named-pipe path to the key the machine indexes.
    /// Only the local `\\.\pipe\<name>` form is modeled; remote pipes have
    /// no second machine to reach.
    pub use super::named_pipes::{
        connect_named_pipe, create_named_pipe_a, create_named_pipe_w, disconnect_named_pipe,
        set_named_pipe_handle_state, wait_named_pipe_a, wait_named_pipe_w,
    };

    /// Bounded non-debugged unhandled filter; registered callbacks are refused.
    pub fn unhandled_exception_filter(
        context: &mut ServiceContext<'_>,
        exception_pointers: u64,
    ) -> Outcome<u64> {
        if exception_pointers == 0 {
            // No record to inspect: continue the search rather than faulting
            // on the null frame itself.
            return Ok(0);
        }
        let record = context
            .memory
            .read_u64(exception_pointers)
            .map_err(ExitReason::MemoryFault)?;
        let registers = context
            .memory
            .read_u64(
                exception_pointers
                    .checked_add(8)
                    .ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?,
            )
            .map_err(ExitReason::MemoryFault)?;
        let mut record_bytes = [0u8; 152];
        context
            .memory
            .read_bytes(record, &mut record_bytes)
            .map_err(ExitReason::MemoryFault)?;
        let mut context_bytes = [0u8; 1232];
        context
            .memory
            .read_bytes(registers, &mut context_bytes)
            .map_err(ExitReason::MemoryFault)?;
        if context.memory.unhandled_filter != 0 {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        // No guest debugger or host error dialog is attached. Select the
        // enclosing exception handler; this does not resume faulting code.
        Ok(1)
    }

    /// CreateFileMappingW creates a paging-file-backed mapping object.
    pub fn create_file_mapping_w(
        context: &mut ServiceContext<'_>,
        file: u64,
        attrs: u64,
        protect: u64,
        size_high: u64,
        size_low: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        if attrs != 0 {
            return context.state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if name != 0 {
            return super::file_mapping::create_named_mapping203(
                context.state,
                context.memory,
                teb,
                file,
                attrs,
                protect,
                size_high,
                size_low,
                name,
                true,
            );
        }
        let _ = attrs;
        super::file_mapping::create_file_mapping_typed(
            context.state,
            context.memory,
            teb,
            file,
            protect,
            size_high,
            size_low,
            name,
            true,
        )
    }

    /// CreateFileMappingA creates a paging-file-backed mapping object.
    pub fn create_file_mapping_a(
        context: &mut ServiceContext<'_>,
        file: u64,
        attrs: u64,
        protect: u64,
        size_high: u64,
        size_low: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        if attrs != 0 {
            return context.state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if name != 0 {
            return super::file_mapping::create_named_mapping203(
                context.state,
                context.memory,
                teb,
                file,
                attrs,
                protect,
                size_high,
                size_low,
                name,
                false,
            );
        }
        let _ = attrs;
        super::file_mapping::create_file_mapping_typed(
            context.state,
            context.memory,
            teb,
            file,
            protect,
            size_high,
            size_low,
            name,
            false,
        )
    }

    /// MapViewOfFile maps a whole-object view sharing the backing store.
    pub fn map_view_of_file(
        context: &mut ServiceContext<'_>,
        object: u64,
        access: u64,
        offset_high: u64,
        offset_low: u64,
        requested: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::map_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            object,
            access,
            offset_high,
            offset_low,
            requested,
            0,
        )
    }

    /// MapViewOfFileEx maps a whole-object view; placed views are not modelled.
    pub fn map_view_of_file_ex(
        context: &mut ServiceContext<'_>,
        object: u64,
        access: u64,
        offset_high: u64,
        offset_low: u64,
        requested: u64,
        base_address: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::map_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            object,
            access,
            offset_high,
            offset_low,
            requested,
            base_address,
        )
    }

    /// FlushViewOfFile copies the containing view out to its backing store.
    pub fn flush_view_of_file(
        context: &mut ServiceContext<'_>,
        base_address: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::flush_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            base_address,
            size,
        )
    }

    /// UnmapViewOfFile copies the view out and releases its memory.
    pub fn unmap_view_of_file(context: &mut ServiceContext<'_>, base_address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::unmap_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            base_address,
        )
    }

    /// VirtualQueryEx answers for the current process; other processes have
    /// no live address space to query here.
    pub fn virtual_query_ex(
        context: &mut ServiceContext<'_>,
        process: u64,
        address: u64,
        information: OutPtr<48>,
        length: u64,
    ) -> Outcome<u64> {
        if process != CURRENT_PROCESS {
            let teb = context.teb;
            let error = {
                let objects = context.state.objects.lock().expect("guest object state");
                match objects.handles.get(&process) {
                    Some(GuestObject::Process | GuestObject::ChildProcess { .. }) => {
                        ERROR_NOT_SUPPORTED
                    }
                    _ => ERROR_INVALID_HANDLE,
                }
            };
            return context.state.fail(teb, error, 0);
        }
        virtual_query(context, address, information, length)
    }

    /// SwitchToThread yields the turn when another thread is ready.
    pub fn switch_to_thread(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::switch_to_thread_typed(context.state, teb)
    }

    /// TlsAlloc: allocate a slot index, clearing leftovers of a recycled one.
    pub fn tls_alloc(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::synch::tls_alloc(context.state, context.teb)
    }

    /// TlsFree: release a slot and every thread's value in it.
    pub fn tls_free(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u32> {
        super::synch::tls_free(context.state, context.teb, index)
    }

    /// TlsGetValue: the caller thread's value, clearing the last error on
    /// success so zero is distinguishable.
    pub fn tls_get_value(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        super::synch::tls_get_value(context.state, context.teb, index)
    }

    /// TlsGetValue2: the same read, leaving the last error untouched.
    pub fn tls_get_value2(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        super::synch::tls_get_value2(context.state, context.teb, index)
    }

    /// TlsSetValue: write the caller thread's value, zero clearing the slot.
    pub fn tls_set_value(context: &mut ServiceContext<'_>, index: u32, value: u64) -> Outcome<u32> {
        super::synch::tls_set_value(context.state, context.teb, index, value)
    }

    /// FlsAlloc: allocate a fiber slot carrying its cleanup callback.
    pub fn fls_alloc(context: &mut ServiceContext<'_>, callback: u64) -> Outcome<u64> {
        super::synch::fls_alloc(context.state, context.teb, callback)
    }

    /// FlsGetValue: the caller thread's fiber value, clearing the last error
    /// on success.
    pub fn fls_get_value(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        super::synch::fls_get_value(context.state, context.teb, index)
    }

    /// FlsSetValue: write the caller thread's fiber value, zero clearing the
    /// slot.
    pub fn fls_set_value(context: &mut ServiceContext<'_>, index: u32, value: u64) -> Outcome<u32> {
        super::synch::fls_set_value(context.state, context.teb, index, value)
    }

    /// _Cnd_init_in_situ: initialize the caller-owned storage.
    pub fn cnd_init_in_situ(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_init_in_situ_typed(context.memory, cnd)
    }

    /// _Cnd_destroy_in_situ: in-situ destruction is a no-op.
    pub fn cnd_destroy_in_situ(_context: &mut ServiceContext<'_>, _cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_destroy_in_situ_typed()
    }

    /// _Cnd_init: allocate and initialize the object.
    pub fn cnd_init(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_init_typed(context.memory, out)
    }

    /// _Cnd_destroy: release the object.
    pub fn cnd_destroy(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_destroy_typed(context.memory, cnd)
    }

    /// _Cnd_wait: sleep on the variable until a wake.
    pub fn cnd_wait(context: &mut ServiceContext<'_>, cnd: u64, mtx: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_wait_typed(context.state, context.memory, context.teb, cnd, mtx)
    }

    /// _Cnd_timedwait: the deadline form.
    pub fn cnd_timedwait(
        context: &mut ServiceContext<'_>,
        cnd: u64,
        mtx: u64,
        target: u64,
    ) -> Outcome<u64> {
        super::msvc_condition::cnd_timedwait_typed(
            context.state,
            context.memory,
            context.teb,
            cnd,
            mtx,
            target,
        )
    }

    /// _Cnd_signal: wake one sleeper.
    pub fn cnd_signal(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_signal_typed(context.state, context.memory, cnd)
    }

    /// _Cnd_broadcast: wake every sleeper.
    pub fn cnd_broadcast(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_broadcast_typed(context.state, context.memory, cnd)
    }

    /// _Cnd_register_at_thread_exit: record the exit-notification triple.
    pub fn cnd_register_at_thread_exit(
        context: &mut ServiceContext<'_>,
        cnd: u64,
        mtx: u64,
        res: u64,
    ) -> Outcome<u64> {
        super::msvc_xnotify::cnd_register_at_thread_exit_typed(
            context.state,
            context.teb,
            cnd,
            mtx,
            res,
        )
    }

    /// _Cnd_unregister_at_thread_exit: drop the registrations for the mutex.
    pub fn cnd_unregister_at_thread_exit(
        context: &mut ServiceContext<'_>,
        mtx: u64,
    ) -> Outcome<u64> {
        super::msvc_xnotify::cnd_unregister_at_thread_exit_typed(context.state, mtx)
    }

    /// _Cnd_do_broadcast_at_thread_exit: drain the calling thread's registrations.
    pub fn cnd_do_broadcast_at_thread_exit(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xnotify::cnd_do_broadcast_at_thread_exit_typed(
            context.state,
            context.memory,
            context.teb,
        )
    }

    /// __std_smf_hypot3: the three-argument double-precision norm.
    pub fn std_smf_hypot3(
        context: &mut ServiceContext<'_>,
        x: Float64,
        y: Float64,
        z: Float64,
    ) -> Outcome<Float64> {
        super::crt_math::hypot3(context, x, y, z)
    }

    /// __std_smf_hypot3f: the three-argument single-precision norm.
    pub fn std_smf_hypot3f(
        context: &mut ServiceContext<'_>,
        x: Float32,
        y: Float32,
        z: Float32,
    ) -> Outcome<Float32> {
        super::crt_math::hypot3f(context, x, y, z)
    }
    /// operator<< for a boolean value.
    pub fn ostream_insert_bool(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_bool_typed(context.memory, ostream, value)
    }

    /// operator<< for a signed 16-bit value.
    pub fn ostream_insert_i16(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_i16_typed(context.memory, ostream, value)
    }

    /// operator<< for a unsigned 16-bit value.
    pub fn ostream_insert_u16(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_u16_typed(context.memory, ostream, value)
    }

    /// operator<< for a signed 32-bit value.
    pub fn ostream_insert_i32(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_i32_typed(context.memory, ostream, value)
    }

    /// operator<< for a unsigned 32-bit value.
    pub fn ostream_insert_u32(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_u32_typed(context.memory, ostream, value)
    }

    /// operator<< for a signed 64-bit value.
    pub fn ostream_insert_i64(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_i64_typed(context.memory, ostream, value)
    }

    /// operator<< for a unsigned 64-bit value.
    pub fn ostream_insert_u64(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_u64_typed(context.memory, ostream, value)
    }

    /// operator<< for a single-precision floating-point value.
    pub fn ostream_insert_float(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: Float32,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_float_typed(
            context.memory,
            ostream,
            f32::from_bits(value.0),
        )
    }

    /// operator<< for a double-precision floating-point value.
    pub fn ostream_insert_double(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: Float64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_double_typed(
            context.memory,
            ostream,
            f64::from_bits(value.0),
        )
    }

    /// operator<< for a pointer value.
    pub fn ostream_insert_ptr(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_ptr_typed(context.memory, ostream, value)
    }

    /// _Init_cnt data provider: the initialization count cell.
    pub fn init_cnt_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_stl::init_cnt_data(state, memory)
    }

    /// cout data provider: the standard output stream object cell.
    pub fn cout_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_stl::cout_data(state, memory)
    }

    /// clog data provider: the standard log stream object cell.
    pub fn clog_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_stl::clog_data(state, memory)
    }

    /// _Init_cnt_func: the initialization count cell's address.
    pub fn init_cnt_func(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_stl::init_cnt_func_typed(context.state, context.memory)
    }

    /// Init constructor, static form: increment the initialization count.
    pub fn init_static_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_stl::init_static_ctor_typed(context.state, context.memory, object)
    }

    /// Init constructor, public form: increment, answering the object.
    pub fn init_public_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_stl::init_public_ctor_typed(context.state, context.memory, object)
    }

    /// Init destructor, both forms: decrement, flushing the standards at zero.
    pub fn init_dtor(context: &mut ServiceContext<'_>, _object: u64) -> Outcome<u64> {
        super::msvc_stl::init_dtor_typed(context.state, context.memory)
    }

    /// _Mtx_init_in_situ: initialize the caller-owned storage.
    pub fn mtx_init_in_situ(context: &mut ServiceContext<'_>, mtx: u64, kind: u32) -> Outcome<u64> {
        super::msvc_mutex::mtx_init_in_situ_typed(context.memory, mtx, kind)
    }

    /// _Mtx_destroy_in_situ: release semantics — destruction is a no-op.
    pub fn mtx_destroy_in_situ(_context: &mut ServiceContext<'_>, _mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_destroy_in_situ_typed()
    }

    /// _Mtx_init: allocate and initialize the object.
    pub fn mtx_init(context: &mut ServiceContext<'_>, out: u64, kind: u32) -> Outcome<u64> {
        super::msvc_mutex::mtx_init_typed(context.memory, out, kind)
    }

    /// _Mtx_destroy: release the object.
    pub fn mtx_destroy(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_destroy_typed(context.memory, mtx)
    }

    /// _Mtx_lock: exclusive admission, parking when contended.
    pub fn mtx_lock(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_lock_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_trylock: admission without parking.
    pub fn mtx_trylock(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_trylock_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_timedlock: admission with the caller's deadline.
    pub fn mtx_timedlock(context: &mut ServiceContext<'_>, mtx: u64, target: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_timedlock_typed(
            context.state,
            context.memory,
            context.teb,
            mtx,
            target,
        )
    }

    /// _Mtx_unlock: release one recursion level.
    pub fn mtx_unlock(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_unlock_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_current_owns: the documented ownership query.
    pub fn mtx_current_owns(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_current_owns_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_getconcrtcs: the critical-section storage address inside the object.
    pub fn mtx_getconcrtcs(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_getconcrtcs_typed(context.memory, mtx)
    }

    /// WerRegisterFile: bounded fail-safe success; no host WER integration
    /// exists, so registration is accepted and forgotten exactly as the
    /// handwritten service documented.
    pub fn wer_register_file(
        _context: &mut ServiceContext<'_>,
        _file: u64,
        _kind: u32,
        _flags: u32,
    ) -> Outcome<i32> {
        Ok(0)
    }

    /// InitializeConditionVariable: zero the caller's cell.
    pub fn initialize_condition_variable(
        context: &mut ServiceContext<'_>,
        variable: u64,
    ) -> Outcome<()> {
        super::synch::initialize_condition_variable(context.memory, variable)
    }

    /// WakeConditionVariable: wake one sleeper parked on the variable.
    pub fn wake_condition_variable(context: &mut ServiceContext<'_>, variable: u64) -> Outcome<()> {
        super::synch::wake_condition_variable(context.state, context.memory, variable, false)
    }

    /// WakeAllConditionVariable: wake every sleeper parked on the variable.
    pub fn wake_all_condition_variable(
        context: &mut ServiceContext<'_>,
        variable: u64,
    ) -> Outcome<()> {
        super::synch::wake_condition_variable(context.state, context.memory, variable, true)
    }

    /// SleepConditionVariableCS: sleep on the variable, releasing one entry
    /// of the caller's critical section.
    pub fn sleep_condition_variable_cs(
        context: &mut ServiceContext<'_>,
        variable: u64,
        section: u64,
        timeout: u32,
    ) -> Outcome<u32> {
        super::synch::sleep_condition_variable_cs(
            context.state,
            context.memory,
            context.teb,
            variable,
            section,
            timeout,
        )
        .map(|result| result as u32)
    }

    /// SleepConditionVariableSRW: sleep on the variable, releasing the
    /// caller's SRW entry in the mode the flags carry.
    pub fn sleep_condition_variable_srw(
        context: &mut ServiceContext<'_>,
        variable: u64,
        lock: u64,
        timeout: u32,
        flags: u32,
    ) -> Outcome<u32> {
        super::synch::sleep_condition_variable_srw(
            context.state,
            context.memory,
            context.teb,
            variable,
            lock,
            timeout,
            flags,
        )
        .map(|result| result as u32)
    }

    /// istream extraction operator, Ptr output form.
    pub fn istream_extract_ptr_fp(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_float_ptr::extract_ptr_typed(
            context.state,
            context.memory,
            istream,
            out,
        )
    }

    /// istream extraction operator, F32 output form.
    pub fn istream_extract_f32_fp(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_float_ptr::extract_f32_typed(
            context.state,
            context.memory,
            istream,
            out,
        )
    }

    /// istream extraction operator, F64 output form.
    pub fn istream_extract_f64_fp(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_float_ptr::extract_f64_typed(
            context.state,
            context.memory,
            istream,
            out,
        )
    }

    /// _Getctype: the documented ctype structure with a classic table.
    pub fn ctype_getctype(context: &mut ServiceContext<'_>, result: u64) -> Outcome<u64> {
        super::msvc_ctype::getctype_typed(context.state, context.memory, result)
    }

    /// _Tolower ASCII case conversion.
    pub fn ctype_tolower(context: &mut ServiceContext<'_>, c: u64, locale: u64) -> Outcome<u64> {
        super::msvc_ctype::tolower_typed(context.state, context.memory, c, locale)
    }

    /// _Toupper ASCII case conversion.
    pub fn ctype_toupper(context: &mut ServiceContext<'_>, c: u64, locale: u64) -> Outcome<u64> {
        super::msvc_ctype::toupper_typed(context.state, context.memory, c, locale)
    }

    /// _get_stream_buffer_pointers: the standard-stream field triple.
    pub fn get_stream_buffer_pointers(
        context: &mut ServiceContext<'_>,
        file: u64,
        out_a: u64,
        out_b: u64,
        out_c: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::get_stream_buffer_pointers_typed(
            context.state,
            context.memory,
            context.teb,
            file,
            out_a,
            out_b,
            out_c,
        )
    }

    /// istream extraction operator, I16 output form.
    pub fn istream_extract_i16(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_i16_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, I32 output form.
    pub fn istream_extract_i32(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_i32_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, I64 output form.
    pub fn istream_extract_i64(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_i64_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, U16 output form.
    pub fn istream_extract_u16(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_u16_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, U32 output form.
    pub fn istream_extract_u32(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_u32_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, U64 output form.
    pub fn istream_extract_u64(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_u64_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, bool output form.
    pub fn istream_extract_bool(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_bool_typed(context.state, context.memory, istream, out)
    }

    /// ios_base::flags replacement.
    pub fn ios_flags(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_flags_typed(context.state, context.memory, object, new)
    }

    /// ios_base::setf, two-argument form.
    pub fn ios_setf(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_setf_typed(context.state, context.memory, object, new)
    }

    /// ios_base::setf, three-argument masked form.
    pub fn ios_setf_masked(
        context: &mut ServiceContext<'_>,
        object: u64,
        new: u64,
        mask: u64,
    ) -> Outcome<u64> {
        super::msvc_basic_ios::ios_setf_masked_typed(
            context.state,
            context.memory,
            object,
            new,
            mask,
        )
    }

    /// ios_base::unsetf mask clearing.
    pub fn ios_unsetf(context: &mut ServiceContext<'_>, object: u64, mask: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_unsetf_typed(context.state, context.memory, object, mask)
    }

    /// ios_base::precision replacement.
    pub fn ios_precision(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_precision_typed(context.state, context.memory, object, new)
    }

    /// ios_base::width replacement.
    pub fn ios_width(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_width_typed(context.state, context.memory, object, new)
    }

    /// basic_ios::fill replacement.
    pub fn ios_fill(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_fill_typed(context.state, context.memory, object, new)
    }

    /// ios_base::xalloc sparse-index allocation.
    pub fn ios_xalloc(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_ios_storage::xalloc_typed(context.state, context.memory)
    }

    /// ios_base::_Findarr sparse-array node resolution.
    pub fn ios_findarr(context: &mut ServiceContext<'_>, ios: u64, index: u64) -> Outcome<u64> {
        super::msvc_ios_storage::findarr_typed(context.state, context.memory, ios, index)
    }

    /// ios_base::iword integer-slot reference.
    pub fn ios_iword(context: &mut ServiceContext<'_>, ios: u64, index: u64) -> Outcome<u64> {
        super::msvc_ios_storage::iword_typed(context.state, context.memory, ios, index)
    }

    /// ios_base::pword pointer-slot reference.
    pub fn ios_pword(context: &mut ServiceContext<'_>, ios: u64, index: u64) -> Outcome<u64> {
        super::msvc_ios_storage::pword_typed(context.state, context.memory, ios, index)
    }

    /// The ios_base::_Index data provider.
    pub fn ios_index_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_ios_storage::index_data(state, memory)
    }

    /// _Xtime_get_ticks: the current time in documented tick units.
    pub fn xtime_get_ticks(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xtime::xtime_get_ticks_typed(context.state)
    }

    /// _Xtime_diff_to_millis: milliseconds from now to the target timespec.
    pub fn xtime_diff_to_millis(context: &mut ServiceContext<'_>, target: u64) -> Outcome<u64> {
        super::msvc_xtime::xtime_diff_to_millis_typed(context.state, context.memory, target)
    }

    /// _Xtime_diff_to_millis2: milliseconds between two caller-supplied timespecs.
    pub fn xtime_diff_to_millis2(
        context: &mut ServiceContext<'_>,
        target: u64,
        now: u64,
    ) -> Outcome<u64> {
        super::msvc_xtime::xtime_diff_to_millis2_typed(context.memory, target, now)
    }

    /// xtime_get: write the current timespec, honoring the TIME_UTC contract.
    pub fn xtime_get(context: &mut ServiceContext<'_>, out: u64, base: u32) -> Outcome<u64> {
        super::msvc_xtime::xtime_get_typed(context.state, context.memory, out, base)
    }

    /// _Query_perf_counter: the current performance-counter value.
    pub fn query_perf_counter(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xtime::query_perf_counter_typed(context.state)
    }

    /// _Query_perf_frequency: the documented performance-counter frequency.
    pub fn query_perf_frequency(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xtime::query_perf_frequency_typed()
    }

    /// _Mtxinit: initialize the guest-owned critical-section storage.
    pub fn mtx_legacy_init(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_init_typed(context.state, context.memory, object)
    }

    /// _Mtxdst: delete the guest-owned critical-section storage.
    pub fn mtx_dst(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_dst_typed(context.state, object)
    }

    /// _Mtxlock: enter the section, parking through the cooperative machinery
    /// when it is contended.
    pub fn mtx_legacy_lock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_lock_typed(context.state, context.memory, context.teb, object)
    }

    /// _Mtxunlock: leave the section.
    pub fn mtx_legacy_unlock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_unlock_typed(context.state, context.memory, context.teb, object)
    }

    /// _lock_locales: the shared CRT locale lock.
    pub fn lock_locales(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_lockit::lock_locales_typed(context.state, context.memory, context.teb)
    }

    /// _unlock_locales: release the shared CRT locale lock.
    pub fn unlock_locales(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_lockit::unlock_locales_typed(context.state, context.memory, context.teb)
    }

    /// ??0_Lockit@std@@QEAA@XZ: the default guard constructor.
    pub fn lockit_ctor_default(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::lockit_ctor_default_typed(
            context.state,
            context.memory,
            context.teb,
            object,
        )
    }

    /// ??0_Lockit@std@@QEAA@H@Z: the kind constructor.
    pub fn lockit_ctor_kind(
        context: &mut ServiceContext<'_>,
        object: u64,
        kind: u32,
    ) -> Outcome<u64> {
        super::msvc_lockit::lockit_ctor_kind_typed(
            context.state,
            context.memory,
            context.teb,
            object,
            kind,
        )
    }

    /// ??1_Lockit@std@@QEAA@XZ: the guard destructor.
    pub fn lockit_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::lockit_dtor_typed(context.state, context.memory, context.teb, object)
    }

    /// ?_Lockit_ctor@_Lockit@std@@SAXH@Z: the legacy static lock by kind.
    pub fn lockit_legacy_ctor_kind(context: &mut ServiceContext<'_>, kind: u32) -> Outcome<u64> {
        super::msvc_lockit::lockit_legacy_ctor_kind_typed(
            context.state,
            context.memory,
            context.teb,
            kind,
        )
    }

    /// ?_Lockit_dtor@_Lockit@std@@SAXH@Z: the legacy static unlock by kind.
    pub fn lockit_legacy_dtor_kind(context: &mut ServiceContext<'_>, kind: u32) -> Outcome<u64> {
        super::msvc_lockit::lockit_legacy_dtor_kind_typed(
            context.state,
            context.memory,
            context.teb,
            kind,
        )
    }

    /// ?_Lockit_ctor@_Lockit@std@@SAXPEAV12@@Z: the object form, slot zero.
    pub fn lockit_static_ctor_object(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_lockit::lockit_static_ctor_object_typed(
            context.state,
            context.memory,
            context.teb,
        )
    }

    /// ?_Lockit_ctor@_Lockit@std@@SAXPEAV12@H@Z: the object-and-kind form.
    pub fn lockit_static_ctor_object_kind(
        context: &mut ServiceContext<'_>,
        object: u64,
        kind: u32,
    ) -> Outcome<u64> {
        super::msvc_lockit::lockit_static_ctor_object_kind_typed(
            context.state,
            context.memory,
            context.teb,
            object,
            kind,
        )
    }

    /// ?_Lockit_dtor@_Lockit@std@@SAXPEAV12@@Z: the object form destructor.
    pub fn lockit_static_dtor_object(
        context: &mut ServiceContext<'_>,
        object: u64,
    ) -> Outcome<u64> {
        super::msvc_lockit::lockit_static_dtor_object_typed(
            context.state,
            context.memory,
            context.teb,
            object,
        )
    }

    /// ??0_Locinfo@std@@QEAA@HPEBD@Z: the locale object constructor.
    pub fn locinfo_ctor(
        context: &mut ServiceContext<'_>,
        this: u64,
        category: u32,
        name: u64,
    ) -> Outcome<u64> {
        super::msvc_lockit::locinfo_ctor_typed(context.memory, this, category, name)
    }

    /// ??1_Locinfo@std@@QEAA@XZ: the locale object destructor.
    pub fn locinfo_dtor(context: &mut ServiceContext<'_>, this: u64) -> Outcome<u64> {
        super::msvc_lockit::locinfo_dtor_typed(context.memory, this)
    }

    /// codecvt id provider: the lazy zero-initialized cell for one specialization.
    fn codecvt_id_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        index: usize,
    ) -> Result<u64, MemoryError> {
        let mut slots = state.codecvt_ids.lock().expect("codecvt id slots");
        if let Some(existing) = slots[index] {
            return Ok(existing);
        }
        let value = memory.map_heap_allocation(crate::memory::PROCESS_HEAP, 8)?;
        memory.write_u64(value, 0)?;
        slots[index] = Some(value);
        Ok(value)
    }

    /// The signed-char codecvt locale::id cell.
    pub fn codecvt_id_schar_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 0)
    }

    /// The signed-char char16 codecvt locale::id cell.
    pub fn codecvt_id_schar16_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 1)
    }

    /// The unsigned-char codecvt locale::id cell.
    pub fn codecvt_id_uchar_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 2)
    }

    /// The unsigned-char char16 codecvt locale::id cell.
    pub fn codecvt_id_uchar16_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 3)
    }

    /// CreateFileW opens or creates the wide path through the shared core.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_file_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        access: u32,
        share: u32,
        security: u64,
        disposition: u32,
        flags: u32,
        template: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_file_typed(
            context.state,
            teb,
            context.memory,
            path,
            access,
            share,
            security,
            disposition,
            flags,
            template,
            false,
        )
    }

    /// CreateFileA opens or creates the narrow path through the shared core.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_file_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        access: u32,
        share: u32,
        security: u64,
        disposition: u32,
        flags: u32,
        template: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_file_typed(
            context.state,
            teb,
            context.memory,
            path,
            access,
            share,
            security,
            disposition,
            flags,
            template,
            true,
        )
    }

    /// RegOpenKeyW answers the legacy wide open of the registry hive.
    pub fn reg_open_key_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            0,
            0,
            output,
            true,
            true,
        )
    }

    /// RegOpenKeyA answers the legacy narrow open of the registry hive.
    pub fn reg_open_key_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            0,
            0,
            output,
            true,
            false,
        )
    }

    /// RegOpenKeyExW answers the wide open of the registry hive.
    pub fn reg_open_key_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        sam: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            sam,
            output,
            false,
            true,
        )
    }

    /// RegOpenKeyExA answers the narrow open of the registry hive.
    pub fn reg_open_key_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        sam: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            sam,
            output,
            false,
            false,
        )
    }

    /// RegCreateKeyExW creates the missing keys of the wide path.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_create_key_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        class: u64,
        options: u64,
        access: u64,
        security: u64,
        output: u64,
        disposition: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = class;
        super::registry::reg_create_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            options,
            access,
            security,
            output,
            disposition,
            true,
        )
    }

    /// RegCreateKeyExA creates the missing keys of the narrow path.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_create_key_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        class: u64,
        options: u64,
        access: u64,
        security: u64,
        output: u64,
        disposition: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = class;
        super::registry::reg_create_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            options,
            access,
            security,
            output,
            disposition,
            false,
        )
    }

    /// RegSetValueExW stores one wide-named value of the documented type.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_set_value_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        value_type: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_set_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            value_type,
            data,
            size,
            true,
        )
    }

    /// RegSetValueExA stores one narrow-named value of the documented type.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_set_value_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        value_type: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_set_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            value_type,
            data,
            size,
            false,
        )
    }

    /// RegSetKeyValueW writes a value in an existing subkey.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_set_key_value_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        name: u64,
        value_type: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_set_key_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            name,
            value_type,
            data,
            size,
            true,
        )
    }

    /// RegSetKeyValueA writes a narrow value in an existing subkey.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_set_key_value_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        name: u64,
        value_type: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_set_key_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            name,
            value_type,
            data,
            size,
            false,
        )
    }

    /// RegQueryValueExW answers the type, size and data of the wide value.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_query_value_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_query_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            type_out,
            data,
            size,
            true,
        )
    }

    /// RegQueryValueExA answers the type, size and data of the narrow value.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_query_value_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_query_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            type_out,
            data,
            size,
            false,
        )
    }

    /// RegEnumKeyExW enumerates one direct subkey of an open key.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_enum_key_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        index: u32,
        name: u64,
        name_size: u64,
        reserved: u64,
        class: u64,
        class_size: u64,
        last_write: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_enum_key_typed(
            context.state,
            teb,
            context.memory,
            key,
            index,
            name,
            name_size,
            reserved,
            class,
            class_size,
            last_write,
            true,
        )
    }

    /// RegEnumKeyExA enumerates one direct subkey through the narrow form.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_enum_key_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        index: u32,
        name: u64,
        name_size: u64,
        reserved: u64,
        class: u64,
        class_size: u64,
        last_write: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_enum_key_typed(
            context.state,
            teb,
            context.memory,
            key,
            index,
            name,
            name_size,
            reserved,
            class,
            class_size,
            last_write,
            false,
        )
    }

    /// RegEnumValueW enumerates one value name, type and data.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_enum_value_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        index: u32,
        name: u64,
        name_size: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_enum_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            index,
            name,
            name_size,
            reserved,
            type_out,
            data,
            size,
            true,
        )
    }

    /// RegEnumValueA enumerates one value through the narrow form.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_enum_value_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        index: u32,
        name: u64,
        name_size: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_enum_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            index,
            name,
            name_size,
            reserved,
            type_out,
            data,
            size,
            false,
        )
    }

    /// RegQueryInfoKeyW answers counts and longest lengths for a key.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_query_info_key_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        class: u64,
        class_size: u64,
        reserved: u64,
        subkeys: u64,
        max_subkey: u64,
        max_class: u64,
        values: u64,
        max_value_name: u64,
        max_value_len: u64,
        security: u64,
        last_write: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_query_info_typed(
            context.state,
            teb,
            context.memory,
            key,
            class,
            class_size,
            reserved,
            subkeys,
            max_subkey,
            max_class,
            values,
            max_value_name,
            max_value_len,
            security,
            last_write,
            true,
        )
    }

    /// RegQueryInfoKeyA answers counts and longest lengths through the narrow form.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_query_info_key_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        class: u64,
        class_size: u64,
        reserved: u64,
        subkeys: u64,
        max_subkey: u64,
        max_class: u64,
        values: u64,
        max_value_name: u64,
        max_value_len: u64,
        security: u64,
        last_write: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_query_info_typed(
            context.state,
            teb,
            context.memory,
            key,
            class,
            class_size,
            reserved,
            subkeys,
            max_subkey,
            max_class,
            values,
            max_value_name,
            max_value_len,
            security,
            last_write,
            false,
        )
    }

    /// RegGetValueW applies the documented type filter and expansion options.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_get_value_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        value: u64,
        flags: u32,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_get_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            value,
            u64::from(flags),
            type_out,
            data,
            size,
            true,
        )
    }

    /// RegGetValueA applies the documented type filter through the narrow form.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_get_value_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        value: u64,
        flags: u32,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_get_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            value,
            u64::from(flags),
            type_out,
            data,
            size,
            false,
        )
    }

    /// RegDeleteValueW removes one wide-named value.
    pub fn reg_delete_value_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_value_typed(context.state, teb, context.memory, key, name, true)
    }

    /// RegDeleteValueA removes one narrow-named value.
    pub fn reg_delete_value_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_value_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            false,
        )
    }

    /// RegDeleteKeyW removes one wide-named key without subkeys.
    pub fn reg_delete_key_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_key_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            0,
            0,
            true,
        )
    }

    /// RegDeleteKeyA removes one narrow-named key without subkeys.
    pub fn reg_delete_key_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_key_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            0,
            0,
            false,
        )
    }

    /// RegDeleteKeyExW removes one wide-named key and validates its view.
    pub fn reg_delete_key_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        sam: u32,
        reserved: u32,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_key_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            sam,
            reserved,
            true,
        )
    }

    /// RegDeleteKeyExA removes one narrow-named key and validates its view.
    pub fn reg_delete_key_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        sam: u32,
        reserved: u32,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_key_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            sam,
            reserved,
            false,
        )
    }

    /// RegDeleteTreeW removes a subkey and everything under it.
    pub fn reg_delete_tree_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_tree_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            true,
        )
    }

    /// RegDeleteTreeA removes a narrow-named subkey and everything under it.
    pub fn reg_delete_tree_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_delete_tree_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            false,
        )
    }

    /// RegFlushKey answers the error directly as its return value.
    pub fn reg_flush_key(context: &mut ServiceContext<'_>, key: u64) -> Outcome<u64> {
        Ok(super::registry::reg_flush_typed(context.state, key))
    }

    /// RegCloseKey releases the handle and answers the error directly.
    pub fn reg_close_key(context: &mut ServiceContext<'_>, key: u64) -> Outcome<u64> {
        Ok(super::registry::reg_close_typed(context.state, key))
    }

    /// SubmitFixtureTask: queue the squaring fixture task.
    pub fn submit_fixture_task(
        context: &mut ServiceContext<'_>,
        input: u64,
        deadline_ms: u64,
    ) -> Outcome<u64> {
        super::task_fixture::submit_fixture_task(context.state, context.teb, input, deadline_ms)
    }

    /// CancelFixtureTask: cancel the fixture task.
    pub fn cancel_fixture_task(context: &mut ServiceContext<'_>, id: u64) -> Outcome<u64> {
        super::task_fixture::cancel_fixture_task(context.state, id)
    }

    /// DispatchFixtureWork: run the due fixture work items.
    pub fn dispatch_fixture_work(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::task_fixture::dispatch_fixture_work(context.state)
    }

    /// DispatchFixtureBackground: start the due fixture background items.
    pub fn dispatch_fixture_background(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::task_fixture::dispatch_fixture_background(context.state, context.teb)
    }

    /// DispatchFixtureCompletion: deliver one fixture completion record.
    pub fn dispatch_fixture_completion(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        super::task_fixture::dispatch_fixture_completion(
            context.state,
            context.memory,
            context.teb,
            output,
        )
    }

    /// ReadFile transfers bytes from the file or pipe at its position.
    pub fn read_file(
        context: &mut ServiceContext<'_>,
        file: u64,
        buffer: u64,
        count: u32,
        transferred: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::read_write_file_typed(
            context.state,
            teb,
            context.memory,
            file,
            buffer,
            count,
            transferred,
            overlapped,
            false,
        )
    }

    /// WriteFile transfers bytes into the file or pipe at its position.
    pub fn write_file(
        context: &mut ServiceContext<'_>,
        file: u64,
        buffer: u64,
        count: u32,
        transferred: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::read_write_file_typed(
            context.state,
            teb,
            context.memory,
            file,
            buffer,
            count,
            transferred,
            overlapped,
            true,
        )
    }

    /// _fullpath resolves the narrow CRT form with the errno contract.
    pub fn crt_fullpath(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        input: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_fullpath_typed(context.state, teb, context.memory, buffer, input, size)
    }

    /// _findfirst64i32 opens the CRT search snapshot in the mingw layout.
    pub fn crt_findfirst(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_findfirst_typed(context.state, teb, context.memory, input, output)
    }

    /// _findnext64i32 answers the next entry of the CRT search snapshot.
    pub fn crt_findnext(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_findnext_typed(context.state, teb, context.memory, handle, output)
    }

    /// _findclose releases the CRT search snapshot.
    pub fn crt_findclose(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_findclose_typed(context.state, teb, context.memory, handle)
    }

    /// FindFirstVolumeW opens the volume enumeration in the wide width.
    pub fn find_first_volume_w(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_volume_typed(
            context.state,
            context.memory,
            teb,
            buffer,
            capacity,
            true,
        )
    }

    /// FindFirstVolumeA opens the volume enumeration in the narrow width.
    pub fn find_first_volume_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_volume_typed(
            context.state,
            context.memory,
            teb,
            buffer,
            capacity,
            false,
        )
    }

    /// FindNextVolume ends the one-volume enumeration.
    pub fn find_next_volume(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_next_volume_typed(context.state, teb, handle)
    }

    /// GetVolumeInformationW returns fixed volume facts in the wide width.
    #[allow(clippy::too_many_arguments)]
    pub fn get_volume_information_w(
        context: &mut ServiceContext<'_>,
        root: u64,
        label: u64,
        label_capacity: u64,
        serial_out: u64,
        component_out: u64,
        flags_out: u64,
        fs: u64,
        fs_capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_information_typed(
            context.state,
            context.memory,
            teb,
            root,
            label,
            label_capacity,
            serial_out,
            component_out,
            flags_out,
            fs,
            fs_capacity,
            true,
        )
    }

    /// GetVolumeInformationA returns fixed volume facts in the narrow width.
    #[allow(clippy::too_many_arguments)]
    pub fn get_volume_information_a(
        context: &mut ServiceContext<'_>,
        root: u64,
        label: u64,
        label_capacity: u64,
        serial_out: u64,
        component_out: u64,
        flags_out: u64,
        fs: u64,
        fs_capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_information_typed(
            context.state,
            context.memory,
            teb,
            root,
            label,
            label_capacity,
            serial_out,
            component_out,
            flags_out,
            fs,
            fs_capacity,
            false,
        )
    }

    /// GetVolumeNameForVolumeMountPointW translates the mount point in the wide width.
    pub fn get_volume_name_for_mount_point_w(
        context: &mut ServiceContext<'_>,
        point: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_name_for_mount_point_typed(
            context.state,
            context.memory,
            teb,
            point,
            out,
            capacity,
            true,
        )
    }

    /// GetVolumeNameForVolumeMountPointA translates the mount point in the narrow width.
    pub fn get_volume_name_for_mount_point_a(
        context: &mut ServiceContext<'_>,
        point: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_name_for_mount_point_typed(
            context.state,
            context.memory,
            teb,
            point,
            out,
            capacity,
            false,
        )
    }

    /// GetVolumePathNamesForVolumeNameW answers the one mounting in the wide width.
    pub fn get_volume_path_names_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_path_names_typed(
            context.state,
            context.memory,
            teb,
            name,
            out,
            capacity,
            true,
        )
    }

    /// GetVolumePathNamesForVolumeNameA answers the one mounting in the narrow width.
    pub fn get_volume_path_names_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_path_names_typed(
            context.state,
            context.memory,
            teb,
            name,
            out,
            capacity,
            false,
        )
    }

    /// GetDiskFreeSpaceA answers the volume budget in the narrow width.
    pub fn get_disk_free_space_a(
        context: &mut ServiceContext<'_>,
        root: u64,
        sectors_out: u64,
        bytes_out: u64,
        free_out: u64,
        total_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_disk_free_space_typed(
            context.state,
            context.memory,
            teb,
            root,
            sectors_out,
            bytes_out,
            free_out,
            total_out,
            true,
        )
    }

    /// GetDiskFreeSpaceW answers the volume budget in the wide width.
    pub fn get_disk_free_space_w(
        context: &mut ServiceContext<'_>,
        root: u64,
        sectors_out: u64,
        bytes_out: u64,
        free_out: u64,
        total_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_disk_free_space_typed(
            context.state,
            context.memory,
            teb,
            root,
            sectors_out,
            bytes_out,
            free_out,
            total_out,
            false,
        )
    }

    /// FindFirstFileW opens a search snapshot of the directory, wide form.
    pub fn find_first_file_w(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_file_typed(
            context.state,
            teb,
            context.memory,
            input,
            output,
            false,
        )
    }

    /// FindFirstFileA opens a search snapshot of the directory, narrow form.
    pub fn find_first_file_a(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_file_typed(context.state, teb, context.memory, input, output, true)
    }

    /// FindFirstFileExW opens a filtered search snapshot, wide form.
    pub fn find_first_file_ex_w(
        context: &mut ServiceContext<'_>,
        input: u64,
        level: u64,
        output: u64,
        search_op: u64,
        filter: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (filter, flags);
        super::files::find_first_file_ex_typed(
            context.state,
            teb,
            context.memory,
            input,
            level,
            output,
            search_op,
            false,
        )
    }

    /// FindFirstFileExA opens a filtered search snapshot, narrow form.
    pub fn find_first_file_ex_a(
        context: &mut ServiceContext<'_>,
        input: u64,
        level: u64,
        output: u64,
        search_op: u64,
        filter: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (filter, flags);
        super::files::find_first_file_ex_typed(
            context.state,
            teb,
            context.memory,
            input,
            level,
            output,
            search_op,
            true,
        )
    }

    /// FindNextFileW answers the next entry of the snapshot, wide form.
    pub fn find_next_file_w(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_next_file_typed(
            context.state,
            teb,
            context.memory,
            handle,
            output,
            false,
        )
    }

    /// FindNextFileA answers the next entry of the snapshot, narrow form.
    pub fn find_next_file_a(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_next_file_typed(context.state, teb, context.memory, handle, output, true)
    }

    /// CreateHardLinkW links the name to the file the target names, wide form.
    pub fn create_hard_link_w(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_hard_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            security,
            false,
        )
    }

    /// CreateHardLinkA links the name to the file the target names, narrow form.
    pub fn create_hard_link_a(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_hard_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            security,
            true,
        )
    }

    /// CreateSymbolicLinkW stores the target text as the link's reparse point, wide form.
    pub fn create_symbolic_link_w(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_symbolic_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            flags,
            false,
        )
    }

    /// CreateSymbolicLinkA stores the target text as the link's reparse point, narrow form.
    pub fn create_symbolic_link_a(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_symbolic_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            flags,
            true,
        )
    }

    /// GetFileInformationByHandle fills the fixed information layout of an open file.
    pub fn get_file_information_by_handle(
        context: &mut ServiceContext<'_>,
        handle: u64,
        out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_information_by_handle_typed(
            context.state,
            teb,
            context.memory,
            handle,
            out,
        )
    }

    /// GetCompressedFileSizeA answers the size since nothing is compressed.
    pub fn get_compressed_file_size_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        high_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_compressed_file_size_a_typed(
            context.state,
            teb,
            context.memory,
            name,
            high_out,
        )
    }

    /// GetFullPathNameW resolves the name against the synthetic drive in the wide width.
    pub fn get_full_path_name_w(
        context: &mut ServiceContext<'_>,
        input: u64,
        size: u64,
        buffer: u64,
        file_part: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = file_part;
        super::files::get_full_path_name_typed(
            context.state,
            teb,
            context.memory,
            input,
            size,
            buffer,
            false,
        )
    }

    /// GetFullPathNameA resolves the name against the synthetic drive in the narrow width.
    pub fn get_full_path_name_a(
        context: &mut ServiceContext<'_>,
        input: u64,
        size: u64,
        buffer: u64,
        file_part: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = file_part;
        super::files::get_full_path_name_typed(
            context.state,
            teb,
            context.memory,
            input,
            size,
            buffer,
            true,
        )
    }

    /// _Thrd_start: launch the guest thread with the documented handoff.
    pub fn thrd_start(
        context: &mut ServiceContext<'_>,
        out: u64,
        function: u64,
        argument: u64,
    ) -> Outcome<u64> {
        super::msvc_thread::thrd_start_typed(
            context.state,
            context.memory,
            context.teb,
            out,
            function,
            argument,
        )
    }

    /// _Thrd_join: wait for the thread and collect its exit code.
    pub fn thrd_join(context: &mut ServiceContext<'_>, descriptor: u64, out: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_join_typed(
            context.state,
            context.memory,
            context.teb,
            descriptor,
            out,
        )
    }

    /// _Thrd_detach: close the waitable handle without joining.
    pub fn thrd_detach(context: &mut ServiceContext<'_>, descriptor: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_detach_typed(context.state, context.memory, descriptor)
    }

    /// _Thrd_exit: record the exit code and unwind the guest thread.
    pub fn thrd_exit(context: &mut ServiceContext<'_>, code: u32) -> Outcome<u64> {
        super::msvc_thread::thrd_exit_typed(context.state, context.teb, code)
    }

    /// _Thrd_equal: the documented thread-identity comparison.
    pub fn thrd_equal(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_equal_typed(context.memory, left, right)
    }

    /// _Thrd_current: write the calling thread's descriptor.
    pub fn thrd_current(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_current_typed(context.state, context.memory, context.teb, out)
    }

    /// _Thrd_id: the calling thread's identifier.
    pub fn thrd_id(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_id_typed(context.state, context.teb)
    }

    /// _Thrd_yield: offer the turn when another thread is ready.
    pub fn thrd_yield(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_yield_typed(context.state, context.teb)
    }

    /// _Thrd_sleep: park the calling thread for the requested duration.
    pub fn thrd_sleep(context: &mut ServiceContext<'_>, duration: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_sleep_typed(context.state, context.memory, context.teb, duration)
    }

    /// _Thrd_abort: terminate the process with the documented abort status.
    pub fn thrd_abort(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_abort_typed(context.state)
    }

    /// _Thrd_hardware_concurrency: the documented processor-count answer.
    pub fn thrd_hardware_concurrency(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_hardware_concurrency_typed(context.state)
    }

    /// `_cwait`: collect a `_P_NOWAIT` child exactly once, CRT argument order
    /// (status pointer first, handle second).
    pub fn cwait(
        context: &mut ServiceContext<'_>,
        status: u64,
        handle: u64,
        _action: u32,
    ) -> Outcome<u64> {
        super::crt::cwait_collect(context.state, context.memory, context.teb, status, handle)
    }

    /// `waitpid`: the POSIX-order spelling of the same collection, handle
    /// first, as the legacy CRT exposes it.
    pub fn waitpid(
        context: &mut ServiceContext<'_>,
        handle: u64,
        status: u64,
        _options: u32,
    ) -> Outcome<u64> {
        super::crt::cwait_collect(context.state, context.memory, context.teb, status, handle)
    }

    // The Itanium C++ ABI guard protocol lives in `services/cxx_abi.rs`.
    pub(crate) use super::cxx_abi::{cxx_guard_abort, cxx_guard_acquire, cxx_guard_release};

    /// GetDateFormatEx: the date in the caller's picture or the selected
    /// locale candidate, returning the required length in UTF-16 units. The
    /// calendar argument is reserved and must be null.
    #[allow(clippy::too_many_arguments)] // mirrors the seven-argument Win32 contract
    pub fn get_date_format_ex(
        context: &mut ServiceContext<'_>,
        locale: u64,
        flags: u32,
        time: u64,
        picture: u64,
        buffer: u64,
        capacity: u32,
        calendar: u64,
    ) -> Outcome<u32> {
        super::nls::handlers::date_format_ex(
            context,
            locale,
            flags,
            time,
            picture,
            buffer,
            capacity as i32,
            calendar,
        )
        .map(|count| count as u32)
    }

    /// GetTimeFormatEx: the time-of-day twin of the same contract.
    pub fn get_time_format_ex(
        context: &mut ServiceContext<'_>,
        locale: u64,
        flags: u32,
        time: u64,
        picture: u64,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u32> {
        super::nls::handlers::time_format_ex(
            context,
            locale,
            flags,
            time,
            picture,
            buffer,
            capacity as i32,
        )
        .map(|count| count as u32)
    }

    /// WaitOnAddress: TRUE once the address no longer holds the compared
    /// value; FALSE with the last error when the wait expires or never starts.
    pub fn wait_on_address(
        context: &mut ServiceContext<'_>,
        address: u64,
        compare: u64,
        size: u64,
        timeout: u32,
    ) -> Outcome<bool> {
        super::synch::wait_on_address(
            context.state,
            context.memory,
            context.teb,
            address,
            compare,
            size,
            timeout,
        )
    }

    /// WakeByAddressSingle: wake one wait parked on the address.
    pub fn wake_by_address_single(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
        super::synch::wake_by_address(context.state, address, false);
        Ok(())
    }

    /// `__std_atomic_wait_direct`: the Microsoft STL satellite forwards here.
    pub fn std_atomic_wait_direct(
        context: &mut ServiceContext<'_>,
        storage: u64,
        comparand: u64,
        size: u64,
        remaining_timeout: u32,
    ) -> Outcome<bool> {
        super::synch::std_atomic_wait_direct(
            context.state,
            context.memory,
            context.teb,
            storage,
            comparand,
            size,
            remaining_timeout,
        )
    }

    /// `__std_atomic_notify_one_direct`: wake one waiter, like
    /// `WakeByAddressSingle`.
    pub fn std_atomic_notify_one_direct(
        context: &mut ServiceContext<'_>,
        storage: u64,
    ) -> Outcome<()> {
        super::synch::std_atomic_notify_one_direct(context.state, storage);
        Ok(())
    }

    /// `__std_atomic_notify_all_direct`: wake every waiter, like
    /// `WakeByAddressAll`.
    pub fn std_atomic_notify_all_direct(
        context: &mut ServiceContext<'_>,
        storage: u64,
    ) -> Outcome<()> {
        super::synch::std_atomic_notify_all_direct(context.state, storage);
        Ok(())
    }

    /// `__std_execution_wait_on_uchar`: infinite one-byte wait with a
    /// by-value comparand.
    pub fn std_execution_wait_on_uchar(
        context: &mut ServiceContext<'_>,
        address: u64,
        compare: u32,
    ) -> Outcome<()> {
        super::synch::std_execution_wait_on_uchar(
            context.state,
            context.memory,
            context.teb,
            address,
            compare,
        )
    }

    /// `__std_execution_wake_by_address_all`: wake every waiter on the byte
    /// address.
    pub fn std_execution_wake_by_address_all(
        context: &mut ServiceContext<'_>,
        address: u64,
    ) -> Outcome<()> {
        super::synch::std_execution_wake_by_address_all(context.state, address);
        Ok(())
    }

    /// WakeByAddressAll: wake every wait parked on the address.
    pub fn wake_by_address_all(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
        super::synch::wake_by_address(context.state, address, true);
        Ok(())
    }

    /// `_spawnve`: run the program's own image synchronously as the child,
    /// narrow command line. Returns the child status or -1 with `errno`.
    pub fn spawnve(
        context: &mut ServiceContext<'_>,
        mode: i32,
        path: u64,
        argv: u64,
        envp: u64,
    ) -> Outcome<u64> {
        super::crt::spawnve(
            context.state,
            context.memory,
            context.teb,
            mode,
            path,
            argv,
            envp,
            false,
        )
    }

    /// `_wspawnve`: the wide-character spelling of the same contract.
    pub fn wspawnve(
        context: &mut ServiceContext<'_>,
        mode: i32,
        path: u64,
        argv: u64,
        envp: u64,
    ) -> Outcome<u64> {
        super::crt::spawnve(
            context.state,
            context.memory,
            context.teb,
            mode,
            path,
            argv,
            envp,
            true,
        )
    }

    /// LocaleNameToLCID: the locale identifier of the wide-string name, or the
    /// one modeled user-default locale when the name is null.
    pub fn locale_name_to_lcid(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: u32,
    ) -> Outcome<u32> {
        super::nls::handlers::nls_locale_name_to_lcid(context, name, flags)
    }

    /// GetUserDefaultGeoName: the two-letter geo name of the modeled region.
    pub fn get_user_default_geo_name(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        count: i32,
    ) -> Outcome<i32> {
        super::sysinfo::get_user_default_geo_name(context.memory, buffer, count)
    }

    // Data-export providers for the legacy CRT variables a msvcrt.dll-linked
    // image imports as data (#643). Each cell is the one the modern accessors
    // maintain, so the legacy data view and the function view cannot
    // disagree. `__initenv` shares the `_environ` cell: the environment never
    // changes here, which keeps the two identical, as they start on Windows.
    // `_timezone` stays zero with the documented UTC clock.
    fn crt_variable(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        variable: super::crt_arguments::Variable,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_arguments().address(memory, variable))
    }

    pub fn argc_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        crt_variable(state, memory, super::crt_arguments::Variable::Argc)
    }

    pub fn argv_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        crt_variable(state, memory, super::crt_arguments::Variable::Argv)
    }

    pub fn environ_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        crt_variable(state, memory, super::crt_arguments::Variable::Environ)
    }

    pub fn fmode_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_startup().file_mode_address(memory, 0))
    }

    pub fn commode_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_startup().file_mode_address(memory, 1))
    }

    pub fn timezone_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_startup().timezone_address(memory))
    }

    /// XAudio2Create: creates the engine a guest mixes through.
    pub fn xaudio2_create(
        context: &mut ServiceContext<'_>,
        ppv: u64,
        flags: u32,
        processor: u32,
    ) -> Outcome<i32> {
        let result =
            super::xaudio2::create_engine(context.state, context.memory, ppv, flags, processor, 0);
        Ok(result as i32)
    }

    /// XAudio2CreateWithVersionInfo: the same call with the version of the
    /// operating system the guest built for.
    pub fn xaudio2_create_with_version_info(
        context: &mut ServiceContext<'_>,
        ppv: u64,
        flags: u32,
        processor: u32,
        version: u32,
    ) -> Outcome<i32> {
        let result = super::xaudio2::create_engine(
            context.state,
            context.memory,
            ppv,
            flags,
            processor,
            version,
        );
        Ok(result as i32)
    }

    /// CreateAudioVolumeMeter: the export behind XAudio2CreateVolumeMeter.
    pub fn create_audio_volume_meter(context: &mut ServiceContext<'_>, apo: u64) -> Outcome<i32> {
        let result = super::xaudio2_effects::create_effect(
            context.state,
            context.memory,
            apo,
            xenora_xaudio2::EffectKind::VolumeMeter,
        );
        Ok(result as i32)
    }

    /// CreateAudioReverb: the export behind XAudio2CreateReverb.
    pub fn create_audio_reverb(context: &mut ServiceContext<'_>, apo: u64) -> Outcome<i32> {
        let result = super::xaudio2_effects::create_effect(
            context.state,
            context.memory,
            apo,
            xenora_xaudio2::EffectKind::Reverb,
        );
        Ok(result as i32)
    }

    /// CreateFX of xapofx1_5.dll: one XAPOFX effect by class identifier.
    pub fn xapofx_create_fx(
        context: &mut ServiceContext<'_>,
        clsid: u64,
        effect: u64,
        init_data: u64,
        init_data_byte_size: u32,
    ) -> Outcome<i32> {
        let result = super::xaudio2_effects::create_fx(
            context.state,
            context.memory,
            clsid,
            effect,
            init_data,
            init_data_byte_size,
        );
        Ok(result as i32)
    }

    /// X3DAudioInitialize of x3daudio1_7.dll.
    pub fn x3daudio_initialize(
        context: &mut ServiceContext<'_>,
        speaker_channel_mask: u32,
        speed_of_sound: Float32,
        instance: u64,
    ) -> Outcome<i32> {
        let result = super::x3daudio::initialize(
            context.state,
            context.memory,
            speaker_channel_mask,
            f32::from_bits(speed_of_sound.0),
            instance,
        );
        Ok(result as i32)
    }

    /// X3DAudioCalculate of x3daudio1_7.dll.
    pub fn x3daudio_calculate(
        context: &mut ServiceContext<'_>,
        instance: u64,
        listener: u64,
        emitter: u64,
        flags: u32,
        dsp_settings: u64,
    ) -> Outcome<()> {
        super::x3daudio::calculate_guest(
            context.state,
            context.memory,
            instance,
            listener,
            emitter,
            flags,
            dsp_settings,
        );
        Ok(())
    }

    pub fn set_process_priority_boost(
        context: &mut ServiceContext<'_>,
        process: u64,
        disable: bool,
    ) -> Outcome<bool> {
        if !context.state.is_current_process(context.teb, process) {
            return Ok(false);
        }
        context
            .state
            .priority_boost_disabled
            .store(disable, Ordering::SeqCst);
        Ok(true)
    }

    pub fn get_process_priority_boost(
        context: &mut ServiceContext<'_>,
        process: u64,
        disabled: OutPtr<4>,
    ) -> Outcome<bool> {
        if !context.state.is_current_process(context.teb, process) {
            return Ok(false);
        }
        let value = u32::from(context.state.priority_boost_disabled());
        if disabled.store(context.memory, value.to_le_bytes()).is_err() {
            return context.state.fail(context.teb, ERROR_NOACCESS, false);
        }
        Ok(true)
    }

    pub fn get_current_process(_: &mut ServiceContext<'_>) -> Outcome<u64> {
        Ok(CURRENT_PROCESS)
    }

    /// `FlushInstructionCache`. On the x86-64 hardware being emulated the
    /// instruction fetch is already coherent with data writes after the
    /// documented cross-modifying-code synchronization, and in Xenora every
    /// block selection revalidates the guest source bytes of both engines, so
    /// the synchronization this call represents is architecturally complete
    /// without further action. What remains is the contract: the process must
    /// be this one, and the range must wrap nothing.
    pub fn flush_instruction_cache(
        context: &mut ServiceContext<'_>,
        process: u64,
        base: u64,
        size: u64,
    ) -> Outcome<bool> {
        if !context.state.is_current_process(context.teb, process) {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        if size != 0 && base.checked_add(size).is_none() {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        Ok(true)
    }

    pub fn get_process_id(context: &mut ServiceContext<'_>, process: u64) -> Outcome<u32> {
        if context.state.is_current_process(context.teb, process) {
            return Ok(context.state.process_id);
        }
        let objects = context.state.objects.lock().expect("guest object state");
        match objects.handles.get(&process) {
            Some(GuestObject::ChildProcess(child)) => Ok(child.id),
            _ => Ok(0),
        }
    }

    pub fn get_current_thread(_: &mut ServiceContext<'_>) -> Outcome<u64> {
        Ok(CURRENT_THREAD)
    }

    pub fn get_current_process_id(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.process_id)
    }

    pub fn get_current_thread_id(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.thread_id_of(context.teb))
    }

    pub fn open_thread(
        context: &mut ServiceContext<'_>,
        access: u32,
        inherit: bool,
        id: u32,
    ) -> Outcome<u64> {
        let state = context.state;
        let worker = state.worker_object(id);
        let main = id == state.thread_id && state.main_thread_alive();
        if !main && worker.is_none() {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let supported = THREAD_SUPPORTED_RIGHTS
            | if worker.is_some() {
                threads::WORKER_RIGHTS
            } else {
                0
            };
        if inherit || access & !supported != 0 {
            return state.fail(context.teb, ERROR_NOT_SUPPORTED, 0);
        }
        let mut thread = state.objects.lock().expect("guest object state");
        let Some(handle) = thread.next_handle() else {
            return state.fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        let object = match worker {
            Some(state) => GuestObject::Waitable { state, access },
            None => GuestObject::Thread(access),
        };
        thread.insert_handle(handle, object);
        Ok(handle)
    }

    pub fn get_thread_priority(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<i32> {
        // Only the main thread has a priority; a worker must not change it.
        if handle == CURRENT_THREAD && context.state.current_worker(context.teb).is_some() {
            return context.state.fail(
                context.teb,
                ERROR_NOT_SUPPORTED,
                THREAD_PRIORITY_ERROR_RETURN as i32,
            );
        }
        let thread = context.state.objects.lock().expect("guest object state");
        if let Err(error) = thread.check_access(handle, THREAD_QUERY_RIGHTS) {
            return context
                .state
                .fail(context.teb, error, THREAD_PRIORITY_ERROR_RETURN as i32);
        }
        Ok(context.state.main_thread_priority.load(Ordering::Relaxed))
    }

    pub fn set_thread_priority(
        context: &mut ServiceContext<'_>,
        handle: u64,
        priority: i32,
    ) -> Outcome<bool> {
        // Only the main thread has a priority; a worker must not change it.
        if handle == CURRENT_THREAD && context.state.current_worker(context.teb).is_some() {
            return context.state.fail(context.teb, ERROR_NOT_SUPPORTED, false);
        }
        let state = context.state;
        let thread = state.objects.lock().expect("guest object state");
        if let Err(error) = thread.check_access(handle, THREAD_SET_RIGHTS) {
            return state.fail(context.teb, error, false);
        }
        if matches!(priority, 0x0001_0000 | 0x0002_0000) {
            return state.fail(context.teb, ERROR_NOT_SUPPORTED, false);
        }
        if !matches!(priority, -15 | -2..=2 | 15) {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        state
            .main_thread_priority
            .store(priority, Ordering::Relaxed);
        Ok(true)
    }

    /// `CreatePipe`. The security attributes are meaningless inside the
    /// guest — there is no other process to inherit to — and the size hint
    /// is a hint. Both ends answer together, or neither does.
    pub fn create_pipe(
        context: &mut ServiceContext<'_>,
        read_end: u64,
        write_end: u64,
        attributes: u64,
        size: u32,
    ) -> Outcome<bool> {
        let _ = size;
        if attributes != 0 {
            // The security attributes a pipe creator passes are almost always
            // the inheritance-only shape - busybox's popen machinery always
            // passes exactly that. The security descriptor is the only part
            // the synthetic machine cannot honor: access control does not
            // exist in a world of one machine. Inheritance itself needs no
            // modeling - handles are machine-wide here, so every child names
            // them either way.
            let descriptor_address = attributes
                .checked_add(8)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let descriptor = context
                .memory
                .read_u64(descriptor_address)
                .map_err(ExitReason::MemoryFault)?;
            if descriptor != 0 {
                return context.state.fail(context.teb, ERROR_NOT_SUPPORTED, false);
            }
        }
        if read_end == 0 || write_end == 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        if context.memory.check_write(read_end, 8).is_err()
            || context.memory.check_write(write_end, 8).is_err()
        {
            return context.state.fail(context.teb, ERROR_NOACCESS, false);
        }
        let state_shared = std::sync::Arc::new(std::sync::Mutex::new(files::PipeState {
            write_open: true,
            read_open: true,
            ..files::PipeState::default()
        }));
        let mut objects = context.state.objects.lock().expect("guest object state");
        let Some(read_value) = objects.next_handle() else {
            return context
                .state
                .fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, false);
        };
        objects.insert_handle(
            read_value,
            GuestObject::Pipe {
                state: std::sync::Arc::clone(&state_shared),
                write: false,
            },
        );
        let Some(write_value) = objects.next_handle() else {
            objects.handles.remove(&read_value);
            return context
                .state
                .fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, false);
        };
        objects.insert_handle(
            write_value,
            GuestObject::Pipe {
                state: state_shared,
                write: true,
            },
        );
        objects.pipe_ref_add(read_value);
        objects.pipe_ref_add(write_value);
        drop(objects);
        context
            .memory
            .write_u64(read_end, read_value)
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_u64(write_end, write_value)
            .map_err(ExitReason::MemoryFault)?;
        Ok(true)
    }

    pub fn close_handle(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
        if context
            .state
            .tokens208
            .lock()
            .expect("guest tokens")
            .close(handle)
        {
            return Ok(true);
        }
        if context
            .state
            .security_tokens
            .lock()
            .expect("guest tokens")
            .close(handle)
        {
            return Ok(true);
        }
        let mut objects = context.state.objects.lock().expect("guest object state");
        // Power-request handles live only in their own table, never in the
        // generic handle maps, so they must be answered before the generic
        // ownership gate; the branch performs its own ownership check.
        if let Some((owner, _)) = objects.power_requests200.get(&handle) {
            if *owner != context.state.process_id {
                return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
            }
            objects.power_requests200.remove(&handle);
            return Ok(true);
        }
        if !matches!(handle, CURRENT_PROCESS | CURRENT_THREAD)
            && objects
                .owned_handle(handle, context.state.process_id)
                .is_none()
        {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        if matches!(objects.handles.get(&handle), Some(GuestObject::Search(_))) {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        let pipe = matches!(
            objects.handles.get(&handle),
            Some(GuestObject::Pipe { .. } | GuestObject::NamedPipe(_))
        );
        let owned_pipe = pipe && objects.has_pipe_reference(handle, context.state.process_id);
        let removed = if pipe {
            objects.close_pipe_handle(handle)
        } else {
            objects.handle_owners.remove(&handle);
            objects.handles.remove(&handle)
        };
        if let Some(GuestObject::File(file)) = &removed
            && let Some(ranges) = objects.locks.get_mut(&file.path)
        {
            ranges.retain(|&(owner, ..)| owner != handle);
            if ranges.is_empty() {
                objects.locks.remove(&file.path);
            }
        }
        // The handle is closed even when its package file cannot reach the
        // overlay; the failure is reported and the content stays cached.
        if let Some(GuestObject::File(file)) = &removed
            && let Err(error) = objects.file_closed(&file.path)
        {
            return context.state.fail(context.teb, error, false);
        }
        let closed =
            matches!(handle, CURRENT_PROCESS | CURRENT_THREAD) || owned_pipe || removed.is_some();
        drop(removed);
        drop(objects);
        if closed {
            context
                .state
                .spawn_children
                .lock()
                .expect("spawn children")
                .remove(&handle);
            context.state.hooks.signal();
            context.state.reap_requested_processes();
            Ok(true)
        } else {
            context.state.fail(context.teb, ERROR_INVALID_HANDLE, false)
        }
    }

    pub fn get_system_time_as_file_time(
        context: &mut ServiceContext<'_>,
        time: OutPtr<8>,
    ) -> Outcome<()> {
        let now = context.state.clock.now_filetime();
        time.store(context.memory, now.to_le_bytes())
            .map_err(ExitReason::MemoryFault)
    }

    // Streams, files and formatted output (#400, #402). `crt_streams.rs` and
    // `crt_files.rs` hold the rules; a failure that has an errno value sets it
    // here. The stream state is always locked before the object state.

    fn or_errno<T>(
        context: &mut ServiceContext<'_>,
        outcome: crt_streams::Outcome<T>,
    ) -> Outcome<T> {
        match outcome? {
            Ok(value) => Ok(value),
            Err(crt_streams::Failed(value, crt_files::PIPE_WOULD_BLOCK)) => {
                if context.state.hooks.is_attached() {
                    Err(ExitReason::GuestBlocked)
                } else {
                    crt::set_errno(context.memory, context.teb, 22)?;
                    Ok(value)
                }
            }
            Err(crt_streams::Failed(value, errno)) => {
                crt::set_errno(context.memory, context.teb, errno)?;
                Ok(value)
            }
        }
    }

    pub fn standard_stream(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        context.state.crt_streams().file(context.memory, index)
    }

    pub fn vfwprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");

            streams.print_wide(
                context.memory,
                &mut drive,
                options,
                stream,
                format,
                locale,
                arguments,
            )
        };

        or_errno(context, outcome)
    }

    pub fn vfprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.print(
                context.memory,
                &mut drive,
                options,
                stream,
                format,
                locale,
                arguments,
            )
        };
        or_errno(context, outcome)
    }

    pub fn fwrite(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        count: u64,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_items(context.memory, &mut drive, buffer, size, count, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fread(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        count: u64,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.read_items(context.memory, &drive, buffer, size, count, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fgetc(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.read_character_file(&drive, stream)
        };
        or_errno(context, outcome)
    }

    /// `fseek`: the 32-bit form, as `long` is 32 bits on Win64. It is the
    /// 64-bit one with the offset narrowed, which loses nothing a 32-bit
    /// guest argument could have held.
    pub fn fseek(
        context: &mut ServiceContext<'_>,
        stream: u64,
        offset: i32,
        origin: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            if origin < 0 {
                Ok(Err(crt_streams::Failed(-1, crt::EINVAL)))
            } else {
                streams.seek(&drive, stream, i64::from(offset), origin as u32)
            }
        };
        or_errno(context, outcome)
    }

    /// `ftell`: the 32-bit form. A position past what `long` holds is
    /// `EINVAL`, as the documentation of `_ftelli64` gives no other answer
    /// for the narrow form there.
    pub fn ftell(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            match streams.tell(stream)? {
                Ok(at) => match i32::try_from(at) {
                    Ok(at) => Ok(Ok(at)),
                    Err(_) => Ok(Err(crt_streams::Failed(-1_i32, crt::EINVAL))),
                },
                Err(crt_streams::Failed(_, errno)) => Ok(Err(crt_streams::Failed(-1_i32, errno))),
            }
        };
        or_errno(context, outcome)
    }

    pub fn rewind(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<()> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.rewind_file(&drive, stream)
        };
        or_errno(context, outcome)
    }

    // The buffer forms of printf, and the secure forms (#466). They share the
    // formatter through `crt_streams`; the stream state only serves `putchar`
    // and `vfprintf_s`.

    #[allow(clippy::too_many_arguments)]
    pub fn vswscanf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_scan::scan_wide_string(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );

        or_errno(context, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vsscanf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_scan::scan_string(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );
        or_errno(context, outcome)
    }

    pub fn vsprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let encoding = if locale == 0 {
            Some(crt_format::GuestEncoding::Windows1252)
        } else {
            context
                .state
                .crt_format_locales
                .lock()
                .expect("format locales")
                .get(&locale)
                .copied()
        };
        let outcome = match encoding {
            Some(encoding) => crt_streams::print_to_buffer_with_encoding(
                context.memory,
                options,
                buffer,
                count,
                format,
                0, // The locale handle was validated against this process state.
                arguments,
                encoding,
            ),
            None => crt_streams::print_to_buffer(
                context.memory,
                options,
                buffer,
                count,
                format,
                locale,
                arguments,
            ),
        };
        or_errno(context, outcome)
    }

    pub fn vswprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_streams::print_to_wide_buffer(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );
        or_errno(context, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vsprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_streams::print_to_buffer_secure(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );
        or_errno(context, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vswprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let result = crt_streams::print_to_wide_secure(
            context.memory,
            options,
            buffer,
            count,
            None,
            format,
            locale,
            arguments,
        );
        or_errno(context, result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vsnwprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        maximum: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let result = crt_streams::print_to_wide_secure(
            context.memory,
            options,
            buffer,
            count,
            Some(maximum),
            format,
            locale,
            arguments,
        );
        or_errno(context, result)
    }

    pub fn vfprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        // The secure stream form validates what the plain one validates, and
        // `%n` is invalid in both, so they are the same here.
        vfprintf(context, options, stream, format, locale, arguments)
    }

    // Formatted input (#605): `crt_scan.rs` holds the rules. The string form
    // needs no stream state; the stream form reads `stdin` or a file.

    pub fn vfscanf(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.scan(
                context.memory,
                &drive,
                options,
                stream,
                format,
                locale,
                arguments,
            )
        };
        or_errno(context, outcome)
    }

    pub fn putchar(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.put_character_stdout(&mut drive, character)
        };
        or_errno(context, outcome)
    }

    pub fn fputs(context: &mut ServiceContext<'_>, text: u64, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.put_string(context.memory, &mut drive, text, stream)
        };
        or_errno(context, outcome)
    }

    /// `puts`: the string and a newline to stdout. Returns a nonnegative
    /// value, or `EOF` with `errno` set.
    pub fn puts(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.put_line_stdout(context.memory, &mut drive, text)
        };
        or_errno(context, outcome)
    }

    pub fn getchar(context: &mut ServiceContext<'_>) -> Outcome<i32> {
        Ok(context.state.crt_streams().character_stdin())
    }

    pub fn feof(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().end_of_file(stream);
        or_errno(context, outcome)
    }

    pub fn ferror(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().error_indicator(stream);
        or_errno(context, outcome)
    }

    pub fn fflush(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        context.state.crt_streams().flush(stream)
    }

    pub fn setvbuf(
        context: &mut ServiceContext<'_>,
        stream: u64,
        _buffer: u64,
        mode: i32,
        size: u64,
    ) -> Outcome<i32> {
        let outcome = context.state.crt_streams().set_buffer(stream, mode, size);
        or_errno(context, outcome)
    }

    pub fn setbuf(context: &mut ServiceContext<'_>, stream: u64, _buffer: u64) -> Outcome<()> {
        let outcome = context.state.crt_streams().set_buffer_legacy(stream);
        or_errno(context, outcome)
    }

    fn fiopen_common(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        protection: i32,
        wide: bool,
    ) -> Outcome<u64> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;

        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");

            streams.open_msvc_file(
                context.memory,
                &mut drive,
                name,
                flags as u32,
                protection as u32,
                wide,
                default_binary,
            )
        };

        or_errno(context, outcome)
    }

    pub fn fiopen_narrow(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        protection: i32,
    ) -> Outcome<u64> {
        fiopen_common(context, name, flags, protection, false)
    }

    pub fn fiopen_wide(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        protection: i32,
    ) -> Outcome<u64> {
        fiopen_common(context, name, flags, protection, true)
    }

    pub fn fopen(context: &mut ServiceContext<'_>, name: u64, mode: u64) -> Outcome<u64> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open(context.memory, &mut drive, name, mode, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn fclose(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        // A standard descriptor may wrap a socket through `_dup2`. Capture
        // the endpoints this close can orphan before the tables are taken;
        // the one still referenced afterwards is the one that stays open.
        let standard_sockets: Vec<u64> = if stream == 0 {
            Vec::new()
        } else {
            [0u32, 1, 2]
                .into_iter()
                .filter_map(|fd| context.state.crt_streams().descriptor_socket(fd))
                .collect()
        };
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.close(context.memory, &mut drive, stream)
        };
        if matches!(&outcome, Ok(Ok(0))) {
            for socket in standard_sockets {
                close_orphaned_socket(context, socket);
            }
        }
        or_errno(context, outcome)
    }

    pub fn tmpfile(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_temporary(context.memory, &mut drive)
        };
        or_errno(context, outcome)
    }

    pub fn tmpnam(context: &mut ServiceContext<'_>, buffer: u64) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.temporary_name(context.memory, &drive, buffer)
        };
        or_errno(context, outcome)
    }

    pub fn fgets(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        count: i32,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.get_line(context.memory, &drive, buffer, count, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fputws(context: &mut ServiceContext<'_>, text: u64, stream: u64) -> Outcome<u32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_wide_string(context.memory, &mut drive, text, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fgetws(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        count: i32,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.read_wide_line(
                context.memory,
                &mut drive,
                buffer,
                count as u32 as u64,
                stream,
            )
        };
        or_errno(context, outcome)
    }

    pub fn putwchar(context: &mut ServiceContext<'_>, unit: u32) -> Outcome<u32> {
        let outcome = context.state.crt_streams().wide_character_stdout(unit);
        or_errno(context, outcome)
    }

    pub fn fputwc(context: &mut ServiceContext<'_>, unit: u32, stream: u64) -> Outcome<u32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_wide_unit(&mut drive, unit, stream)
        };
        or_errno(context, outcome)
    }

    pub fn getwchar(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.crt_streams().wide_character_stdin())
    }

    pub fn _ftelli64(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<u64> {
        let outcome = context.state.crt_streams().tell(stream);
        or_errno(context, outcome).map(|position| position as u64)
    }

    pub fn _fseeki64(
        context: &mut ServiceContext<'_>,
        stream: u64,
        offset: u64,
        origin: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.seek(&drive, stream, offset as i64, origin as u32)
        };
        or_errno(context, outcome)
    }

    pub fn fgetpos(context: &mut ServiceContext<'_>, stream: u64, position: u64) -> Outcome<i32> {
        let outcome = context
            .state
            .crt_streams()
            .get_position(context.memory, stream, position);
        or_errno(context, outcome)
    }

    pub fn fsetpos(context: &mut ServiceContext<'_>, stream: u64, position: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.set_position(context.memory, &drive, stream, position)
        };
        or_errno(context, outcome)
    }

    pub fn remove(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.remove_file(context.memory, &mut drive, name)
        };
        or_errno(context, outcome)
    }

    pub fn rename(context: &mut ServiceContext<'_>, from: u64, to: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.rename_file(context.memory, &mut drive, from, to)
        };
        or_errno(context, outcome)
    }

    pub fn _open(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        mode: i32,
    ) -> Outcome<i32> {
        let _ = mode;
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_descriptor(
                context.memory,
                &mut drive,
                name,
                flags as u32,
                default_binary,
            )
        };
        or_errno(context, outcome)
    }

    pub fn _locking(
        context: &mut ServiceContext<'_>,
        fd: i32,
        mode: i32,
        nbytes: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            streams.lock_descriptor(fd, mode, nbytes)
        };
        or_errno(context, outcome)
    }

    pub fn _commit(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.commit_descriptor(&drive, fd)
        };
        or_errno(context, outcome)
    }

    fn close_orphaned_socket(context: &mut ServiceContext<'_>, socket: u64) {
        // The stream and object tables are not held here: `close_socket`
        // signals an associated event, which locks the object table.
        if context.state.crt_streams().socket_is_referenced(socket) {
            return;
        }
        let state = Arc::clone(context.state);
        let mut net = context.state.winsock();
        let _ = net.close_socket(&state, socket, Some(context.memory));
    }

    pub fn _close(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        // A socket descriptor owns a Winsock endpoint, not a kernel object.
        // The descriptor is resolved before the tables are taken so the
        // endpoint can be destroyed after they are dropped: the socket close
        // signals an associated event, which locks the object table, and
        // taking that table while this call holds the stream and object
        // guards would be a lock cycle.
        let socket = if fd >= 0 {
            context.state.crt_streams().descriptor_socket(fd as u32)
        } else {
            None
        };
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.close_descriptor(context.memory, &mut drive, fd)
        };
        if matches!(&outcome, Ok(Ok(0)))
            && let Some(socket) = socket
        {
            // Only the last descriptor of a socket destroys it, so a `_dup`
            // keeps the endpoint alive after the descriptor it came from is
            // closed.
            close_orphaned_socket(context, socket);
        }
        or_errno(context, outcome)
    }

    pub fn _read(
        context: &mut ServiceContext<'_>,
        fd: i32,
        buffer: u64,
        count: u32,
    ) -> Outcome<i32> {
        if fd >= 0
            && let Some(socket) = context.state.crt_streams().descriptor_socket(fd as u32)
        {
            // The UCRT reads nothing for a zero count and never touches the
            // endpoint's queued data. A stale descriptor still fails, as it
            // does for any other read.
            if count == 0 {
                if context.state.winsock().is_socket(socket) {
                    return or_errno(context, Ok(Ok(0)));
                }
                return or_errno(context, Ok(Err(crt_streams::Failed(-1, crt_files::EBADF))));
            }
            // A wrapped socket reads from the same loopback queues the recv
            // service drains. The machine never blocks a guest turn, so an
            // empty queue is reported as `EAGAIN`, not as end of file.
            let received = {
                let mut net = context.state.winsock();
                let received = net.receive_bytes(
                    &Arc::clone(context.state),
                    socket,
                    context.memory,
                    buffer,
                    count as usize,
                );
                if received.is_ok() {
                    winsock::pump_pending_operations(
                        &Arc::clone(context.state),
                        &mut net,
                        context.memory,
                    );
                }
                received
            };
            let received = match received {
                Ok(received) => received,
                Err(error) => {
                    return or_errno(
                        context,
                        Ok(Err(crt_streams::Failed(-1, winsock::crt_errno(error)))),
                    );
                }
            };
            if received.truncated {
                return or_errno(
                    context,
                    Ok(Err(crt_streams::Failed(-1, crt_files::EMSGSIZE))),
                );
            }
            return or_errno(context, Ok(Ok(received.copied as i32)));
        }
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.read_descriptor(context.memory, &drive, fd, buffer, count)
        };
        or_errno(context, outcome)
    }

    pub fn _write(
        context: &mut ServiceContext<'_>,
        fd: i32,
        buffer: u64,
        count: u32,
    ) -> Outcome<i32> {
        if fd >= 0
            && let Some(socket) = context.state.crt_streams().descriptor_socket(fd as u32)
        {
            let stream = {
                let net = context.state.winsock();
                net.is_stream_socket(socket)
            };
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) => {
                    return or_errno(
                        context,
                        Ok(Err(crt_streams::Failed(-1, winsock::crt_errno(error)))),
                    );
                }
            };
            // A datagram is one message: it is never split across sends, and
            // one larger than the documented message limit is refused before
            // it is materialised. A byte stream is copied in bounded chunks
            // so a guest count cannot size one host allocation.
            let total_limit = count as usize;
            if !stream && total_limit > winsock::MAX_DATAGRAM {
                return or_errno(
                    context,
                    Ok(Err(crt_streams::Failed(-1, crt_files::EMSGSIZE))),
                );
            }
            let mut total = 0usize;
            let mut chunk = [0u8; 65_536];
            while total < total_limit {
                let take = (total_limit - total).min(chunk.len());
                context
                    .memory
                    .read_bytes(buffer + total as u64, &mut chunk[..take])
                    .map_err(ExitReason::MemoryFault)?;
                let sent = {
                    let mut net = context.state.winsock();
                    let sent = net.send_bytes(&Arc::clone(context.state), socket, &chunk[..take]);
                    if sent.is_ok() {
                        winsock::pump_pending_operations(
                            &Arc::clone(context.state),
                            &mut net,
                            context.memory,
                        );
                    }
                    sent
                };
                match sent {
                    Ok(0) => break,
                    Ok(written) => {
                        total += written;
                        if written < take {
                            break;
                        }
                    }
                    Err(error) => {
                        if total == 0 {
                            return or_errno(
                                context,
                                Ok(Err(crt_streams::Failed(-1, winsock::crt_errno(error)))),
                            );
                        }
                        break;
                    }
                }
            }
            return or_errno(context, Ok(Ok(total as i32)));
        }
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_descriptor(context.memory, &mut drive, fd, buffer, count)
        };
        or_errno(context, outcome)
    }

    pub fn _lseek(
        context: &mut ServiceContext<'_>,
        fd: i32,
        offset: i32,
        origin: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.seek_descriptor(&drive, fd, offset, origin)
        };
        or_errno(context, outcome)
    }

    pub fn _lseeki64(
        context: &mut ServiceContext<'_>,
        fd: i32,
        offset: u64,
        origin: i32,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.seek_descriptor64(&drive, fd, offset as i64, origin)
        };
        let outcome =
            outcome.map(|inner| {
                inner.map(|position| position as u64).map_err(
                    |crt_streams::Failed(value, errno)| crt_streams::Failed(value as u64, errno),
                )
            });
        or_errno(context, outcome)
    }

    pub fn _telli64(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.tell_descriptor64(&drive, fd)
        };
        let outcome =
            outcome.map(|inner| {
                inner.map(|position| position as u64).map_err(
                    |crt_streams::Failed(value, errno)| crt_streams::Failed(value as u64, errno),
                )
            });
        or_errno(context, outcome)
    }

    pub fn _wfopen(context: &mut ServiceContext<'_>, name: u64, mode: u64) -> Outcome<u64> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_wide(context.memory, &mut drive, name, mode, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn _wunlink(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.unlink_file(context.memory, &mut drive, name, true)
        };
        or_errno(context, outcome)
    }

    pub fn _waccess(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.access_file(context.memory, &mut drive, name, true, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _wmkdir(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.make_dir_wide(context.memory, &mut drive, name)
        };
        or_errno(context, outcome)
    }

    pub fn _chmod(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.chmod(context.memory, &mut drive, name, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _wchmod(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.chmod_wide(context.memory, &mut drive, name, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _wstat64(context: &mut ServiceContext<'_>, name: u64, output: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.stat_wide(context.memory, &mut drive, name, output, true)
        };
        or_errno(context, outcome)
    }

    pub fn _wstat64i32(context: &mut ServiceContext<'_>, name: u64, output: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.stat_wide(context.memory, &mut drive, name, output, false)
        };
        or_errno(context, outcome)
    }

    pub fn _assert(
        context: &mut ServiceContext<'_>,
        expression: u64,
        file: u64,
        line: u32,
    ) -> Outcome<()> {
        let mut streams = context.state.crt_streams();
        let mut drive = context.state.objects.lock().expect("guest object state");
        streams.assert_failure(context.memory, &mut drive, expression, file, line)
    }

    /// `_beginthreadex`: the CRT spelling of CreateThread. The answer is the
    /// handle itself, with 0 and an errno for a failure instead of the
    /// kernel32 INVALID_HANDLE_VALUE and last error. The CRT passes the
    /// security attributes through, so they are refused exactly as
    /// CreateThread refuses them; the errno mapping is EINVAL for the
    /// arguments and the environment, ENOMEM for the machine having no room.
    pub fn _beginthreadex(
        context: &mut ServiceContext<'_>,
        security: u64,
        stack_size: u64,
        start: u64,
        arglist: u64,
        initflag: u32,
        thrdaddr: u64,
    ) -> Outcome<u64> {
        use crate::services::crt_files::{EINVAL, ENOMEM};
        fn failure(context: &mut ServiceContext<'_>, errno: u32) -> Result<u64, ExitReason> {
            crt::set_errno(context.memory, context.teb, errno)?;
            Ok(0)
        }
        if security != 0
            || initflag & !(threads::CREATE_SUSPENDED | threads::STACK_SIZE_PARAM_IS_A_RESERVATION)
                != 0
            || start == 0
        {
            return failure(context, EINVAL);
        }
        if !context.state.hooks.is_attached() {
            return failure(context, ENOMEM);
        }
        let request = threads::ThreadRequest {
            stack: stack_size,
            start,
            parameter: arglist,
            suspended: initflag & threads::CREATE_SUSPENDED != 0,
            reservation: initflag & threads::STACK_SIZE_PARAM_IS_A_RESERVATION != 0,
            id_output: thrdaddr,
        };
        let handle = context
            .state
            .create_thread(context.teb, context.memory, &request)?;
        if handle != 0 {
            return Ok(handle);
        }
        let errno = match context.state.last_error(context.teb) {
            8 => ENOMEM,
            _ => EINVAL,
        };
        failure(context, errno)
    }

    /// `_endthreadex`: the CRT spelling of ExitThread. Unlike `_endthread` it
    /// does not close the thread's handle, which is exactly what the kernel32
    /// service does not do either, so the two share their semantics.
    pub fn _endthreadex(context: &mut ServiceContext<'_>, code: u32) -> Outcome<()> {
        let mut table = context.state.threads.lock().expect("guest thread table");
        let Some(id) = table.id_of(context.teb) else {
            return Err(ExitReason::IllegalInstruction(0xFE));
        };
        table.threads.get_mut(&id).expect("thread found above").exit = Some(code);
        Err(ExitReason::GuestThreadExited)
    }

    /// `_mkdir` and `_rmdir` are drive operations the descriptor layer is no
    /// part of: the narrow path resolves as every drive path does.
    pub fn _pipe(context: &mut ServiceContext<'_>, fds: u64, size: u32, mode: i32) -> Outcome<i32> {
        let _ = (size, mode);
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.pipe_create(context.memory, &mut drive, fds)
        };
        or_errno(context, outcome)
    }

    pub fn _mkdir(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let bytes =
            crt_streams::c_string(context.memory, name, 260).map_err(ExitReason::MemoryFault)?;
        let resolved = context.state.crt_streams().resolve_path(&bytes);
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            match resolved {
                Some(path) => drive
                    .drive_mkdir(&path)
                    .map(|()| 0)
                    .map_err(|errno| crt_streams::Failed(-1, errno)),
                None => Err(crt_streams::Failed(-1, crt::EINVAL)),
            }
        };
        or_errno(context, Ok(outcome))
    }

    pub fn _rmdir(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let bytes =
            crt_streams::c_string(context.memory, name, 260).map_err(ExitReason::MemoryFault)?;
        let resolved = context.state.crt_streams().resolve_path(&bytes);
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            match resolved {
                Some(path) => drive
                    .drive_rmdir(&path)
                    .map(|()| 0)
                    .map_err(|errno| crt_streams::Failed(-1, errno)),
                None => Err(crt_streams::Failed(-1, crt::EINVAL)),
            }
        };
        or_errno(context, Ok(outcome))
    }

    pub fn _fstat64(context: &mut ServiceContext<'_>, fd: i32, buffer: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.stat_descriptor64(context.memory, &drive, fd, buffer)
        };
        or_errno(context, outcome)
    }

    pub fn _fdopen(context: &mut ServiceContext<'_>, fd: i32, mode: u64) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.fdopen_stream(context.memory, &drive, fd, mode)
        };
        or_errno(context, outcome)
    }

    pub fn _creat(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let _ = mode;
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.create_descriptor(context.memory, &mut drive, name, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn _mktemp(context: &mut ServiceContext<'_>, template: u64) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.make_temporary_name(context.memory, &drive, template)
        };
        or_errno(context, outcome)
    }

    pub fn _dup(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.duplicate_descriptor(&mut drive, fd)
        };
        or_errno(context, outcome)
    }

    pub fn _dup2(context: &mut ServiceContext<'_>, fd: i32, target: i32) -> Outcome<i32> {
        // `_dup2` closes the target first, exactly as `_close` does. Resolve
        // the endpoint it may own before the tables are taken, so the last
        // reference can destroy it after they are dropped: the socket close
        // signals an associated event, which locks the object table.
        let replaced_socket = if fd >= 0 && target >= 0 && fd != target {
            context.state.crt_streams().descriptor_socket(target as u32)
        } else {
            None
        };
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.duplicate_descriptor2(context.memory, &mut drive, fd, target)
        };
        if matches!(&outcome, Ok(Ok(_)))
            && let Some(socket) = replaced_socket
        {
            close_orphaned_socket(context, socket);
        }
        or_errno(context, outcome)
    }

    pub fn _setmode(context: &mut ServiceContext<'_>, fd: i32, mode: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            streams.set_descriptor_mode(fd, mode)
        };
        or_errno(context, outcome)
    }

    pub fn _fileno(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().descriptor_of(stream);
        or_errno(context, outcome)
    }

    pub fn _isatty(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = context.state.crt_streams().is_terminal(fd);
        or_errno(context, outcome)
    }

    pub fn ungetc(context: &mut ServiceContext<'_>, c: i32, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().ungetc(c, stream);
        or_errno(context, outcome)
    }

    /// `_open_osfhandle`. The descriptor number wrapping the kernel handle,
    /// which the CRT takes ownership of. The flags are the stream mode bits
    /// the hosted runtime's descriptors do not carry: the pipe ends know
    /// their direction already, so only the append bit would matter and no
    /// pipe honors it.
    pub fn _open_osfhandle(
        context: &mut ServiceContext<'_>,
        osfhandle: u64,
        flags: i32,
    ) -> Outcome<i32> {
        // A socket is a kernel handle on Windows, but here it lives in the
        // Winsock table rather than the object table. Resolve it first and
        // drop the Winsock guard before the CRT tables are taken.
        let socket = {
            let net = context.state.winsock();
            net.is_socket(osfhandle).then_some(osfhandle)
        };
        let outcome = {
            let mut streams = context.state.crt_streams();
            match socket {
                Some(socket) => match streams.open_socket_descriptor(socket) {
                    Ok(fd) => Ok(Ok(fd as i32)),
                    Err(errno) => Ok(Err(crt_streams::Failed(-1, errno))),
                },
                None => {
                    let drive = context.state.objects.lock().expect("guest object state");
                    streams.open_osfhandle(&drive, osfhandle)
                }
            }
        };
        // The stream-mode bits do not apply to a socket: its direction is a
        // property of the endpoint, exactly as the pipe ends above ignore the
        // append bit.
        let _ = flags;
        or_errno(context, outcome)
    }

    /// `_get_osfhandle`. The kernel handle a descriptor wraps, or -1 with
    /// `EBADF` for one that is no file at all. A CRT-opened file answers
    /// the kernel object the real CRT always has behind its descriptors,
    /// synthesized the first time a guest asks (#1312).
    pub fn _get_osfhandle(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<u64> {
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            context.state.crt_streams().get_osfhandle(&mut drive, fd)
        };
        or_errno(context, outcome)
    }

    /// `_filbuf`. The byte read as an unsigned char, or EOF at the end of
    /// the stream or for one that is not open and readable. The streams
    /// here are unbuffered, so the byte is simply the next one.
    pub fn _filbuf(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let drive = context.state.objects.lock().expect("guest object state");
            context.state.crt_streams().filbuf(&drive, stream)
        };
        or_errno(context, outcome)
    }

    /// `_flsbuf`. The byte written, or EOF for a stream that is not open
    /// and writable.
    pub fn _flsbuf(context: &mut ServiceContext<'_>, c: i32, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            context.state.crt_streams().flsbuf(&mut drive, c, stream)
        };
        or_errno(context, outcome)
    }

    pub fn _access(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.access_file(context.memory, &mut drive, name, false, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _unlink(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        // `_unlink` is `remove` by another name, as Microsoft's page says.
        remove(context, name)
    }

    pub fn fopen_s(
        context: &mut ServiceContext<'_>,
        file: u64,
        name: u64,
        mode: u64,
    ) -> Outcome<i32> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_secure(context.memory, &mut drive, file, name, mode, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn clearerr(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<()> {
        if stream == 0 {
            // The invalid parameter handler is not modelled; `errno` is
            // EINVAL, as the Microsoft page for `clearerr` says.
            crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
        }
        context.state.crt_streams().clear_errors(stream)
    }

    pub fn perror(context: &mut ServiceContext<'_>, message: u64) -> Outcome<()> {
        let address = context
            .memory
            .crt_errno_address(context.teb)
            .map_err(ExitReason::MemoryFault)?;
        let errno = context
            .memory
            .read_u32(address)
            .map_err(ExitReason::MemoryFault)?;
        let mut streams = context.state.crt_streams();
        let mut drive = context.state.objects.lock().expect("guest object state");
        streams.report(context.memory, &mut drive, message, errno)
    }

    pub fn get_last_error(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.last_error(context.teb))
    }

    pub fn set_last_error(context: &mut ServiceContext<'_>, code: u32) -> Outcome<()> {
        context.state.set_last_error(context.teb, code);
        Ok(())
    }

    // The encoding conversions: `services/codepages.rs` says which pages
    // Xenora serves and how each converts.

    fn wide_input(
        memory: &crate::memory::GuestMemory,
        address: u64,
        count: i32,
    ) -> Result<Vec<u16>, MemoryError> {
        if count == 0 || address == 0 {
            return Err(MemoryError::Overflow);
        }
        if count > 0 {
            let mut units = Vec::with_capacity(count as usize);
            for index in 0..count as u64 {
                let at = address
                    .checked_add(index * 2)
                    .ok_or(MemoryError::Overflow)?;
                units.push(memory.read_u16(at)?);
            }
            return Ok(units);
        }
        // -1: up to and including the terminating zero.
        let mut units = Vec::new();
        for index in 0..(u32::MAX as u64 + 1) {
            let at = address
                .checked_add(index * 2)
                .ok_or(MemoryError::Overflow)?;
            let unit = memory.read_u16(at)?;
            units.push(unit);
            if unit == 0 {
                return Ok(units);
            }
        }
        Err(MemoryError::Overflow)
    }

    pub fn multibyte_to_wide_char(
        context: &mut ServiceContext<'_>,
        codepage: u32,
        flags: u32,
        input: u64,
        input_count: i32,
        output: u64,
        output_count: i32,
    ) -> Outcome<i32> {
        use crate::services::codepages as pages;
        let state = context.state;
        let teb = context.teb;
        let memory = &mut *context.memory;
        let Some(page) = pages::resolve(codepage) else {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        };
        // MB_ERR_INVALID_CHARS is the only flag these pages take.
        if flags & !0x8 != 0 {
            return state.fail(teb, pages::ERROR_INVALID_FLAGS, 0);
        }
        if input_count == 0 || input_count < -1 || input == 0 {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        }
        let bytes = if input_count > 0 {
            let mut bytes = vec![0u8; input_count as usize];
            memory
                .read_bytes(input, &mut bytes)
                .map_err(ExitReason::MemoryFault)?;
            bytes
        } else {
            // -1: up to and including the terminating zero.
            let mut bytes = Vec::new();
            for offset in 0..(u32::MAX as u64 + 1) {
                let at = input
                    .checked_add(offset)
                    .ok_or(MemoryError::Overflow)
                    .map_err(ExitReason::MemoryFault)?;
                let mut one = [0u8];
                memory
                    .read_bytes(at, &mut one)
                    .map_err(ExitReason::MemoryFault)?;
                bytes.push(one[0]);
                if one[0] == 0 {
                    break;
                }
            }
            bytes
        };
        let (units, malformed) = pages::decode(page, &bytes);
        if !malformed.is_empty() && flags & 0x8 != 0 {
            return state.fail(teb, pages::ERROR_NO_UNICODE_TRANSLATION, 0);
        }
        if output_count == 0 {
            return Ok(units.len() as i32);
        }
        if output == 0 || (output_count as usize) < units.len() {
            return state.fail(teb, pages::ERROR_INSUFFICIENT_BUFFER, 0);
        }
        for (index, &unit) in units.iter().enumerate() {
            memory
                .write_u16(output + index as u64 * 2, unit)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(units.len() as i32)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wide_char_to_multibyte(
        context: &mut ServiceContext<'_>,
        codepage: u32,
        flags: u32,
        input: u64,
        input_count: i32,
        output: u64,
        output_count: i32,
        default_char: u64,
        used_default: u64,
    ) -> Outcome<i32> {
        use crate::services::codepages as pages;
        let state = context.state;
        let teb = context.teb;
        let memory = &mut *context.memory;
        let Some(page) = pages::resolve(codepage) else {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        };
        // The flags these pages take: WC_ERR_INVALID_CHARS (0x80) refuses
        // the characters the page cannot represent, and WC_NO_BEST_FIT_CHARS
        // (0x400) declines the best-fit mappings — which the conversions
        // never apply anyway, so the flag is accepted without an effect.
        // For UTF-8 the default-character arguments must both be null, as
        // Microsoft's page requires.
        if flags & !0x480 != 0 {
            return state.fail(teb, pages::ERROR_INVALID_FLAGS, 0);
        }
        if page == pages::CodePage::Utf8 && (default_char != 0 || used_default != 0) {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        }
        if input_count == 0 || input_count < -1 || input == 0 {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        }
        let units = wide_input(memory, input, input_count).map_err(ExitReason::MemoryFault)?;
        let default = if default_char != 0 {
            let mut one = [0u8];
            memory
                .read_bytes(default_char, &mut one)
                .map_err(ExitReason::MemoryFault)?;
            one[0]
        } else {
            b'?'
        };
        let (bytes, unrepresentable) = pages::encode(page, &units, default);
        if !unrepresentable.is_empty() && flags & 0x80 != 0 {
            return state.fail(teb, pages::ERROR_NO_UNICODE_TRANSLATION, 0);
        }
        if output_count == 0 {
            return Ok(bytes.len() as i32);
        }
        if output == 0 || (output_count as usize) < bytes.len() {
            return state.fail(teb, pages::ERROR_INSUFFICIENT_BUFFER, 0);
        }
        memory
            .write_bytes(output, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        if used_default != 0 {
            let used = u32::from(!unrepresentable.is_empty());
            memory
                .write_u32(used_default, used)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(bytes.len() as i32)
    }

    pub fn get_ansi_codepage(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::codepages::ansi_page())
    }

    pub fn get_oem_codepage(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::codepages::oem_page())
    }

    pub fn is_valid_codepage(_context: &mut ServiceContext<'_>, codepage: u32) -> Outcome<bool> {
        // `CP_ACP` and `CP_OEMCP` are pseudo-values, not pages: only the
        // numbers themselves answer true.
        Ok(crate::services::codepages::serves(codepage))
    }

    pub fn get_codepage_info(
        context: &mut ServiceContext<'_>,
        codepage: u32,
        info: OutPtr<18>,
    ) -> Outcome<bool> {
        use crate::services::codepages as pages;
        let state = context.state;
        let teb = context.teb;
        let valid = pages::serves(codepage);
        if !valid || info.0 == 0 {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, false);
        }
        // CPINFO: the widest character in bytes, the default character as a
        // byte pair, and twelve zero lead-byte entries (none of these pages
        // is a lead-byte page, UTF-8 included).
        let widest = match codepage {
            pages::CP_UTF8 => 4u32,
            _ => 1,
        };
        let mut bytes = [0u8; 18];
        bytes[..4].copy_from_slice(&widest.to_le_bytes());
        bytes[4] = b'?';
        if info.store(context.memory, bytes).is_err() {
            return state.fail(teb, ERROR_NOACCESS, false);
        }
        Ok(true)
    }

    // The locale identity: `services/locale.rs` says why one locale and
    // what it answers.

    pub fn get_system_default_lcid(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::locale::EN_US)
    }

    pub fn get_user_default_lcid(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::locale::EN_US)
    }

    pub fn get_user_default_langid(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::locale::EN_US)
    }

    pub fn get_user_default_locale_name(
        context: &mut ServiceContext<'_>,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        let state = context.state;
        let teb = context.teb;
        let name = crate::services::locale::EN_US_NAME;
        if count == 0 {
            return Ok(name.len() as i32);
        }
        if output == 0 || (count as usize) < name.len() {
            return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
        }
        let memory = &mut *context.memory;
        for (index, &unit) in name.iter().enumerate() {
            memory
                .write_u16(output + index as u64 * 2, unit)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(name.len() as i32)
    }

    pub fn get_locale_info_w(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        kind: u32,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        super::nls::handlers::nls_locale_info_w(context, lcid, kind, output, count)
    }

    pub fn get_locale_info_a(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        kind: u32,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        super::nls::handlers::nls_locale_info_a(context, lcid, kind, output, count)
    }

    pub fn get_locale_info_ex(
        context: &mut ServiceContext<'_>,
        name: u64,
        kind: u32,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        super::nls::handlers::nls_locale_info_ex(context, name, kind, output, count)
    }

    // String comparison, classification and case mapping for the one locale,
    // package 7 third part of #459. `services/compare.rs` documents the scope.

    fn read_narrow_string(
        memory: &crate::memory::GuestMemory,
        address: u64,
    ) -> Result<Vec<u8>, crate::cpu::ExitReason> {
        let mut bytes = Vec::new();
        for index in 0..65536u64 {
            let byte = memory
                .read_u8(address + index)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
            if byte == 0 {
                return Ok(bytes);
            }
            bytes.push(byte);
        }
        Err(crate::cpu::ExitReason::MemoryFault(
            crate::memory::MemoryError::UnmappedAddress(address),
        ))
    }

    fn read_wide_units(
        memory: &crate::memory::GuestMemory,
        address: u64,
        count: i32,
    ) -> Result<Vec<u16>, crate::cpu::ExitReason> {
        // count -1 reads up to and excluding the terminator; a positive count
        // reads exactly that many units, including embedded nulls.
        let mut units = Vec::new();
        if count < 0 {
            for index in 0..32768u64 {
                let unit = memory
                    .read_u16(address + index * 2)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?;
                if unit == 0 {
                    return Ok(units);
                }
                units.push(unit);
            }
            return Err(crate::cpu::ExitReason::MemoryFault(
                crate::memory::MemoryError::UnmappedAddress(address),
            ));
        }
        for index in 0..count as u64 {
            units.push(
                memory
                    .read_u16(address + index * 2)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        Ok(units)
    }

    pub fn lstrlen_a(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        let bytes = read_narrow_string(context.memory, text)?;
        Ok(bytes.len() as i32)
    }

    pub fn lstrlen_w(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        let units = read_wide_units(context.memory, text, -1)?;
        Ok(units.len() as i32)
    }

    pub fn lstrcpy_a(
        context: &mut ServiceContext<'_>,
        destination: u64,
        source: u64,
    ) -> Outcome<u64> {
        let memory = &mut *context.memory;
        let mut bytes = read_narrow_string(memory, source)?;
        bytes.push(0);
        memory
            .write_bytes(destination, &bytes)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(destination)
    }

    pub fn lstrcmp_a(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<i32> {
        let a = read_narrow_string(context.memory, left)?;
        let b = read_narrow_string(context.memory, right)?;
        Ok(compare::compare_bytes(&a, &b, false))
    }

    /// `lstrcmpW` compares wide units in order. Windows uses en-US collation;
    /// for ASCII text the order is the same, and non-ASCII unit order is
    /// documented in `services/compare.rs` as a simplification.
    pub fn lstrcmp_w(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<i32> {
        let a = read_wide_units(context.memory, left, -1)?;
        let b = read_wide_units(context.memory, right, -1)?;
        Ok(match a.cmp(&b) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })
    }

    pub fn lstrcmpi_a(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<i32> {
        let a = read_narrow_string(context.memory, left)?;
        let b = read_narrow_string(context.memory, right)?;
        Ok(compare::compare_bytes(&a, &b, true))
    }

    // The console identity and the standard handles, package 8 first part of
    // #459. `services/console.rs` documents the scope.

    pub fn get_std_handle(context: &mut ServiceContext<'_>, kind: u32) -> Outcome<u64> {
        match context.state.console().handle(kind) {
            Some(handle) => Ok(handle),
            None => context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0),
        }
    }

    pub fn set_std_handle(
        context: &mut ServiceContext<'_>,
        kind: u32,
        handle: u64,
    ) -> Outcome<bool> {
        if !matches!(
            kind,
            console::STD_INPUT | console::STD_OUTPUT | console::STD_ERROR
        ) {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        crate::peb::set_standard_handle(context.memory, kind, handle)
            .map_err(ExitReason::MemoryFault)?;
        let mut console = context.state.console();
        console.initialize();
        match kind {
            console::STD_INPUT => console.input_handle = Some(handle),
            console::STD_OUTPUT => console.output_handle = Some(handle),
            console::STD_ERROR => console.error_handle = Some(handle),
            _ => {
                return context
                    .state
                    .fail(context.teb, ERROR_INVALID_PARAMETER, false);
            }
        }
        Ok(true)
    }

    pub fn get_console_cp(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(65001)
    }

    pub fn get_console_output_cp(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(65001)
    }

    fn console_device(_context: &ServiceContext<'_>, handle: u64) -> Option<bool> {
        // Some(false) output, Some(true) error, None input or unknown. The
        // match is on the fixed console devices, not on what the standard
        // handles were redirected to: redirecting output to the error device
        // writes to the error capture, and redirecting it to a value that is
        // no console at all fails, as it does on Windows.
        if handle == console::OUTPUT_HANDLE {
            Some(false)
        } else if handle == console::ERROR_HANDLE {
            Some(true)
        } else {
            None
        }
    }

    pub fn get_console_mode(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<bool> {
        let memory = &mut *context.memory;
        let mut console = context.state.console();
        console.initialize();
        // The modes belong to the console devices themselves, like the
        // writes: redirection does not move them.
        let known = handle == console::INPUT_HANDLE
            || handle == console::OUTPUT_HANDLE
            || handle == console::ERROR_HANDLE;
        if !known {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        let mode = if handle == console::INPUT_HANDLE {
            console.input_mode
        } else {
            console.output_mode
        };
        memory
            .write_u32(output, mode)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(true)
    }

    pub fn set_console_mode(
        context: &mut ServiceContext<'_>,
        handle: u64,
        mode: u32,
    ) -> Outcome<bool> {
        let mut console = context.state.console();
        console.initialize();
        let known = handle == console::INPUT_HANDLE
            || handle == console::OUTPUT_HANDLE
            || handle == console::ERROR_HANDLE;
        if !known {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        if handle == console::INPUT_HANDLE {
            console.input_mode = mode;
        } else {
            console.output_mode = mode;
        }
        Ok(true)
    }

    fn write_console(
        context: &mut ServiceContext<'_>,
        handle: u64,
        bytes: &[u8],
        characters: u32,
        written: u64,
    ) -> Outcome<bool> {
        let error = match console_device(context, handle) {
            Some(error) => error,
            None => return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false),
        };
        let memory = &mut *context.memory;
        context.state.crt_streams().console_write(error, bytes);
        if written != 0 {
            memory
                .write_u32(written, characters)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        Ok(true)
    }

    pub fn write_console_a(
        context: &mut ServiceContext<'_>,
        handle: u64,
        text: u64,
        characters: u32,
        written: u64,
        reserved: u64,
    ) -> Outcome<bool> {
        if reserved != 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let mut bytes = Vec::new();
        for index in 0..characters as u64 {
            bytes.push(
                context
                    .memory
                    .read_u8(text + index)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        write_console(context, handle, &bytes, characters, written)
    }

    pub fn write_console_w(
        context: &mut ServiceContext<'_>,
        handle: u64,
        text: u64,
        characters: u32,
        written: u64,
        reserved: u64,
    ) -> Outcome<bool> {
        if reserved != 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let mut units = Vec::new();
        for index in 0..characters as u64 {
            units.push(
                context
                    .memory
                    .read_u16(text + index * 2)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        // Wide to UTF-8: the console code page is UTF-8, so the conversion
        // is the encoding, not a code page mapping.
        let text = String::from_utf16_lossy(&units);
        write_console(context, handle, text.as_bytes(), characters, written)
    }

    pub fn read_console_a(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        size: u32,
        read: u64,
        control: u64,
    ) -> Outcome<bool> {
        if control != 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        if handle != console::INPUT_HANDLE {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        let memory = &mut *context.memory;
        let line = context.state.crt_streams().console_line(size as usize);
        let length = line.len() as u32;
        if length != 0 {
            memory
                .write_bytes(buffer, &line)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        if read != 0 {
            memory
                .write_u32(read, length)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        Ok(true)
    }

    // Queries about the hosted process environment and the console identity.
    // The process environment is empty: no host variable passes through, so
    // every query misses, which is what an empty environment answers on
    // Windows rather than a stub.

    pub fn environment_variable_narrow(
        context: &mut ServiceContext<'_>,
        name: u64,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        environment_variable_impl(context, name, buffer, size, false)
    }

    pub fn environment_variable_wide(
        context: &mut ServiceContext<'_>,
        name: u64,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        environment_variable_impl(context, name, buffer, size, true)
    }

    /// The shared body of the narrow and wide environment queries: the answer
    /// is the value length without the terminator when it fits, the size it
    /// needs with the terminator when it does not.
    fn environment_variable_impl(
        context: &mut ServiceContext<'_>,
        name: u64,
        buffer: u64,
        size: u32,
        wide: bool,
    ) -> Outcome<u32> {
        let fault = crate::cpu::ExitReason::MemoryFault;
        let text = if wide {
            let mut units = Vec::new();
            loop {
                let unit = context
                    .memory
                    .read_u16(name + 2 * units.len() as u64)
                    .map_err(fault)?;
                if unit == 0 {
                    break;
                }
                units.push(unit);
                if units.len() > 32768 {
                    return context.state.fail(context.teb, ERROR_ENVVAR_NOT_FOUND, 0);
                }
            }
            String::from_utf16_lossy(&units)
        } else {
            read_narrow_string(context.memory, name)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())?
        };
        let value = match context.state.environment_variable_value(&text) {
            Some(value) if !value.is_empty() => value,
            _ => return context.state.fail(context.teb, ERROR_ENVVAR_NOT_FOUND, 0),
        };
        let units: Vec<u16> = value.encode_utf16().collect();
        let length = units.len() as u32;
        if length + 1 > size {
            return Ok(length + 1);
        }
        if wide {
            for (index, unit) in units.iter().enumerate() {
                context
                    .memory
                    .write_u16(buffer + 2 * index as u64, *unit)
                    .map_err(fault)?;
            }
            context
                .memory
                .write_u16(buffer + 2 * u64::from(length), 0)
                .map_err(fault)?;
        } else {
            context
                .memory
                .write_bytes(buffer, value.as_bytes())
                .map_err(fault)?;
            context
                .memory
                .write_u8(buffer + u64::from(length), 0)
                .map_err(fault)?;
        }
        Ok(length)
    }

    /// The hosted runtime has no console window: the answer is a null handle.
    pub fn console_window(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        Ok(0)
    }

    pub fn set_console_title_wide(context: &mut ServiceContext<'_>, title: u64) -> Outcome<bool> {
        if title == 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let units = read_wide_units(context.memory, title, -1)?;
        context.state.console().title = units;
        Ok(true)
    }

    pub fn console_title_wide(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        if buffer == 0 || size == 0 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let title = context.state.console().title.clone();
        let length = title.len() as u32;
        // What fits with its terminator; the answer is the full length even
        // then, so a caller can size its buffer and ask again.
        let room = size.saturating_sub(1) as usize;
        let copied = room.min(title.len());
        for (index, unit) in title[..copied].iter().enumerate() {
            context
                .memory
                .write_u16(buffer + 2 * index as u64, *unit)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        context
            .memory
            .write_u16(buffer + 2 * copied as u64, 0)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(length)
    }

    pub fn set_console_title_narrow(context: &mut ServiceContext<'_>, title: u64) -> Outcome<bool> {
        if title == 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let bytes = read_narrow_string(context.memory, title)?;
        // The console code page is UTF-8, so the narrow text is UTF-8.
        let text = String::from_utf8_lossy(&bytes);
        context.state.console().title = text.encode_utf16().collect();
        Ok(true)
    }

    pub fn console_title_narrow(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        if buffer == 0 || size == 0 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let title = context.state.console().title.clone();
        let bytes: Vec<u8> = String::from_utf16_lossy(&title).into_bytes();
        let length = bytes.len() as u32;
        let room = size.saturating_sub(1) as usize;
        let copied = room.min(bytes.len());
        context
            .memory
            .write_bytes(buffer, &bytes[..copied])
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        context
            .memory
            .write_u8(buffer + copied as u64, 0)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(length)
    }

    // What a hosted C program's startup code hands to `main` (#392).
    // `crt_arguments.rs` says what is documented, inferred and Xenora's choice.

    pub fn argc_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let mut arguments = context.state.crt_arguments();
        arguments.address(context.memory, crt_arguments::Variable::Argc)
    }

    pub fn argv_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let mut arguments = context.state.crt_arguments();
        arguments.address(context.memory, crt_arguments::Variable::Argv)
    }

    pub fn environ_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let mut arguments = context.state.crt_arguments();
        arguments.address(context.memory, crt_arguments::Variable::Environ)
    }

    pub fn configure_narrow_argv(context: &mut ServiceContext<'_>, mode: i32) -> Outcome<i32> {
        context
            .state
            .crt_arguments()
            .configure(context.memory, mode)
    }

    pub fn initialize_narrow_environment(context: &mut ServiceContext<'_>) -> Outcome<i32> {
        let entries = context.state.environment_block_entries();
        // The arguments guard is taken before the CRT environment's here and
        // at every other site that needs both, so no two locks ever order
        // against each other.
        let mut arguments = context.state.crt_arguments();
        let mut crt_environment = context
            .state
            .crt_environment
            .lock()
            .expect("crt environment");
        arguments.initialize_environment(context.memory, &entries, &mut crt_environment)
    }

    fn virtual_error_code(error: VirtualError) -> u32 {
        match error {
            VirtualError::InvalidParameter => ERROR_INVALID_PARAMETER,
            VirtualError::InvalidAddress => ERROR_INVALID_ADDRESS,
            VirtualError::OutOfMemory => ERROR_NOT_ENOUGH_MEMORY,
        }
    }

    pub(super) fn decode_virtual_protect(
        protect: u32,
        exec_error: u32,
    ) -> Result<(MemoryPermissions, bool), u32> {
        let guard = protect & PAGE_GUARD != 0;
        let base = protect & !PAGE_GUARD;
        match base {
            0x01 if !guard => Ok((MemoryPermissions::NO_ACCESS, false)),
            0x02 => Ok((MemoryPermissions::READ_ONLY, guard)),
            0x04 => Ok((MemoryPermissions::READ_WRITE, guard)),
            0x10 => Ok((
                MemoryPermissions {
                    read: false,
                    write: false,
                    execute: true,
                },
                guard,
            )),
            0x20 => Ok((MemoryPermissions::READ_EXECUTE, guard)),
            0x40 => Ok((MemoryPermissions::READ_WRITE_EXECUTE, guard)),
            0x80 => Err(exec_error),
            _ => Err(ERROR_INVALID_PARAMETER),
        }
    }

    fn virtual_alloc_common(
        context: &mut ServiceContext<'_>,
        requested: u64,
        size: u64,
        kind: u32,
        protect: u32,
        requirements: Option<(u64, u64, u64)>,
    ) -> Outcome<u64> {
        let state = context.state;
        if size == 0 {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let (permissions, guard) = match decode_virtual_protect(protect, ERROR_INVALID_PARAMETER) {
            Ok(decoded) => decoded,
            Err(error) => return state.fail(context.teb, error, 0),
        };
        let result = match kind {
            MEM_RESERVE => {
                if requested != 0 && requested < USER_MIN_ADDRESS {
                    Err(VirtualError::InvalidAddress)
                } else {
                    context
                        .memory
                        .virtual_reserve(requested, size, protect, requirements)
                }
            }
            MEM_COMMIT => {
                if requirements.is_some() {
                    Err(VirtualError::InvalidParameter)
                } else {
                    context
                        .memory
                        .virtual_commit(requested, size, permissions, guard)
                }
            }
            MEM_COMMIT_RESERVE => context.memory.virtual_reserve_and_commit(
                requested,
                size,
                protect,
                permissions,
                guard,
                requirements,
            ),
            _ => return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0),
        };
        match result {
            Ok(address) => Ok(address),
            Err(error) => state.fail(context.teb, virtual_error_code(error), 0),
        }
    }

    fn parse_virtual_alloc2_requirements(
        memory: &GuestMemory,
        ext_params: u64,
        param_count: u32,
    ) -> Result<Option<(u64, u64, u64)>, u32> {
        if param_count == 0 {
            return if ext_params == 0 {
                Ok(None)
            } else {
                Err(ERROR_INVALID_PARAMETER)
            };
        }
        if ext_params == 0 || param_count > 64 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let mut requirements: Option<(u64, u64, u64)> = None;
        for index in 0..u64::from(param_count) {
            let Some(entry) = index
                .checked_mul(16)
                .and_then(|off| ext_params.checked_add(off))
            else {
                return Err(ERROR_INVALID_PARAMETER);
            };
            if !memory.can_read(entry, 16) {
                return Err(ERROR_INVALID_PARAMETER);
            }
            let raw_type = memory
                .read_u64(entry)
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
            let value = memory
                .read_u64(entry + 8)
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
            if (raw_type >> 8) != 0 {
                return Err(ERROR_INVALID_PARAMETER);
            }
            match raw_type & 0xff {
                1 => {
                    if requirements.is_some() || value == 0 || !memory.can_read(value, 24) {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    let lowest = memory
                        .read_u64(value)
                        .map_err(|_| ERROR_INVALID_PARAMETER)?;
                    let highest = memory
                        .read_u64(value + 8)
                        .map_err(|_| ERROR_INVALID_PARAMETER)?;
                    let alignment = memory
                        .read_u64(value + 16)
                        .map_err(|_| ERROR_INVALID_PARAMETER)?;
                    if alignment != 0
                        && (alignment < ALLOCATION_GRANULARITY || !alignment.is_power_of_two())
                    {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if lowest != 0 && lowest < USER_MIN_ADDRESS {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if highest != 0 && highest < lowest {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if lowest >= USER_MAX_END {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    let clamped_highest = highest.min(USER_MAX_END - 1);
                    requirements = Some((lowest, clamped_highest, alignment));
                }
                _ => return Err(ERROR_INVALID_PARAMETER),
            }
        }
        Ok(requirements)
    }

    pub fn virtual_alloc(
        context: &mut ServiceContext<'_>,
        requested: u64,
        size: u64,
        kind: u32,
        protect: u32,
    ) -> Outcome<u64> {
        virtual_alloc_common(context, requested, size, kind, protect, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn virtual_alloc2(
        context: &mut ServiceContext<'_>,
        process: u64,
        base_address: u64,
        size: u64,
        kind: u32,
        protect: u32,
        extended_parameters: u64,
        parameter_count: u32,
    ) -> Outcome<u64> {
        if process != 0 && process != CURRENT_PROCESS {
            let teb = context.teb;
            let error = {
                let objects = context.state.objects.lock().expect("guest object state");
                match objects.handles.get(&process) {
                    Some(GuestObject::Process | GuestObject::ChildProcess { .. }) => {
                        ERROR_NOT_SUPPORTED
                    }
                    _ => ERROR_INVALID_HANDLE,
                }
            };
            return context.state.fail(teb, error, 0);
        }
        let requirements = match parse_virtual_alloc2_requirements(
            context.memory,
            extended_parameters,
            parameter_count,
        ) {
            Ok(parsed) => parsed,
            Err(error) => return context.state.fail(context.teb, error, 0),
        };
        virtual_alloc_common(context, base_address, size, kind, protect, requirements)
    }

    pub fn virtual_free(
        context: &mut ServiceContext<'_>,
        address: u64,
        size: u64,
        kind: u32,
    ) -> Outcome<bool> {
        let state = context.state;
        let result = match kind {
            0x8002 if std::env::var_os("XENORA_CXXVI_PLACEHOLDERS").is_some() => {
                let result = context.memory.cxxvi_split_placeholder(address, size);
                eprintln!(
                    "[phoenix-cxxvi] split base={:#x} size={:#x} result={:?}",
                    address, size, result
                );
                result
            }
            MEM_RELEASE => context.memory.virtual_release(address, size),
            MEM_DECOMMIT => context.memory.virtual_decommit(address, size),
            _ => return state.fail(context.teb, ERROR_INVALID_PARAMETER, false),
        };
        match result {
            Ok(()) => Ok(true),
            Err(error) => state.fail(context.teb, virtual_error_code(error), false),
        }
    }

    pub(super) fn protect_value(permissions: MemoryPermissions) -> u32 {
        match (permissions.read, permissions.write, permissions.execute) {
            (false, false, false) => 0x01,
            (true, false, false) => 0x02,
            (true, true, false) => 0x04,
            (false, false, true) => 0x10,
            (true, false, true) => 0x20,
            (true, true, true) => 0x40,
            // Xenora never creates write-only regions.
            _ => 0,
        }
    }

    fn protection_failure<T>(
        context: &ServiceContext<'_>,
        error: ProtectionError,
        value: T,
    ) -> Outcome<T> {
        let error = match error {
            ProtectionError::Unmapped(_) => ERROR_INVALID_ADDRESS,
            ProtectionError::CrossesAllocations | ProtectionError::Overflow => {
                ERROR_INVALID_PARAMETER
            }
            ProtectionError::UnsupportedAllocation => ERROR_NOT_SUPPORTED,
        };
        context.state.fail(context.teb, error, value)
    }

    /// Change protection of committed pages, including one-shot `PAGE_GUARD`.
    pub fn virtual_protect(
        context: &mut ServiceContext<'_>,
        address: u64,
        size: u64,
        protect: u32,
        old: OutPtr<4>,
    ) -> Outcome<bool> {
        let state = context.state;
        if size == 0 || old.0 == 0 {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let (permissions, guard) = match decode_virtual_protect(protect, ERROR_NOT_SUPPORTED) {
            Ok(decoded) => decoded,
            Err(error) => return state.fail(context.teb, error, false),
        };
        let Some(last) = address.checked_add(size - 1) else {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        };
        let start = address & !(PAGE_SIZE - 1);
        let Some(end) = last
            .checked_add(1)
            .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE))
        else {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        };
        let (previous, previous_guard) = match context
            .memory
            .validate_committed_protection_range_with_guard(start, end)
        {
            Ok(previous) => previous,
            Err(error) => return protection_failure(context, error, false),
        };
        if !context.memory.can_write(old.0, 4) {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, false);
        }
        let previous_bits = protect_value(previous) | if previous_guard { PAGE_GUARD } else { 0 };
        // The old protection must be written before changing the pages: the
        // output variable is allowed to lie inside the range being made
        // inaccessible. Validation cannot become stale while this call owns
        // the guest memory, so the protection change cannot fail afterwards.
        if context
            .memory
            .write_bytes(old.0, &previous_bits.to_le_bytes())
            .is_err()
        {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, false);
        }
        match context
            .memory
            .protect_committed_range_with_guard(start, end, permissions, guard)
        {
            Ok(_) => {}
            Err(error) => return protection_failure(context, error, false),
        }
        Ok(true)
    }

    /// Query committed, reserved, mapped, or free virtual address ranges.
    pub fn virtual_query(
        context: &mut ServiceContext<'_>,
        address: u64,
        information: OutPtr<48>,
        length: u64,
    ) -> Outcome<u64> {
        let state = context.state;
        if length == 0 {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let Some(region) = context.memory.query_memory(address) else {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, 0);
        };
        let take = usize::try_from(length.min(48)).unwrap_or(48);
        if !context.memory.can_write(information.0, take) {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, 0);
        }
        let bytes = region.to_win64_bytes();
        if context
            .memory
            .write_bytes(information.0, &bytes[..take])
            .is_err()
        {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, 0);
        }
        Ok(take as u64)
    }

    /// The guest MXCSR is not visible to a service, so results use the default
    /// rounding and raise no guest flags; the registry marks them partial.
    const DEFAULT_MXCSR: u32 = crate::cpu::Mxcsr::RESET;

    pub fn sqrt(_: &mut ServiceContext<'_>, x: Float64) -> Outcome<Float64> {
        let control = Control::from_mxcsr(DEFAULT_MXCSR);
        Ok(Float64(square_root(F64, x.0, &control).bits))
    }

    pub fn sqrtf(_: &mut ServiceContext<'_>, x: Float32) -> Outcome<Float32> {
        let control = Control::from_mxcsr(DEFAULT_MXCSR);
        let bits = square_root(F32, u64::from(x.0), &control).bits;
        Ok(Float32(bits as u32))
    }

    pub fn fabs(_: &mut ServiceContext<'_>, x: Float64) -> Outcome<Float64> {
        Ok(Float64(x.0 & !(1 << 63)))
    }

    pub fn fabsf(_: &mut ServiceContext<'_>, x: Float32) -> Outcome<Float32> {
        Ok(Float32(x.0 & !(1 << 31)))
    }

    // What a C program's startup code configures (#382). Each value is
    // recorded and returned; `crt_startup.rs` says what does not act on it.

    pub fn set_app_type(context: &mut ServiceContext<'_>, kind: i32) -> Outcome<()> {
        context.state.crt_startup().set_app_type(kind);
        Ok(())
    }

    /// The CRT process-id query reads the same identity as the Win32 one:
    /// xenora runs exactly one guest process per invocation, so the id is
    /// stable for the process lifetime.
    pub fn crt_getpid(context: &mut ServiceContext<'_>) -> Outcome<i32> {
        Ok(context.state.process_id as i32)
    }

    pub fn set_new_mode(context: &mut ServiceContext<'_>, mode: i32) -> Outcome<i32> {
        let previous = context.state.crt_startup().set_new_mode(mode);
        match previous {
            Some(previous) => Ok(previous),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                Ok(-1)
            }
        }
    }

    pub fn configure_thread_locale(context: &mut ServiceContext<'_>, request: i32) -> Outcome<i32> {
        let previous = context.state.crt_startup().configure_thread_locale(request);
        match previous {
            Some(previous) => Ok(previous),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                Ok(-1)
            }
        }
    }

    pub fn set_user_math_error(context: &mut ServiceContext<'_>, handler: u64) -> Outcome<()> {
        context.state.crt_startup().set_user_math_error(handler);
        Ok(())
    }

    // The legacy CRT's way into the same startup state (#632). `__getmainargs`
    // is how the statically linked startup of a msvcrt-linked program reaches
    // the arguments; the answers are the same table the modern configuration
    // builds, copied through the caller's pointers.

    pub fn getmainargs(
        context: &mut ServiceContext<'_>,
        argc: u64,
        argv: u64,
        envp: u64,
        dowildcard: i32,
        _start_info: u64,
    ) -> Outcome<i32> {
        if argc == 0 || argv == 0 || envp == 0 {
            crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
            return Ok(-1);
        }
        let fault = crate::cpu::ExitReason::MemoryFault;
        let mut arguments = context.state.crt_arguments();
        // A nonzero `dowildcard` asks for wildcard expansion. Xenora does not
        // expand either way, as `_configure_narrow_argv` already documents:
        // the two modes build the same table.
        let mode = if dowildcard == 0 { 1 } else { 2 };
        arguments.configure(context.memory, mode)?;
        let entries = context.state.environment_block_entries();
        let mut crt_environment = context
            .state
            .crt_environment
            .lock()
            .expect("crt environment");
        arguments.initialize_environment(context.memory, &entries, &mut crt_environment)?;
        let count_address = arguments.address(context.memory, crt_arguments::Variable::Argc)?;
        let argv_address = arguments.address(context.memory, crt_arguments::Variable::Argv)?;
        let environ_address =
            arguments.address(context.memory, crt_arguments::Variable::Environ)?;
        let count = context.memory.read_u32(count_address).map_err(fault)?;
        let table = context.memory.read_u64(argv_address).map_err(fault)?;
        let environment = context.memory.read_u64(environ_address).map_err(fault)?;
        context.memory.write_u32(argc, count).map_err(fault)?;
        context.memory.write_u64(argv, table).map_err(fault)?;
        context.memory.write_u64(envp, environment).map_err(fault)?;
        Ok(0)
    }

    /// The legacy CRT's largest multibyte character in the C locale: one
    /// byte, coherent with the byte-oriented narrow conversions of the C
    /// locale documented in `crt_wide.rs`.
    pub fn mb_cur_max_legacy(_: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(1)
    }

    /// `_amsg_exit` ends the process after a runtime error. Partial: the
    /// message the CRT writes is not modelled.
    pub fn amsg_exit(context: &mut ServiceContext<'_>, code: i32) -> Outcome<()> {
        Err(crate::cpu::ExitReason::ProcessExit(
            context.state.exit_process(code as u32),
        ))
    }

    pub fn set_invalid_parameter_handler(
        context: &mut ServiceContext<'_>,
        handler: u64,
    ) -> Outcome<u64> {
        Ok(context
            .state
            .crt_startup()
            .set_invalid_parameter_handler(handler))
    }

    pub fn file_mode_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        context
            .state
            .crt_startup()
            .file_mode_address(context.memory, 0)
    }

    /// `_set_fmode` answers zero after writing the shared process `_fmode`
    /// cell. An unsupported mode keeps that cell untouched, sets `errno` to
    /// `EINVAL` and returns `EINVAL`; the invalid-parameter callback path is
    /// deliberately not modelled.
    pub fn set_file_mode(context: &mut ServiceContext<'_>, mode: i32) -> Outcome<i32> {
        match context
            .state
            .crt_startup()
            .set_file_mode(context.memory, mode)?
        {
            Some(()) => Ok(0),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                Ok(crt::EINVAL as i32)
            }
        }
    }

    pub fn commit_mode_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        context
            .state
            .crt_startup()
            .file_mode_address(context.memory, 1)
    }

    pub fn signal(context: &mut ServiceContext<'_>, signal: i32, handler: u64) -> Outcome<u64> {
        let previous = context.state.crt_startup().signal(signal, handler);
        match previous {
            Some(previous) => Ok(previous),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                // SIG_ERR is (void (*)(int))-1.
                Ok(u64::MAX)
            }
        }
    }

    pub fn set_unhandled_exception_filter(
        context: &mut ServiceContext<'_>,
        filter: u64,
    ) -> Outcome<u64> {
        // Kept with the guest memory, where the exception dispatcher that
        // calls it at the end of an unhandled search can reach it.
        Ok(std::mem::replace(
            &mut context.memory.unhandled_filter,
            filter,
        ))
    }

    // The Universal C runtime services that a C++ guest's runtime imports.
    // Their implementations are in `crt.rs` and `crt_streams.rs`.
    pub use super::crt::{_lock_file, _unlock_file, fputc, localeconv, mbrtowc, strerror, wcrtomb};

    // The C time services of package 5 of #459. `crt_clock.rs` documents
    // the UTC clock they share.
    pub fn _gmtime64(context: &mut ServiceContext<'_>, time: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .break_time(context.memory, context.teb, time)
    }

    pub fn _mktime64(context: &mut ServiceContext<'_>, tm: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .compose_time(context.memory, context.teb, tm)
    }

    pub fn asctime(context: &mut ServiceContext<'_>, tm: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .ascii_time(context.memory, context.teb, tm)
    }

    pub fn _ctime64(context: &mut ServiceContext<'_>, time: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .ascii_clock(context.memory, context.teb, time)
    }

    pub fn asctime_s(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        tm: u64,
    ) -> Outcome<u32> {
        context
            .state
            .crt_clock()
            .ascii_time_s(context.memory, context.teb, buffer, size, tm)
            .map(|value| value as u32)
    }

    pub fn _ctime64_s(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        time: u64,
    ) -> Outcome<u32> {
        context
            .state
            .crt_clock()
            .ascii_clock_s(context.memory, context.teb, buffer, size, time)
            .map(|value| value as u32)
    }

    pub fn strftime(
        context: &mut ServiceContext<'_>,
        out: u64,
        size: u64,
        format: u64,
        tm: u64,
    ) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .format_time(context.memory, context.teb, out, size, format, tm)
    }

    pub fn clock(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        // `clock` counts in units of CLOCKS_PER_SEC, 1000; the performance
        // count is in 100-nanosecond ticks, so ten thousand of them are
        // one of its units.
        Ok(context.state.clock.performance_count() / 10_000)
    }

    pub fn _difftime64(
        _context: &mut ServiceContext<'_>,
        time1: u64,
        time2: u64,
    ) -> Outcome<Float64> {
        Ok(Float64(
            (time1 as i64 as f64 - time2 as i64 as f64).to_bits(),
        ))
    }

    pub fn file_time_to_local_file_time(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u32> {
        super::nls::handlers::file_time_to_local_file_time(context, input, output)
    }

    // The wide-character conversions and classification of package 6 of
    // #459. `crt_wide.rs` documents the C locale's identity encoding they
    // convert in.
    pub fn mbtowc(
        context: &mut ServiceContext<'_>,
        wide: u64,
        text: u64,
        count: u64,
    ) -> Outcome<i32> {
        crt_wide::multibyte_to_wide(context.memory, context.teb, wide, text, count)
            .map(|value| value as i32)
    }

    pub fn wctomb(context: &mut ServiceContext<'_>, text: u64, wide: u32) -> Outcome<i32> {
        crt_wide::wide_to_multibyte(context.memory, context.teb, text, u64::from(wide))
            .map(|value| value as i32)
    }

    pub fn mblen(context: &mut ServiceContext<'_>, text: u64, count: u64) -> Outcome<i32> {
        crt_wide::multibyte_length(context.memory, context.teb, text, count)
            .map(|value| value as i32)
    }

    pub fn mbstowcs(
        context: &mut ServiceContext<'_>,
        wide: u64,
        text: u64,
        count: u64,
    ) -> Outcome<u64> {
        crt_wide::multibyte_string_to_wide(context.memory, context.teb, wide, text, count)
    }

    pub fn wcstombs(
        context: &mut ServiceContext<'_>,
        text: u64,
        wide: u64,
        count: u64,
    ) -> Outcome<u64> {
        crt_wide::wide_string_to_multibyte(context.memory, context.teb, text, wide, count)
    }

    pub fn mbsrtowcs(
        context: &mut ServiceContext<'_>,
        wide: u64,
        source: u64,
        count: u64,
        _state: u64,
    ) -> Outcome<u64> {
        crt_wide::mbsrtowcs(context.memory, context.teb, wide, source, count)
    }

    pub fn wcsrtombs(
        context: &mut ServiceContext<'_>,
        text: u64,
        source: u64,
        count: u64,
        _state: u64,
    ) -> Outcome<u64> {
        crt_wide::wcsrtombs(context.memory, context.teb, text, source, count)
    }

    pub fn iswalpha(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswalpha(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswdigit(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswdigit(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswalnum(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswalnum(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswlower(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswlower(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswupper(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswupper(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswspace(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswspace(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn towlower(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<u32> {
        crt_wide::towlower(context.memory, context.teb, u64::from(wide)).map(|value| value as u32)
    }

    pub fn towupper(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<u32> {
        crt_wide::towupper(context.memory, context.teb, u64::from(wide)).map(|value| value as u32)
    }

    pub fn iswctype(context: &mut ServiceContext<'_>, wide: u32, mask: u32) -> Outcome<i32> {
        crt_wide::iswctype(
            context.memory,
            context.teb,
            u64::from(wide),
            u64::from(mask),
        )
        .map(|value| value as i32)
    }

    pub fn wcsncat(
        context: &mut ServiceContext<'_>,
        start: u64,
        end: u64,
        count: u64,
    ) -> Outcome<u64> {
        crt_wide::wcsncat(context.memory, context.teb, start, end, count)
    }

    // The narrow ctype.h of the C locale, `atoi` and `atof` (#459 measured
    // gap): `crt_ctype.rs` documents the honest edges.
    pub fn isalpha(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isalpha(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isdigit(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isdigit(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isalnum(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isalnum(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn islower(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::islower(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isupper(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isupper(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isspace(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isspace(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn ispunct(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::ispunct(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn iscntrl(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::iscntrl(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isprint(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isprint(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isgraph(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isgraph(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isblank(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isblank(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isxdigit(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isxdigit(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn tolower(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::tolower(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn toupper(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::toupper(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn atoi(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        crt_ctype::atoi(context.memory, context.teb, text).map(|value| value as u32 as i32)
    }

    pub fn atof(context: &mut ServiceContext<'_>, text: u64) -> Outcome<Float64> {
        crt_ctype::atof(context.memory, context.teb, text).map(Float64)
    }

    pub fn wcscpy(context: &mut ServiceContext<'_>, start: u64, end: u64) -> Outcome<u64> {
        crt_wide::wcscpy(context.memory, start, end)
    }

    pub fn _wcsnicmp(
        context: &mut ServiceContext<'_>,
        first: u64,
        second: u64,
        count: u64,
    ) -> Outcome<i32> {
        match crt_wide::wcsnicmp(context.memory, first, second, count) {
            Ok(value) => Ok(value as u32 as i32),
            Err(reason) => Err(reason),
        }
    }

    /// `_strdup` is the narrow form of `_wcsdup`: a copy of the string the
    /// CRT heap owns, as the CRT hands out.
    pub fn _strdup(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        let mut bytes = Vec::new();
        let mut at = text;
        loop {
            let byte = context
                .memory
                .read_u8(at)
                .map_err(ExitReason::MemoryFault)?;
            bytes.push(byte);
            if byte == 0 {
                break;
            }
            at = at.checked_add(1).ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?;
            if bytes.len() > 65_536 {
                return Ok(0);
            }
        }
        let copy = context
            .memory
            .map_heap_allocation(crate::memory::PROCESS_HEAP, bytes.len())
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_bytes(copy, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        Ok(copy)
    }

    pub fn _wcsdup(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        crt_wide::wcsdup(context.memory, context.teb, text)
    }

    // The rest of math.h (#468); `crt_math.rs` says which are exact.
    pub use super::crt_math::{
        acos, acosf, asin, asinf, atan, atan2, atan2f, atanf, cbrt, cbrtf, ceil, ceilf, copysign,
        cos, cosf, cosh, dtest, erf, erff, exp, exp2, exp2f, expf, expm1, fdim, fdsign, fdtest,
        floor, floorf, fmax, fmin, fmod, fmodf, frexp, hypot, ldexp, llround, log, log1p, log2,
        log2f, log10, log10f, logf, lround, lroundf, modf, modff, nearbyint, nextafterf,
        nexttowardf, pow, powf, remainder, remainderf, rint, round, roundf, sin, sinf, sinh, sinhf,
        tan, tanf, tanh, tgamma, trunc,
    };

    pub fn release_srw_lock_shared(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::release_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Shared,
        )
    }

    pub fn try_acquire_srw_lock_exclusive(
        context: &mut ServiceContext<'_>,
        lock: u64,
    ) -> Outcome<u32> {
        Ok(u32::from(super::synch::try_acquire_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Exclusive,
        )?))
    }

    pub fn acquire_srw_lock_exclusive(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::acquire_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Exclusive,
        )
        .map(|_| ())
    }

    pub fn initialize_srw_lock(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::initialize_srw(context.state, context.memory, lock)
    }

    pub fn acquire_srw_lock_shared(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::acquire_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Shared,
        )
        .map(|_| ())
    }

    pub fn try_acquire_srw_lock_shared(
        context: &mut ServiceContext<'_>,
        lock: u64,
    ) -> Outcome<u32> {
        Ok(u32::from(super::synch::try_acquire_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Shared,
        )?))
    }

    pub fn release_srw_lock_exclusive(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::release_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Exclusive,
        )
    }

    pub fn delete_critical_section(context: &mut ServiceContext<'_>, section: u64) -> Outcome<()> {
        super::synch::delete_critical_section(context.state, section)
    }

    pub fn initialize_critical_section_ex(
        context: &mut ServiceContext<'_>,
        section: u64,
        spin: u32,
        flags: u32,
    ) -> Outcome<u32> {
        super::synch::initialize_critical_section_ex(
            context.state,
            context.memory,
            context.teb,
            section,
            spin,
            flags,
        )
    }

    pub fn enter_critical_section(context: &mut ServiceContext<'_>, section: u64) -> Outcome<()> {
        super::synch::enter_critical_section(context.state, context.memory, context.teb, section)
    }

    pub fn initialize_critical_section(
        context: &mut ServiceContext<'_>,
        section: u64,
    ) -> Outcome<()> {
        super::synch::initialize_critical_section(context.state, context.memory, section)
    }

    pub fn leave_critical_section(context: &mut ServiceContext<'_>, section: u64) -> Outcome<()> {
        super::synch::leave_critical_section(context.state, context.memory, context.teb, section)
    }

    pub fn try_enter_critical_section(
        context: &mut ServiceContext<'_>,
        section: u64,
    ) -> Outcome<u32> {
        super::synch::try_enter_critical_section(
            context.state,
            context.memory,
            context.teb,
            section,
        )
    }

    pub fn initialize_critical_section_and_spin_count(
        context: &mut ServiceContext<'_>,
        section: u64,
        spin: u32,
    ) -> Outcome<u32> {
        super::synch::initialize_critical_section_and_spin_count(
            context.state,
            context.memory,
            context.teb,
            section,
            spin,
        )
    }

    pub fn set_critical_section_spin_count(
        context: &mut ServiceContext<'_>,
        section: u64,
        spin: u32,
    ) -> Outcome<u32> {
        super::synch::set_critical_section_spin_count(context.state, context.memory, section, spin)
    }

    pub fn wait_for_single_object(
        context: &mut ServiceContext<'_>,
        handle: u64,
        timeout: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_single(
            context.state,
            context.memory,
            context.teb,
            handle,
            timeout,
            0,
            false,
        )
    }

    pub fn signal_and_wait(
        context: &mut ServiceContext<'_>,
        signal: u64,
        wait: u64,
        timeout: u32,
        alertable: u32,
    ) -> Outcome<u32> {
        super::events::signal_object_and_wait(
            context.state,
            context.teb,
            signal,
            wait,
            timeout,
            alertable,
        )
    }

    pub fn wait_for_multiple_objects_ex(
        context: &mut ServiceContext<'_>,
        count: u32,
        address: u64,
        all: u32,
        timeout: u32,
        alertable: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_multiple(
            context.state,
            context.memory,
            context.teb,
            count,
            address,
            all,
            timeout,
            alertable,
            true,
        )
    }

    pub fn wait_for_single_object_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        timeout: u32,
        alertable: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_single(
            context.state,
            context.memory,
            context.teb,
            handle,
            timeout,
            alertable,
            true,
        )
    }

    pub fn wait_for_multiple_objects(
        context: &mut ServiceContext<'_>,
        count: u32,
        address: u64,
        all: u32,
        timeout: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_multiple(
            context.state,
            context.memory,
            context.teb,
            count,
            address,
            all,
            timeout,
            0,
            false,
        )
    }

    pub fn yarn_copy_ctor_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_ctor_wide_typed(context.memory, object, source_object)
    }

    pub fn yarn_pointer_assign_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_assign_wide_typed(context.memory, object, source)
    }

    pub fn yarn_dtor_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_dtor_wide_typed(context.memory, object)
    }

    pub fn yarn_default_ctor_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_default_ctor_narrow_typed(context.memory, object)
    }

    pub fn yarn_pointer_ctor_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_ctor_wide_typed(context.memory, object, source)
    }

    pub fn yarn_copy_assign_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_assign_wide_typed(context.memory, object, source_object)
    }

    pub fn yarn_tidy_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_tidy_narrow_typed(context.memory, object)
    }

    pub fn yarn_tidy_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_tidy_wide_typed(context.memory, object)
    }

    pub fn yarn_pointer_ctor_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_ctor_narrow_typed(context.memory, object, source)
    }

    pub fn yarn_pointer_assign_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_assign_narrow_typed(context.memory, object, source)
    }

    pub fn yarn_empty_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_empty_wide_typed(context.memory, object)
    }

    pub fn yarn_dtor_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_dtor_narrow_typed(context.memory, object)
    }

    pub fn yarn_c_str_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_c_str_narrow_typed(context.memory, object)
    }

    pub fn yarn_c_str_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_c_str_wide_typed(context.memory, object)
    }

    pub fn yarn_copy_assign_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_assign_narrow_typed(context.memory, object, source_object)
    }

    pub fn yarn_copy_ctor_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_ctor_narrow_typed(context.memory, object, source_object)
    }

    pub fn yarn_default_ctor_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_default_ctor_wide_typed(context.memory, object)
    }

    pub fn yarn_empty_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_empty_narrow_typed(context.memory, object)
    }

    pub fn basic_ios_clear(context: &mut ServiceContext<'_>, ios: u64, bits: u32) -> Outcome<u64> {
        super::msvc_stl::basic_ios_clear_typed(context.memory, ios, bits)
    }

    pub fn ios_fail(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_fail_typed(context.memory, ios)
    }

    pub fn ios_exceptions_set(
        context: &mut ServiceContext<'_>,
        ios: u64,
        mask: u32,
    ) -> Outcome<u64> {
        super::msvc_stl::ios_exceptions_set_typed(context.memory, ios, mask)
    }

    pub fn ios_base_clear(context: &mut ServiceContext<'_>, ios: u64, bits: u32) -> Outcome<u64> {
        super::msvc_stl::ios_base_clear_typed(context.memory, ios, bits)
    }

    pub fn ios_good(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_good_typed(context.memory, ios)
    }

    pub fn basic_ios_setstate(
        context: &mut ServiceContext<'_>,
        ios: u64,
        bits: u32,
    ) -> Outcome<u64> {
        super::msvc_stl::basic_ios_setstate_typed(context.memory, ios, bits)
    }

    pub fn ios_exceptions_get(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_exceptions_get_typed(context.memory, ios)
    }

    pub fn ios_bad(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_bad_typed(context.memory, ios)
    }

    pub fn ios_rdstate(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_rdstate_typed(context.memory, ios)
    }

    pub fn ios_base_setstate(
        context: &mut ServiceContext<'_>,
        ios: u64,
        bits: u32,
    ) -> Outcome<u64> {
        super::msvc_stl::ios_base_setstate_typed(context.memory, ios, bits)
    }

    pub fn ios_eof(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_eof_typed(context.memory, ios)
    }

    pub fn facet_incref(context: &mut ServiceContext<'_>, facet: u64) -> Outcome<u64> {
        super::msvc_stl::facet_incref_typed(context.memory, facet)
    }

    pub fn facet_decref(context: &mut ServiceContext<'_>, facet: u64) -> Outcome<u64> {
        super::msvc_stl::facet_decref_typed(context.memory, facet)
    }

    pub fn ctype_do_widen(
        _context: &mut ServiceContext<'_>,
        _facet: u64,
        narrow: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::ctype_do_widen_typed(narrow)
    }

    pub fn sb_wide_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_ctor_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_showmanyc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_showmanyc_typed(context.state, context.memory, object)
    }

    pub fn sb_narrow_getloc(
        context: &mut ServiceContext<'_>,
        object: u64,
        result: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_narrow_getloc_typed(context.state, context.memory, object, result)
    }

    pub fn sb_overflow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_overflow_typed(context.state, context.memory, object)
    }

    pub fn sb_setbuf(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setbuf_typed(context.state, context.memory, object, buffer, count)
    }

    pub fn sb_pptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pptr_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_dtor_typed(context.state, context.memory, object)
    }

    pub fn sb_lock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_lock_typed(context.state, context.memory, object)
    }

    pub fn sb_epptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_epptr_typed(context.state, context.memory, object)
    }

    pub fn sb_showmanyc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_showmanyc_typed(context.state, context.memory, object)
    }

    pub fn sb_eback(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_eback_typed(context.state, context.memory, object)
    }

    pub fn sb_imbue(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_imbue_typed(context.state, context.memory, object)
    }

    pub fn sb_gninc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gninc_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_xsgetn(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_xsgetn_typed(context.state, context.memory, object)
    }

    pub fn sb_gptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gptr_typed(context.state, context.memory, object)
    }

    pub fn sb_seekpos(
        context: &mut ServiceContext<'_>,
        object: u64,
        result: u64,
        a: u64,
        b: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_seekpos_typed(context.state, context.memory, object, result, a, b)
    }

    pub fn sb_pninc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pninc_typed(context.state, context.memory, object)
    }

    pub fn sb_sync(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_sync_typed(context.state, context.memory, object)
    }

    pub fn sb_gnpreinc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gnpreinc_typed(context.state, context.memory, object)
    }

    pub fn sb_gnavail(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gnavail_typed(context.state, context.memory, object)
    }

    pub fn sb_unlock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_unlock_typed(context.state, context.memory, object)
    }

    pub fn sb_gbump(context: &mut ServiceContext<'_>, object: u64, offset: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gbump_typed(context.state, context.memory, object, offset)
    }

    pub fn sb_setp3(
        context: &mut ServiceContext<'_>,
        object: u64,
        first: u64,
        next: u64,
        last: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setp3_typed(
            context.state,
            context.memory,
            object,
            first,
            next,
            last,
        )
    }

    pub fn sb_gndec(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gndec_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_lock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_lock_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_pninc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_pninc_typed(context.state, context.memory, object)
    }

    pub fn sb_egptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_egptr_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_unlock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_unlock_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_uflow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_uflow_typed(context.state, context.memory, object)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn sb_init_fields(
        context: &mut ServiceContext<'_>,
        object: u64,
        gf: u64,
        gn: u64,
        gc: u64,
        pf: u64,
        pn: u64,
        pc: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_init_fields_typed(
            context.state,
            context.memory,
            object,
            gf,
            gn,
            gc,
            pf,
            pn,
            pc,
        )
    }

    pub fn sb_wide_xsputn(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_xsputn_typed(
            context.state,
            context.memory,
            object,
            buffer,
            count,
        )
    }

    pub fn sb_pbase(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pbase_typed(context.state, context.memory, object)
    }

    pub fn sb_pbackfail(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pbackfail_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_imbue(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_imbue_typed(context.state, context.memory, object)
    }

    pub fn sb_seekoff(
        context: &mut ServiceContext<'_>,
        object: u64,
        result: u64,
        a: u64,
        b: u64,
        c: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_seekoff_typed(
            context.state,
            context.memory,
            object,
            result,
            a,
            b,
            c,
        )
    }

    pub fn sb_setp2(
        context: &mut ServiceContext<'_>,
        object: u64,
        first: u64,
        last: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setp2_typed(context.state, context.memory, object, first, last)
    }

    pub fn sb_setg(
        context: &mut ServiceContext<'_>,
        object: u64,
        first: u64,
        next: u64,
        last: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setg_typed(
            context.state,
            context.memory,
            object,
            first,
            next,
            last,
        )
    }

    pub fn sb_init(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_init_typed(context.state, context.memory, object)
    }

    pub fn sb_pbump(context: &mut ServiceContext<'_>, object: u64, offset: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pbump_typed(context.state, context.memory, object, offset)
    }

    pub fn sb_underflow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_underflow_typed(context.state, context.memory, object)
    }

    pub fn sb_pnavail(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pnavail_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_setbuf(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_setbuf_typed(
            context.state,
            context.memory,
            object,
            buffer,
            count,
        )
    }

    pub fn sb_wide_sputc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_sputc_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_sync(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_sync_typed(context.state, context.memory, object)
    }

    pub fn crt_strnlen(context: &mut ServiceContext<'_>, text: u64, bound: u64) -> Outcome<u64> {
        super::crt::crt_strnlen(context.memory, text, bound)
    }

    pub fn crt_wcscmp(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_wcscmp(context.memory, left, right)
    }

    pub fn crt_wcsncmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        bound: u64,
    ) -> Outcome<u64> {
        super::crt::crt_wcsncmp(context.memory, left, right, bound)
    }

    pub fn crt_memmove(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memcpy(context.memory, dest, source, count)
    }

    pub fn crt_memcpy(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memcpy(context.memory, dest, source, count)
    }

    pub fn crt_memset(
        context: &mut ServiceContext<'_>,
        dest: u64,
        value: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memset(context.memory, dest, value, count)
    }

    pub fn crt_strlen(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strlen(context.memory, text)
    }

    pub fn crt_strncmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        bound: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strncmp(context.memory, left, right, bound)
    }

    pub fn crt_memcmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memcmp(context.memory, left, right, count)
    }

    pub fn crt_strcmp(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_strcmp(context.memory, left, right)
    }

    pub fn crt_wcslen(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_wcslen(context.memory, text)
    }

    pub fn crt_wcsnlen(context: &mut ServiceContext<'_>, text: u64, bound: u64) -> Outcome<u64> {
        super::crt::crt_wcsnlen(context.memory, text, bound)
    }

    pub fn crt_realloc(context: &mut ServiceContext<'_>, address: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_realloc(context.memory, teb, address, size)
    }

    pub fn crt_calloc(context: &mut ServiceContext<'_>, count: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_calloc(context.memory, teb, count, size)
    }

    pub fn crt_free(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        super::crt::crt_free(context.memory, address)
    }

    pub fn crt_malloc(context: &mut ServiceContext<'_>, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_malloc(context.memory, teb, size)
    }

    pub fn query_unbiased_interrupt_time(
        context: &mut ServiceContext<'_>,
        out: u64,
    ) -> Outcome<u64> {
        super::sysinfo::query_unbiased_interrupt_time_typed(context.state, context.memory, out)
    }

    pub fn system_time_to_filetime(
        context: &mut ServiceContext<'_>,
        system_time: u64,
        filetime: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::system_time_to_filetime_typed(
            context.state,
            context.memory,
            teb,
            system_time,
            filetime,
        )
    }

    pub fn filetime_to_system_time(
        context: &mut ServiceContext<'_>,
        filetime: u64,
        system_time: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::filetime_to_system_time_typed(
            context.state,
            context.memory,
            teb,
            filetime,
            system_time,
        )
    }

    pub fn get_computer_name_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_computer_name_a_typed(context.state, context.memory, teb, buffer, size)
    }

    pub fn global_memory_status_ex(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::global_memory_status_ex_typed(context.state, context.memory, teb, address)
    }

    pub fn get_version_ex_a(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_version_ex_a_typed(context.state, context.memory, teb, address)
    }

    pub fn get_logical_processor_information(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_logical_processor_information_typed(
            context.state,
            context.memory,
            teb,
            buffer,
            size,
        )
    }

    pub fn get_system_info(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::sysinfo::get_system_info_typed(context.state, context.memory, out)
    }

    pub fn get_active_processor_count(
        _context: &mut ServiceContext<'_>,
        group: u32,
    ) -> Outcome<u64> {
        super::sysinfo::get_active_processor_count_typed(u64::from(group))
    }

    pub fn get_system_time_precise_as_file_time(
        context: &mut ServiceContext<'_>,
        out: u64,
    ) -> Outcome<u64> {
        super::sysinfo::get_system_time_precise_as_file_time_typed(
            context.state,
            context.memory,
            out,
        )
    }

    pub fn get_system_time(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::sysinfo::get_system_time_typed(context.state, context.memory, out)
    }

    pub fn get_current_processor_number(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::sysinfo::get_current_processor_number_typed()
    }

    pub fn get_logical_processor_information_ex(
        context: &mut ServiceContext<'_>,
        relation: u32,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_logical_processor_information_ex_typed(
            context.state,
            context.memory,
            teb,
            u64::from(relation),
            buffer,
            size,
        )
    }

    pub fn get_process_affinity_mask(
        context: &mut ServiceContext<'_>,
        process: u64,
        process_mask: u64,
        system_mask: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_process_affinity_mask_typed(
            context.state,
            context.memory,
            teb,
            process,
            process_mask,
            system_mask,
        )
    }

    pub fn is_processor_feature_present(
        _context: &mut ServiceContext<'_>,
        feature: u32,
    ) -> Outcome<u64> {
        super::sysinfo::is_processor_feature_present_typed(u64::from(feature))
    }

    pub fn set_thread_affinity_mask(
        context: &mut ServiceContext<'_>,
        _thread: u64,
        mask: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::set_thread_affinity_mask_typed(context.state, teb, mask)
    }

    pub fn get_windows_directory_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u64> {
        super::sysinfo::get_windows_directory_typed(
            context.memory,
            buffer,
            u64::from(capacity),
            "c:\\windows",
        )
    }

    pub fn get_computer_name_w(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_computer_name_w_typed(context.state, context.memory, teb, buffer, size)
    }

    pub fn get_system_directory_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u64> {
        super::sysinfo::get_windows_directory_typed(
            context.memory,
            buffer,
            u64::from(capacity),
            "c:\\windows\\system32",
        )
    }

    pub fn get_version_ex_w(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_version_ex_w_typed(context.state, context.memory, teb, address)
    }

    pub fn create_semaphore_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            false,
        )
    }

    pub fn create_semaphore_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            true,
        )
    }

    pub fn create_semaphore_ex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            false,
            flags,
            access,
        )
    }

    pub fn create_semaphore_ex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            true,
            flags,
            access,
        )
    }

    pub fn open_event_a(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::open_event_typed(
            context.state,
            context.memory,
            context.teb,
            access,
            inherit,
            name,
            false,
        )
    }
    pub fn open_event_w(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::open_event_typed(
            context.state,
            context.memory,
            context.teb,
            access,
            inherit,
            name,
            true,
        )
    }
    pub fn open_mutex_a(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::open_mutex_typed(
            context.state,
            context.memory,
            context.teb,
            access,
            inherit,
            name,
            false,
        )
    }
    pub fn open_mutex_w(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::open_mutex_typed(
            context.state,
            context.memory,
            context.teb,
            access,
            inherit,
            name,
            true,
        )
    }
    pub fn open_file_mapping_a(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        if !matches!(access as u32, 2 | 0x000f001f) {
            return context.state.fail(context.teb, ERROR_NOT_SUPPORTED, 0);
        }
        super::file_mapping::open_file_mapping_typed(
            context.state,
            context.memory,
            context.teb,
            access,
            inherit,
            name,
            false,
        )
    }
    pub fn open_file_mapping_w(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        // The batch203 contract admits only write-capable opens through the
        // service surface: the model cannot enforce weaker rights on a
        // handle it issues, so read-only requests fail before any lookup.
        if !matches!(access as u32, 2 | 0x000f001f) {
            return context.state.fail(context.teb, ERROR_NOT_SUPPORTED, 0);
        }
        super::file_mapping::open_file_mapping_typed(
            context.state,
            context.memory,
            context.teb,
            access,
            inherit,
            name,
            true,
        )
    }
    pub fn create_job_object_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::jobs::create_job_object(context, attributes, name, false)
    }
    pub fn open_job_object_a(
        context: &mut ServiceContext<'_>,
        access: u32,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::jobs::open_job_object(context, access, inherit, name, false)
    }
    pub fn create_job_object_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::jobs::create_job_object(context, attributes, name, true)
    }
    pub fn open_job_object_w(
        context: &mut ServiceContext<'_>,
        access: u32,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::jobs::open_job_object(context, access, inherit, name, true)
    }
    pub fn assign_process_to_job_object(
        context: &mut ServiceContext<'_>,
        job: u64,
        process: u64,
    ) -> Outcome<u64> {
        super::jobs::assign_process_to_job_object(context, job, process)
    }
    pub fn is_process_in_job(
        context: &mut ServiceContext<'_>,
        process: u64,
        job: u64,
        result: u64,
    ) -> Outcome<u64> {
        super::jobs::is_process_in_job(context, process, job, result)
    }
    pub fn set_information_job_object(
        context: &mut ServiceContext<'_>,
        job: u64,
        class: u32,
        buffer: u64,
        length: u32,
    ) -> Outcome<u64> {
        super::jobs::set_information_job_object(context, job, class, buffer, length)
    }
    pub fn query_information_job_object(
        context: &mut ServiceContext<'_>,
        job: u64,
        class: u32,
        buffer: u64,
        length: u32,
        return_length: u64,
    ) -> Outcome<u64> {
        super::jobs::query_information_job_object(
            context,
            job,
            class,
            buffer,
            length,
            return_length,
        )
    }
    pub fn terminate_job_object(
        context: &mut ServiceContext<'_>,
        job: u64,
        code: u32,
    ) -> Outcome<u64> {
        super::jobs::terminate_job_object(context, job, code)
    }
    pub fn open_semaphore_a(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::open_semaphore_typed(
            context.state,
            context.memory,
            teb,
            access,
            inherit,
            name,
            false,
        )
    }

    pub fn open_semaphore_w(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::open_semaphore_typed(
            context.state,
            context.memory,
            teb,
            access,
            inherit,
            name,
            true,
        )
    }

    pub fn release_semaphore(
        context: &mut ServiceContext<'_>,
        handle: u64,
        amount: i32,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::release_semaphore_typed(
            context.state,
            context.memory,
            teb,
            handle,
            amount,
            output,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_security_info(
        context: &mut ServiceContext<'_>,
        handle: u64,
        object_type: u64,
        requested: u64,
        owner: u64,
        group: u64,
        dacl: u64,
        sacl: u64,
        descriptor: u64,
    ) -> Outcome<u64> {
        super::advapi::object_security::get_security_info(
            context,
            handle,
            object_type,
            requested,
            owner,
            group,
            dacl,
            sacl,
            descriptor,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_named_security_info_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        object_type: u64,
        requested: u64,
        owner: u64,
        group: u64,
        dacl: u64,
        sacl: u64,
        descriptor: u64,
    ) -> Outcome<u64> {
        super::advapi::object_security::get_named(
            context,
            name,
            object_type,
            requested,
            owner,
            group,
            dacl,
            sacl,
            descriptor,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_named_security_info_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        object_type: u64,
        requested: u64,
        owner: u64,
        group: u64,
        dacl: u64,
        sacl: u64,
        descriptor: u64,
    ) -> Outcome<u64> {
        super::advapi::object_security::get_named(
            context,
            name,
            object_type,
            requested,
            owner,
            group,
            dacl,
            sacl,
            descriptor,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_security_info(
        context: &mut ServiceContext<'_>,
        handle: u64,
        object_type: u64,
        requested: u64,
        owner: u64,
        group: u64,
        dacl: u64,
        sacl: u64,
    ) -> Outcome<u64> {
        super::advapi::object_security::set_security_info(
            context,
            handle,
            object_type,
            requested,
            owner,
            group,
            dacl,
            sacl,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_named_security_info_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        object_type: u64,
        requested: u64,
        owner: u64,
        group: u64,
        dacl: u64,
        sacl: u64,
    ) -> Outcome<u64> {
        super::advapi::object_security::set_named(
            context,
            name,
            object_type,
            requested,
            owner,
            group,
            dacl,
            sacl,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_named_security_info_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        object_type: u64,
        requested: u64,
        owner: u64,
        group: u64,
        dacl: u64,
        sacl: u64,
    ) -> Outcome<u64> {
        super::advapi::object_security::set_named(
            context,
            name,
            object_type,
            requested,
            owner,
            group,
            dacl,
            sacl,
            true,
        )
    }

    pub fn create_event_ex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        super::events::create_event_ex_typed(
            context.state,
            context.memory,
            context.teb,
            attributes,
            name,
            flags,
            access,
            false,
        )
    }
    pub fn create_event_ex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        super::events::create_event_ex_typed(
            context.state,
            context.memory,
            context.teb,
            attributes,
            name,
            flags,
            access,
            true,
        )
    }

    pub fn set_event(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::events::set_or_reset_event_typed(context.state, teb, handle, true)
    }

    pub fn create_event_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        manual_reset: u64,
        signaled: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::create_event_typed(
            context.state,
            context.memory,
            context.teb,
            attributes,
            manual_reset,
            signaled,
            name,
            false,
        )
    }

    pub fn create_event(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        manual_reset: u64,
        signaled: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::create_event_typed(
            context.state,
            context.memory,
            context.teb,
            attributes,
            manual_reset,
            signaled,
            name,
            false,
        )
    }
    pub fn create_event_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        manual_reset: u64,
        signaled: u64,
        name: u64,
    ) -> Outcome<u64> {
        super::events::create_event_typed(
            context.state,
            context.memory,
            context.teb,
            attributes,
            manual_reset,
            signaled,
            name,
            true,
        )
    }

    pub fn reset_event(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::events::set_or_reset_event_typed(context.state, teb, handle, false)
    }

    pub fn release_mutex(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::events::release_mutex_typed(context.state, teb, handle)
    }

    pub fn create_mutex_ex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            name,
            flags,
            access,
            false,
        )
    }

    pub fn create_mutex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        initial_owner: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            initial_owner,
            name,
            false,
        )
    }

    pub fn create_mutex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        initial_owner: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            initial_owner,
            name,
            true,
        )
    }

    pub fn create_mutex_ex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            name,
            flags,
            access,
            true,
        )
    }

    pub fn get_disk_free_space_ex(
        context: &mut ServiceContext<'_>,
        _root: u64,
        free_to_user: u64,
        total: u64,
        total_free: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_disk_free_space_ex_typed(
            context.state,
            context.memory,
            teb,
            free_to_user,
            total,
            total_free,
        )
    }

    pub fn set_handle_information(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _mask: u64,
        _flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_handle_information_typed(context.state, teb, handle)
    }

    pub fn get_logical_drives(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let _ = context;
        super::files::get_logical_drives_typed()
    }

    pub fn get_drive_type(context: &mut ServiceContext<'_>, _root: u64) -> Outcome<u64> {
        let _ = context;
        super::files::get_drive_type_typed()
    }

    pub fn get_file_size(
        context: &mut ServiceContext<'_>,
        handle: u64,
        high_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_size_typed(context.state, context.memory, teb, handle, high_out)
    }

    pub fn flush_file_buffers(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::flush_file_buffers_typed(context.state, teb, handle)
    }

    pub fn get_file_size_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_size_ex_typed(context.state, context.memory, teb, handle, output)
    }

    pub fn get_file_time(
        context: &mut ServiceContext<'_>,
        handle: u64,
        creation_out: u64,
        access_out: u64,
        write_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_time_typed(
            context.state,
            context.memory,
            teb,
            handle,
            creation_out,
            access_out,
            write_out,
        )
    }

    pub fn set_file_attributes_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        attributes: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_attributes_typed(
            context.state,
            context.memory,
            teb,
            path,
            attributes,
            false,
        )
    }

    pub fn get_file_attributes_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_typed(context.state, context.memory, teb, path, false)
    }

    pub fn get_file_attributes_a(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_typed(context.state, context.memory, teb, path, true)
    }

    pub fn get_file_attributes_ex_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        class: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_ex_typed(
            context.state,
            context.memory,
            teb,
            path,
            class,
            output,
            false,
        )
    }

    pub fn set_file_attributes_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        attributes: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_attributes_typed(
            context.state,
            context.memory,
            teb,
            path,
            attributes,
            true,
        )
    }

    pub fn get_file_attributes_ex_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        class: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_ex_typed(
            context.state,
            context.memory,
            teb,
            path,
            class,
            output,
            true,
        )
    }

    pub fn find_volume_close(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_close_typed(context.state, teb, handle)
    }

    pub fn find_close(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_close_typed(context.state, teb, handle)
    }

    pub fn set_file_time(
        context: &mut ServiceContext<'_>,
        handle: u64,
        creation: u64,
        access: u64,
        write: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_time_typed(
            context.state,
            context.memory,
            teb,
            handle,
            creation,
            access,
            write,
        )
    }

    pub fn set_system_time(context: &mut ServiceContext<'_>, _time: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_system_time_typed(context.state, teb)
    }

    pub fn move_file_ex_w(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_ex_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            flags,
            false,
        )
    }

    pub fn move_file_ex_a(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_ex_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            flags,
            true,
        )
    }

    pub fn remove_directory_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::remove_directory_typed(context.state, context.memory, teb, path, false)
    }

    pub fn move_file_a(context: &mut ServiceContext<'_>, source: u64, target: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_typed(context.state, context.memory, teb, source, target, true)
    }

    pub fn create_directory_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_directory_typed(
            context.state,
            context.memory,
            teb,
            path,
            security,
            false,
        )
    }

    pub fn delete_file_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::delete_file_typed(context.state, context.memory, teb, path)
    }

    pub fn move_file_w(context: &mut ServiceContext<'_>, source: u64, target: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_typed(context.state, context.memory, teb, source, target, false)
    }

    pub fn create_directory_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_directory_typed(
            context.state,
            context.memory,
            teb,
            path,
            security,
            true,
        )
    }

    pub fn remove_directory_a(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::remove_directory_typed(context.state, context.memory, teb, path, true)
    }

    pub fn unlock_file(
        context: &mut ServiceContext<'_>,
        handle: u64,
        offset_low: u64,
        offset_high: u64,
        length_low: u64,
        length_high: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::lock_file_plain_typed(
            context.state,
            teb,
            handle,
            offset_low,
            offset_high,
            length_low,
            length_high,
            true,
        )
    }

    pub fn lock_file(
        context: &mut ServiceContext<'_>,
        handle: u64,
        offset_low: u64,
        offset_high: u64,
        length_low: u64,
        length_high: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::lock_file_plain_typed(
            context.state,
            teb,
            handle,
            offset_low,
            offset_high,
            length_low,
            length_high,
            false,
        )
    }

    pub fn lock_file_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        _reserved: u64,
        length_low: u64,
        length_high: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::lock_file_ex_typed(
            context.state,
            context.memory,
            teb,
            handle,
            flags,
            length_low,
            length_high,
            overlapped,
        )
    }

    pub fn unlock_file_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _reserved: u64,
        length_low: u64,
        length_high: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::unlock_file_ex_typed(
            context.state,
            context.memory,
            teb,
            handle,
            length_low,
            length_high,
            overlapped,
        )
    }

    pub fn peek_named_pipe(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        buffer_size: u64,
        copied_out: u64,
        total_out: u64,
        left_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::peek_named_pipe_typed(
            context.state,
            context.memory,
            teb,
            handle,
            buffer,
            buffer_size,
            copied_out,
            total_out,
            left_out,
        )
    }

    pub fn set_file_pointer(
        context: &mut ServiceContext<'_>,
        handle: u64,
        low: u64,
        high_ptr: u64,
        method: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_pointer_typed(
            context.state,
            context.memory,
            teb,
            handle,
            low,
            high_ptr,
            method,
        )
    }

    pub fn set_file_pointer_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        distance: u64,
        output: u64,
        method: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_pointer_ex_typed(
            context.state,
            context.memory,
            teb,
            handle,
            distance,
            output,
            method,
        )
    }

    pub fn set_end_of_file(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_end_of_file_typed(context.state, teb, handle)
    }

    /// WriteConsoleOutputW transfers wide caller cells into the clipped screen rectangle.
    pub fn write_console_output_w(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            true,
            false,
        )
    }

    /// WriteConsoleOutputA transfers narrow caller cells into the clipped screen rectangle.
    pub fn write_console_output_a(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            true,
            true,
        )
    }

    /// ReadConsoleOutputW transfers the clipped screen rectangle into wide caller cells.
    pub fn read_console_output_w(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            false,
            false,
        )
    }

    /// ReadConsoleOutputA transfers the clipped screen rectangle into narrow caller cells.
    pub fn read_console_output_a(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            false,
            false,
        )
    }

    pub fn set_console_cursor_position(
        context: &mut ServiceContext<'_>,
        handle: u64,
        position: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_cursor_position_typed(context.state, teb, handle, position)
    }

    pub fn set_console_active_screen_buffer(
        context: &mut ServiceContext<'_>,
        handle: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_active_screen_buffer_typed(context.state, teb, handle)
    }

    pub fn get_console_screen_buffer_info(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::get_console_screen_buffer_info_typed(
            context.state,
            context.memory,
            teb,
            handle,
            output,
        )
    }

    pub fn fill_console_output_attribute(
        context: &mut ServiceContext<'_>,
        handle: u64,
        value: u64,
        count: u64,
        position: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::fill_console_output_typed(
            context.state,
            context.memory,
            teb,
            handle,
            value,
            count,
            position,
            output,
            true,
        )
    }

    pub fn set_console_text_attribute(
        context: &mut ServiceContext<'_>,
        handle: u64,
        attribute: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_text_attribute_typed(context.state, teb, handle, attribute)
    }

    pub fn set_console_screen_buffer_size(
        context: &mut ServiceContext<'_>,
        handle: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_screen_buffer_size_typed(context.state, teb, handle, size)
    }

    pub fn fill_console_output_character(
        context: &mut ServiceContext<'_>,
        handle: u64,
        value: u64,
        count: u64,
        position: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::fill_console_output_typed(
            context.state,
            context.memory,
            teb,
            handle,
            value,
            count,
            position,
            output,
            false,
        )
    }

    pub fn create_console_screen_buffer(
        context: &mut ServiceContext<'_>,
        access: u64,
        share: u64,
        security: u64,
        flags: u64,
        reserved: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (access, share);
        super::console::create_console_screen_buffer_typed(
            context.state,
            context.memory,
            teb,
            security,
            flags,
            reserved,
        )
    }

    pub fn set_console_cp(context: &mut ServiceContext<'_>, codepage: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_cp_typed(context.state, teb, codepage)
    }

    pub fn peek_console_input(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        length: u64,
        count_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (buffer, length);
        super::console::peek_console_input_typed(
            context.state,
            context.memory,
            teb,
            handle,
            count_out,
        )
    }

    pub fn set_console_ctrl_handler(
        context: &mut ServiceContext<'_>,
        handler: u64,
        add: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_ctrl_handler_typed(context.state, teb, handler, add)
    }

    pub fn set_console_output_cp(context: &mut ServiceContext<'_>, codepage: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_cp_typed(context.state, teb, codepage)
    }

    pub fn generate_console_ctrl_event(
        context: &mut ServiceContext<'_>,
        event: u64,
        process_group: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (event, process_group);
        super::console::generate_console_ctrl_event_typed(context.state, teb)
    }

    pub fn get_number_of_console_input_events(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::get_number_of_console_input_events_typed(
            context.state,
            context.memory,
            teb,
            handle,
            output,
        )
    }

    pub fn read_console_input(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        length: u64,
        count_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (handle, buffer, length, count_out);
        super::console::read_console_input_typed(context.state, teb)
    }

    pub fn get_thread_group_affinity(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::get_thread_group_affinity_typed(
            context.state,
            context.memory,
            teb,
            handle,
            output,
        )
    }

    pub fn set_thread_group_affinity(
        context: &mut ServiceContext<'_>,
        handle: u64,
        requested: u64,
        previous: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::set_thread_group_affinity_typed(
            context.state,
            context.memory,
            teb,
            handle,
            requested,
            previous,
        )
    }

    pub fn get_process_id_of_thread(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::get_process_id_of_thread_typed(context.state, teb, handle)
    }

    pub fn get_current_thread_stack_limits(
        context: &mut ServiceContext<'_>,
        low_out: u64,
        high_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::get_current_thread_stack_limits_typed(
            context.memory,
            teb,
            low_out,
            high_out,
        )
    }

    pub fn open_process(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        pid: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (access, inherit);
        super::process::open_process_typed(context.state, teb, pid)
    }

    pub fn get_process_times(
        context: &mut ServiceContext<'_>,
        handle: u64,
        creation_out: u64,
        exit_out: u64,
        kernel_out: u64,
        user_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::get_process_times_typed(
            context.state,
            context.memory,
            teb,
            handle,
            creation_out,
            exit_out,
            kernel_out,
            user_out,
        )
    }

    pub fn read_process_memory(
        context: &mut ServiceContext<'_>,
        handle: u64,
        source: u64,
        dest: u64,
        count: u64,
        read_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::read_process_memory_typed(
            context.state,
            context.memory,
            teb,
            handle,
            source,
            dest,
            count,
            read_out,
        )
    }

    pub fn is_wow64_process(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = handle;
        super::process::is_wow64_process_typed(context.state, context.memory, teb, output)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn device_io_control(
        context: &mut ServiceContext<'_>,
        handle: u64,
        code: u64,
        in_buffer: u64,
        in_size: u64,
        out_buffer: u64,
        out_size: u64,
        returned: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::device_io_control_typed(
            context.state,
            teb,
            context.memory,
            handle,
            code,
            in_buffer,
            in_size,
            out_buffer,
            out_size,
            returned,
            overlapped,
        )
    }

    pub fn fls_free(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        teb: u64,
        _scratch: u64,
        index: u32,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::synch::fls_free(state, teb, index)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn qsort(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::qsort_typed(memory, base, count, width, compare)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn qsort_s(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        teb: u64,
        scratch: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
        context: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::qsort_s_typed(
            state, memory, teb, scratch, base, count, width, compare, context,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bsearch(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        key: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::bsearch_typed(memory, key, base, count, width, compare)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bsearch_s(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        teb: u64,
        scratch: u64,
        key: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
        context: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::bsearch_s_typed(
            state, memory, teb, scratch, key, base, count, width, compare, context,
        )
    }

    pub fn cexit(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::cexit_typed(state)
    }

    pub fn exit(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        status: u32,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::exit_typed(state, status)
    }

    pub fn initterm(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        first: u64,
        last: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::initterm_typed(memory, first, last, false)
    }

    pub fn initterm_e(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        first: u64,
        last: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::initterm_typed(memory, first, last, true)
    }

    /// InitOnceInitialize: zero the caller's cell.
    pub fn init_once_initialize(context: &mut ServiceContext<'_>, once: u64) -> Outcome<()> {
        super::synch::init_once_initialize(context.state, context.memory, once)
    }

    /// InitOnceBeginInitialize: begin or observe the initialization.
    pub fn init_once_begin_initialize(
        context: &mut ServiceContext<'_>,
        once: u64,
        flags: u32,
        pending: u64,
        context_out: u64,
    ) -> Outcome<u32> {
        super::synch::init_once_begin_initialize(
            context.state,
            context.memory,
            context.teb,
            once,
            flags,
            pending,
            context_out,
        )
    }

    /// InitOnceComplete: finish the pending initialization the caller owns.
    pub fn init_once_complete(
        context: &mut ServiceContext<'_>,
        once: u64,
        flags: u32,
        context_value: u64,
    ) -> Outcome<u32> {
        super::synch::init_once_complete(
            context.state,
            context.memory,
            context.teb,
            once,
            flags,
            context_value,
        )
    }

    /// InitOnceExecuteOnce: the callback form - run the initializer through
    /// the task machinery when the cell is fresh.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn init_once_execute_once(
        state: &Arc<ServicesState>,
        memory: &mut crate::memory::GuestMemory,
        teb: u64,
        scratch: u64,
        once: u64,
        initializer: u64,
        parameter: u64,
        context_out: u64,
    ) -> Result<crate::imports::CallbackStart, crate::cpu::ExitReason> {
        super::synch::init_once_execute_once(
            state,
            memory,
            teb,
            scratch,
            once,
            initializer,
            parameter,
            context_out,
        )
    }

    /// InitializeSListHead resets the header.
    pub fn initialize_slist_head(context: &mut ServiceContext<'_>, header: u64) -> Outcome<u64> {
        super::synch::initialize_slist_head_typed(context.memory, header)
    }

    /// QueryDepthSList answers the depth field.
    pub fn query_depth_slist(context: &mut ServiceContext<'_>, header: u64) -> Outcome<u64> {
        super::synch::query_depth_slist_typed(context.memory, header)
    }

    /// InterlockedPushEntrySList pushes one entry.
    pub fn interlocked_push_entry_slist(
        context: &mut ServiceContext<'_>,
        header: u64,
        entry: u64,
    ) -> Outcome<u64> {
        super::synch::interlocked_push_entry_slist_typed(
            context.state,
            context.memory,
            header,
            entry,
        )
    }

    /// InterlockedPopEntrySList pops one entry, answering null when empty.
    pub fn interlocked_pop_entry_slist(
        context: &mut ServiceContext<'_>,
        header: u64,
    ) -> Outcome<u64> {
        super::synch::interlocked_pop_entry_slist_typed(context.state, context.memory, header)
    }

    /// InterlockedFlushSList removes every entry.
    pub fn interlocked_flush_slist(context: &mut ServiceContext<'_>, header: u64) -> Outcome<u64> {
        super::synch::interlocked_flush_slist_typed(context.state, context.memory, header)
    }

    /// CopyFileW copies the file.
    pub fn copy_file_w(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        fail_if_exists: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::copy_file_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            fail_if_exists,
            false,
        )
    }

    /// CopyFileA copies the file.
    pub fn copy_file_a(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        fail_if_exists: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::copy_file_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            fail_if_exists,
            true,
        )
    }

    /// GetTempFileNameA creates the uniquely named empty file.
    pub fn get_temp_file_name_a(
        context: &mut ServiceContext<'_>,
        directory: u64,
        prefix: u64,
        unique: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_temp_file_name_typed(
            context.state,
            context.memory,
            teb,
            directory,
            prefix,
            unique,
            output,
        )
    }

    /// `PathCombineA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_combine_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_combine::<u8>(context, a0, a1, a2)
    }

    /// `PathCombineW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_combine_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_combine::<u16>(context, a0, a1, a2)
    }

    /// `PathAppendA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_append_a(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_append::<u8>(context, a0, a1)
    }

    /// `PathAppendW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_append_w(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_append::<u16>(context, a0, a1)
    }

    /// `PathCanonicalizeA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_canonicalize_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_canonicalize::<u8>(context, a0, a1)
    }

    /// `PathCanonicalizeW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_canonicalize_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_canonicalize::<u16>(context, a0, a1)
    }

    /// `PathAddBackslashA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_add_backslash_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_add_backslash::<u8>(context, a0)
    }

    /// `PathAddBackslashW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_add_backslash_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_add_backslash::<u16>(context, a0)
    }

    /// `PathRemoveBackslashA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_remove_backslash_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_remove_backslash::<u8>(context, a0)
    }

    /// `PathRemoveBackslashW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_remove_backslash_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_remove_backslash::<u16>(context, a0)
    }

    /// `PathRemoveFileSpecA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_remove_file_spec_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_remove_file_spec::<u8>(context, a0)
    }

    /// `PathRemoveFileSpecW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_remove_file_spec_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_remove_file_spec::<u16>(context, a0)
    }

    /// `PathStripPathA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_strip_path_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<()> {
        super::shell_paths::shlwapi::path_strip_path::<u8>(context, a0)
    }

    /// `PathStripPathW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_strip_path_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<()> {
        super::shell_paths::shlwapi::path_strip_path::<u16>(context, a0)
    }

    /// `PathRemoveExtensionA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_remove_extension_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<()> {
        super::shell_paths::shlwapi::path_remove_extension::<u8>(context, a0)
    }

    /// `PathRemoveExtensionW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_remove_extension_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<()> {
        super::shell_paths::shlwapi::path_remove_extension::<u16>(context, a0)
    }

    /// `PathFindFileNameA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_find_file_name_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_find_file_name::<u8>(context, a0)
    }

    /// `PathFindFileNameW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_find_file_name_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_find_file_name::<u16>(context, a0)
    }

    /// `PathFindExtensionA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_find_extension_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_find_extension::<u8>(context, a0)
    }

    /// `PathFindExtensionW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_find_extension_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::path_find_extension::<u16>(context, a0)
    }

    /// `PathRenameExtensionA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_rename_extension_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_rename_extension::<u8>(context, a0, a1)
    }

    /// `PathRenameExtensionW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_rename_extension_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_rename_extension::<u16>(context, a0, a1)
    }

    /// `PathIsRelativeA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_is_relative_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_is_relative::<u8>(context, a0)
    }

    /// `PathIsRelativeW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_is_relative_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_is_relative::<u16>(context, a0)
    }

    /// `PathIsRootA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_is_root_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_is_root::<u8>(context, a0)
    }

    /// `PathIsRootW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_is_root_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_is_root::<u16>(context, a0)
    }

    /// `PathFileExistsA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_file_exists_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_file_exists::<u8>(context, a0)
    }

    /// `PathFileExistsW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_file_exists_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_file_exists::<u16>(context, a0)
    }

    /// `PathIsDirectoryA`: see [`super::shell_paths`] for the shared rules.
    pub fn path_is_directory_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_is_directory::<u8>(context, a0)
    }

    /// `PathIsDirectoryW`: see [`super::shell_paths`] for the shared rules.
    pub fn path_is_directory_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::shlwapi::path_is_directory::<u16>(context, a0)
    }

    /// `StrCmpICA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_cmp_ica(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<i32> {
        super::shell_paths::shlwapi::str_cmp_ic::<u8>(context, a0, a1)
    }

    /// `StrCmpICW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_cmp_icw(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<i32> {
        super::shell_paths::shlwapi::str_cmp_ic::<u16>(context, a0, a1)
    }

    /// `StrCmpNICA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_cmp_nica(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u32,
    ) -> Outcome<i32> {
        super::shell_paths::shlwapi::str_cmp_nic::<u8>(context, a0, a1, a2)
    }

    /// `StrCmpNICW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_cmp_nicw(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u32,
    ) -> Outcome<i32> {
        super::shell_paths::shlwapi::str_cmp_nic::<u16>(context, a0, a1, a2)
    }

    /// `StrStrA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_str_a(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_str::<u8>(context, a0, a1)
    }

    /// `StrStrW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_str_w(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_str::<u16>(context, a0, a1)
    }

    /// `StrStrIA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_str_ia(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_str_i::<u8>(context, a0, a1)
    }

    /// `StrStrIW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_str_iw(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_str_i::<u16>(context, a0, a1)
    }

    /// `StrChrA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_chr_a(context: &mut ServiceContext<'_>, a0: u64, a1: u32) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_chr::<u8>(context, a0, a1)
    }

    /// `StrChrW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_chr_w(context: &mut ServiceContext<'_>, a0: u64, a1: u32) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_chr::<u16>(context, a0, a1)
    }

    /// `StrChrIA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_chr_ia(context: &mut ServiceContext<'_>, a0: u64, a1: u32) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_chr_i::<u8>(context, a0, a1)
    }

    /// `StrChrIW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_chr_iw(context: &mut ServiceContext<'_>, a0: u64, a1: u32) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_chr_i::<u16>(context, a0, a1)
    }

    /// `StrPBrkA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_p_brk_a(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_pbrk::<u8>(context, a0, a1)
    }

    /// `StrPBrkW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_p_brk_w(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<u64> {
        super::shell_paths::shlwapi::str_pbrk::<u16>(context, a0, a1)
    }

    /// `StrToIntA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_to_int_a(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<i32> {
        super::shell_paths::shlwapi::str_to_int::<u8>(context, a0)
    }

    /// `StrToIntW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_to_int_w(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<i32> {
        super::shell_paths::shlwapi::str_to_int::<u16>(context, a0)
    }

    /// `StrToIntExA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_to_int_ex_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u32,
        a2: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::str_to_int_ex::<u8>(context, a0, a1, a2)
    }

    /// `StrToIntExW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_to_int_ex_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u32,
        a2: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::str_to_int_ex::<u16>(context, a0, a1, a2)
    }

    /// `StrToInt64ExA`: see [`super::shell_paths`] for the shared rules.
    pub fn str_to_int64_ex_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u32,
        a2: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::str_to_int64_ex::<u8>(context, a0, a1, a2)
    }

    /// `StrToInt64ExW`: see [`super::shell_paths`] for the shared rules.
    pub fn str_to_int64_ex_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u32,
        a2: u64,
    ) -> Outcome<bool> {
        super::shell_paths::shlwapi::str_to_int64_ex::<u16>(context, a0, a1, a2)
    }

    /// `PathCchCombine`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_combine(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_combine::<u16>(context, a0, a1, a2, a3)
    }

    /// `PathCchCombineEx`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_combine_ex(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u64,
        a4: u32,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_combine_ex::<u16>(context, a0, a1, a2, a3, a4)
    }

    /// `PathCchAppend`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_append(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_append::<u16>(context, a0, a1, a2)
    }

    /// `PathCchAppendEx`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_append_ex(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u32,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_append_ex::<u16>(context, a0, a1, a2, a3)
    }

    /// `PathCchCanonicalize`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_canonicalize(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_canonicalize::<u16>(context, a0, a1, a2)
    }

    /// `PathCchCanonicalizeEx`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_canonicalize_ex(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u32,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_canonicalize_ex::<u16>(context, a0, a1, a2, a3)
    }

    /// `PathCchRemoveFileSpec`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_remove_file_spec(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_remove_file_spec::<u16>(context, a0, a1)
    }

    /// `PathCchAddBackslash`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_add_backslash(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_add_backslash::<u16>(context, a0, a1)
    }

    /// `PathCchAddBackslashEx`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_add_backslash_ex(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_add_backslash_ex::<u16>(context, a0, a1, a2, a3)
    }

    /// `PathCchRemoveBackslash`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_remove_backslash(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_remove_backslash::<u16>(context, a0, a1)
    }

    /// `PathCchRemoveBackslashEx`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_remove_backslash_ex(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_remove_backslash_ex::<u16>(context, a0, a1, a2, a3)
    }

    /// `PathCchFindExtension`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_find_extension(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_find_extension::<u16>(context, a0, a1, a2)
    }

    /// `PathCchRenameExtension`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_rename_extension(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_rename_extension::<u16>(context, a0, a1, a2)
    }

    /// `PathCchSkipRoot`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_skip_root(context: &mut ServiceContext<'_>, a0: u64, a1: u64) -> Outcome<i32> {
        super::shell_paths::pathcch::pathcch_skip_root::<u16>(context, a0, a1)
    }

    /// `PathCchIsRoot`: see [`super::shell_paths`] for the shared rules.
    pub fn path_cch_is_root(context: &mut ServiceContext<'_>, a0: u64) -> Outcome<bool> {
        super::shell_paths::pathcch::pathcch_is_root::<u16>(context, a0)
    }

    /// `SHGetKnownFolderPath`: see [`super::shell_paths`] for the shared rules.
    pub fn sh_get_known_folder_path(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u32,
        a2: u64,
        a3: u64,
    ) -> Outcome<i32> {
        super::shell_paths::shell32::sh_get_known_folder_path(context, a0, a1, a2, a3)
    }

    /// `SHGetFolderPathA`: see [`super::shell_paths`] for the shared rules.
    pub fn sh_get_folder_path_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: i32,
        a2: u64,
        a3: u32,
        a4: u64,
    ) -> Outcome<i32> {
        super::shell_paths::shell32::sh_get_folder_path::<u8>(context, a0, a1 as u32, a2, a3, a4)
    }

    /// `SHGetFolderPathW`: see [`super::shell_paths`] for the shared rules.
    pub fn sh_get_folder_path_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: i32,
        a2: u64,
        a3: u32,
        a4: u64,
    ) -> Outcome<i32> {
        super::shell_paths::shell32::sh_get_folder_path::<u16>(context, a0, a1 as u32, a2, a3, a4)
    }

    /// `SHCreateDirectoryExA`: see [`super::shell_paths`] for the shared rules.
    pub fn sh_create_directory_ex_a(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<u32> {
        super::shell_paths::shell32::sh_create_directory_ex::<u8>(context, a0, a1, a2)
    }

    /// `SHCreateDirectoryExW`: see [`super::shell_paths`] for the shared rules.
    pub fn sh_create_directory_ex_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> Outcome<u32> {
        super::shell_paths::shell32::sh_create_directory_ex::<u16>(context, a0, a1, a2)
    }

    /// `CommandLineToArgvW`: see [`super::shell_paths`] for the shared rules.
    pub fn command_line_to_argv_w(
        context: &mut ServiceContext<'_>,
        a0: u64,
        a1: u64,
    ) -> Outcome<u64> {
        super::shell_paths::shell32::command_line_to_argv_w(context, a0, a1)
    }
}

const WAVE87_API_SETS: &[(&str, &str, &str)] = &[
    (
        "api-ms-win-core-processthreads-l1-1-0.dll",
        "advapi32.dll",
        "OpenProcessToken",
    ),
    (
        "api-ms-win-core-processthreads-l1-1-1.dll",
        "kernel32.dll",
        "OpenProcess",
    ),
    (
        "api-ms-win-security-base-l1-1-0.dll",
        "advapi32.dll",
        "GetTokenInformation",
    ),
    (
        "api-ms-win-core-registry-l1-1-0.dll",
        "advapi32.dll",
        "RegCreateKeyExW",
    ),
    (
        "api-ms-win-core-registry-l1-1-0.dll",
        "advapi32.dll",
        "RegSetValueExW",
    ),
    (
        "api-ms-win-core-synch-ansi-l1-1-0.dll",
        "kernel32.dll",
        "CreateSemaphoreA",
    ),
    (
        "api-ms-win-core-synch-l1-1-0.dll",
        "kernel32.dll",
        "OpenSemaphoreW",
    ),
    (
        "api-ms-win-core-com-l1-1-0.dll",
        "combase.dll",
        "CoCreateInstanceEx",
    ),
    (
        "api-ms-win-core-errorhandling-l1-1-0.dll",
        "kernel32.dll",
        "RaiseException",
    ),
    (
        "api-ms-win-core-debug-l1-1-0.dll",
        "kernel32.dll",
        "DebugBreak",
    ),
    (
        "api-ms-win-core-kernel32-legacy-l1-1-0.dll",
        "kernel32.dll",
        "GetComputerNameW",
    ),
    (
        "api-ms-win-core-localization-l1-2-0.dll",
        "kernel32.dll",
        "FormatMessageW",
    ),
];

fn wave87_register_api_sets(registry: &mut ImportRegistry) {
    use crate::import_table::ImportName;
    use crate::imports::ServiceStatus;

    for &(module, target, symbol) in WAVE87_API_SETS {
        if registry.is_image_provider(module) {
            continue;
        }

        let name = ImportName::Name(symbol.to_owned());

        if registry.resolve(module, &name).is_some() {
            continue;
        }

        let Some(handler) = registry.resolve(target, &name) else {
            continue;
        };

        if handler.status == ServiceStatus::Stub {
            continue;
        }

        registry
            .try_alias(module, target, symbol)
            .expect("verified Win32 API-set alias");
    }
}

#[cfg(test)]
mod wave87_api_set_tests {
    use super::*;
    use crate::import_table::ImportName;

    #[test]
    fn wave87_aliases_preserve_handler_identity() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));

        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);

        for &(module, target, symbol) in WAVE87_API_SETS {
            let name = ImportName::Name(symbol.to_owned());

            let canonical = registry
                .resolve(target, &name)
                .unwrap_or_else(|| panic!("Missing target: {target}!{symbol}"));

            let alias = registry
                .resolve(module, &name)
                .unwrap_or_else(|| panic!("Missing alias: {module}!{symbol}"));

            assert!(std::ptr::eq(canonical, alias));
            assert_eq!(canonical.status, alias.status);
        }
    }
}

mod wave87b_crt {
    use crate::cpu::ExitReason;
    use crate::imports::{ImportRegistry, ServiceStatus};
    use crate::memory::{GuestMemory, MemoryError};

    const MODULE: &str = "api-ms-win-crt-private-l1-1-0.dll";

    fn advance(ptr: u64) -> Result<u64, ExitReason> {
        ptr.checked_add(2)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
    }

    fn wcschr(memory: &GuestMemory, mut ptr: u64, target: u16) -> Result<u64, ExitReason> {
        loop {
            let ch = memory.read_u16(ptr).map_err(ExitReason::MemoryFault)?;

            if ch == target {
                return Ok(ptr);
            }
            if ch == 0 {
                return Ok(0);
            }
            ptr = advance(ptr)?;
        }
    }

    fn wcsstr(memory: &GuestMemory, mut haystack: u64, needle: u64) -> Result<u64, ExitReason> {
        let first = memory.read_u16(needle).map_err(ExitReason::MemoryFault)?;

        if first == 0 {
            return Ok(haystack);
        }

        loop {
            let ch = memory.read_u16(haystack).map_err(ExitReason::MemoryFault)?;

            if ch == 0 {
                return Ok(0);
            }

            if ch == first {
                let mut h = haystack;
                let mut n = needle;

                loop {
                    let expected = memory.read_u16(n).map_err(ExitReason::MemoryFault)?;

                    if expected == 0 {
                        return Ok(haystack);
                    }

                    let actual = memory.read_u16(h).map_err(ExitReason::MemoryFault)?;

                    if actual != expected {
                        break;
                    }

                    h = advance(h)?;
                    n = advance(n)?;
                }
            }

            haystack = advance(haystack)?;
        }
    }

    pub(super) fn register(registry: &mut ImportRegistry) {
        if registry.is_image_provider(MODULE) {
            return;
        }

        if !registry.has_binding(MODULE, "wcschr") {
            registry.register_with_status(
                MODULE,
                "wcschr",
                ServiceStatus::Implemented,
                |args, _, memory| wcschr(memory, args.rcx, args.rdx as u16),
            );
        }

        if !registry.has_binding(MODULE, "wcsstr") {
            registry.register_with_status(
                MODULE,
                "wcsstr",
                ServiceStatus::Implemented,
                |args, _, memory| wcsstr(memory, args.rcx, args.rdx),
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::memory::MemoryPermissions;

        fn put(memory: &mut GuestMemory, base: u64, s: &str) {
            for (i, ch) in s.encode_utf16().chain(std::iter::once(0)).enumerate() {
                memory.write_u16(base + i as u64 * 2, ch).unwrap();
            }
        }

        #[test]
        fn wave87b_utf16_character_search() {
            let mut memory = GuestMemory::new();
            memory
                .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();

            put(&mut memory, 0x1000, "hello");

            assert_eq!(wcschr(&memory, 0x1000, 108), Ok(0x1004));
            assert_eq!(wcschr(&memory, 0x1000, 0), Ok(0x100a));
            assert_eq!(wcschr(&memory, 0x1000, 122), Ok(0));
        }

        #[test]
        fn wave87b_utf16_substring_search() {
            let mut memory = GuestMemory::new();
            memory
                .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();

            put(&mut memory, 0x1000, "ababc");
            put(&mut memory, 0x1100, "abc");

            assert_eq!(wcsstr(&memory, 0x1000, 0x1100), Ok(0x1004));

            put(&mut memory, 0x1100, "xyz");
            assert_eq!(wcsstr(&memory, 0x1000, 0x1100), Ok(0));

            put(&mut memory, 0x1100, "");
            assert_eq!(wcsstr(&memory, 0x1000, 0x1100), Ok(0x1000));
        }
    }
}

// CXVI: observed null-address 64 KiB commit request.
// CPU-accessible guest software memory only. No native Xbox cache,
// GPU visibility, physical-page alias or full protection contract implied.
fn phoenix_cxvi_small_commit(
    memory: &mut GuestMemory,
    address: u64,
    size: u64,
    kind: u64,
    attributes: u64,
    protection: u32,
    enabled: bool,
) -> Option<u64> {
    if !enabled
        || (address, size, kind, attributes, protection) != (0, 0x10000, 0x20401000, 0x283, 0x42404)
    {
        return None;
    }
    Some(memory.wave49_commit_gpu_va(size).unwrap_or(0))
}

#[cfg(test)]
mod phoenix_cxvi_tests {
    use super::*;

    #[test]
    fn cxvi_observed_small_commit() {
        let mut m = GuestMemory::new();
        let call = |m: &mut GuestMemory| {
            phoenix_cxvi_small_commit(m, 0, 0x10000, 0x20401000, 0x283, 0x42404, true)
        };
        // No aperture configured: an honest allocation failure.
        assert_eq!(call(&mut m), Some(0));
        m.wave48_configure_gpu_va(4).unwrap();
        let before = m.wave50_xmem_usage();
        assert_eq!(
            phoenix_cxvi_small_commit(&mut m, 0, 0x10000, 0x20401000, 0x283, 0x42404, false),
            None
        );
        assert_eq!(
            phoenix_cxvi_small_commit(&mut m, 0, 0x20000, 0x20401000, 0x283, 0x42404, true),
            None
        );
        assert_eq!(
            phoenix_cxvi_small_commit(&mut m, 0, 0x10000, 0x20401000, 0x283, 0x42400, true),
            None
        );
        assert_eq!(m.wave50_xmem_usage(), before);
        let p = call(&mut m).unwrap();
        assert_ne!(p, 0);
        assert_eq!(p % 65536, 0);
        assert_eq!(m.read_u64(p), Ok(0));
        assert_eq!(m.read_u64(p + 65528), Ok(0));
        assert_eq!(m.wave50_xmem_usage().0, before.0 + 65536);
        m.write_u64(p, 0x12345678).unwrap();
        assert_eq!(m.read_u64(p), Ok(0x12345678));
        let q = call(&mut m).unwrap();
        assert_ne!(q, 0);
        assert_ne!(q, p);
        assert_eq!(m.read_u64(q), Ok(0));
        assert!(m.wave49_release_gpu_va(p));
        assert!(m.wave49_release_gpu_va(q));
        assert_eq!(m.wave50_xmem_usage(), before);
    }
}

// CXXV: bounded guest-only reservation for the observed exact tuple.
// No committed pages, native cache semantics or physical mapping implied.
fn phoenix_cxxv_noaccess_reserve(
    memory: &mut GuestMemory,
    address: u64,
    size: u64,
    kind: u64,
    attributes: u64,
    protection: u32,
    enabled: bool,
) -> Option<u64> {
    if !enabled
        || (address, size, kind, attributes, protection) != (0, 0xb900000, 0x42000, 0x7, 0x1)
    {
        return None;
    }
    Some(if std::env::var_os("XENORA_CXXVI_PLACEHOLDERS").is_some() {
        memory.cxxvi_reserve_placeholder(size).unwrap_or(0)
    } else {
        memory.wave48_reserve_gpu_va(0, size).unwrap_or(0)
    })
}

#[cfg(test)]
mod phoenix_cxxv_tests {
    use super::*;

    #[test]
    fn cxxv_observed_noaccess_reserve() {
        let mut m = GuestMemory::new();
        let call = |m: &mut GuestMemory| {
            phoenix_cxxv_noaccess_reserve(m, 0, 0xb900000, 0x42000, 7, 1, true)
        };
        assert_eq!(call(&mut m), Some(0));
        m.wave48_configure_gpu_va(4).unwrap();
        let before = m.wave50_xmem_usage();
        assert_eq!(
            phoenix_cxxv_noaccess_reserve(&mut m, 0, 0xb900000, 0x42000, 7, 1, false),
            None
        );
        assert_eq!(
            phoenix_cxxv_noaccess_reserve(&mut m, 0, 0xb900000, 0x42000, 7, 4, true),
            None
        );
        let p = call(&mut m).unwrap();
        assert_ne!(p, 0);
        assert_eq!(p % 65536, 0);
        assert!(!m.can_read(p, 1));
        assert!(!m.can_write(p, 1));
        assert!(!m.can_read(p + 0xb900000 - 1, 1));
        assert_eq!(m.wave50_xmem_usage(), before);
        assert!(m.wave48_reserve_gpu_va(p, 65536).is_err());
        let q = call(&mut m).unwrap();
        assert_ne!(q, 0);
        assert!(q >= p + 0xb900000 || p >= q + 0xb900000);
        assert!(m.wave48_release_gpu_va(p));
        assert!(m.wave48_release_gpu_va(q));
        assert_eq!(m.wave50_xmem_usage(), before);
    }
}

// CLXXXV: experimental attributed reservation.
//
// Reserve guest virtual addresses only. Physical pages
// are installed separately by XMemMapPhysicalPages.
//
// The native console cache semantics remain unverified.

const CLXXXV_RESERVATION_SIZE: u64 = 0x185c00000;

fn phoenix_clxxxv_reserve(
    memory: &mut GuestMemory,
    address: u64,
    size: u64,
    kind: u64,
    attributes: u64,
    protection: u32,
    enabled: bool,
) -> Option<u64> {
    if !enabled
        || (address, size, kind, attributes, protection)
            != (0, CLXXXV_RESERVATION_SIZE, 0x20402000, 0x23, 0x2004)
    {
        return None;
    }

    let base = match memory.cxxvi_reserve_placeholder(size) {
        Ok(base) => base,

        Err(error) => {
            eprintln!("[CLXXXV] reservation failed size={size:#x} error={error:?}");

            return Some(0);
        }
    };

    match memory.cxxvi_replace_placeholder(base, size, protection) {
        Ok(result) => Some(result),

        Err(error) => {
            let rolled_back = memory.wave48_release_gpu_va(base);

            eprintln!(
                "[CLXXXV] attribute installation failed base={base:#x} error={error:?} rollback={rolled_back}"
            );

            Some(0)
        }
    }
}

#[cfg(test)]
mod phoenix_clxxxv_tests {
    use super::*;

    fn reserve(memory: &mut GuestMemory, enabled: bool) -> Option<u64> {
        phoenix_clxxxv_reserve(
            memory,
            0,
            CLXXXV_RESERVATION_SIZE,
            0x20402000,
            0x23,
            0x2004,
            enabled,
        )
    }

    #[test]
    fn phoenix_clxxxv_exact_contract() {
        let mut m = GuestMemory::new();

        // No configured aperture: fail without mutation.
        assert_eq!(reserve(&mut m, true), Some(0));

        m.wave48_configure_gpu_va(4).unwrap();

        assert_eq!(reserve(&mut m, false), None);

        for (kind, attr, protect) in [
            (0x20402001, 0x23, 0x2004),
            (0x20402000, 0x24, 0x2004),
            (0x20402000, 0x23, 4),
        ] {
            assert_eq!(
                phoenix_clxxxv_reserve(
                    &mut m,
                    0,
                    CLXXXV_RESERVATION_SIZE,
                    kind,
                    attr,
                    protect,
                    true,
                ),
                None
            );
        }
    }

    #[test]
    fn phoenix_clxxxv_sparse_reservation() {
        let mut m = GuestMemory::new();

        m.wave48_configure_gpu_va(4).unwrap();

        let before = m.wave50_xmem_usage();
        let base = reserve(&mut m, true).unwrap();

        assert_ne!(base, 0);
        assert_eq!(base % 65536, 0);

        // Reservation alone must not expose accessible bytes.
        assert!(!m.can_read(base, 1));
        assert!(!m.can_write(base, 1));

        assert!(!m.can_read(base + CLXXXV_RESERVATION_SIZE - 1, 1,));

        // No logical commit or resident backing yet.
        assert_eq!(m.wave50_xmem_usage(), before);

        // Prevent overlapping allocations.
        assert!(m.wave48_reserve_gpu_va(base, 65536,).is_err());

        assert!(m.wave48_release_gpu_va(base));
        assert_eq!(m.wave50_xmem_usage(), before);
    }

    #[test]
    fn phoenix_clxxxv_full_physical_mapping() {
        let mut m = GuestMemory::new();

        m.wave48_configure_gpu_va(4).unwrap();

        m.map_region(0x100000, 0x100000, MemoryPermissions::READ_WRITE)
            .unwrap();

        let count_ptr = 0x100000;
        let array = 0x100008;

        let pages = CLXXXV_RESERVATION_SIZE / 65536;

        assert_eq!(pages, 99776);

        m.write_u64(count_ptr, pages).unwrap();

        // Exercise the actual extended allocation when enabled,
        // otherwise verify the shared physical backing mechanism.
        let flags = if std::env::var_os("XENORA_CLXXXIV_PHYSICAL_FLAGS").is_some_and(|v| v == "1") {
            0x380
        } else {
            0x280
        };

        assert_eq!(m.cxiv_allocate_pages(flags, count_ptr, array,), Ok(pages));

        let before = m.wave50_xmem_usage();
        let base = reserve(&mut m, true).unwrap();

        assert_ne!(base, 0);

        // Reject duplicate page tokens before mapping.
        let first = m.read_u64(array).unwrap();
        let second = m.read_u64(array + 8).unwrap();

        m.write_u64(array + 8, first).unwrap();

        assert!(m.cxxvii_map_physical_pages(base, pages, array,).is_err());

        assert_eq!(m.wave50_xmem_usage(), before);

        m.write_u64(array + 8, second).unwrap();

        // Install the complete physical mapping.
        assert_eq!(m.cxxvii_map_physical_pages(base, pages, array,), Ok(base));

        let last = base + CLXXXV_RESERVATION_SIZE - 1;

        assert_eq!(m.read_u8(base), Ok(0));
        assert_eq!(m.read_u8(last), Ok(0));

        let mapped = m.wave50_xmem_usage();

        assert_eq!(mapped.0, before.0 + CLXXXV_RESERVATION_SIZE);

        // No dense allocation.
        assert_eq!(mapped.1, before.1);

        m.write_u8(base, 0x5a).unwrap();
        m.write_u8(last, 0xa5).unwrap();

        assert_eq!(m.read_u8(base), Ok(0x5a));
        assert_eq!(m.read_u8(last), Ok(0xa5));

        assert!(m.cxxviii_is_physical_span(base, CLXXXV_RESERVATION_SIZE,));

        // Reject duplicate mapping and freeing mapped pages.
        assert!(m.cxxvii_map_physical_pages(base, pages, array,).is_err());

        assert!(m.cxiv_free_pages(pages, array,).is_err());
    }
}
