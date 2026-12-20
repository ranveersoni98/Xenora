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

const DLL: &str = "xgameruntime.dll";
/// Registration key for interface-slot services. It is never a loadable guest
/// module: no `LoadLibrary` or `GetProcAddress` path names it.
const SLOTS: &str = "xenora-gdk-interface-slots.dll";
/// Registration key for the user class's interface slots; same rule as `SLOTS`.
const USER_SLOTS: &str = "xenora-gdk-user-interface-slots.dll";

const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_HANDLE: u64 = 0x8007_0006;
const E_UNEXPECTED: u64 = 0x8000_FFFF;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_ABORT: u64 = 0x8000_4004;
const E_ILLEGAL_METHOD_CALL: u64 = 0x8000_000e;
/// `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`, the measured answer for a class
/// the compatible implementation does not provide.
const ERROR_NOT_SUPPORTED: u64 = 0x8007_0032;

/// Guest object layout: vtable pointer, reference count, serial. The reference
/// count is authoritative so the guest's own `AddRef`/`Release` calls and
/// Xenora's bookkeeping observe the same value.
const OBJECT_HEADER: usize = 16;
const OBJECT_LIMIT: usize = 64;
const MAX_MESSAGE: usize = 1024;
const MAX_REPORTS: usize = 64;
const THREADING_VTABLE_SLOTS: usize = 31;
const USER_VTABLE_SLOTS: usize = 35;
const STORAGE_VTABLE_SLOTS: usize = 9;
const PACKAGE_VTABLE_SLOTS: usize = 42;
const E_NOT_SUFFICIENT_BUFFER: u64 = 0x8007_007A;

/// Persistent-local-storage provider class and its interface ids (main and
/// the older v1 the guest may still ask for). Public GDK thunk-table facts.
const STORAGE_CLASS: [u8; 16] = [
    0xd4, 0xf4, 0xfa, 0xf4, 0x04, 0x2d, 0xce, 0x4f, 0xb3, 0xe0, 0x47, 0x4a, 0x71, 0x3a, 0x3e, 0x84,
];
const STORAGE_IID: [u8; 16] = [
    0x0c, 0xe1, 0xa4, 0x41, 0x7e, 0x5a, 0xd9, 0x41, 0x8c, 0x37, 0x37, 0xbd, 0xe6, 0x2a, 0x07, 0xd6,
];
const STORAGE_IID_V1: [u8; 16] = [
    0xdf, 0x11, 0x94, 0xd2, 0x94, 0x07, 0x53, 0x45, 0x8b, 0x27, 0x95, 0xfc, 0x02, 0xd0, 0xf7, 0x5d,
];

/// Package provider class and the interface current titles ask for.
const PACKAGE_CLASS: [u8; 16] = [
    0x16, 0x60, 0x40, 0xaf, 0x50, 0xe8, 0xa8, 0x4a, 0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e,
];
const PACKAGE_IID: [u8; 16] = [
    0x6e, 0x55, 0x9d, 0x0b, 0x70, 0xab, 0xf4, 0x43, 0xba, 0xa0, 0x99, 0x99, 0xac, 0x4c, 0xb0, 0x40,
];

/// Registration keys for the storage/package slot services; same rule as
/// `SLOTS`: internal only, never a loadable guest module.
const STORAGE_SLOTS: &str = "xenora-gdk-storage-interface-slots.dll";
const PACKAGE_SLOTS: &str = "xenora-gdk-package-interface-slots.dll";

/// Synthetic offline folder for persistent local storage and the package
/// mount: the root of Xenora's synthetic guest drive. Titles keep only the
/// drive name from this path and build their own subpaths under it.
const GUEST_DRIVE_ROOT: &str = "C:\\";
/// Offline persistent-local-storage quota cap reported to the guest. This
/// is Xenora's synthetic session model, not a console hardware figure.
const PLS_QUOTA_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Installed size reported for the running package: the title is running,
/// so it is by construction fully installed. Large constant, not a census.
const PACKAGE_INSTALLED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// The one synthetic installation-monitor handle this session hands out.
const MONITOR_TOKEN: u64 = 1;
/// Stable synthetic package identifier for the running session ("XENO" as
/// eight hex digits). Xenora has no package manifest title id; this value
/// is our own session identifier and round-trips consistently through this
/// surface only. It is not a real title id.
const SYNTHETIC_PACKAGE_IDENTIFIER: &str = "58454e4f";

/// Networking provider class and the interface current titles ask for.
/// Measured in the title's startup queries; the offline model below
/// follows the documented shapes (stack up, nothing reachable).
const NETWORKING_CLASS: [u8; 16] = [
    0x07, 0x69, 0xe5, 0x37, 0x10, 0x2f, 0xe8, 0x41, 0xb7, 0x2f, 0x36, 0xed, 0xb1, 0x85, 0x33, 0x1a,
];
const NETWORKING_IID: [u8; 16] = [
    0xb2, 0x46, 0x23, 0xbf, 0xaf, 0x39, 0x58, 0x46, 0xb5, 0xea, 0x44, 0x71, 0x3c, 0x7e, 0x83, 0xb3,
];
const NETWORKING_VTABLE_SLOTS: usize = 18;
/// `HRESULT_FROM_WIN32(ERROR_NETWORK_UNREACHABLE)`: what needs the service.
const NET_UNREACHABLE: u64 = 0x8007_04cf;
/// The documented default preferred local UDP multiplayer port.
const NET_UDP_PORT: u16 = 3074;

/// Display HDR provider class and its interface id (measured startup
/// query). Xenora presents SDR, so the HDR slot answers "disabled".
const DISPLAY_HDR_CLASS: [u8; 16] = [
    0x74, 0xfe, 0xf0, 0x03, 0xd9, 0xfd, 0x5c, 0x4e, 0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5,
];
const DISPLAY_HDR_IID: [u8; 16] = [
    0x70, 0x76, 0xf0, 0x35, 0x6e, 0x70, 0xfb, 0x4b, 0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3,
];
const DISPLAY_VTABLE_SLOTS: usize = 5;

/// Accessibility/speech provider class and its interface id (probe measured
/// in the 2026-12-13 title run; larp serves the same class). No voice is
/// installed in Xenora's model, so enumeration never calls back and streams
/// are silent.
const SPEECH_CLASS: [u8; 16] = [
    0x77, 0x19, 0x24, 0x3e, 0x37, 0x62, 0xe9, 0x41, 0x85, 0x59, 0x10, 0x2c, 0x2d, 0x99, 0x83, 0xf1,
];
const SPEECH_IID: [u8; 16] = [
    0x73, 0xb3, 0x22, 0xd7, 0x4d, 0x8c, 0x92, 0x46, 0x9e, 0x51, 0xd6, 0xad, 0x9b, 0x37, 0xaa, 0x7d,
];
const SPEECH_VTABLE_SLOTS: usize = 22;

/// Registration keys for the networking/display slot services; same rule
/// as `SLOTS`: internal only, never a loadable guest module.
const NETWORKING_SLOTS: &str = "xenora-gdk-networking-interface-slots.dll";
const DISPLAY_SLOTS: &str = "xenora-gdk-display-interface-slots.dll";
const SPEECH_SLOTS: &str = "xenora-gdk-speech-interface-slots.dll";

/// System identity provider class and its interface ids (main and the 2026
/// id current titles ask for; both call the same three getters), plus the
/// analytics provider whose interface id is itself. Fixed offline values,
/// as in the reference model.
const SYSTEM_CLASS: [u8; 16] = [
    0x1a, 0xbd, 0x49, 0xe3, 0x20, 0xfc, 0x40, 0x4e, 0xb9, 0x9c, 0x41, 0x78, 0xcc, 0x6b, 0x40, 0x9f,
];
const SYSTEM_IID: [u8; 16] = [
    0x09, 0x1f, 0xd7, 0x6f, 0x13, 0x75, 0xf0, 0x49, 0x89, 0xbc, 0xbf, 0xaf, 0x5d, 0xf6, 0xf8, 0x52,
];
const SYSTEM_IID_2026: [u8; 16] = [
    0x2e, 0xcf, 0x61, 0x18, 0x8b, 0xe1, 0x34, 0x48, 0xa9, 0xf5, 0xb4, 0xa4, 0xe6, 0xef, 0xb4, 0xcf,
];
const ANALYTICS_CLASS: [u8; 16] = [
    0x5d, 0x67, 0x84, 0xb8, 0x38, 0xb7, 0x9c, 0x4a, 0x81, 0x5d, 0x9a, 0x9a, 0x1e, 0x0c, 0x6c, 0x9b,
];
const SYSTEM_VTABLE_SLOTS: usize = 6;
const ANALYTICS_VTABLE_SLOTS: usize = 4;
/// Fixed offline identity strings (reference model; 38/6/44 characters).
const SYSTEM_CONSOLE_ID: &str = "00000000000000000000000000000000000001";
const SYSTEM_SANDBOX_ID: &str = "RETAIL";
const SYSTEM_DEVICE_ID: &str = "VkljdG9yeSBvZmZsaW5lIGRldmljZSBpZGVudGl0eSE=";

/// Game UI (system dialogs) provider class and the 2026 interface id.
const GAMEUI_CLASS: [u8; 16] = [
    0x49, 0x46, 0xcd, 0xdf, 0xf8, 0x4f, 0x43, 0x40, 0xba, 0x07, 0x35, 0xd6, 0x07, 0xdf, 0x98, 0xb0,
];
const GAMEUI_IID: [u8; 16] = [
    0xdf, 0x69, 0xf6, 0xea, 0x42, 0x55, 0x90, 0x45, 0x99, 0xa3, 0x8d, 0xc0, 0x61, 0xf8, 0x37, 0xcc,
];
const GAMEUI_VTABLE_SLOTS: usize = 20;
/// Picker entries are player XUIDs, which titles compare against
/// `XUserGetId`, not user handles. The picked XUID is derived from the
/// signed-in user through `xuser::synthetic_id` (the same derivation
/// `XUserGetId` uses) so the two agree for named profiles too, not
/// only for the legacy fixture user.
///
/// The picker's selectable/preselected lists are read from the guest, so
/// they are bounded: a title offering more players than this is refused
/// rather than truncated. Remembered picker outcomes are bounded too;
/// one entry is evicted when the bound is reached, and slots 12/13 look
/// the outcome up by the block slot 11 completed instead of re-deriving
/// a user.
const PICKER_MAX_PLAYERS: usize = 64;
const PICKER_MAX_RESULTS: usize = 16;

/// Game saves provider class (also asked for as its own interface id) and
/// the 2026 interface id.
const GAMESAVE_CLASS: [u8; 16] = [
    0x58, 0x3f, 0x4c, 0x70, 0x29, 0xe6, 0xc2, 0x4c, 0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2,
];
const GAMESAVE_IID_2026: [u8; 16] = [
    0xaf, 0xf3, 0xff, 0x1b, 0x4a, 0xf1, 0xa3, 0x40, 0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9,
];
const GAMESAVE_VTABLE_SLOTS: usize = 30;
/// Documented per-user game-save quota; an empty provider has it all free.
const GAMESAVE_QUOTA_BYTES: u64 = 256 << 20;
/// `E_GS_BLOB_NOT_FOUND` from `xgamesave.rs`: the read-result answer for a
/// blob the real store does not hold. The aliased named read produces it;
/// no private slot answers it directly.
#[cfg(test)]
const E_GS_BLOB_NOT_FOUND: u64 = 0x8083_0008;
/// Opaque game-save handles, written only by the fallback handlers that
/// run when no named `XGameSave*` export is registered. When the named
/// exports exist the slots alias them and real store handles flow
/// through instead (see `bind_gamesave_slots`).
const GAMESAVE_PROVIDER_HANDLE: u64 = 0x52_0001;
const GAMESAVE_CONTAINER_HANDLE: u64 = 0x52_0002;
const GAMESAVE_UPDATE_HANDLE: u64 = 0x52_0003;

/// Store provider class, the 2026 interface id, and the durables extension
/// of the same table.
const STORE_CLASS: [u8; 16] = [
    0xac, 0x12, 0xd1, 0x0d, 0x24, 0x7c, 0x8c, 0x44, 0xb9, 0x2b, 0x39, 0x60, 0xfb, 0x5b, 0xd3, 0x0c,
];
const STORE_IID_2026: [u8; 16] = [
    0x3c, 0x80, 0x9d, 0xb0, 0x14, 0x24, 0x05, 0x4a, 0x82, 0xc6, 0x66, 0xdf, 0xdc, 0x9e, 0x9a, 0x44,
];
const STORE_DURABLES_IID: [u8; 16] = [
    0xa5, 0xfe, 0x42, 0x2d, 0x1d, 0xe7, 0x76, 0x4b, 0x97, 0xcd, 0xc5, 0x0a, 0xfb, 0xb3, 0xae, 0x5d,
];
const STORE_VTABLE_SLOTS: usize = 76;
/// Opaque store-context handle; queries against it stay unmodelled stubs.
const STORE_CONTEXT_HANDLE: u64 = 0x53_0001;

/// Game title provider class and its interface id, plus the features,
/// invites and game-events providers (each its own interface id).
const GAME_TITLE_CLASS: [u8; 16] = [
    0x4e, 0x34, 0x3a, 0x97, 0xbf, 0x24, 0x0f, 0x4d, 0x84, 0x57, 0x56, 0xc5, 0x34, 0x89, 0x2b, 0x29,
];
const GAME_TITLE_IID: [u8; 16] = [
    0x42, 0xf1, 0x49, 0x25, 0x19, 0x64, 0x06, 0x4a, 0x97, 0xb5, 0x93, 0x1a, 0xab, 0x7c, 0x2f, 0x34,
];
const GAME_FEATURES_CLASS: [u8; 16] = [
    0x87, 0xfe, 0x36, 0x88, 0xb9, 0xed, 0xe3, 0x4f, 0x8d, 0xad, 0x05, 0xf0, 0xd2, 0xcd, 0x5b, 0x40,
];
const GAME_INVITES_CLASS: [u8; 16] = [
    0xe2, 0xaa, 0x51, 0x06, 0x12, 0x40, 0x77, 0x40, 0xbf, 0x84, 0x8b, 0x90, 0x97, 0x09, 0x0e, 0x2c,
];
const GAME_EVENTS_CLASS: [u8; 16] = [
    0xc7, 0xdc, 0xfb, 0xbb, 0xe7, 0xbf, 0x9b, 0x40, 0xa5, 0xca, 0xed, 0xf0, 0x54, 0x96, 0x0b, 0x4d,
];
const GAME_TITLE_VTABLE_SLOTS: usize = 5;
const GAME_FEATURES_VTABLE_SLOTS: usize = 4;
const GAME_INVITES_VTABLE_SLOTS: usize = 5;
const GAME_EVENTS_VTABLE_SLOTS: usize = 4;
/// The synthetic session identifier as a u32 (`SYNTHETIC_PACKAGE_IDENTIFIER`
/// above); Xenora has no manifest title id, so this is our own session
/// value, not a real title id.
const SYNTHETIC_TITLE_ID: u32 = 0x5845_4e4f;

/// Display shell provider (its own interface id: URI launch fails
/// not-supported, deferrals are opaque handles) and app-capture provider
/// class with the 2026 interface id (screenshots fail not-supported).
const DISPLAY_SHELL_CLASS: [u8; 16] = [
    0x74, 0x96, 0x33, 0x1b, 0x8d, 0x32, 0x83, 0x42, 0xa2, 0x00, 0x31, 0x71, 0xf1, 0x8d, 0x36, 0x39,
];
const DISPLAY_CAPTURE_CLASS: [u8; 16] = [
    0xe2, 0xae, 0xf1, 0xa4, 0xf1, 0x4b, 0x85, 0x44, 0xb0, 0x08, 0xa7, 0xc2, 0x6d, 0x52, 0xac, 0x27,
];
const DISPLAY_CAPTURE_IID_2026: [u8; 16] = [
    0xd7, 0x72, 0xe6, 0x22, 0xe3, 0xb4, 0x6c, 0x40, 0xbd, 0x50, 0x8f, 0x0d, 0x25, 0x23, 0x6f, 0x9e,
];
const DISPLAY_SHELL_VTABLE_SLOTS: usize = 6;
const DISPLAY_CAPTURE_VTABLE_SLOTS: usize = 6;
/// Opaque display-deferral handle (no host power request is modelled).
const DISPLAY_DEFERRAL_HANDLE: u64 = 0x54_0001;

/// The user provider's gamertag interface id (4-slot object) and its
/// device-provider class/interface (find-for-device, association-change
/// registration). Served under the user provider / device provider.
const USER_GAMERTAG_IID: [u8; 16] = [
    0xc0, 0xfa, 0xf4, 0xce, 0x76, 0x76, 0x94, 0x4a, 0xa1, 0x19, 0x4c, 0x43, 0xf9, 0xeb, 0x5b, 0x74,
];
const USER_DEVICE_CLASS: [u8; 16] = [
    0x97, 0x49, 0x82, 0x7d, 0xdc, 0x10, 0xab, 0x45, 0x86, 0xb7, 0x27, 0x37, 0x76, 0x7c, 0x0b, 0xf1,
];
const USER_DEVICE_IID: [u8; 16] = [
    0x56, 0xa9, 0xc6, 0x0c, 0xe1, 0xe7, 0xdf, 0x4f, 0x93, 0x41, 0x9d, 0x5d, 0xa6, 0x49, 0xeb, 0xc8,
];
const USER_GAMERTAG_VTABLE_SLOTS: usize = 4;
const USER_DEVICE_VTABLE_SLOTS: usize = 6;

/// Registration keys for the new classes' slot services; same rule as
/// `SLOTS`: internal only, never a loadable guest module.
const SYSTEM_SLOTS: &str = "xenora-gdk-system-interface-slots.dll";
const ANALYTICS_SLOTS: &str = "xenora-gdk-analytics-interface-slots.dll";
const GAMEUI_SLOTS: &str = "xenora-gdk-gameui-interface-slots.dll";
const GAMESAVE_SLOTS: &str = "xenora-gdk-gamesave-interface-slots.dll";
const STORE_SLOTS: &str = "xenora-gdk-store-interface-slots.dll";
const GAME_TITLE_SLOTS: &str = "xenora-gdk-game-title-interface-slots.dll";
const GAME_FEATURES_SLOTS: &str = "xenora-gdk-game-features-interface-slots.dll";
const GAME_INVITES_SLOTS: &str = "xenora-gdk-game-invites-interface-slots.dll";
const GAME_EVENTS_SLOTS: &str = "xenora-gdk-game-events-interface-slots.dll";
const DISPLAY_SHELL_SLOTS: &str = "xenora-gdk-display-shell-interface-slots.dll";
const DISPLAY_CAPTURE_SLOTS: &str = "xenora-gdk-display-capture-interface-slots.dll";
const USER_GAMERTAG_SLOTS: &str = "xenora-gdk-user-gamertag-interface-slots.dll";
const USER_DEVICE_SLOTS: &str = "xenora-gdk-user-device-interface-slots.dll";

/// The user provider's class id and its main interface id. The thunks pass
/// the class id as the interface id too (as with `XThreadingImpl`); the main
/// interface id is the one current titles ask for alongside it. Both
/// references (xcl-mac, larp) serve the same class and slot layout; the
/// identities are facts from the public GDK thunk table, not copied code.
const USER_CLASS: [u8; 16] = [
    0x77, 0xd1, 0xac, 0x01, 0xf9, 0x91, 0x63, 0x47, 0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0,
];
const USER_IID: [u8; 16] = [
    0x48, 0xf9, 0x9b, 0xeb, 0xdc, 0x18, 0x82, 0x4d, 0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0,
];

/// `XThreadingImpl`'s class id and `IXThreadingImpl`'s interface id. The two
/// are the same 16 bytes; the class id is what the thunks pass to
/// `QueryApiImpl`. Windows GUID layout: `Data1`/`Data2`/`Data3` little-endian,
/// then eight literal bytes.
const THREADING_CLASS: [u8; 16] = [
    0xcb, 0x7d, 0x3b, 0x07, 0xcf, 0x1f, 0x30, 0x40, 0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28,
];
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];

/// `IXThreadingImpl`'s slots after `IUnknown`, in declaration order.
const THREADING_SLOTS: [&str; 28] = [
    "XAsyncGetStatus",
    "XAsyncGetResultSize",
    "XAsyncCancel",
    "XAsyncRun",
    "XAsyncBegin",
    "XAsyncBeginAlloc",
    "XAsyncSchedule",
    "XAsyncComplete",
    "XAsyncGetResult",
    "XTaskQueueCreate",
    "XTaskQueueCreateComposite",
    "XTaskQueueGetPort",
    "XTaskQueueDuplicateHandle",
    "XTaskQueueDispatch",
    "XTaskQueueCloseHandle",
    "XTaskQueueSubmitCallback",
    "XTaskQueueSubmitDelayedCallback",
    "XTaskQueueRegisterWaiter",
    "XTaskQueueUnregisterWaiter",
    "XTaskQueueTerminate",
    "XTaskQueueRegisterMonitor",
    "XTaskQueueUnregisterMonitor",
    "XTaskQueueGetCurrentProcessTaskQueue",
    "XTaskQueueSetCurrentProcessTaskQueue",
    "XThreadSetTimeSensitive",
    "XTaskQueueIsEmpty",
    "XThreadAssertNotTimeSensitive",
    "XThreadIsTimeSensitive",
];

/// Slots forwarded to the named export of the same name, with the number of
/// arguments that export consumes after `this`. The count comes from the
/// handler Xenora already registers, so the slot and the export agree.
const ALIAS_ARITY: [(&str, u8); 27] = [
    ("XAsyncGetStatus", 2),
    ("XAsyncGetResultSize", 2),
    ("XAsyncCancel", 1),
    ("XAsyncRun", 2),
    ("XAsyncBegin", 5),
    ("XAsyncSchedule", 2),
    ("XAsyncComplete", 3),
    ("XAsyncGetResult", 5),
    ("XTaskQueueCreate", 3),
    ("XTaskQueueCreateComposite", 3),
    ("XTaskQueueGetPort", 3),
    ("XTaskQueueDuplicateHandle", 2),
    ("XTaskQueueDispatch", 3),
    ("XTaskQueueCloseHandle", 1),
    ("XTaskQueueSubmitCallback", 4),
    ("XTaskQueueSubmitDelayedCallback", 5),
    ("XTaskQueueRegisterWaiter", 6),
    ("XTaskQueueUnregisterWaiter", 2),
    ("XTaskQueueTerminate", 4),
    ("XTaskQueueRegisterMonitor", 4),
    ("XTaskQueueUnregisterMonitor", 2),
    ("XTaskQueueGetCurrentProcessTaskQueue", 1),
    ("XTaskQueueSetCurrentProcessTaskQueue", 1),
    ("XThreadSetTimeSensitive", 1),
    ("XTaskQueueIsEmpty", 2),
    ("XThreadAssertNotTimeSensitive", 0),
    ("XThreadIsTimeSensitive", 0),
];

/// The user class's slots (after `QueryInterface`/`AddRef`/`Release`) that
/// alias a same-named export, with the arguments that export consumes after
/// `this`. Slot order is the public GDK thunk table's; a slot whose export
/// is absent at bind time falls back to a local handler instead.
const USER_SLOTS_NAMES: [&str; 32] = [
    "XUserDuplicateHandle",
    "XUserCloseHandle",
    "XUserCompare",
    "XUserGetMaxUsers",
    "XUserAddAsync",
    "XUserAddResult",
    "XUserGetLocalId",
    "XUserFindUserByLocalId",
    "XUserGetId",
    "XUserFindUserById",
    "XUserGetIsGuest",
    "XUserGetState",
    "XUserGetGamertag",
    "XUserGetGamerPictureAsync",
    "XUserGetGamerPictureResultSize",
    "XUserGetGamerPictureResult",
    "XUserGetAgeGroup",
    "XUserCheckPrivilege",
    "XUserResolvePrivilegeAsync",
    "XUserResolvePrivilegeResult",
    "XUserGetTokenAndSignatureAsync",
    "XUserGetTokenAndSignatureResultSize",
    "XUserGetTokenAndSignatureResult",
    "XUserGetTokenAndSignatureUtf16Async",
    "XUserGetTokenAndSignatureUtf16ResultSize",
    "XUserGetTokenAndSignatureUtf16Result",
    "XUserResolveIssueWithUiAsync",
    "XUserResolveIssueWithUiResult",
    "XUserResolveIssueWithUiUtf16Async",
    "XUserResolveIssueWithUiUtf16Result",
    "XUserRegisterForChangeEvent",
    "XUserUnregisterForChangeEvent",
];

/// User slots with a same-named export Xenora registers today. The remaining
/// slots alias only if a later session registration provides the export;
/// otherwise they use the local fallbacks in `bind_user_slots`.
const USER_ALIASES: [(&str, u8); 7] = [
    ("XUserDuplicateHandle", 2),
    ("XUserCloseHandle", 1),
    ("XUserAddAsync", 2),
    ("XUserAddResult", 2),
    ("XUserGetLocalId", 2),
    ("XUserGetId", 2),
    ("XUserGetGamertag", 5),
];

