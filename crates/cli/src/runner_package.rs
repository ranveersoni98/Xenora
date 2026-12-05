// SPDX-License-Identifier: GPL-3.0-or-later

//! The opt-in package drive of `xenora run`. `--package-mount <DIR>` puts a
//! host directory on the guest drive `P:` without ever writing to it, and
//! `--overlay-dir <DIR>` receives the guest's changes in a separate directory.
//! The worker admits both directories when it mounts them; the supervisor only
//! passes them on.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use xenora_loader::services::{PackageDriveConfig, PackageDriveError, ServicesState};

pub(super) const MOUNT_FLAG: &str = "--package-mount";
pub(super) const OVERLAY_FLAG: &str = "--overlay-dir";

/// How often, and how many times, a deadline retries while the guest holds its
/// state. Together they stay well within the supervisor's grace period.
const DEADLINE_PAUSE: Duration = Duration::from_millis(10);
const DEADLINE_ATTEMPTS: u32 = 50;

#[derive(Debug, Default)]
pub(super) struct PackageDriveOptions {
    package: Option<PathBuf>,
    overlay: Option<PathBuf>,
}

impl PackageDriveOptions {
    /// Take the directory of [`MOUNT_FLAG`] or [`OVERLAY_FLAG`]. Each may be
    /// given once.
    pub fn set(&mut self, flag: &str, value: Option<OsString>) -> Result<(), String> {
        let slot = if flag == MOUNT_FLAG {
            &mut self.package
        } else {
            &mut self.overlay
        };
        if slot.is_some() {
            return Err(format!("{flag} may be given once"));
        }
        let directory = value
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{flag} needs a directory"))?;
        *slot = Some(PathBuf::from(directory));
        Ok(())
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.overlay.is_some() && self.package.is_none() {
            return Err("--overlay-dir needs --package-mount");
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.package.is_none() && self.overlay.is_none()
    }

    /// Pass the selected directories to the worker process, byte for byte.
    pub fn forward(&self, command: &mut Command) {
        for (flag, directory) in [(MOUNT_FLAG, &self.package), (OVERLAY_FLAG, &self.overlay)] {
            if let Some(directory) = directory {
                command.arg(flag).arg(directory);
            }
        }
    }

    /// Mount the drive in the worker's guest state, and say whether it takes
    /// changes. Without [`MOUNT_FLAG`] nothing happens.
    pub fn mount(&self, state: &ServicesState) -> Result<Option<bool>, PackageDriveError> {
        let Some(package_root) = &self.package else {
            return Ok(None);
        };
        state.mount_package_drive(&PackageDriveConfig {
            package_root: package_root.clone(),
            overlay_root: self.overlay.clone(),
        })?;
        Ok(Some(self.overlay.is_some()))
    }
}

/// Write what the guest left cached on the package drive before a deadline
/// stops the process. A guest that does not release its state in time loses
/// those changes, and this says so.
pub(super) fn sync_before_exit(state: &ServicesState) {
    for _ in 0..DEADLINE_ATTEMPTS {
        match state.try_sync_package_drive() {
            Some(Ok(())) => return,
            Some(Err(error)) => {
                eprintln!("package drive: {error}");
                return;
            }
            None => std::thread::sleep(DEADLINE_PAUSE),
        }
    }
    eprintln!("package drive: unwritten changes were lost; the guest still held its state");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_overlay_needs_a_package_and_each_flag_is_given_once() {
        let mut options = PackageDriveOptions::default();
        assert!(options.is_empty());
        options.set(OVERLAY_FLAG, Some("changes".into())).unwrap();
        assert_eq!(
            options.validate(),
            Err("--overlay-dir needs --package-mount")
        );
        options.set(MOUNT_FLAG, Some("package".into())).unwrap();
        options.validate().unwrap();
        for flag in [MOUNT_FLAG, OVERLAY_FLAG] {
            assert_eq!(
                options.set(flag, Some("again".into())),
                Err(format!("{flag} may be given once"))
            );
        }
        for value in [None, Some(OsString::new())] {
            assert_eq!(
                PackageDriveOptions::default().set(MOUNT_FLAG, value),
                Err("--package-mount needs a directory".to_owned())
            );
        }

        let mut command = Command::new("worker");
        options.forward(&mut command);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--package-mount", "package", "--overlay-dir", "changes"]
        );
    }
}
