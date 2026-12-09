// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared host support for Xenora's command-line tools.

#[path = "runner_export.rs"]
pub mod guest_file_export;

#[path = "runner_diagnostics/frame_profile.rs"]
pub mod frame_profile;

#[path = "runner_graphics.rs"]
pub mod hosted_graphics;

pub mod host_output;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod cinematic;
pub mod persistent_session;
pub mod startup_environment;

#[doc(hidden)]
pub mod worker_endpoint;
