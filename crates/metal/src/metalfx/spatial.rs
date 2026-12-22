// SPDX-License-Identifier: GPL-3.0-or-later

//! The spatial scaling stage, its async scaler prewarm machinery and
//! encode-time input-format adaptation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCommandBuffer, MTLDevice, MTLPixelFormat, MTLResource, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor,
};
use objc2_metal_fx::{MTLFXSpatialScaler, MTLFXSpatialScalerBase, MTLFXSpatialScalerDescriptor};

use crate::presentation::MAX_PRESENT_DIMENSION;

use super::descriptors::{build_spatial_scaler, same_scaler_shape};
use super::options::pthread_set_qos_class_self_np;
use super::*;

/// Environment opt-out for async scaler prewarm (`XENORA_METALFX_PREWARM=0`
/// restores synchronous scaler creation on the present path).
pub const METALFX_PREWARM_ENV_VAR: &str = "XENORA_METALFX_PREWARM";

/// Bounded wait `ensure` may spend on an in-flight prewarm, and only
/// when the persisted key from a previous run matches the requested
/// configuration exactly (Metal's scaler shader cache is then warm, so
/// creation is expected to finish well inside this bound). A missing
/// or mismatched persisted key never waits at all.
pub const METALFX_PREWARM_EXACT_MATCH_WAIT: Duration = Duration::from_millis(250);

/// Prewarm key file name, beside the binary archives in the shared
/// `metal-binary-archives` cache directory (see
/// [`metalfx_prewarm_key_path`]).
pub const METALFX_PREWARM_KEY_FILE: &str = "metalfx-prewarm.key";

/// Prewarm key flag bit: perceptual colour processing (the only mode
/// `build_spatial_scaler` builds today).
pub const METALFX_PREWARM_FLAG_PERCEPTUAL: u32 = 1 << 0;

/// Exact configuration a prewarmed scaler was created for: input and
/// output extents, input-content (picture-in-buffer) extents, both
/// pixel formats and descriptor flags, plus the scaling mode. The
/// persisted form is the stable text [`MetalFxPrewarmKey::encode`]
/// produces; adoption and waiting require structural equality with the
/// requested key, never a prefix or partial match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MetalFxPrewarmKey {
    pub mode: MetalFxMode,
    pub input_width: usize,
    pub input_height: usize,
    pub input_content_width: usize,
    pub input_content_height: usize,
    pub output_width: usize,
    pub output_height: usize,
    pub input_format: MTLPixelFormat,
    pub output_format: MTLPixelFormat,
    pub flags: u32,
}

impl MetalFxPrewarmKey {
    /// Key for the spatial scaler `config` describes (perceptual mode,
    /// matching `build_spatial_scaler`).
    #[must_use]
    pub const fn for_spatial(config: MetalFxSpatialConfig) -> Self {
        Self {
            mode: MetalFxMode::Spatial,
            input_width: config.input_width,
            input_height: config.input_height,
            input_content_width: config.input_content_width,
            input_content_height: config.input_content_height,
            output_width: config.output_width,
            output_height: config.output_height,
            input_format: config.input_format,
            output_format: config.output_format,
            flags: METALFX_PREWARM_FLAG_PERCEPTUAL,
        }
    }

    /// Stable one-line persisted form, e.g.
    /// `xenora-metalfx-prewarm-v1 mode=spatial in=1280x720 content=1280x720 out=1920x1080 formats=70,70 flags=0x1`.
    /// Formats are the numeric `MTLPixelFormat` values, which are part
    /// of Metal's stable ABI and safe to persist across runs.
    #[must_use]
    pub fn encode(self) -> String {
        format!(
            "xenora-metalfx-prewarm-v1 mode={} in={}x{} content={}x{} out={}x{} formats={},{} flags={:#x}",
            self.mode.name(),
            self.input_width,
            self.input_height,
            self.input_content_width,
            self.input_content_height,
            self.output_width,
            self.output_height,
            self.input_format.0,
            self.output_format.0,
            self.flags,
        )
    }

    /// Parse a persisted key line. Returns `None` for anything that is
    /// not exactly the [`Self::encode`] shape: a malformed or foreign
    /// file must read as "no exact match", never as a partial one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut tokens = text.split_whitespace();
        if tokens.next() != Some("xenora-metalfx-prewarm-v1") {
            return None;
        }
        let mut mode = None;
        let mut input = None;
        let mut content = None;
        let mut output = None;
        let mut formats = None;
        let mut flags = None;
        for token in tokens {
            let (field, value) = token.split_once('=')?;
            match field {
                "mode" if mode.is_none() => mode = Some(MetalFxMode::parse(value).ok()?),
                "in" if input.is_none() => input = Some(parse_prewarm_extent(value)?),
                "content" if content.is_none() => content = Some(parse_prewarm_extent(value)?),
                "out" if output.is_none() => output = Some(parse_prewarm_extent(value)?),
                "formats" if formats.is_none() => {
                    let (input_format, output_format) = value.split_once(',')?;
                    formats = Some((
                        MTLPixelFormat(input_format.parse().ok()?),
                        MTLPixelFormat(output_format.parse().ok()?),
                    ));
                }
                "flags" if flags.is_none() => {
                    flags = Some(u32::from_str_radix(value.strip_prefix("0x")?, 16).ok()?);
                }
                _ => return None,
            }
        }
        Some(Self {
            mode: mode?,
            input_width: input?.0,
            input_height: input?.1,
            input_content_width: content?.0,
            input_content_height: content?.1,
            output_width: output?.0,
            output_height: output?.1,
            input_format: formats?.0,
            output_format: formats?.1,
            flags: flags?,
        })
    }

    /// Whether persisted key `text` (when present) is exactly this key.
    #[must_use]
    pub fn matches_persisted(self, text: Option<&str>) -> bool {
        text.is_some_and(|text| Self::parse(text) == Some(self))
    }
}

fn parse_prewarm_extent(text: &str) -> Option<(usize, usize)> {
    let (width, height) = text.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

/// Whether async prewarm is enabled for an environment value in the
/// shape [`metalfx_prewarm_enabled`] receives: unset or anything but
/// exactly `0` enables it; `0` opts out to synchronous creation.
#[must_use]
pub fn metalfx_prewarm_enabled_from(value: Option<&str>) -> bool {
    value.map_or(true, |value| value.trim() != "0")
}

/// Whether async prewarm is enabled, resolved once per process.
#[must_use]
pub fn metalfx_prewarm_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        metalfx_prewarm_enabled_from(std::env::var(METALFX_PREWARM_ENV_VAR).ok().as_deref())
    })
}

