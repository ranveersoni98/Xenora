// SPDX-License-Identifier: GPL-3.0-or-later

//! Private `xgameruntime.dll` export surface.
//!
//! `xgameruntime.lib`'s static `XGameRuntimeInitialize` loads
//! `xgameruntime.dll` and resolves `InitializeApiImpl`, `InitializeApiImplEx`,
//! `InitializeApiImplEx2`, `QueryApiImpl`, `UninitializeApiImpl` and
//! `XErrorReport` with `GetProcAddress`. It refuses to initialize when any of
//! them is missing. None of the six has a public callable signature in the
//! Windows SDK, so the ABI here is the one an independently written compatible
//! implementation and the measured retail call sequence establish (Palmetto,
//! GPL-3.0: facts only, no code copied):
//!
//! - Legacy authored callers use two checked 32-bit words.
//! - The experimental mode-2 decoder preserves two 64-bit words; each
//!   has a low and high 32-bit component. Evidence: user-observed argument
//!   normalization in a signed Windows reference, not a complete ABI.
//! - Modes other than the legacy default and mode 2 are not supported by
//!   this synthetic provider. A non-null Ex2 options pointer is admitted
//!   only for the default payload shape the authored contract documents
//!   (`super::authored_dll_contract`: words `1, 0` and a zero qword); any
//!   other payload is refused rather than ignored.
//! - `QueryApiImpl(const GUID* class_id, REFIID iid, void** out)`
//! - `UninitializeApiImpl()`
//! - `XErrorReport(HRESULT, const char*)`
//!
//! `QueryApiImpl` is a class factory. `xgameruntime.lib`'s thunks pass the
//! class id as the interface id too, then call one vtable slot with the
//! function's own arguments after `this`. This module serves the threading
//! class (Xenora already implements the documented `XAsync` and
//! `XTaskQueue` functions it declares), the user class and its gamertag and
//! device-provider objects, the storage, package, networking, system and
//! analytics, game-UI, game-save, store, and game title/features/invites/
//! events classes, the display HDR, shell and capture classes, and the
//! accessibility/speech class. Implemented user slots alias the named
//! `XUser*` exports Xenora already registers; slots without such an export
//! answer `E_NOTIMPL` (error-complete) except the pure compare,
//! change-event registration and `XUserGetState` (signed-in for any handle,
//! as the reference model ignores the handle), which are answered locally.
//! The storage class answers its folder (the synthetic guest drive root),
//! space info (the synthetic offline quota, all free) and prompt-for-space
//! (granted at once); the package class reports the running package
//! installed (progress launchable+completed, chunk availability Ready,
//! chunk installation completing immediately); the networking class
//! answers offline (preferred UDP port, unreachable security service,
//! fixed connectivity hint); the display HDR class answers SDR-disabled;
//! the system class answers fixed offline identity strings and the
//! remaining classes answer only their slots with simple fixed offline
//! answers, the rest staying `E_NOTIMPL` stubs. Every other class is
//! refused with `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`, which is what the
//! measured compatible implementation answers, and no interface version,
//! platform identity, account or entitlement is invented beyond the
//! documented synthetic session values in this module.
//!
//! Nothing here is registered by default. A session opts in with
//! `--private-runtime-exports` next to `--gdk-runtime synthetic`.

use super::ServicesState;
use super::authored_dll_contract::EXPORTS;
use crate::cpu::ExitReason;
use crate::import_table::ImportName;
use crate::imports::{ImportRegistry, MethodGuard, ServiceHandler, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use crate::services::xuser::FEATURE_AVAILABLE;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

include!("constants.rs");
include!("state.rs");
include!("helpers.rs");
include!("lifecycle.rs");
include!("user.rs");
include!("async_support.rs");
include!("network.rs");
include!("speech.rs");
include!("package.rs");
include!("system.rs");
include!("gameui.rs");
include!("gamesave.rs");
include!("game_title.rs");
include!("registration.rs");
include!("bind_core.rs");
include!("bind_user.rs");
include!("bind_storage_package.rs");
include!("bind_network_display_speech.rs");
include!("bind_system_analytics.rs");
include!("bind_gameui.rs");
include!("bind_gamesave.rs");
include!("bind_store.rs");
include!("bind_game_classes.rs");
include!("bind_tail.rs");
include!("aliases.rs");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    const RETURN: u64 = 0x1234;

    include!("tests/harness.rs");
    include!("tests/init_and_query.rs");
    include!("tests/user_speech_system.rs");
    include!("tests/gameui.rs");
    include!("tests/gamesave.rs");
    include!("tests/remaining.rs");
}
