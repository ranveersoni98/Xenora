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
mod cabinet_guest;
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
mod crt_wformat;
mod crt_wide;
mod cxx;
mod cxx_abi;
pub mod d3d12_device;
mod d3d12_xs_fixture;
mod d3d_root_blob;
mod datetime;
mod dstorage_identity;
mod dxgi;
mod environment;
mod errors;
mod eventing;
mod events;
mod ffx_loader_public;
mod file_mapping;
mod files;
mod gameinput_v0;
pub mod gaming_runtime;
pub(crate) mod gdk_queue;
mod graphics;
mod graphics_frame;
mod heap;
mod http_request;
mod iocp;
mod locale;
mod media_foundation;
mod mf_attributes;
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
mod network;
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
mod registry;
mod startup_info;
mod static_cxx;
mod synch;
pub(crate) use synch::{
    init_once_owner, section_owner_is_free, section_owner_thread, srw_can_acquire,
};
// Object waits block on their waitable's own condition (see the function's
// docs); the scheduler's park path calls this through the services facade.
pub(crate) use events::park_on_object_wait;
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
mod winhttp;
mod winrt;
mod winrt_activation;
mod winsock;
mod xapu_queue;
mod xasync;
pub mod xaudio2;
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
pub use startup_info::{ProcessStartupInfo, StartupInfoError};
pub use xinput::{XInputBatteryChargeState, XInputBatteryState, XInputControllerState};

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{
    ALLOCATION_GRANULARITY, GuestMemory, MemoryError, MemoryPermissions, ProtectionError,
    SparsePageStorage, USER_MAX_END, USER_MIN_ADDRESS, VirtualError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::Instant;

const CURRENT_PROCESS: u64 = u64::MAX;
const CURRENT_THREAD: u64 = u64::MAX - 1;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_NOT_SUPPORTED: u32 = 50;
/// Locking a range that overlaps an existing lock fails with this error.
pub(crate) const ERROR_LOCK_VIOLATION: u32 = 33;
pub(crate) const ERROR_NOT_LOCKED: u32 = 158;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INVALID_NAME: u32 = 123;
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

include!("services_parts/clock.rs");

include!("services_parts/objects.rs");

include!("services_parts/state.rs");

include!("services_parts/registration.rs");

include!("services_parts/handlers.rs");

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
    use crate::memory::{GuestMemory, MemoryError, SharedMemory};

    const MODULE: &str = "api-ms-win-crt-private-l1-1-0.dll";

    /// A little-endian UTF-16 read source: the exclusive path reads the
    /// `GuestMemory` directly, the shared path goes through each region's
    /// own lock.
    trait U16Source {
        fn read_guest_u16(&self, address: u64) -> Result<u16, MemoryError>;
    }

    impl U16Source for GuestMemory {
        fn read_guest_u16(&self, address: u64) -> Result<u16, MemoryError> {
            self.read_u16(address)
        }
    }

    impl U16Source for SharedMemory<'_> {
        fn read_guest_u16(&self, address: u64) -> Result<u16, MemoryError> {
            let mut bytes = [0u8; 2];
            self.read_bytes(address, &mut bytes)?;
            Ok(u16::from_le_bytes(bytes))
        }
    }

    fn advance(ptr: u64) -> Result<u64, ExitReason> {
        ptr.checked_add(2)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
    }

    fn wcschr(memory: &impl U16Source, mut ptr: u64, target: u16) -> Result<u64, ExitReason> {
        loop {
            let ch = memory
                .read_guest_u16(ptr)
                .map_err(ExitReason::MemoryFault)?;

            if ch == target {
                return Ok(ptr);
            }
            if ch == 0 {
                return Ok(0);
            }
            ptr = advance(ptr)?;
        }
    }

    fn wcsstr(memory: &impl U16Source, mut haystack: u64, needle: u64) -> Result<u64, ExitReason> {
        let first = memory
            .read_guest_u16(needle)
            .map_err(ExitReason::MemoryFault)?;

        if first == 0 {
            return Ok(haystack);
        }

        loop {
            let ch = memory
                .read_guest_u16(haystack)
                .map_err(ExitReason::MemoryFault)?;

            if ch == 0 {
                return Ok(0);
            }

            if ch == first {
                let mut h = haystack;
                let mut n = needle;

                loop {
                    let expected = memory.read_guest_u16(n).map_err(ExitReason::MemoryFault)?;

                    if expected == 0 {
                        return Ok(haystack);
                    }

                    let actual = memory.read_guest_u16(h).map_err(ExitReason::MemoryFault)?;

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
                |args, _, memory| wcschr(&*memory, args.rcx, args.rdx as u16),
            );
            // Read-only UTF-16 scan: every access goes through the shared
            // byte accessors, so it can run beside other guest slices.
            registry.set_shared_handler(MODULE, "wcschr", |args, _, memory| {
                wcschr(memory, args.rcx, args.rdx as u16)
            });
        }

        if !registry.has_binding(MODULE, "wcsstr") {
            registry.register_with_status(
                MODULE,
                "wcsstr",
                ServiceStatus::Implemented,
                |args, _, memory| wcsstr(&*memory, args.rcx, args.rdx),
            );
            registry.set_shared_handler(MODULE, "wcsstr", |args, _, memory| {
                wcsstr(memory, args.rcx, args.rdx)
            });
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

fn phoenix_clxxxv_reserve(
    memory: &mut GuestMemory,
    address: u64,
    size: u64,
    kind: u64,
    attributes: u64,
    protection: u32,
    reservation_size: Option<u64>,
) -> Option<u64> {
    if size != reservation_size?
        || (address, kind, attributes, protection) != (0, 0x20402000, 0x23, 0x2004)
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

    const CLXXXV_RESERVATION_SIZE: u64 = crate::console_profile::SERIES_X_RESERVATION_SIZE;
    const SERIES_S_RESERVATION_SIZE: u64 = crate::console_profile::SERIES_S_RESERVATION_SIZE;

    fn reserve(memory: &mut GuestMemory, enabled: bool) -> Option<u64> {
        phoenix_clxxxv_reserve(
            memory,
            0,
            CLXXXV_RESERVATION_SIZE,
            0x20402000,
            0x23,
            0x2004,
            enabled.then_some(CLXXXV_RESERVATION_SIZE),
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
                    Some(CLXXXV_RESERVATION_SIZE),
                ),
                None
            );
        }
    }

    #[test]
    fn phoenix_clxxxv_series_s_page_count() {
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        let before = m.wave50_xmem_usage();
        let reserve_pages = |m: &mut GuestMemory, pages: u64| {
            phoenix_clxxxv_reserve(
                m, 0, pages * 65536, 0x20402000, 0x23, 0x2004, Some(SERIES_S_RESERVATION_SIZE),
            )
        };
        assert_eq!(reserve_pages(&mut m, 99776), None);
        assert_eq!(
            phoenix_clxxxv_reserve(
                &mut m, 0, SERIES_S_RESERVATION_SIZE, 0x20402000, 0x23, 0x2004,
                Some(CLXXXV_RESERVATION_SIZE),
            ),
            None
        );
        assert_eq!(reserve_pages(&mut m, 63631), None);
        assert_eq!(reserve_pages(&mut m, 63633), None);
        let base = reserve_pages(&mut m, 63632).unwrap();
        assert_ne!(base, 0);
        assert!(!m.can_read(base + 63632 * 65536 - 1, 1));
        assert_eq!(m.wave50_xmem_usage(), before);
        assert!(m.wave48_release_gpu_va(base));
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

        // Reject duplicate mapping.
        assert!(m.cxxvii_map_physical_pages(base, pages, array,).is_err());

        // Freeing still-mapped tokens is tolerated: the reference model
        // frees what it can and always succeeds, and a mapped view keeps
        // its backing alive (see `cxiv_free_pages` in memory.rs). The
        // mapped bytes must therefore survive the free.
        assert_eq!(m.cxiv_free_pages(pages, array,), Ok(()));
        assert_eq!(m.read_u8(base), Ok(0x5a));
        assert_eq!(m.read_u8(last), Ok(0xa5));
    }
}
