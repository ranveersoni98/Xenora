// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::process::Command;

use xenora_loader::ServicesState;

use super::input::bounded_file;

// Use the synthetic C: drive limits for admission before handing it the bytes.
const MAX_FILES: usize = 256;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct StartupFiles(Vec<(String, PathBuf)>);

impl StartupFiles {
    pub(super) fn push(&mut self, guest_path: String, host_path: PathBuf) -> Result<(), String> {
        if self.0.len() == MAX_FILES {
            return Err(format!(
                "a PE session accepts at most {MAX_FILES} startup files"
            ));
        }
        self.0.push((guest_path, host_path));
        Ok(())
    }

    pub(super) fn forward(&self, command: &mut Command) {
        for (guest_path, host_path) in &self.0 {
            command.arg("--startup-file").arg(guest_path).arg(host_path);
        }
    }

    pub(super) fn install(&self, state: &ServicesState) -> Result<(), String> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut remaining = MAX_BYTES;
        let mut snapshots = Vec::with_capacity(self.0.len());
        for (guest_path, host_path) in &self.0 {
            let bytes = bounded_file(host_path, remaining)
                .map_err(|error| format!("startup file for guest path {guest_path:?}: {error}"))?;
            remaining -= bytes.len() as u64;
            snapshots.push((guest_path.clone(), bytes));
        }
        state
            .install_startup_files(snapshots)
            .map_err(|error| format!("could not install startup files: {error}"))
    }
}
