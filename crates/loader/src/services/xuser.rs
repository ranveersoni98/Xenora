// SPDX-License-Identifier: GPL-3.0-or-later

//! Local offline subset of the public GDK `XUser` API.
//!
//! The model is backed by `xenora-profile`'s deterministic synthetic local
//! users. It implements no Microsoft account, Xbox Live, network, token or
//! UI capability. Public Microsoft Learn pages are the ABI source; the local
//! user is a test fixture identity, not a real XUID.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use xenora_profile::{GamertagComponent, GuestProfileStore, LocalUserDirectory, UserHandle};

const MODULE: &str = "xgameruntime.dll";
const E_INVALIDARG: u64 = 0x8007_0057;
const E_HANDLE: u64 = 0x8007_0006;
const E_INSUFFICIENT_BUFFER: u64 = 0x8007_007A;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// The documented "no such user" failure for the find-by-id calls.
const E_USER_NOT_FOUND: u64 = 0x8924_5104;
/// The token failure the reference offline user service (larp-hle) answers:
/// the token async calls complete their block with this instead of handing
/// out a placeholder token, which titles retry against forever; the failure
/// sends them to their offline sign-in path.
const E_TOKEN_FAILURE: u64 = 0x8924_5111;
/// Size of the guest `XUserDeviceAssociationChange` record handed to an
/// association callback: the 32-byte device id, then the old and new user
/// local ids (0 is the null user).
const ASSOCIATION_CHANGE_BYTES: usize = 48;
/// `XUserChangeEvent::SignedInAgain` (`XUser.h`): the sign-in event a
/// change callback receives for a user added through `XUserAddAsync`.
/// The offline model never signs a user out or changes its profile, so
/// this is the only event it produces.
const XUSER_CHANGE_EVENT_SIGNED_IN_AGAIN: u32 = 0;
const FIRST_USER_HANDLE: u64 = 0x5553_5200_0000_0001;
const MAX_USER_HANDLES: usize = 256;
pub(super) const LEGACY_FIXTURE_KEY: &str = "local-fixture-user";

/// Documented `XSystemDeviceType` values this model can name (`XSystem.h`;
/// Microsoft Learn). Only the two Series console modes exist in Xenora's
/// registry model, so the One-family values are never produced.
const XSYSTEM_DEVICE_UNKNOWN: u64 = 0x00;
const XSYSTEM_DEVICE_XBOX_SCARLETT_LOCKHART: u64 = 0x06;
const XSYSTEM_DEVICE_XBOX_SCARLETT_ANACONDA: u64 = 0x07;

/// The console-mode value the guest registry answers for `ConsoleMode`
/// under `HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\OEM`:
/// Series S is `0x60`, Series X `0x64` (see `services/registry.rs`, which
/// owns the guest-visible value and makes the same `XENORA_CONSOLE`
/// selection).
fn console_mode_value() -> u32 {
    crate::console_profile::ConsoleProfile::from_env().console_mode()
}

/// Map the registry console mode to the documented `XSystemDeviceType`.
/// `0x60` is Series S (Lockhart), `0x64` Series X (Anaconda); any mode this
/// model does not know is `Unknown`, as the API documents.
fn system_device_type_for_console_mode(mode: u32) -> u64 {
    match mode {
        0x60 => XSYSTEM_DEVICE_XBOX_SCARLETT_LOCKHART,
        0x64 => XSYSTEM_DEVICE_XBOX_SCARLETT_ANACONDA,
        _ => XSYSTEM_DEVICE_UNKNOWN,
    }
}

fn system_device_type() -> u64 {
    system_device_type_for_console_mode(console_mode_value())
}

/// Runtime areas the reference model advertises as available, in the public
/// `XGameRuntimeFeature` enum's order (17 XThread and 21 XGameStreaming are
/// excluded there). Shared with the private GameFeatures slot
/// (`gaming_runtime::private_api`).
pub(crate) const FEATURE_AVAILABLE: [u32; 20] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 19, 20,
];

fn runtime_feature_available(feature: u64) -> u64 {
    u64::from(FEATURE_AVAILABLE.contains(&(feature as u32)))
}

fn host_user_directory() -> Option<LocalUserDirectory> {
    let Some(key) = std::env::var_os("XENORA_LOCAL_PROFILE") else {
        return Some(LocalUserDirectory::with_default_fixture());
    };
    let key = key.to_str()?;
    let root = PathBuf::from(std::env::var_os("XENORA_PROFILE_ROOT")?);
    if !root.is_absolute() {
        return None;
    }
    let store = GuestProfileStore::open_local(root, key).ok()?;
    let fixture = store.local_user_fixture(key).ok()?;
    LocalUserDirectory::new(vec![fixture]).ok()
}

pub(super) fn synthetic_id(user: &UserHandle) -> Result<u64, u64> {
    let key = user.fixture_key().map_err(|_| E_HANDLE)?;
    if key == LEGACY_FIXTURE_KEY {
        return user
            .local_id()
            .map(|local| 0x5845_4e4f_0000_0000 | local)
            .map_err(|_| E_HANDLE);
    }
    // The derivation is a pure function of the fixture key, but it is
    // recomputed on every XUserGetId/find poll; memoize by key (bounded:
    // fixture keys are a fixed, tiny set).
    static CACHE: OnceLock<Mutex<BTreeMap<String, u64>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(map) = cache.lock()
        && let Some(id) = map.get(key.as_str())
    {
        return Ok(*id);
    }
    let mut hash = Sha256::new();
    hash.update(b"xenora/local-profile-user-id/v1\0");
    hash.update(key.as_bytes());
    let digest = hash.finalize();
    // Reserve a distinct prefix for host-selected synthetic identities.
    let mut bytes = [0xd5; 8];
    bytes[1..].copy_from_slice(&digest[..7]);
    let id = u64::from_be_bytes(bytes);
    if let Ok(mut map) = cache.lock()
        && map.len() < 64
    {
        map.insert(key.to_owned(), id);
    }
    Ok(id)
}

/// One `XUserRegisterForDeviceAssociationChanged` registration. The
/// callback is invoked at most once per device for this registration:
/// when the device is noted after sign-in, when sign-in completes
/// (`XUserAddResult`) after the device was already noted, or at
/// registration time when both already happened. The change
/// record handed to it carries `old_user = 0` (no prior user) and
/// `new_user` = the signed-in local id. This deliberately departs from
/// the reference offline services (larp-hle/macbox), which never fire
/// association callbacks: a title waiting for a pad-to-user association
/// would otherwise wait forever, since the offline user set never changes.
/// The GameInput layer relies on the same fact from the other side —
/// titles mark the controller connected from this callback, not from
/// device arrival alone (see `note_gamepad_association` in
/// `gameinput_v0.rs`) — so the callback is queued (guest code never runs
/// inline) at the sign-in, device-note, and registration triggers, and
/// every trigger drops the XUser lock before submission, which queues
/// only. The live-title trace shows the registration-time trigger
/// delivering exactly once (`enumeration deliveries=1`; the earlier
/// device note, before sign-in, correctly delivered zero).
struct AssociationRegistration {
    queue: u64,
    context: u64,
    callback: u64,
    /// Guest allocations holding the 48-byte change record of each
    /// delivery queued for this registration. One record per delivery, so
    /// two pending deliveries cannot overwrite each other's callback data;
    /// all of them are cancelled and released at unregister.
    change_buffers: BTreeSet<u64>,
    /// Device ids this registration has already been told about, so each
    /// trigger point announces a device to a registration at most once.
    announced: BTreeSet<[u8; 32]>,
}

/// A queued device-association notification: where to deliver it. The
/// change record is allocated when the delivery is submitted, one per
/// delivery.
pub(crate) struct AssociationDelivery {
    queue: u64,
    callback: u64,
    context: u64,
    device_id: [u8; 32],
    old_user: u64,
    new_user: u64,
    /// Registration token, so a failed submission can clear the device
    /// from that registration's announced set and a later trigger point
    /// can announce it again instead of losing the notification.
    token: u64,
}

/// One `XUserRegisterForChangeEvent` registration. The callback runs as
/// `(context, local id, event)` on the registration's task queue when a
/// user reaches the title through `XUserAddResult`, or at registration
/// time when that already happened earlier in the session (the same
/// idempotent trigger shape the association registration uses). Only
/// `SignedInAgain` is ever produced: the offline user set never signs
/// out or changes.
struct ChangeRegistration {
    queue: u64,
    context: u64,
    callback: u64,
    /// Delivery tags of this registration's callback invocations still
    /// queued; unregister cancels exactly these.
    pending: BTreeSet<u64>,
    /// Local ids this registration was already told about, so a repeated
    /// `XUserAddAsync` for the same user does not deliver twice.
    announced: BTreeSet<u64>,
}

/// A queued `XUserChangeEventCallback` invocation
/// `(context, local id, event)`; `tag` rides in the unused fourth
/// argument so unregister can match the exact invocation.
pub(crate) struct ChangeDelivery {
    token: u64,
    tag: u64,
    queue: u64,
    callback: u64,
    context: u64,
    local_id: u64,
    event: u32,
}

/// One guest-visible user handle. Several `XUserFind*`/`Get` results can
/// refer to the same handle value, so the entry carries its own reference
/// count: each result hands out one reference and `XUserCloseHandle`
/// releases exactly one, destroying the entry only at zero.
struct UserHandleEntry {
    user: UserHandle,
    refs: u32,
}

pub(crate) struct XUsers {
    directory: Option<LocalUserDirectory>,
    handles: BTreeMap<u64, UserHandleEntry>,
    next_handle: u64,
    // Published before the async completion is scheduled, so a completion
    // routine calling XUserAddResult at once always finds its handle.
    add_results: BTreeMap<u64, Option<u64>>,
    // Registration tokens for change events. Each registration stores its
    // queue, context and callback so sign-in can deliver the documented
    // change callback to the guest.
    next_change_token: u64,
    change_callbacks: BTreeMap<u64, ChangeRegistration>,
    next_change_delivery: u64,
    // Device-association registrations, keyed by their own tokens.
    association_callbacks: BTreeMap<u64, AssociationRegistration>,
    next_association_token: u64,
    // Local id of the user handed out through XUserAddResult, once any.
    signed_in_local_id: Option<u64>,
    // The GameInput gamepad device id last noted by the input layer.
    gamepad_device_id: Option<[u8; 32]>,
}

impl Default for XUsers {
    fn default() -> Self {
        Self {
            directory: host_user_directory(),
            handles: BTreeMap::new(),
            next_handle: FIRST_USER_HANDLE,
            add_results: BTreeMap::new(),
            next_change_token: 1,
            change_callbacks: BTreeMap::new(),
            next_change_delivery: 1,
            association_callbacks: BTreeMap::new(),
            next_association_token: 1,
            signed_in_local_id: None,
            gamepad_device_id: None,
        }
    }
}

/// Capped `[xuserdev]` traces for the two association triggers that
/// live only in this module (the `XUserAddResult` sign-in and the
/// delivery submission shared by all three triggers), gated by the
/// same `XENORA_XUSERDEV_LOG=1` discriminator as the private-API slot
/// traces. The private-API wrappers cannot observe the named-export
/// sign-in path or the queue submission, and `signed_in_local_id` /
/// `gamepad_device_id` have no accessor for them, so these lines are
/// emitted here; they change no behaviour.
const XUSERDEV_ASSOC_MAX_LINES: usize = 32;
static XUSERDEV_ASSOC_LINES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn xuserdev_assoc_claim() -> bool {
    std::env::var_os("XENORA_XUSERDEV_LOG").is_some_and(|v| v == "1")
        && XUSERDEV_ASSOC_LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            < XUSERDEV_ASSOC_MAX_LINES
}

fn sign_in_trace_line(local_id: u64, device_noted: bool, deliveries: usize) -> String {
    format!(
        "[xuserdev] phase=sign-in local_id={local_id} device_noted={device_noted} deliveries={deliveries}"
    )
}

fn association_delivery_trace_line(token: u64, new_user: u64, queued: bool) -> String {
    format!(
        "[xuserdev] phase=association-delivery token={token} new_user={new_user} queued={queued}"
    )
}

fn change_delivery_trace_line(token: u64, local_id: u64, event: u32, queued: bool) -> String {
    format!(
        "[xuserdev] phase=change-delivery token={token} local_id={local_id} event={event} queued={queued}"
    )
}

