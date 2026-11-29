// SPDX-License-Identifier: GPL-3.0-or-later

//! Descriptors shared by the PE supervisors and their fresh workers.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

// POSIX <unistd.h>. Duplicating onto a distinct descriptor clears its
// close-on-exec flag. Duplicating onto itself only checks that it is open.
unsafe extern "C" {
    fn dup2(source: RawFd, destination: RawFd) -> RawFd;
}

/// Keep an endpoint owned by the command and inherit it at a distinct descriptor.
pub fn inherit_endpoint(
    command: &mut Command,
    endpoint: OwnedFd,
    invalid_stdio: &'static str,
) -> io::Result<RawFd> {
    let reserved = endpoint.try_clone()?;
    let fd = reserved.as_raw_fd();
    if endpoint.as_raw_fd() <= 2 || fd <= 2 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, invalid_stdio));
    }

    // SAFETY: both descriptors are owned by the closure and the only operation
    // before exec is the async-signal-safe dup2 of one live descriptor onto another.
    unsafe {
        command.pre_exec(move || {
            if dup2(endpoint.as_raw_fd(), reserved.as_raw_fd()) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(fd)
}

/// Adopt an exec-inherited endpoint and keep a close-on-exec duplicate.
///
/// # Safety
/// A live non-stdio descriptor must be unclaimed and owned by the caller.
pub unsafe fn adopt_endpoint(fd: RawFd, invalid_stdio: &'static str) -> io::Result<OwnedFd> {
    validate_endpoint(fd, invalid_stdio)?;
    // SAFETY: the descriptor is live and the caller owns it.
    let inherited = unsafe { OwnedFd::from_raw_fd(fd) };
    inherited.try_clone()
}

/// Check a worker descriptor before any endpoint adoption can allocate a new one.
pub fn validate_endpoint(fd: RawFd, invalid_stdio: &'static str) -> io::Result<()> {
    if fd <= 2 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, invalid_stdio));
    }
    // SAFETY: same-descriptor dup2 only checks whether the descriptor is live.
    if unsafe { dup2(fd, fd) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