/// The prewarm cache directory for `home` and an optional binary-archive
/// override directory, mirroring the existing cache conventions: an
/// absolute `XENORA_BINARY_ARCHIVE_DIR` wins (a relative override is
/// refused, as in the binary-archive session); otherwise the key lives
/// in `metal-binary-archives` under the shared macOS cache root
/// `~/Library/Caches/local.xenora.Xenora` (the `macos_cache_directory`
/// pattern in `crates/loader/src/output_path.rs`), beside the shader
/// binary archives. `None` when neither source yields an absolute path.
#[must_use]
pub fn metalfx_prewarm_dir_from(
    home: Option<&Path>,
    archive_override: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(override_dir) = archive_override {
        return override_dir
            .is_absolute()
            .then(|| override_dir.to_path_buf());
    }
    let home = home?;
    home.is_absolute()
        .then(|| home.join("Library/Caches/local.xenora.Xenora/metal-binary-archives"))
}

/// Path of the persisted prewarm key file in this process, or `None`
/// when no absolute cache directory is available. Unit tests never
/// touch a developer's real cache through the global wrappers
/// (mirroring `slot86_used_pipelines_path` in the loader); tests use
/// [`load_prewarm_key_from`] / [`store_prewarm_key_to`] on explicit
/// paths instead.
#[must_use]
pub fn metalfx_prewarm_key_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        let override_dir = std::env::var_os("XENORA_BINARY_ARCHIVE_DIR").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        metalfx_prewarm_dir_from(home.as_deref(), override_dir.as_deref())
            .map(|dir| dir.join(METALFX_PREWARM_KEY_FILE))
    }
}

/// Read and validate a persisted prewarm key at `path`; `None` when the
/// file is absent, unreadable, or not exactly a parseable key.
#[must_use]
pub fn load_prewarm_key_from(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    MetalFxPrewarmKey::parse(text)?;
    Some(text.to_owned())
}

/// Persist `key_text` at `path` atomically (temporary sibling file then
/// rename, as the binary-archive writers do). Fail-open by contract:
/// callers log and continue, because a lost key only means the next run
/// takes the no-wait path again. The temporary sibling name is unique
/// per store (`<key>.tmp-<n>`), because two configurations may persist
/// concurrently (an `ensure` creation and a resize-settled creation):
/// a shared temporary name would let one store rename the other's
/// bytes, leaving the file holding a key this store never wrote.
pub fn store_prewarm_key_to(path: &Path, key_text: &str) -> std::io::Result<()> {
    static STORE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let sequence = STORE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut temporary = path.to_path_buf();
    temporary.set_extension(format!("tmp-{sequence}"));
    std::fs::write(&temporary, key_text)?;
    std::fs::rename(&temporary, path)
}

struct PersistedPrewarmKey {
    loaded: bool,
    key: Option<String>,
}

fn persisted_key_cache() -> &'static Mutex<PersistedPrewarmKey> {
    static CACHE: OnceLock<Mutex<PersistedPrewarmKey>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(PersistedPrewarmKey {
            loaded: false,
            key: None,
        })
    })
}

/// The persisted key text, loaded from disk once per process and then
/// served from memory, so per-frame `ensure` calls never touch the
/// filesystem. A successful worker creation updates the in-process
/// copy through [`note_prewarm_key_persisted`].
fn persisted_prewarm_key_text() -> Option<String> {
    let mut cache = persisted_key_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.loaded {
        cache.loaded = true;
        cache.key = metalfx_prewarm_key_path().and_then(|path| load_prewarm_key_from(&path));
    }
    cache.key.clone()
}

fn note_prewarm_key_persisted(key_text: &str) {
    let mut cache = persisted_key_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.loaded = true;
    cache.key = Some(key_text.to_owned());
}

/// One prewarmed scaler plus its private output texture, built by the
/// worker for one exact [`MetalFxPrewarmKey`].
pub(super) struct PrewarmPayload {
    config: MetalFxSpatialConfig,
    scaler: Retained<ProtocolObject<dyn MTLFXSpatialScaler>>,
    output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

// SAFETY: the scaler and texture are created by the worker thread
// inside its autorelease pool and handed to the present thread exactly
// once, through the slot mutex. Metal documents its device-created
// objects as usable from any thread once creation completes; the
// payload is never touched concurrently (the slot mutex serializes
// publish/take, and `take_ready` moves ownership to a single taker).
unsafe impl Send for PrewarmPayload {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrewarmSlotKind {
    Pending,
    Ready,
    Failed,
    Consumed,
}

enum PrewarmState {
    Pending,
    Ready(Option<PrewarmPayload>),
    Failed(String),
    Consumed,
}

/// One in-flight or finished prewarm creation. The worker publishes
/// exactly once; present-path callers observe through `kind` and may
/// `take_ready` at most once (a second stage for the same key kicks a
/// fresh creation instead of sharing a stateful scaler object).
pub(super) struct PrewarmSlot {
    state: Mutex<PrewarmState>,
    changed: Condvar,
}

impl PrewarmSlot {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(PrewarmState::Pending),
            changed: Condvar::new(),
        }
    }

    pub(super) fn kind(&self) -> PrewarmSlotKind {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            PrewarmState::Pending => PrewarmSlotKind::Pending,
            PrewarmState::Ready(_) => PrewarmSlotKind::Ready,
            PrewarmState::Failed(_) => PrewarmSlotKind::Failed,
            PrewarmState::Consumed => PrewarmSlotKind::Consumed,
        }
    }

    pub(super) fn publish_ready(&self, payload: PrewarmPayload) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = PrewarmState::Ready(Some(payload));
        self.changed.notify_all();
    }

    pub(super) fn publish_failed(&self, detail: String) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = PrewarmState::Failed(detail);
        self.changed.notify_all();
    }

    pub(super) fn failed_detail(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            PrewarmState::Failed(detail) => Some(detail.clone()),
            _ => None,
        }
    }

    pub(super) fn take_ready(&self) -> Option<PrewarmPayload> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *state {
            PrewarmState::Ready(payload) => {
                let taken = payload.take();
                if taken.is_some() {
                    *state = PrewarmState::Consumed;
                }
                taken
            }
            _ => None,
        }
    }

    /// Block until the worker publishes or `timeout` elapses. Callers
    /// re-check `kind` afterwards; this is only ever called on the
    /// exact-persisted-match path (see [`prewarm_decision`]). The wait
    /// loops to the deadline instead of returning on the first wakeup,
    /// so a spurious wakeup cannot shorten the bounded wait into an
    /// immediate fallback while the worker is about to publish.
    pub(super) fn wait_ready(&self, timeout: Duration) {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if !matches!(&*state, PrewarmState::Pending) {
                return;
            }
            let Some(deadline) = deadline else {
                return;
            };
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if remaining.is_zero() {
                return;
            }
            match self.changed.wait_timeout(state, remaining) {
                Ok((guard, _)) => state = guard,
                Err(poisoned) => state = poisoned.into_inner().0,
            }
        }
    }
}

