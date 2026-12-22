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

