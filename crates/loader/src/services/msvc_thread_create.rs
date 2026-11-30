// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft STL legacy thread creation, following the pinned `cthread.cpp`
//! implementation. `_Thrd_create` starts the worker through the same CRT
//! thread machinery `_beginthreadex` uses and fills the sixteen-byte
//! descriptor `_Thrd_join` consumes: the thread handle in the first word,
//! the thread identifier at offset eight.
//!
//! The Microsoft implementation hand-shakes because the binder lives on the
//! creator's stack: the worker copies the startup arguments before the
//! creator may return. The hand-off is vacuous here — the startup function
//! and parameter are captured in the worker's initial processor state when
//! the thread is created, so the arguments are taken before `_Thrd_create`
//! returns and no copy can be lost. The condition notification drain the
//! Microsoft runner invokes after the user function returns runs for every
//! guest thread at exit; see `msvc_xnotify`.

use super::threads::ThreadRequest;
use super::{ERROR_NOACCESS, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

const THRD_SUCCESS: u64 = 0;
const THRD_ERROR: u64 = 4;

/// The `_Thrd_t` descriptor offsets: the thread handle in the first word,
/// the identifier at offset eight of the sixteen-byte record.
const THRD_ID: u64 = 8;
const DESCRIPTOR_OUTPUT_BYTES: usize = THRD_ID as usize + size_of::<u32>();

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_create",
        ServiceStatus::Implemented,
        move |args, cpu, memory: &mut GuestMemory| {
            let thr = args.rcx;
            let start = args.rdx;
            let parameter = args.r8;
            if thr == 0 || start == 0 || !s.hooks.is_attached() {
                return Ok(THRD_ERROR);
            }
            // create_thread writes the ID and publishes the worker. Validate
            // both output fields before either write and omit the ABI padding.
            if memory.check_write(thr, DESCRIPTOR_OUTPUT_BYTES).is_err() {
                return s.fail(cpu.gs_base, ERROR_NOACCESS, THRD_ERROR);
            }
            let request = ThreadRequest {
                stack: 0,
                start,
                parameter,
                suspended: false,
                reservation: false,
                id_output: thr + THRD_ID,
            };
            let handle = s.create_thread(cpu.gs_base, memory, &request)?;
            if handle == 0 {
                return Ok(THRD_ERROR);
            }
            memory
                .write_u64(thr, handle)
                .map_err(ExitReason::MemoryFault)?;
            Ok(THRD_SUCCESS)
        },
    );
}