/// What `ensure` should do about prewarm for one configuration. Pure
/// so the wait policy (the correctness-sensitive part) is testable
/// without a GPU or a worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrewarmDecision {
    /// A ready scaler for exactly this key exists: adopt it.
    Adopt,
    /// In flight and the persisted key matches exactly: bounded wait.
    WaitExactMatch,
    /// In flight (or just consumed by another stage) without an exact
    /// persisted match: fall back this frame, never block.
    FallbackWhilePending,
    /// The worker's creation failed: fail this configuration.
    FailSlot,
    /// No slot yet: kick the worker (the caller then re-decides on the
    /// fresh Pending slot, which may still wait on an exact match).
    Kick,
    /// Prewarm disabled: synchronous creation, the pre-existing path.
    Synchronous,
}

pub(super) fn prewarm_decision(
    slot: Option<PrewarmSlotKind>,
    persisted_exact_match: bool,
    enabled: bool,
) -> PrewarmDecision {
    if !enabled {
        return PrewarmDecision::Synchronous;
    }
    match slot {
        None => PrewarmDecision::Kick,
        Some(PrewarmSlotKind::Ready) => PrewarmDecision::Adopt,
        Some(PrewarmSlotKind::Failed) => PrewarmDecision::FailSlot,
        Some(PrewarmSlotKind::Pending) => {
            if persisted_exact_match {
                PrewarmDecision::WaitExactMatch
            } else {
                PrewarmDecision::FallbackWhilePending
            }
        }
        // Consumed by another stage: this caller cannot adopt a
        // stateful scaler someone else owns, so it falls back and a
        // later frame kicks a fresh creation if still unconfigured.
        Some(PrewarmSlotKind::Consumed) => PrewarmDecision::FallbackWhilePending,
    }
}

/// What `encode` should do about an input-format adaptation for one
/// configuration. Unlike [`prewarm_decision`] there is no wait arm:
/// `encode` runs on the present/encode thread and must never block on
/// scaler creation, exact persisted match or not. Pure so the policy
/// is testable without a GPU or a worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AdaptationDecision {
    /// A ready adapted scaler exists: adopt it and encode this frame.
    Adopt,
    /// Still creating (or just kicked): fall back this frame.
    FallbackPending,
    /// The adapted creation failed: fall back and remember the format.
    FallbackFailed,
    /// Prewarm disabled: build the adapted scaler synchronously (the
    /// explicit `XENORA_METALFX_PREWARM=0` opt-out only).
    Synchronous,
}

pub(super) fn adaptation_decision(
    slot: Option<PrewarmSlotKind>,
    prewarm_enabled: bool,
) -> AdaptationDecision {
    if !prewarm_enabled {
        return AdaptationDecision::Synchronous;
    }
    match slot {
        Some(PrewarmSlotKind::Ready) => AdaptationDecision::Adopt,
        Some(PrewarmSlotKind::Failed) => AdaptationDecision::FallbackFailed,
        // Pending/Consumed/None: the caller kicks (or re-kicks after a
        // consume) through the registry and falls back this frame.
        _ => AdaptationDecision::FallbackPending,
    }
}

/// Upper bound on live entries in the process-wide prewarm registry.
/// Entries are cheap bookkeeping, but a Ready entry also owns a scaler
/// and its private output texture, so the registry must not grow with
/// every (device, configuration) pair a long session ever presents.
const PREWARM_REGISTRY_LIMIT: usize = 4;

/// How long an unadopted Ready entry may sit in the registry before a
/// later call evicts it (and drops its scaler and output texture).
const PREWARM_READY_TTL: Duration = Duration::from_secs(60);

/// One registry entry. Insertion order is the vector order (oldest
/// first), which the bound evicts from; a re-kick of the same key is
/// removed and pushed to the back so it counts as the newest.
struct PrewarmEntry {
    device_ptr: usize,
    key: MetalFxPrewarmKey,
    slot: Arc<PrewarmSlot>,
    inserted: Instant,
}

/// Bounded process-wide prewarm registry, keyed by (device object
/// identity, exact key). Small by construction (at most
/// [`PREWARM_REGISTRY_LIMIT`] entries), so linear scans are cheaper
/// than a second index that would have to stay in insertion order.
#[derive(Default)]
struct PrewarmRegistry {
    entries: Vec<PrewarmEntry>,
}

impl PrewarmRegistry {
    fn get(&self, device_ptr: usize, key: MetalFxPrewarmKey) -> Option<&Arc<PrewarmSlot>> {
        self.entries
            .iter()
            .find(|entry| entry.device_ptr == device_ptr && entry.key == key)
            .map(|entry| &entry.slot)
    }

    fn insert(&mut self, device_ptr: usize, key: MetalFxPrewarmKey, slot: Arc<PrewarmSlot>) {
        self.entries
            .retain(|entry| !(entry.device_ptr == device_ptr && entry.key == key));
        self.entries.push(PrewarmEntry {
            device_ptr,
            key,
            slot,
            inserted: Instant::now(),
        });
        // A newer configuration for the same device makes older Ready
        // payloads unreachable: adoption requires an exact key match, so
        // their scalers and output textures would otherwise be retained
        // forever. Pending entries are left to their worker and the bound.
        self.entries.retain(|entry| {
            !(entry.device_ptr == device_ptr
                && entry.key != key
                && entry.slot.kind() == PrewarmSlotKind::Ready)
        });
        // A successful prewarm that no stage ever adopted expires too.
        self.entries.retain(|entry| {
            !(entry.slot.kind() == PrewarmSlotKind::Ready
                && entry.inserted.elapsed() >= PREWARM_READY_TTL)
        });
        // Bound the registry, discarding the oldest entries first.
        let excess = self.entries.len().saturating_sub(PREWARM_REGISTRY_LIMIT);
        self.entries.drain(..excess);
    }

