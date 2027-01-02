// SPDX-License-Identifier: GPL-3.0-or-later

//! Native process and system memory counters with explicit availability.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// One `TASK_VM_INFO` capture of this process. Every counter is `Option`:
/// `None` means the running kernel or platform did not provide it, which is
/// different from a genuine zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostMemorySnapshot {
    pub resident_bytes: Option<u64>,
    pub physical_footprint_bytes: Option<u64>,
    pub compressed_bytes: Option<u64>,
    pub anonymous_bytes: Option<u64>,
    /// `purgeable_volatile_resident` (REV0): resident purgeable-volatile
    /// bytes, droppable by the kernel under memory pressure.
    pub purgeable_volatile_resident_bytes: Option<u64>,
    /// `ledger_phys_footprint_peak` (REV3, signed ledger accounting).
    pub ledger_phys_footprint_peak_bytes: Option<u64>,
    /// `ledger_purgeable_nonvolatile` (REV3, signed ledger accounting).
    pub ledger_purgeable_nonvolatile_bytes: Option<u64>,
    /// `ledger_purgeable_volatile` (REV3, signed ledger accounting).
    pub ledger_purgeable_volatile_bytes: Option<u64>,
    pub system_compressor_bytes: Option<u64>,
    pub system_swap_used_bytes: Option<u64>,
}

/// Whether `[phase-footprint]` startup logging is enabled
/// (`XENORA_PHASE_FOOTPRINT=1`), read once and cached. When unset this is
/// a single `OnceLock` load, so call sites cost nothing in normal runs.
fn phase_footprint_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_PHASE_FOOTPRINT").is_some_and(|value| value == "1")
    })
}

fn phase_mb(bytes: Option<u64>) -> String {
    bytes.map_or_else(
        || "unavailable".to_owned(),
        |bytes| format!("{:.1}", bytes as f64 / 1_048_576.0),
    )
}

/// Emit one `[phase-footprint]` line for a startup phase, reusing the same
/// `TASK_VM_INFO` snapshot as the memory ledger. No-op (one cached-bool
/// check) unless `XENORA_PHASE_FOOTPRINT=1`.
pub fn log_phase_footprint(phase: &str) {
    if !phase_footprint_enabled() {
        return;
    }
    let host = HostMemorySnapshot::capture();
    eprintln!(
        "[phase-footprint] phase={phase} footprint_mb={} anonymous_mb={} compressed_mb={}",
        phase_mb(host.physical_footprint_bytes),
        phase_mb(host.anonymous_bytes),
        phase_mb(host.compressed_bytes),
    );
}

/// Emit the `scheduler-milestone` phase line on the first scheduler
/// milestone that observes completed storage work, and never again.
pub fn log_phase_footprint_first_storage(storage_completed: u64) {
    if storage_completed == 0 || !phase_footprint_enabled() {
        return;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        log_phase_footprint("scheduler-milestone");
    }
}

