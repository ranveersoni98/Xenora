// SPDX-License-Identifier: GPL-3.0-or-later

//! Host-side user data for Xenora: per-game configuration, achievement
//! progress and the game-identity record.
//!
//! The crate is deliberately dependency-free. It contains an original bounded
//! JSON reader and writer, atomic file replacement, advisory file locking and
//! versioned schemas. It never talks to the guest and never performs graphics or
//! network work.

#![forbid(unsafe_code)]

pub mod achievements;
pub mod atomic;
pub mod config;
pub mod identity;
pub mod json;
pub mod lock;
pub mod paths;
mod sha256;
pub mod state;
pub mod time;