    fn remove(&mut self, device_ptr: usize, key: MetalFxPrewarmKey, slot: &Arc<PrewarmSlot>) {
        if let Some(index) = self.entries.iter().position(|entry| {
            entry.device_ptr == device_ptr && entry.key == key && Arc::ptr_eq(&entry.slot, slot)
        }) {
            self.entries.remove(index);
        }
    }
}

/// Process-wide prewarm registry, keyed by (device object identity,
/// exact key). Initialised once (the dispatch-once shape); insertion
/// of a Pending slot is the once-per-key kick: only the inserter
/// spawns the worker, so creation for a key happens at most once per
/// adoption cycle no matter how many frames race it.
fn prewarm_registry() -> &'static Mutex<PrewarmRegistry> {
    static REGISTRY: OnceLock<Mutex<PrewarmRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(PrewarmRegistry::default()))
}

pub(super) fn prewarm_slot_for(
    device_ptr: usize,
    key: MetalFxPrewarmKey,
) -> (Arc<PrewarmSlot>, bool) {
    let mut registry = prewarm_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(slot) = registry.get(device_ptr, key)
        && slot.kind() != PrewarmSlotKind::Consumed
    {
        return (slot.clone(), false);
    }
    let slot = Arc::new(PrewarmSlot::new());
    registry.insert(device_ptr, key, slot.clone());
    (slot, true)
}

/// Remove `slot` from the registry for `(device_ptr, key)` — but only
/// if it is still the registered slot. A stage that observed this
/// slot's failure evicts it (its own `failed_config` /
/// unsupported-format memory keeps the failure sticky for that stage),
/// so a *later* stage in the same process may retry creation for the
/// key instead of inheriting one transient failure forever. The
/// identity guard keeps a slow observer from evicting a fresh slot a
/// racing stage has already kicked.
pub(super) fn evict_prewarm_slot(
    device_ptr: usize,
    key: MetalFxPrewarmKey,
    slot: &Arc<PrewarmSlot>,
) {
    let mut registry = prewarm_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.remove(device_ptr, key, slot);
}

#[derive(Debug)]
enum SpatialBuildError {
    ScalerCreationFailed,
    OutputAllocationFailed,
}

/// Build the scaler and its private output texture for `config` off
/// the present thread (worker) or on it (synchronous fallback). The
/// two failure kinds stay distinct so one-time fallback logging keeps
/// its existing reasons on the synchronous path.
fn build_spatial_scaler_and_output(
    device: &ProtocolObject<dyn MTLDevice>,
    config: MetalFxSpatialConfig,
) -> Result<PrewarmPayload, SpatialBuildError> {
    let scaler =
        build_spatial_scaler(device, config).ok_or(SpatialBuildError::ScalerCreationFailed)?;
    // SAFETY: `scaler` was just created above for this configuration.
    let output_usage = spatial_output_texture_usage(unsafe { scaler.outputTextureUsage() });
    // SAFETY: extents were validated by the caller before the kick
    // (`metalfx_spatial_config_rejection` in `ensure`) and RGBA8Unorm
    // is valid on all Apple GPUs; the descriptor is fully initialized
    // before allocation.
    let texture_descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            config.output_format,
            config.output_width,
            config.output_height,
            false,
        )
    };
    texture_descriptor.setStorageMode(MTLStorageMode::Private);
    texture_descriptor.setUsage(output_usage);
    let output_texture = device
        .newTextureWithDescriptor(&texture_descriptor)
        .ok_or(SpatialBuildError::OutputAllocationFailed)?;
    Ok(PrewarmPayload {
        config,
        scaler,
        output_texture,
    })
}

/// What a prewarm worker builds. `Full` is the `ensure` path (scaler
/// plus a fresh private output texture, and the persisted key on
/// success). `ScalerOnly` is encode-time format adaptation: the stage
/// already owns the output texture the presenter samples, so the
/// worker builds just the adapted scaler and carries a clone of that
/// texture in its payload (adoption swaps only the scaler). Adaptation
/// builds never persist a key, so they cannot evict the `ensure` key
/// the next launch's bounded wait depends on.
enum PrewarmBuild {
    Full,
    ScalerOnly {
        output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    },
}

// SAFETY: same shape as `PrewarmPayload` below — the output texture
// clone is handed to the worker exactly once (through the spawn) and
// inside the worker is only moved into the payload and published
// through the slot mutex; it is never messaged concurrently.
unsafe impl Send for PrewarmBuild {}

/// Spawn the utility-QoS worker that builds the scaler for `key` and
/// publishes it into `slot`. A `Full` success also persists the exact
/// key, so the next run may take the bounded-wait path for this
/// configuration; the in-process persisted-key copy is updated only
/// when that store actually succeeded. Spawn failure publishes a
/// failed slot instead of stranding callers.
fn spawn_spatial_prewarm(
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    config: MetalFxSpatialConfig,
    key: MetalFxPrewarmKey,
    slot: Arc<PrewarmSlot>,
    build_kind: PrewarmBuild,
) {
    let persist_key = matches!(build_kind, PrewarmBuild::Full);
    let slot_for_worker = slot.clone();
    let build = move || {
        let slot = &slot_for_worker;
        // SAFETY: the utility raw value comes from the closed
        // `MetalFxThreadQos` set; the `_self_np` form applies to this
        // worker thread only. Utility QoS keeps the (potentially
        // shader-compiling) creation off the present thread's budget
        // without starving it entirely.
        let _ = unsafe { pthread_set_qos_class_self_np(MetalFxThreadQos::Utility.raw(), 0) };
        autoreleasepool(|_| {
            let built = match build_kind {
                PrewarmBuild::Full => build_spatial_scaler_and_output(&device, config),
                PrewarmBuild::ScalerOnly { output_texture } => {
                    build_spatial_scaler(&device, config)
                        .map(|scaler| PrewarmPayload {
                            config,
                            scaler,
                            output_texture,
                        })
                        .ok_or(SpatialBuildError::ScalerCreationFailed)
                }
            };
            match built {
                Ok(payload) => {
                    if persist_key {
                        let key_text = key.encode();
                        match metalfx_prewarm_key_path() {
                            Some(path) => match store_prewarm_key_to(&path, &key_text) {
                                Ok(()) => note_prewarm_key_persisted(&key_text),
                                Err(error) => {
                                    eprintln!(
                                        "[metalfx] persisting scaler prewarm key to {} failed ({error}); \
                                         next run will not take the exact-match wait for this configuration",
                                        path.display()
                                    );
                                }
                            },
                            None => {
                                eprintln!(
                                    "[metalfx] no absolute cache directory for the scaler prewarm key; \
                                 next run will not take the exact-match wait for this configuration"
                                );
                            }
                        }
                    }
                    slot.publish_ready(payload);
                }
                Err(SpatialBuildError::ScalerCreationFailed) => {
                    let context = if persist_key { "prewarm" } else { "adaptation" };
                    slot.publish_failed(format!(
                    "newSpatialScalerWithDevice returned nil for {:?} input {}x{} -> {}x{} ({context})",
                    config.input_format,
                    config.input_width,
                    config.input_height,
                    config.output_width,
                    config.output_height,
                ));
                }
                Err(SpatialBuildError::OutputAllocationFailed) => {
                    slot.publish_failed(format!(
                        "private RGBA8 output texture allocation failed for {}x{} (prewarm)",
                        config.output_width, config.output_height
                    ));
                }
            }
        });
    };
    match std::thread::Builder::new()
        .name("xenora-metalfx-prewarm".to_owned())
        .spawn(build)
    {
        Ok(_) => {}
        Err(error) => {
            slot.publish_failed(format!("prewarm worker thread spawn failed: {error}"));
        }
    }
}