impl XUsers {
    fn open_default_handle(&mut self) -> Result<u64, u64> {
        let local_id = {
            let directory = self.directory.as_ref().ok_or(E_INVALIDARG)?;
            let ids = directory.local_user_ids().map_err(|_| E_OUTOFMEMORY)?;
            ids.first().copied().ok_or(E_OUTOFMEMORY)?
        };
        self.open_handle_for_local_id(local_id)
    }

    /// The offline user a device press pairs with, for the legacy
    /// `XUserFindUserForDevice` alias and the private device class.
    ///
    /// In the reference offline model (macbox/xcl) the "press A" screen
    /// pairs *any* device to the sole signed-in offline user, so every
    /// device — recognised or not, its id value is never even
    /// dereferenced — resolves to that user instead of
    /// `E_USER_NOT_FOUND`. The signed-in user wins when sign-in already
    /// happened; before that the directory's first (default fixture) user
    /// is the user the press will pair with. An already-open handle for
    /// that user is reused (the `find_handle` singleton rule) and takes a
    /// reference, so repeated finds do not burn handles; a closed one is
    /// reopened. Only a session with no local user at all still answers
    /// `E_USER_NOT_FOUND`.
    ///
    /// The documented `XUserFindForDevice` export is stricter and uses
    /// `find_added_for_device_handle`: Microsoft documents that it cannot
    /// return a user that has not been signed in with `XUserAddAsync`.
    /// This helper deliberately keeps the pairing model for the legacy
    /// name with no switch, as the reference offline services do.
    pub(crate) fn find_for_device_handle(&mut self) -> Result<u64, u64> {
        let local_id = self.paired_local_id()?;
        self.handle_for_local_id_with_ref(local_id)
    }

    /// The documented `XUserFindForDevice` contract: only a user already
    /// added through `XUserAddAsync` (delivered by `XUserAddResult`) can be
    /// found. Before sign-in the answer is the documented not-found error,
    /// never the directory default.
    pub(crate) fn find_added_for_device_handle(&mut self) -> Result<u64, u64> {
        let local_id = self.signed_in_local_id.ok_or(E_USER_NOT_FOUND)?;
        self.handle_for_local_id_with_ref(local_id)
    }

    /// The local id a device press pairs with: the signed-in user when
    /// there is one, else the directory's first fixture user.
    fn paired_local_id(&self) -> Result<u64, u64> {
        if let Some(local_id) = self.signed_in_local_id {
            return Ok(local_id);
        }
        let directory = self.directory.as_ref().ok_or(E_USER_NOT_FOUND)?;
        directory
            .local_user_ids()
            .map_err(|_| E_USER_NOT_FOUND)?
            .first()
            .copied()
            .ok_or(E_USER_NOT_FOUND)
    }

    /// The live handle for a local user, if one is open.
    fn handle_for_local_id(&self, local_id: u64) -> Option<u64> {
        self.handles.iter().find_map(|(handle, entry)| {
            matches!(entry.user.local_id(), Ok(id) if id == local_id).then_some(*handle)
        })
    }

    /// The singleton handle for a local user, taking one reference, or a
    /// fresh handle (reference 1) when none is open.
    fn handle_for_local_id_with_ref(&mut self, local_id: u64) -> Result<u64, u64> {
        match self.handle_for_local_id(local_id) {
            Some(handle) => {
                self.acquire_handle_ref(handle)?;
                Ok(handle)
            }
            None => self.open_handle_for_local_id(local_id),
        }
    }

    /// Take one reference on a live handle.
    fn acquire_handle_ref(&mut self, handle: u64) -> Result<(), u64> {
        let entry = self.handles.get_mut(&handle).ok_or(E_HANDLE)?;
        entry.refs = entry.refs.checked_add(1).ok_or(E_OUTOFMEMORY)?;
        Ok(())
    }

    /// Release one reference. Returns the user only when this was the last
    /// reference, so the caller closes it exactly once.
    fn close_handle(&mut self, handle: u64) -> Option<UserHandle> {
        let entry = self.handles.get_mut(&handle)?;
        if entry.refs > 1 {
            entry.refs -= 1;
            return None;
        }
        self.handles.remove(&handle).map(|entry| entry.user)
    }

    /// Remove a handle regardless of its reference count, for undoing a
    /// handle this module minted but never handed out.
    fn discard_handle(&mut self, handle: u64) -> Option<UserHandle> {
        self.handles.remove(&handle).map(|entry| entry.user)
    }

    /// Release one reference taken by a find, for in-process queries that
    /// never hand the handle to the guest. The entry is destroyed only
    /// when this was its last reference.
    pub(crate) fn release_handle(&mut self, handle: u64) -> Option<UserHandle> {
        self.close_handle(handle)
    }

    fn open_handle_for_local_id(&mut self, local_id: u64) -> Result<u64, u64> {
        if self.handles.len() >= MAX_USER_HANDLES {
            return Err(E_OUTOFMEMORY);
        }
        let user = {
            let directory = self.directory.as_ref().ok_or(E_INVALIDARG)?;
            directory.user_handle(local_id).map_err(|_| E_OUTOFMEMORY)?
        };
        let handle = self.next_handle;
        self.next_handle = handle.checked_add(1).ok_or(E_OUTOFMEMORY)?;
        self.handles
            .insert(handle, UserHandleEntry { user, refs: 1 });
        Ok(handle)
    }

    /// The handle for the user named by a local ID or a synthetic XUID.
    /// An already-open matching handle wins, taking one reference, so
    /// repeated finds return the same singleton handle while it is alive;
    /// otherwise a directory user with that ID is opened. No match is the
    /// documented not-found error.
    fn find_handle(&mut self, id: u64, by_xuid: bool) -> Result<u64, u64> {
        let existing = self.handles.iter().find_map(|(handle, entry)| {
            let candidate = if by_xuid {
                synthetic_id(&entry.user)
            } else {
                entry.user.local_id().map_err(|_| E_HANDLE)
            };
            matches!(candidate, Ok(found) if found == id).then_some(*handle)
        });
        if let Some(handle) = existing {
            self.acquire_handle_ref(handle)?;
            return Ok(handle);
        }
        let local_id = {
            let directory = self.directory.as_ref().ok_or(E_USER_NOT_FOUND)?;
            let ids = directory.local_user_ids().map_err(|_| E_USER_NOT_FOUND)?;
            let mut matched = None;
            for candidate_id in ids {
                let user = directory
                    .user_handle(candidate_id)
                    .map_err(|_| E_USER_NOT_FOUND)?;
                let candidate = if by_xuid {
                    synthetic_id(&user)
                } else {
                    user.local_id().map_err(|_| E_HANDLE)
                };
                if matches!(candidate, Ok(found) if found == id) {
                    matched = Some(candidate_id);
                    break;
                }
            }
            matched.ok_or(E_USER_NOT_FOUND)?
        };
        self.open_handle_for_local_id(local_id)
    }

    pub(crate) fn user(&self, handle: u64) -> Result<&UserHandle, u64> {
        if handle == 0 {
            return Err(E_INVALIDARG);
        }
        self.handles
            .get(&handle)
            .map(|entry| &entry.user)
            .ok_or(E_HANDLE)
    }

