// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared host support for Xenora's command-line tools.

#[path = "runner_graphics.rs"]
pub mod hosted_graphics;

pub mod host_output;
pub mod persistent_session;
pub mod startup_environment;