fn log_spatial_active(config: MetalFxSpatialConfig) {
    eprintln!(
        "[metalfx] spatial scaling active ({}x{} {:?} -> {}x{} {:?}, private intermediate)",
        config.input_width,
        config.input_height,
        config.input_format,
        config.output_width,
        config.output_height,
        config.output_format,
    );
}

/// Outcome of one async encode-time format adaptation attempt.
pub(super) enum AdaptationAttempt {
    /// The adapted scaler is live; encode may proceed this frame.
    Adopted,
    /// Still creating: fall back this frame, retry adoption next frame.
    Pending,
    /// Creation failed: the caller remembers the format as unsupported.
    Failed(String),
}

/// Outcome of the prewarm branch in `MetalFxSpatialStage::ensure`.
enum PrewarmAdoption {
    Adopted(MetalFxSpatialPrepared),
    /// Still creating (or just kicked): fall back this frame.
    Pending,
    Failed(String),
}

/// Reusable spatial-scaling stage: one `MTLFXSpatialScaler` plus its
/// private output texture, recreated only when the configuration changes.
///
/// Not thread-safe; the presenter uses it from its single encode thread.
/// Every failure is remembered for its configuration and logged once per
/// reason, after which the caller falls back to conventional scaling.
pub struct MetalFxSpatialStage {
    config: Option<MetalFxSpatialConfig>,
    scaler: Option<Retained<ProtocolObject<dyn MTLFXSpatialScaler>>>,
    output_texture: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    pub(super) failed_config: Option<MetalFxSpatialConfig>,
    /// Scalers created by this stage over its lifetime (the Swift
    /// stage's `scalerCreations`): reuse and live-resize suppression are
    /// observable through it. Encode-time format adaptations count too:
    /// each adopted adapted scaler is a creation for the same extents
    /// configuration.
    scaler_creations: u64,
    pub(super) logged_reasons: HashSet<&'static str>,
    /// Input format whose encode-time adaptation already returned nil;
    /// remembered so an unsupported format does not retry scaler creation
    /// every frame. Cleared with the stage on configuration change.
    pub(super) unsupported_adapted_format: Option<MTLPixelFormat>,
    pub(super) adaptation_logged: bool,
}

impl Default for MetalFxSpatialStage {
    fn default() -> Self {
        Self::new()
    }
}

