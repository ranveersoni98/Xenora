// SPDX-License-Identifier: GPL-3.0-or-later

//! Host process measurements through the macOS `libproc` interface.

/// What the host process holds at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    /// Physical footprint, the figure Activity Monitor reports.
    pub footprint: u64,
    /// Largest footprint the process has had.
    pub peak_footprint: u64,
    pub threads: u64,
    pub descriptors: u64,
}

#[cfg(target_os = "macos")]
pub fn usage() -> Result<Usage, String> {
    use std::mem::{MaybeUninit, size_of};

    let pid = std::process::id() as libc::c_int;
    let mut resources = MaybeUninit::<libc::rusage_info_v4>::zeroed();
    // SAFETY: the buffer is a rusage_info_v4, the structure RUSAGE_INFO_V4
    // fills, and lives for the whole call.
    let status =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, resources.as_mut_ptr().cast()) };
    if status != 0 {
        return Err(format!(
            "proc_pid_rusage: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: the call succeeded and filled the structure.
    let resources = unsafe { resources.assume_init() };

    let mut task = MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: the buffer and size describe one proc_taskinfo.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            task.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return Err("proc_pidinfo(PROC_PIDTASKINFO) failed".into());
    }
    // SAFETY: the full structure was written.
    let task = unsafe { task.assume_init() };

    // SAFETY: a null buffer asks only for the space the list needs.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Err("proc_pidinfo(PROC_PIDLISTFDS) failed".into());
    }
    let entry = size_of::<libc::proc_fdinfo>();
    let mut list = vec![0u8; needed as usize + 64 * entry];
    // SAFETY: the pointer and length describe the writable buffer.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            list.as_mut_ptr().cast(),
            list.len() as libc::c_int,
        )
    };
    if written <= 0 {
        return Err("could not list descriptors".into());
    }
    Ok(Usage {
        footprint: resources.ri_phys_footprint,
        peak_footprint: resources.ri_lifetime_max_phys_footprint,
        threads: task.pti_threadnum as u64,
        descriptors: (written as usize / entry) as u64,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn usage() -> Result<Usage, String> {
    Err("process measurements need macOS".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn measurements_move_with_what_the_process_holds() {
        let before = usage().expect("usage");
        let block = vec![1u8; 32 << 20];
        let file = std::fs::File::open("/dev/null").expect("a descriptor");
        let after = usage().expect("usage");
        assert!(
            after.footprint >= before.footprint + (24 << 20),
            "{after:?}"
        );
        assert!(after.peak_footprint >= after.footprint);
        assert!(after.descriptors > before.descriptors || before.descriptors > 64);
        assert!(before.threads >= 1);
        std::hint::black_box((&block, &file));
    }
}