/// User slots that alias a same-named export only when a session registration
/// provides one (their state belongs to the user services); absent the
/// export they are error-complete stubs.
const USER_OPTIONAL_ALIASES: [(&str, u8); 19] = [
    ("XUserGetMaxUsers", 1),
    ("XUserFindUserByLocalId", 2),
    ("XUserFindUserById", 2),
    ("XUserGetIsGuest", 2),
    ("XUserGetState", 2),
    ("XUserGetAgeGroup", 2),
    ("XUserCheckPrivilege", 5),
    // Slots 0xA8/0xB0 are the plain resolve-privilege pair (larp-hle
    // vtable order); the WithUi named exports keep the same completion
    // shape but are not the vtable slots at these offsets.
    ("XUserResolvePrivilegeAsync", 4),
    ("XUserResolvePrivilegeResult", 1),
    // Offline token answers: the named exports complete the block with
    // the token failure (0x89245111) instead of a placeholder token, so
    // the slots share that failure rather than the generic stub.
    ("XUserGetTokenAndSignatureAsync", 9),
    ("XUserGetTokenAndSignatureResultSize", 2),
    ("XUserGetTokenAndSignatureResult", 5),
    ("XUserGetTokenAndSignatureUtf16Async", 9),
    ("XUserGetTokenAndSignatureUtf16ResultSize", 2),
    ("XUserGetTokenAndSignatureUtf16Result", 5),
    // Resolve-issue-with-UI slots: named exports complete at once;
    // block is the third argument (r8) once `this` is dropped
    // ((user, url, block) per MS Learn — U3a verification).
    ("XUserResolveIssueWithUiAsync", 3),
    ("XUserResolveIssueWithUiResult", 1),
    ("XUserResolveIssueWithUiUtf16Async", 3),
    ("XUserResolveIssueWithUiUtf16Result", 1),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InitRequest {
    generation: u8,
    // Keep both halves: mode 2 carries additional version words.
    gdk: u64,
    services: u64,
    mode: Option<u8>,
    options: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ErrorRecord {
    status: u32,
    message: Vec<u8>,
}

#[derive(Default)]
struct VtableState {
    vtable: Vec<u64>,
    address: Option<u64>,
}

/// The interface classes `QueryApiImpl` serves in this module.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterfaceClass {
    Threading,
    User,
    Storage,
    Package,
    Networking,
    Display,
    Speech,
    System,
    Analytics,
    GameUi,
    GameSave,
    Store,
    GameTitle,
    GameFeatures,
    GameInvites,
    GameEvents,
    DisplayShell,
    DisplayCapture,
    UserGamertag,
    UserDevice,
}

#[derive(Default)]
struct Inner {
    refs: u32,
    request: Option<InitRequest>,
    objects: BTreeSet<u64>,
    user_objects: BTreeSet<u64>,
    storage_objects: BTreeSet<u64>,
    package_objects: BTreeSet<u64>,
    networking_objects: BTreeSet<u64>,
    display_objects: BTreeSet<u64>,
    speech_objects: BTreeSet<u64>,
    system_objects: BTreeSet<u64>,
    analytics_objects: BTreeSet<u64>,
    gameui_objects: BTreeSet<u64>,
    gamesave_objects: BTreeSet<u64>,
    store_objects: BTreeSet<u64>,
    game_title_objects: BTreeSet<u64>,
    game_features_objects: BTreeSet<u64>,
    game_invites_objects: BTreeSet<u64>,
    game_events_objects: BTreeSet<u64>,
    display_shell_objects: BTreeSet<u64>,
    display_capture_objects: BTreeSet<u64>,
    user_gamertag_objects: BTreeSet<u64>,
    user_device_objects: BTreeSet<u64>,
    heap: Option<u64>,
    next_serial: u32,
    threading: VtableState,
    user: VtableState,
    storage: VtableState,
    package: VtableState,
    networking: VtableState,
    display: VtableState,
    speech: VtableState,
    system: VtableState,
    analytics: VtableState,
    gameui: VtableState,
    gamesave: VtableState,
    store: VtableState,
    game_title: VtableState,
    game_features: VtableState,
    game_invites: VtableState,
    game_events: VtableState,
    display_shell: VtableState,
    display_capture: VtableState,
    user_gamertag: VtableState,
    user_device: VtableState,
    reports: VecDeque<ErrorRecord>,
    // Weak so an async slot helper can reach the live services state
    // without a strong cycle back into this provider.
    state: std::sync::Weak<ServicesState>,
    next_token: u64,
    /// Outcome of each completed player-picker async, keyed by its block:
    /// `Some(xuid)` is the one synthetic selection, `None` means nothing
    /// was selected. Written at slot 11 before the block completes and
    /// read by slots 12/13, so all three answer for the same request.
    /// Bounded by `PICKER_MAX_RESULTS`; one entry is evicted at the bound.
    picker_results: BTreeMap<u64, Option<u64>>,
    /// Occurrence counts per distinct rejected initialization argument set,
    /// so the rejection trace can be sampled instead of repeating on every
    /// retry. See `init_rejection_sampled`.
    init_rejections: BTreeMap<InitRejectionKey, u64>,
    /// Occurrence counts per distinct rejected `QueryApiImpl` probe
    /// `(class, iid, outcome tag)`, so the probe trace is sampled once per
    /// exact pair instead of repeating on every retry.
    query_probes: BTreeMap<([u8; 16], [u8; 16], u8), u64>,
}

/// Identity of one rejected initialization attempt for trace sampling:
/// `(generation, gdk, services, flags, options pointer, hresult, options
/// words)`. The options words are the readable payload projection, so a
/// different payload behind the same pointer is a different rejection.
type InitRejectionKey = (
    u8,
    u64,
    u64,
    u64,
    u64,
    u64,
    Option<u32>,
    Option<u32>,
    Option<u64>,
);

impl Inner {
    fn heap(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(heap) = self.heap.filter(|heap| memory.has_heap(*heap)) {
            return Some(heap);
        }
        let heap = memory.create_private_heap(0)?;
        self.heap = Some(heap);
        Some(heap)
    }

    /// Count one rejected initialization attempt and return its occurrence
    /// number for this exact argument set (1 for the first).
    fn record_init_rejection(&mut self, key: InitRejectionKey) -> u64 {
        let occurrence = self.init_rejections.entry(key).or_insert(0);
        *occurrence += 1;
        *occurrence
    }

    /// Count one rejected `QueryApiImpl` probe and return its occurrence
    /// number for this exact `(class, iid, outcome tag)` (1 for the first).
    fn record_query_probe(&mut self, class: [u8; 16], iid: [u8; 16], outcome: u8) -> u64 {
        let occurrence = self.query_probes.entry((class, iid, outcome)).or_insert(0);
        *occurrence += 1;
        *occurrence
    }

    /// Allocate one interface object of the requested class. `None` means the
    /// object table is full or that class's vtable has not been bound yet;
    /// the caller answers with a refusal.
    fn allocate(
        &mut self,
        memory: &mut GuestMemory,
        class: InterfaceClass,
    ) -> Result<Option<u64>, ExitReason> {
        let live = match class {
            InterfaceClass::Threading => self.objects.len(),
            InterfaceClass::User => self.user_objects.len(),
            InterfaceClass::Storage => self.storage_objects.len(),
            InterfaceClass::Package => self.package_objects.len(),
            InterfaceClass::Networking => self.networking_objects.len(),
            InterfaceClass::Display => self.display_objects.len(),
            InterfaceClass::Speech => self.speech_objects.len(),
            InterfaceClass::System => self.system_objects.len(),
            InterfaceClass::Analytics => self.analytics_objects.len(),
            InterfaceClass::GameUi => self.gameui_objects.len(),
            InterfaceClass::GameSave => self.gamesave_objects.len(),
            InterfaceClass::Store => self.store_objects.len(),
            InterfaceClass::GameTitle => self.game_title_objects.len(),
            InterfaceClass::GameFeatures => self.game_features_objects.len(),
            InterfaceClass::GameInvites => self.game_invites_objects.len(),
            InterfaceClass::GameEvents => self.game_events_objects.len(),
            InterfaceClass::DisplayShell => self.display_shell_objects.len(),
            InterfaceClass::DisplayCapture => self.display_capture_objects.len(),
            InterfaceClass::UserGamertag => self.user_gamertag_objects.len(),
            InterfaceClass::UserDevice => self.user_device_objects.len(),
        };
        let bound = match class {
            InterfaceClass::Threading => self.threading.vtable.len() == THREADING_VTABLE_SLOTS,
            InterfaceClass::User => self.user.vtable.len() == USER_VTABLE_SLOTS,
            InterfaceClass::Storage => self.storage.vtable.len() == STORAGE_VTABLE_SLOTS,
            InterfaceClass::Package => self.package.vtable.len() == PACKAGE_VTABLE_SLOTS,
            InterfaceClass::Networking => self.networking.vtable.len() == NETWORKING_VTABLE_SLOTS,
            InterfaceClass::Display => self.display.vtable.len() == DISPLAY_VTABLE_SLOTS,
            InterfaceClass::Speech => self.speech.vtable.len() == SPEECH_VTABLE_SLOTS,
            InterfaceClass::System => self.system.vtable.len() == SYSTEM_VTABLE_SLOTS,
            InterfaceClass::Analytics => self.analytics.vtable.len() == ANALYTICS_VTABLE_SLOTS,
            InterfaceClass::GameUi => self.gameui.vtable.len() == GAMEUI_VTABLE_SLOTS,
            InterfaceClass::GameSave => self.gamesave.vtable.len() == GAMESAVE_VTABLE_SLOTS,
            InterfaceClass::Store => self.store.vtable.len() == STORE_VTABLE_SLOTS,
            InterfaceClass::GameTitle => self.game_title.vtable.len() == GAME_TITLE_VTABLE_SLOTS,
            InterfaceClass::GameFeatures => {
                self.game_features.vtable.len() == GAME_FEATURES_VTABLE_SLOTS
            }
            InterfaceClass::GameInvites => {
                self.game_invites.vtable.len() == GAME_INVITES_VTABLE_SLOTS
            }
            InterfaceClass::GameEvents => self.game_events.vtable.len() == GAME_EVENTS_VTABLE_SLOTS,
            InterfaceClass::DisplayShell => {
                self.display_shell.vtable.len() == DISPLAY_SHELL_VTABLE_SLOTS
            }
            InterfaceClass::DisplayCapture => {
                self.display_capture.vtable.len() == DISPLAY_CAPTURE_VTABLE_SLOTS
            }
            InterfaceClass::UserGamertag => {
                self.user_gamertag.vtable.len() == USER_GAMERTAG_VTABLE_SLOTS
            }
            InterfaceClass::UserDevice => self.user_device.vtable.len() == USER_DEVICE_VTABLE_SLOTS,
        };
        if live >= OBJECT_LIMIT || !bound {
            return Ok(None);
        }
        let Some(heap) = self.heap(memory) else {
            return Ok(None);
        };
        let state = match class {
            InterfaceClass::Threading => &mut self.threading,
            InterfaceClass::User => &mut self.user,
            InterfaceClass::Storage => &mut self.storage,
            InterfaceClass::Package => &mut self.package,
            InterfaceClass::Networking => &mut self.networking,
            InterfaceClass::Display => &mut self.display,
            InterfaceClass::Speech => &mut self.speech,
            InterfaceClass::System => &mut self.system,
            InterfaceClass::Analytics => &mut self.analytics,
            InterfaceClass::GameUi => &mut self.gameui,
            InterfaceClass::GameSave => &mut self.gamesave,
            InterfaceClass::Store => &mut self.store,
            InterfaceClass::GameTitle => &mut self.game_title,
            InterfaceClass::GameFeatures => &mut self.game_features,
            InterfaceClass::GameInvites => &mut self.game_invites,
            InterfaceClass::GameEvents => &mut self.game_events,
            InterfaceClass::DisplayShell => &mut self.display_shell,
            InterfaceClass::DisplayCapture => &mut self.display_capture,
            InterfaceClass::UserGamertag => &mut self.user_gamertag,
            InterfaceClass::UserDevice => &mut self.user_device,
        };
        if state.address.is_none() {
            let size = state.vtable.len() * 8;
            // A heap-map failure is a refusal (`None` above), not a guest
            // trap: the reference objects are static and never fail here.
            let Ok(address) = memory.map_heap_allocation(heap, size) else {
                return Ok(None);
            };
            let mut data = Vec::with_capacity(size);
            for method in &state.vtable {
                data.extend_from_slice(&method.to_le_bytes());
            }
            if let Err(error) = memory.write_bytes(address, &data) {
                memory.release_heap_allocation(heap, address);
                return Err(ExitReason::MemoryFault(error));
            }
            state.address = Some(address);
        }
        let Some(vtable) = state.address else {
            return Ok(None);
        };
        let Ok(address) = memory.map_heap_allocation(heap, OBJECT_HEADER) else {
            return Ok(None);
        };
        let mut data = vec![0_u8; OBJECT_HEADER];
        data[..8].copy_from_slice(&vtable.to_le_bytes());
        data[8..12].copy_from_slice(&1_u32.to_le_bytes());
        data[12..16].copy_from_slice(&self.next_serial.to_le_bytes());
        if let Err(error) = memory.write_bytes(address, &data) {
            memory.release_heap_allocation(heap, address);
            return Err(ExitReason::MemoryFault(error));
        }
        self.next_serial = self.next_serial.wrapping_add(1);
        match class {
            InterfaceClass::Threading => {
                self.objects.insert(address);
            }
            InterfaceClass::User => {
                self.user_objects.insert(address);
            }
            InterfaceClass::Storage => {
                self.storage_objects.insert(address);
            }
            InterfaceClass::Package => {
                self.package_objects.insert(address);
            }
            InterfaceClass::Networking => {
                self.networking_objects.insert(address);
            }
            InterfaceClass::Display => {
                self.display_objects.insert(address);
            }
            InterfaceClass::Speech => {
                self.speech_objects.insert(address);
            }
            InterfaceClass::System => {
                self.system_objects.insert(address);
            }
            InterfaceClass::Analytics => {
                self.analytics_objects.insert(address);
            }
            InterfaceClass::GameUi => {
                self.gameui_objects.insert(address);
            }
            InterfaceClass::GameSave => {
                self.gamesave_objects.insert(address);
            }
            InterfaceClass::Store => {
                self.store_objects.insert(address);
            }
            InterfaceClass::GameTitle => {
                self.game_title_objects.insert(address);
            }
            InterfaceClass::GameFeatures => {
                self.game_features_objects.insert(address);
            }
            InterfaceClass::GameInvites => {
                self.game_invites_objects.insert(address);
            }
            InterfaceClass::GameEvents => {
                self.game_events_objects.insert(address);
            }
            InterfaceClass::DisplayShell => {
                self.display_shell_objects.insert(address);
            }
            InterfaceClass::DisplayCapture => {
                self.display_capture_objects.insert(address);
            }
            InterfaceClass::UserGamertag => {
                self.user_gamertag_objects.insert(address);
            }
            InterfaceClass::UserDevice => {
                self.user_device_objects.insert(address);
            }
        }
        Ok(Some(address))
    }
}

/// One session's private runtime export surface.
pub struct PrivateRuntimeApi {
    inner: Arc<Mutex<Inner>>,
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn trace(message: impl std::fmt::Display) {
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[runtime-private] {message}");
    }
}

/// Per-call logging for the user-device slots 3/4/5 and the game-UI
/// player-picker slots 11-13, gated by `XENORA_XUSERDEV_LOG=1`.
///
/// The name deliberately avoids the `*_TRACE*` shape: the wr* watch
/// scripts unset every `*_TRACE*` variable before launching the guest,
/// which silently disabled earlier trace gates (the Bink audit could
/// not tell whether picker slot 4 was ever exercised in wr104 because
/// no per-slot line survived to the log); `_LOG` survives that strip.
/// The gate latches in an atomic on first use, so with the variable
/// unset each site costs one atomic load and changes no behaviour:
/// formatting and the only guest-memory reads (reading back a
/// handle/token the call itself just wrote) happen solely after the
/// gate and the line cap admit the line, and an unreadable readback
/// is reported as text instead of faulting the call. Entry and exit
/// lines claim separately against a per-process cap of
/// `XUSERDEV_LOG_MAX_LINES`; pointer arguments print as hex values.
const XUSERDEV_LOG_MAX_LINES: usize = 512;
/// 0 = unresolved, 1 = off, 2 = on.
static XUSERDEV_LOG_STATE: AtomicU8 = AtomicU8::new(0);
static XUSERDEV_LOG_LINES: AtomicUsize = AtomicUsize::new(0);

fn xuserdev_log_value(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

fn xuserdev_log_enabled() -> bool {
    match XUSERDEV_LOG_STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let enabled = xuserdev_log_value(std::env::var_os("XENORA_XUSERDEV_LOG").as_deref());
            XUSERDEV_LOG_STATE.store(u8::from(enabled) + 1, Ordering::Relaxed);
            enabled
        }
    }
}

/// Claim one log line: the gate is open and the cap is not reached.
fn xuserdev_claim_line() -> bool {
    xuserdev_log_enabled()
        && XUSERDEV_LOG_LINES.fetch_add(1, Ordering::Relaxed) < XUSERDEV_LOG_MAX_LINES
}

fn xuserdev_emit(line: String) {
    eprintln!("{line}");
}

/// Bind-time discriminator for user-device slots 3-5 and game-UI slots
/// 11-13: one line per slot naming the serving path chosen at bind
/// (`local`, `aliased`, `alias-unlogged`, or `fallback`). Binding runs
/// unconditionally before guest execution on the synthetic-runtime
/// path, so on a gated run these lines prove the gate variable was
/// alive in the guest process and which path each slot took; their
/// presence with no following `phase=entry` line then isolates a
/// guest that never called the slot (as opposed to a dead gate or a
/// fallback whose callback never runs).
fn xuserdev_bind_line(class: &str, slot: u8, op: &str, path: &str) {
    if xuserdev_claim_line() {
        xuserdev_emit(format!(
            "[xuserdev] phase=bind class={class} slot={slot} op={op} path={path}"
        ));
    }
}

fn xuserdev_rc(result: &Result<u64, ExitReason>) -> String {
    match result {
        Ok(rc) => format!("{rc:#x}"),
        Err(reason) => format!("fault:{reason:?}"),
    }
}

fn xuserdev_opt_ptr(value: Option<u64>) -> String {
    value.map_or_else(|| "unreadable".to_owned(), |value| format!("{value:#x}"))
}

/// The token a register call just wrote through its out-pointer:
/// reported only on the `S_OK` answer the named handler returns after
/// storing the registration (`xuser::XUsers` registry membership
/// itself is not observable from this module).
fn xuserdev_written_token(
    memory: &GuestMemory,
    token_out: Option<u64>,
    result: &Result<u64, ExitReason>,
) -> String {
    if !matches!(result, Ok(0)) {
        return "none".to_owned();
    }
    match token_out {
        Some(0) | None => "none".to_owned(),
        Some(at) => memory
            .read_u64(at)
            .map_or_else(|_| "unreadable".to_owned(), |token| format!("{token:#x}")),
    }
}

/// Drop `this` exactly as dispatch's method shift does for an aliased
/// slot (`imports::method_arguments`, which is not exported): register
/// arguments shift left, the first stack argument is read into r9 only
/// when the handler takes a fifth argument (arity 4), other r9 values
/// are cleared, and rsp advances one slot.
fn xuserdev_shifted(
    args: &Win64Args,
    memory: &GuestMemory,
    arity: u8,
) -> Result<Win64Args, ExitReason> {
    let r9 = if arity >= 4 {
        args.get(4, memory).map_err(fault)?
    } else {
        0
    };
    Ok(Win64Args {
        rcx: args.rdx,
        rdx: args.r8,
        r8: args.r9,
        r9,
        rsp: args
            .rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
    })
}

/// Register user-device slot 4 or 5 as a logging wrapper around the
/// named association handler, in place of `register_method_alias`:
/// the alias shares the handler closure directly, leaving no host code
/// of ours on the call to log the entry arguments or the issued token.
/// The wrapper preserves the alias contract exactly — the same
/// owned-object guard (`E_INVALIDARG` for a foreign object, before any
/// stack read, as dispatch checks the guard before shifting), the
/// same `xuserdev_shifted` argument shift, then the shared handler —
/// so the only observable difference is the gated log lines. Callers
/// keep the true alias for handlers dispatch treats specially
/// (context/data services), which these two plain handlers are not.
fn register_xuserdev_aliased_slot(
    registry: &mut ImportRegistry,
    name: &str,
    status: ServiceStatus,
    handler: ServiceHandler,
    shared: Arc<Mutex<Inner>>,
    slot: u8,
    arity: u8,
) {
    registry.register_with_status(USER_DEVICE_SLOTS, name, status, move |args, cpu, memory| {
        let entry = xuserdev_claim_line();
        let token_out = if entry && slot == 4 {
            args.get(4, memory).ok()
        } else {
            None
        };
        if entry {
            if slot == 4 {
                xuserdev_emit(format!(
                    "[xuserdev] phase=entry class=user-device slot=4 op=register path=aliased \
                         this={:#x} queue={:#x} context={:#x} callback={:#x} token_out={}",
                    args.rcx,
                    args.rdx,
                    args.r8,
                    args.r9,
                    xuserdev_opt_ptr(token_out)
                ));
            } else {
                xuserdev_emit(format!(
                    "[xuserdev] phase=entry class=user-device slot=5 op=unregister path=aliased \
                         this={:#x} token={:#x}",
                    args.rcx, args.rdx
                ));
            }
        }
        if !owned(&shared, args.rcx) {
            if xuserdev_claim_line() {
                xuserdev_emit(format!(
                    "[xuserdev] phase=exit class=user-device slot={slot} \
                         op={} path=aliased rc={E_INVALIDARG:#x} guard=rejected-object",
                    if slot == 4 { "register" } else { "unregister" }
                ));
            }
            return Ok(E_INVALIDARG);
        }
        let shifted = match xuserdev_shifted(args, memory, arity) {
            Ok(shifted) => shifted,
            Err(reason) => {
                if xuserdev_claim_line() {
                    xuserdev_emit(format!(
                        "[xuserdev] phase=exit class=user-device slot={slot} \
                             op={} path=aliased rc=fault:{reason:?}",
                        if slot == 4 { "register" } else { "unregister" }
                    ));
                }
                return Err(reason);
            }
        };
        let result = handler(&shifted, cpu, memory);
        if xuserdev_claim_line() {
            if slot == 4 {
                xuserdev_emit(format!(
                    "[xuserdev] phase=exit class=user-device slot=4 op=register path=aliased \
                         rc={} token={}",
                    xuserdev_rc(&result),
                    xuserdev_written_token(memory, token_out, &result)
                ));
            } else {
                xuserdev_emit(format!(
                    "[xuserdev] phase=exit class=user-device slot=5 op=unregister path=aliased \
                         rc={}",
                    xuserdev_rc(&result)
                ));
            }
        }
        result
    });
}

/// Whether an initialization rejection with this occurrence number (for one
/// exact argument set) earns a trace line: the first occurrence, then every
/// 1024th repeat, so a retry loop cannot flood the module trace.
fn init_rejection_sampled(occurrence: u64) -> bool {
    occurrence == 1 || occurrence % 1024 == 0
}

/// Two-digit hex byte list for a GUID, e.g. `[cb, 7d, 3b, 07, ...]`. This is
/// the searchable form the module trace has always used for class and
/// interface identities; keep it stable so captured runs stay greppable by
/// exact byte content.
fn format_guid_bytes(guid: &[u8; 16]) -> String {
    format!("{guid:02x?}")
}

/// Count one rejected `QueryApiImpl` probe and return its occurrence number
/// when this occurrence earns a trace line (the first for the exact pair,
/// then every 1024th, via the shared `init_rejection_sampled` predicate);
/// `None` when tracing is off or this repeat is sampled out.
fn query_probe_occurrence(
    inner: &Arc<Mutex<Inner>>,
    class: &[u8; 16],
    iid: &[u8; 16],
    outcome: u8,
) -> Option<u64> {
    if std::env::var_os("XENORA_MODULE_TRACE").is_none() {
        return None;
    }
    let occurrence = inner
        .lock()
        .expect("private runtime state")
        .record_query_probe(*class, *iid, outcome);
    init_rejection_sampled(occurrence).then_some(occurrence)
}

/// The readable projection of an Ex2 options payload: two u32 words at
/// offsets 0 and 4 and one u64 at offset 8. A word that cannot be read
/// (unmapped or overflowing address) is `None`, never substituted.
fn ex2_options_words(memory: &GuestMemory, at: u64) -> (Option<u32>, Option<u32>, Option<u64>) {
    (
        memory.read_u32(at).ok(),
        at.checked_add(4).and_then(|p| memory.read_u32(p).ok()),
        at.checked_add(8).and_then(|p| memory.read_u64(p).ok()),
    )
}

/// The one documented non-null Ex2 options shape: the default payload the
/// authored contract admits (`authored_dll_contract::request` reads exactly
/// these words: `1`, `0`, `0`). Anything else requests behaviour this
/// synthetic provider does not model and must not be silently ignored.
fn is_default_ex2_options(words: (Option<u32>, Option<u32>, Option<u64>)) -> bool {
    words == (Some(1), Some(0), Some(0))
}

fn format_options_words(words: (Option<u32>, Option<u32>, Option<u64>)) -> String {
    fn word(value: Option<u64>) -> String {
        value.map_or_else(|| "unreadable".to_owned(), |value| format!("{value:#x}"))
    }
    format!(
        "{},{},{}",
        word(words.0.map(u64::from)),
        word(words.1.map(u64::from)),
        word(words.2)
    )
}

fn read_guid(memory: &GuestMemory, at: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory.read_bytes(at, &mut guid).map_err(fault)?;
    Ok(guid)
}

fn reference_count(memory: &GuestMemory, object: u64) -> Result<u32, ExitReason> {
    memory.read_u32(object + 8).map_err(fault)
}

fn write_reference_count(
    memory: &mut GuestMemory,
    object: u64,
    refs: u32,
) -> Result<(), ExitReason> {
    memory.write_u32(object + 8, refs).map_err(fault)
}

fn owned(inner: &Arc<Mutex<Inner>>, object: u64) -> bool {
    class_of(inner, object).is_some()
}

/// Which served class an object belongs to, if this module allocated it.
fn class_of(inner: &Arc<Mutex<Inner>>, object: u64) -> Option<InterfaceClass> {
    let inner = inner.lock().expect("private runtime objects");
    if inner.objects.contains(&object) {
        Some(InterfaceClass::Threading)
    } else if inner.user_objects.contains(&object) {
        Some(InterfaceClass::User)
    } else if inner.storage_objects.contains(&object) {
        Some(InterfaceClass::Storage)
    } else if inner.package_objects.contains(&object) {
        Some(InterfaceClass::Package)
    } else if inner.networking_objects.contains(&object) {
        Some(InterfaceClass::Networking)
    } else if inner.display_objects.contains(&object) {
        Some(InterfaceClass::Display)
    } else if inner.speech_objects.contains(&object) {
        Some(InterfaceClass::Speech)
    } else if inner.system_objects.contains(&object) {
        Some(InterfaceClass::System)
    } else if inner.analytics_objects.contains(&object) {
        Some(InterfaceClass::Analytics)
    } else if inner.gameui_objects.contains(&object) {
        Some(InterfaceClass::GameUi)
    } else if inner.gamesave_objects.contains(&object) {
        Some(InterfaceClass::GameSave)
    } else if inner.store_objects.contains(&object) {
        Some(InterfaceClass::Store)
    } else if inner.game_title_objects.contains(&object) {
        Some(InterfaceClass::GameTitle)
    } else if inner.game_features_objects.contains(&object) {
        Some(InterfaceClass::GameFeatures)
    } else if inner.game_invites_objects.contains(&object) {
        Some(InterfaceClass::GameInvites)
    } else if inner.game_events_objects.contains(&object) {
        Some(InterfaceClass::GameEvents)
    } else if inner.display_shell_objects.contains(&object) {
        Some(InterfaceClass::DisplayShell)
    } else if inner.display_capture_objects.contains(&object) {
        Some(InterfaceClass::DisplayCapture)
    } else if inner.user_gamertag_objects.contains(&object) {
        Some(InterfaceClass::UserGamertag)
    } else if inner.user_device_objects.contains(&object) {
        Some(InterfaceClass::UserDevice)
    } else {
        None
    }
}