impl MetalFxSpatialStage {
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: None,
            scaler: None,
            output_texture: None,
            failed_config: None,
            scaler_creations: 0,
            logged_reasons: HashSet::new(),
            unsupported_adapted_format: None,
            adaptation_logged: false,
        }
    }

    /// The configuration of the live scaler, if one is active.
    #[must_use]
    pub const fn config(&self) -> Option<MetalFxSpatialConfig> {
        self.config
    }

    /// Scalers created by this stage over its lifetime.
    #[must_use]
    pub const fn scaler_creations(&self) -> u64 {
        self.scaler_creations
    }

    /// The live private intermediate when it already matches an output
    /// extent/format the Lanczos stage could reuse (see
    /// [`lanczos_intermediate_reusable`]); `None` otherwise.
    #[must_use]
    pub fn intermediate_for(
        &self,
        output_width: usize,
        output_height: usize,
        output_format: MTLPixelFormat,
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let texture = self.output_texture.as_ref()?;
        lanczos_intermediate_reusable(
            texture.width(),
            texture.height(),
            texture.pixelFormat(),
            texture.storageMode(),
            texture.usage(),
            output_width,
            output_height,
            output_format,
        )
        .then(|| texture.clone())
    }

    /// Log one fallback reason the first time it is seen. `detail` is a
    /// closure because a persistent cause re-enters the fallback on every
    /// presented frame: building the message eagerly would allocate a
    /// `String` per frame for text that is printed once.
    pub(super) fn log_fallback_once(
        &mut self,
        reason: &'static str,
        detail: impl FnOnce() -> String,
    ) {
        if self.logged_reasons.insert(reason) {
            eprintln!(
                "[metalfx] spatial scaling falling back to conventional scaling ({reason}): {}",
                detail()
            );
        }
    }

    fn fail(
        &mut self,
        config: MetalFxSpatialConfig,
        reason: &'static str,
        detail: impl FnOnce() -> String,
    ) {
        self.config = None;
        self.scaler = None;
        self.output_texture = None;
        self.failed_config = Some(config);
        self.unsupported_adapted_format = None;
        self.adaptation_logged = false;
        self.log_fallback_once(reason, detail);
    }

    /// Create or reuse the scaler and private output texture for `config`.
    ///
    /// Returns `None` (with a one-time log) when the OS or device lacks
    /// spatial scaling, the configuration is not an upscale, or creation
    /// fails; the caller then uses the conventional path for this frame.
    /// With prewarm enabled (default), the first miss for a configuration
    /// also returns `None` (logged once as `prewarm-pending`) while a
    /// utility-QoS worker creates the scaler; a later frame adopts the
    /// finished scaler for exactly this configuration. See the prewarm
    /// section above `build_spatial_scaler_and_output`.
    pub fn ensure(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> Option<MetalFxSpatialPrepared> {
        if let Some(rejection) = metalfx_spatial_config_rejection(&config) {
            self.fail(config, rejection, || match rejection {
                "invalid-extent" => format!(
                    "spatial scaling needs valid nonzero extents within {MAX_PRESENT_DIMENSION}, \
                     got {}x{} -> {}x{}",
                    config.input_width,
                    config.input_height,
                    config.output_width,
                    config.output_height,
                ),
                "input-content-out-of-range" => format!(
                    "spatial scaling picture {}x{} does not lie inside presented buffer {}x{}",
                    config.input_content_width,
                    config.input_content_height,
                    config.input_width,
                    config.input_height,
                ),
                _ => format!(
                    "spatial scaling needs a strictly larger destination than the \
                     {}x{} picture, got destination {}x{}",
                    config.input_content_width,
                    config.input_content_height,
                    config.output_width,
                    config.output_height,
                ),
            });
            return None;
        }
        // Cache hit ignores the requested input format (see
        // `same_scaler_shape`): the live scaler may already have adapted
        // to the actual source format at encode time.
        if matches!(self.config, Some(live) if same_scaler_shape(live, config))
            && let (Some(scaler), Some(output_texture)) = (&self.scaler, &self.output_texture)
        {
            // SAFETY: `scaler` was created by this stage for this device.
            let required_color_usage = unsafe { scaler.colorTextureUsage() };
            apply_metalfx_present_thread_qos();
            return Some(MetalFxSpatialPrepared {
                required_color_usage,
                output_texture: output_texture.clone(),
            });
        }
        if self.failed_config == Some(config) {
            return None;
        }
        // Configuration changed (or first use): drop the previous scaler
        // before attempting creation so a failure cannot encode stale work.
        // The encode-time format-adaptation block is per-configuration
        // too: an extents/format combination whose adapted scaler build
        // returned nil must not suppress the retry for a *different*
        // configuration that arrives later (see the field docs).
        self.config = None;
        self.scaler = None;
        self.output_texture = None;
        self.unsupported_adapted_format = None;
        self.adaptation_logged = false;

        if !spatial_scaler_os_supported() {
            self.fail(config, "unsupported-os", || {
                format!(
                    "spatial scaling requires macOS {METALFX_SPATIAL_MIN_MACOS_MAJOR} or later \
                     (this Mac runs macOS {})",
                    macos_major_version()
                )
            });
            return None;
        }
        // SAFETY: `device` is the presenter's live Metal device.
        if !unsafe { MTLFXSpatialScalerDescriptor::supportsDevice(device) } {
            self.fail(config, "unsupported-device", || {
                "MTLFXSpatialScalerDescriptor.supportsDevice returned false for this GPU".into()
            });
            return None;
        }

        // Async prewarm (first present for this configuration): kick
        // creation on the utility-QoS worker and fall back this frame
        // instead of stalling the encode thread on scaler creation.
        // `try_prewarm` adopts a ready scaler for exactly this key,
        // waits boundedly only on an exact persisted-key match, and
        // otherwise reports Pending — `failed_config` stays clear, so
        // the next frame retries adoption without recreating anything.
        if metalfx_prewarm_enabled() {
            match self.try_prewarm(device, config) {
                PrewarmAdoption::Adopted(prepared) => return Some(prepared),
                PrewarmAdoption::Pending => {
                    self.log_fallback_once("prewarm-pending", || {
                        format!(
                            "spatial scaler for {}x{} -> {}x{} is being created on a \
                             background thread; conventional scaling until it is ready",
                            config.input_width,
                            config.input_height,
                            config.output_width,
                            config.output_height,
                        )
                    });
                    return None;
                }
                PrewarmAdoption::Failed(detail) => {
                    self.fail(config, "scaler-creation-failed", || detail);
                    return None;
                }
            }
        }

        let payload = match build_spatial_scaler_and_output(device, config) {
            Ok(payload) => payload,
            Err(SpatialBuildError::ScalerCreationFailed) => {
                self.fail(config, "scaler-creation-failed", || {
                    format!(
                        "newSpatialScalerWithDevice returned nil for {}x{} -> {}x{}",
                        config.input_width,
                        config.input_height,
                        config.output_width,
                        config.output_height
                    )
                });
                return None;
            }
            Err(SpatialBuildError::OutputAllocationFailed) => {
                self.fail(config, "output-allocation-failed", || {
                    format!(
                        "private RGBA8 output texture allocation failed for {}x{}",
                        config.output_width, config.output_height
                    )
                });
                return None;
            }
        };
        // SAFETY: `scaler` was just created above for this configuration.
        let required_color_usage = unsafe { payload.scaler.colorTextureUsage() };
        log_spatial_active(config);
        self.scaler_creations += 1;
        self.config = Some(config);
        self.output_texture = Some(payload.output_texture.clone());
        self.scaler = Some(payload.scaler);
        self.failed_config = None;
        apply_metalfx_present_thread_qos();
        Some(MetalFxSpatialPrepared {
            required_color_usage,
            output_texture: payload.output_texture,
        })
    }

    /// Consult (and on first sight, kick) the async prewarm for
    /// `config` on `device`. See the prewarm section above: adoption
    /// requires the slot's key to be exactly `config`'s key, and the
    /// only blocking case is a bounded wait when the persisted key
    /// from a previous run matches exactly.
    fn try_prewarm(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> PrewarmAdoption {
        let key = MetalFxPrewarmKey::for_spatial(config);
        let persisted_exact = key.matches_persisted(persisted_prewarm_key_text().as_deref());
        // Retain the device once: the registry keys slots by device
        // object identity, and the worker needs its own retain.
        let device_retained = Message::retain(device);
        let device_ptr = Retained::as_ptr(&device_retained) as usize;
        let (slot, inserted) = prewarm_slot_for(device_ptr, key);
        if inserted {
            spawn_spatial_prewarm(
                device_retained,
                config,
                key,
                slot.clone(),
                PrewarmBuild::Full,
            );
        }
        // The decision is re-derived after a bounded wait as well as
        // before it: a wait that times out falls back, a wait that
        // lands adopts below without a second decision round.
        for waited in [false, true] {
            match prewarm_decision(Some(slot.kind()), persisted_exact, true) {
                PrewarmDecision::Adopt => {
                    let Some(payload) = slot.take_ready() else {
                        // Another stage took it between the kind check
                        // and the take: fall back and retry next frame.
                        return PrewarmAdoption::Pending;
                    };
                    debug_assert_eq!(payload.config, config);
                    // SAFETY: `payload.scaler` was created by the worker
                    // for exactly this configuration on this device.
                    let required_color_usage = unsafe { payload.scaler.colorTextureUsage() };
                    log_spatial_active(config);
                    self.scaler_creations += 1;
                    self.config = Some(config);
                    self.output_texture = Some(payload.output_texture.clone());
                    self.scaler = Some(payload.scaler);
                    self.failed_config = None;
                    apply_metalfx_present_thread_qos();
                    return PrewarmAdoption::Adopted(MetalFxSpatialPrepared {
                        required_color_usage,
                        output_texture: payload.output_texture,
                    });
                }
                PrewarmDecision::WaitExactMatch if !waited => {
                    slot.wait_ready(METALFX_PREWARM_EXACT_MATCH_WAIT);
                }
                PrewarmDecision::FailSlot => {
                    // Evict so a later stage may retry this key; this
                    // stage's `failed_config` (set by the caller from
                    // the returned failure) keeps it sticky here.
                    evict_prewarm_slot(device_ptr, key, &slot);
                    return PrewarmAdoption::Failed(
                        slot.failed_detail()
                            .unwrap_or_else(|| "prewarm scaler creation failed".to_owned()),
                    );
                }
                PrewarmDecision::FallbackWhilePending
                | PrewarmDecision::WaitExactMatch
                | PrewarmDecision::Kick
                | PrewarmDecision::Synchronous => {
                    return PrewarmAdoption::Pending;
                }
            }
        }
        PrewarmAdoption::Pending
    }

    /// Swap in an adapted scaler for the same extents/output (only the
    /// input format changed), count the creation, and log the adaptation
    /// once per configuration. The prepared output texture is kept.
    fn adopt_adapted_scaler(
        &mut self,
        scaler: Retained<ProtocolObject<dyn MTLFXSpatialScaler>>,
        adapted: MetalFxSpatialConfig,
    ) {
        self.scaler = Some(scaler);
        self.config = Some(adapted);
        self.scaler_creations += 1;
        if !self.adaptation_logged {
            self.adaptation_logged = true;
            eprintln!(
                "[metalfx] spatial scaling adapted to {:?} input ({}x{} -> {}x{})",
                adapted.input_format,
                adapted.input_width,
                adapted.input_height,
                adapted.output_width,
                adapted.output_height,
            );
        }
    }

    /// Consult (and on first sight, kick) the async adaptation worker
    /// for `adapted` on `device`. Never waits: a pending slot reports
    /// `Pending` so `encode` falls back this frame instead of stalling
    /// the encode thread on `newSpatialScalerWithDevice:`. A failed
    /// slot is evicted (a later stage may retry); this stage remembers
    /// the format through `unsupported_adapted_format`, set by the
    /// caller from the returned `Failed`.
    pub(super) fn try_adapt_scaler(
        &mut self,
        device: Retained<ProtocolObject<dyn MTLDevice>>,
        adapted: MetalFxSpatialConfig,
    ) -> AdaptationAttempt {
        let Some(output_texture) = self.output_texture.clone() else {
            return AdaptationAttempt::Failed("no prepared output texture to adapt to".to_owned());
        };
        let key = MetalFxPrewarmKey::for_spatial(adapted);
        let device_ptr = Retained::as_ptr(&device) as usize;
        let (slot, inserted) = prewarm_slot_for(device_ptr, key);
        if inserted {
            spawn_spatial_prewarm(
                device,
                adapted,
                key,
                slot.clone(),
                PrewarmBuild::ScalerOnly { output_texture },
            );
        }
        match adaptation_decision(Some(slot.kind()), true) {
            AdaptationDecision::Adopt => {
                let Some(payload) = slot.take_ready() else {
                    // Another stage took it between the kind check and
                    // the take: fall back and retry next frame.
                    return AdaptationAttempt::Pending;
                };
                debug_assert_eq!(payload.config, adapted);
                self.adopt_adapted_scaler(payload.scaler, adapted);
                AdaptationAttempt::Adopted
            }
            AdaptationDecision::FallbackFailed => {
                let detail = slot
                    .failed_detail()
                    .unwrap_or_else(|| "adapted scaler creation failed".to_owned());
                evict_prewarm_slot(device_ptr, key, &slot);
                AdaptationAttempt::Failed(detail)
            }
            AdaptationDecision::FallbackPending | AdaptationDecision::Synchronous => {
                // Synchronous is unreachable here (the decision is
                // queried with prewarm enabled); pending covers it.
                AdaptationAttempt::Pending
            }
        }
    }

    /// Encode one upscale of `color_texture` into `command_buffer`.
    ///
    /// The caller must invoke this after the source upload and with no
    /// encoder open on the buffer. Returns `false` (logging once per
    /// reason) when the stage is inactive or the source texture does not
    /// match the configuration, so the caller samples the source directly.
    pub fn encode(
        &mut self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        color_texture: &ProtocolObject<dyn MTLTexture>,
    ) -> bool {
        let Some(config) = self.config else {
            return false;
        };
        if self.scaler.is_none() || self.output_texture.is_none() {
            return false;
        }
        if color_texture.width() != config.input_width
            || color_texture.height() != config.input_height
        {
            self.log_fallback_once("input-mismatch", || {
                format!(
                    "source texture is {}x{} format {:?}, expected {}x{} {:?}",
                    color_texture.width(),
                    color_texture.height(),
                    color_texture.pixelFormat(),
                    config.input_width,
                    config.input_height,
                    config.input_format,
                )
            });
            return false;
        }
        // The configuration's input format is only the presenter's initial
        // guess; the texture in hand is authoritative. Adapt the scaler
        // to a supported source format (same extents, same private output
        // texture) so e.g. BGRA8 texture-path sources engage instead of
        // bypassing on every frame. In the default configuration the
        // adapted scaler is built on the prewarm worker —
        // `newSpatialScalerWithDevice:` can stall for hundreds of
        // milliseconds and must not land on the encode thread — so this
        // frame falls back conventionally while it is pending and a
        // later frame adopts it. Synchronous adaptation remains only
        // under the explicit `XENORA_METALFX_PREWARM=0` opt-out.
        // Unsupported formats fall back exactly as an input mismatch did
        // before.
        if color_texture.pixelFormat() != config.input_format {
            let source_format = color_texture.pixelFormat();
            if !spatial_supported_input_format(source_format) {
                self.log_fallback_once("input-format", || {
                    format!(
                        "source texture format {source_format:?} is not a supported \
                         spatial input format ({}x{} {:?} scaler)",
                        config.input_width, config.input_height, config.input_format,
                    )
                });
                return false;
            }
            if self.unsupported_adapted_format == Some(source_format) {
                return false;
            }
            let adapted = MetalFxSpatialConfig {
                input_format: source_format,
                ..config
            };
            let device = color_texture.device();
            if metalfx_prewarm_enabled() {
                match self.try_adapt_scaler(device, adapted) {
                    AdaptationAttempt::Adopted => {}
                    AdaptationAttempt::Pending => {
                        self.log_fallback_once("adaptation-pending", || {
                            format!(
                                "spatial scaler for {source_format:?} input \
                                 ({}x{} -> {}x{}) is being created on a background \
                                 thread; conventional scaling until it is ready",
                                adapted.input_width,
                                adapted.input_height,
                                adapted.output_width,
                                adapted.output_height,
                            )
                        });
                        return false;
                    }
                    AdaptationAttempt::Failed(detail) => {
                        self.unsupported_adapted_format = Some(source_format);
                        self.log_fallback_once("input-format", || detail);
                        return false;
                    }
                }
            } else {
                match build_spatial_scaler(&device, adapted) {
                    Some(scaler) => self.adopt_adapted_scaler(scaler, adapted),
                    None => {
                        self.unsupported_adapted_format = Some(source_format);
                        self.log_fallback_once("input-format", || {
                            format!(
                                "newSpatialScalerWithDevice returned nil for {source_format:?} \
                                 input ({}x{} -> {}x{})",
                                adapted.input_width,
                                adapted.input_height,
                                adapted.output_width,
                                adapted.output_height,
                            )
                        });
                        return false;
                    }
                }
            }
        }
        // Never sample a stale-shape intermediate: the presenter's quad
        // samples whatever `false` here would have left it sampling, so
        // a mismatched output texture falls back to the source (the
        // caller keeps `sampled_texture` as the source on `false`)
        // instead of presenting black or stretched scaler output.
        // Adaptation changes only the input format, so the pre-adaptation
        // `config` copy describes the expected output shape either way.
        let output_facts = self.output_texture.as_ref().map(|texture| {
            (
                texture.width(),
                texture.height(),
                texture.pixelFormat(),
                texture.storageMode(),
            )
        });
        let output_ok = output_facts.is_some_and(|(width, height, format, storage)| {
            spatial_output_matches(&config, width, height, format, storage)
        });
        if !output_ok {
            let (width, height, format, storage) =
                output_facts.unwrap_or((0, 0, config.output_format, MTLStorageMode::Shared));
            self.log_fallback_once("output-mismatch", || {
                format!(
                    "private output texture is {width}x{height} {format:?} {storage:?}, \
                     expected {}x{} {:?} Private",
                    config.output_width, config.output_height, config.output_format,
                )
            });
            return false;
        }
        let (Some(scaler), Some(output_texture), Some(config)) =
            (&self.scaler, &self.output_texture, &self.config)
        else {
            return false;
        };
        // SAFETY: `scaler` is this stage's live scaler.
        let required = unsafe { scaler.colorTextureUsage() };
        if !color_texture.usage().contains(required) {
            self.log_fallback_once("input-usage", || {
                format!(
                    "source texture usage {:?} lacks required {:?}",
                    color_texture.usage(),
                    required
                )
            });
            return false;
        }
        // Geometry guard (module docs, larp-amd #622): the presented
        // texture must match the descriptor extent the live scaler
        // was created for, and the picture must lie inside it. On
        // mismatch, fall back conventionally for this frame instead
        // of encoding a stale-size scaler.
        let Some((content_width, content_height)) =
            metalfx_spatial_input_content(config, (color_texture.width(), color_texture.height()))
        else {
            // Copy the config out of `self` so the deferred detail does
            // not hold a borrow of the stage across the logging call.
            let expected = *config;
            self.log_fallback_once("input-content", || {
                format!(
                    "picture {}x{} does not lie inside presented texture {}x{} \
                     (scaler descriptor {}x{})",
                    expected.input_content_width,
                    expected.input_content_height,
                    color_texture.width(),
                    color_texture.height(),
                    expected.input_width,
                    expected.input_height,
                )
            });
            return false;
        };
        // SAFETY: the caller uploaded `color_texture` into this command
        // buffer's timeline and no encoder is open; both textures outlive
        // the encode (the presenter retains them). `output_texture` is the
        // stage's private RGBA8 texture with the scaler's required usage.
        // `content_width`/`content_height` were validated above to lie
        // inside `color_texture`, matching the descriptor extent.
        unsafe {
            scaler.setColorTexture(Some(color_texture));
            scaler.setInputContentWidth(content_width);
            scaler.setInputContentHeight(content_height);
            scaler.setOutputTexture(Some(output_texture));
            scaler.encodeToCommandBuffer(command_buffer);
        }
        true
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn key(seed: usize) -> MetalFxPrewarmKey {
        MetalFxPrewarmKey {
            mode: MetalFxMode::Spatial,
            input_width: seed,
            input_height: seed,
            input_content_width: seed,
            input_content_height: seed,
            output_width: seed,
            output_height: seed,
            input_format: MTLPixelFormat(80),
            output_format: MTLPixelFormat(80),
            flags: 0,
        }
    }

    fn ready(slot: &PrewarmSlot) {
        // A Ready state with no payload exercises the retention policy
        // without a Metal device or scaler.
        *slot
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = PrewarmState::Ready(None);
    }

    #[test]
    fn prewarm_registry_is_bounded_and_evicts_superseded_ready_entries() {
        // A private registry instance: the process-wide one is shared with
        // parallel tests, and this test inspects exact lengths.
        let mut registry = PrewarmRegistry::default();
        // Distinct devices so only the hard bound can evict.
        for seed in 0..=PREWARM_REGISTRY_LIMIT {
            registry.insert(seed + 1, key(seed), Arc::new(PrewarmSlot::new()));
        }
        assert_eq!(registry.entries.len(), PREWARM_REGISTRY_LIMIT);
        assert!(registry.get(1, key(0)).is_none(), "oldest entry evicted");
        assert!(
            registry
                .get(PREWARM_REGISTRY_LIMIT + 1, key(PREWARM_REGISTRY_LIMIT))
                .is_some(),
            "newest entry retained"
        );

        // A newer configuration for the same device drops an unadopted
        // Ready payload immediately instead of retaining it forever.
        let mut registry = PrewarmRegistry::default();
        let device = 0x5151;
        let stale = Arc::new(PrewarmSlot::new());
        ready(&stale);
        registry.insert(device, key(0), stale);
        registry.insert(device, key(1), Arc::new(PrewarmSlot::new()));
        assert!(registry.get(device, key(0)).is_none());
        assert!(registry.get(device, key(1)).is_some());
        assert_eq!(registry.entries.len(), 1);
    }
}