impl HostMemorySnapshot {
    /// Capture this process's native memory counters. Fields the running
    /// kernel does not report stay `None`.
    pub fn capture() -> Self {
        #[cfg(target_os = "macos")]
        {
            darwin::capture()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_mb_formats_mebibytes_and_unavailable() {
        assert_eq!(phase_mb(Some(0)), "0.0");
        assert_eq!(phase_mb(Some(1_048_576)), "1.0");
        assert_eq!(phase_mb(Some(1_572_864)), "1.5");
        assert_eq!(phase_mb(None), "unavailable");
    }
}

#[cfg(target_os = "macos")]
mod darwin {
    use std::ffi::{c_char, c_int, c_uint, c_void};
    use std::mem::{offset_of, size_of};
    use std::ptr;

    use super::HostMemorySnapshot;

    const KERN_SUCCESS: c_int = 0;
    const TASK_VM_INFO: c_int = 22;
    const TASK_VM_INFO_REV0_COUNT: c_uint = 36;
    const TASK_VM_INFO_REV1_COUNT: c_uint = 38;
    const TASK_VM_INFO_REV3_COUNT: c_uint = 84;
    const HOST_VM_INFO64: c_int = 4;
    const HOST_VM_INFO64_REV1_COUNT: c_uint = 38;
    const MACH_PORT_NULL: c_uint = 0;

    // Public mach/task_info.h layout through TASK_VM_INFO_REV3 (SDK 27.2;
    // unchanged from 26.5 for this struct). Counts are in 4-byte naturals:
    // REV0=36 ends before `phys_footprint`; REV1=38 adds it; REV2=42 adds
    // min/max address; REV3=84 adds the signed ledger block. Field offsets
    // read below: resident_size 16, internal 48, compressed 120,
    // phys_footprint 144, purgeable_volatile_resident 104,
    // ledger_phys_footprint_peak 168, ledger_purgeable_nonvolatile 176,
    // ledger_purgeable_volatile 192. REV4+ are not requested: REV6/7 are
    // unsafe to extend naively in Rust, because the C layout places
    // `ledger_swapins` at 348 (4 bytes after the i32 `decompressions`),
    // while Rust `repr(C)` aligns the following i64 to 8, shifting it
    // and the REV7 neural fields by 4.
    #[repr(C)]
    #[derive(Default)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: c_int,
        page_size: c_int,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
        min_address: u64,
        max_address: u64,
        ledger_phys_footprint_peak: i64,
        ledger_purgeable_nonvolatile: i64,
        ledger_purgeable_novolatile_compressed: i64,
        ledger_purgeable_volatile: i64,
        ledger_purgeable_volatile_compressed: i64,
        ledger_tag_network_nonvolatile: i64,
        ledger_tag_network_nonvolatile_compressed: i64,
        ledger_tag_network_volatile: i64,
        ledger_tag_network_volatile_compressed: i64,
        ledger_tag_media_footprint: i64,
        ledger_tag_media_footprint_compressed: i64,
        ledger_tag_media_nofootprint: i64,
        ledger_tag_media_nofootprint_compressed: i64,
        ledger_tag_graphics_footprint: i64,
        ledger_tag_graphics_footprint_compressed: i64,
        ledger_tag_graphics_nofootprint: i64,
        ledger_tag_graphics_nofootprint_compressed: i64,
        ledger_tag_neural_footprint: i64,
        ledger_tag_neural_footprint_compressed: i64,
        ledger_tag_neural_nofootprint: i64,
        ledger_tag_neural_nofootprint_compressed: i64,
    }

    // Public mach/vm_statistics.h layout through HOST_VM_INFO64_REV1.
    #[repr(C)]
    #[derive(Default)]
    struct HostVmInfo {
        free_count: c_uint,
        active_count: c_uint,
        inactive_count: c_uint,
        wire_count: c_uint,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: c_uint,
        speculative_count: c_uint,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: c_uint,
        throttled_count: c_uint,
        external_page_count: c_uint,
        internal_page_count: c_uint,
        total_uncompressed_pages_in_compressor: u64,
    }

    // Public sys/sysctl.h layout for vm.swapusage.
    #[repr(C)]
    #[derive(Default)]
    struct SwapUsage {
        total: u64,
        available: u64,
        used: u64,
        page_size: u32,
        encrypted: c_int,
    }

    const _: () = {
        assert!(size_of::<c_int>() == 4);
        assert!(size_of::<TaskVmInfo>() == TASK_VM_INFO_REV3_COUNT as usize * size_of::<c_int>());
        assert!(offset_of!(TaskVmInfo, resident_size) == 16);
        assert!(offset_of!(TaskVmInfo, internal) == 48);
        assert!(offset_of!(TaskVmInfo, purgeable_volatile_resident) == 104);
        assert!(offset_of!(TaskVmInfo, compressed) == 120);
        assert!(
            offset_of!(TaskVmInfo, phys_footprint)
                == TASK_VM_INFO_REV0_COUNT as usize * size_of::<c_int>()
        );
        assert!(offset_of!(TaskVmInfo, ledger_phys_footprint_peak) == 168);
        assert!(offset_of!(TaskVmInfo, ledger_purgeable_nonvolatile) == 176);
        assert!(offset_of!(TaskVmInfo, ledger_purgeable_volatile) == 192);
        assert!(size_of::<HostVmInfo>() == HOST_VM_INFO64_REV1_COUNT as usize * size_of::<c_int>());
        assert!(offset_of!(HostVmInfo, compressor_page_count) == 128);
        assert!(size_of::<SwapUsage>() == 32);
        assert!(offset_of!(SwapUsage, used) == 16);
    };

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        static vm_kernel_page_size: usize;

        fn task_info(task: c_uint, flavor: c_int, info: *mut c_int, count: *mut c_uint) -> c_int;
        fn mach_host_self() -> c_uint;
        fn host_statistics64(
            host: c_uint,
            flavor: c_int,
            info: *mut c_int,
            count: *mut c_uint,
        ) -> c_int;
        fn mach_port_deallocate(task: c_uint, name: c_uint) -> c_int;
        fn sysctlbyname(
            name: *const c_char,
            old: *mut c_void,
            old_len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }

    pub(super) fn capture() -> HostMemorySnapshot {
        // SAFETY: libSystem provides the borrowed task-self port initialized for this process.
        let task = unsafe { mach_task_self_ };
        let mut info = TaskVmInfo::default();
        // Requesting a newer revision is safe on older kernels: they fill
        // only up to their own revision and report it in `count`, which
        // `task_snapshot` gates each field group on.
        let mut count = TASK_VM_INFO_REV3_COUNT;
        // SAFETY: The aligned output buffer holds exactly the advertised count of Mach words.
        let result = unsafe {
            task_info(
                task,
                TASK_VM_INFO,
                ptr::from_mut(&mut info).cast(),
                &mut count,
            )
        };

        HostMemorySnapshot {
            system_compressor_bytes: system_compressor_bytes(task),
            system_swap_used_bytes: system_swap_used_bytes(),
            ..task_snapshot(result, count, &info)
        }
    }

    fn task_snapshot(result: c_int, count: c_uint, info: &TaskVmInfo) -> HostMemorySnapshot {
        if result != KERN_SUCCESS || count < TASK_VM_INFO_REV0_COUNT {
            return HostMemorySnapshot::default();
        }
        HostMemorySnapshot {
            resident_bytes: Some(info.resident_size),
            physical_footprint_bytes: (count >= TASK_VM_INFO_REV1_COUNT)
                .then_some(info.phys_footprint),
            compressed_bytes: Some(info.compressed),
            anonymous_bytes: Some(info.internal),
            purgeable_volatile_resident_bytes: Some(info.purgeable_volatile_resident),
            ledger_phys_footprint_peak_bytes: ledger_bytes(count, info.ledger_phys_footprint_peak),
            ledger_purgeable_nonvolatile_bytes: ledger_bytes(
                count,
                info.ledger_purgeable_nonvolatile,
            ),
            ledger_purgeable_volatile_bytes: ledger_bytes(count, info.ledger_purgeable_volatile),
            ..HostMemorySnapshot::default()
        }
    }

    /// Ledger fields are signed i64 accounting values present only from
    /// REV3. A negative value is reported as unavailable, never wrapped.
    fn ledger_bytes(count: c_uint, value: i64) -> Option<u64> {
        if count < TASK_VM_INFO_REV3_COUNT {
            return None;
        }
        u64::try_from(value).ok()
    }

    fn system_compressor_bytes(task: c_uint) -> Option<u64> {
        // SAFETY: mach_host_self takes no arguments and returns a send right owned by this caller.
        let host = unsafe { mach_host_self() };
        if host == MACH_PORT_NULL {
            return None;
        }
        let mut info = HostVmInfo::default();
        let mut count = HOST_VM_INFO64_REV1_COUNT;
        // SAFETY: The output buffer holds the advertised count. Release only the host send right
        // acquired above. libSystem initializes the kernel page size before this code runs.
        let (result, page_size) = unsafe {
            let result = host_statistics64(
                host,
                HOST_VM_INFO64,
                ptr::from_mut(&mut info).cast(),
                &mut count,
            );
            mach_port_deallocate(task, host);
            (result, vm_kernel_page_size as u64)
        };
        compressor_bytes(result, count, info.compressor_page_count, page_size)
    }

    fn compressor_bytes(
        result: c_int,
        count: c_uint,
        compressor_pages: c_uint,
        page_size: u64,
    ) -> Option<u64> {
        let minimum_count = (offset_of!(HostVmInfo, compressor_page_count) + size_of::<c_uint>())
            / size_of::<c_int>();
        if result != KERN_SUCCESS || (count as usize) < minimum_count || page_size == 0 {
            return None;
        }
        u64::from(compressor_pages).checked_mul(page_size)
    }

    fn system_swap_used_bytes() -> Option<u64> {
        let mut usage = SwapUsage::default();
        let mut len = size_of::<SwapUsage>();
        // SAFETY: The name is NUL-terminated and the writable buffer holds the supplied length.
        // A null input pointer and zero input length request a read only.
        let result = unsafe {
            sysctlbyname(
                c"vm.swapusage".as_ptr(),
                ptr::from_mut(&mut usage).cast(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        };
        swap_used_bytes(result, len, &usage)
    }

    fn swap_used_bytes(result: c_int, len: usize, usage: &SwapUsage) -> Option<u64> {
        (result == 0 && len == size_of::<SwapUsage>()).then_some(usage.used)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn task_info_count_controls_availability() {
            let info = TaskVmInfo {
                resident_size: 10,
                phys_footprint: 20,
                compressed: 0,
                internal: 30,
                purgeable_volatile_resident: 40,
                ledger_phys_footprint_peak: 50,
                ledger_purgeable_nonvolatile: -1,
                ledger_purgeable_volatile: 60,
                ..TaskVmInfo::default()
            };
            assert_eq!(task_snapshot(5, 84, &info), HostMemorySnapshot::default());
            assert_eq!(
                task_snapshot(KERN_SUCCESS, 35, &info),
                HostMemorySnapshot::default()
            );

            let rev0 = task_snapshot(KERN_SUCCESS, TASK_VM_INFO_REV0_COUNT, &info);
            assert_eq!(rev0.resident_bytes, Some(10));
            assert_eq!(rev0.physical_footprint_bytes, None);
            assert_eq!(rev0.compressed_bytes, Some(0));
            assert_eq!(rev0.anonymous_bytes, Some(30));
            assert_eq!(rev0.purgeable_volatile_resident_bytes, Some(40));
            assert_eq!(rev0.ledger_phys_footprint_peak_bytes, None);

            let rev1 = task_snapshot(KERN_SUCCESS, TASK_VM_INFO_REV1_COUNT, &info);
            assert_eq!(rev1.physical_footprint_bytes, Some(20));
            assert_eq!(rev1.ledger_phys_footprint_peak_bytes, None);
            assert_eq!(rev1.ledger_purgeable_volatile_bytes, None);

            let rev3 = task_snapshot(KERN_SUCCESS, TASK_VM_INFO_REV3_COUNT, &info);
            assert_eq!(rev3.ledger_phys_footprint_peak_bytes, Some(50));
            // Negative ledger accounting is unavailable, not wrapped.
            assert_eq!(rev3.ledger_purgeable_nonvolatile_bytes, None);
            assert_eq!(rev3.ledger_purgeable_volatile_bytes, Some(60));
        }

        #[test]
        fn system_measurements_distinguish_zero_and_unavailable() {
            assert_eq!(compressor_bytes(KERN_SUCCESS, 33, 2, 16384), Some(32768));
            assert_eq!(compressor_bytes(KERN_SUCCESS, 33, 0, 16384), Some(0));
            assert_eq!(compressor_bytes(KERN_SUCCESS, 32, 2, 16384), None);
            assert_eq!(compressor_bytes(KERN_SUCCESS, 33, 2, 0), None);
            assert_eq!(compressor_bytes(KERN_SUCCESS, 33, 2, u64::MAX), None);
            assert_eq!(compressor_bytes(5, 33, 2, 16384), None);
            let swap = SwapUsage::default();
            assert_eq!(swap_used_bytes(0, 32, &swap), Some(0));
            assert_eq!(swap_used_bytes(-1, 32, &swap), None);
            assert_eq!(swap_used_bytes(0, 16, &swap), None);
        }

        #[test]
        fn native_self_snapshot_reports_task_counters() {
            let snapshot = HostMemorySnapshot::capture();
            assert!(snapshot.resident_bytes.is_some_and(|bytes| bytes > 0));
            assert!(
                snapshot
                    .physical_footprint_bytes
                    .is_some_and(|bytes| bytes > 0)
            );
            assert!(snapshot.compressed_bytes.is_some());
            assert!(snapshot.anonymous_bytes.is_some());
            assert!(snapshot.purgeable_volatile_resident_bytes.is_some());
        }
    }
}
