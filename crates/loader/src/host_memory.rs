// SPDX-License-Identifier: GPL-3.0-or-later

//! Native process and system memory counters with explicit availability.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostMemorySnapshot {
    pub(crate) resident_bytes: Option<u64>,
    pub(crate) physical_footprint_bytes: Option<u64>,
    pub(crate) compressed_bytes: Option<u64>,
    pub(crate) anonymous_bytes: Option<u64>,
    pub(crate) system_compressor_bytes: Option<u64>,
    pub(crate) system_swap_used_bytes: Option<u64>,
}

impl HostMemorySnapshot {
    pub(crate) fn capture() -> Self {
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
    const HOST_VM_INFO64: c_int = 4;
    const HOST_VM_INFO64_REV1_COUNT: c_uint = 38;
    const MACH_PORT_NULL: c_uint = 0;

    // Public mach/task_info.h layout through TASK_VM_INFO_REV1.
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
        assert!(size_of::<TaskVmInfo>() == TASK_VM_INFO_REV1_COUNT as usize * size_of::<c_int>());
        assert!(offset_of!(TaskVmInfo, resident_size) == 16);
        assert!(offset_of!(TaskVmInfo, internal) == 48);
        assert!(offset_of!(TaskVmInfo, compressed) == 120);
        assert!(
            offset_of!(TaskVmInfo, phys_footprint)
                == TASK_VM_INFO_REV0_COUNT as usize * size_of::<c_int>()
        );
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
        let mut count = TASK_VM_INFO_REV1_COUNT;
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
            ..HostMemorySnapshot::default()
        }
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
                ..TaskVmInfo::default()
            };
            assert_eq!(task_snapshot(5, 38, &info), HostMemorySnapshot::default());
            assert_eq!(
                task_snapshot(KERN_SUCCESS, 35, &info),
                HostMemorySnapshot::default()
            );

            let rev0 = task_snapshot(KERN_SUCCESS, TASK_VM_INFO_REV0_COUNT, &info);
            assert_eq!(rev0.resident_bytes, Some(10));
            assert_eq!(rev0.physical_footprint_bytes, None);
            assert_eq!(rev0.compressed_bytes, Some(0));
            assert_eq!(rev0.anonymous_bytes, Some(30));

            let rev1 = task_snapshot(KERN_SUCCESS, TASK_VM_INFO_REV1_COUNT, &info);
            assert_eq!(rev1.physical_footprint_bytes, Some(20));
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
        }
    }
}
