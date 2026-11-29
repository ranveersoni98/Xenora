// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft STL thread compatibility exports. `_Thrd_abort` follows the
//! guest C runtime abort path — its legacy diagnostic argument is unused in
//! the Microsoft implementation. `_Thrd_hardware_concurrency` reports the
//! configured guest processor count, the bounded single-group model the
//! Win32 system information services expose. Both exports are partial: the
//! abort inherits the limits of the guest CRT abort, and the topology does
//! not model processor groups beyond the single bounded group.

use super::{ServicesState, process::ABORT_STATUS};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_abort",
        ServiceStatus::Partial,
        move |_, _, _| Err(ExitReason::ProcessExit(s.exit_process(ABORT_STATUS))),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_hardware_concurrency",
        ServiceStatus::Partial,
        move |_, _, _| Ok(u64::from(s.guest_profile.processors.clamp(1, 64))),
    );
}