/// Validate the interface object before a shared named-export handler runs.
fn object_guard(inner: &Arc<Mutex<Inner>>) -> MethodGuard {
    let inner = Arc::clone(inner);
    Arc::new(move |object: u64, _memory: &GuestMemory| {
        if owned(&inner, object) {
            Ok(())
        } else {
            Err(E_INVALIDARG)
        }
    })
}

// These are representation operations only. Do not interpret a version
// as proof of platform support, identity, authorization or entitlement.
fn split_version_words(raw: u64) -> (u32, u32) {
    (raw as u32, (raw >> 32) as u32)
}

/// Why an initialization attempt was refused, with the HRESULT it answers.
/// The reason exists so the trace can name the exact rejected input instead
/// of a generic invalid-arguments line.
struct InitReject {
    hresult: u64,
    reason: &'static str,
}

fn decode_init_request(
    generation: u8,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<InitRequest, InitReject> {
    fn reject(hresult: u64, reason: &'static str) -> InitReject {
        InitReject { hresult, reason }
    }
    if generation > 2 {
        return Err(reject(E_INVALIDARG, "generation-out-of-range"));
    }
    // The no-mode wrapper supplies zero flags. The reference rejects flag
    // bits outside the low nibble; only 0 and 2 have fixture coverage here.
    let flags = if generation == 0 { 0 } else { args.r8 };
    if flags & !0xf != 0 {
        return Err(reject(E_INVALIDARG, "flags-outside-low-nibble"));
    }
    if flags != 0 && flags != 2 {
        return Err(reject(ERROR_NOT_SUPPORTED, "unsupported-mode"));
    }
    let mut options = false;
    if generation == 2 && args.r9 != 0 {
        // Admit only the documented default payload shape. Any other
        // payload (including an unreadable pointer) requests behaviour this
        // provider does not model: refuse it, never ignore it and never
        // fault on an unvalidated guest pointer.
        if !is_default_ex2_options(ex2_options_words(memory, args.r9)) {
            return Err(reject(ERROR_NOT_SUPPORTED, "unsupported-options"));
        }
        options = true;
    }
    if flags == 0 && (args.rcx > u64::from(u32::MAX) || args.rdx > u64::from(u32::MAX)) {
        return Err(reject(E_INVALIDARG, "version-word-too-wide"));
    }
    Ok(InitRequest {
        generation,
        gdk: args.rcx,
        services: args.rdx,
        mode: (generation != 0).then_some(flags as u8),
        options,
    })
}

fn initialize(
    inner: &Arc<Mutex<Inner>>,
    generation: u8,
    name: &'static str,
    args: &Win64Args,
    memory: &GuestMemory,
) -> u64 {
    trace(format_args!(
        "api={name} raw-args rcx={:#018x} rdx={:#018x} r8={:#018x} r9={:#018x}",
        args.rcx, args.rdx, args.r8, args.r9
    ));
    let request = match decode_init_request(generation, args, memory) {
        Ok(request) => request,
        Err(reject) => {
            // Name the exact rejected input on one line (effective flags,
            // options pointer and, when readable, its payload words), but
            // sample repeats of the identical argument set so a guest retry
            // loop cannot flood the trace.
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                let words = if generation == 2 && args.r9 != 0 {
                    ex2_options_words(memory, args.r9)
                } else {
                    (None, None, None)
                };
                let key: InitRejectionKey = (
                    generation,
                    args.rcx,
                    args.rdx,
                    args.r8,
                    args.r9,
                    reject.hresult,
                    words.0,
                    words.1,
                    words.2,
                );
                let occurrence = inner
                    .lock()
                    .expect("private runtime state")
                    .record_init_rejection(key);
                if init_rejection_sampled(occurrence) {
                    let flags = if generation == 0 { 0 } else { args.r8 };
                    let mut line = format!(
                        "api={name} result=rejected reason={} generation={generation} \
                         flags={flags:#x} options={:#018x} gdk={:#x} services={:#x} \
                         hresult={:#x} occurrence={occurrence}",
                        reject.reason, args.r9, args.rcx, args.rdx, reject.hresult
                    );
                    if generation == 2 && args.r9 != 0 {
                        line.push_str(&format!(" options-words={}", format_options_words(words)));
                    }
                    trace(line);
                }
            }
            return reject.hresult;
        }
    };
    if request.mode == Some(2) {
        let (gdk_low, gdk_high) = split_version_words(request.gdk);
        let (services_low, services_high) = split_version_words(request.services);
        trace(format_args!(
            "api={name} encoding=split32 gdk_low={gdk_low} gdk_high={gdk_high} services_low={services_low} services_high={services_high}"
        ));
    }
    let mut inner = inner.lock().expect("private runtime state");
    let Some(refs) = inner.refs.checked_add(1) else {
        return E_UNEXPECTED;
    };
    inner.refs = refs;
    let changed = inner.request.is_some_and(|previous| previous != request);
    if inner.request.is_none() {
        inner.request = Some(request);
    }
    trace(format_args!(
        "api={name} generation={} gdk={} services={} mode={} options={} refs={} result=initialized",
        request.generation,
        request.gdk,
        request.services,
        request
            .mode
            .map_or_else(|| "none".to_owned(), |mode| mode.to_string()),
        if request.options { "present" } else { "none" },
        refs
    ));
    if changed {
        // The compatible implementation does not gate a later call on the
        // first version pair; the change is recorded, not invented into an
        // error the real runtime does not return.
        trace(format_args!(
            "api={name} result=version-pair-changed gdk={} services={}",
            request.gdk, request.services
        ));
    }
    S_OK
}

fn uninitialize(inner: &Arc<Mutex<Inner>>) -> u64 {
    let mut inner = inner.lock().expect("private runtime state");
    if inner.refs > 0 {
        inner.refs -= 1;
    }
    trace(format_args!(
        "api=UninitializeApiImpl active-objects={} refs={} result=uninitialized",
        inner.objects.len(),
        inner.refs
    ));
    S_OK
}

fn dll_can_unload(inner: &Arc<Mutex<Inner>>) -> u64 {
    let inner = inner.lock().expect("private runtime state");
    if inner.refs == 0
        && inner.objects.is_empty()
        && inner.user_objects.is_empty()
        && inner.storage_objects.is_empty()
        && inner.package_objects.is_empty()
        && inner.networking_objects.is_empty()
        && inner.display_objects.is_empty()
        && inner.speech_objects.is_empty()
        && inner.system_objects.is_empty()
        && inner.analytics_objects.is_empty()
        && inner.gameui_objects.is_empty()
        && inner.gamesave_objects.is_empty()
        && inner.store_objects.is_empty()
        && inner.game_title_objects.is_empty()
        && inner.game_features_objects.is_empty()
        && inner.game_invites_objects.is_empty()
        && inner.game_events_objects.is_empty()
        && inner.display_shell_objects.is_empty()
        && inner.display_capture_objects.is_empty()
        && inner.user_gamertag_objects.is_empty()
        && inner.user_device_objects.is_empty()
    {
        S_OK
    } else {
        S_FALSE
    }
}

fn bounded_message(memory: &GuestMemory, at: u64) -> Option<Vec<u8>> {
    if at == 0 {
        return Some(Vec::new());
    }
    let mut result = Vec::new();
    for index in 0..MAX_MESSAGE {
        let mut byte = [0];
        memory
            .read_bytes(at.checked_add(index as u64)?, &mut byte)
            .ok()?;
        if byte[0] == 0 {
            return Some(result);
        }
        result.push(byte[0]);
    }
    None
}

fn error_report(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<u64, ExitReason> {
    // A non-null message must be readable and bounded. Nothing is substituted
    // for a message this call cannot read.
    let Some(message) = bounded_message(memory, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    let mut inner = inner.lock().expect("private runtime state");
    if inner.reports.len() == MAX_REPORTS {
        inner.reports.pop_front();
    }
    inner.reports.push_back(ErrorRecord {
        status: args.rcx as u32,
        message,
    });
    // Local capture only: no telemetry leaves the process.
    Ok(S_OK)
}

fn query_api_impl(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let output = args.r8;
    if output == 0 {
        trace("api=QueryApiImpl result=no-output");
        return Ok(ERROR_NOT_SUPPORTED);
    }
    memory.check_write(output, 8).map_err(fault)?;
    if args.rcx == 0 {
        memory.write_u64(output, 0).map_err(fault)?;
        trace("api=QueryApiImpl result=no-class");
        return Ok(ERROR_NOT_SUPPORTED);
    }
    // Capture both identities before the output is written, so an output
    // pointer that aliases either input cannot change the request.
    let class = read_guid(memory, args.rcx)?;
    let iid = if args.rdx == 0 {
        [0; 16]
    } else {
        read_guid(memory, args.rdx)?
    };
    memory.write_u64(output, 0).map_err(fault)?;
    let (served_class, served_name) = if class == THREADING_CLASS {
        (InterfaceClass::Threading, "XThreadingImpl")
    } else if class == USER_CLASS && iid == USER_GAMERTAG_IID {
        (InterfaceClass::UserGamertag, "XUserGamertagImpl")
    } else if class == USER_CLASS {
        (InterfaceClass::User, "XUserImpl")
    } else if class == STORAGE_CLASS {
        (InterfaceClass::Storage, "XPersistentLocalStorageImpl")
    } else if class == PACKAGE_CLASS {
        (InterfaceClass::Package, "XPackageImpl")
    } else if class == NETWORKING_CLASS {
        (InterfaceClass::Networking, "XNetworkingImpl")
    } else if class == DISPLAY_HDR_CLASS {
        (InterfaceClass::Display, "XDisplayHdrImpl")
    } else if class == SPEECH_CLASS {
        (InterfaceClass::Speech, "XAccessibilityImpl")
    } else if class == SYSTEM_CLASS {
        (InterfaceClass::System, "XSystemImpl")
    } else if class == ANALYTICS_CLASS {
        (InterfaceClass::Analytics, "XAnalyticsImpl")
    } else if class == GAMEUI_CLASS {
        (InterfaceClass::GameUi, "XGameUiImpl")
    } else if class == GAMESAVE_CLASS {
        (InterfaceClass::GameSave, "XGameSaveImpl")
    } else if class == STORE_CLASS {
        (InterfaceClass::Store, "XStoreImpl")
    } else if class == GAME_TITLE_CLASS {
        (InterfaceClass::GameTitle, "XGameTitleImpl")
    } else if class == GAME_FEATURES_CLASS {
        (InterfaceClass::GameFeatures, "XGameFeaturesImpl")
    } else if class == GAME_INVITES_CLASS {
        (InterfaceClass::GameInvites, "XGameInvitesImpl")
    } else if class == GAME_EVENTS_CLASS {
        (InterfaceClass::GameEvents, "XGameEventsImpl")
    } else if class == DISPLAY_SHELL_CLASS {
        (InterfaceClass::DisplayShell, "XDisplayShellImpl")
    } else if class == DISPLAY_CAPTURE_CLASS {
        (InterfaceClass::DisplayCapture, "XDisplayCaptureImpl")
    } else if class == USER_DEVICE_CLASS {
        (InterfaceClass::UserDevice, "XUserDeviceImpl")
    } else {
        // Outcome tag 0: unknown class. Sampled once per exact pair so a
        // probing retry loop cannot flood the trace; both GUIDs are the
        // full 16 bytes, exactly as read from the guest.
        if let Some(occurrence) = query_probe_occurrence(inner, &class, &iid, 0) {
            trace(format_args!(
                "api=QueryApiImpl class={} iid={} result=not-supported occurrence={occurrence}",
                format_guid_bytes(&class),
                format_guid_bytes(&iid)
            ));
        }
        return Ok(ERROR_NOT_SUPPORTED);
    };
    let known_iid = match served_class {
        InterfaceClass::Threading => iid == THREADING_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::User => iid == USER_CLASS || iid == USER_IID || iid == IID_UNKNOWN,
        InterfaceClass::Storage => {
            iid == STORAGE_CLASS
                || iid == STORAGE_IID
                || iid == STORAGE_IID_V1
                || iid == IID_UNKNOWN
        }
        InterfaceClass::Package => iid == PACKAGE_CLASS || iid == PACKAGE_IID || iid == IID_UNKNOWN,
        InterfaceClass::Networking => {
            iid == NETWORKING_CLASS || iid == NETWORKING_IID || iid == IID_UNKNOWN
        }
        InterfaceClass::Display => {
            iid == DISPLAY_HDR_CLASS || iid == DISPLAY_HDR_IID || iid == IID_UNKNOWN
        }
        InterfaceClass::Speech => iid == SPEECH_CLASS || iid == SPEECH_IID || iid == IID_UNKNOWN,
        InterfaceClass::System => {
            iid == SYSTEM_CLASS || iid == SYSTEM_IID || iid == SYSTEM_IID_2026 || iid == IID_UNKNOWN
        }
        InterfaceClass::Analytics => iid == ANALYTICS_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::GameUi => iid == GAMEUI_CLASS || iid == GAMEUI_IID || iid == IID_UNKNOWN,
        InterfaceClass::GameSave => {
            iid == GAMESAVE_CLASS || iid == GAMESAVE_IID_2026 || iid == IID_UNKNOWN
        }
        InterfaceClass::Store => {
            iid == STORE_CLASS
                || iid == STORE_IID_2026
                || iid == STORE_DURABLES_IID
                || iid == IID_UNKNOWN
        }
        InterfaceClass::GameTitle => {
            iid == GAME_TITLE_CLASS || iid == GAME_TITLE_IID || iid == IID_UNKNOWN
        }
        InterfaceClass::GameFeatures => iid == GAME_FEATURES_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::GameInvites => iid == GAME_INVITES_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::GameEvents => iid == GAME_EVENTS_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::DisplayShell => iid == DISPLAY_SHELL_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::DisplayCapture => {
            iid == DISPLAY_CAPTURE_CLASS || iid == DISPLAY_CAPTURE_IID_2026 || iid == IID_UNKNOWN
        }
        InterfaceClass::UserGamertag => {
            iid == USER_GAMERTAG_IID || iid == USER_CLASS || iid == IID_UNKNOWN
        }
        InterfaceClass::UserDevice => {
            iid == USER_DEVICE_CLASS || iid == USER_DEVICE_IID || iid == IID_UNKNOWN
        }
    };
    if !known_iid {
        // Outcome tag 1: known class, unknown interface. Sampled once per
        // exact pair; `class-bytes` carries the exact class GUID alongside
        // the served name so the captured `(class, iid)` pair is complete.
        if let Some(occurrence) = query_probe_occurrence(inner, &class, &iid, 1) {
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=no-interface iid={} class-bytes={} occurrence={occurrence}",
                format_guid_bytes(&iid),
                format_guid_bytes(&class)
            ));
        }
        return Ok(E_NOINTERFACE);
    }
    let mut inner = inner.lock().expect("private runtime state");
    match inner.allocate(memory, served_class)? {
        Some(object) => {
            memory.write_u64(output, object).map_err(fault)?;
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=served object={object:#x}"
            ));
            Ok(S_OK)
        }
        None => {
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=vtable-unbound"
            ));
            Ok(ERROR_NOT_SUPPORTED)
        }
    }
}

