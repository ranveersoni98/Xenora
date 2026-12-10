// SPDX-License-Identifier: GPL-3.0-or-later

//! Handle ownership for the documented Manual and ThreadPool GDK task queue subset.

use super::ServicesState;
use super::events::{INFINITE, TICKS_PER_MILLI, Waitable};
use super::threads::{Pending, ThreadRequest};
use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
use crate::cpu::{ExitReason, Register};
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, GuestCallback, ImportRegistry, ServiceStatus,
    Win64Args,
};
use crate::memory::GuestMemory;
use crate::runtime::HResult;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MODULE: &str = "xgameruntime.dll";
const MAX_HANDLES: usize = 64;
const MAX_CALLBACKS_PER_PORT: usize = 32;
const ERROR_OUTOFMEMORY: u32 = 14;
const MANUAL: u32 = 0;
const THREAD_POOL: u32 = 1;
const SERIALIZED_THREAD_POOL: u32 = 2;
const IMMEDIATE: u32 = 3;
const E_ABORT: u64 = 0x8000_4004;

include!("gdk_queue_parts/types.rs");

include!("gdk_queue_parts/impl_handles_open.rs");

include!("gdk_queue_parts/impl_handles_waiters.rs");

include!("gdk_queue_parts/impl_handles_process.rs");

include!("gdk_queue_parts/impl_handles_termination.rs");

include!("gdk_queue_parts/dispatch_poll.rs");

include!("gdk_queue_parts/dispatch_task.rs");

include!("gdk_queue_parts/catalog_handlers.rs");

include!("gdk_queue_parts/submission_schedule.rs");

include!("gdk_queue_parts/submission_finish.rs");

include!("gdk_queue_parts/register.rs");

include!("gdk_queue_parts/tests_wave73.rs");

include!("gdk_queue_parts/tests_wave74.rs");

include!("gdk_queue_parts/tests_wave80.rs");

include!("gdk_queue_parts/tests_phoenix_queue_completion.rs");