    /// Ordering of two user handles for `XUserCompare`: by local id when
    /// both handles are live, else by raw handle value. The public API
    /// returns a 32-bit `int`, so the result is -1 (`0xFFFF_FFFF`) / 0 / 1.
    pub(crate) fn compare_handles(&self, left: u64, right: u64) -> u64 {
        let local_id = |handle: u64| {
            self.handles
                .get(&handle)
                .and_then(|entry| entry.user.local_id().ok())
        };
        let ordering = match (local_id(left), local_id(right)) {
            (Some(left), Some(right)) => left.cmp(&right),
            _ => left.cmp(&right),
        };
        match ordering {
            std::cmp::Ordering::Less => 0xFFFF_FFFF,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }

    pub(crate) fn active_runtime_resources(&self) -> usize {
        self.handles.len()
    }

    /// Deliveries needed to announce `device_id` (old user none, new user
    /// the signed-in local id) to every live registration that has not
    /// been told about this device yet. Empty before any sign-in: there
    /// is no user to associate the device with. The per-registration
    /// `announced` sets keep each trigger point idempotent — a device is
    /// announced to a registration at most once across all trigger
    /// points (`note_gamepad_device`, the `XUserAddResult` sign-in, and
    /// registration itself when both already happened).
    fn association_deliveries(&mut self, device_id: [u8; 32]) -> Vec<AssociationDelivery> {
        let Some(new_user) = self.signed_in_local_id else {
            return Vec::new();
        };
        let mut deliveries = Vec::new();
        for (&token, registration) in &mut self.association_callbacks {
            if !registration.announced.insert(device_id) {
                continue;
            }
            deliveries.push(AssociationDelivery {
                queue: registration.queue,
                callback: registration.callback,
                context: registration.context,
                device_id,
                old_user: 0,
                new_user,
                token,
            });
        }
        deliveries
    }

    /// The GameInput layer notes a gamepad device: record its id and,
    /// when a user is already signed in, announce it to live
    /// registrations. Before sign-in the id is only recorded; the
    /// sign-in trigger then announces it (see `note_signed_in`).
    pub(crate) fn note_gamepad_device(&mut self, device_id: [u8; 32]) -> Vec<AssociationDelivery> {
        self.gamepad_device_id = Some(device_id);
        self.association_deliveries(device_id)
    }

    /// A user reached the title through XUserAddResult: from now on the
    /// known gamepad device belongs to that user, so announce it to live
    /// association registrations that have not heard about it yet, and
    /// deliver the sign-in change event to live change registrations.
    fn note_signed_in(&mut self, local_id: u64) -> (Vec<AssociationDelivery>, Vec<ChangeDelivery>) {
        self.signed_in_local_id = Some(local_id);
        let deliveries = match self.gamepad_device_id {
            Some(device_id) => self.association_deliveries(device_id),
            None => Vec::new(),
        };
        let changes = self.change_deliveries(local_id, None);
        if xuserdev_assoc_claim() {
            eprintln!(
                "{}",
                sign_in_trace_line(local_id, self.gamepad_device_id.is_some(), deliveries.len())
            );
        }
        (deliveries, changes)
    }

    /// Deliveries announcing `local_id`'s sign-in to every live change
    /// registration (or only `only`, for the registration-time trigger)
    /// that has not been told about this user yet. The offline model never
    /// signs a user out, so `SignedInAgain` is the only event; a
    /// registration added after sign-in gets the same event once at
    /// registration time, mirroring the association trigger.
    fn change_deliveries(&mut self, local_id: u64, only: Option<u64>) -> Vec<ChangeDelivery> {
        let mut deliveries = Vec::new();
        let mut next = self.next_change_delivery;
        for (&token, registration) in &mut self.change_callbacks {
            if only.is_some_and(|wanted| wanted != token) {
                continue;
            }
            if !registration.announced.insert(local_id) {
                continue;
            }
            let tag = next;
            next = next.wrapping_add(1).max(1);
            registration.pending.insert(tag);
            deliveries.push(ChangeDelivery {
                token,
                tag,
                queue: registration.queue,
                callback: registration.callback,
                context: registration.context,
                local_id,
                event: XUSER_CHANGE_EVENT_SIGNED_IN_AGAIN,
            });
        }
        self.next_change_delivery = next;
        deliveries
    }

    /// The Game-UI player picker handed the title its user: mark the
    /// offline user signed in (idempotent with the `XUserAddResult`
    /// trigger) and produce the association and change deliveries, so a
    /// menu that reached its user only through the picker still receives
    /// the engagement callbacks it registered for.
    pub(crate) fn note_picker_selection(
        &mut self,
    ) -> (Vec<AssociationDelivery>, Vec<ChangeDelivery>) {
        match self.paired_local_id() {
            Ok(local_id) => self.note_signed_in(local_id),
            Err(_) => (Vec::new(), Vec::new()),
        }
    }

    /// Undo a change delivery whose submission failed, so a later trigger
    /// point can deliver it again instead of losing it.
    fn unannounce_change(&mut self, token: u64, tag: u64, local_id: u64) {
        if let Some(registration) = self.change_callbacks.get_mut(&token) {
            registration.pending.remove(&tag);
            registration.announced.remove(&local_id);
        }
    }

    /// The stored `(callback, context)` of a change registration, for the
    /// interface-slot tests; delivery stays inside this module.
    pub(crate) fn change_registration(&self, token: u64) -> Option<(u64, u64)> {
        self.change_callbacks
            .get(&token)
            .map(|registration| (registration.callback, registration.context))
    }

    /// Queued change invocations still pending for one registration.
    pub(crate) fn change_pending(&self, token: u64) -> usize {
        self.change_callbacks
            .get(&token)
            .map_or(0, |registration| registration.pending.len())
    }

    /// Undo one delivery's announced mark after its submission failed
    /// (unwritable change buffer, unknown queue, or a full port), so the
    /// next trigger point can announce the device to this registration
    /// again.
    fn unannounce(&mut self, token: u64, device_id: [u8; 32]) {
        if let Some(registration) = self.association_callbacks.get_mut(&token) {
            registration.announced.remove(&device_id);
        }
    }
}

/// Association delivery plumbing: triggers (`note_gamepad_device` after
/// sign-in, the `XUserAddResult` sign-in for an already-noted device, and
/// registration when both already happened) produce at most one delivery
/// per registration per device. Each delivery gets its own 48-byte guest
/// change record, so two deliveries still pending for one registration
/// cannot overwrite each other's callback data, and the callback is queued
/// on the registration's completion port (the process queue when the title
/// registered with none), mirroring the XAsync completion path's wakeup so
/// a dispatcher blocked on the queue change or a scheduler idle sleep
/// observes the queued callback at once. The records are owned by the
/// registration and cancelled/released at unregister. A delivery that
/// cannot be written or queued clears its announced mark (see
/// `XUsers::unannounce`) instead of silently consuming the one
/// announcement for that device and registration.
pub(super) fn submit_association_deliveries(
    state: &ServicesState,
    memory: &mut GuestMemory,
    deliveries: Vec<AssociationDelivery>,
) {
    let mut scheduled_any = false;
    for delivery in deliveries {
        let change_buffer = write_association_change_record(
            memory,
            delivery.device_id,
            delivery.old_user,
            delivery.new_user,
        );
        let Some(change_buffer) = change_buffer else {
            unannounce_delivery(state, &delivery);
            emit_association_delivery_trace(&delivery, false);
            continue;
        };
        // Record ownership before queueing so unregister can cancel the
        // exact queued record. A registration that disappeared between the
        // trigger and here is not queued for at all.
        let claimed = {
            let mut users = state.xusers.lock().expect("XUser state");
            match users.association_callbacks.get_mut(&delivery.token) {
                Some(registration) => {
                    registration.change_buffers.insert(change_buffer);
                    true
                }
                None => false,
            }
        };
        if !claimed {
            memory.release_heap_allocation(PROCESS_HEAP, change_buffer);
            emit_association_delivery_trace(&delivery, false);
            continue;
        }
        let queue = {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            if delivery.queue != 0 {
                queues.contains(delivery.queue).then_some(delivery.queue)
            } else {
                let process = queues.ensure_process_queue();
                (process != 0).then_some(process)
            }
        };
        let queued = match queue {
            Some(queue) => {
                let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
                queues
                    .schedule_association(queue, delivery.callback, delivery.context, change_buffer)
                    .is_ok()
            }
            None => false,
        };
        if queued {
            scheduled_any = true;
        } else {
            {
                let mut users = state.xusers.lock().expect("XUser state");
                if let Some(registration) = users.association_callbacks.get_mut(&delivery.token) {
                    registration.change_buffers.remove(&change_buffer);
                }
            }
            memory.release_heap_allocation(PROCESS_HEAP, change_buffer);
            unannounce_delivery(state, &delivery);
        }
        emit_association_delivery_trace(&delivery, queued);
    }
    if scheduled_any {
        state.gdk_queue_changed.notify_all();
        state.hooks.signal();
    }
}

/// Write one delivery's 48-byte change record into a fresh guest heap
/// allocation. `None` means the allocation or the write failed and nothing
/// is left allocated.
fn write_association_change_record(
    memory: &mut GuestMemory,
    device_id: [u8; 32],
    old_user: u64,
    new_user: u64,
) -> Option<u64> {
    let buffer = memory
        .map_heap_allocation(PROCESS_HEAP, ASSOCIATION_CHANGE_BYTES)
        .ok()?;
    let mut bytes = [0u8; ASSOCIATION_CHANGE_BYTES];
    bytes[..32].copy_from_slice(&device_id);
    bytes[32..40].copy_from_slice(&old_user.to_le_bytes());
    bytes[40..48].copy_from_slice(&new_user.to_le_bytes());
    if memory.write_bytes(buffer, &bytes).is_err() {
        memory.release_heap_allocation(PROCESS_HEAP, buffer);
        return None;
    }
    Some(buffer)
}

fn unannounce_delivery(state: &ServicesState, delivery: &AssociationDelivery) {
    state
        .xusers
        .lock()
        .expect("XUser state")
        .unannounce(delivery.token, delivery.device_id);
}

fn emit_association_delivery_trace(delivery: &AssociationDelivery, queued: bool) {
    if xuserdev_assoc_claim() {
        eprintln!(
            "{}",
            association_delivery_trace_line(delivery.token, delivery.new_user, queued)
        );
    }
}

/// Change-event delivery plumbing: each queued invocation is submitted to
/// the registration's task queue (the process queue when none was named)
/// with `(context, local id, event, tag)`, mirroring the association
/// submission's wakeup so a dispatcher blocked on the queue or a scheduler
/// idle sleep observes it at once. A failed submission clears the
/// registration's announced mark and pending tag, so a later trigger can
/// retry instead of silently losing the event. Unregister cancels pending
/// invocations by tag (see the unregister handler).
pub(super) fn submit_change_deliveries(state: &ServicesState, deliveries: Vec<ChangeDelivery>) {
    let mut scheduled_any = false;
    for delivery in deliveries {
        let queue = {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            if delivery.queue != 0 {
                queues.contains(delivery.queue).then_some(delivery.queue)
            } else {
                let process = queues.ensure_process_queue();
                (process != 0).then_some(process)
            }
        };
        let queued = match queue {
            Some(queue) => {
                let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
                queues
                    .schedule_user_change(
                        queue,
                        delivery.callback,
                        delivery.context,
                        delivery.local_id,
                        delivery.event,
                        delivery.tag,
                    )
                    .is_ok()
            }
            None => false,
        };
        if queued {
            scheduled_any = true;
        } else {
            state.xusers.lock().expect("XUser state").unannounce_change(
                delivery.token,
                delivery.tag,
                delivery.local_id,
            );
        }
        if xuserdev_assoc_claim() {
            eprintln!(
                "{}",
                change_delivery_trace_line(
                    delivery.token,
                    delivery.local_id,
                    delivery.event,
                    queued
                )
            );
        }
    }
    if scheduled_any {
        state.gdk_queue_changed.notify_all();
        state.hooks.signal();
    }
}

fn write_u64(memory: &mut GuestMemory, address: u64, value: u64) -> Result<(), MemoryError> {
    memory.write_u64(address, value)
}

/// Complete an offline async block terminally and inline-safely.
///
/// `complete_native_offline` publishes the operation and the block's
/// status word before it schedules any completion routine, so a routine
/// (inline or dispatched) calling the result/GetStatus path at once
/// already observes the terminal result. When scheduling that routine
/// is refused (e.g. a full completion port) the published operation is
/// retained but the queue error is returned; normalizing that case to
/// `S_OK` here keeps a title from retry-looping on the begin call: the
/// operation exists and is terminal, so polling and result retrieval
/// report `result`. A block that already held an operation, or where
/// nothing was published, keeps the underlying outcome unchanged.
fn complete_offline_terminal(
    state: &ServicesState,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
) -> Result<u64, ExitReason> {
    let had_recorded_op = super::xasync::native_offline_status(state, block) != E_INVALIDARG;
    let outcome = super::xasync::complete_native_offline(state, memory, block, result);
    match outcome {
        Ok(0) => Ok(0),
        Ok(error)
            if !had_recorded_op
                && result != E_INVALIDARG
                && error != E_INVALIDARG
                && super::xasync::native_offline_status(state, block) == result =>
        {
            Ok(0)
        }
        other => other,
    }
}

fn add_async(
    state: &ServicesState,
    memory: &mut GuestMemory,
    options: u64,
    block: u64,
) -> Result<u64, ExitReason> {
    // Options are accepted and ignored: the offline local user is added the
    // same way whatever the caller asked for.
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    // AddDefaultUserSilently can precede the first content draws. A request
    // proves neither delivery of the handle nor engagement with the UI.
    eprintln!("[xuser-add] XUserAddAsync block={block:#x} options={options:#x} phase=request");
    let handle = {
        let mut users = state.xusers.lock().expect("XUser state");
        if users.add_results.contains_key(&block) {
            return Ok(E_INVALIDARG);
        }
        let handle = match users.open_default_handle() {
            Ok(handle) => handle,
            Err(error) => return Ok(error),
        };
        // Publish the result before completing: the completion routine may
        // run as soon as completion is scheduled and call XUserAddResult,
        // which must already find the handle instead of a pending slot.
        users.add_results.insert(block, Some(handle));
        handle
    };
    // XAsync takes its own operation and queue locks. Keep those outside
    // the XUser lock, including when completion scheduling fails. The
    // terminal helper keeps the published result queryable through
    // AddResult even when the completion routine could not be queued.
    let result = complete_offline_terminal(state, memory, block, 0);
    if !matches!(result, Ok(0)) {
        let mut users = state.xusers.lock().expect("XUser state");
        users.add_results.remove(&block);
        drop(users.discard_handle(handle));
    }
    result
}

pub(super) fn register(registry: &mut ImportRegistry, state: &std::sync::Arc<ServicesState>) {
    let add = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserAddAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| add_async(&add, memory, args.rcx, args.rdx),
    );