fn query_interface(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.r8;
    if output == 0 || args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let iid = read_guid(memory, args.rdx)?;
    memory.write_u64(output, 0).map_err(fault)?;
    if !owned(inner, object) {
        return Ok(E_INVALIDARG);
    }
    let known_iid = match class_of(inner, object) {
        Some(InterfaceClass::User) => iid == USER_CLASS || iid == USER_IID || iid == IID_UNKNOWN,
        Some(InterfaceClass::Storage) => {
            iid == STORAGE_CLASS
                || iid == STORAGE_IID
                || iid == STORAGE_IID_V1
                || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Package) => {
            iid == PACKAGE_CLASS || iid == PACKAGE_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Networking) => {
            iid == NETWORKING_CLASS || iid == NETWORKING_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Display) => {
            iid == DISPLAY_HDR_CLASS || iid == DISPLAY_HDR_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Speech) => {
            iid == SPEECH_CLASS || iid == SPEECH_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::System) => {
            iid == SYSTEM_CLASS || iid == SYSTEM_IID || iid == SYSTEM_IID_2026 || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Analytics) => iid == ANALYTICS_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::GameUi) => {
            iid == GAMEUI_CLASS || iid == GAMEUI_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::GameSave) => {
            iid == GAMESAVE_CLASS || iid == GAMESAVE_IID_2026 || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Store) => {
            iid == STORE_CLASS
                || iid == STORE_IID_2026
                || iid == STORE_DURABLES_IID
                || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::GameTitle) => {
            iid == GAME_TITLE_CLASS || iid == GAME_TITLE_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::GameFeatures) => iid == GAME_FEATURES_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::GameInvites) => iid == GAME_INVITES_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::GameEvents) => iid == GAME_EVENTS_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::DisplayShell) => iid == DISPLAY_SHELL_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::DisplayCapture) => {
            iid == DISPLAY_CAPTURE_CLASS || iid == DISPLAY_CAPTURE_IID_2026 || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::UserGamertag) => {
            iid == USER_GAMERTAG_IID || iid == USER_CLASS || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::UserDevice) => {
            iid == USER_DEVICE_CLASS || iid == USER_DEVICE_IID || iid == IID_UNKNOWN
        }
        _ => iid == THREADING_CLASS || iid == IID_UNKNOWN,
    };
    if !known_iid {
        return Ok(E_NOINTERFACE);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

fn add_ref(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    if !owned(inner, object) {
        return Ok(E_INVALIDARG);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    Ok(u64::from(next))
}

fn release(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let mut inner = inner.lock().expect("private runtime objects");
    if !inner.objects.contains(&object)
        && !inner.user_objects.contains(&object)
        && !inner.storage_objects.contains(&object)
        && !inner.package_objects.contains(&object)
        && !inner.networking_objects.contains(&object)
        && !inner.display_objects.contains(&object)
        && !inner.speech_objects.contains(&object)
        && !inner.system_objects.contains(&object)
        && !inner.analytics_objects.contains(&object)
        && !inner.gameui_objects.contains(&object)
        && !inner.gamesave_objects.contains(&object)
        && !inner.store_objects.contains(&object)
        && !inner.game_title_objects.contains(&object)
        && !inner.game_features_objects.contains(&object)
        && !inner.game_invites_objects.contains(&object)
        && !inner.game_events_objects.contains(&object)
        && !inner.display_shell_objects.contains(&object)
        && !inner.display_capture_objects.contains(&object)
        && !inner.user_gamertag_objects.contains(&object)
        && !inner.user_device_objects.contains(&object)
    {
        return Ok(E_INVALIDARG);
    }
    let refs = reference_count(memory, object)?;
    if refs == 0 {
        return Ok(E_INVALIDARG);
    }
    let remaining = refs - 1;
    write_reference_count(memory, object, remaining)?;
    if remaining == 0 {
        inner.objects.remove(&object);
        inner.user_objects.remove(&object);
        inner.storage_objects.remove(&object);
        inner.package_objects.remove(&object);
        inner.networking_objects.remove(&object);
        inner.display_objects.remove(&object);
        inner.speech_objects.remove(&object);
        inner.system_objects.remove(&object);
        inner.analytics_objects.remove(&object);
        inner.gameui_objects.remove(&object);
        inner.gamesave_objects.remove(&object);
        inner.store_objects.remove(&object);
        inner.game_title_objects.remove(&object);
        inner.game_features_objects.remove(&object);
        inner.game_invites_objects.remove(&object);
        inner.game_events_objects.remove(&object);
        inner.display_shell_objects.remove(&object);
        inner.display_capture_objects.remove(&object);
        inner.user_gamertag_objects.remove(&object);
        inner.user_device_objects.remove(&object);
        if let Some(heap) = inner.heap.filter(|heap| memory.has_heap(*heap)) {
            memory.release_heap_allocation(heap, object);
        }
    }
    Ok(u64::from(remaining))
}

fn not_implemented(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    E_NOTIMPL
}

/// `XUserCompare(user_a, user_b)`: the public API's 32-bit `int` ordering
/// (-1/0/1). Handles for the same user compare equal by local id, exactly
/// as the named export does; handles this process does not know fall back
/// to raw handle ordering.
fn user_compare(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    let Some(state) = state_ref.upgrade() else {
        return E_HANDLE;
    };
    state
        .xusers
        .lock()
        .expect("XUser state")
        .compare_handles(args.rdx, args.r8)
}

/// `XUserRegisterForChangeEvent(queue, context, callback, &token)`: hands
/// back a token. Xenora never changes its local user set underneath a title,
/// so the callback is never invoked, matching the references' offline rule.
fn register_change_event(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    register_token_at(inner, args, memory, 4)
}

/// Shared register-for-change shape: the token out-pointer sits at argument
/// `out_index` (0 = `this`). The callback is never invoked, because the
/// thing it watches never changes in this session.
fn register_token_at(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    out_index: usize,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(out_index, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let token = {
        let mut inner = inner.lock().expect("private runtime state");
        let token = inner.next_token;
        inner.next_token = token.wrapping_add(1).max(1);
        token
    };
    memory.write_u64(output, token).map_err(fault)?;
    Ok(S_OK)
}

/// `XUserGetState(user, &state)`: 0 (signed in) for any handle — the
/// reference model ignores the handle entirely, and only a null output
/// pointer is refused (`E_POINTER`). No user-table presence is claimed.
fn user_get_state(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.r8;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 4).map_err(fault)?;
    memory.write_u32(output, 0).map_err(fault)?;
    Ok(S_OK)
}

/// Write a NUL-terminated string the way the runtime's path getters do:
/// report the required size through `used` when supplied, and fail with
/// `E_NOT_SUFFICIENT_BUFFER` when the buffer cannot hold text plus NUL.
fn write_guest_cstr(
    memory: &mut GuestMemory,
    size: u64,
    buffer: u64,
    used: u64,
    text: &str,
) -> Result<u64, ExitReason> {
    let required = text.len() as u64 + 1;
    if used != 0 {
        memory.check_write(used, 8).map_err(fault)?;
        memory.write_u64(used, required).map_err(fault)?;
    }
    if buffer == 0 {
        return Ok(E_INVALIDARG);
    }
    if size < required {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory
        .check_write(buffer, required as usize)
        .map_err(fault)?;
    memory
        .write_bytes(buffer, text.as_bytes())
        .and_then(|_| memory.write_bytes(buffer + text.len() as u64, &[0]))
        .map_err(fault)?;
    Ok(S_OK)
}

fn async_complete(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    block: u64,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    super::super::xasync::complete_native_offline(&state, memory, block, 0)
}

fn async_status(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    block: u64,
) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    let Some(state) = state_ref.upgrade() else {
        return E_HANDLE;
    };
    super::super::xasync::native_offline_status(&state, block)
}

/// Complete an async slot with a specific result (the offline helpers
/// above complete with `S_OK` only).
fn async_complete_with(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    super::super::xasync::complete_native_offline(&state, memory, block, result)
}

/// Error-complete a ResolveIssue begin when no named export serves it.
/// The documented signature is `(user, url, block)` after `this`, so the
/// block is the third argument (`r8`), not the privilege pair's `r9`.
fn resolve_issue_fallback(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    async_complete_with(inner, state_ref, args, memory, args.r8, E_NOTIMPL)
}

/// `XNetworkingGetPreferredUdpPort(&port)`: the documented default.
fn net_udp_port(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 2).map_err(fault)?;
    memory.write_u16(args.rdx, NET_UDP_PORT).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingGetPreferredUdpPortAsync(block)`: done at once.
fn net_udp_port_async(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    async_complete(inner, state_ref, args, memory, args.rdx)
}

/// `XNetworkingGetPreferredUdpPortResult(block, &port)`.
fn net_udp_port_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 2).map_err(fault)?;
    memory.write_u16(args.r8, NET_UDP_PORT).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingSecurityInformationAsync(url, block)`: the allow list
/// comes from the service, which is unreachable offline — the block
/// completes with `ERROR_NETWORK_UNREACHABLE` instead of parking.
fn net_security_async(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    async_complete_with(inner, state_ref, args, memory, args.r8, NET_UNREACHABLE)
}

/// `XNetworkingSecurityInformationResultSize(block, &size)`: the failed
/// operation reports its error here rather than a size.
fn net_security_size(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory.write_u64(args.r8, 0).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingSecurityInformationResult(block, ...)`: the failed
/// operation's error, nothing written.
fn net_security_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
) -> u64 {
    async_status(inner, state_ref, args, args.rdx)
}

/// `XNetworkingVerifyCertificate(...)`: no security information can
/// exist offline, so no certificate passes.
fn net_verify_certificate(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    NET_UNREACHABLE
}

/// `XNetworkingGetConnectivityHint(&hint)`: initialized, no
/// connectivity (level 1), cost unknown (0), interface type 0, all
/// limit flags clear. The hint never changes in this session.
fn net_connectivity_hint(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 16).map_err(fault)?;
    let mut hint = [0u8; 16];
    hint[0..4].copy_from_slice(&1_u32.to_le_bytes());
    hint[12] = 1;
    memory.write_bytes(args.rdx, &hint).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingRegisterConnectivityHintChanged(queue, ctx, cb, &token)`:
/// hands back a token; the callback never fires (the hint is fixed).
fn net_register_hint_changed(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let token = {
        let mut inner = inner.lock().expect("private runtime state");
        let token = inner.next_token;
        inner.next_token = token.wrapping_add(1).max(1);
        token
    };
    memory.write_u64(output, token).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingUnregisterConnectivityHintChanged(token, wait)`.
fn net_unregister_hint_changed(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) { 1 } else { 0 }
}

/// `XDisplayTryEnableHdr(preference, info)`: Xenora presents SDR, so
/// HDR is disabled (2) and the info record is left untouched.
fn display_try_enable_hdr(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    2
}

/// Opaque synthesizer/stream handle values. They are never dereferenced by
/// Xenora; every later speech call accepts and ignores them.
const SPEECH_SYNTHESIZER: u64 = 0x51_0001;
const SPEECH_STREAM: u64 = 0x51_0002;
/// The one silent stream: a 16 kHz mono 16-bit WAVE header with no samples.
const SPEECH_SILENCE: [u8; 44] = [
    b'R', b'I', b'F', b'F', 0x24, 0, 0, 0, b'W', b'A', b'V', b'E', b'f', b'm', b't', b' ', 0x10, 0,
    0, 0, 1, 0, 1, 0, 0x80, 0x3e, 0, 0, 0x00, 0x7d, 0, 0, 2, 0, 16, 0, b'd', b'a', b't', b'a', 0,
    0, 0, 0,
];

/// Speech enumerate-voices: no voice is installed, so the callback never
/// runs (reference offline model); the call itself answers `S_OK`.
fn speech_enumerate_voices(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

/// Speech create-synthesizer / create-stream: write the opaque handle.
/// Synthesizer creation takes `(this, &out)`; stream creation takes
/// `(this, synthesizer, text, &out)` — the out argument position differs.
fn speech_write_handle(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    handle: u64,
    out_in_r9: bool,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = if out_in_r9 { args.r9 } else { args.rdx };
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    memory.write_u64(output, handle).map_err(fault)?;
    Ok(S_OK)
}

/// Speech close / set-voice calls: accepted and ignored.
fn speech_accept(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

/// Speech stream size: the silent WAVE length.
fn speech_stream_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory
        .write_u64(args.r8, SPEECH_SILENCE.len() as u64)
        .map_err(fault)?;
    Ok(S_OK)
}

/// Speech stream data: copy the silent WAVE when the buffer fits, else the
/// insufficient-buffer error. `used` (5th arg) receives the byte count.
fn speech_stream_data(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let size = args.r8 as usize;
    let buffer = args.r9;
    if buffer == 0 || size < SPEECH_SILENCE.len() {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory.write_bytes(buffer, &SPEECH_SILENCE).map_err(fault)?;
    let used = args.get(4, memory).map_err(fault)?;
    if used != 0 {
        memory.check_write(used, 8).map_err(fault)?;
        memory
            .write_u64(used, SPEECH_SILENCE.len() as u64)
            .map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPersistentLocalStorageGetPathSize(&size)`.
fn pls_path_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 8).map_err(fault)?;
    memory
        .write_u64(args.rdx, GUEST_DRIVE_ROOT.len() as u64 + 1)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XPersistentLocalStorageGetPath(size, buffer, &used)`.
fn pls_path(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    write_guest_cstr(memory, args.rdx, args.r8, args.r9, GUEST_DRIVE_ROOT)
}

/// `XPersistentLocalStorageGetSpaceInfo(&info)`: the whole synthetic quota
/// is free and nothing is used; the guest drive holds no PLS bytes here.
fn pls_space_info(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 32).map_err(fault)?;
    for (index, value) in [PLS_QUOTA_BYTES, PLS_QUOTA_BYTES, 0, PLS_QUOTA_BYTES]
        .into_iter()
        .enumerate()
    {
        memory
            .write_u64(args.rdx + index as u64 * 8, value)
            .map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageGetInstallationProgress(monitor, &progress)`: the running
/// package is fully installed — total, installed and launch bytes all read
/// the installed constant, and both flags are set.
fn pkg_progress(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    // (this, monitor, out): the progress record is the third argument.
    let output = args.r8;
    if output == 0 {
        return Ok(S_OK);
    }
    memory.check_write(output, 26).map_err(fault)?;
    for index in 0..3_u64 {
        memory
            .write_u64(output + index * 8, PACKAGE_INSTALLED_BYTES)
            .map_err(fault)?;
    }
    memory.write_bytes(output + 24, &[1, 1]).map_err(fault)?;
    Ok(S_OK)
}

/// `XPackageFindChunkAvailability(id, count, selectors, &availability)`:
/// every chunk is Ready (0), as for a fully installed package.
fn pkg_find_chunk_availability(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(output, 4).map_err(fault)?;
    memory.write_u32(output, 0).map_err(fault)?;
    Ok(S_OK)
}

/// Shared monitor-out shape of `XPackageCreateInstallationMonitor` and
/// `XPackageInstallChunks`: hand back the session monitor token.
fn pkg_monitor_out(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    // (this, id, selector_count, selectors, interval_ms, queue, out):
    // the monitor out-pointer is overall argument 6.
    let output = args.get(6, memory).map_err(fault)?;
    if output != 0 {
        memory.check_write(output, 8).map_err(fault)?;
        memory.write_u64(output, MONITOR_TOKEN).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageInstallChunksAsync(..., block)`: completes at once; the result
/// carries the session monitor token.
fn pkg_install_chunks_async(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let block = args.get(6, memory).map_err(fault)?;
    async_complete(inner, state_ref, args, memory, block)
}

/// `XPackageInstallChunksResult(block, &monitor)`.
fn pkg_install_chunks_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory.write_u64(args.r8, MONITOR_TOKEN).map_err(fault)?;
    Ok(S_OK)
}

fn pkg_ok(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    S_OK
}

fn pkg_false(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    0
}

fn pkg_true(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    1
}

/// `XPackageGetMountPathSize(handle, &size)`: the mount is the guest drive
/// root, the same synthetic folder as persistent local storage.
fn pkg_mount_path_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory
        .write_u64(args.r8, GUEST_DRIVE_ROOT.len() as u64 + 1)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XPackageGetMountPath(handle, size, buffer, &used)`.
fn pkg_mount_path(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    // (this, handle, size, buffer): no used-out argument; the next
    // stack slot is caller data and must not be written through.
    write_guest_cstr(memory, args.r8, args.r9, 0, GUEST_DRIVE_ROOT)
}

/// `XPackageRegisterInstallationProgressChanged(monitor, ctx, cb, &token)`:
/// progress never changes in this session, so the callback never fires.
fn pkg_register_progress(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output != 0 {
        memory.check_write(output, 8).map_err(fault)?;
        memory.write_u64(output, 1).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageGetWriteStats(&stats)`: nothing is measured here.
fn pkg_write_stats(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(args.rdx, 32).map_err(fault)?;
    for index in 0..4_u64 {
        memory.write_u64(args.rdx + index * 8, 0).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageEstimateDownloadSize(id, count, sel, &size, &needs_confirm)`:
/// nothing to download for an installed package.
fn pkg_estimate_download_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let size = args.get(4, memory).map_err(fault)?;
    if size != 0 {
        memory.check_write(size, 8).map_err(fault)?;
        memory.write_u64(size, 0).map_err(fault)?;
    }
    let confirm = args.get(5, memory).map_err(fault)?;
    if confirm != 0 {
        memory.check_write(confirm, 1).map_err(fault)?;
        memory.write_bytes(confirm, &[0]).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageGetCurrentProcessPackageIdentifier(size, buffer)`:
/// the synthetic session identifier; a too-small or null buffer fails
/// with `E_NOT_SUFFICIENT_BUFFER` (no used-out argument exists).
fn pkg_current_identifier(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let text = SYNTHETIC_PACKAGE_IDENTIFIER;
    let required = text.len() as u64 + 1;
    // Only (size, buffer) follow `this`: there is no used-out pointer,
    // and r9 is caller garbage here (writing it faulted the guest).
    if args.r8 == 0 || args.rdx < required {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory
        .check_write(args.r8, required as usize)
        .map_err(fault)?;
    memory
        .write_bytes(args.r8, text.as_bytes())
        .and_then(|_| memory.write_bytes(args.r8 + text.len() as u64, &[0]))
        .map_err(fault)?;
    Ok(S_OK)
}

/// Generic slot acceptors for the new classes: owned object or
/// `E_INVALIDARG`, then the fixed answer.
fn slot_ok(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

fn slot_false(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        0
    } else {
        E_INVALIDARG
    }
}

/// Unregister slots in this module's house shape: true (1) for a live
/// object, 0 otherwise. The callback was never registered for firing.
fn slot_unregister(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) { 1 } else { 0 }
}

fn slot_not_supported(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        ERROR_NOT_SUPPORTED
    } else {
        E_INVALIDARG
    }
}

/// Write an opaque handle through `output` (`E_INVALIDARG` on null, as the
/// reference `put` does). Later calls accept and ignore the value.
fn write_opaque_handle(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    handle: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(output, 8).map_err(fault)?;
    memory.write_u64(output, handle).map_err(fault)?;
    Ok(S_OK)
}

/// System identity getters `(this, size, buffer, &used)`: the reference
/// `put_string` rule — a null or too-small buffer answers
/// `E_NOT_SUFFICIENT_BUFFER`, else text plus NUL and `used` = length + 1.
fn system_put_string(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    text: &str,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let required = text.len() as u64 + 1;
    if args.r8 == 0 || args.rdx < required {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory
        .check_write(args.r8, required as usize)
        .map_err(fault)?;
    memory
        .write_bytes(args.r8, text.as_bytes())
        .and_then(|_| memory.write_bytes(args.r8 + text.len() as u64, &[0]))
        .map_err(fault)?;
    if args.r9 != 0 {
        memory.check_write(args.r9, 8).map_err(fault)?;
        memory.write_u64(args.r9, required).map_err(fault)?;
    }
    Ok(S_OK)
}

/// Analytics info `(this, out)`: a 144-byte record (two 8-byte OS versions,
/// 64-byte family, 64-byte form) in the caller's buffer, whose address is
/// also the return value; null out returns null. OS version is the fixed
/// reference value (10.0.22000.0), family "Xbox", and the form names the
/// console profile (`XENORA_CONSOLE`, default Series X), matching the
/// reference implementations, which report the console name there.
fn analytics_info(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let out = args.rdx;
    if out == 0 {
        return Ok(0);
    }
    memory.check_write(out, 144).map_err(fault)?;
    let mut record = [0u8; 144];
    for base in [0usize, 8] {
        record[base..base + 2].copy_from_slice(&10_u16.to_le_bytes());
        record[base + 4..base + 6].copy_from_slice(&22000_u16.to_le_bytes());
    }
    record[16..20].copy_from_slice(b"Xbox");
    // The form field (offset 80) is the console profile name; a PC build
    // would leave it empty, and a title reading it to pick a device flow
    // must not see an empty form on a console profile.
    let console = if std::env::var_os("XENORA_CONSOLE").is_some_and(|v| v == "series-s") {
        "Xbox Series S"
    } else {
        "Xbox Series X"
    };
    record[80..80 + console.len()].copy_from_slice(console.as_bytes());
    memory.write_bytes(out, &record).map_err(fault)?;
    Ok(out)
}

/// Game-UI text-entry result size `(this, block, &u32 size)`: the failed
/// (cancelled) block's status, which is what the reference answers after a
/// dismissed dialog; a completed empty entry would report 1 (its NUL).
fn gameui_text_size(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 4).map_err(fault)?;
    memory.write_u32(args.r8, 1).map_err(fault)?;
    Ok(S_OK)
}

/// Game-UI text-entry result `(this, block, size, buffer, &u32 used)`: the
/// cancelled block's status; Xenora shows no host dialog, so entry always
/// completes `E_ABORT` at the async slot.
fn gameui_text_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    let used = args.get(4, memory).map_err(fault)?;
    if used != 0 {
        memory.check_write(used, 4).map_err(fault)?;
        memory.write_u32(used, 0).map_err(fault)?;
    }
    Ok(S_OK)
}

/// The signed-in offline user's XUID, derived exactly as `XUserGetId`
/// derives it (`xuser::synthetic_id`) so picker entries match. The
/// temporary find reference is released after the derivation.
fn offline_user_xuid(state_ref: &std::sync::Weak<ServicesState>) -> Result<u64, u64> {
    let Some(state) = state_ref.upgrade() else {
        return Err(E_HANDLE);
    };
    let mut users = state.xusers.lock().expect("XUser state");
    let handle = users.find_for_device_handle()?;
    let xuid = users
        .user(handle)
        .and_then(super::super::xuser::synthetic_id);
    users.release_handle(handle);
    xuid
}

/// The bounded answer one player-picker request gets.
enum PickerAnswer {
    /// The one XUID the synthetic no-UI picker selected.
    Selected(u64),
    /// Nothing selected, the documented shape of a cancelled picker.
    Nothing,
    /// The request cannot be answered honestly; the HRESULT is what the
    /// async slot returns.
    Refused(u64),
}

/// Read a caller-bounded XUID list from the guest. `count` is at most
/// `PICKER_MAX_PLAYERS` and a nonzero count always has a non-null list
/// (checked by the caller), so only guest-memory faults can fail here.
fn read_xuid_list(memory: &GuestMemory, count: u64, list: u64) -> Result<Vec<u64>, ExitReason> {
    let mut values = Vec::with_capacity(count as usize);
    for index in 0..count {
        let offset = index
            .checked_mul(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let at = list
            .checked_add(offset)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        values.push(memory.read_u64(at).map_err(fault)?);
    }
    Ok(values)
}

/// Decide the synthetic no-UI picker's answer for one request. Documented
/// argument order (`XGameUiShowPlayerPickerAsync`): after `this`, block,
/// requesting user, prompt, then the selectable and preselected counts and
/// lists, minimum and maximum selection on the stack. Only the requesting
/// user and the two lists are inspected; the prompt and bounds are not
/// needed to answer.
fn picker_answer(
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<PickerAnswer, ExitReason> {
    let Some(state) = state_ref.upgrade() else {
        return Ok(PickerAnswer::Refused(E_HANDLE));
    };
    let select_count = args.get(4, memory).map_err(fault)?;
    let select_list = args.get(5, memory).map_err(fault)?;
    let preselected_count = args.get(6, memory).map_err(fault)?;
    let preselected_list = args.get(7, memory).map_err(fault)?;
    if select_count > PICKER_MAX_PLAYERS as u64 || preselected_count > PICKER_MAX_PLAYERS as u64 {
        return Ok(PickerAnswer::Refused(E_INVALIDARG));
    }
    if (select_count != 0 && select_list == 0) || (preselected_count != 0 && preselected_list == 0)
    {
        return Ok(PickerAnswer::Refused(E_INVALIDARG));
    }
    // The picker acts for the requesting user, so its XUID is the one
    // `XUserGetId` would return for that handle. No handle means the
    // default offline user, as in the find-for-device pairing.
    let xuid = if args.r8 != 0 {
        let users = state.xusers.lock().expect("XUser state");
        match users
            .user(args.r8)
            .and_then(super::super::xuser::synthetic_id)
        {
            Ok(xuid) => xuid,
            Err(_) => return Ok(PickerAnswer::Refused(E_INVALIDARG)),
        }
    } else {
        match offline_user_xuid(state_ref) {
            Ok(xuid) => xuid,
            Err(error) => return Ok(PickerAnswer::Refused(error)),
        }
    };
    let selectable = read_xuid_list(memory, select_count, select_list)?;
    let preselected = read_xuid_list(memory, preselected_count, preselected_list)?;
    // The title's own set is authoritative: confirm the offline user when
    // it was offered (or when no set was offered), else take the first
    // preselection the title itself offered, else select nothing.
    let chosen = if selectable.is_empty() || selectable.contains(&xuid) {
        Some(xuid)
    } else {
        preselected
            .into_iter()
            .find(|candidate| selectable.contains(candidate))
    };
    Ok(match chosen {
        Some(chosen) => PickerAnswer::Selected(chosen),
        None => PickerAnswer::Nothing,
    })
}

/// The selection remembered for one completed picker block, if any.
fn picker_selection(inner: &Arc<Mutex<Inner>>, block: u64) -> Option<Option<u64>> {
    inner
        .lock()
        .expect("private runtime objects")
        .picker_results
        .get(&block)
        .copied()
}

/// Whether the remembered selection is the offline user itself, so only that
/// pick counts as engagement: a friend chosen from a multiplayer list must
/// not sign anyone in.
fn picker_selected_offline_user(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    block: u64,
) -> bool {
    let Some(Some(selected)) = picker_selection(inner, block) else {
        return false;
    };
    matches!(offline_user_xuid(state_ref), Ok(xuid) if xuid == selected)
}

/// Game-UI player-picker async `(this, block, requesting user, prompt,
/// selectable count/list, preselected count/list, min, max)`: reads the
/// bounded lists, remembers the one-player synthetic answer and completes
/// the block at once. A request outside the model (unbounded list, unknown
/// requesting user) is refused from the begin call instead of completing.
fn gameui_picker_begin(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let block = args.rdx;
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    let selection = match picker_answer(state_ref, args, memory)? {
        PickerAnswer::Selected(xuid) => Some(xuid),
        PickerAnswer::Nothing => None,
        PickerAnswer::Refused(error) => return Ok(error),
    };
    {
        let mut state = inner.lock().expect("private runtime state");
        if !state.picker_results.contains_key(&block)
            && state.picker_results.len() >= PICKER_MAX_RESULTS
            && let Some(oldest) = state.picker_results.keys().next().copied()
        {
            state.picker_results.remove(&oldest);
        }
        state.picker_results.insert(block, selection);
    }
    async_complete(inner, state_ref, args, memory, block)
}

/// Game-UI player-picker result count `(this, block, &u32 count)`: the
/// number of players the synthetic picker selected for this block (0 or
/// 1), as remembered by slot 11. A block the picker never began is
/// `E_INVALIDARG`.
fn gameui_picker_count(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    let Some(selection) = picker_selection(inner, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 4).map_err(fault)?;
    memory
        .write_u32(args.r8, u32::from(selection.is_some()))
        .map_err(fault)?;
    Ok(S_OK)
}

/// Game-UI player-picker result
/// `(this, block, buffer_count, buffer, &u32 used)`: the selected player
/// XUIDs (the values `XUserGetId` returns, not handles) from the answer
/// slot 11 remembered, written up to the caller's buffer count; `used`
/// (optional) reports how many entries were written.
fn gameui_picker_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    let Some(selection) = picker_selection(inner, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    let mut written: u32 = 0;
    if args.r8 > 0 {
        if args.r9 == 0 {
            return Ok(E_POINTER);
        }
        if let Some(xuid) = selection {
            memory.check_write(args.r9, 8).map_err(fault)?;
            memory.write_u64(args.r9, xuid).map_err(fault)?;
            written = 1;
        }
    }
    let used = args.get(4, memory).map_err(fault)?;
    if used != 0 {
        memory.check_write(used, 4).map_err(fault)?;
        memory.write_u32(used, written).map_err(fault)?;
    }
    Ok(S_OK)
}

/// Game-UI notification position hint `(this, position)`: the documented
/// enum (`XGameUiNotificationPositionHint`, 0-5) is accepted. Xenora shows
/// no toast notifications, so the hint has no effect - the API documents
/// that the system may ignore it - and a value outside the enum is refused.
fn gameui_notification_position(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    if args.rdx > 5 {
        return E_INVALIDARG;
    }
    S_OK
}

/// Fallback game-save initialize result `(this, block, &provider)`: the
/// opaque provider sentinel, used only when no named
/// `XGameSaveInitializeProviderResult` export is registered. When it is,
/// slot 5 aliases it and the real store provider handle flows through.
fn gamesave_init_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory
        .write_u64(args.r8, GAMESAVE_PROVIDER_HANDLE)
        .map_err(fault)?;
    Ok(S_OK)
}

/// Fallback game-save remaining-quota result `(this, block, &i64)`: the
/// documented quota, all free for the empty opaque provider. Used only
/// when no named `XGameSaveGetRemainingQuotaResult` export is registered;
/// aliased, the result reports the real provider's remaining quota.
fn gamesave_quota_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory
        .write_u64(args.r8, GAMESAVE_QUOTA_BYTES)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XGameGetTitleId(&u32)` slot: the synthetic session identifier (see
/// `SYNTHETIC_TITLE_ID`); null out is `E_INVALIDARG`, as the reference
/// `put` answers. The relaunch slot beside it stays a stub: Xenora never
/// relaunches the guest process.
fn game_title_id(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(args.rdx, 4).map_err(fault)?;
    memory
        .write_u32(args.rdx, SYNTHETIC_TITLE_ID)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XGameIsFeatureAvailable(feature)`: 1 only for the reference model's
/// advertised list (`FEATURE_AVAILABLE`).
fn game_feature_available(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    u64::from(FEATURE_AVAILABLE.contains(&(args.rdx as u32)))
}

/// `XUserFindUserForDevice(device, &user)` (device-class slot 3):
/// returns the offline signed-in user for *any* device. In the reference
/// offline model (macbox/xcl) the "press A" screen pairs any device to
/// the sole signed-in user, so the former documented not-found answer
/// (`0x89245104`, out untouched) stranded titles polling association
/// before their first press; the device argument is never dereferenced.
/// The handle comes from the same `XUsers` state the named
/// `XUserFindUserForDevice` export serves, so both paths return the
/// same singleton handle. A null out-pointer is `E_POINTER`, as in the
/// sibling private getters.
fn user_find_for_device(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.r8;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    let handle = {
        let mut users = state.xusers.lock().expect("XUser state");
        match users.find_for_device_handle() {
            Ok(handle) => handle,
            Err(error) => return Ok(error),
        }
    };
    memory.write_u64(output, handle).map_err(fault)?;
    Ok(S_OK)
}

/// Register an `E_NOTIMPL` stub slot (error-complete: the caller fails
/// instead of waiting on an answer Xenora does not model).
fn register_stub_slot(
    registry: &mut ImportRegistry,
    module: &str,
    name: &str,
    shared: Arc<Mutex<Inner>>,
) {
    registry.register_with_status(module, name, ServiceStatus::Stub, move |args, _, _| {
        Ok(not_implemented(&shared, args))
    });
}

fn expose(registry: &ImportRegistry, module: &str, symbol: &str) -> Result<u64, &'static str> {
    let index = registry
        .service_index(module, symbol)
        .ok_or("interface slot registration missing")?;
    Ok(registry.dynamic_trampolines().expose(index))
}

/// Register the six private exports and `DllCanUnloadNow` under
/// `xgameruntime.dll`.
///
/// Call before the standard services, so the synthetic runtime module's export
/// table captures the names and `GetProcAddress` resolves them. Interface
/// slots are bound later with [`PrivateRuntimeApi::bind_interface_slots`],
/// after the named exports they forward to exist.
pub fn register_private_runtime_exports(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Result<PrivateRuntimeApi, &'static str> {
    if registry.is_image_provider(DLL)
        || EXPORTS.iter().any(|(name, ordinal)| {
            registry.has_binding(DLL, name)
                || registry.has_binding_key(DLL, &ImportName::Ordinal(*ordinal))
        })
    {
        return Err("runtime export ownership conflict");
    }
    let inner = Arc::new(Mutex::new(Inner {
        state: Arc::downgrade(state),
        next_token: 1,
        ..Inner::default()
    }));

    for (generation, name) in [
        "InitializeApiImpl",
        "InitializeApiImplEx",
        "InitializeApiImplEx2",
    ]
    .into_iter()
    .enumerate()
    {
        let shared = Arc::clone(&inner);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, memory| {
            Ok(initialize(&shared, generation as u8, name, args, memory))
        });
    }
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "QueryApiImpl",
        ServiceStatus::Partial,
        move |args, _, memory| query_api_impl(&shared, args, memory),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "UninitializeApiImpl",
        ServiceStatus::Partial,
        move |_, _, _| Ok(uninitialize(&shared)),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "XErrorReport",
        ServiceStatus::Partial,
        move |args, _, memory| error_report(&shared, args, memory),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "DllCanUnloadNow",
        ServiceStatus::Partial,
        move |_, _, _| Ok(dll_can_unload(&shared)),
    );

    for (name, ordinal) in EXPORTS {
        registry
            .try_ordinal_alias(DLL, name, ordinal)
            .map_err(|_| "runtime export ordinal conflict")?;
    }
    Ok(PrivateRuntimeApi { inner })
}

impl PrivateRuntimeApi {
    /// Bind every served class's slots (threading, user and its gamertag /
    /// device objects, storage, package, networking, display HDR/shell/
    /// capture, speech, system/analytics, game UI, game saves, store, and
    /// game title/features/invites/events) and expose their trampolines.
    ///
    /// Call after the standard services registered the named exports this
    /// forwards to, and before guest execution starts.
    pub fn bind_interface_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .threading
            .vtable
            .is_empty()
        {
            self.bind_threading_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user
            .vtable
            .is_empty()
        {
            self.bind_user_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .storage
            .vtable
            .is_empty()
        {
            self.bind_storage_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .package
            .vtable
            .is_empty()
        {
            self.bind_package_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .networking
            .vtable
            .is_empty()
        {
            self.bind_networking_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .display
            .vtable
            .is_empty()
        {
            self.bind_display_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .speech
            .vtable
            .is_empty()
        {
            self.bind_speech_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .system
            .vtable
            .is_empty()
        {
            self.bind_system_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .analytics
            .vtable
            .is_empty()
        {
            self.bind_analytics_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .gameui
            .vtable
            .is_empty()
        {
            self.bind_gameui_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .gamesave
            .vtable
            .is_empty()
        {
            self.bind_gamesave_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .store
            .vtable
            .is_empty()
        {
            self.bind_store_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_title
            .vtable
            .is_empty()
        {
            self.bind_game_title_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_features
            .vtable
            .is_empty()
        {
            self.bind_game_features_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_invites
            .vtable
            .is_empty()
        {
            self.bind_game_invites_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_events
            .vtable
            .is_empty()
        {
            self.bind_game_events_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .display_shell
            .vtable
            .is_empty()
        {
            self.bind_display_shell_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .display_capture
            .vtable
            .is_empty()
        {
            self.bind_display_capture_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user_gamertag
            .vtable
            .is_empty()
        {
            self.bind_user_gamertag_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user_device
            .vtable
            .is_empty()
        {
            self.bind_user_device_slots(registry)?;
        }
        Ok(())
    }

    fn bind_threading_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if registry.is_image_provider(SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(THREADING_SLOTS)
        {
            if registry.has_binding(SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }

        let mut vtable = Vec::with_capacity(THREADING_VTABLE_SLOTS);
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "QueryInterface",
                ServiceStatus::Partial,
                move |args, _, memory| query_interface(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "QueryInterface")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "AddRef",
                ServiceStatus::Partial,
                move |args, _, memory| add_ref(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "AddRef")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "Release",
                ServiceStatus::Partial,
                move |args, _, memory| release(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "Release")?);
        }

        let guard = object_guard(&self.inner);
        for name in THREADING_SLOTS {
            let index = if let Some(arity) = alias_arity(name) {
                registry
                    .register_method_alias(SLOTS, name, DLL, name, arity, Arc::clone(&guard))
                    .map_err(|_| "interface slot registration conflict")?
            } else {
                self.register_local_slot(registry, name)?;
                registry
                    .service_index(SLOTS, name)
                    .ok_or("interface slot registration missing")?
            };
            vtable.push(registry.dynamic_trampolines().expose(index));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.threading.vtable = vtable;
        Ok(())
    }

    /// Bind the user class's 35 slots. Implemented slots alias the same-named
    /// `xgameruntime.dll` exports when those exist; the pure compare and
    /// change-event registration are local; `XUserGetState` aliases when a
    /// named export provides it and otherwise answers signed-in (0) for any
    /// handle (the reference model ignores the handle). Remaining slots are
    /// error-complete `E_NOTIMPL` stubs, so a title probing them fails
    /// instead of waiting.
    fn bind_user_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if registry.is_image_provider(USER_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(USER_SLOTS_NAMES)
        {
            if registry.has_binding(USER_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }

        let mut vtable = Vec::with_capacity(USER_VTABLE_SLOTS);
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "QueryInterface",
                ServiceStatus::Partial,
                move |args, _, memory| query_interface(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "QueryInterface")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "AddRef",
                ServiceStatus::Partial,
                move |args, _, memory| add_ref(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "AddRef")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "Release",
                ServiceStatus::Partial,
                move |args, _, memory| release(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "Release")?);
        }

        let guard = object_guard(&self.inner);
        let state_ref = || {
            self.inner
                .lock()
                .map_err(|_| "private runtime state poisoned")
                .map(|inner| inner.state.clone())
        };
        for name in USER_SLOTS_NAMES {
            let index = match name {
                "XUserCompare" => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(user_compare(&shared, &state_ref, args)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserRegisterForChangeEvent" if registry.service_index(DLL, name).is_some() => {
                    // The named export stores the callback and delivers the
                    // sign-in change event; the slot shape is the same four
                    // arguments after `this` (queue, context, callback,
                    // &token), so alias instead of discarding them.
                    registry
                        .register_method_alias(USER_SLOTS, name, DLL, name, 4, Arc::clone(&guard))
                        .map_err(|_| "interface slot registration conflict")?
                }
                "XUserUnregisterForChangeEvent" if registry.service_index(DLL, name).is_some() => {
                    registry
                        .register_method_alias(USER_SLOTS, name, DLL, name, 2, Arc::clone(&guard))
                        .map_err(|_| "interface slot registration conflict")?
                }
                "XUserRegisterForChangeEvent" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_change_event(&shared, args, memory),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserUnregisterForChangeEvent" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(if owned(&shared, args.rcx) { 1 } else { 0 }),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserGetState" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| user_get_state(&shared, args, memory),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                // R4 hardening (U3a spec): when the named ResolveIssue
                // exports are absent, error-complete the block instead
                // of the synchronous E_NOTIMPL stub (which would leave
                // pollers pending forever). Deferral-safe: complete with
                // E_NOTIMPL through the offline async machinery.
                "XUserResolveIssueWithUiAsync" | "XUserResolveIssueWithUiUtf16Async"
                    if registry.service_index(DLL, name).is_none() =>
                {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            resolve_issue_fallback(&shared, &state_ref, args, memory)
                        },
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserResolveIssueWithUiResult" | "XUserResolveIssueWithUiUtf16Result"
                    if registry.service_index(DLL, name).is_none() =>
                {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                // R4 continuation: gamer-picture begin has the public
                // `(user, gamertag, block)` shape, so the block is r9 once
                // `this` is dropped. Error-complete it with E_NOTIMPL
                // instead of the synchronous stub (which would leave
                // pollers pending forever); its size/result companions
                // then report the stored status.
                "XUserGetGamerPictureAsync" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared, &state_ref, args, memory, args.r9, E_NOTIMPL,
                            )
                        },
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserGetGamerPictureResultSize" | "XUserGetGamerPictureResult"
                    if registry.service_index(DLL, name).is_none() =>
                {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                // Resolve-privilege pair: the named exports complete the
                // block at once with S_OK (xuser.rs: the offline user is
                // granted privileges 254/203, the same answer
                // XUserCheckPrivilege writes as a granted flag). Absent
                // those exports the slot shape `(this, handle, options,
                // privilege, block)` puts the block on the first stack
                // argument, so complete it here
                // instead of the synchronous stub (which would strand
                // pollers pending forever); the result slot reports the
                // stored status. This is the account/profile gate a
                // title resolves after the picker, before gameplay.
                "XUserResolvePrivilegeAsync" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            let block = args.get(4, memory).map_err(fault)?;
                            async_complete(&shared, &state_ref, args, memory, block)
                        },
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserResolvePrivilegeResult" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                _ if user_alias_arity(name).is_some()
                    && registry.service_index(DLL, name).is_some() =>
                {
                    registry
                        .register_method_alias(
                            USER_SLOTS,
                            name,
                            DLL,
                            name,
                            user_alias_arity(name).expect("checked above"),
                            Arc::clone(&guard),
                        )
                        .map_err(|_| "interface slot registration conflict")?
                }
                _ => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Stub,
                        move |args, _, _| Ok(not_implemented(&shared, args)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
            };
            vtable.push(registry.dynamic_trampolines().expose(index));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.user.vtable = vtable;
        Ok(())
    }

    /// Bind the storage class's 9 slots: folder size/path, space info, and
    /// the prompt-for-space async pair (granted at once, no prompt shown).
    /// `MountForPackage` has no local model and stays an error stub.
    fn bind_storage_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 6] = [
            "XPersistentLocalStorageGetPathSize",
            "XPersistentLocalStorageGetPath",
            "XPersistentLocalStorageGetSpaceInfo",
            "XPersistentLocalStoragePromptUserForSpaceAsync",
            "XPersistentLocalStoragePromptUserForSpaceResult",
            "XPersistentLocalStorageMountForPackage",
        ];
        if registry.is_image_provider(STORAGE_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(STORAGE_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(STORAGE_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, STORAGE_SLOTS, &mut vtable)?;
        let state_ref = || {
            self.inner
                .lock()
                .map_err(|_| "private runtime state poisoned")
                .map(|inner| inner.state.clone())
        };
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XPersistentLocalStorageGetPathSize" => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pls_path_size(&shared, args, memory),
                ),
                "XPersistentLocalStorageGetPath" => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pls_path(&shared, args, memory),
                ),
                "XPersistentLocalStorageGetSpaceInfo" => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pls_space_info(&shared, args, memory),
                ),
                "XPersistentLocalStoragePromptUserForSpaceAsync" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        STORAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete(&shared, &state_ref, args, memory, args.r8)
                        },
                    );
                }
                "XPersistentLocalStoragePromptUserForSpaceResult" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        STORAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                }
                _ => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            }
            vtable.push(expose(registry, STORAGE_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.storage.vtable = vtable;
        Ok(())
    }

    /// Bind the package class's 42 slots. The running package is installed:
    /// progress reports launchable+completed, chunk availability reads
    /// Ready, and chunk installation completes immediately with the session
    /// monitor. Slots without a local model are error stubs.
    fn bind_package_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 39] = [
            "XPackageGetCurrentProcessPackageIdentifier",    // 3
            "XPackageIsPackagedProcess",                     // 4
            "XPackageCreateInstallationMonitor",             // 5
            "XPackageCloseInstallationMonitorHandle",        // 6
            "XPackageGetInstallationProgress",               // 7
            "XPackageUpdateInstallationMonitor",             // 8
            "XPackageRegisterInstallationProgressChanged",   // 9
            "XPackageUnregisterInstallationProgressChanged", // 10
            "XPackageGetUserLocale",                         // 11
            "XPackageFindChunkAvailability",                 // 12
            "XPackageEnumerateChunkAvailability",            // 13
            "XPackageChangeChunkInstallOrder",               // 14
            "XPackageInstallChunks",                         // 15
            "XPackageInstallChunksAsync",                    // 16
            "XPackageInstallChunksResult",                   // 17
            "XPackageEstimateDownloadSize",                  // 18
            "XPackageUninstallChunks",                       // 19
            "XPackageSlot20",                                // 20 (gap)
            "XPackageSlot21",                                // 21 (gap)
            "XPackageUnregisterPackageInstalled",            // 22
            "XPackageSlot23",                                // 23 (gap)
            "XPackageGetMountPathSize",                      // 24
            "XPackageGetMountPath",                          // 25
            "XPackageCloseMountHandle",                      // 26
            "XPackageGetIdentifier",                         // 27
            "XPackageSlot28",                                // 28 (gap)
            "XPackageSlot29",                                // 29 (gap)
            "XPackageGetWriteStats",                         // 30
            "XPackageSlot31",                                // 31 (gap)
            "XPackageUninstallUWPInstance",                  // 32
            "XPackageEnumerateFeatures",                     // 33
            "XPackageUninstallPackage",                      // 34
            "XPackageSlot35",                                // 35 (gap)
            "XPackageSlot36",                                // 36 (gap)
            "XPackageMountWithUiAsync",                      // 37
            "XPackageMountWithUiResult",                     // 38
            "XPackageEnumeratePackages",                     // 39
            "XPackageRegisterPackageInstalled",              // 40
            "XPackageGetPackageKind",                        // 41
        ];
        if registry.is_image_provider(PACKAGE_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(PACKAGE_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(PACKAGE_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, PACKAGE_SLOTS, &mut vtable)?;
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            let stub = |registry: &mut ImportRegistry, shared: Arc<Mutex<Inner>>| {
                registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                );
            };
            match name {
                "XPackageGetCurrentProcessPackageIdentifier" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| pkg_current_identifier(&shared, args, memory),
                    );
                }
                "XPackageIsPackagedProcess" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(pkg_true(&shared, args)),
                ),
                "XPackageCreateInstallationMonitor" | "XPackageInstallChunks" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| pkg_monitor_out(&shared, args, memory),
                    );
                }
                "XPackageGetInstallationProgress" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_progress(&shared, args, memory),
                ),
                "XPackageFindChunkAvailability" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_find_chunk_availability(&shared, args, memory),
                ),
                "XPackageInstallChunksAsync" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            pkg_install_chunks_async(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XPackageInstallChunksResult" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            pkg_install_chunks_result(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XPackageGetMountPathSize" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_mount_path_size(&shared, args, memory),
                ),
                "XPackageGetMountPath" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_mount_path(&shared, args, memory),
                ),
                "XPackageRegisterInstallationProgressChanged" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| pkg_register_progress(&shared, args, memory),
                    );
                }
                "XPackageGetWriteStats" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_write_stats(&shared, args, memory),
                ),
                "XPackageEstimateDownloadSize" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_estimate_download_size(&shared, args, memory),
                ),
                "XPackageUpdateInstallationMonitor" | "XPackageUninstallPackage" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(pkg_false(&shared, args)),
                    );
                }
                "XPackageUnregisterInstallationProgressChanged"
                | "XPackageUnregisterPackageInstalled" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(pkg_true(&shared, args)),
                    );
                }
                // Mount-with-UI begin is `(this, package id, block)`: the
                // block is r8. Error-complete with E_NOTIMPL instead of
                // the synchronous stub, which would strand pollers
                // pending forever (the reference model completes the
                // block with its not-installed error).
                "XPackageMountWithUiAsync" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared, &state_ref, args, memory, args.r8, E_NOTIMPL,
                            )
                        },
                    );
                }
                "XPackageMountWithUiResult" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                }
                "XPackageCloseInstallationMonitorHandle"
                | "XPackageEnumerateChunkAvailability"
                | "XPackageChangeChunkInstallOrder"
                | "XPackageUninstallChunks"
                | "XPackageCloseMountHandle"
                | "XPackageEnumeratePackages"
                | "XPackageEnumerateFeatures" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(pkg_ok(&shared, args)),
                    );
                }
                _ => stub(registry, shared),
            }
            vtable.push(expose(registry, PACKAGE_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.package.vtable = vtable;
        Ok(())
    }

    /// Bind the networking class's 18 slots: preferred UDP port (sync and
    /// async pair), the offline security-information async trio (block
    /// completes `ERROR_NETWORK_UNREACHABLE`), certificate verification
    /// (unreachable), the fixed offline connectivity hint, and its
    /// register/unregister pair. Remaining slots are error stubs.
    fn bind_networking_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 15] = [
            "XNetworkingGetPreferredUdpPort",               // 3
            "XNetworkingGetPreferredUdpPortAsync",          // 4
            "XNetworkingGetPreferredUdpPortResult",         // 5
            "XNetworkingSlot6",                             // 6
            "XNetworkingSlot7",                             // 7
            "XNetworkingSecurityInformationAsync",          // 8
            "XNetworkingSecurityInformationResultSize",     // 9
            "XNetworkingSecurityInformationResult",         // 10
            "XNetworkingSlot11",                            // 11
            "XNetworkingSlot12",                            // 12
            "XNetworkingSlot13",                            // 13
            "XNetworkingVerifyCertificate",                 // 14
            "XNetworkingGetConnectivityHint",               // 15
            "XNetworkingRegisterConnectivityHintChanged",   // 16
            "XNetworkingUnregisterConnectivityHintChanged", // 17
        ];
        if registry.is_image_provider(NETWORKING_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(NETWORKING_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(NETWORKING_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, NETWORKING_SLOTS, &mut vtable)?;
        let state_ref = || {
            self.inner
                .lock()
                .map_err(|_| "private runtime state poisoned")
                .map(|inner| inner.state.clone())
        };
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XNetworkingGetPreferredUdpPort" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| net_udp_port(&shared, args, memory),
                ),
                "XNetworkingGetPreferredUdpPortAsync" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            net_udp_port_async(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XNetworkingGetPreferredUdpPortResult" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            net_udp_port_result(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XNetworkingSecurityInformationAsync" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            net_security_async(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XNetworkingSecurityInformationResultSize" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| net_security_size(&shared, &state_ref, args, memory),
                    );
                }
                "XNetworkingSecurityInformationResult" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(net_security_result(&shared, &state_ref, args)),
                    );
                }
                "XNetworkingVerifyCertificate" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(net_verify_certificate(&shared, args)),
                ),
                "XNetworkingGetConnectivityHint" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| net_connectivity_hint(&shared, args, memory),
                ),
                "XNetworkingRegisterConnectivityHintChanged" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| net_register_hint_changed(&shared, args, memory),
                ),
                "XNetworkingUnregisterConnectivityHintChanged" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(net_unregister_hint_changed(&shared, args)),
                ),
                _ => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            };
            vtable.push(expose(registry, NETWORKING_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.networking.vtable = vtable;
        Ok(())
    }

    /// Bind the display HDR class's 5 slots: slot 4 answers SDR-disabled
    /// (2); slot 3 has no local model and stays an error stub.
    fn bind_display_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 2] = ["XDisplaySlot3", "XDisplayTryEnableHdr"];
        if registry.is_image_provider(DISPLAY_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(DISPLAY_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(DISPLAY_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, DISPLAY_SLOTS, &mut vtable)?;
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XDisplayTryEnableHdr" => registry.register_with_status(
                    DISPLAY_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(display_try_enable_hdr(&shared, args)),
                ),
                _ => registry.register_with_status(
                    DISPLAY_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            };
            vtable.push(expose(registry, DISPLAY_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.display.vtable = vtable;
        Ok(())
    }

    /// Bind the accessibility/speech class's 22 slots. No voice is installed
    /// in Xenora's model: enumeration answers `S_OK` and never invokes its
    /// callback, synthesizer/stream handles are opaque sentinels that every
    /// later call accepts and ignores, and streams report one silent 44-byte
    /// WAVE. Closed-captions/high-contrast/speech-to-text slots stay
    /// `E_NOTIMPL` stubs, as in the reference model.
    fn bind_speech_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 19] = [
            "XSpeechSlot3",
            "XSpeechSlot4",
            "XSpeechSlot5",
            "XSpeechSlot6",
            "XSpeechSlot7",
            "XSpeechEnumerateVoices",
            "XSpeechCreateSynthesizer",
            "XSpeechCloseSynthesizer",
            "XSpeechSetDefaultVoice",
            "XSpeechSetCustomVoice",
            "XSpeechCreateStream",
            "XSpeechCloseStream",
            "XSpeechGetStreamSize",
            "XSpeechGetStreamData",
            "XSpeechSlot17",
            "XSpeechSlot18",
            "XSpeechSlot19",
            "XSpeechSlot20",
            "XSpeechCreateStreamSsml",
        ];
        if registry.is_image_provider(SPEECH_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(SPEECH_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(SPEECH_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, SPEECH_SLOTS, &mut vtable)?;
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XSpeechEnumerateVoices" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(speech_enumerate_voices(&shared, args)),
                ),
                "XSpeechCreateSynthesizer" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| {
                        speech_write_handle(&shared, args, memory, SPEECH_SYNTHESIZER, false)
                    },
                ),
                "XSpeechCreateStream" | "XSpeechCreateStreamSsml" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| {
                        speech_write_handle(&shared, args, memory, SPEECH_STREAM, true)
                    },
                ),
                "XSpeechCloseSynthesizer"
                | "XSpeechCloseStream"
                | "XSpeechSetDefaultVoice"
                | "XSpeechSetCustomVoice" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(speech_accept(&shared, args)),
                ),
                "XSpeechGetStreamSize" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| speech_stream_size(&shared, args, memory),
                ),
                "XSpeechGetStreamData" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| speech_stream_data(&shared, args, memory),
                ),
                _ => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            };
            vtable.push(expose(registry, SPEECH_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.speech.vtable = vtable;
        Ok(())
    }

    /// Bind one of the newer classes: shared `IUnknown` slots plus slots
    /// `3..total_slots`, each registered by `register_slot` (which receives
    /// the slot index; reference-model names and offsets go in its match).
    /// Slot registry names are internal (`{prefix}{index}`), like the
    /// `XPackageSlot*` gaps above; only the vtable positions are guest-visible.
    fn bind_new_class_slots<F>(
        &self,
        registry: &mut ImportRegistry,
        module: &'static str,
        prefix: &'static str,
        total_slots: usize,
        class: InterfaceClass,
        mut register_slot: F,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&mut ImportRegistry, usize, &str, Arc<Mutex<Inner>>) -> Result<(), &'static str>,
    {
        if registry.is_image_provider(module) {
            return Err("interface slot ownership conflict");
        }
        for slot in 3..total_slots {
            if registry.has_binding(module, &format!("{prefix}{slot}")) {
                return Err("interface slot ownership conflict");
            }
        }
        for name in ["QueryInterface", "AddRef", "Release"] {
            if registry.has_binding(module, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(total_slots);
        self.register_iunknown_slots(registry, module, &mut vtable)?;
        for slot in 3..total_slots {
            let name = format!("{prefix}{slot}");
            let shared = Arc::clone(&self.inner);
            register_slot(registry, slot, &name, shared)?;
            vtable.push(expose(registry, module, &name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        match class {
            InterfaceClass::Threading => inner.threading.vtable = vtable,
            InterfaceClass::User => inner.user.vtable = vtable,
            InterfaceClass::Storage => inner.storage.vtable = vtable,
            InterfaceClass::Package => inner.package.vtable = vtable,
            InterfaceClass::Networking => inner.networking.vtable = vtable,
            InterfaceClass::Display => inner.display.vtable = vtable,
            InterfaceClass::Speech => inner.speech.vtable = vtable,
            InterfaceClass::System => inner.system.vtable = vtable,
            InterfaceClass::Analytics => inner.analytics.vtable = vtable,
            InterfaceClass::GameUi => inner.gameui.vtable = vtable,
            InterfaceClass::GameSave => inner.gamesave.vtable = vtable,
            InterfaceClass::Store => inner.store.vtable = vtable,
            InterfaceClass::GameTitle => inner.game_title.vtable = vtable,
            InterfaceClass::GameFeatures => inner.game_features.vtable = vtable,
            InterfaceClass::GameInvites => inner.game_invites.vtable = vtable,
            InterfaceClass::GameEvents => inner.game_events.vtable = vtable,
            InterfaceClass::DisplayShell => inner.display_shell.vtable = vtable,
            InterfaceClass::DisplayCapture => inner.display_capture.vtable = vtable,
            InterfaceClass::UserGamertag => inner.user_gamertag.vtable = vtable,
            InterfaceClass::UserDevice => inner.user_device.vtable = vtable,
        }
        Ok(())
    }

    fn bind_system_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slots 3/4/5 (0x18/0x20/0x28): console id, sandbox, device id —
        // fixed offline strings in the reference model. The 2026 interface
        // calls the same three slots.
        self.bind_new_class_slots(
            registry,
            SYSTEM_SLOTS,
            "XSystemSlot",
            SYSTEM_VTABLE_SLOTS,
            InterfaceClass::System,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        SYSTEM_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            system_put_string(&shared, args, memory, SYSTEM_CONSOLE_ID)
                        },
                    );
                    Ok(())
                }
                4 => {
                    registry.register_with_status(
                        SYSTEM_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            system_put_string(&shared, args, memory, SYSTEM_SANDBOX_ID)
                        },
                    );
                    Ok(())
                }
                5 => {
                    registry.register_with_status(
                        SYSTEM_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            system_put_string(&shared, args, memory, SYSTEM_DEVICE_ID)
                        },
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, SYSTEM_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_analytics_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): analytics info into the caller's buffer.
        self.bind_new_class_slots(
            registry,
            ANALYTICS_SLOTS,
            "XAnalyticsSlot",
            ANALYTICS_VTABLE_SLOTS,
            InterfaceClass::Analytics,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        ANALYTICS_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| analytics_info(&shared, args, memory),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, ANALYTICS_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_gameui_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slots 7/8 (0x38/0x40): profile card completes at once (nothing to
        // show) and its result is the block status. Slots 11-13
        // (0x58/0x60/0x68): player picker — no host dialog, so the picker
        // completes at once with Xenora's one signed-in offline user as
        // the sole picked player (the thunk table's Async/ResultCount/
        // Result order at these offsets). Slots 17-19 (0x88/0x90/0x98):
        // text entry — Xenora shows no host dialog, so entry completes
        // `E_ABORT` (cancelled), as a dismissed dialog does in the
        // reference model. All other dialog slots stay stubs.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        self.bind_new_class_slots(
            registry,
            GAMEUI_SLOTS,
            "XGameUiSlot",
            GAMEUI_VTABLE_SLOTS,
            InterfaceClass::GameUi,
            |registry, slot, name, shared| match slot {
                7 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete(&shared, &state_ref, args, memory, args.rdx)
                        },
                    );
                    Ok(())
                }
                8 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    Ok(())
                }
                11 => {
                    xuserdev_bind_line("game-ui", 11, "picker-async", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=game-ui slot=11 \
                                     op=picker-async this={:#x} block={:#x} r8={:#x} r9={:#x}",
                                    args.rcx, args.rdx, args.r8, args.r9
                                ));
                            }
                            let result = gameui_picker_begin(&shared, &state_ref, args, memory);
                            if matches!(result, Ok(0))
                                && picker_selected_offline_user(&shared, &state_ref, args.rdx)
                                && let Some(state) = state_ref.upgrade()
                            {
                                // The picker is the engagement path: the
                                // picked offline user becomes signed in and
                                // the association/change callbacks a menu
                                // registered are delivered (idempotent with
                                // the XUserAddResult trigger). A picker that
                                // selected nobody is a cancel, not engagement.
                                let (associations, changes) = state
                                    .xusers
                                    .lock()
                                    .expect("XUser state")
                                    .note_picker_selection();
                                super::super::xuser::submit_association_deliveries(
                                    &state,
                                    memory,
                                    associations,
                                );
                                super::super::xuser::submit_change_deliveries(&state, changes);
                            }
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=game-ui slot=11 \
                                     op=picker-async rc={}",
                                    xuserdev_rc(&result)
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                12 => {
                    xuserdev_bind_line("game-ui", 12, "picker-count", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=game-ui slot=12 \
                                     op=picker-count this={:#x} block={:#x} count_out={:#x}",
                                    args.rcx, args.rdx, args.r8
                                ));
                            }
                            let result = gameui_picker_count(&shared, &state_ref, args, memory);
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=game-ui slot=12 \
                                     op=picker-count rc={}",
                                    xuserdev_rc(&result)
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                13 => {
                    xuserdev_bind_line("game-ui", 13, "picker-result", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            let entry = xuserdev_claim_line();
                            let used = if entry {
                                args.get(4, memory).ok()
                            } else {
                                None
                            };
                            if entry {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=game-ui slot=13 \
                                     op=picker-result this={:#x} block={:#x} \
                                     buffer_count={:#x} buffer={:#x} used={}",
                                    args.rcx,
                                    args.rdx,
                                    args.r8,
                                    args.r9,
                                    xuserdev_opt_ptr(used)
                                ));
                            }
                            let result = gameui_picker_result(&shared, &state_ref, args, memory);
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=game-ui slot=13 \
                                     op=picker-result rc={}",
                                    xuserdev_rc(&result)
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                16 => {
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(gameui_notification_position(&shared, args)),
                    );
                    Ok(())
                }
                17 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared, &state_ref, args, memory, args.rdx, E_ABORT,
                            )
                        },
                    );
                    Ok(())
                }
                18 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| gameui_text_size(&shared, &state_ref, args, memory),
                    );
                    Ok(())
                }
                19 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            gameui_text_result(&shared, &state_ref, args, memory)
                        },
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAMEUI_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_gamesave_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // The guest PE for this title binds no named `XGameSave*` export:
        // its import table has no `xgameruntime.dll` entry and no
        // `XGameSave*` name, while the statically linked
        // `xgameruntime.lib` thunk table carries the GameSave class and
        // 2026 interface GUIDs this class serves (see the audit note on
        // `GAMESAVE_CLASS`). The private slots therefore have to reach
        // save storage themselves or the title gets the former
        // sentinel-only model: provider/container/update constants no
        // store backs, enumeration that answers `S_OK` without ever
        // invoking its callback (an empty-enumeration illusion), and
        // async read/submit/delete begins error-completing `E_NOTIMPL`.
        //
        // The slots whose identity the measured reference signatures pin
        // down (initialize 4/5, close provider 6, quota 8/9, delete
        // 11/12, container info 13, enumerate containers 14 and by-name
        // 15, create container 16, close container 17, enumerate blobs
        // 18 and by-name 19, read blob data 20, async read 21/22,
        // create update 23, close update 24, submit write/delete/update
        // 25/26/27, submit async 28/29) alias the same-named
        // `xgameruntime.dll` exports whenever a session registration
        // provides them, exactly as the threading and user classes do.
        // `register_method_alias` drops `this`, validates the interface
        // object, and copies any callback task, so one implementation —
        // the real `xenora-save` store behind the named surface — backs
        // both entry points: real provider/container/update handles
        // flow through, enumeration invokes the guest callback once per
        // real container/blob, and a read of a missing blob
        // error-completes its block and answers
        // `E_GS_BLOB_NOT_FOUND` (0x8083_0008) from the read-result slot
        // instead of `E_NOTIMPL`. Arity is the number of arguments the
        // named export consumes after `this`; for the four-argument
        // exports the fifth guest argument arrives on the stack and the
        // alias shift reads it into r9 (read-result `&count`, the
        // enumeration callbacks, the async block).
        //
        // When no named export is registered (a session that binds the
        // private surface without the standard services) the former
        // sentinel behaviour remains as the fallback: initialize/quota
        // fixed answers, opaque handles, accepted closes and
        // error-completing read/delete/submit begins. Slots whose
        // private identity is not pinned by a measured signature (3, 7,
        // 10) keep their existing stub/accepted answers.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        let guard = object_guard(&self.inner);
        self.bind_new_class_slots(
            registry,
            GAMESAVE_SLOTS,
            "XGameSaveSlot",
            GAMESAVE_VTABLE_SLOTS,
            InterfaceClass::GameSave,
            |registry, slot, name, shared| {
                // Alias `name` to the named export `target` when one is
                // registered; report whether the alias was made so the
                // caller can fall back to the sentinel handler.
                let alias = |registry: &mut ImportRegistry,
                             target: &str,
                             arity: u8|
                 -> Result<bool, &'static str> {
                    if registry.service_index(DLL, target).is_none() {
                        return Ok(false);
                    }
                    registry
                        .register_method_alias(
                            GAMESAVE_SLOTS,
                            name,
                            DLL,
                            target,
                            arity,
                            Arc::clone(&guard),
                        )
                        .map_err(|_| "interface slot registration conflict")?;
                    Ok(true)
                };
                match slot {
                    // InitializeAsync(user, config, sync, block): block is
                    // overall argument 4 (first stack slot after `this`).
                    4 => {
                        if alias(registry, "XGameSaveInitializeProviderAsync", 4)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                let block = args.get(4, memory).map_err(fault)?;
                                async_complete(&shared, &state_ref, args, memory, block)
                            },
                        );
                        Ok(())
                    }
                    5 => {
                        if alias(registry, "XGameSaveInitializeProviderResult", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                gamesave_init_result(&shared, &state_ref, args, memory)
                            },
                        );
                        Ok(())
                    }
                    6 => {
                        if alias(registry, "XGameSaveCloseProvider", 1)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    8 => {
                        if alias(registry, "XGameSaveGetRemainingQuotaAsync", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                async_complete(&shared, &state_ref, args, memory, args.r8)
                            },
                        );
                        Ok(())
                    }
                    9 => {
                        if alias(registry, "XGameSaveGetRemainingQuotaResult", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                gamesave_quota_result(&shared, &state_ref, args, memory)
                            },
                        );
                        Ok(())
                    }
                    // Create-container `(this, provider, name, &out)` and
                    // create-update `(this, container, display, &out)` put the
                    // out-pointer in r9 (victory-bygone `xgamesave.rs`
                    // `create_container`/`create_update` signatures). Writing
                    // to r8 overwrote the guest's name/display string with the
                    // sentinel handle and left `*out` untouched, corrupting
                    // the container the title then enumerated/wrote by name.
                    // The alias drops `this`, so the named export sees the
                    // same three arguments and writes through the same r9
                    // out-pointer with a real handle.
                    16 => {
                        if alias(registry, "XGameSaveCreateContainer", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                write_opaque_handle(
                                    &shared,
                                    args,
                                    memory,
                                    GAMESAVE_CONTAINER_HANDLE,
                                    args.r9,
                                )
                            },
                        );
                        Ok(())
                    }
                    23 => {
                        if alias(registry, "XGameSaveCreateUpdate", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                write_opaque_handle(
                                    &shared,
                                    args,
                                    memory,
                                    GAMESAVE_UPDATE_HANDLE,
                                    args.r9,
                                )
                            },
                        );
                        Ok(())
                    }
                    // Async begins whose block position the reference model's
                    // signatures pin down: delete (provider, name, block) =>
                    // r9; read (container, names, count, block) => first
                    // stack argument; submit (update, block) => r8. Each
                    // error-completes E_NOTIMPL in the fallback; the result
                    // slots (12/22/29) take `(this, block)` and report the
                    // stored status. Aliased, the begin runs the named
                    // operation against the real store: a missing blob
                    // completes the read block with `E_GS_BLOB_NOT_FOUND`
                    // for the result slot instead of `E_NOTIMPL`.
                    11 => {
                        if alias(registry, "XGameSaveDeleteContainerAsync", 3)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                async_complete_with(
                                    &shared, &state_ref, args, memory, args.r9, E_NOTIMPL,
                                )
                            },
                        );
                        Ok(())
                    }
                    12 => {
                        if alias(registry, "XGameSaveDeleteContainerResult", 1)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                        );
                        Ok(())
                    }
                    21 => {
                        if alias(registry, "XGameSaveReadBlobDataAsync", 4)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                let block = args.get(4, memory).map_err(fault)?;
                                async_complete_with(
                                    &shared, &state_ref, args, memory, block, E_NOTIMPL,
                                )
                            },
                        );
                        Ok(())
                    }
                    22 => {
                        if alias(registry, "XGameSaveReadBlobDataResult", 4)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                        );
                        Ok(())
                    }
                    28 => {
                        if alias(registry, "XGameSaveSubmitUpdateAsync", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                async_complete_with(
                                    &shared, &state_ref, args, memory, args.r8, E_NOTIMPL,
                                )
                            },
                        );
                        Ok(())
                    }
                    29 => {
                        if alias(registry, "XGameSaveSubmitUpdateResult", 1)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                        );
                        Ok(())
                    }
                    // Container-info and blob enumeration slots
                    // (13/14/15, 18/19): the named exports are callback
                    // tasks, and `register_method_alias` copies the task,
                    // so the guest callback runs once per real entry
                    // instead of the former accepted-and-silent `S_OK`.
                    // The measured reference vtable order is
                    // EnumerateBlobInfo at 18 and its by-name form at 19.
                    13 => {
                        if alias(registry, "XGameSaveGetContainerInfo", 4)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    14 => {
                        if alias(registry, "XGameSaveEnumerateContainerInfo", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    15 => {
                        if alias(registry, "XGameSaveEnumerateContainerInfoByName", 4)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    18 => {
                        if alias(registry, "XGameSaveEnumerateBlobInfo", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    19 => {
                        if alias(registry, "XGameSaveEnumerateBlobInfoByName", 4)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    // 20 read blob data: `(container, names, &count,
                    // capacity, output)`; the named export takes all five.
                    // 25/26/27 submit-write/delete/update on the update
                    // handle: the measured reference vtable order, proved
                    // against the Wine reference launcher's `xgamesave.rs` vtable. Without the
                    // aliases slot 25 hit the default stub, which checks
                    // the real save handle as if it were an interface
                    // object and answers E_INVALIDARG, aborting the
                    // title's save.
                    20 => {
                        if alias(registry, "XGameSaveReadBlobData", 5)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    25 => {
                        if alias(registry, "XGameSaveSubmitBlobWrite", 4)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    26 => {
                        if alias(registry, "XGameSaveSubmitBlobDelete", 2)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    27 => {
                        if alias(registry, "XGameSaveSubmitUpdate", 1)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    // 17 close container, 24 close update: aliased, they
                    // release the real store handle; fallback accepts.
                    17 => {
                        if alias(registry, "XGameSaveCloseContainer", 1)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    24 => {
                        if alias(registry, "XGameSaveCloseUpdate", 1)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    _ => {
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                }
            },
        )
    }

    fn bind_store_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Fixed answers only: context creation (opaque sentinel), the close
        // slots, empty product enumeration (`S_OK`, no callback; page two
        // is an illegal call), and the licence-changed registrations
        // (token only; licences never change here). Catalog, consumables,
        // purchase/update pages, licences and identifiers stay stubs.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        self.bind_new_class_slots(
            registry,
            STORE_SLOTS,
            "XStoreSlot",
            STORE_VTABLE_SLOTS,
            InterfaceClass::Store,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            write_opaque_handle(
                                &shared,
                                args,
                                memory,
                                STORE_CONTEXT_HANDLE,
                                args.r8,
                            )
                        },
                    );
                    Ok(())
                }
                15 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                16 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_false(&shared, args)),
                    );
                    Ok(())
                }
                17 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared,
                                &state_ref,
                                args,
                                memory,
                                args.r8,
                                E_ILLEGAL_METHOD_CALL,
                            )
                        },
                    );
                    Ok(())
                }
                66 | 68 => {
                    // RegisterForLicenceChanged / package-licence-lost:
                    // (this, context, queue, ctx, callback, &token).
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_token_at(&shared, args, memory, 5),
                    );
                    Ok(())
                }
                67 | 69 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_unregister(&shared, args)),
                    );
                    Ok(())
                }
                // 4 close context, 19 close query, 23 close licence.
                4 | 19 | 23 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, STORE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_title_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): title id (synthetic session value). Slot 4 is
        // launch-new-game, which relaunches the host process in the
        // reference model; Xenora never does that, so it stays a stub.
        self.bind_new_class_slots(
            registry,
            GAME_TITLE_SLOTS,
            "XGameTitleSlot",
            GAME_TITLE_VTABLE_SLOTS,
            InterfaceClass::GameTitle,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_TITLE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| game_title_id(&shared, args, memory),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_TITLE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_features_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        self.bind_new_class_slots(
            registry,
            GAME_FEATURES_SLOTS,
            "XGameFeaturesSlot",
            GAME_FEATURES_VTABLE_SLOTS,
            InterfaceClass::GameFeatures,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_FEATURES_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(game_feature_available(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_FEATURES_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_invites_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Register/unregister for invite-received: token only, the callback
        // never runs (no invite arrives offline).
        self.bind_new_class_slots(
            registry,
            GAME_INVITES_SLOTS,
            "XGameInvitesSlot",
            GAME_INVITES_VTABLE_SLOTS,
            InterfaceClass::GameInvites,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_INVITES_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_token_at(&shared, args, memory, 4),
                    );
                    Ok(())
                }
                4 => {
                    registry.register_with_status(
                        GAME_INVITES_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_unregister(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_INVITES_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_events_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): write-event — accepted and dropped, as offline.
        self.bind_new_class_slots(
            registry,
            GAME_EVENTS_SLOTS,
            "XGameEventsSlot",
            GAME_EVENTS_VTABLE_SLOTS,
            InterfaceClass::GameEvents,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_EVENTS_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_EVENTS_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_display_shell_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): launch URI — no store/browser/console app exists
        // here, so not-supported, as in the reference model. Slot 4
        // (0x20): acquire display deferral — an opaque sentinel instead of
        // a host power request (shortcut: no host display is held).
        // Slot 5 (0x28): close deferral, accepted.
        self.bind_new_class_slots(
            registry,
            DISPLAY_SHELL_SLOTS,
            "XDisplayShellSlot",
            DISPLAY_SHELL_VTABLE_SLOTS,
            InterfaceClass::DisplayShell,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        DISPLAY_SHELL_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_not_supported(&shared, args)),
                    );
                    Ok(())
                }
                4 => {
                    registry.register_with_status(
                        DISPLAY_SHELL_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            write_opaque_handle(
                                &shared,
                                args,
                                memory,
                                DISPLAY_DEFERRAL_HANDLE,
                                args.rdx,
                            )
                        },
                    );
                    Ok(())
                }
                5 => {
                    registry.register_with_status(
                        DISPLAY_SHELL_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, DISPLAY_SHELL_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_display_capture_slots(
        &self,
        registry: &mut ImportRegistry,
    ) -> Result<(), &'static str> {
        // Slot 5 (0x28): take screenshot — capture is unavailable here, so
        // not-supported, as in the reference model. Slots 3/4 (diagnostic
        // screenshot/clip) stay stubs there too.
        self.bind_new_class_slots(
            registry,
            DISPLAY_CAPTURE_SLOTS,
            "XDisplayCaptureSlot",
            DISPLAY_CAPTURE_VTABLE_SLOTS,
            InterfaceClass::DisplayCapture,
            |registry, slot, name, shared| match slot {
                5 => {
                    registry.register_with_status(
                        DISPLAY_CAPTURE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_not_supported(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, DISPLAY_CAPTURE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_user_gamertag_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): `XUserGetGamertag` — alias the same-named
        // `xgameruntime.dll` export when a session registration provides
        // it (arity 5 after `this`, as in `USER_ALIASES`); otherwise an
        // error stub. The guard keeps the gamertag object authoritative.
        self.bind_new_class_slots(
            registry,
            USER_GAMERTAG_SLOTS,
            "XUserGamertagSlot",
            USER_GAMERTAG_VTABLE_SLOTS,
            InterfaceClass::UserGamertag,
            |registry, slot, name, shared| match slot {
                3 if registry.service_index(DLL, "XUserGetGamertag").is_some() => {
                    let guard = object_guard(&shared);
                    registry
                        .register_method_alias(
                            USER_GAMERTAG_SLOTS,
                            name,
                            DLL,
                            "XUserGetGamertag",
                            5,
                            guard,
                        )
                        .map_err(|_| "interface slot registration conflict")?;
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, USER_GAMERTAG_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_user_device_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slots 3-5 (0x18/0x20/0x28) of the reference device vtable:
        // find-user-for-device (any device pairs with the offline
        // signed-in user, as on the reference "press A" screen), and
        // association-changed register/unregister. When the named
        // `XUserRegisterForDeviceAssociationChanged` export is
        // registered (the standard services), slots 4/5 alias it and
        // its unregister companion exactly as the gamertag slot above
        // aliases `XUserGetGamertag`: `register_method_alias` drops
        // `this`, so the named handler stores `(queue, context,
        // callback)` in the `XUsers` association registry and the
        // callback is queued `(context, change)` when a noted device
        // is associated at sign-in. Without the named exports the
        // former token-only fallback remains (its callback never
        // runs). The reference vtable has no duplicate/close/compare
        // slots — those are the main user vtable's slots 3-5, already
        // served by the user class above.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        self.bind_new_class_slots(
            registry,
            USER_DEVICE_SLOTS,
            "XUserDeviceSlot",
            USER_DEVICE_VTABLE_SLOTS,
            InterfaceClass::UserDevice,
            |registry, slot, name, shared| match slot {
                3 => {
                    xuserdev_bind_line("user-device", 3, "find", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        USER_DEVICE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=user-device slot=3 op=find \
                                     path=local this={:#x} device={:#x} out={:#x}",
                                    args.rcx, args.rdx, args.r8
                                ));
                            }
                            let result = user_find_for_device(&shared, &state_ref, args, memory);
                            if xuserdev_claim_line() {
                                let handle = match &result {
                                    Ok(rc) if *rc == S_OK => memory.read_u64(args.r8).map_or_else(
                                        |_| "unreadable".to_owned(),
                                        |handle| format!("{handle:#x}"),
                                    ),
                                    _ => "none".to_owned(),
                                };
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=user-device slot=3 op=find \
                                     path=local rc={} handle={}",
                                    xuserdev_rc(&result),
                                    handle
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                // Slot 4 (0x20): `(this, queue, context, callback,
                // &token)` — the named export's four arguments after
                // `this`, with `&token` on the first stack slot (the
                // fallback's `register_token_at(..., 4)` token index).
                // Aliased, the callback/context/queue reach the
                // `XUsers` association registry instead of being
                // discarded, so a title waiting on the association
                // callback is woken when its device is associated.
                // The aliased slot is served by the logging wrapper
                // around the same named handler (see
                // `register_xuserdev_aliased_slot`); a named handler
                // dispatch treats specially (context/data service)
                // keeps the true method alias, unlogged.
                4 => {
                    let named = registry
                        .binding(DLL, "XUserRegisterForDeviceAssociationChanged")
                        .filter(|handler| !handler.context_service && !handler.data_import)
                        .map(|handler| (Arc::clone(&handler.handler), handler.status));
                    if let Some((handler, status)) = named {
                        xuserdev_bind_line("user-device", 4, "register", "aliased");
                        register_xuserdev_aliased_slot(
                            registry, name, status, handler, shared, 4, 4,
                        );
                        Ok(())
                    } else if registry
                        .service_index(DLL, "XUserRegisterForDeviceAssociationChanged")
                        .is_some()
                    {
                        xuserdev_bind_line("user-device", 4, "register", "alias-unlogged");
                        let guard = object_guard(&shared);
                        registry
                            .register_method_alias(
                                USER_DEVICE_SLOTS,
                                name,
                                DLL,
                                "XUserRegisterForDeviceAssociationChanged",
                                4,
                                guard,
                            )
                            .map_err(|_| "interface slot registration conflict")?;
                        Ok(())
                    } else {
                        xuserdev_bind_line("user-device", 4, "register", "fallback");
                        registry.register_with_status(
                            USER_DEVICE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                let entry = xuserdev_claim_line();
                                let token_out = if entry {
                                    args.get(4, memory).ok()
                                } else {
                                    None
                                };
                                if entry {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=entry class=user-device slot=4 \
                                         op=register path=fallback this={:#x} queue={:#x} \
                                         context={:#x} callback={:#x} token_out={}",
                                        args.rcx,
                                        args.rdx,
                                        args.r8,
                                        args.r9,
                                        xuserdev_opt_ptr(token_out)
                                    ));
                                }
                                let result = register_token_at(&shared, args, memory, 4);
                                if xuserdev_claim_line() {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=exit class=user-device slot=4 \
                                         op=register path=fallback rc={} token={}",
                                        xuserdev_rc(&result),
                                        xuserdev_written_token(memory, token_out, &result)
                                    ));
                                }
                                result
                            },
                        );
                        Ok(())
                    }
                }
                // Slot 5 (0x28): `(this, token)`, the named unregister's
                // single argument after `this`. Aliased, it removes the
                // registration (cancelling any queued delivery) that
                // slot 4 stored, instead of leaving it live.
                5 => {
                    let named = registry
                        .binding(DLL, "XUserUnregisterForDeviceAssociationChanged")
                        .filter(|handler| !handler.context_service && !handler.data_import)
                        .map(|handler| (Arc::clone(&handler.handler), handler.status));
                    if let Some((handler, status)) = named {
                        xuserdev_bind_line("user-device", 5, "unregister", "aliased");
                        register_xuserdev_aliased_slot(
                            registry, name, status, handler, shared, 5, 1,
                        );
                        Ok(())
                    } else if registry
                        .service_index(DLL, "XUserUnregisterForDeviceAssociationChanged")
                        .is_some()
                    {
                        xuserdev_bind_line("user-device", 5, "unregister", "alias-unlogged");
                        let guard = object_guard(&shared);
                        registry
                            .register_method_alias(
                                USER_DEVICE_SLOTS,
                                name,
                                DLL,
                                "XUserUnregisterForDeviceAssociationChanged",
                                1,
                                guard,
                            )
                            .map_err(|_| "interface slot registration conflict")?;
                        Ok(())
                    } else {
                        xuserdev_bind_line("user-device", 5, "unregister", "fallback");
                        registry.register_with_status(
                            USER_DEVICE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| {
                                if xuserdev_claim_line() {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=entry class=user-device slot=5 \
                                         op=unregister path=fallback this={:#x} token={:#x}",
                                        args.rcx, args.rdx
                                    ));
                                }
                                let rc = slot_unregister(&shared, args);
                                if xuserdev_claim_line() {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=exit class=user-device slot=5 \
                                         op=unregister path=fallback rc={rc:#x}"
                                    ));
                                }
                                Ok(rc)
                            },
                        );
                        Ok(())
                    }
                }
                _ => {
                    register_stub_slot(registry, USER_DEVICE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    /// Register the shared `QueryInterface`/`AddRef`/`Release` slots under a
    /// class's slot module and append their trampolines to its vtable.
    fn register_iunknown_slots(
        &self,
        registry: &mut ImportRegistry,
        module: &str,
        vtable: &mut Vec<u64>,
    ) -> Result<(), &'static str> {
        let shared = Arc::clone(&self.inner);
        registry.register_with_status(
            module,
            "QueryInterface",
            ServiceStatus::Partial,
            move |args, _, memory| query_interface(&shared, args, memory),
        );
        vtable.push(expose(registry, module, "QueryInterface")?);
        let shared = Arc::clone(&self.inner);
        registry.register_with_status(
            module,
            "AddRef",
            ServiceStatus::Partial,
            move |args, _, memory| add_ref(&shared, args, memory),
        );
        vtable.push(expose(registry, module, "AddRef")?);
        let shared = Arc::clone(&self.inner);
        registry.register_with_status(
            module,
            "Release",
            ServiceStatus::Partial,
            move |args, _, memory| release(&shared, args, memory),
        );
        vtable.push(expose(registry, module, "Release")?);
        Ok(())
    }

    fn register_local_slot(
        &self,
        registry: &mut ImportRegistry,
        name: &'static str,
    ) -> Result<(), &'static str> {
        let shared = Arc::clone(&self.inner);
        match name {
            "XAsyncBeginAlloc" => {
                registry.register_with_status(
                    SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                );
            }
            _ => return Err("unknown interface slot"),
        }
        Ok(())
    }
}

fn alias_arity(name: &str) -> Option<u8> {
    ALIAS_ARITY
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, arity)| *arity)
}

fn user_alias_arity(name: &str) -> Option<u8> {
    USER_ALIASES
        .iter()
        .chain(USER_OPTIONAL_ALIASES.iter())
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, arity)| *arity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    const RETURN: u64 = 0x1234;

    fn setup() -> (
        Arc<ServicesState>,
        ImportRegistry,
        PrivateRuntimeApi,
        GuestMemory,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let private = register_private_runtime_exports(&mut registry, &state).unwrap();
        super::super::select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &crate::module_store::ProvisionedModuleStore::new(),
            super::super::RuntimeBackend::Synthetic,
        )
        .unwrap();
        register_standard_services(&mut registry, Arc::clone(&state));
        private.bind_interface_slots(&mut registry).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        (state, registry, private, memory)
    }

    fn call(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        name: &str,
        args: [u64; 4],
    ) -> u64 {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (registry.binding(DLL, name).unwrap().handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn acquire(registry: &ImportRegistry, memory: &mut GuestMemory) -> u64 {
        assert_eq!(
            call(
                registry,
                memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &THREADING_CLASS).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                registry,
                memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        object
    }

    /// Acquire an object for an exact class/IID byte pair, mirroring the
    /// speech test's probed-pair shape.
    fn acquire_pair(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        class: &[u8; 16],
        iid: &[u8; 16],
    ) -> u64 {
        assert_eq!(
            call(
                registry,
                memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, class).unwrap();
        memory.write_bytes(0x10010, iid).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                registry,
                memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        object
    }

    fn assert_vtable_complete(memory: &GuestMemory, object: u64, slots: usize) {
        let vtable = memory.read_u64(object).unwrap();
        assert_ne!(vtable, 0);
        for slot in 0..slots {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }
    }

    /// Dispatch one vtable slot with `this` in rcx and the given rdx/r8/r9
    /// plus first stack argument; returns rax.
    fn dispatch_slot(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        object: u64,
        slot: usize,
        rdx: u64,
        r8: u64,
        r9: u64,
        stack0: u64,
    ) -> u64 {
        dispatch_slot_stack(registry, memory, object, slot, rdx, r8, r9, &[stack0])
    }

    /// Dispatch one vtable slot with every stack argument after the shadow
    /// space (the first lands at `rsp + 40`), for methods that take more
    /// than one stack argument such as the player picker.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_slot_stack(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        object: u64,
        slot: usize,
        rdx: u64,
        r8: u64,
        r9: u64,
        stack: &[u64],
    ) -> u64 {
        let vtable = memory.read_u64(object).unwrap();
        let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();
        for (index, value) in stack.iter().enumerate() {
            memory
                .write_u64(0x10100 + 40 + index as u64 * 8, *value)
                .unwrap();
        }
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, rdx);
        cpu.set(Register::R8, r8);
        cpu.set(Register::R9, r9);
        registry.dispatch(method, &mut cpu, memory).unwrap();
        assert_eq!(cpu.rip, RETURN);
        cpu.get(Register::Rax)
    }

    /// Invoke a named `xgameruntime.dll` export handler directly with
    /// register arguments only (all named GameSave handlers used here
    /// consume at most r9). Used to seed the shared store through the
    /// named surface, as a dual-surface title would.
    fn call_named(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        name: &str,
        args: [u64; 4],
    ) -> u64 {
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (registry.binding(DLL, name).expect("named export").handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn read_guest_cstr(memory: &GuestMemory, at: u64) -> String {
        let mut bytes = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            memory
                .read_bytes(at + bytes.len() as u64, &mut byte)
                .unwrap();
            if byte[0] == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn lxxxiii_mode2_records_both_version_words_without_truncation() {
        let (_state, registry, private, mut memory) = setup();
        // Arbitrary authored values; no title-specific version constants.
        let gdk = 0x1234_5678_0000_0009u64;
        let services = 0xabcd_ef01_0000_000au64;
        assert_eq!(split_version_words(gdk), (9, 0x1234_5678));
        assert_eq!(split_version_words(services), (10, 0xabcd_ef01));
        for (name, flags, options, expected) in [
            ("InitializeApiImpl", 0, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0x12, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0x1_0000_0002, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 3, 0, ERROR_NOT_SUPPORTED),
            ("InitializeApiImplEx2", 2, 0xdead_0000, ERROR_NOT_SUPPORTED),
        ] {
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    name,
                    [gdk, services, flags, options]
                ),
                expected
            );
            assert_eq!(private.inner.lock().unwrap().refs, 0);
            assert!(private.inner.lock().unwrap().request.is_none());
        }
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [gdk, services, 2, 0]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 1);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 2,
                    gdk,
                    services,
                    mode: Some(2),
                    options: false,
                })
            );
        }
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 0);
    }

    #[test]
    fn ex2_default_options_payload_is_accepted_and_recorded() {
        let (_state, registry, private, mut memory) = setup();
        // The documented default payload shape (authored contract): words
        // 1, 0 and a zero qword at offsets 0, 4 and 8.
        memory.write_u32(0x10080, 1).unwrap();
        memory.write_u32(0x10084, 0).unwrap();
        memory.write_u64(0x10088, 0).unwrap();
        let gdk = 0x1234_5678_0000_0009u64;
        let services = 0xabcd_ef01_0000_000au64;
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [gdk, services, 2, 0x10080]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 1);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 2,
                    gdk,
                    services,
                    mode: Some(2),
                    options: true,
                })
            );
        }
        // Mode 0 with checked 32-bit versions admits the same payload.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 0, 0x10080]
            ),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 2);
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 0);
    }

    #[test]
    fn ex2_nondefault_options_payloads_are_refused_without_faulting() {
        let (_state, registry, private, mut memory) = setup();
        fn write_payload(memory: &mut GuestMemory, at: u64, w0: u32, w1: u32, w2: u64) {
            memory.write_u32(at, w0).unwrap();
            memory.write_u32(at + 4, w1).unwrap();
            memory.write_u64(at + 8, w2).unwrap();
        }
        for (w0, w1, w2) in [
            (0, 0, 0),
            (2, 0, 0),
            (1, 1, 0),
            (1, 0, 1),
            (u32::MAX, u32::MAX, u64::MAX),
        ] {
            write_payload(&mut memory, 0x10080, w0, w1, w2);
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    "InitializeApiImplEx2",
                    [10002, 7901, 2, 0x10080]
                ),
                ERROR_NOT_SUPPORTED,
                "payload {w0:#x} {w1:#x} {w2:#x}"
            );
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 0);
            assert!(inner.request.is_none());
        }
        // A payload truncated by the end of the mapped region (0x12000):
        // the third word is unreadable, so the shape is not the default.
        write_payload(&mut memory, 0x11ff0, 1, 0, 0);
        memory.write_u32(0x11ff8, 1).unwrap();
        memory.write_u32(0x11ffc, 0).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0x11ff8]
            ),
            ERROR_NOT_SUPPORTED
        );
        // An entirely unreadable options pointer is refused, not faulted.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0xdead_0000]
            ),
            ERROR_NOT_SUPPORTED
        );
        let inner = private.inner.lock().unwrap();
        assert_eq!(inner.refs, 0);
        assert!(inner.request.is_none());
    }

    #[test]
    fn init_rejection_sampling_emits_first_then_every_1024th() {
        let mut inner = Inner::default();
        let key: InitRejectionKey = (2, 10002, 7901, 3, 0, ERROR_NOT_SUPPORTED, None, None, None);
        let mut emitted = Vec::new();
        for occurrence in 1..=2049 {
            assert_eq!(inner.record_init_rejection(key), occurrence);
            if init_rejection_sampled(occurrence) {
                emitted.push(occurrence);
            }
        }
        assert_eq!(emitted, vec![1, 1024, 2048]);
        // A different payload behind the options pointer is a new first
        // occurrence, with its own count.
        let other: InitRejectionKey = (
            2,
            10002,
            7901,
            2,
            0x10080,
            ERROR_NOT_SUPPORTED,
            Some(2),
            Some(0),
            Some(0),
        );
        assert_eq!(inner.record_init_rejection(other), 1);
        assert!(init_rejection_sampled(1));
    }

    #[test]
    fn guid_trace_bytes_are_two_digit_hex() {
        // The searchable byte-list form captured runs are grepped by.
        assert_eq!(
            format_guid_bytes(&THREADING_CLASS),
            "[cb, 7d, 3b, 07, cf, 1f, 30, 40, 94, be, e3, c9, eb, 62, 34, 28]"
        );
        assert_eq!(
            format_guid_bytes(&IID_UNKNOWN),
            "[00, 00, 00, 00, 00, 00, 00, 00, c0, 00, 00, 00, 00, 00, 00, 46]"
        );
    }

    #[test]
    fn query_probe_recording_counts_each_exact_pair_separately() {
        // Sampling is once per exact (class, iid, outcome) pair: the same
        // pair counts up, a different iid or outcome starts at one again.
        let mut inner = Inner::default();
        assert_eq!(inner.record_query_probe(THREADING_CLASS, IID_UNKNOWN, 1), 1);
        assert_eq!(inner.record_query_probe(THREADING_CLASS, IID_UNKNOWN, 1), 2);
        assert_eq!(inner.record_query_probe(THREADING_CLASS, [1; 16], 1), 1);
        assert_eq!(inner.record_query_probe(THREADING_CLASS, IID_UNKNOWN, 0), 1);
    }

    #[test]
    fn initialization_is_refcounted_and_records_the_measured_pair() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [10002, 7901, 0, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 3);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 0,
                    gdk: 10002,
                    services: 7901,
                    mode: None,
                    options: false,
                })
            );
        }
        // A version wider than the measured 32-bit word is refused, not
        // truncated.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [u64::from(u32::MAX) + 1, 7901, 0, 0]
            ),
            E_INVALIDARG
        );
        assert_eq!(private.inner.lock().unwrap().refs, 3);
        for expected in [2, 1, 0] {
            assert_eq!(
                call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
                S_OK
            );
            assert_eq!(private.inner.lock().unwrap().refs, expected);
        }
        // The measured ABI answers S_OK even when nothing was initialized.
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
    }

    #[test]
    fn query_api_impl_at_the_threading_object_limit_refuses_instead_of_trapping() {
        let (_state, registry, _private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &THREADING_CLASS).unwrap();
        for _ in 0..OBJECT_LIMIT {
            memory.write_u64(0x10020, u64::MAX).unwrap();
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    "QueryApiImpl",
                    [0x10000, 0x10010, 0x10020, 0]
                ),
                S_OK
            );
            assert_ne!(memory.read_u64(0x10020).unwrap(), 0);
        }
        // The next query is a plain refusal with a zeroed output, never
        // a guest trap (the heap-map failures take the same `None` path).
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
    }

    #[test]
    fn query_api_impl_refuses_null_and_unknown_identity() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(
            call(&registry, &mut memory, "QueryApiImpl", [0, 0, 0x10020, 0]),
            ERROR_NOT_SUPPORTED
        );
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(&registry, &mut memory, "QueryApiImpl", [0, 0, 0x10020, 0]),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);

        // An unreadable output pointer faults; it is never silently dropped.
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let handler = registry
            .binding(DLL, "QueryApiImpl")
            .unwrap()
            .handler
            .clone();
        let error = handler(
            &Win64Args {
                rcx: 0x10000,
                rdx: 0x10010,
                r8: 0x9000_0000,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut memory,
        )
        .unwrap_err();
        assert!(matches!(error, ExitReason::MemoryFault(_)));

        // An uninitialized session has no interface to hand out.
        assert_eq!(private.inner.lock().unwrap().refs, 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);

        // Unknown class, then the served class with a foreign interface id.
        memory.write_bytes(0x10000, &[0x5a; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &[0x5a; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
    }

    #[test]
    fn threading_object_has_the_declared_vtable_and_refcounts() {
        let (_state, registry, private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..THREADING_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }
        assert_eq!(memory.read_u32(object + 8).unwrap(), 1);
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        // QueryInterface for the class id and for IUnknown returns the same
        // object; a foreign interface id is refused.
        memory.write_bytes(0x10030, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10040, &IID_UNKNOWN).unwrap();
        memory.write_u64(0x10050, 0).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let query = registry
            .binding(SLOTS, "QueryInterface")
            .unwrap()
            .handler
            .clone();
        for iid in [0x10030, 0x10040] {
            assert_eq!(
                query(
                    &Win64Args {
                        rcx: object,
                        rdx: iid,
                        r8: 0x10050,
                        r9: 0,
                        rsp: 0x8000
                    },
                    &mut cpu,
                    &mut memory
                )
                .unwrap(),
                S_OK
            );
            assert_eq!(memory.read_u64(0x10050).unwrap(), object);
        }
        assert_eq!(memory.read_u32(object + 8).unwrap(), 3);
        memory.write_bytes(0x10030, &[0x11; 16]).unwrap();
        assert_eq!(
            query(
                &Win64Args {
                    rcx: object,
                    rdx: 0x10030,
                    r8: 0x10050,
                    r9: 0,
                    rsp: 0x8000
                },
                &mut cpu,
                &mut memory
            )
            .unwrap(),
            E_NOINTERFACE
        );
        let release = registry.binding(SLOTS, "Release").unwrap().handler.clone();
        for expected in [2, 1, 0] {
            assert_eq!(
                release(
                    &Win64Args {
                        rcx: object,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x8000
                    },
                    &mut cpu,
                    &mut memory
                )
                .unwrap(),
                expected
            );
        }
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
        // One initialization is still held, so the module is not unloadable.
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_OK
        );
    }

    #[test]
    fn interface_slot_rejects_an_object_it_does_not_own() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        let create = memory.read_u64(vtable + 12 * 8).unwrap();

        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();
        cpu.set(Register::Rcx, object + 0x100);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x10080);
        registry.dispatch(create, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), E_INVALIDARG);
        assert_eq!(cpu.rip, RETURN);
        assert_eq!(memory.read_u64(0x10080).unwrap(), 0);
    }

    #[test]
    fn short_argument_list_faults_instead_of_zero_filling() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        // Slot 18 (XTaskQueueSubmitCallback) takes four arguments after
        // `this`, so its callback pointer arrives on the stack. Put the
        // return address in the last mapped slot so that stack argument is
        // unmapped.
        let submit = memory.read_u64(vtable + 18 * 8).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x11FF8);
        memory.write_u64(0x11FE0, RETURN).unwrap();
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        let error = registry
            .dispatch(submit, &mut cpu, &mut memory)
            .unwrap_err();
        assert!(
            matches!(error, ExitReason::MemoryFault(_)),
            "expected a fault, got {error:?}"
        );
    }

    #[test]
    fn task_queue_is_empty_reads_live_queue_state() {
        let (_state, registry, _private, mut memory) = setup();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(0x1000, &[0xc3]).unwrap();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();

        // XTaskQueueCreate(MANUAL, MANUAL, &queue).
        let create = memory.read_u64(vtable + 12 * 8).unwrap();
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x10080);
        registry.dispatch(create, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), S_OK);
        let queue = memory.read_u64(0x10080).unwrap();
        assert_ne!(queue, 0);

        let is_empty = memory.read_u64(vtable + 28 * 8).unwrap();
        let empty = |cpu: &mut CpuState, memory: &mut GuestMemory| {
            cpu.set(Register::Rsp, 0x10100);
            cpu.set(Register::Rcx, object);
            cpu.set(Register::Rdx, queue);
            cpu.set(Register::R8, 0);
            cpu.set(Register::R9, 0);
            registry.dispatch(is_empty, cpu, memory).unwrap();
            cpu.get(Register::Rax)
        };
        assert_eq!(empty(&mut cpu, &mut memory), 1);

        // XTaskQueueSubmitCallback(queue, MANUAL, 0, stub) makes it non-empty.
        let submit = memory.read_u64(vtable + 18 * 8).unwrap();
        cpu.set(Register::Rsp, 0x10100);
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, queue);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        memory.write_u64(0x10128, 0x1000).unwrap();
        registry.dispatch(submit, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), S_OK);
        assert_eq!(empty(&mut cpu, &mut memory), 0);

        // XTaskQueueDispatch(queue, MANUAL, 0) starts the guest stub.
        let dispatch = memory.read_u64(vtable + 16 * 8).unwrap();
        cpu.set(Register::Rsp, 0x10100);
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, queue);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        registry.dispatch(dispatch, &mut cpu, &mut memory).unwrap();
        // Dispatch hands control to the guest callback; the task frame
        // resumes the original caller when the callback returns. The PE
        // fixture below checks the callback actually ran and that the queue
        // became empty again.
        assert_eq!(cpu.rip, 0x1000);
    }

    #[test]
    fn unreadable_error_message_is_refused_not_replaced() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0, 0, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0x9000_0000, 0, 0]
            ),
            E_INVALIDARG
        );
        memory.write_bytes(0x10000, b"private error\0").unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0x10000, 0, 0]
            ),
            S_OK
        );
        let reports = private.inner.lock().unwrap().reports.clone();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].message, b"private error".to_vec());
    }

    #[test]
    fn authored_pe_initializes_queries_and_runs_a_queue_callback() {
        use crate::startup::{StartupLayout, run_synthetic_startup};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/runtime-private-fixture");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/build-xbox-launch.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let image = std::fs::read(out.join("authored-runtime-private.exe")).unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let private = register_private_runtime_exports(&mut registry, &state).unwrap();
        super::super::select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &crate::module_store::ProvisionedModuleStore::new(),
            super::super::RuntimeBackend::Synthetic,
        )
        .unwrap();
        register_standard_services(&mut registry, Arc::clone(&state));
        private.bind_interface_slots(&mut registry).unwrap();

        let result = run_synthetic_startup(
            &image,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            1_000_000,
        )
        .unwrap();
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(private.inner.lock().unwrap().refs, 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
    }

    #[test]
    fn user_class_adds_a_user_and_reports_signed_in_through_its_vtable() {
        let (_state, registry, private, mut memory) = setup();
        // The standard user services carry the deterministic default fixture
        // user (no host profile selection in the test environment).

        // Foreign interface on the served user class is refused; the class
        // itself and its main interface id are served.
        memory.write_bytes(0x10000, &USER_CLASS).unwrap();
        memory.write_bytes(0x10010, &[0x5a; 16]).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);

        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10010, &USER_CLASS).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..USER_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }

        let mut cpu = CpuState::new(0x1000, 0x8000);
        let slot_call = |cpu: &mut CpuState, memory: &mut GuestMemory, slot: usize| {
            let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
            cpu.set(Register::Rsp, 0x10100);
            memory.write_u64(0x10100, RETURN).unwrap();
            registry.dispatch(method, cpu, memory).unwrap();
            assert_eq!(cpu.rip, RETURN);
            cpu.get(Register::Rax)
        };

        // Slot 7 XUserAddAsync(options=1, block): completes offline.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 1);
        cpu.set(Register::R8, 0x10080);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 7), S_OK);

        // Slot 8 XUserAddResult(block, &handle).
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10080);
        cpu.set(Register::R8, 0x10090);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 8), S_OK);
        let handle = memory.read_u64(0x10090).unwrap();
        assert_ne!(handle, 0);

        // Slot 14 XUserGetState(handle, &state): signed in (0), via the named
        // export when one is registered, else the state-validated local slot.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, 0x10098);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 14), S_OK);
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);

        // Slot 14 answers signed-in (0) for ANY handle: the reference model
        // ignores the handle, so a bogus handle reads the same state.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0xdead_beef);
        cpu.set(Register::R8, 0x10098);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 14), S_OK);
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);

        // The local fallback (used when no named export is aliased) matches:
        // any handle answers signed-in, and only a null output is refused.
        assert_eq!(
            user_get_state(
                &private.inner,
                &Win64Args {
                    rcx: object,
                    rdx: 0xdead_beef,
                    r8: 0x10098,
                    r9: 0,
                    rsp: 0x10100,
                },
                &mut memory,
            )
            .unwrap(),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);
        assert_eq!(
            user_get_state(
                &private.inner,
                &Win64Args {
                    rcx: object,
                    rdx: 0xdead_beef,
                    r8: 0,
                    r9: 0,
                    rsp: 0x10100,
                },
                &mut memory,
            )
            .unwrap(),
            E_POINTER
        );

        // Slot 9 XUserGetLocalId(handle, &local_id).
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, 0x100a0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 9), S_OK);
        assert_ne!(memory.read_u64(0x100a0).unwrap(), 0);

        // Slot 5 XUserCompare(handle, handle) is the pure ordering: equal.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, handle);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 5), 0);

        // Slot 2 Release frees the user object.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 2), 0);
        assert_eq!(private.inner.lock().unwrap().user_objects.len(), 0);
    }

    #[test]
    fn speech_class_is_served_and_answers_offline() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        // The exact class/IID byte pair the title probed in the measured run.
        memory.write_bytes(0x10000, &SPEECH_CLASS).unwrap();
        memory.write_bytes(0x10010, &SPEECH_IID).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..SPEECH_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }

        let mut cpu = CpuState::new(0x1000, 0x8000);
        let slot_call = |cpu: &mut CpuState, memory: &mut GuestMemory, slot: usize| {
            let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
            cpu.set(Register::Rsp, 0x10100);
            memory.write_u64(0x10100, RETURN).unwrap();
            registry.dispatch(method, cpu, memory).unwrap();
            assert_eq!(cpu.rip, RETURN);
            cpu.get(Register::Rax)
        };

        // Slot 8 (0x40) enumerate voices: S_OK, callback never invoked.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10110);
        cpu.set(Register::R8, 0x10118);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 8), S_OK);

        // Slot 9 (0x48) create synthesizer: opaque non-null handle in rdx out.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10120);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 9), S_OK);
        assert_eq!(memory.read_u64(0x10120).unwrap(), SPEECH_SYNTHESIZER);

        // Slot 13 (0x68) create stream from text: opaque handle, words unread.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, SPEECH_SYNTHESIZER);
        cpu.set(Register::R8, 0x10130);
        cpu.set(Register::R9, 0x10128);
        assert_eq!(slot_call(&mut cpu, &mut memory, 13), S_OK);
        assert_eq!(memory.read_u64(0x10128).unwrap(), SPEECH_STREAM);

        // Slot 15 (0x78) stream size: the silent WAVE length.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, SPEECH_STREAM);
        cpu.set(Register::R8, 0x10138);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 15), S_OK);
        assert_eq!(memory.read_u64(0x10138).unwrap(), 44);

        // Slot 16 (0x80) stream data: copies the silent WAVE, reports used.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, SPEECH_STREAM);
        cpu.set(Register::R8, 44);
        cpu.set(Register::R9, 0x10140);
        memory.write_u64(0x10100 + 40, 0x10170).unwrap();
        assert_eq!(slot_call(&mut cpu, &mut memory, 16), S_OK);
        let mut wave = [0u8; 44];
        memory.read_bytes(0x10140, &mut wave).unwrap();
        assert_eq!(&wave, &SPEECH_SILENCE);
        assert_eq!(memory.read_u64(0x10170).unwrap(), 44);

        // Slot 2 Release frees the speech object.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 2), 0);
        assert_eq!(private.inner.lock().unwrap().speech_objects.len(), 0);
    }

    #[test]
    fn system_class_is_served_and_answers_fixed_identity_strings() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &SYSTEM_CLASS, &SYSTEM_IID);
        assert_vtable_complete(&memory, object, SYSTEM_VTABLE_SLOTS);
        // Slot 4 (0x20) sandbox id: "RETAIL" plus NUL, used = 7.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 7, 0x10110, 0x10118, 0),
            S_OK
        );
        let mut text = [0u8; 7];
        memory.read_bytes(0x10110, &mut text).unwrap();
        assert_eq!(&text, b"RETAIL\0");
        assert_eq!(memory.read_u64(0x10118).unwrap(), 7);
        // The 2026 interface id is served by the same object shape.
        let object_2026 = acquire_pair(&registry, &mut memory, &SYSTEM_CLASS, &SYSTEM_IID_2026);
        assert_vtable_complete(&memory, object_2026, SYSTEM_VTABLE_SLOTS);
    }

    #[test]
    fn analytics_class_is_served_and_answers_its_info_record() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &ANALYTICS_CLASS, &ANALYTICS_CLASS);
        assert_vtable_complete(&memory, object, ANALYTICS_VTABLE_SLOTS);
        // Slot 3 (0x18): returns the caller's buffer holding the record.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0x10110, 0, 0, 0),
            0x10110
        );
        assert_eq!(memory.read_u16(0x10110).unwrap(), 10);
        assert_eq!(memory.read_u16(0x10110 + 4).unwrap(), 22000);
        let mut family = [0u8; 4];
        memory.read_bytes(0x10110 + 16, &mut family).unwrap();
        assert_eq!(&family, b"Xbox");
    }

    /// The user class's change-event slots reach the same registration the
    /// named export stores (the menu's engagement path), instead of
    /// discarding the callback.
    #[test]
    fn user_change_event_slots_store_and_release_the_guest_registration() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_IID);
        assert_vtable_complete(&memory, object, USER_VTABLE_SLOTS);
        let token_out = 0x10110;
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                33,
                0,
                0xabc,
                0x5000,
                token_out
            ),
            S_OK
        );
        let token = memory.read_u64(token_out).unwrap();
        assert_ne!(token, 0);
        {
            let users = state.xusers.lock().unwrap();
            assert_eq!(users.change_registration(token), Some((0x5000, 0xabc)));
        }
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 34, token, 0, 0, 0),
            1
        );
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .change_registration(token)
                .is_none()
        );
    }

    #[test]
    fn gameui_class_is_served_and_profile_card_completes_at_once() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        assert_vtable_complete(&memory, object, GAMEUI_VTABLE_SLOTS);
        // Slot 7 (0x38) profile-card async completes S_OK; slot 8 reports it.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                7,
                0x10180,
                0,
                0x1234_5678_9abc_def0,
                0
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 8, 0x10180, 0, 0, 0),
            S_OK
        );
        // Slot 17 text entry completes cancelled (no host dialog here).
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 17, 0x10188, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 18, 0x10188, 0x10110, 0, 0),
            E_ABORT
        );
    }

    #[test]
    fn gameui_notification_position_hint_is_accepted_and_bounded() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        // Slot 16 (0x80): every documented XGameUiNotificationPositionHint
        // value is accepted. The hint has no effect because Xenora shows no
        // toast notifications, which the API documents as allowed.
        for position in 0..=5 {
            assert_eq!(
                dispatch_slot(&registry, &mut memory, object, 16, position, 0, 0, 0),
                S_OK,
                "position {position}"
            );
        }
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 16, 6, 0, 0, 0),
            E_INVALIDARG
        );
    }

    #[test]
    fn gameui_player_picker_completes_with_the_offline_user() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        assert_vtable_complete(&memory, object, GAMEUI_VTABLE_SLOTS);
        let handle = state
            .xusers
            .lock()
            .unwrap()
            .find_for_device_handle()
            .unwrap();
        assert_ne!(handle, 0);
        // Picker entries are XUIDs (compared against `XUserGetId`), not
        // the user handle find-for-device returns.
        let expected_xuid: u64 = 0x5845_4e4f_0000_0001;
        // Default fixture is the legacy profile, whose XUID derivation
        // is the literal below (synthetic_id legacy branch, local id 1).
        assert_ne!(expected_xuid, handle);
        // A menu registers for user change events before showing the
        // picker; the picker's selection is the engagement event it waits
        // for. Nothing is pending before the pick.
        let user_object = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_IID);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                user_object,
                33,
                0,
                0xabc,
                0x5000,
                0x10110
            ),
            S_OK
        );
        let change_token = memory.read_u64(0x10110).unwrap();
        assert_ne!(change_token, 0);
        assert_eq!(state.xusers.lock().unwrap().change_pending(change_token), 0);
        // Slot 11 (0x58) picker async completes at once; no player list is
        // supplied, so the request is answered for the offline user.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 11, 0x10180, 0, 0, 0),
            S_OK
        );
        // The pick signs the offline user in and queues the registered
        // change callback (`SignedInAgain`), which is what lets the menu
        // mark itself engaged.
        assert_eq!(state.xusers.lock().unwrap().change_pending(change_token), 1);
        // Slot 12 (0x60) result count: the one picked player.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 12, 0x10180, 0x10190, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10190).unwrap(), 1);
        // Slot 13 (0x68) result: buffer holds the offline user's
        // synthetic XUID (not its handle) and used reports one entry.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                13,
                0x10180,
                1,
                0x10198,
                0x101a0
            ),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10198).unwrap(), expected_xuid);
        assert_eq!(memory.read_u32(0x101a0).unwrap(), 1);
        // A zero-entry buffer writes nothing and reports zero used.
        memory.write_u64(0x10198, 0xdead_beef).unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                13,
                0x10180,
                0,
                0x10198,
                0x101a0
            ),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10198).unwrap(), 0xdead_beef);
        assert_eq!(memory.read_u32(0x101a0).unwrap(), 0);
    }

    /// The picker's selection must come from the set the title offered:
    /// confirming a XUID the title never presented would hand it a player it
    /// cannot resolve. With no offered match and no preselection the
    /// documented cancelled shape (zero results) is returned instead.
    #[test]
    fn gameui_player_picker_stays_within_the_titles_player_set() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        let offline_xuid = {
            let mut users = state.xusers.lock().unwrap();
            let handle = users.find_for_device_handle().unwrap();
            let xuid = users
                .user(handle)
                .and_then(crate::services::xuser::synthetic_id)
                .unwrap();
            users.release_handle(handle);
            xuid
        };
        // Slot 11 stack arguments: selectable count/list, preselected
        // count/list, minimum and maximum selection.
        let begin = |registry: &ImportRegistry,
                     memory: &mut GuestMemory,
                     block: u64,
                     select_count: u64,
                     select_list: u64,
                     preselected_count: u64,
                     preselected_list: u64| {
            dispatch_slot_stack(
                registry,
                memory,
                object,
                11,
                block,
                0,
                0,
                &[
                    select_count,
                    select_list,
                    preselected_count,
                    preselected_list,
                    0,
                    1,
                ],
            )
        };
        let count = |registry: &ImportRegistry, memory: &mut GuestMemory, block: u64, out: u64| {
            assert_eq!(
                dispatch_slot(registry, memory, object, 12, block, out, 0, 0),
                S_OK
            );
            memory.read_u32(out).unwrap()
        };
        let result = |registry: &ImportRegistry, memory: &mut GuestMemory, block: u64, out: u64| {
            assert_eq!(
                dispatch_slot(registry, memory, object, 13, block, 1, out + 8, out),
                S_OK
            );
            (
                memory.read_u64(out + 8).unwrap(),
                memory.read_u32(out).unwrap(),
            )
        };

        // The title offers two players, neither of them the offline user,
        // and preselects nobody: nothing is selected.
        memory.write_u64(0x10500, 0x1111).unwrap();
        memory.write_u64(0x10508, 0x2222).unwrap();
        memory.write_u64(0x10618, 0xdead_beef).unwrap();
        assert_eq!(
            begin(&registry, &mut memory, 0x10400, 2, 0x10500, 0, 0),
            S_OK
        );
        assert_eq!(count(&registry, &mut memory, 0x10400, 0x10600), 0);
        assert_eq!(
            result(&registry, &mut memory, 0x10400, 0x10610),
            (0xdead_beef, 0)
        );

        // The offline user is selected when the title offered it.
        memory.write_u64(0x10510, 0x1111).unwrap();
        memory.write_u64(0x10518, offline_xuid).unwrap();
        assert_eq!(
            begin(&registry, &mut memory, 0x10440, 2, 0x10510, 0, 0),
            S_OK
        );
        assert_eq!(count(&registry, &mut memory, 0x10440, 0x10600), 1);
        assert_eq!(
            result(&registry, &mut memory, 0x10440, 0x10610),
            (offline_xuid, 1)
        );

        // A preselection the title offered wins when the offline user is
        // absent from the list.
        memory.write_u64(0x10520, 0x1111).unwrap();
        memory.write_u64(0x10528, 0x2222).unwrap();
        memory.write_u64(0x10530, 0x2222).unwrap();
        assert_eq!(
            begin(&registry, &mut memory, 0x10480, 2, 0x10520, 1, 0x10530),
            S_OK
        );
        assert_eq!(count(&registry, &mut memory, 0x10480, 0x10600), 1);
        assert_eq!(
            result(&registry, &mut memory, 0x10480, 0x10610),
            (0x2222, 1)
        );

        // A list past the bound is refused instead of truncated.
        assert_eq!(
            begin(
                &registry,
                &mut memory,
                0x104c0,
                PICKER_MAX_PLAYERS as u64 + 1,
                0x10500,
                0,
                0
            ),
            E_INVALIDARG
        );
        // A requesting user that is not a live handle is refused too.
        assert_eq!(
            dispatch_slot_stack(
                &registry,
                &mut memory,
                object,
                11,
                0x104c0,
                0xdead,
                0,
                &[0, 0, 0, 0, 0, 1]
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn gamesave_class_is_served_with_real_provider_and_full_quota() {
        use crate::imports::{CallbackStart, CallbackStep};
        let (state, registry, _private, mut memory) = setup();
        let root = std::env::temp_dir().join(format!(
            "xenora-private-gamesave-{}-served",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        assert!(state.set_save_root(root.clone()));
        let user = state
            .xusers
            .lock()
            .unwrap()
            .find_for_device_handle()
            .unwrap();
        let object = acquire_pair(&registry, &mut memory, &GAMESAVE_CLASS, &GAMESAVE_CLASS);
        assert_vtable_complete(&memory, object, GAMESAVE_VTABLE_SLOTS);
        let object_2026 = acquire_pair(&registry, &mut memory, &GAMESAVE_CLASS, &GAMESAVE_IID_2026);
        assert_vtable_complete(&memory, object_2026, GAMESAVE_VTABLE_SLOTS);
        memory.write_bytes(0x10400, b"test-config\0").unwrap();
        // Slot 4 initialize async (user, config, sync, block on stack):
        // aliased to the named export, it opens a real provider.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, user, 0x10400, 0, 0x10180),
            S_OK
        );
        // Slot 5 initialize result hands back the real provider handle,
        // not the fallback sentinel.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, 0x10180, 0x10190, 0, 0),
            S_OK
        );
        let provider = memory.read_u64(0x10190).unwrap();
        assert_ne!(provider, 0);
        assert_ne!(provider, GAMESAVE_PROVIDER_HANDLE);
        // Slots 8/9: remaining quota is the documented quota, all free
        // for this fresh provider.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 8, provider, 0x10188, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 9, 0x10188, 0x10198, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10198).unwrap(), GAMESAVE_QUOTA_BYTES);
        // Slots 16/23: real container/update handles through the r9
        // out-pointer, never over the r8 name/display string.
        memory.write_bytes(0x101a0, b"Slot_1\0").unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                16,
                provider,
                0x101a0,
                0x101b0,
                0
            ),
            S_OK
        );
        let container = memory.read_u64(0x101b0).unwrap();
        assert_ne!(container, 0);
        assert_ne!(container, GAMESAVE_CONTAINER_HANDLE);
        let mut name = [0u8; 7];
        memory.read_bytes(0x101a0, &mut name).unwrap();
        assert_eq!(&name, b"Slot_1\0");
        memory.write_bytes(0x101a8, b"Chapter 1\0").unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x101a8,
                0x101b8,
                0
            ),
            S_OK
        );
        let update = memory.read_u64(0x101b8).unwrap();
        assert_ne!(update, 0);
        assert_ne!(update, GAMESAVE_UPDATE_HANDLE);
        let mut display = [0u8; 10];
        memory.read_bytes(0x101a8, &mut display).unwrap();
        assert_eq!(&display, b"Chapter 1\0");
        // Close slots release the real handles (24 update, 17
        // container, 6 provider).
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 24, update, 0, 0, 0),
            S_OK
        );
        // Slots 25/26/27 are submit-write/delete/update on the update
        // handle (the measured reference vtable order), and slot 20 reads
        // blob data back. Slot 25 formerly hit the default stub, which
        // checked the real save handle as an interface object and
        // answered E_INVALIDARG, aborting the title's save.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x101a8,
                0x101c8,
                0
            ),
            S_OK
        );
        let update2 = memory.read_u64(0x101c8).unwrap();
        assert_ne!(update2, 0);
        memory.write_bytes(0x101c0, b"wave101\0").unwrap();
        memory.write_bytes(0x101d0, b"payload").unwrap();
        // Slot 25 (this, update, name, data, size on stack).
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                25,
                update2,
                0x101c0,
                0x101d0,
                7
            ),
            S_OK
        );
        // Slot 27 submits the update.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 27, update2, 0, 0, 0),
            S_OK
        );
        // Slot 20 read blob data: (container, names, &count, capacity,
        // output on stack).
        memory.write_u64(0x101e0, 0x101c0).unwrap();
        memory.write_u32(0x101e8, 1).unwrap();
        memory.write_u64(0x10130, 0x10200).unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                20,
                container,
                0x101e0,
                0x101e8,
                0x1000
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x101e8).unwrap(), 1);
        assert_eq!(
            read_guest_cstr(&memory, memory.read_u64(0x10200).unwrap()),
            "wave101"
        );
        assert_eq!(memory.read_u32(0x10208).unwrap(), 7);
        let data = memory.read_u64(0x10210).unwrap();
        let mut bytes = [0u8; 7];
        memory.read_bytes(data, &mut bytes).unwrap();
        assert_eq!(&bytes, b"payload");
        // Slot 19 is enumerate-blob-by-name: the prefix selects the one
        // blob and the callback receives its info.
        memory.write_bytes(0x10280, b"wave\0").unwrap();
        match registry
            .start_callback_task(
                GAMESAVE_SLOTS,
                &ImportName::Name("XGameSaveSlot19".to_owned()),
                &Win64Args {
                    rcx: container,
                    rdx: 0x10280,
                    r8: 0,
                    r9: 0x11f00,
                    rsp: 0,
                },
                0,
                &mut memory,
                0x11f80,
            )
            .unwrap()
        {
            CallbackStart::Call {
                mut task,
                entry,
                args,
            } => {
                assert_eq!(entry, 0x11f00);
                assert_eq!(
                    read_guest_cstr(&memory, memory.read_u64(args[0]).unwrap()),
                    "wave101"
                );
                match task.resume(1, 0, &mut memory).unwrap() {
                    CallbackStep::Return(value) => assert_eq!(value, S_OK),
                    CallbackStep::Call { .. } => panic!("only one blob exists"),
                }
            }
            CallbackStart::Return(value) => panic!("enumeration must call back, got {value:#x}"),
        }
        // Slot 26 deletes a blob from another update; the update is then
        // submitted through slot 27.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x101a8,
                0x101d8,
                0
            ),
            S_OK
        );
        let update3 = memory.read_u64(0x101d8).unwrap();
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 26, update3, 0x101c0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 27, update3, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 17, container, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 6, provider, 0, 0, 0),
            S_OK
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gamesave_private_read_and_enumeration_use_the_named_store() {
        use crate::imports::{CallbackStart, CallbackStep, CallbackTask};
        let (state, registry, _private, mut memory) = setup();
        let root = std::env::temp_dir().join(format!(
            "xenora-private-gamesave-{}-read",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        assert!(state.set_save_root(root.clone()));
        let user = state
            .xusers
            .lock()
            .unwrap()
            .find_for_device_handle()
            .unwrap();
        let object = acquire_pair(&registry, &mut memory, &GAMESAVE_CLASS, &GAMESAVE_CLASS);
        // Guest strings and out-cells (region 0x10000..0x12000 is mapped).
        memory.write_bytes(0x10400, b"test-config\0").unwrap();
        memory.write_bytes(0x10440, b"slot1\0").unwrap();
        memory.write_bytes(0x10480, b"Slot One\0").unwrap();
        memory.write_bytes(0x104c0, b"player\0").unwrap();
        memory.write_bytes(0x10500, b"0123456789abcdef").unwrap();
        memory.write_bytes(0x10540, b"absent\0").unwrap();
        memory.write_bytes(0x10580, b"settings\0").unwrap();
        memory.write_bytes(0x105c0, b"ab").unwrap();
        memory.write_u64(0x10700, 0x104c0).unwrap();
        memory.write_u64(0x10720, 0x10540).unwrap();
        memory.write_u64(0x10740, 0x10580).unwrap();
        // Private initialize (4/5) and create container (16).
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, user, 0x10400, 0, 0x10180),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, 0x10180, 0x10600, 0, 0),
            S_OK
        );
        let provider = memory.read_u64(0x10600).unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                16,
                provider,
                0x10440,
                0x10608,
                0
            ),
            S_OK
        );
        let container = memory.read_u64(0x10608).unwrap();
        // Seed one blob through the named surface (the same store).
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveCreateUpdate",
                [container, 0x10480, 0x10618, 0,]
            ),
            S_OK
        );
        let update = memory.read_u64(0x10618).unwrap();
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveSubmitBlobWrite",
                [update, 0x104c0, 0x10500, 16,]
            ),
            S_OK
        );
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveSubmitUpdate",
                [update, 0, 0, 0]
            ),
            S_OK
        );
        // Private read (21/22): block on the stack at the begin, &count
        // on the stack at the result. Packed header is
        // (name ptr, size u32, data ptr) per blob.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                21,
                container,
                0x10700,
                1,
                0x10200
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                22,
                0x10200,
                4096,
                0x10800,
                0x10620
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10620).unwrap(), 1);
        let name_ptr = memory.read_u64(0x10800).unwrap();
        assert_eq!(read_guest_cstr(&memory, name_ptr), "player");
        assert_eq!(memory.read_u32(0x10808).unwrap(), 16);
        let data_ptr = memory.read_u64(0x10810).unwrap();
        let mut data = [0u8; 16];
        memory.read_bytes(data_ptr, &mut data).unwrap();
        assert_eq!(&data, b"0123456789abcdef");
        // Missing blob: the begin completes and the result answers
        // blob-not-found, never E_NOTIMPL.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                21,
                container,
                0x10720,
                1,
                0x10280
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                22,
                0x10280,
                4096,
                0x10800,
                0x10624
            ),
            E_GS_BLOB_NOT_FOUND
        );
        assert_ne!(E_GS_BLOB_NOT_FOUND, E_NOTIMPL);
        // Enumerate containers (slot 14 callback task): one real entry,
        // callback invoked with its info, continuation returns S_OK.
        let enum_args = Win64Args {
            rcx: provider,
            rdx: 0x11800,
            r8: 0x11f00,
            r9: 0,
            rsp: 0,
        };
        match registry
            .start_callback_task(
                GAMESAVE_SLOTS,
                &ImportName::Name("XGameSaveSlot14".to_owned()),
                &enum_args,
                0,
                &mut memory,
                0x11f80,
            )
            .unwrap()
        {
            CallbackStart::Call {
                mut task,
                entry,
                args,
            } => {
                assert_eq!(entry, 0x11f00);
                assert_eq!(args[1], 0x11800);
                let info_name = memory.read_u64(args[0]).unwrap();
                assert_eq!(read_guest_cstr(&memory, info_name), "slot1");
                match task.resume(1, 0, &mut memory).unwrap() {
                    CallbackStep::Return(value) => assert_eq!(value, S_OK),
                    CallbackStep::Call { .. } => panic!("only one container seeded"),
                }
            }
            CallbackStart::Return(value) => panic!("enumeration must call back, got {value:#x}"),
        }
        // Enumerate blobs (slot 18): the one seeded blob.
        let enum_blobs_args = Win64Args {
            rcx: container,
            rdx: 0x11810,
            r8: 0x11f00,
            r9: 0,
            rsp: 0,
        };
        match registry
            .start_callback_task(
                GAMESAVE_SLOTS,
                &ImportName::Name("XGameSaveSlot18".to_owned()),
                &enum_blobs_args,
                0,
                &mut memory,
                0x11f80,
            )
            .unwrap()
        {
            CallbackStart::Call {
                mut task,
                entry,
                args,
            } => {
                assert_eq!(entry, 0x11f00);
                let info_name = memory.read_u64(args[0]).unwrap();
                assert_eq!(read_guest_cstr(&memory, info_name), "player");
                assert_eq!(memory.read_u32(args[0] + 8).unwrap(), 16);
                match task.resume(1, 0, &mut memory).unwrap() {
                    CallbackStep::Return(value) => assert_eq!(value, S_OK),
                    CallbackStep::Call { .. } => panic!("only one blob seeded"),
                }
            }
            CallbackStart::Return(value) => panic!("enumeration must call back, got {value:#x}"),
        }
        // Private submit (23/28/29): create an update, seed a second
        // blob through the named write, submit through the private
        // slots, then read it back through the private read slots.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x10480,
                0x10630,
                0
            ),
            S_OK
        );
        let update2 = memory.read_u64(0x10630).unwrap();
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveSubmitBlobWrite",
                [update2, 0x10580, 0x105c0, 2,]
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 28, update2, 0x10300, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 29, 0x10300, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                21,
                container,
                0x10740,
                1,
                0x103c0
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                22,
                0x103c0,
                4096,
                0x10800,
                0x10628
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10628).unwrap(), 1);
        assert_eq!(memory.read_u32(0x10808).unwrap(), 2);
        let data_ptr = memory.read_u64(0x10810).unwrap();
        let mut data = [0u8; 2];
        memory.read_bytes(data_ptr, &mut data).unwrap();
        assert_eq!(&data, b"ab");
        // Close the container (17), then private delete (11/12) removes
        // it from the same store, and close provider (6) ends the flow.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 17, container, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                11,
                provider,
                0x10440,
                0x10380,
                0
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 12, 0x10380, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 6, provider, 0, 0, 0),
            S_OK
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stubbed_async_begins_error_complete_so_pollers_terminate() {
        let (_state, registry, _private, mut memory) = setup();

        // User slot 16 gamer-picture begin (block = r9), then its
        // size/result companions (block = rdx) report the stored error
        // instead of leaving the block pending.
        let user = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_CLASS);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 16, 0xdead_beef, 0, 0x10900, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 17, 0x10900, 0x10910, 0, 0),
            E_NOTIMPL
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 18, 0x10900, 0, 0x10910, 0),
            E_NOTIMPL
        );

        // Package slots 37/38 mount-with-UI (block = r8 at begin).
        let package = acquire_pair(&registry, &mut memory, &PACKAGE_CLASS, &PACKAGE_IID);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, package, 37, 0, 0x10940, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, package, 38, 0x10940, 0x10950, 0, 0),
            E_NOTIMPL
        );

        // GameSave async begins (delete 11, read 21, submit 28) no
        // longer belong here: they alias the named exports against the
        // real store (a missing blob answers blob-not-found, not
        // E_NOTIMPL) and are covered by
        // `gamesave_private_read_and_enumeration_use_the_named_store`.
    }

    #[test]
    fn resolve_privilege_slots_complete_at_once() {
        let (_state, registry, _private, mut memory) = setup();
        // User slots 21/22 (XUserResolvePrivilegeAsync/Result): slot
        // shape `(this, handle, options, privilege, block)` puts the
        // block on the first stack argument. The begin completes S_OK
        // (privilege 254 granted, as XUserCheckPrivilege answers) and
        // the result slot reports the stored status.
        let user = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_CLASS);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                user,
                21,
                0xdead_beef,
                0,
                254,
                0x10b00
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 22, 0x10b00, 0, 0, 0),
            S_OK
        );
    }

    #[test]
    fn store_class_is_served_with_opaque_context_and_no_more_pages() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &STORE_CLASS, &STORE_IID_2026);
        assert_vtable_complete(&memory, object, STORE_VTABLE_SLOTS);
        let durables = acquire_pair(&registry, &mut memory, &STORE_CLASS, &STORE_DURABLES_IID);
        assert_vtable_complete(&memory, durables, STORE_VTABLE_SLOTS);
        // Slot 3 (0x18) create context through the user out-pointer.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0x10110, 0, 0),
            S_OK
        );
        let context = memory.read_u64(0x10110).unwrap();
        assert_eq!(context, STORE_CONTEXT_HANDLE);
        // Slot 16 (0x80) has-more-pages: empty enumeration, false.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 16, context, 0, 0, 0),
            0
        );
    }

    #[test]
    fn game_title_class_is_served_and_reports_the_synthetic_title_id() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAME_TITLE_CLASS, &GAME_TITLE_IID);
        assert_vtable_complete(&memory, object, GAME_TITLE_VTABLE_SLOTS);
        // Slot 3 (0x18) title id.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0x10110, 0, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10110).unwrap(), SYNTHETIC_TITLE_ID);
    }

    #[test]
    fn game_features_class_is_served_and_advertises_the_reference_list() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &GAME_FEATURES_CLASS,
            &GAME_FEATURES_CLASS,
        );
        assert_vtable_complete(&memory, object, GAME_FEATURES_VTABLE_SLOTS);
        // Slot 3 (0x18) is-feature-available, reference advertising list.
        for (feature, expected) in [(5_u64, 1_u64), (13, 1), (17, 0), (20, 1), (21, 0)] {
            assert_eq!(
                dispatch_slot(&registry, &mut memory, object, 3, feature, 0, 0, 0),
                expected,
                "feature {feature}"
            );
        }
    }

    #[test]
    fn game_invites_class_is_served_and_registers_a_token() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &GAME_INVITES_CLASS,
            &GAME_INVITES_CLASS,
        );
        assert_vtable_complete(&memory, object, GAME_INVITES_VTABLE_SLOTS);
        // Slot 3 (0x18) register: token out is the first stack argument.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0, 0, 0x10110),
            S_OK
        );
        let token = memory.read_u64(0x10110).unwrap();
        assert_ne!(token, 0);
        // Slot 4 (0x20) unregister: true for a live object.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, token, 1, 0, 0),
            1
        );
    }

    #[test]
    fn game_events_class_is_served_and_accepts_written_events() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &GAME_EVENTS_CLASS,
            &GAME_EVENTS_CLASS,
        );
        assert_vtable_complete(&memory, object, GAME_EVENTS_VTABLE_SLOTS);
        // Slot 3 (0x18) write-event: accepted and dropped offline.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0, 0, 0),
            S_OK
        );
    }

    #[test]
    fn display_shell_class_is_served_and_refuses_uri_launch() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &DISPLAY_SHELL_CLASS,
            &DISPLAY_SHELL_CLASS,
        );
        assert_vtable_complete(&memory, object, DISPLAY_SHELL_VTABLE_SLOTS);
        // Slot 3 (0x18) launch URI: not-supported in this model.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0x10110, 0, 0),
            ERROR_NOT_SUPPORTED
        );
        // Slot 4 (0x20) acquire deferral: opaque handle out.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0x10110, 0, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10110).unwrap(), DISPLAY_DEFERRAL_HANDLE);
    }

    #[test]
    fn display_capture_class_is_served_and_refuses_screenshots() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &DISPLAY_CAPTURE_CLASS,
            &DISPLAY_CAPTURE_IID_2026,
        );
        assert_vtable_complete(&memory, object, DISPLAY_CAPTURE_VTABLE_SLOTS);
        // Slot 5 (0x28) take screenshot: capture unavailable here.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, 0, 0, 0, 0),
            ERROR_NOT_SUPPORTED
        );
    }

    #[test]
    fn user_gamertag_class_is_served_as_a_four_slot_object() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_GAMERTAG_IID);
        assert_vtable_complete(&memory, object, USER_GAMERTAG_VTABLE_SLOTS);
    }

    #[test]
    fn user_device_class_is_served_and_pairs_any_device_with_the_offline_user() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_DEVICE_CLASS, &USER_DEVICE_IID);
        assert_vtable_complete(&memory, object, USER_DEVICE_VTABLE_SLOTS);
        // Slot 3 (0x18) find-user-for-device: any device — here an
        // arbitrary unmapped pointer value, never dereferenced — pairs
        // with the offline user (the reference "press A" model), so the
        // out handle is written and `S_OK` returned instead of the
        // former not-found error. A repeat find returns the same
        // singleton handle, and a null out-pointer is `E_POINTER`.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                3,
                0xdead_0000,
                0x10110,
                0,
                0
            ),
            S_OK
        );
        let paired = memory.read_u64(0x10110).unwrap();
        assert_ne!(paired, 0);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0x10118, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10118).unwrap(), paired);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0, 0, 0),
            E_POINTER
        );
        // Slot 4 (0x20) register association-changed:
        // `(this, queue, context, callback, &token)`. With the named
        // export registered (the standard services in `setup`), the
        // slot aliases it, so a null callback is the named handler's
        // `E_INVALIDARG` and a real `(queue, context, callback)` is
        // stored in the `XUsers` association registry — not discarded
        // behind a token-only stub.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0, 0x10120),
            E_INVALIDARG
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0x5000, 0x10120),
            S_OK
        );
        let token = memory.read_u64(0x10120).unwrap();
        assert_ne!(token, 0);

        // The stored callback fires on association: noting a device
        // before sign-in only records it (no user to associate yet,
        // nothing queued), then the named sign-in (`XUserAddResult`)
        // associates the noted device and queues the delivery.
        let port_empty = |state: &ServicesState| {
            let mut queues = state.gdk_queues.lock().unwrap();
            let queue = queues.ensure_process_queue();
            queues.port_is_empty(queue, 1).unwrap()
        };
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .note_gamepad_device([7u8; 32])
                .is_empty()
        );
        assert!(port_empty(&state));
        let block = 0x10300;
        let output = 0x10380;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(
            call(&registry, &mut memory, "XUserAddAsync", [0, block, 0, 0]),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XUserAddResult",
                [block, output, 0, 0]
            ),
            S_OK
        );
        assert!(!port_empty(&state));

        // Slot 5 (0x28) unregister association-changed: `(this,
        // token)` aliases the named unregister, which removes the
        // registration and cancels its still-queued delivery.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, token, 0, 0, 0),
            1
        );
        assert!(port_empty(&state));
    }

    #[test]
    fn xuserdev_log_gate_accepts_only_the_literal_one() {
        assert!(xuserdev_log_value(Some(std::ffi::OsStr::new("1"))));
        assert!(!xuserdev_log_value(Some(std::ffi::OsStr::new("0"))));
        assert!(!xuserdev_log_value(Some(std::ffi::OsStr::new("true"))));
        assert!(!xuserdev_log_value(None));
    }

    /// With the `[xuserdev]` gate forced on in-process, slots 3/4/5 and
    /// game-UI slots 11-13 answer exactly as the unset-gate test above
    /// (`user_device_class_is_served_and_pairs_any_device_with_the_
    /// offline_user` and `gameui_player_picker_completes_with_the_
    /// offline_user`) expects: the logging wrappers (including the
    /// aliased-handler wrapper for slots 4/5) change no return value,
    /// written handle/token, or picker result. The env gate latches on
    /// first use process-wide, so the test drives the same atomic the
    /// gate reads instead of mutating the environment; lines go to the
    /// test capture, and the assertions are on returns only, so other
    /// tests running in parallel during the forced-on window cannot
    /// disturb them (their lines merely claim cap budget).
    #[test]
    fn xuserdev_logging_does_not_alter_slot_returns() {
        XUSERDEV_LOG_STATE.store(2, Ordering::Relaxed);
        XUSERDEV_LOG_LINES.store(0, Ordering::Relaxed);
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_DEVICE_CLASS, &USER_DEVICE_IID);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                3,
                0xdead_0000,
                0x10110,
                0,
                0
            ),
            S_OK
        );
        let paired = memory.read_u64(0x10110).unwrap();
        assert_ne!(paired, 0);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0, 0x10120),
            E_INVALIDARG
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0x5000, 0x10120),
            S_OK
        );
        let token = memory.read_u64(0x10120).unwrap();
        assert_ne!(token, 0);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, token, 0, 0, 0),
            1
        );
        let ui_object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, ui_object, 11, 0x10180, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                ui_object,
                12,
                0x10180,
                0x10190,
                0,
                0
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10190).unwrap(), 1);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                ui_object,
                13,
                0x10180,
                1,
                0x10198,
                0x101a0
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x101a0).unwrap(), 1);
        // The six bind lines (user-device 3/4/5, game-UI 11/12/13)
        // claimed at `setup()` plus entry+exit lines for every
        // dispatched call above (7 calls) claimed at least 20 lines.
        assert!(
            XUSERDEV_LOG_LINES.load(Ordering::Relaxed) >= 20,
            "logging claims were not taken"
        );
        XUSERDEV_LOG_STATE.store(1, Ordering::Relaxed);
    }
}