    let add_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserAddResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let block = args.rcx;
            let output = args.rdx;
            let mut users = add_result.xusers.lock().expect("XUser state");
            let Some(&Some(handle)) = users.add_results.get(&block) else {
                return Ok(E_INVALIDARG);
            };
            write_u64(memory, output, handle).map_err(ExitReason::MemoryFault)?;
            users.add_results.remove(&block);
            eprintln!("[xuser-add] XUserAddResult block={block:#x} phase=delivered");
            // The user reached the title. If the GameInput layer already
            // noted a gamepad device, this sign-in is the trigger that
            // associates it with the user: announce it to live
            // registrations (at most once per registration). Submission
            // takes the XUser lock again on failure, so drop it first.
            let (deliveries, changes, signed_in) = match users
                .user(handle)
                .and_then(|user| user.local_id().map_err(|_| E_HANDLE))
            {
                Ok(local_id) => {
                    let (deliveries, changes) = users.note_signed_in(local_id);
                    (deliveries, changes, true)
                }
                Err(_) => (Vec::new(), Vec::new(), false),
            };
            drop(users);
            if signed_in {
                // Populate the legacy XInput slot with the same neutral
                // fallback stand-in GameInput enumerates, so the legacy
                // stack does not report ERROR_DEVICE_NOT_CONNECTED for a
                // pad the modern stack sees. Ensuring (rather than
                // publishing zeros explicitly) leaves any real host pad
                // publication untouched. Done before submitting
                // association deliveries, so a callback that polls
                // `XInputGetState` already observes the pad.
                let _ = add_result.xinput_ensure_fallback_publication();
            }
            submit_association_deliveries(&add_result, memory, deliveries);
            submit_change_deliveries(&add_result, changes);
            Ok(0)
        },
    );

    let get_id = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetId",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let users = get_id.xusers.lock().expect("XUser state");
            let id = match users.user(args.rcx).and_then(synthetic_id) {
                Ok(id) => id,
                Err(error) => return Ok(error),
            };
            drop(users);
            write_u64(memory, args.rdx, id).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let get_local = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetLocalId",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let users = get_local.xusers.lock().expect("XUser state");
            let local = match users
                .user(args.rcx)
                .and_then(|user| user.local_id().map_err(|_| E_HANDLE))
            {
                Ok(local) => local,
                Err(error) => return Ok(error),
            };
            drop(users);
            write_u64(memory, args.rdx, local).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let gamertag = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetGamertag",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let component = match args.rdx as u32 {
                0 => GamertagComponent::Classic,
                1 => GamertagComponent::Modern,
                2 => GamertagComponent::ModernSuffix,
                3 => GamertagComponent::UniqueModern,
                _ => return Ok(E_INVALIDARG),
            };
            let size = args.r8 as usize;
            let output = args.r9;
            let used = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let users = gamertag.xusers.lock().expect("XUser state");
            let text = match users
                .user(args.rcx)
                .and_then(|user| user.gamertag_string(component).map_err(|_| E_HANDLE))
            {
                Ok(text) => text,
                Err(error) => return Ok(error),
            };
            drop(users);
            let required = text.len() + 1;
            if used != 0 {
                memory
                    .write_u64(used, required as u64)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if size < required {
                return Ok(E_INSUFFICIENT_BUFFER);
            }
            if output == 0 {
                return Ok(E_INVALIDARG);
            }
            memory
                .write_bytes(output, text.as_bytes())
                .and_then(|_| memory.write_bytes(output + text.len() as u64, &[0]))
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let duplicate = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserDuplicateHandle",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let mut users = duplicate.xusers.lock().expect("XUser state");
            if users.handles.len() >= MAX_USER_HANDLES {
                return Ok(E_HANDLE);
            }
            let copied = match users
                .user(args.rcx)
                .and_then(|user| user.duplicate().map_err(|_| E_HANDLE))
            {
                Ok(user) => user,
                Err(error) => return Ok(error),
            };
            let handle = users.next_handle;
            let Some(next_handle) = handle.checked_add(1) else {
                return Ok(E_OUTOFMEMORY);
            };
            write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
            users.next_handle = next_handle;
            users.handles.insert(
                handle,
                UserHandleEntry {
                    user: copied,
                    refs: 1,
                },
            );
            Ok(0)
        },
    );

    let close = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserCloseHandle",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            let mut users = close.xusers.lock().expect("XUser state");
            if let Some(user) = users.close_handle(args.rcx) {
                user.close();
            }
            Ok(0)
        },
    );

    // Permissive probe chain for the one offline local user: signed in,
    // never a guest, every privilege granted. These answer for any handle
    // value so a title's sign-in probing never stalls on identity checks
    // the synthetic fixture cannot fail meaningfully. Token calls are the
    // exception: they fail offline (below) rather than lending the title a
    // placeholder token it would retry forever.
    registry.register_with_status(
        MODULE,
        "XUserGetState",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            // 0: signed in.
            memory
                .write_u32(args.rdx, 0)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "XUserGetIsGuest",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            memory
                .write_bytes(args.rdx, &[0])
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "XUserCheckPrivilege",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r9 == 0 {
                return Ok(E_INVALIDARG);
            }
            // Granted; deny reason 0 (none), written when a reason slot is
            // supplied in the fifth argument. Arguments: rcx user, rdx
            // options, r8 privilege, r9 has-privilege out, stack deny-reason
            // out. That is also the shape the thunk slot receives once its
            // leading `this` is dropped, so one handler serves both.
            let reason = args.get(4, memory).unwrap_or(0);
            if reason != 0 {
                memory
                    .write_u32(reason, 0)
                    .map_err(ExitReason::MemoryFault)?;
            }
            memory
                .write_bytes(args.r9, &[1])
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    // Handle ordering for the named API: the public function returns a
    // 32-bit int, -1/0/1. Two distinct handles for the same user
    // (XUserAddAsync and XUserDuplicateHandle mint fresh handle values
    // here, unlike the reference model's single static user pointer,
    // whose handles always compare equal) must compare equal, so both
    // handles resolve to their local ids when they are known live
    // handles, falling back to the raw handle ordering otherwise.
    let compare_state = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserCompare",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            Ok(compare_state
                .xusers
                .lock()
                .expect("XUser state")
                .compare_handles(args.rcx, args.rdx))
        },
    );

    let max_users = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetMaxUsers",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rcx == 0 {
                return Ok(E_INVALIDARG);
            }
            let users = max_users.xusers.lock().expect("XUser state");
            let count = users
                .directory
                .as_ref()
                .and_then(|directory| directory.local_user_ids().ok())
                .map_or(1, |ids| ids.len())
                .max(1);
            drop(users);
            memory
                .write_u32(args.rcx, count as u32)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let find_local = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserFindUserByLocalId",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let handle = {
                let mut users = find_local.xusers.lock().expect("XUser state");
                match users.find_handle(args.rcx, false) {
                    Ok(handle) => handle,
                    Err(error) => return Ok(error),
                }
            };
            write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let find_id = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserFindUserById",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let handle = {
                let mut users = find_id.xusers.lock().expect("XUser state");
                match users.find_handle(args.rcx, true) {
                    Ok(handle) => handle,
                    Err(error) => return Ok(error),
                }
            };
            write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    // Two find-for-device names share the device pairing. The documented
    // `XUserFindForDevice` is strict: Microsoft documents that it cannot
    // return a user handle to a user that has not been signed in with
    // `XUserAddAsync`. The legacy `XUserFindUserForDevice` name keeps the
    // reference offline model's press-A pairing (any device value pairs
    // with the offline user; the device id is never dereferenced) with no
    // switch, as do the private device class and the Game-UI picker.
    let find_device = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserFindUserForDevice",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let handle = {
                let mut users = find_device.xusers.lock().expect("XUser state");
                match users.find_for_device_handle() {
                    Ok(handle) => handle,
                    Err(error) => return Ok(error),
                }
            };
            write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    if !registry.has_binding(MODULE, "XUserFindForDevice") {
        let find_device = std::sync::Arc::clone(state);
        registry.register_with_status(
            MODULE,
            "XUserFindForDevice",
            ServiceStatus::Partial,
            move |args, _cpu, memory| {
                if args.rdx == 0 {
                    return Ok(E_INVALIDARG);
                }
                let handle = {
                    let mut users = find_device.xusers.lock().expect("XUser state");
                    match users.find_added_for_device_handle() {
                        Ok(handle) => handle,
                        Err(error) => return Ok(error),
                    }
                };
                write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
                Ok(0)
            },
        );
    }

    // Same permissive probe shape as GetState/GetIsGuest above: answered
    // for any handle value, 3 is the adult age group.
    registry.register_with_status(
        MODULE,
        "XUserGetAgeGroup",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            memory
                .write_u32(args.rdx, 3)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    // User change events: titles register `(queue, context, callback,
    // &token)` and are called back `(context, local id, event)` when a
    // user reaches the title through XUserAddResult (or at registration
    // when that already happened). The callback is queued on the
    // registration's task queue, never run inline, and unregister
    // cancels its still-pending invocations before returning.
    let register_change = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserRegisterForChangeEvent",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r9 == 0 || args.r8 == 0 {
                return Ok(E_INVALIDARG);
            }
            let token = {
                let mut users = register_change.xusers.lock().expect("XUser state");
                let token = users.next_change_token;
                users.next_change_token = token.wrapping_add(1).max(1);
                token
            };
            if let Err(error) = write_u64(memory, args.r9, token) {
                return Err(ExitReason::MemoryFault(error));
            }
            let deliveries = {
                let mut users = register_change.xusers.lock().expect("XUser state");
                users.change_callbacks.insert(
                    token,
                    ChangeRegistration {
                        queue: args.rcx,
                        context: args.rdx,
                        callback: args.r8,
                        pending: BTreeSet::new(),
                        announced: BTreeSet::new(),
                    },
                );
                // Registration-time trigger: a registration created after
                // the user already signed in would otherwise never hear
                // about it (the menu's engagement wait is exactly this).
                match users.signed_in_local_id {
                    Some(local_id) => users.change_deliveries(local_id, Some(token)),
                    None => Vec::new(),
                }
            };
            submit_change_deliveries(&register_change, deliveries);
            Ok(0)
        },
    );

    let unregister_change = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserUnregisterForChangeEvent",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            let removed = unregister_change
                .xusers
                .lock()
                .expect("XUser state")
                .change_callbacks
                .remove(&args.rcx);
            if let Some(registration) = removed {
                // Synchronous unregister: cancel queued invocations now, so
                // the documented bool is true (nothing is left pending)
                // whatever the guest passed for `wait`.
                let mut queues = unregister_change
                    .gdk_queues
                    .lock()
                    .expect("GDK queue handle table");
                for tag in registration.pending {
                    queues.cancel_user_change(registration.callback, tag);
                }
            }
            Ok(1)
        },
    );

    // Offline token answers, UTF-8 and UTF-16 alike: the async call begins
    // and completes its block with E_TOKEN_FAILURE, and the result calls
    // replay that recorded failure. No token or signature is fabricated:
    // a placeholder success sends titles into an endless sign-in retry,
    // while this failure takes them to their offline path. The user
    // handle is validated like the other strict user calls; the method,
    // url, headers and body pointers are never dereferenced.
    for name in [
        "XUserGetTokenAndSignatureAsync",
        "XUserGetTokenAndSignatureUtf16Async",
    ] {
        let token_state = std::sync::Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, _cpu, memory| {
                {
                    let users = token_state.xusers.lock().expect("XUser state");
                    if let Err(error) = users.user(args.rcx) {
                        return Ok(error);
                    }
                }
                // The block is the ninth argument.
                let block = args.get(8, memory).map_err(ExitReason::MemoryFault)?;
                if block == 0 {
                    return Ok(E_INVALIDARG);
                }
                complete_offline_terminal(&token_state, memory, block, E_TOKEN_FAILURE)
            },
        );
    }
    for name in [
        "XUserGetTokenAndSignatureResultSize",
        "XUserGetTokenAndSignatureUtf16ResultSize",
        "XUserGetTokenAndSignatureResult",
        "XUserGetTokenAndSignatureUtf16Result",
    ] {
        let token_state = std::sync::Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, _cpu, _memory| {
                Ok(super::xasync::native_offline_status(&token_state, args.rcx))
            },
        );
    }

    // Device association: titles register `(queue, context, callback,
    // &token)` here. The callback is invoked at most once per device per
    // registration: when a device is noted after sign-in, when sign-in
    // follows an already-noted device, or right here at registration
    // when both already happened (see `XUsers::association_deliveries`).
    // Each delivery allocates its own change record; the registration
    // owns them and releases them at unregister.
    let register_association = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserRegisterForDeviceAssociationChanged",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r9 == 0 || args.r8 == 0 {
                return Ok(E_INVALIDARG);
            }
            let token = {
                let mut users = register_association.xusers.lock().expect("XUser state");
                let token = users.next_association_token;
                users.next_association_token = token.wrapping_add(1).max(1);
                token
            };
            if let Err(error) = write_u64(memory, args.r9, token) {
                return Err(ExitReason::MemoryFault(error));
            }
            let deliveries = {
                let mut users = register_association.xusers.lock().expect("XUser state");
                users.association_callbacks.insert(
                    token,
                    AssociationRegistration {
                        queue: args.rcx,
                        context: args.rdx,
                        callback: args.r8,
                        change_buffers: BTreeSet::new(),
                        announced: BTreeSet::new(),
                    },
                );
                // Registration-time trigger: a registration created after
                // the device was noted and the user signed in would
                // otherwise receive nothing until a re-note. The shared
                // announced set makes this fire at most once, and the
                // already-announced registrations produce nothing.
                match users.gamepad_device_id {
                    Some(device_id) => users.association_deliveries(device_id),
                    None => Vec::new(),
                }
            };
            submit_association_deliveries(&register_association, memory, deliveries);
            Ok(0)
        },
    );

    let unregister_association = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserUnregisterForDeviceAssociationChanged",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let removed = {
                let mut users = unregister_association.xusers.lock().expect("XUser state");
                users.association_callbacks.remove(&args.rcx)
            };
            if let Some(registration) = removed {
                // Cancel queued deliveries before releasing the change
                // records they point into; a delivery left pending would
                // hand the callback a freed allocation.
                {
                    let mut queues = unregister_association
                        .gdk_queues
                        .lock()
                        .expect("GDK queue handle table");
                    for buffer in &registration.change_buffers {
                        queues.cancel_association(
                            registration.callback,
                            registration.context,
                            *buffer,
                        );
                    }
                }
                for buffer in registration.change_buffers {
                    memory.release_heap_allocation(PROCESS_HEAP, buffer);
                }
            }
            Ok(1)
        },
    );

    // The block is the fourth argument (r9): rcx user, rdx options,
    // r8 privilege, r9 block. In the thunk slot shape
    // (this, handle, options, privilege, block) the block likewise lands
    // in r9 once `this` is dropped, so both callers read the same slot.
    let resolve = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserResolvePrivilegeAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| complete_offline_terminal(&resolve, memory, args.r9, 0),
    );

    let resolve_ui = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserResolvePrivilegeWithUiAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| complete_offline_terminal(&resolve_ui, memory, args.r9, 0),
    );

    let resolve_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserResolvePrivilegeResult",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            Ok(super::xasync::native_offline_status(
                &resolve_result,
                args.rcx,
            ))
        },
    );

    let resolve_ui_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserResolvePrivilegeWithUiResult",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            Ok(super::xasync::native_offline_status(
                &resolve_ui_result,
                args.rcx,
            ))
        },
    );

    // Resolve-issue-with-UI: the documented signature is
    // `(user, url, block)` — the block is the *third* argument (r8), not
    // the fourth (r9) the privilege-resolve pair above uses, because
    // there is no options/privilege pair before it. The url (rdx, null
    // allowed) is never dereferenced: the offline user has no issue to
    // resolve, so the block completes at once with S_OK, mirroring the
    // privilege handlers. In the thunk slot shape
    // `(this, handle, url, block)` the block likewise lands in r8 once
    // `this` is dropped (arity 3), so one handler serves both. The
    // result calls take only the block (rcx) and replay its status.
    for name in [
        "XUserResolveIssueWithUiAsync",
        "XUserResolveIssueWithUiUtf16Async",
    ] {
        let issue_state = std::sync::Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, _cpu, memory| complete_offline_terminal(&issue_state, memory, args.r8, 0),
        );
    }
    for name in [
        "XUserResolveIssueWithUiResult",
        "XUserResolveIssueWithUiUtf16Result",
    ] {
        let issue_state = std::sync::Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, _cpu, _memory| {
                Ok(super::xasync::native_offline_status(&issue_state, args.rcx))
            },
        );
    }

    // System and runtime-wide queries that the same xgameruntime module
    // exports but no other local module registers.
    if !registry.has_binding(MODULE, "XSystemGetDeviceType") {
        registry.register_with_status(
            MODULE,
            "XSystemGetDeviceType",
            ServiceStatus::Partial,
            // Takes no arguments; returns the documented enum value through
            // the registry-derived console mode (Series S 0x60 / Series X
            // 0x64), Unknown for anything else.
            move |_args, _cpu, _memory| Ok(system_device_type()),
        );
    }
    if !registry.has_binding(MODULE, "XGameRuntimeIsFeatureAvailable") {
        registry.register_with_status(
            MODULE,
            "XGameRuntimeIsFeatureAvailable",
            ServiceStatus::Partial,
            // bool XGameRuntimeIsFeatureAvailable(XGameRuntimeFeature).
            move |args, _cpu, _memory| Ok(runtime_feature_available(args.rcx)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::Arc;

    #[test]
    fn xuserdev_trace_lines_name_sign_in_and_delivery_outcomes() {
        assert_eq!(
            sign_in_trace_line(7, true, 2),
            "[xuserdev] phase=sign-in local_id=7 device_noted=true deliveries=2"
        );
        assert_eq!(
            sign_in_trace_line(7, false, 0),
            "[xuserdev] phase=sign-in local_id=7 device_noted=false deliveries=0"
        );
        assert_eq!(
            association_delivery_trace_line(3, 7, true),
            "[xuserdev] phase=association-delivery token=3 new_user=7 queued=true"
        );
        assert_eq!(
            association_delivery_trace_line(3, 7, false),
            "[xuserdev] phase=association-delivery token=3 new_user=7 queued=false"
        );
    }

    #[test]
    fn system_device_type_and_runtime_feature_exports_answer_documented_values() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        let call = |name, rcx, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            let args = Win64Args {
                rcx,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            handler(&args, &mut CpuState::new(0, 0), memory)
        };
        // The registry models exactly the two Series console modes:
        // Series S is 0x60, Series X 0x64; anything else is Unknown.
        assert_eq!(system_device_type_for_console_mode(0x60), 6);
        assert_eq!(system_device_type_for_console_mode(0x64), 7);
        assert_eq!(system_device_type_for_console_mode(0x01), 0);
        assert_eq!(
            call("XSystemGetDeviceType", 0, &mut memory),
            Ok(system_device_type())
        );
        // XGameRuntimeFeature: XAsync (2) and XUser (18) are advertised;
        // XThread (17) and XGameStreaming (21) are not, and values past
        // the enum answer false.
        for (feature, expected) in [(2_u64, 1_u64), (18, 1), (17, 0), (21, 0), (22, 0)] {
            assert_eq!(
                call("XGameRuntimeIsFeatureAvailable", feature, &mut memory),
                Ok(expected),
                "feature {feature}"
            );
        }
    }

    #[test]
    fn user_async_and_duplicate_fail_without_losing_results_or_handles() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        // The fixture is independent of host profile selection.
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |name, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            let args = Win64Args {
                rcx,
                rdx,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            handler(&args, &mut CpuState::new(0, 0), memory)
        };
        let open = || state.xusers.lock().unwrap().active_runtime_resources();
        let block = 0x1000;
        let output = 0x1200;
        let unmapped = 0x3000;

        assert!(matches!(
            call("XUserAddAsync", 1, unmapped, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
                if address == unmapped
        ));
        assert_eq!(open(), 0);
        assert!(state.xusers.lock().unwrap().add_results.is_empty());

        // An invalid queue reaches completion setup but never publishes a result.
        memory.write_u64(block, 0xdead).unwrap();
        assert_eq!(
            call("XUserAddAsync", 1, block, &mut memory),
            Ok(E_INVALIDARG)
        );
        assert_eq!(open(), 0);
        assert!(state.xusers.lock().unwrap().add_results.is_empty());

        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 1, block, &mut memory), Ok(0));
        assert_eq!(open(), 1);
        assert_eq!(
            call("XUserAddAsync", 1, block, &mut memory),
            Ok(E_INVALIDARG)
        );
        assert_eq!(open(), 1);
        assert!(matches!(
            call("XUserAddResult", block, unmapped, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
                if address == unmapped
        ));
        assert_eq!(call("XUserAddResult", block, output, &mut memory), Ok(0));
        let user = memory.read_u64(output).unwrap();
        assert_eq!(
            call("XUserAddResult", block, output, &mut memory),
            Ok(E_INVALIDARG)
        );

        // A block naming a completion routine on the default (ThreadPool)
        // process queue completes like any other: the routine is queued on
        // the completion port and the result stays queryable.
        let pool_block = 0x1400;
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        memory.write_u64(pool_block, 0).unwrap();
        memory.write_u64(pool_block + 16, 0x3000).unwrap();
        // Arbitrary options bits are accepted and ignored.
        assert_eq!(
            call("XUserAddAsync", 0xffff, pool_block, &mut memory),
            Ok(0)
        );
        assert_eq!(
            call("XUserAddResult", pool_block, output, &mut memory),
            Ok(0)
        );
        assert_ne!(memory.read_u64(output).unwrap(), 0);
        assert_eq!(
            call(
                "XUserCloseHandle",
                memory.read_u64(output).unwrap(),
                0,
                &mut memory
            ),
            Ok(0)
        );

        // Permissive probes: signed in, not a guest, every privilege
        // granted, privilege resolution completes at once.
        let probe = output + 0x40;
        memory.write_u64(probe, u64::MAX).unwrap();
        assert_eq!(call("XUserGetState", 12345, probe, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(probe).unwrap() & 0xffff_ffff, 0);
        memory.write_bytes(probe + 8, &[9]).unwrap();
        assert_eq!(
            call("XUserGetIsGuest", 12345, probe + 8, &mut memory),
            Ok(0)
        );
        let mut byte = [0u8; 1];
        memory.read_bytes(probe + 8, &mut byte).unwrap();
        assert_eq!(byte, [0]);
        memory.write_u64(probe + 24, u64::MAX).unwrap();
        memory.write_bytes(probe + 16, &[9]).unwrap();
        memory.write_u64(0x1828, probe + 24).unwrap();
        let privilege_handler = &registry
            .binding(MODULE, "XUserCheckPrivilege")
            .unwrap()
            .handler;
        assert_eq!(
            privilege_handler(
                &Win64Args {
                    rcx: 12345,
                    rdx: 0,
                    r8: 0,
                    r9: probe + 16,
                    rsp: 0x1800,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        memory.read_bytes(probe + 16, &mut byte).unwrap();
        assert_eq!(byte, [1]);
        assert_eq!(memory.read_u64(probe + 24).unwrap() & 0xffff_ffff, 0);
        let resolve_block = 0x1500;
        memory.write_u64(resolve_block, 0).unwrap();
        let resolve_handler = &registry
            .binding(MODULE, "XUserResolvePrivilegeAsync")
            .unwrap()
            .handler;
        // The block is the fourth argument (r9); r8 carries the privilege.
        assert_eq!(
            resolve_handler(
                &Win64Args {
                    rcx: 12345,
                    rdx: 0,
                    r8: 2,
                    r9: resolve_block,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        assert_eq!(
            call("XUserResolvePrivilegeResult", resolve_block, 0, &mut memory),
            Ok(0)
        );
        // The WithUi name has the same block slot and completes at once.
        let ui_block = 0x1600;
        memory.write_u64(ui_block, 0).unwrap();
        let ui_handler = &registry
            .binding(MODULE, "XUserResolvePrivilegeWithUiAsync")
            .unwrap()
            .handler;
        assert_eq!(
            ui_handler(
                &Win64Args {
                    rcx: 12345,
                    rdx: 0,
                    r8: 2,
                    r9: ui_block,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        assert_eq!(
            call(
                "XUserResolvePrivilegeWithUiResult",
                ui_block,
                0,
                &mut memory
            ),
            Ok(0)
        );

        // Find-by-id returns the live singleton handle for the fixture
        // user's local ID (1) and synthetic XUID, and the documented
        // not-found HRESULT for anything else.
        let synthetic = 0x5845_4e4f_0000_0000 | 1;
        assert_eq!(
            call("XUserFindUserByLocalId", 1, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), user);
        assert_eq!(
            call("XUserFindUserById", synthetic, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), user);
        memory.write_u64(output, 0xfeed).unwrap();
        assert_eq!(
            call("XUserFindUserByLocalId", 999, output, &mut memory),
            Ok(0x8924_5104)
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0xfeed);
        // The two finds are strict: a local ID is not an XUID and vice versa.
        assert_eq!(
            call("XUserFindUserById", 1, output, &mut memory),
            Ok(0x8924_5104)
        );
        assert_eq!(
            call("XUserFindUserByLocalId", synthetic, output, &mut memory),
            Ok(0x8924_5104)
        );
        assert_eq!(
            call("XUserFindUserByLocalId", 1, 0, &mut memory),
            Ok(E_INVALIDARG)
        );

        // Max users is the one fixture user; the age group probe is adult.
        let max_out = probe + 32;
        assert_eq!(call("XUserGetMaxUsers", max_out, 0, &mut memory), Ok(0));
        assert_eq!(memory.read_u32(max_out).unwrap(), 1);
        assert_eq!(
            call("XUserGetMaxUsers", 0, 0, &mut memory),
            Ok(E_INVALIDARG)
        );
        let age_out = probe + 36;
        assert_eq!(call("XUserGetAgeGroup", 12345, age_out, &mut memory), Ok(0));
        assert_eq!(memory.read_u32(age_out).unwrap(), 3);
        assert_eq!(
            call("XUserGetAgeGroup", 12345, 0, &mut memory),
            Ok(E_INVALIDARG)
        );

        // Handle ordering, and change-event registration handing out
        // distinct nonzero tokens and storing the callback (delivery is
        // covered by its own test below).
        assert_eq!(call("XUserCompare", 5, 7, &mut memory), Ok(0xFFFF_FFFF));
        assert_eq!(call("XUserCompare", 7, 5, &mut memory), Ok(1));
        assert_eq!(call("XUserCompare", 5, 5, &mut memory), Ok(0));
        let token_out = probe + 40;
        let register_handler = &registry
            .binding(MODULE, "XUserRegisterForChangeEvent")
            .unwrap()
            .handler;
        let register_args = |token_slot| Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0x3000,
            r9: token_slot,
            rsp: 0,
        };
        assert_eq!(
            register_handler(
                &register_args(token_out),
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        let first_token = memory.read_u64(token_out).unwrap();
        assert_ne!(first_token, 0);
        assert_eq!(
            register_handler(
                &register_args(token_out),
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        let second_token = memory.read_u64(token_out).unwrap();
        assert_ne!(second_token, 0);
        assert_ne!(second_token, first_token);
        // A null token out-pointer and a null callback are both refused.
        assert_eq!(
            register_handler(&register_args(0), &mut CpuState::new(0, 0), &mut memory,),
            Ok(E_INVALIDARG)
        );
        assert_eq!(
            register_handler(
                &Win64Args {
                    rcx: 0,
                    rdx: 0,
                    r8: 0,
                    r9: token_out,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(E_INVALIDARG)
        );
        {
            let users = state.xusers.lock().unwrap();
            assert_eq!(users.change_callbacks[&first_token].callback, 0x3000);
            assert_eq!(users.change_callbacks[&second_token].context, 0);
        }
        assert_eq!(
            call("XUserUnregisterForChangeEvent", first_token, 0, &mut memory),
            Ok(1)
        );
        assert_eq!(
            call("XUserUnregisterForChangeEvent", first_token, 1, &mut memory),
            Ok(1)
        );
        assert!(
            !state
                .xusers
                .lock()
                .unwrap()
                .change_callbacks
                .contains_key(&first_token)
        );

        let next = state.xusers.lock().unwrap().next_handle;
        // 0x3000 is mapped READ_EXECUTE by the completion-routine fixture
        // above, so use an address nothing mapped for the fault case.
        assert!(matches!(
            call("XUserDuplicateHandle", user, 0x7000_0000, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
                if address == 0x7000_0000
        ));
        assert_eq!(open(), 1);
        assert_eq!(state.xusers.lock().unwrap().next_handle, next);
        assert_eq!(
            call("XUserDuplicateHandle", user, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), next);
        // The two find results above hold their own references: one close
        // by the duplicate's owner leaves the original handle live.
        assert_eq!(call("XUserCloseHandle", next, 0, &mut memory), Ok(0));
        assert_eq!(call("XUserCloseHandle", user, 0, &mut memory), Ok(0));
        assert!(state.xusers.lock().unwrap().user(user).is_ok());
        state.xusers.lock().unwrap().next_handle = u64::MAX;
        assert_eq!(
            call("XUserDuplicateHandle", user, output, &mut memory),
            Ok(E_OUTOFMEMORY)
        );
        assert_eq!(memory.read_u64(output).unwrap(), next);
        assert_eq!(call("XUserCloseHandle", user, 0, &mut memory), Ok(0));
        assert_eq!(call("XUserCloseHandle", user, 0, &mut memory), Ok(0));
        assert_eq!(open(), 0);
    }

    #[test]
    fn find_for_device_returns_the_signed_in_user_for_any_device() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |name, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            let args = Win64Args {
                rcx,
                rdx,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            handler(&args, &mut CpuState::new(0, 0), memory)
        };
        let output = 0x1200;
        let block = 0x1400;
        memory.write_u64(block, 0).unwrap();

        // Sign the fixture user in first, so find-for-device resolves to
        // the signed-in user (local id 1) rather than merely the default.
        assert_eq!(call("XUserAddAsync", 0, block, &mut memory), Ok(0));
        assert_eq!(call("XUserAddResult", block, output, &mut memory), Ok(0));
        let signed_in = memory.read_u64(output).unwrap();
        assert_ne!(signed_in, 0);

        // Any device value pairs with that user: an arbitrary (even
        // unmapped) device pointer value is never dereferenced, and a
        // null device value answers the same singleton handle.
        for device in [0xdead_0000u64, 0, 0x1000] {
            memory.write_u64(output, 0xfeed).unwrap();
            assert_eq!(
                call("XUserFindUserForDevice", device, output, &mut memory),
                Ok(0),
                "device {device:#x}"
            );
            assert_eq!(memory.read_u64(output).unwrap(), signed_in);
        }
        // A null out-pointer is still refused, like the find-by-id calls.
        assert_eq!(
            call("XUserFindUserForDevice", 0, 0, &mut memory),
            Ok(E_INVALIDARG)
        );

        // Every find took a reference, so one close leaves the handle
        // live for the other holders.
        let refs = || state.xusers.lock().unwrap().handles[&signed_in].refs;
        assert_eq!(refs(), 4);
        assert_eq!(call("XUserCloseHandle", signed_in, 0, &mut memory), Ok(0));
        assert_eq!(refs(), 3);
        assert!(state.xusers.lock().unwrap().user(signed_in).is_ok());
        // Releasing the remaining holders removes it; the next find then
        // reopens the same local user under a fresh handle.
        for _ in 0..3 {
            assert_eq!(call("XUserCloseHandle", signed_in, 0, &mut memory), Ok(0));
        }
        assert!(state.xusers.lock().unwrap().user(signed_in).is_err());
        assert_eq!(
            call("XUserFindUserForDevice", 0xdead_0000, output, &mut memory),
            Ok(0)
        );
        let reopened = memory.read_u64(output).unwrap();
        assert_ne!(reopened, 0);
        assert_ne!(reopened, signed_in);
        assert_eq!(
            call("XUserGetLocalId", reopened, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), 1);
    }

    #[test]
    fn documented_find_for_device_requires_an_added_user_and_close_is_refcounted() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |name, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            let args = Win64Args {
                rcx,
                rdx,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            handler(&args, &mut CpuState::new(0, 0), memory)
        };
        let output = 0x1200;
        let block = 0x1400;
        memory.write_u64(block, 0).unwrap();

        // Microsoft documents that XUserFindForDevice cannot return a
        // user that has not been signed in with XUserAddAsync. The
        // directory default is not enough.
        memory.write_u64(output, 0xfeed).unwrap();
        assert_eq!(
            call("XUserFindForDevice", 0, output, &mut memory),
            Ok(E_USER_NOT_FOUND)
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0xfeed);

        assert_eq!(call("XUserAddAsync", 0, block, &mut memory), Ok(0));
        assert_eq!(call("XUserAddResult", block, output, &mut memory), Ok(0));
        let added = memory.read_u64(output).unwrap();
        assert_ne!(added, 0);
        assert_eq!(
            call("XUserFindForDevice", 0xdead_0000, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), added);
        // The legacy alias finds the same singleton and takes its own
        // reference.
        assert_eq!(
            call("XUserFindUserForDevice", 0xdead_0000, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), added);
        let refs = || state.xusers.lock().unwrap().handles[&added].refs;
        assert_eq!(refs(), 3);
        // One holder closing does not invalidate the others.
        assert_eq!(call("XUserCloseHandle", added, 0, &mut memory), Ok(0));
        assert_eq!(refs(), 2);
        assert_eq!(call("XUserGetLocalId", added, output, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(output).unwrap(), 1);
        assert_eq!(call("XUserCloseHandle", added, 0, &mut memory), Ok(0));
        assert_eq!(call("XUserCloseHandle", added, 0, &mut memory), Ok(0));
        assert!(state.xusers.lock().unwrap().user(added).is_err());
    }

    #[test]
    fn device_association_fires_once_per_registration_and_token_fails_offline() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x5000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let call = |name, rcx, rdx, r8, r9, rsp, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };
        let queue = state.gdk_queues.lock().unwrap().ensure_process_queue();
        assert_ne!(queue, 0);
        let port_empty = |state: &ServicesState| {
            state
                .gdk_queues
                .lock()
                .unwrap()
                .port_is_empty(queue, 1)
                .unwrap()
        };
        let read_change = |memory: &GuestMemory, buffer: u64| {
            let mut bytes = [0u8; ASSOCIATION_CHANGE_BYTES];
            memory.read_bytes(buffer, &mut bytes).unwrap();
            let mut device_id = [0u8; 32];
            device_id.copy_from_slice(&bytes[..32]);
            (
                device_id,
                u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
                u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
            )
        };

        // Association registration: distinct nonzero tokens, strict args.
        let token_out = 0x1200;
        let callback = 0x5000;
        assert_eq!(
            call(
                "XUserRegisterForDeviceAssociationChanged",
                0,
                0xabc,
                callback,
                0,
                0,
                &mut memory
            ),
            Ok(E_INVALIDARG)
        );
        assert_eq!(
            call(
                "XUserRegisterForDeviceAssociationChanged",
                0,
                0xabc,
                0,
                token_out,
                0,
                &mut memory
            ),
            Ok(E_INVALIDARG)
        );
        assert_eq!(
            call(
                "XUserRegisterForDeviceAssociationChanged",
                0,
                0xabc,
                callback,
                token_out,
                0,
                &mut memory
            ),
            Ok(0)
        );
        let first_token = memory.read_u64(token_out).unwrap();
        assert_ne!(first_token, 0);
        // No delivery before sign-in: there is no user to associate the
        // device with yet, but the device id is recorded for the
        // sign-in trigger below.
        {
            let deliveries = state.xusers.lock().unwrap().note_gamepad_device([7u8; 32]);
            assert!(deliveries.is_empty());
        }
        assert!(port_empty(&state));

        // Sign-in hands out the fixture user and, the device already
        // being noted, fires the one association delivery (old user
        // none, new user local id 1): the change record is written and
        // the callback is queued on the process queue.
        let block = 0x1400;
        let output = 0x1500;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 0, block, 0, 0, 0, &mut memory), Ok(0));
        assert_eq!(
            call("XUserAddResult", block, output, 0, 0, 0, &mut memory),
            Ok(0)
        );
        let user = memory.read_u64(output).unwrap();
        let buffer = *state.xusers.lock().unwrap().association_callbacks[&first_token]
            .change_buffers
            .iter()
            .next()
            .unwrap();
        assert_ne!(buffer, 0);
        assert_eq!(read_change(&memory, buffer), ([7u8; 32], 0, 1));
        assert!(!port_empty(&state));

        // A second registration after both the device note and sign-in
        // fires its one delivery at registration time (old user none,
        // new user local id 1) without waiting for a re-note; the first
        // registration, already told, produces nothing new.
        let second_out = 0x1600;
        assert_eq!(
            call(
                "XUserRegisterForDeviceAssociationChanged",
                0,
                0xdef,
                callback,
                second_out,
                0,
                &mut memory
            ),
            Ok(0)
        );
        let second_token = memory.read_u64(second_out).unwrap();
        assert_ne!(second_token, first_token);
        let second_buffer = *state.xusers.lock().unwrap().association_callbacks[&second_token]
            .change_buffers
            .iter()
            .next()
            .unwrap();
        assert_eq!(read_change(&memory, second_buffer), ([7u8; 32], 0, 1));
        assert!(
            state.xusers.lock().unwrap().association_callbacks[&second_token]
                .announced
                .contains(&[7u8; 32])
        );
        // The first registration's delivery is still queued, alongside
        // the second registration's.
        assert!(!port_empty(&state));
        // Idempotent: re-noting the same device announces it to neither
        // registration again.
        {
            let deliveries = state.xusers.lock().unwrap().note_gamepad_device([7u8; 32]);
            assert!(deliveries.is_empty());
        }

        // Unregister removes the registration for good (always true).
        assert_eq!(
            call(
                "XUserUnregisterForDeviceAssociationChanged",
                first_token,
                0,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(1)
        );
        assert_eq!(
            call(
                "XUserUnregisterForDeviceAssociationChanged",
                first_token,
                0,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(1)
        );
        let deliveries = {
            let mut users = state.xusers.lock().unwrap();
            assert!(!users.association_callbacks.contains_key(&first_token));
            // A new device is announced only to the surviving
            // registration, exactly once.
            let deliveries = users.note_gamepad_device([9u8; 32]);
            assert_eq!(deliveries.len(), 1);
            assert_eq!(deliveries[0].token, second_token);
            assert_eq!(deliveries[0].device_id, [9u8; 32]);
            assert_eq!(deliveries[0].old_user, 0);
            assert_eq!(deliveries[0].new_user, 1);
            deliveries
        };
        submit_association_deliveries(&state, &mut memory, deliveries);
        // One change record per delivery: the newer delivery did not
        // overwrite the still-pending earlier one, and both carry their
        // own device id.
        let buffers = state.xusers.lock().unwrap().association_callbacks[&second_token]
            .change_buffers
            .clone();
        assert_eq!(buffers.len(), 2);
        assert!(buffers.contains(&second_buffer));
        let new_buffer = *buffers
            .iter()
            .find(|buffer| **buffer != second_buffer)
            .unwrap();
        assert_eq!(read_change(&memory, second_buffer), ([7u8; 32], 0, 1));
        assert_eq!(read_change(&memory, new_buffer), ([9u8; 32], 0, 1));
        // The surviving registration's deliveries remain queued.
        assert!(!port_empty(&state));

        // Token calls complete their block with the token failure;
        // result calls replay it, and no placeholder is produced.
        assert_eq!(E_TOKEN_FAILURE, 0x8924_5111);
        let token_block = 0x1700;
        let rsp = 0x1800;
        memory.write_u64(token_block, 0).unwrap();
        // Ninth argument (the block) at rsp + 40 + (8 - 4) * 8.
        memory.write_u64(rsp + 72, token_block).unwrap();
        for (index, name) in [
            "XUserGetTokenAndSignatureAsync",
            "XUserGetTokenAndSignatureUtf16Async",
        ]
        .iter()
        .enumerate()
        {
            let block2 = token_block + 0x100 + (index as u64) * 0x80;
            memory.write_u64(block2, 0).unwrap();
            memory.write_u64(rsp + 72, block2).unwrap();
            assert_eq!(call(name, user, 0, 0x1900, 0x1a00, rsp, &mut memory), Ok(0));
            assert_eq!(
                super::super::xasync::native_offline_status(&state, block2),
                E_TOKEN_FAILURE
            );
            for result in [
                "XUserGetTokenAndSignatureResultSize",
                "XUserGetTokenAndSignatureResult",
                "XUserGetTokenAndSignatureUtf16ResultSize",
                "XUserGetTokenAndSignatureUtf16Result",
            ] {
                assert_eq!(
                    call(result, block2, 0, 0, 0, 0, &mut memory),
                    Ok(E_TOKEN_FAILURE),
                    "{result}"
                );
            }
        }
        // An unknown user handle is rejected before anything completes.
        let bad_block = 0x1b00;
        memory.write_u64(bad_block, 0).unwrap();
        memory.write_u64(rsp + 72, bad_block).unwrap();
        assert_eq!(
            call(
                "XUserGetTokenAndSignatureAsync",
                0,
                0,
                0x1900,
                0x1a00,
                rsp,
                &mut memory
            ),
            Ok(E_INVALIDARG)
        );
        assert_eq!(
            super::super::xasync::native_offline_status(&state, bad_block),
            E_INVALIDARG
        );
    }

    /// The documented change-event contract: registration stores the
    /// callback, sign-in queues `SignedInAgain` with `(context, local id,
    /// event)` on the registration's queue, a registration after sign-in
    /// fires once at registration, repeated sign-ins do not duplicate an
    /// event, and unregister cancels pending invocations.
    #[test]
    fn user_change_callback_receives_sign_in_and_unregister_cancels() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |name, rcx, rdx, r8, r9, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };
        let queue = state.gdk_queues.lock().unwrap().ensure_process_queue();
        assert_ne!(queue, 0);
        let port_empty = |state: &ServicesState| {
            state
                .gdk_queues
                .lock()
                .unwrap()
                .port_is_empty(queue, 1)
                .unwrap()
        };

        let callback = 0x5000;
        let context = 0xabc;
        let token_out = 0x1200;
        assert_eq!(
            call(
                "XUserRegisterForChangeEvent",
                0,
                context,
                callback,
                token_out,
                &mut memory
            ),
            Ok(0)
        );
        let first_token = memory.read_u64(token_out).unwrap();
        assert_ne!(first_token, 0);
        // Before sign-in nothing is delivered and the port stays empty.
        assert!(port_empty(&state));

        let block = 0x1400;
        let output = 0x1500;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 0, block, 0, 0, &mut memory), Ok(0));
        assert_eq!(
            call("XUserAddResult", block, output, 0, 0, &mut memory),
            Ok(0)
        );
        {
            let users = state.xusers.lock().unwrap();
            assert_eq!(users.change_callbacks[&first_token].pending.len(), 1);
            assert!(users.change_callbacks[&first_token].announced.contains(&1));
        }
        assert!(!port_empty(&state));

        // A second sign-in for the same user is not a change: no new tag.
        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 0, block, 0, 0, &mut memory), Ok(0));
        assert_eq!(
            call("XUserAddResult", block, output, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(
            state.xusers.lock().unwrap().change_callbacks[&first_token]
                .pending
                .len(),
            1
        );

        // Registration after sign-in delivers once at registration time.
        let second_out = 0x1600;
        assert_eq!(
            call(
                "XUserRegisterForChangeEvent",
                0,
                context,
                callback,
                second_out,
                &mut memory
            ),
            Ok(0)
        );
        let second_token = memory.read_u64(second_out).unwrap();
        assert_ne!(second_token, first_token);
        assert_eq!(
            state.xusers.lock().unwrap().change_callbacks[&second_token]
                .pending
                .len(),
            1
        );

        // Unregister cancels each registration's queued invocation; the
        // process port is empty again afterwards.
        assert_eq!(
            call(
                "XUserUnregisterForChangeEvent",
                second_token,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(1)
        );
        assert_eq!(
            call(
                "XUserUnregisterForChangeEvent",
                first_token,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(1)
        );
        assert!(port_empty(&state));
        assert!(state.xusers.lock().unwrap().change_callbacks.is_empty());
    }

    #[test]
    fn compare_treats_two_handles_for_the_same_user_as_equal() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call6 = |name, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            let args = Win64Args {
                rcx,
                rdx,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            handler(&args, &mut CpuState::new(0, 0), memory)
        };
        let block = 0x1000;
        let output = 0x1200;
        assert_eq!(call6("XUserAddAsync", 0, block, &mut memory), Ok(0));
        assert_eq!(call6("XUserAddResult", block, output, &mut memory), Ok(0));
        let user = memory.read_u64(output).unwrap();
        assert_ne!(user, 0);
        // A duplicated handle is a different handle value for the same
        // user; the reference model's singleton compares equal, and so
        // must ours.
        assert_eq!(
            call6("XUserDuplicateHandle", user, output, &mut memory),
            Ok(0)
        );
        let duplicate = memory.read_u64(output).unwrap();
        assert_ne!(duplicate, user);
        assert_eq!(call6("XUserCompare", user, duplicate, &mut memory), Ok(0));
        assert_eq!(call6("XUserCompare", duplicate, user, &mut memory), Ok(0));
        assert_eq!(call6("XUserCompare", user, user, &mut memory), Ok(0));
        // Handles this process does not know keep the raw ordering.
        assert_eq!(call6("XUserCompare", 5, 7, &mut memory), Ok(0xFFFF_FFFF));
        assert_eq!(call6("XUserCompare", 7, 5, &mut memory), Ok(1));
    }

    #[test]
    fn picker_chain_add_state_find_privilege_token_and_issue_resolve_terminate() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x5000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x8000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let call = |name, rcx, rdx, r8, r9, rsp, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };
        let output = 0x1100;
        let scratch = 0x1200;
        let rsp = 0x1800;
        let status_word = |memory: &GuestMemory, block: u64| memory.read_u32(block + 32).unwrap();

        // Sign-in: AddAsync completes terminally (status published into
        // the block before any completion routine could run), and
        // AddResult hands out the user exactly once.
        let add_block = 0x1300;
        memory.write_u64(add_block, 0).unwrap();
        memory.write_u32(add_block + 32, 0xdead_beef).unwrap();
        assert_eq!(
            call("XUserAddAsync", 0, add_block, 0, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(
            super::super::xasync::native_offline_status(&state, add_block),
            0
        );
        assert_eq!(status_word(&memory, add_block), 0);
        assert_eq!(
            call("XUserAddResult", add_block, output, 0, 0, 0, &mut memory),
            Ok(0)
        );
        let user = memory.read_u64(output).unwrap();
        assert_ne!(user, 0);
        assert_eq!(
            call("XUserAddResult", add_block, output, 0, 0, 0, &mut memory),
            Ok(E_INVALIDARG)
        );

        // The picker probes see a signed-in, non-guest adult user, and
        // find paths resolve to that same singleton handle.
        assert_eq!(
            call("XUserGetState", user, scratch, 0, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u32(scratch).unwrap(), 0);
        assert_eq!(
            call("XUserGetIsGuest", user, scratch + 8, 0, 0, 0, &mut memory),
            Ok(0)
        );
        let mut byte = [0u8; 1];
        memory.read_bytes(scratch + 8, &mut byte).unwrap();
        assert_eq!(byte, [0]);
        assert_eq!(
            call("XUserGetAgeGroup", user, scratch + 16, 0, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u32(scratch + 16).unwrap(), 3);
        assert_eq!(
            call(
                "XUserFindUserForDevice",
                0xdead_0000,
                output,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), user);
        assert_eq!(
            call("XUserFindUserByLocalId", 1, output, 0, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), user);
        assert_eq!(
            call("XUserGetLocalId", user, output, 0, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), 1);

        // Privileges are granted (Multiplayer 254 and MultiplayerParties
        // 203), deny reason none, and both resolve forms complete at
        // once with the block in r9.
        let has_out = scratch + 24;
        let reason_out = scratch + 32;
        memory.write_u64(rsp + 40, reason_out).unwrap();
        for privilege in [254u64, 203] {
            memory.write_bytes(has_out, &[9]).unwrap();
            memory.write_u32(reason_out, u32::MAX).unwrap();
            assert_eq!(
                call(
                    "XUserCheckPrivilege",
                    user,
                    0,
                    privilege,
                    has_out,
                    rsp,
                    &mut memory
                ),
                Ok(0)
            );
            memory.read_bytes(has_out, &mut byte).unwrap();
            assert_eq!(byte, [1], "privilege {privilege}");
            assert_eq!(memory.read_u32(reason_out).unwrap(), 0);
        }
        for (index, name) in [
            "XUserResolvePrivilegeAsync",
            "XUserResolvePrivilegeWithUiAsync",
        ]
        .iter()
        .enumerate()
        {
            let block = 0x1380 + (index as u64) * 0x80;
            memory.write_u64(block, 0).unwrap();
            memory.write_u32(block + 32, 0xdead_beef).unwrap();
            assert_eq!(
                call(name, user, 0, 254, block, 0, &mut memory),
                Ok(0),
                "{name}"
            );
            assert_eq!(status_word(&memory, block), 0, "{name}");
            let result_name = match *name {
                "XUserResolvePrivilegeAsync" => "XUserResolvePrivilegeResult",
                _ => "XUserResolvePrivilegeWithUiResult",
            };
            assert_eq!(
                call(result_name, block, 0, 0, 0, 0, &mut memory),
                Ok(0),
                "{result_name}"
            );
        }

        // Resolve-issue-with-UI completes at once too, but its block is
        // the third argument (r8): r9 carries a garbage value here, so
        // reading the privilege shape's r9 would fault instead of
        // completing the real block.
        for (index, name) in [
            "XUserResolveIssueWithUiAsync",
            "XUserResolveIssueWithUiUtf16Async",
        ]
        .iter()
        .enumerate()
        {
            let block = 0x1480 + (index as u64) * 0x80;
            memory.write_u64(block, 0).unwrap();
            memory.write_u32(block + 32, 0xdead_beef).unwrap();
            assert_eq!(
                call(name, user, 0, block, 0xdead_0000, 0, &mut memory),
                Ok(0),
                "{name}"
            );
            assert_eq!(status_word(&memory, block), 0, "{name}");
            let result_name = match *name {
                "XUserResolveIssueWithUiAsync" => "XUserResolveIssueWithUiResult",
                _ => "XUserResolveIssueWithUiUtf16Result",
            };
            assert_eq!(
                call(result_name, block, 0, 0, 0, 0, &mut memory),
                Ok(0),
                "{result_name}"
            );
        }
        // A never-started issue block replays a terminal refusal, not
        // a pending status a poller could wait on forever.
        assert_eq!(
            call(
                "XUserResolveIssueWithUiResult",
                0x2400,
                0,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(E_INVALIDARG)
        );

        // Token: the begin call returns S_OK, the block is published
        // terminally with the offline token failure, and every result
        // call replays it — no placeholder token, no pending hang.
        for (index, name) in [
            "XUserGetTokenAndSignatureAsync",
            "XUserGetTokenAndSignatureUtf16Async",
        ]
        .iter()
        .enumerate()
        {
            let block = 0x1580 + (index as u64) * 0x80;
            memory.write_u64(block, 0).unwrap();
            memory.write_u32(block + 32, 0xdead_beef).unwrap();
            memory.write_u64(rsp + 72, block).unwrap();
            assert_eq!(
                call(name, user, 0, 0x1900, 0x1a00, rsp, &mut memory),
                Ok(0),
                "{name}"
            );
            assert_eq!(
                super::super::xasync::native_offline_status(&state, block),
                E_TOKEN_FAILURE,
                "{name}"
            );
            assert_eq!(
                status_word(&memory, block),
                E_TOKEN_FAILURE as u32,
                "{name}"
            );
            let size_name = match *name {
                "XUserGetTokenAndSignatureAsync" => "XUserGetTokenAndSignatureResultSize",
                _ => "XUserGetTokenAndSignatureUtf16ResultSize",
            };
            let result_name = match *name {
                "XUserGetTokenAndSignatureAsync" => "XUserGetTokenAndSignatureResult",
                _ => "XUserGetTokenAndSignatureUtf16Result",
            };
            assert_eq!(
                call(size_name, block, scratch, 0, 0, 0, &mut memory),
                Ok(E_TOKEN_FAILURE),
                "{size_name}"
            );
            assert_eq!(
                call(result_name, block, 0, 0, 0, 0, &mut memory),
                Ok(E_TOKEN_FAILURE),
                "{result_name}"
            );
        }

        // Same-block reuse: a completed native-offline op is reclaimable,
        // so re-beginning the same stack block (the idiomatic retry
        // shape) publishes the same terminal failure instead of wedging
        // on E_INVALIDARG forever.
        memory.write_u64(rsp + 72, 0x1580).unwrap();
        assert_eq!(
            call(
                "XUserGetTokenAndSignatureAsync",
                user,
                0,
                0x1900,
                0x1a00,
                rsp,
                &mut memory
            ),
            Ok(0)
        );
        assert_eq!(
            super::super::xasync::native_offline_status(&state, 0x1580),
            E_TOKEN_FAILURE
        );

        // Completion-port refusal stays terminal: fill the process
        // queue's completion port (32 pending routines, never
        // dispatched here), then a token begin and a sign-in whose
        // routines cannot be queued still publish their results, so
        // polling/AddResult terminate instead of retry-looping on a
        // begin error.
        let queue = state.gdk_queues.lock().unwrap().ensure_process_queue();
        assert_ne!(queue, 0);
        for index in 0..32u64 {
            let block = 0x2000 + index * 0x80;
            memory.write_u64(block, 0).unwrap();
            memory.write_u64(block + 16, 0x8000).unwrap();
            assert_eq!(
                call(
                    "XUserResolvePrivilegeAsync",
                    user,
                    0,
                    254,
                    block,
                    0,
                    &mut memory
                ),
                Ok(0),
                "fill {index}"
            );
        }
        let full_token_block = 0x1680;
        memory.write_u64(full_token_block, 0).unwrap();
        memory.write_u64(full_token_block + 16, 0x8000).unwrap();
        memory
            .write_u32(full_token_block + 32, 0xdead_beef)
            .unwrap();
        memory.write_u64(rsp + 72, full_token_block).unwrap();
        assert_eq!(
            call(
                "XUserGetTokenAndSignatureAsync",
                user,
                0,
                0x1900,
                0x1a00,
                rsp,
                &mut memory
            ),
            Ok(0)
        );
        assert_eq!(
            status_word(&memory, full_token_block),
            E_TOKEN_FAILURE as u32
        );
        assert_eq!(
            call(
                "XUserGetTokenAndSignatureResult",
                full_token_block,
                0,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(E_TOKEN_FAILURE)
        );
        let full_add_block = 0x1700;
        memory.write_u64(full_add_block, 0).unwrap();
        memory.write_u64(full_add_block + 16, 0x8000).unwrap();
        assert_eq!(
            call("XUserAddAsync", 0, full_add_block, 0, 0, 0, &mut memory),
            Ok(0)
        );
        assert_eq!(
            call(
                "XUserAddResult",
                full_add_block,
                output,
                0,
                0,
                0,
                &mut memory
            ),
            Ok(0)
        );
        assert_ne!(memory.read_u64(output).unwrap(), 0);
    }

    #[test]
    fn note_gamepad_device_after_sign_in_produces_one_delivery() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let handler = &registry
            .binding(MODULE, "XUserRegisterForDeviceAssociationChanged")
            .unwrap()
            .handler;
        let token_out = 0x1200;
        // Queue 0: submission falls back to the process queue.
        assert_eq!(
            handler(
                &Win64Args {
                    rcx: 0,
                    rdx: 0xabc,
                    r8: 0x5000,
                    r9: token_out,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        let token = memory.read_u64(token_out).unwrap();
        assert_ne!(token, 0);
        assert!(
            state.xusers.lock().unwrap().association_callbacks[&token]
                .change_buffers
                .is_empty()
        );

        // Before sign-in there is no user to associate with: the device
        // is recorded but nothing is announced.
        let deliveries = state.xusers.lock().unwrap().note_gamepad_device([7u8; 32]);
        assert!(deliveries.is_empty());
        assert!(
            !state.xusers.lock().unwrap().association_callbacks[&token]
                .announced
                .contains(&[7u8; 32])
        );

        // After sign-in, noting the device produces exactly one
        // delivery (old user none, new user local id 1) for the live
        // registration, and marks the device announced for it.
        let deliveries = {
            let mut users = state.xusers.lock().unwrap();
            users.signed_in_local_id = Some(1);
            users.note_gamepad_device([7u8; 32])
        };
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].token, token);
        assert_eq!(deliveries[0].queue, 0);
        assert_eq!(deliveries[0].context, 0xabc);
        assert_eq!(deliveries[0].callback, 0x5000);
        assert_eq!(deliveries[0].device_id, [7u8; 32]);
        assert_eq!(deliveries[0].old_user, 0);
        assert_eq!(deliveries[0].new_user, 1);
        assert!(
            state.xusers.lock().unwrap().association_callbacks[&token]
                .announced
                .contains(&[7u8; 32])
        );

        // Submission writes the delivery's own change record; a retry
        // produces nothing (once per registration).
        submit_association_deliveries(&state, &mut memory, deliveries);
        let change_buffer = *state.xusers.lock().unwrap().association_callbacks[&token]
            .change_buffers
            .iter()
            .next()
            .unwrap();
        let mut bytes = [0u8; ASSOCIATION_CHANGE_BYTES];
        memory.read_bytes(change_buffer, &mut bytes).unwrap();
        assert_eq!(&bytes[..32], &[7u8; 32]);
        assert_eq!(u64::from_le_bytes(bytes[32..40].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(bytes[40..48].try_into().unwrap()), 1);
        let retry = state.xusers.lock().unwrap().note_gamepad_device([7u8; 32]);
        assert!(retry.is_empty());
    }

    #[test]
    fn late_registration_after_note_and_sign_in_gets_exactly_one_delivery() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |name, rcx, rdx, r8, r9, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };
        let queue = state.gdk_queues.lock().unwrap().ensure_process_queue();
        assert_ne!(queue, 0);
        let port_empty = |state: &ServicesState| {
            state
                .gdk_queues
                .lock()
                .unwrap()
                .port_is_empty(queue, 1)
                .unwrap()
        };

        // Device noted before sign-in, then sign-in with no live
        // registration: nothing is queued yet.
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .note_gamepad_device([7u8; 32])
                .is_empty()
        );
        let block = 0x1400;
        let output = 0x1500;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 0, block, 0, 0, &mut memory), Ok(0));
        assert_eq!(
            call("XUserAddResult", block, output, 0, 0, &mut memory),
            Ok(0)
        );
        assert!(port_empty(&state));

        // Registration created now fires exactly one delivery: the
        // change record is written, the device is marked announced
        // (a failed submission would clear the mark), and the callback
        // is queued on the process queue.
        let token_out = 0x1200;
        assert_eq!(
            call(
                "XUserRegisterForDeviceAssociationChanged",
                0,
                0xabc,
                0x5000,
                token_out,
                &mut memory
            ),
            Ok(0)
        );
        let token = memory.read_u64(token_out).unwrap();
        assert_ne!(token, 0);
        let buffer = *state.xusers.lock().unwrap().association_callbacks[&token]
            .change_buffers
            .iter()
            .next()
            .unwrap();
        assert_ne!(buffer, 0);
        let mut bytes = [0u8; ASSOCIATION_CHANGE_BYTES];
        memory.read_bytes(buffer, &mut bytes).unwrap();
        assert_eq!(&bytes[..32], &[7u8; 32]);
        assert_eq!(u64::from_le_bytes(bytes[32..40].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(bytes[40..48].try_into().unwrap()), 1);
        assert!(
            state.xusers.lock().unwrap().association_callbacks[&token]
                .announced
                .contains(&[7u8; 32])
        );
        assert!(!port_empty(&state));

        // Exactly once: re-noting the device produces no further
        // delivery for this registration.
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .note_gamepad_device([7u8; 32])
                .is_empty()
        );
    }

    #[test]
    fn xinput_get_state_connected_after_sign_in_without_overwriting_a_real_pad() {
        const ERROR_DEVICE_NOT_CONNECTED: u64 = 1167;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |module: &str, name: &str, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &registry.binding(module, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8: 0,
                    r9: 0,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };
        let xinput_state = |index, out: u64, memory: &mut GuestMemory| {
            call("xinput1_4.dll", "XInputGetState", index, out, memory)
        };
        let out = 0x1200;

        // Before sign-in no host slot is populated, but reading
        // slot 0 already adopts the neutral fallback stand-in: the
        // legacy stack reports a connected zeroed pad (packet 1)
        // instead of the not-connected error.
        memory.write_bytes(out, &[0xaa; 16]).unwrap();
        assert_eq!(xinput_state(0, out, &mut memory), Ok(0));
        let mut adopted = [0u8; 16];
        memory.read_bytes(out, &mut adopted).unwrap();
        assert_eq!(&adopted, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

        // Sign-in populates the legacy slot with the same neutral
        // fallback pad (zero buttons, triggers and axes); other
        // slots stay disconnected.
        let block = 0x1400;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(call(MODULE, "XUserAddAsync", 0, block, &mut memory), Ok(0));
        assert_eq!(
            call(MODULE, "XUserAddResult", block, 0x1500, &mut memory),
            Ok(0)
        );
        assert_eq!(xinput_state(0, out, &mut memory), Ok(0));
        let mut pad = [0u8; 16];
        memory.read_bytes(out, &mut pad).unwrap();
        assert_eq!(&pad[4..], &[0u8; 12]);
        assert_eq!(
            xinput_state(1, out, &mut memory),
            Ok(ERROR_DEVICE_NOT_CONNECTED)
        );

        // A real host pad on slot 0 is never overwritten with zeros by
        // the sign-in populate.
        let real = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        real.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        assert!(real.set_xinput_controller(
            0,
            Some(super::super::XInputControllerState {
                buttons: 0x1000,
                ..super::super::XInputControllerState::default()
            }),
        ));
        let mut real_registry = ImportRegistry::new();
        super::super::register_standard_services(&mut real_registry, Arc::clone(&real));
        let real_memory = &mut memory;
        let real_block = 0x1600;
        real_memory.write_u64(real_block, 0).unwrap();
        let real_call = |module: &str, name: &str, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &real_registry.binding(module, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8: 0,
                    r9: 0,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };
        assert_eq!(
            real_call(MODULE, "XUserAddAsync", 0, real_block, real_memory),
            Ok(0)
        );
        assert_eq!(
            real_call(MODULE, "XUserAddResult", real_block, 0x1700, real_memory),
            Ok(0)
        );
        assert_eq!(
            real_call("xinput1_4.dll", "XInputGetState", 0, out, real_memory),
            Ok(0)
        );
        assert_eq!(real_memory.read_u16(out + 4).unwrap(), 0x1000);
    }

    #[test]
    fn failed_association_submission_unannounces_the_device_for_retry() {
        // A registration trigger whose delivery cannot be queued (here:
        // a nonzero queue handle this process does not know) must not
        // consume the registration's one announcement for the device:
        // submission clears the announced mark, so a later trigger can
        // announce the same device to the same registration again
        // instead of the title waiting forever for a callback that was
        // silently dropped.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x5000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let call = |name, rcx, rdx, r8, r9, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                memory,
            )
        };

        // Sign in first, then note the device with no live registration:
        // recorded, announced to nobody.
        let block = 0x1400;
        let output = 0x1500;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 0, block, 0, 0, &mut memory), Ok(0));
        assert_eq!(
            call("XUserAddResult", block, output, 0, 0, &mut memory),
            Ok(0)
        );
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .note_gamepad_device([7u8; 32])
                .is_empty()
        );

        // Register against an unknown queue: the registration-time
        // trigger produces a delivery, submission refuses it, and the
        // device is unannounced again.
        let token_out = 0x1200;
        assert_eq!(
            call(
                "XUserRegisterForDeviceAssociationChanged",
                0xdead,
                0xabc,
                0x5000,
                token_out,
                &mut memory
            ),
            Ok(0)
        );
        let token = memory.read_u64(token_out).unwrap();
        assert_ne!(token, 0);
        assert!(
            !state.xusers.lock().unwrap().association_callbacks[&token]
                .announced
                .contains(&[7u8; 32]),
            "a refused submission must clear the announced mark"
        );

        // The next trigger announces the same device to the same
        // registration again (delivery produced; submission refuses the
        // unknown queue again and unannounces again).
        let deliveries = state.xusers.lock().unwrap().note_gamepad_device([7u8; 32]);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].token, token);
        assert_eq!(deliveries[0].device_id, [7u8; 32]);
        assert_eq!(deliveries[0].old_user, 0);
        assert_eq!(deliveries[0].new_user, 1);
        submit_association_deliveries(&state, &mut memory, deliveries);
        assert!(
            !state.xusers.lock().unwrap().association_callbacks[&token]
                .announced
                .contains(&[7u8; 32])
        );
    }
}
