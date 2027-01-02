/// Colour space of an HDR10 (PQ over BT.2020) plane:
/// `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`. Matches larp's
/// `HDR10_COLOUR_SPACE` (`larp-gpu/src/queue.rs`).
pub(crate) const HDR10_COLOUR_SPACE: u32 = 12;

/// `XENORA_PHOENIX_V36_8_PRESENT_RESOLVE=1`, read per present rather than
/// latched: the presentation tests set and clear it mid-process (under
/// `PRESENT_RESOLVE_ENV_LOCK`), so a process-wide cache would keep whatever
/// value the first present in the process saw. The two reads per present are
/// deliberate; see `frame_content_enabled` for the switches that are latched
/// because no test mutates them.
fn present_resolve_switch() -> bool {
    std::env::var_os("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE").is_some_and(|v| v == "1")
}

#[link(name = "System")]
unsafe extern "C" {
    /// CommonCrypto's SHA-256; on Apple Silicon it runs the ARMv8 SHA2
    /// instructions, as does the RustCrypto backend built here when sha2's
    /// `asm-aarch64` feature is enabled (it falls back to software on CPUs
    /// without the instructions).
    fn CC_SHA256(data: *const u8, len: u32, md: *mut u8) -> *mut u8;
}

/// SHA-256 of `bytes` through CommonCrypto: identical digest to
/// `sha2::Sha256`, hardware-accelerated on Apple Silicon. Used for the
/// per-present frame evidence, which walks a whole frame each time.
fn present_frame_sha256(bytes: &[u8]) -> [u8; 32] {
    let mut digest = [0u8; 32];
    let len = u32::try_from(bytes.len()).expect("presented frame fits in u32");
    // SAFETY: `bytes` is live for `len` bytes and `digest` is a live
    // 32-byte buffer; CC_SHA256 reads `len` bytes and writes exactly 32.
    unsafe { CC_SHA256(bytes.as_ptr(), len, digest.as_mut_ptr()) };
    digest
}

/// Upper bound on planes admitted by one console present. The guest hands
/// the display one or two planes (a scene plane plus, where its video
/// settings ask for a user interface of its own size, a second plane its
/// HUD phase draws the whole interface into); eight leaves headroom while
/// keeping guest-memory walks and composition bounded and checked.
pub(crate) const MAX_PRESENT_PLANES: usize = 8;

/// Retention ceilings for the swapchain presented-frame history
/// (`presented_frames`, read back through `presented_frames_snapshot`):
/// at most this many frames, and at most this many retained pixel bytes
/// across them. The entry cap alone left retained host memory
/// proportional to frame size (256 frames of 4096x4096 RGBA8 would
/// retain ~8 GiB of pixel clones) with no byte ceiling — the shape
/// The Wine reference launcher's UMA work caps with a machine-scaled kept-level ceiling:
/// The Wine reference launcher PR #11 raised the 16 GB set's kept-mip ceiling from
/// its 128 MiB floor to 320 MiB (kept levels found 22-38% -> 53-71% at
/// an unchanged 11.5 GiB peak), while issue #25 warns that the
/// 16,384 MiB experiment there (about 3 GiB actually retained) must not
/// be applied to a 16 GB Mac. 320 MiB here is a ceiling, not an
/// allocation: frames small enough that 256 of them total less keep the
/// existing entry-cap behaviour untouched, and the single newest frame
/// is always kept even if it alone exceeds the byte ceiling.
const PRESENTED_FRAMES_MAX_ENTRIES: usize = 256;
const PRESENTED_FRAMES_MAX_BYTES: usize = 320 * 1024 * 1024;

/// Evict oldest presented frames until both retention ceilings in
/// [`trim_presented_frames`] hold or only the newest frame remains.
fn trim_presented_frames_with_caps(
    frames: &mut std::collections::VecDeque<SwapChainPresentedFrame>,
    max_entries: usize,
    max_bytes: usize,
) -> usize {
    let Some(newest) = frames.back() else {
        return 0;
    };
    let newest_bytes = newest.pixels.len();
    let mut total: usize = frames.iter().map(|frame| frame.pixels.len()).sum();
    while frames.len() > 1 && (frames.len() > max_entries || total > max_bytes) {
        total -= frames.pop_front().expect("older frame").pixels.len();
    }
    total - newest_bytes
}

/// [`trim_presented_frames_with_caps`] at the production ceilings.
fn trim_presented_frames(
    frames: &mut std::collections::VecDeque<SwapChainPresentedFrame>,
) -> usize {
    trim_presented_frames_with_caps(
        frames,
        PRESENTED_FRAMES_MAX_ENTRIES,
        PRESENTED_FRAMES_MAX_BYTES,
    )
}

/// Bytes per guest plane record in a `PresentX` planes array: 72-byte
/// records holding the frame token at +0, the resource count at +8, the
/// resources pointer at +16, the source pointer at +24, the placement
/// pointer at +32, and the colour space at +0x28 (larp's `queue::Plane`).
const PRESENT_PLANE_RECORD_BYTES: u64 = 72;

/// Stride-sniff fallback bounds (see [`sniff_guest_present_planes`]): only
/// used when the fixed 72-byte parse yields fewer valid planes than the
/// guest claimed, capped at four planes so a wrong-stride array wider than
/// that never walks guest memory further than the primary parse would.
const PRESENT_SNIFF_MAX_PLANES: u64 = 4;
const PRESENT_SNIFF_MIN_STRIDE_BYTES: u64 = 24;
const PRESENT_SNIFF_MAX_STRIDE_BYTES: u64 = 256;
const PRESENT_SNIFF_STRIDE_STEP_BYTES: u64 = 8;

/// One resolved display plane for
/// [`GraphicsContext::present_display_planes`]: a validated texture handle
/// plus the colour space from its guest plane record. Only the plane's
/// first resource is presented, mirroring larp's present, which shows each
/// plane's first resource. Source and placement are not interpreted: every
/// plane covers the whole output, as larp composes them. `token` is the
/// guest plane record's frame token (+0), carried so a successful present
/// can mark that token flipped (the present admission path records it;
/// the token is a value, not a guest pointer, so nothing writes back to
/// guest memory for it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PresentPlane {
    /// Position of this plane in the guest's original `PresentX` array
    /// (0-based), preserved through every host-side filtering step. The
    /// service layer drops planes whose resource is unregistered and
    /// admission below drops structurally unusable ones; without this
    /// field either step would silently re-index the survivors, so an
    /// operator's `XENORA_PRESENT_PLANE=0` (or the bottom-first order)
    /// could name a different guest plane than intended and a promoted
    /// overlay would look like plane 0 in the logs.
    pub guest_index: usize,
    pub token: u64,
    pub resource: GraphicsHandle,
    pub count: u32,
    pub resources_null: bool,
    pub colour_space: u32,
}

/// One guest plane record parsed by [`parse_guest_present_planes`], before
/// the caller maps `first_resource` (a guest object pointer) to a handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuestPresentPlane {
    /// Record position in the guest's `PresentX` array, before any
    /// host-side filtering drops or compacts records.
    pub guest_index: usize,
    pub token: u64,
    pub count: u32,
    pub resources_null: bool,
    pub first_resource: u64,
    pub colour_space: u32,
}

/// Parse a `XENORA_PRESENT_PLANE` value: a plain decimal index, or
/// nothing (unset, empty, negative, or non-numeric values are ignored).
fn parse_present_plane_override(value: Option<&str>) -> Option<usize> {
    value.and_then(|value| value.trim().parse::<usize>().ok())
}

/// The `XENORA_PRESENT_PLANE` override, read once per process and cached:
/// the value is operator diagnostics set before launch, and re-reading it
/// on every present would also let a mid-run environment mutation change
/// which plane is the base between frames. An out-of-range index is
/// ignored at selection time (see [`select_present_base_plane`]).
fn present_plane_env_override() -> Option<usize> {
    static OVERRIDE: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        parse_present_plane_override(
            std::env::var_os("XENORA_PRESENT_PLANE")
                .as_deref()
                .and_then(|value| value.to_str()),
        )
    })
}

/// Parse a `XENORA_PRESENT_ORDER` value: `bottom-first`, `in-order` and
/// `guest-order` select bottom-first guest order; anything else (unset,
/// empty, unknown) leaves the default rule order in `present_display_planes`.
fn parse_present_bottom_first(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some("bottom-first") | Some("in-order") | Some("guest-order")
    )
}

/// The `XENORA_PRESENT_ORDER=bottom-first` switch, read once per process
/// and cached like [`present_plane_env_override`]. Bottom-first is the
/// native-reference/the Metal reference port order: every plane is shown in title order with
/// guest plane 0 as the opaque base, and a present whose plane 0 is
/// missing is dropped rather than promoting a later plane. Explicit env
/// use stays opt-in (see the rule order in
/// [`select_present_base_plane_with_rule`]) so a live run can A/B it
/// against the default on the same title; the narrower Series S
/// two-plane shape instead selects bottom-first by default
/// (`series-s-2plane`).
fn present_bottom_first_override() -> bool {
    static BOTTOM_FIRST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BOTTOM_FIRST.get_or_init(|| {
        parse_present_bottom_first(
            std::env::var_os("XENORA_PRESENT_ORDER")
                .as_deref()
                .and_then(|value| value.to_str()),
        )
    })
}

/// Parse a `XENORA_PRESENT_SHA256` value: only an exact `0` (after
/// trimming) disables the per-present SHA-256; unset, empty, and every
/// other value keep it. Default-on, unlike the opt-in
/// `XENORA_PHOENIX_V36_8_FRAME_CONTENT=1` trace at the multiplane
/// present, because the swapchain digest is not log-only: it is the
/// stored `pixel_sha256` evidence field on every retained presented
/// frame, and loader/CLI acceptance checks assert that distinct
/// frames carry distinct digests. No production dedup reads the
/// digest, so an operator who has measured the unconditional walk
/// over a full 4K frame on the present thread may opt out with `=0`
/// (the stored digest is then zero and must not be read as evidence);
/// the default path is unchanged.
fn parse_present_sha256_enabled(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// Parse a `XENORA_PRESENT_HISTORY` value: only an exact `1` enables
/// retention of the swapchain presented-frame history (the 256-entry /
/// 320 MiB list `presented_frames_snapshot` reads back). Off by default:
/// the history is evidence, and retaining it copies every presented frame
/// for the life of the context while no production path consumes it.
/// Unlike the digest gate this is opt-in, and the two are independent:
/// `XENORA_PRESENT_HISTORY=1` keeps the digest path's default-on
/// behaviour for the frames it retains.
fn parse_present_history_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The `XENORA_PRESENT_HISTORY=1` opt-in, read when a
/// [`GraphicsContext`] is created (see `GraphicsContext::new`); a context
/// can also switch it at runtime through
/// `GraphicsContext::set_presented_frame_history`.
fn present_frame_history_enabled() -> bool {
    parse_present_history_enabled(
        std::env::var_os("XENORA_PRESENT_HISTORY")
            .as_deref()
            .and_then(|value| value.to_str()),
    )
}

/// The `XENORA_PRESENT_SHA256=0` opt-out, read once per process and
/// cached like [`present_bottom_first_override`].
fn present_swapchain_sha256_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_present_sha256_enabled(
            std::env::var_os("XENORA_PRESENT_SHA256")
                .as_deref()
                .and_then(|value| value.to_str()),
        )
    })
}

/// Select the base plane index over `planes`, in rule order:
///
/// 1. the `XENORA_PRESENT_PLANE` override, matched against each plane's
///    preserved guest index (an index no admitted plane carries is
///    ignored and selection falls through — it never selects the
///    admitted plane that merely sits at that slice position);
/// 1b. bottom-first guest order when `bottom_first` is set (see
///    [`present_bottom_first_override`]): the admitted plane with guest
///    index 0, or no base at all when none carries it (the caller drops
///    the present rather than promoting a later plane);
/// 2. the first HDR10 plane with a nonempty, non-null resource list —
///    under an HDR10 output the guest gives the interface plane first
///    (sRGB) and the scene second (HDR10 colour space), and the scene is
///    the base the interface is laid over (larp's `queue::base_plane`);
/// 2b. the Series S two-plane shape: exactly two admitted planes, guest
///    plane 0 present, and the later plane's area strictly larger than
///    guest plane 0's — guest plane 0 is the base (bottom-first) even
///    though the later plane is larger. HDR10 (step 2) stays ahead of
///    this rule: its colour space plus resource list explicitly encodes
///    the scene base, a stronger guest signal than the size heuristic.
///    The present path also blends overlays premultiplied for this rule
///    (see `present_display_planes_with_memory`);
/// 3. the largest drawn plane, but only when its first-resource area is
///    strictly greater than plane 0's area (Series X largest-area shape:
///    a small UI/clear plane first, the full-size scene second). Ties
///    keep the earliest plane, so an equal-area later plane never
///    displaces plane 0 — the Series S shape where plane 0 is the scene
///    even when it was never drawn on this path, and the clear-only
///    transparent-base shape where the drawn HUD blends over plane 0;
/// 3b. when `demote_plane0` says plane 0 is a stale repeat or
///    clear-only, the first later fresh plane whose area equals
///    plane 0's (nonzero) area — an equal-area fresh plane displaces
///    a demoted plane 0 even though step 3's strict-greater tie rule
///    would keep plane 0;
/// 4. plane 0.
///
/// `areas`, `drawn` and `fresh` are parallel to `planes` when the caller
/// knows the snapshots' geometry and epoch evidence
/// ([`GraphicsContext::present_display_planes`] supplies all three);
/// missing entries read as area 0 / not drawn / not fresh, so steps 3
/// and 3b yield nothing and selection falls back to plane 0.
/// `PresentPlane` itself carries no geometry, so steps 3 and 3b can
/// only run where snapshots do.
fn select_present_base_plane(
    planes: &[PresentPlane],
    areas: &[usize],
    drawn: &[bool],
    env_override: Option<usize>,
) -> Option<usize> {
    select_present_base_plane_with_rule(planes, areas, drawn, &[], false, false, env_override)
        .map(|(index, _)| index)
}

/// Slice index of guest plane 0 in the Series S two-plane shape: exactly
/// two admitted planes, guest plane 0 present, and the other plane's
/// area strictly larger than guest plane 0's. `areas` is parallel to
/// `planes`; missing or zero areas never match.
fn series_s_two_plane_base_index(planes: &[PresentPlane], areas: &[usize]) -> Option<usize> {
    if planes.len() != 2 {
        return None;
    }
    let base = planes.iter().position(|plane| plane.guest_index == 0)?;
    let other = 1 - base;
    let base_area = areas.get(base).copied().unwrap_or(0);
    let other_area = areas.get(other).copied().unwrap_or(0);
    (base_area > 0 && other_area > base_area).then_some(base)
}

/// [`select_present_base_plane`] plus a short tag naming the rule that
/// fired (`env-override`, `bottom-first`, `hdr10`, `series-s-2plane`,
/// `largest-drawn`, `fresh-equal-area`, or `plane0`), carried on the MULTIPLANE-PRESENTED
/// line so a present log shows which rule chose the base without
/// re-deriving it from the plane list. Rule order: env override by
/// guest index, then bottom-first (guest plane 0, or `None` when no
/// admitted plane carries guest index 0), then HDR10, then the
/// snapshot-evidence rules. The returned index is always a slice
/// position in `planes`; callers report the guest index alongside it.
fn select_present_base_plane_with_rule(
    planes: &[PresentPlane],
    areas: &[usize],
    drawn: &[bool],
    fresh: &[bool],
    demote_plane0: bool,
    bottom_first: bool,
    env_override: Option<usize>,
) -> Option<(usize, &'static str)> {
    if planes.is_empty() {
        return None;
    }
    if let Some(wanted) = env_override
        && let Some(index) = planes.iter().position(|plane| plane.guest_index == wanted)
    {
        return Some((index, "env-override"));
    }
    if bottom_first {
        return planes
            .iter()
            .position(|plane| plane.guest_index == 0)
            .map(|index| (index, "bottom-first"));
    }
    if let Some(index) = planes.iter().position(|plane| {
        plane.colour_space == HDR10_COLOUR_SPACE && plane.count > 0 && !plane.resources_null
    }) {
        return Some((index, "hdr10"));
    }
    // Series S two-plane shape (guest plane 0 smaller than the later
    // plane): bottom-first by default instead of promoting the larger
    // later plane via largest-drawn below. HDR10 above keeps precedence.
    if let Some(index) = series_s_two_plane_base_index(planes, areas) {
        return Some((index, "series-s-2plane"));
    }
    let plane0_area = areas.first().copied().unwrap_or(0);
    let mut best: Option<usize> = None;
    let mut best_area = plane0_area;
    for index in 1..planes.len() {
        let area = areas.get(index).copied().unwrap_or(0);
        if drawn.get(index).copied().unwrap_or(false) && area > best_area {
            best = Some(index);
            best_area = area;
        }
    }
    if best.is_none()
        && demote_plane0
        && plane0_area > 0
        && let Some(index) = (1..planes.len()).find(|&index| {
            areas.get(index).copied().unwrap_or(0) == plane0_area
                && fresh.get(index).copied().unwrap_or(false)
        })
    {
        return Some((index, "fresh-equal-area"));
    }
    Some(match best {
        Some(index) => (index, "largest-drawn"),
        None => (0, "plane0"),
    })
}

/// Index of the base plane over guest planes alone: env override, then
/// bottom-first, then the first HDR10 plane with a resource list, else
/// plane 0. Area and drawn evidence are unknown at this level (see
/// [`select_present_base_plane`]), so the largest-drawn step contributes
/// nothing here; `present_display_planes` re-runs selection over its
/// admitted snapshots with that evidence supplied. The returned index
/// is a slice position in `planes`.
pub(crate) fn present_base_plane_index(planes: &[PresentPlane]) -> Option<usize> {
    select_present_base_plane_with_rule(
        planes,
        &[],
        &[],
        &[],
        false,
        present_bottom_first_override(),
        present_plane_env_override(),
    )
    .map(|(index, _)| index)
}

/// Record `key` in a process-wide once-log set; true the first time a key
/// is seen. Bounds diagnostics that would otherwise repeat every present
/// (a permanently rejected plane, a permanently sniffed stride) to one
/// line per distinct key. Handles are never reused, so keys never collide
/// across distinct resources in one process.
type PresentLogOnceKey = (u64, u64, &'static str);

fn present_log_once_new(key: PresentLogOnceKey) -> bool {
    static SEEN: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeSet<PresentLogOnceKey>>,
    > = std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let mut seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // Bound the log-once set: at saturation clear before inserting a
    // new key (diagnostic only; a cleared key may log once more).
    const PRESENT_LOG_ONCE_MAX_KEYS: usize = 1024;
    if !seen.contains(&key) && seen.len() >= PRESENT_LOG_ONCE_MAX_KEYS {
        seen.clear();
    }
    seen.insert(key)
}

/// Texture-route resolve hook for the PHOENIX_V36.8 present-resolve path:
/// given the stamped source token and the clear-only display plane
/// (`dst`) it must resolve/copy the source into a retained
/// single-sample texture and publish that texture as the pending
/// texture packet for `dst` (CLI-side pending slot), returning `Ok`.
/// The loader then presents with no CPU bytes for the resolved base:
/// no token readback, no shadow fill, no snapshot bytes. Any `Err`
/// (no texture observer installed is the common case — the hook is
/// only installed by the CLI when one is) falls back to the existing
/// pixel readback route unchanged. Process-wide like the other
/// presentation trackers in this file; the hosted CLI installs exactly
/// one. `context_key` is the calling context's identity word (the
/// same word the black-transition tracker keys on), carried so a
/// test-installed hook can scope itself to one context.
pub type PresentResolveTextureHook = Arc<
    dyn Fn(
            &PhoenixV16MsaaToken,
            GraphicsHandle,
            GraphicsHandle,
            usize,
            usize,
            u64,
        ) -> Result<(), GraphicsError>
        + Send
        + Sync,
>;

static PRESENT_RESOLVE_TEXTURE_HOOK: std::sync::OnceLock<
    std::sync::Mutex<Option<PresentResolveTextureHook>>,
> = std::sync::OnceLock::new();

fn present_resolve_texture_hook() -> Option<PresentResolveTextureHook> {
    PRESENT_RESOLVE_TEXTURE_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Admission-time texture query hook: given a plane handle, its
/// extent and the calling context's identity word, whether the
/// presenter is certain to take the texture route for that plane on
/// this present (a pending per-plane texture packet exists whose
/// extent matches the frame extent, or its scaled counterpart).
/// Installed by the CLI only when a texture observer is present;
/// process-wide like [`PresentResolveTextureHook`]. When it answers
/// true for the would-be base plane on a non-sampled sequence with
/// no effective overlays, admission skips the snapshot pixel clone
/// entirely (see the deferred-snapshot path in
/// `present_display_planes_with_memory`); every mismatch of that
/// prediction materializes the pixels again before composition, so
/// a wrong prediction can only lose the optimization, never bytes.
pub type PresentTextureQueryHook =
    Arc<dyn Fn(GraphicsHandle, usize, usize, u64) -> bool + Send + Sync>;

static PRESENT_TEXTURE_QUERY_HOOK: std::sync::OnceLock<
    std::sync::Mutex<Option<PresentTextureQueryHook>>,
> = std::sync::OnceLock::new();

fn present_texture_query_hook() -> Option<PresentTextureQueryHook> {
    PRESENT_TEXTURE_QUERY_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Whether a present sequence may take the texture bypass: only
/// non-sampled sequences (not the first eight, not every 120th).
/// Sampled presents keep exact CPU bytes for the frame-content
/// stats, the per-plane logs and the CLI pixel dumps.
fn present_texture_bypass_sequence(sequence: u64) -> bool {
    sequence > 8 && sequence % 120 != 0
}

/// Whether a sampled shadow still holds one uniform texel everywhere
/// the strided walk looks (at most ~4096 texels, the
/// [`present_plane_strided_level`] cadence). A scoped display clear
/// fills the shadow with one colour; a genuine draw into the plane
/// writes varied pixels into it. Empty input is not uniform: a
/// deferred snapshot has no bytes to prove anything with.
fn present_plane_shadow_is_uniform(pixels: &[u8]) -> bool {
    let texels = pixels.len() / 4;
    if texels == 0 {
        return false;
    }
    let first = &pixels[..4];
    let step = texels.div_ceil(4096).max(1);
    let mut index = step;
    while index < texels {
        if &pixels[index * 4..index * 4 + 4] != first {
            return false;
        }
        index += step;
    }
    true
}

/// Last scoped-clear epoch each plane carried at its last successful
/// present, keyed by (context word, handle) like the layout and
/// black-transition trackers. The clear and render epochs are counts
/// of different event streams with different origins (renders credited
/// before the first scoped clear leave a permanent lag), so comparing
/// their magnitudes cannot prove a clear is the last write; a clear
/// epoch that advanced since the plane's own last present can.
#[derive(Default)]
struct PresentClearEpochTracker {
    last: std::collections::HashMap<(u64, u64), u64>,
}

impl PresentClearEpochTracker {
    fn advanced_since_last_present(
        &self,
        context: u64,
        handle: GraphicsHandle,
        clear_epoch: u64,
    ) -> bool {
        clear_epoch
            > self
                .last
                .get(&(context, handle.to_u64()))
                .copied()
                .unwrap_or(0)
    }

    fn record(&mut self, context: u64, handle: GraphicsHandle, clear_epoch: u64) {
        // Bound like the log-once set: at saturation clear before
        // inserting a new key (a cleared key only loses the
        // cleared-since-last-present evidence for one present).
        const PRESENT_CLEAR_EPOCH_MAX_KEYS: usize = 1024;
        if !self.last.contains_key(&(context, handle.to_u64()))
            && self.last.len() >= PRESENT_CLEAR_EPOCH_MAX_KEYS
        {
            self.last.clear();
        }
        self.last.insert((context, handle.to_u64()), clear_epoch);
    }
}

fn present_clear_epoch_tracker() -> &'static std::sync::Mutex<PresentClearEpochTracker> {
    static TRACKER: std::sync::OnceLock<std::sync::Mutex<PresentClearEpochTracker>> =
        std::sync::OnceLock::new();
    TRACKER.get_or_init(|| std::sync::Mutex::new(PresentClearEpochTracker::default()))
}

/// Whether `handle`'s scoped-clear epoch advanced since its last
/// successful present (never presented counts as advanced when the
/// epoch is nonzero).
fn present_clear_advanced_since_last_present(
    context: u64,
    handle: GraphicsHandle,
    clear_epoch: u64,
) -> bool {
    let tracker = present_clear_epoch_tracker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    tracker.advanced_since_last_present(context, handle, clear_epoch)
}

/// Record `handle`'s clear epoch at a successful present; called only
/// where the present actually advances the plane (deferred or dropped
/// presents must not move the baseline).
fn record_present_clear_epoch(context: u64, handle: GraphicsHandle, clear_epoch: u64) {
    let mut tracker = present_clear_epoch_tracker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    tracker.record(context, handle, clear_epoch);
}

/// Clear-only eligibility for the PHOENIX_V36.8 present-resolve, shared
/// by the admission pre-pass prediction and the resolve gate so the
/// two cannot disagree. The first two clauses are the original proof
/// (no draws since present, or the clear epoch overtakes the render
/// epoch). The third covers the measured splash shape: the finish
/// path credits a list's single draws to its bound target handle, so
/// a display plane bound for its scoped clear in the same list that
/// draws into the retained source is credited with those draws and
/// its render epoch runs permanently ahead of its clear epoch —
/// yet its shadow still holds only the clear. A scoped clear since
/// the plane's last present plus a uniform shadow is the ordering
/// proof in that shape; every other present-resolve validation
/// (stamp identity, geometry, format, backing) still applies after
/// this gate.
fn present_resolve_clear_only_gate(
    clear_epoch: u64,
    render_epoch: u64,
    draws_since_present: usize,
    cleared_since_last_present: bool,
    shadow_is_uniform: bool,
) -> bool {
    clear_epoch > 0
        && (draws_since_present == 0
            || clear_epoch > render_epoch
            || (cleared_since_last_present && shadow_is_uniform))
}

/// Validate one record at `base` under the sniff field offsets (token
/// +0, count +8, resources +16): `token0` repeated exactly, a nonzero
/// resource count, a nonzero 8-aligned resources pointer whose list is
/// fully readable, and a nonzero 8-aligned first resource. Colour space
/// is not read (no sniffed offset for it is known), so it reports 0.
fn read_sniffed_present_plane_record(
    memory: &GuestMemory,
    base: u64,
    token0: u64,
    guest_index: usize,
) -> Option<GuestPresentPlane> {
    if memory.read_u64(base).ok()? != token0 {
        return None;
    }
    let resource_count = memory.read_u32(base.checked_add(8)?).ok()?;
    let resources = memory.read_u64(base.checked_add(16)?).ok()?;
    if resource_count == 0 || resources == 0 || !resources.is_multiple_of(8) {
        return None;
    }
    let list_bytes = usize::try_from(u64::from(resource_count))
        .ok()?
        .checked_mul(8)?;
    if !memory.can_read(resources, list_bytes) {
        return None;
    }
    let first_resource = memory.read_u64(resources).ok()?;
    if first_resource == 0 || !first_resource.is_multiple_of(8) {
        return None;
    }
    Some(GuestPresentPlane {
        guest_index,
        token: token0,
        count: resource_count,
        resources_null: false,
        first_resource,
        colour_space: 0,
    })
}

/// Stride-sniff fallback for a `PresentX` planes array whose record size
/// is not the assumed 72 bytes (the macbox `queue.rs` sniff shape): try
/// strides 24..=256 step 8 (72 excepted, the primary parse) and accept the
/// first stride where every record (capped at
/// [`PRESENT_SNIFF_MAX_PLANES`]) carries the same nonzero frame token as
/// record 0 and a valid, readable resource list whose first resource is a
/// nonzero 8-aligned pointer. Records keep the primary field offsets
/// (token +0, count +8, resources +16); only spacing is sniffed, so
/// colour space is not known at any sniffed offset and sniffed planes
/// report `colour_space: 0` (unknown). A fully consistent array is
/// required, so a legitimately empty plane in a correct 72-byte array
/// (count 0 on one record) can never be replaced by a sniffed guess:
/// record 0 itself must validate.
fn sniff_guest_present_planes(
    memory: &GuestMemory,
    planes: u64,
    desc: u64,
) -> Option<(u64, Vec<GuestPresentPlane>)> {
    let count = planes.min(PRESENT_SNIFF_MAX_PLANES);
    if count < 2 {
        return None;
    }
    let token0 = memory.read_u64(desc).ok()?;
    if token0 == 0 {
        return None;
    }
    let mut stride = PRESENT_SNIFF_MIN_STRIDE_BYTES;
    while stride <= PRESENT_SNIFF_MAX_STRIDE_BYTES {
        if stride != PRESENT_PLANE_RECORD_BYTES {
            let mut sniffed = Vec::with_capacity(count as usize);
            let mut valid = true;
            for index in 0..count {
                let Some(base) = desc.checked_add(index.checked_mul(stride)?) else {
                    valid = false;
                    break;
                };
                let Some(record) =
                    read_sniffed_present_plane_record(memory, base, token0, index as usize)
                else {
                    valid = false;
                    break;
                };
                sniffed.push(record);
            }
            if valid && sniffed.len() == count as usize {
                return Some((stride, sniffed));
            }
        }
        stride += PRESENT_SNIFF_STRIDE_STEP_BYTES;
    }
    None
}

/// Additive plane discovery beyond plane 0 (the macbox heuristic shape),
/// for when the fixed 72-byte parse yields fewer than two planes: scan
/// strides 24..=256 step 8 (72 excepted) for records beyond plane 0 that
/// repeat plane 0's nonzero frame token and pass the same guest-resource
/// validation as the stride sniff
/// ([`read_sniffed_present_plane_record`]), collecting consecutive
/// records at the first stride that yields at least one, capped at four
/// planes total. The claimed plane count is deliberately not consulted —
/// discovery exists for arrays claiming one plane whose memory holds
/// more — so the scan is bounded only by the stride/index caps and by
/// guest reads failing on unmapped bases (at most `desc + 3*256`).
///
/// Additive only: `fixed` must be exactly the one validated plane-0
/// record from the fixed parse (re-validated here at `desc` and matched
/// on token/count/first resource), and that record is kept verbatim —
/// including its colour space — with discovered planes appended after
/// it. Discovered planes report `colour_space: 0` (unknown). Limits,
/// honestly: no validated fixed plane 0 means no anchor and no
/// discovery (a fixed parse yielding 0, or 1 plane that is a later
/// record because plane 0 was invalid, never gains invented planes);
/// only the +0/+8/+16 field offsets are assumed, so a record layout
/// differing there is invisible; the token must repeat plane 0's
/// exactly, so distinct-token arrays the fixed parse undercounts are
/// not discovered; collection stops at the first invalid record at the
/// chosen stride (a valid record after a gap is not reached); and
/// validation is guest-memory only (readable list, aligned nonzero
/// first resource) — host registration and format are checked later.
/// A stride whose bytes are not plane records but happen to repeat the
/// token and point at a readable list can false-positive; the appended
/// plane then stands or falls at those later host checks.
fn discover_present_planes_beyond_plane0(
    memory: &GuestMemory,
    desc: u64,
    fixed: &[GuestPresentPlane],
) -> Option<(u64, Vec<GuestPresentPlane>)> {
    let [fixed0] = fixed else {
        return None;
    };
    let token0 = memory.read_u64(desc).ok()?;
    if token0 == 0 {
        return None;
    }
    let anchor = read_sniffed_present_plane_record(memory, desc, token0, 0)?;
    if anchor.token != fixed0.token
        || anchor.count != fixed0.count
        || anchor.first_resource != fixed0.first_resource
    {
        return None;
    }
    let mut stride = PRESENT_SNIFF_MIN_STRIDE_BYTES;
    while stride <= PRESENT_SNIFF_MAX_STRIDE_BYTES {
        if stride != PRESENT_PLANE_RECORD_BYTES {
            let mut discovered = vec![*fixed0];
            for index in 1..PRESENT_SNIFF_MAX_PLANES {
                let Some(base) = index
                    .checked_mul(stride)
                    .and_then(|offset| desc.checked_add(offset))
                else {
                    break;
                };
                let Some(record) =
                    read_sniffed_present_plane_record(memory, base, token0, index as usize)
                else {
                    break;
                };
                discovered.push(record);
            }
            if discovered.len() > 1 {
                return Some((stride, discovered));
            }
        }
        stride += PRESENT_SNIFF_STRIDE_STEP_BYTES;
    }
    None
}

/// Parse and validate every record of a guest `PresentX` planes array.
///
/// Read only the first resource of each nonempty list. A bad list cannot
/// suppress other planes. The outer array is bounded before walking it.
pub(crate) fn parse_guest_present_planes(
    memory: &GuestMemory,
    planes: u64,
    desc: u64,
) -> Result<Vec<GuestPresentPlane>, GraphicsError> {
    fn reject(planes: u64, desc: u64, reason: &str) -> GraphicsError {
        eprintln!("[PHOENIX-MULTIPLANE-PARSE-REJECT] planes={planes} desc={desc:#x} {reason}");
        GraphicsError::InvalidDescriptor
    }
    if planes == 0 || planes > MAX_PRESENT_PLANES as u64 {
        return Err(reject(planes, desc, "plane count out of range"));
    }
    if desc == 0 || !desc.is_multiple_of(8) {
        return Err(reject(planes, desc, "plane array is null or unaligned"));
    }
    let bytes = planes
        .checked_mul(PRESENT_PLANE_RECORD_BYTES)
        .ok_or_else(|| reject(planes, desc, "plane array size overflow"))?;
    let bytes =
        usize::try_from(bytes).map_err(|_| reject(planes, desc, "plane array size overflow"))?;
    if !memory.can_read(desc, bytes) {
        return Err(reject(planes, desc, "plane array not readable"));
    }
    let mut parsed = Vec::with_capacity(planes as usize);
    for index in 0..planes {
        let base = desc
            .checked_add(index * PRESENT_PLANE_RECORD_BYTES)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let count_addr = base
            .checked_add(8)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let resources_addr = base
            .checked_add(16)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let colour_space_addr = base
            .checked_add(0x28)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let token = memory
            .read_u64(base)
            .map_err(|_| reject(planes, desc, "unreadable plane token"))?;
        let count = memory
            .read_u32(count_addr)
            .map_err(|_| reject(planes, desc, "unreadable plane resource count"))?;
        let resources = memory
            .read_u64(resources_addr)
            .map_err(|_| reject(planes, desc, "unreadable plane resources pointer"))?;
        let colour_space = memory
            .read_u32(colour_space_addr)
            .map_err(|_| reject(planes, desc, "unreadable plane colour space"))?;
        if count == 0 || resources == 0 || !resources.is_multiple_of(8) {
            continue;
        }
        let Ok(first_resource) = memory.read_u64(resources) else {
            continue;
        };
        if first_resource == 0 || !first_resource.is_multiple_of(8) {
            continue;
        }
        parsed.push(GuestPresentPlane {
            guest_index: index as usize,
            token,
            count,
            resources_null: resources == 0,
            first_resource,
            colour_space,
        });
    }
    // 72 bytes stays primary (correct for the measured title): sniff only
    // when it yields fewer valid planes than claimed, and only replace its
    // result with a strictly fuller sniffed parse.
    if (parsed.len() as u64) < planes
        && let Some((stride, sniffed)) = sniff_guest_present_planes(memory, planes, desc)
        && sniffed.len() > parsed.len()
    {
        if present_log_once_new((desc, stride, "stride-sniff")) {
            eprintln!(
                "[PHOENIX-MULTIPLANE-STRIDE-SNIFF] desc={desc:#x} claimed={planes} primary_valid={} sniffed_stride={stride} sniffed_valid={}; using sniffed planes (colour_space unknown/0)",
                parsed.len(),
                sniffed.len()
            );
        }
        return Ok(sniffed);
    }
    // Additive discovery: when the fixed parse (and the full-array sniff
    // above, which needs at least two claimed planes and every claimed
    // record valid) yields fewer than two planes, scan beyond plane 0
    // for a repeated-token prefix at some stride and append it to the
    // fixed plane 0. The fixed parse wins whenever it finds at least
    // two planes (or everything claimed): this branch never runs then,
    // and when it does run it never discards or rewrites a fixed plane.
    if parsed.len() < 2
        && let Some((stride, discovered)) =
            discover_present_planes_beyond_plane0(memory, desc, &parsed)
    {
        if present_log_once_new((desc, stride, "plane-discovery")) {
            eprintln!(
                "[PHOENIX-PLANE-DISCOVERY] desc={desc:#x} claimed={planes} primary_valid={} stride={stride} discovered_valid={}; fixed plane 0 kept, discovered planes appended beyond it (discovered colour_space unknown/0, cap {PRESENT_SNIFF_MAX_PLANES} total)",
                parsed.len(),
                discovered.len()
            );
        }
        return Ok(discovered);
    }
    Ok(parsed)
}

/// Whether overlay colours are taken as already weighted by their alpha
/// (premultiplied), read once per process from
/// `XENORA_PRESENT_PREMULTIPLIED=1`. Off by default: see
/// [`compose_present_planes`].
fn present_overlay_premultiplied() -> bool {
    static PREMULTIPLIED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PREMULTIPLIED
        .get_or_init(|| std::env::var_os("XENORA_PRESENT_PREMULTIPLIED").is_some_and(|v| v == "1"))
}

/// Parse a `XENORA_PHOENIX_V36_8_FRAME_CONTENT` value: only an exact
/// `1` enables the sampled frame-content trace (no trimming, matching
/// the previous per-present `var_os == "1"` reads).
fn parse_frame_content_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The frame-content trace switch, read once per process and cached
/// like [`present_overlay_premultiplied`]: the present path previously
/// re-read the environment twice per present (an allocating, locking
/// `var_os` each time) for a value operators set before launch. No
/// test mutates this variable mid-process, unlike
/// `XENORA_PHOENIX_V36_8_PRESENT_RESOLVE`, whose resolve gate stays a
/// per-present read for that reason.
fn frame_content_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_frame_content_enabled(
            std::env::var_os("XENORA_PHOENIX_V36_8_FRAME_CONTENT")
                .as_deref()
                .and_then(|value| value.to_str()),
        )
    })
}

/// Per-present diagnostic sampling cadence shared by the sampled
/// frame-evidence lines: the first eight presents (the splash window)
/// and every 120th thereafter. Steady-state presents between samples
/// pay no formatting or stderr write for those lines.
fn present_trace_sampled(sequence: u64) -> bool {
    sequence <= 8 || sequence % 120 == 0
}

/// Compose RGBA8 planes into one presented frame buffer.
///
/// The base plane is copied verbatim; each overlay is then laid over the
/// accumulated frame in order, stretched over the whole output when its
/// size differs (nearest neighbour). By default overlay colours are
/// straight alpha — weighted by the overlay's alpha at blend time
/// (source alpha, destination one minus source alpha), matching
/// The Metal reference port's native Metal present (`victory-metal/src/present.rs`,
/// `docs/macos.md` "Present planes": straight alpha is their stated
/// guess for console plane compositing, with no placement or alpha
/// mode decoded from the plane record): a transparent overlay leaves
/// the frame unchanged and an opaque one replaces it. With
/// `XENORA_PRESENT_PREMULTIPLIED=1` the overlay's colours are instead
/// taken as already weighted by its alpha (source ONE, destination
/// one minus source alpha), matching larp's plane pass, whose
/// rationale is that blending interface elements into a cleared
/// target leaves premultiplied colours behind. The resulting alpha
/// channel blends the same way in both modes (source alpha over
/// destination one minus source alpha). All dimensions are bounded
/// to the present path's 4096 limit and every buffer length is
/// checked against its declared size.
pub(crate) fn compose_present_planes(
    base_width: usize,
    base_height: usize,
    base: &[u8],
    overlays: &[(usize, usize, &[u8])],
) -> Result<Vec<u8>, GraphicsError> {
    compose_present_planes_with_alpha_mode(
        base_width,
        base_height,
        base,
        overlays,
        present_overlay_premultiplied(),
    )
}

/// [`compose_present_planes`] with the overlay alpha interpretation
/// given explicitly: `premultiplied` takes overlay colours as already
/// weighted by their alpha, otherwise they are straight alpha and
/// weighted here. Split out so tests can pin both modes without
/// mutating the process-wide environment override.
fn compose_present_planes_with_alpha_mode(
    base_width: usize,
    base_height: usize,
    base: &[u8],
    overlays: &[(usize, usize, &[u8])],
    premultiplied: bool,
) -> Result<Vec<u8>, GraphicsError> {
    compose_present_planes_owned(
        base_width,
        base_height,
        base.to_vec(),
        overlays,
        premultiplied,
    )
    .map_err(|(error, _)| error)
}

/// [`compose_present_planes_with_alpha_mode`] over an owned base buffer,
/// blended in place so the present path reuses the base snapshot's
/// allocation instead of cloning it every frame. On a validation error
/// the buffer is handed back so the fallback can present it unchanged.
fn compose_present_planes_owned(
    base_width: usize,
    base_height: usize,
    mut out: Vec<u8>,
    overlays: &[(usize, usize, &[u8])],
    premultiplied: bool,
) -> Result<Vec<u8>, (GraphicsError, Vec<u8>)> {
    fn expected_len(width: usize, height: usize) -> Option<usize> {
        width.checked_mul(height).and_then(|n| n.checked_mul(4))
    }
    if base_width == 0
        || base_height == 0
        || base_width > 4096
        || base_height > 4096
        || expected_len(base_width, base_height) != Some(out.len())
    {
        return Err((GraphicsError::InvalidDescriptor, out));
    }
    for &(width, height, pixels) in overlays {
        if width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || expected_len(width, height) != Some(pixels.len())
        {
            return Err((GraphicsError::InvalidDescriptor, out));
        }
    }
    // Keep alpha shortcuts out of the dense loop. Each rounded product
    // fits in u16 (255 * 255 + 127), and the sum is at most 510.
    let blend = |dst: &mut [u8; 4], src: &[u8; 4]| {
        let alpha = u16::from(src[3]);
        let inverse = 255 - alpha;
        for channel in 0..4 {
            let value = u16::from(src[channel]);
            let weighted = if premultiplied || channel == 3 {
                value
            } else {
                (value * alpha + 127) / 255
            };
            let background = (u16::from(dst[channel]) * inverse + 127) / 255;
            dst[channel] = (weighted + background).min(255) as u8;
        }
    };
    for &(overlay_width, overlay_height, source) in overlays {
        // A cleared RGBA plane contributes nothing in either alpha mode.
        // Check all channels: premultiplied RGB can contribute at zero alpha.
        if !crate::memory::page_has_data(source) {
            continue;
        }
        for (dst_y, row) in out.chunks_exact_mut(base_width * 4).enumerate() {
            let src_y = dst_y * overlay_height / base_height;
            let start = src_y * overlay_width * 4;
            let src_row = &source[start..start + overlay_width * 4];
            if !crate::memory::page_has_data(src_row) {
                continue;
            }
            let src = src_row.as_chunks::<4>().0;
            let dst = row.as_chunks_mut::<4>().0;
            if overlay_width == base_width {
                for (pixel, sample) in dst.iter_mut().zip(src) {
                    blend(pixel, sample);
                }
            } else {
                for (x, pixel) in dst.iter_mut().enumerate() {
                    blend(pixel, &src[x * overlay_width / base_width]);
                }
            }
        }
    }
    Ok(out)
}

/// Compose overlays over the base, falling back to the base plane alone
/// on a compose error: a bad overlay must not drop the whole present
/// (the caller still presents the base this frame). `context` names the
/// base/overlay set for the fallback log line.
fn compose_present_planes_or_base(
    base_width: usize,
    base_height: usize,
    base: &[u8],
    overlays: &[(usize, usize, &[u8])],
    premultiplied: bool,
    context: &str,
) -> Vec<u8> {
    compose_present_planes_or_base_owned(
        base_width,
        base_height,
        base.to_vec(),
        overlays,
        premultiplied,
        context,
    )
}

/// [`compose_present_planes_or_base`] over an owned base buffer: the
/// fallback returns the buffer itself instead of cloning it.
fn compose_present_planes_or_base_owned(
    base_width: usize,
    base_height: usize,
    base: Vec<u8>,
    overlays: &[(usize, usize, &[u8])],
    premultiplied: bool,
    context: &str,
) -> Vec<u8> {
    match compose_present_planes_owned(base_width, base_height, base, overlays, premultiplied) {
        Ok(pixels) => pixels,
        Err((error, base)) => {
            eprintln!(
                "[PHOENIX-MULTIPLANE-COMPOSE-FALLBACK] {context} error={error:?}; presenting base plane alone same frame instead of dropping the present"
            );
            base
        }
    }
}

/// FNV-1a hash of RGBA8 pixels plus whether any pixel differs from the
/// first. Shared by the sampled FRAME-CONTENT whole-frame line and the
/// per-plane lines so both hash identically.
fn present_plane_content_hash(pixels: &[u8]) -> (u64, bool) {
    let (hash, varied, _) = present_plane_content_stats(pixels);
    (hash, varied)
}

/// FNV-1a over verified zero bytes reduces to one modular power. Leave
/// the first mixed chunk intact so the suffix starts on a texel boundary.
fn hash_zero_prefix(bytes: &[u8]) -> (u64, &[u8]) {
    const OFFSET: u64 = 0xcbf29ce484222325;
    if bytes.len() > u32::MAX as usize {
        return (OFFSET, bytes);
    }
    let (chunks, tail) = bytes.as_chunks::<128>();
    let len = match chunks.iter().position(crate::memory::block_has_data) {
        Some(index) => index * 128,
        None if tail.iter().any(|&b| b != 0) => bytes.len() - tail.len(),
        None => bytes.len(),
    };
    let hash = OFFSET.wrapping_mul(0x100000001b3u64.wrapping_pow(len as u32));
    (hash, &bytes[len..])
}

/// True when a transparent clear exactly reproduces a full RGBA8 upload.
/// Leave malformed lengths to the backend's normal validation.
#[must_use]
pub fn zero_rgba_seed(bytes: &[u8], (width, height): (usize, usize)) -> bool {
    !bytes.is_empty()
        && width.checked_mul(height).and_then(|n| n.checked_mul(4)) == Some(bytes.len())
        && !crate::memory::page_has_data(bytes)
}

pub(crate) fn zero_frame_hash(bytes: &[u8]) -> Option<u64> {
    let (hash, suffix) = hash_zero_prefix(bytes);
    suffix.is_empty().then_some(hash)
}

/// FNV-1a hash, variation flag and count of complete texels whose RGB
/// channels are not all zero (alpha ignored, so opaque black
/// `[0, 0, 0, 255]` counts as black). The hash/varied pair alone
/// cannot tell a mostly-black frame with a small varied region from
/// a fully painted one — the `f0db…` shape in wr111, where the
/// presented plane hash matched the draw hash exactly yet captured
/// frames were black — so the sampled traces carry this count too.
/// Only computed on the sampled/trace-gated paths that call it, never
/// as an unconditional per-present walk.
pub fn present_plane_content_stats(pixels: &[u8]) -> (u64, bool, usize) {
    let (mut hash, suffix) = hash_zero_prefix(&pixels[..pixels.len() & !3]);
    let mut varied = false;
    let mut nonblack = 0usize;
    if let Some(first) = pixels.get(..4) {
        for p in suffix.chunks_exact(4) {
            varied |= p != first;
            nonblack += usize::from(p[0] | p[1] | p[2] != 0);
            for &b in p {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        }
    }
    (hash, varied, nonblack)
}

/// Pixel conversion a present snapshot needs to reach the presenter's
/// CPU RGBA8 contract. Determined at admission from the resource's
/// recorded formats (see [`present_pixel_conversion`]); identity for the
/// ordinary RGBA8 shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentPixelConversion {
    Rgba8,
    Bgra8,
    Rgb10A2,
    Rgba16Float,
    R8,
}

impl PresentPixelConversion {
    const fn bytes_per_texel(self) -> usize {
        match self {
            Self::Rgba8 | Self::Bgra8 | Self::Rgb10A2 => 4,
            Self::Rgba16Float => 8,
            Self::R8 => 1,
        }
    }

    /// Number of variants; the counter array is indexed by [`Self::index`].
    const COUNT: usize = 5;

    /// Dense index for the per-format counter array, in declaration order.
    const fn index(self) -> usize {
        match self {
            Self::Rgba8 => 0,
            Self::Bgra8 => 1,
            Self::Rgb10A2 => 2,
            Self::Rgba16Float => 3,
            Self::R8 => 4,
        }
    }
}

/// Process-global count of successful present-plane CPU conversions per
/// source format, indexed by [`PresentPixelConversion::index`]. Counted in
/// [`convert_present_plane_pixels`] (every format, including the RGBA8
/// identity copy) and in the owned BGRA8 in-place swap, which is the CPU
/// channel swizzle path that bypasses the scalar loop. The owned RGBA8
/// handoff is not counted: it reuses the buffer without converting. This
/// exists so a later run can measure whether a GPU-side present conversion
/// is worth implementing, without changing any present behaviour now.
static PRESENT_CPU_CONVERSIONS: [std::sync::atomic::AtomicU64; PresentPixelConversion::COUNT] =
    [const { std::sync::atomic::AtomicU64::new(0) }; PresentPixelConversion::COUNT];

fn record_present_cpu_conversion(conversion: PresentPixelConversion) {
    PRESENT_CPU_CONVERSIONS[conversion.index()]
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Snapshot of the process-global CPU present-conversion counters (see
/// [`PRESENT_CPU_CONVERSIONS`]). Counts are cumulative for the life of the
/// process and never reset; a caller measures a window by subtracting two
/// snapshots. Relaxed reads are deliberate: the counters are diagnostics,
/// not synchronization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresentCpuConversionStats {
    pub rgba8: u64,
    pub bgra8: u64,
    pub rgb10a2: u64,
    pub rgba16f: u64,
    pub r8: u64,
}

impl PresentCpuConversionStats {
    /// Total converted present planes across all formats.
    pub const fn total(self) -> u64 {
        self.rgba8 + self.bgra8 + self.rgb10a2 + self.rgba16f + self.r8
    }
}

/// Read the per-format CPU present-conversion counters, one field per
/// `PresentPixelConversion` variant (see [`PresentCpuConversionStats`]).
pub fn present_cpu_conversion_stats() -> PresentCpuConversionStats {
    let read =
        |index: usize| PRESENT_CPU_CONVERSIONS[index].load(std::sync::atomic::Ordering::Relaxed);
    PresentCpuConversionStats {
        rgba8: read(PresentPixelConversion::Rgba8.index()),
        bgra8: read(PresentPixelConversion::Bgra8.index()),
        rgb10a2: read(PresentPixelConversion::Rgb10A2.index()),
        rgba16f: read(PresentPixelConversion::Rgba16Float.index()),
        r8: read(PresentPixelConversion::R8.index()),
    }
}

/// Decide the present conversion for a resource from its recorded format
/// metadata. Snapshot bytes (`GraphicsResource::data`) are native-format
/// bytes for every shape admitted here: RGBA8 resources carry the RGBA8
/// shadow draws write, raw-attachment resources (`phoenix_v36_6` formats,
/// `texture_format: None`, `dxgi_format` stamped) carry native readback or
/// clear bytes at the format's texel width, and typed resources carry
/// `level_size`-sized native bytes. Nothing upstream normalizes BGRA8,
/// R10G10B10A2, or RGBA16F into RGBA8, so converting here is decoding the
/// bytes as stored, not guessing at already-converted ones.
///
/// Identity is by channel order: DXGI 28 and 29 (RGBA8, including the sRGB
/// variant) share RGBA byte order, so 29 passes through as RGBA8. BGRA8 is
/// DXGI 87/91 only — the codes this codebase maps (`supported_swapchain_format`,
/// the Metal prepared-format table); no mapping for 90 exists here, so 90
/// rejects loudly below instead of swizzling on a guess. Swapchain buffers
/// are the one shape where the two metadata fields disagree on purpose:
/// creation stamps `texture_format: Rgba8Unorm` (the legacy RGBA8 shadow)
/// and then overwrites `dxgi_format` with the swapchain format, and
/// format-checked draws against a BGRA swapchain commit native BGRA bytes
/// (`r.dxgi_format != fmt` gates those paths), so a BGRA `dxgi_format`
/// over an RGBA8 texture format means BGRA bytes. R10G10B10A2 is 24/25
/// (10-bit channels, 2-bit alpha; typeless 23 has no typed resource here).
/// RGBA16F is DXGI 10 only: 11..=14 are integer/UNORM16 formats whose
/// bytes are not half floats, so they reject instead of half-decoding.
fn present_pixel_conversion(
    texture_format: Option<TextureFormat>,
    dxgi_format: u32,
) -> Result<PresentPixelConversion, &'static str> {
    use PresentPixelConversion as C;
    match (texture_format, dxgi_format) {
        // Swapchain BGRA over the RGBA8 shadow metadata (see above).
        (Some(TextureFormat::Rgba8Unorm), 87 | 91) => Ok(C::Bgra8),
        (Some(TextureFormat::Rgba8Unorm), 0 | 28 | 29)
        | (Some(TextureFormat::Rgba8UnormSrgb), 0 | 29) => Ok(C::Rgba8),
        (Some(TextureFormat::Rgb10A2Unorm | TextureFormat::Rgb10A2Uint), 0 | 24 | 25) => {
            Ok(C::Rgb10A2)
        }
        (Some(TextureFormat::Rgba16Float), 0 | 10) => Ok(C::Rgba16Float),
        (Some(TextureFormat::R8Unorm), 0 | 61) => Ok(C::R8),
        // Block-compressed textures are sampled sources, never presentable
        // planes: their packed blocks are not RGBA8 plane bytes, so name
        // the refusal instead of the generic format/disagreement error.
        (Some(TextureFormat::Bc1Unorm | TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm), _)
        | (None, 71 | 77 | 98) => Err(
            "block-compressed (BC1/BC3/BC7) texture is not a presentable plane; present an uncompressed format instead",
        ),
        (Some(_), _) => Err("texture format unsupported at present (or dxgi_format disagrees)"),
        (None, 61) => Ok(C::R8),
        (None, 28 | 29) => Ok(C::Rgba8),
        (None, 87 | 91) => Ok(C::Bgra8),
        (None, 24 | 25) => Ok(C::Rgb10A2),
        (None, 10) => Ok(C::Rgba16Float),
        (None, 0) => Err("unknown format: no texture format and dxgi_format is 0"),
        (None, _) => Err("dxgi format unsupported at present"),
    }
}

/// Convert native snapshot bytes to RGBA8 (`width`×`height` texels).
/// Returns `None` when the byte length is not exactly the format's
/// texel width times the texel count. Admission validates `shadow_len`
/// against the extent, not the source length, so a bind-dropped shadow
/// (`data` shorter than `shadow_len`) reaches here as an expected
/// `None`; the present admission loop names that case (or recovers the
/// drawn pixels from `last_presentation`) instead of treating it as a
/// format failure.
fn convert_present_plane_pixels(
    conversion: PresentPixelConversion,
    raw: &[u8],
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let texels = width.checked_mul(height)?;
    if raw.len() != texels.checked_mul(conversion.bytes_per_texel())? {
        return None;
    }
    record_present_cpu_conversion(conversion);
    // A zeroed allocation can stay demand-paged for a cleared shadow.
    // Check every byte, including alpha and any trailing partial block.
    let len = texels.checked_mul(4)?;
    if conversion != PresentPixelConversion::R8 && !crate::memory::page_has_data(raw) {
        return Some(vec![0; len]);
    }
    if conversion == PresentPixelConversion::Rgba8 {
        return Some(raw.to_vec());
    }
    let mut out = vec![0; len];
    let pixels = out.as_chunks_mut::<4>().0;
    match conversion {
        PresentPixelConversion::Rgba8 => unreachable!(),
        PresentPixelConversion::Bgra8 => {
            for (dst, px) in pixels.iter_mut().zip(raw.as_chunks::<4>().0) {
                *dst = [px[2], px[1], px[0], px[3]];
            }
        }
        PresentPixelConversion::Rgb10A2 => {
            for (dst, px) in pixels.iter_mut().zip(raw.as_chunks::<4>().0) {
                let v = u32::from_le_bytes(*px);
                let scale10 = |c: u32| ((c * 255 + 511) / 1023) as u8;
                *dst = [
                    scale10((v >> 20) & 0x3ff),
                    scale10((v >> 10) & 0x3ff),
                    scale10(v & 0x3ff),
                    ((v >> 30) * 85) as u8,
                ];
            }
        }
        PresentPixelConversion::Rgba16Float => {
            for (dst, half) in out.iter_mut().zip(raw.as_chunks::<2>().0) {
                *dst = present_half_channel_to_unorm8(u16::from_le_bytes(*half));
            }
        }
        // Same expansion as the sampled R8 decode (`decode_helpers`):
        // the single channel lands in R, G/B zero, alpha opaque.
        PresentPixelConversion::R8 => {
            for (dst, &px) in pixels.iter_mut().zip(raw) {
                *dst = [px, 0, 0, 255];
            }
        }
    }
    Some(out)
}

/// Reuse owned four-channel snapshots for both channel orders.
fn convert_present_plane_pixels_owned(
    conversion: PresentPixelConversion,
    mut raw: Vec<u8>,
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    if matches!(
        conversion,
        PresentPixelConversion::Rgba8 | PresentPixelConversion::Bgra8
    ) {
        if raw.len() != width.checked_mul(height)?.checked_mul(4)? {
            return None;
        }
        if conversion == PresentPixelConversion::Bgra8
            && let Err(error) = xenora_metal::presentation::swap_red_blue_in_place(&mut raw)
        {
            eprintln!("BGRA8 presentation conversion failed: {error}");
            return None;
        }
        if conversion == PresentPixelConversion::Bgra8 {
            // The in-place swap is a CPU conversion too, but it bypasses
            // the scalar loop in `convert_present_plane_pixels`, so count
            // it here; RGBA8 above is a pure handoff and is not counted.
            record_present_cpu_conversion(conversion);
        }
        return Some(raw);
    }
    convert_present_plane_pixels(conversion, &raw, width, height)
}

/// Decode one IEEE 754 binary16 value to `f32`.
fn present_half_to_f32(bits: u16) -> f32 {
    let sign = if bits >> 15 == 0 { 1.0 } else { -1.0 };
    let exp = i32::from((bits >> 10) & 0x1f);
    let frac = f32::from(bits & 0x3ff);
    if exp == 0 {
        // Zero or subnormal: value * 2^-14 with the implicit leading 0.
        sign * (frac / 1024.0) * f32::powi(2.0, -14)
    } else if exp == 31 {
        if bits & 0x3ff == 0 {
            sign * f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        sign * (1.0 + frac / 1024.0) * f32::powi(2.0, exp - 15)
    }
}

fn present_half_channel_to_unorm8(bits: u16) -> u8 {
    let value = present_half_to_f32(bits);
    if value.is_nan() {
        0
    } else {
        (value.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

/// Log a rejected present plane once per (handle, dxgi_format, reason):
/// the admission loop used to `continue` silently, which hid exactly the
/// format/backing shape that made a frame black. Handles are never
/// reused, so the once-set stays bounded by distinct bad planes.
fn log_present_plane_rejection(
    handle: GraphicsHandle,
    dxgi_format: u32,
    texture_format: Option<TextureFormat>,
    reason: &'static str,
) {
    if present_log_once_new((handle.to_u64(), u64::from(dxgi_format), reason)) {
        eprintln!(
            "[PHOENIX-MULTIPLANE-PLANE-REJECT] handle={handle:?} dxgi_format={dxgi_format} texture_format={texture_format:?} reason={reason}"
        );
    }
}

/// Strided maximum colour channel (R, G, or B; alpha excluded so opaque
/// black [`0,0,0,255`] is level 0) over RGBA8 pixels. Samples at most
/// ~4096 texels, so a 4K plane costs the same bounded walk every present;
/// the early exit at 255 keeps bright frames cheaper still.
fn present_plane_strided_level(pixels: &[u8]) -> u8 {
    let texels = pixels.len() / 4;
    if texels == 0 {
        return 0;
    }
    let step = texels.div_ceil(4096).max(1);
    let mut level = 0u8;
    let mut index = 0usize;
    while index < texels {
        let base = index * 4;
        level = level
            .max(pixels[base])
            .max(pixels[base + 1])
            .max(pixels[base + 2]);
        if level == 255 {
            break;
        }
        index += step;
    }
    level
}

/// Upper bound on texels sampled for one overlay plane's alpha statistics,
/// so the walk stays cheap whatever the plane size.
const PRESENT_PLANE_ALPHA_MAX_SAMPLES: usize = 1024;
/// Cap on remembered (context, handle) pairs in
/// [`PresentPlaneAlphaSeen`]: oldest entries evict FIFO past this, so the
/// once-per-handle set stays bounded over a long run.
const PRESENT_PLANE_ALPHA_SEEN_CAPACITY: usize = 1024;

/// Sampled alpha statistics for one overlay plane. `premultiplied_hint`
/// is a heuristic label only (`likely-straight`, `likely-premultiplied`,
/// or `inconclusive`); it never changes blend behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PresentPlaneAlphaStats {
    amin: u8,
    amax: u8,
    amean: u32,
    samples: usize,
    premultiplied_hint: &'static str,
}

/// Alpha min/max/mean over at most [`PRESENT_PLANE_ALPHA_MAX_SAMPLES`]
/// texels, strided evenly across the whole RGBA8 plane. The hint counts
/// only non-opaque sampled texels (alpha 255 is uninformative: every
/// channel is <= 255 there): texels whose brightest channel exceeds
/// alpha vote straight, the rest — including transparent black — vote
/// premultiplied-consistent. A strict majority decides; a tie, or no
/// non-opaque texel at all, is inconclusive.
fn present_plane_alpha_stats(pixels: &[u8]) -> Option<PresentPlaneAlphaStats> {
    let texels = pixels.len() / 4;
    if texels == 0 {
        return None;
    }
    let stride = texels.div_ceil(PRESENT_PLANE_ALPHA_MAX_SAMPLES).max(1);
    let mut amin = u8::MAX;
    let mut amax = 0u8;
    let mut sum = 0u64;
    let mut samples = 0usize;
    let mut informative = 0usize;
    let mut rgb_gt_alpha = 0usize;
    let mut rgb_le_alpha = 0usize;
    let mut index = 0usize;
    while index < texels {
        let base = index * 4;
        let alpha = pixels[base + 3];
        amin = amin.min(alpha);
        amax = amax.max(alpha);
        sum += u64::from(alpha);
        samples += 1;
        if alpha < 255 {
            informative += 1;
            let brightest = pixels[base].max(pixels[base + 1]).max(pixels[base + 2]);
            if brightest > alpha {
                rgb_gt_alpha += 1;
            } else {
                rgb_le_alpha += 1;
            }
        }
        index += stride;
    }
    if samples == 0 {
        return None;
    }
    let premultiplied_hint = if informative == 0 {
        "inconclusive"
    } else if rgb_gt_alpha * 2 > informative {
        "likely-straight"
    } else if rgb_le_alpha * 2 > informative {
        "likely-premultiplied"
    } else {
        "inconclusive"
    };
    Some(PresentPlaneAlphaStats {
        amin,
        amax,
        amean: ((sum + samples as u64 / 2) / samples as u64) as u32,
        samples,
        premultiplied_hint,
    })
}

/// Render one alpha-statistics line (without a trailing newline).
fn format_present_plane_alpha(handle: GraphicsHandle, stats: &PresentPlaneAlphaStats) -> String {
    format!(
        "[PHOENIX-PLANE-ALPHA] handle={handle:?} amin={} amax={} amean={} samples={} premultiplied_hint={}; sampled alpha statistics, hint only, blend behaviour unchanged",
        stats.amin, stats.amax, stats.amean, stats.samples, stats.premultiplied_hint
    )
}

/// Bounded FIFO set of (context, handle word) pairs already logged for
/// alpha statistics: `claim` returns true exactly once per pair until
/// evicted past [`PRESENT_PLANE_ALPHA_SEEN_CAPACITY`].
#[derive(Default)]
struct PresentPlaneAlphaSeen {
    set: std::collections::BTreeSet<(u64, u64)>,
    order: std::collections::VecDeque<(u64, u64)>,
}

impl PresentPlaneAlphaSeen {
    fn claim(&mut self, context: u64, handle: GraphicsHandle) -> bool {
        let key = (context, handle.to_u64());
        if !self.set.insert(key) {
            return false;
        }
        self.order.push_back(key);
        while self.set.len() > PRESENT_PLANE_ALPHA_SEEN_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.set.remove(&oldest);
        }
        true
    }
}

/// Log `pixels`' alpha statistics once per (context, handle): the claim
/// is taken before sampling so steady-state presents only pay a set
/// lookup, and the sampled walk itself is bounded above.
fn log_present_plane_alpha_once(context: u64, handle: GraphicsHandle, pixels: &[u8]) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<PresentPlaneAlphaSeen>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(PresentPlaneAlphaSeen::default()));
    let claimed = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .claim(context, handle);
    if !claimed {
        return;
    }
    if let Some(stats) = present_plane_alpha_stats(pixels) {
        eprintln!("{}", format_present_plane_alpha(handle, &stats));
    }
}

/// Sampled magenta statistics for one presented plane. The external
/// M1 Max field report behind this (Animacustoms/ZverDVD_M1_Max #7/#8)
/// leaves saturated purple/pink foliage open and unisolated: it may be
/// a purple ambient/sky tint reaching the scene, or a missing-texture
/// magenta sentinel in the framebuffer. Present cannot tell those
/// apart by looking at one texel, but their sampled shapes differ —
/// the sentinel is exactly (255, 0, 255), a tint is not — so both
/// shares and the magenta mean colour are reported. Diagnostic only:
/// pixels are never rewritten here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PresentPlaneMagentaStats {
    samples: usize,
    magenta_samples: usize,
    exact_sentinel_samples: usize,
    mean_magenta_r: u32,
    mean_magenta_g: u32,
    mean_magenta_b: u32,
}

/// Magenta-dominant: red and blue both substantial, green below half
/// of either. A purple sky tint such as (92, 3, 102) qualifies; the
/// exact sentinel (255, 0, 255) qualifies too and is counted apart.
fn present_texel_is_magenta_dominant(px: &[u8]) -> bool {
    let (r, g, b) = (u32::from(px[0]), u32::from(px[1]), u32::from(px[2]));
    r >= 80 && b >= 80 && g * 2 < r && g * 2 < b
}

/// Magenta samples over at most [`PRESENT_PLANE_ALPHA_MAX_SAMPLES`]
/// texels, strided evenly (the alpha walk's bound and shape).
fn present_plane_magenta_stats(pixels: &[u8]) -> Option<PresentPlaneMagentaStats> {
    let texels = pixels.len() / 4;
    if texels == 0 {
        return None;
    }
    let stride = texels.div_ceil(PRESENT_PLANE_ALPHA_MAX_SAMPLES).max(1);
    let mut stats = PresentPlaneMagentaStats {
        samples: 0,
        magenta_samples: 0,
        exact_sentinel_samples: 0,
        mean_magenta_r: 0,
        mean_magenta_g: 0,
        mean_magenta_b: 0,
    };
    let (mut sum_r, mut sum_g, mut sum_b) = (0u64, 0u64, 0u64);
    let mut index = 0usize;
    while index < texels {
        let base = index * 4;
        let px = &pixels[base..base + 4];
        stats.samples += 1;
        if present_texel_is_magenta_dominant(px) {
            stats.magenta_samples += 1;
            sum_r += u64::from(px[0]);
            sum_g += u64::from(px[1]);
            sum_b += u64::from(px[2]);
            if px[..3] == [255, 0, 255] {
                stats.exact_sentinel_samples += 1;
            }
        }
        index += stride;
    }
    if stats.samples == 0 {
        return None;
    }
    if stats.magenta_samples > 0 {
        let n = stats.magenta_samples as u64;
        stats.mean_magenta_r = ((sum_r + n / 2) / n) as u32;
        stats.mean_magenta_g = ((sum_g + n / 2) / n) as u32;
        stats.mean_magenta_b = ((sum_b + n / 2) / n) as u32;
    }
    Some(stats)
}

/// Whether the sampled plane reads as magenta-bearing: at least four
/// magenta-dominant samples and at least 1% of samples.
fn present_plane_is_magenta(stats: &PresentPlaneMagentaStats) -> bool {
    stats.magenta_samples >= 4 && stats.magenta_samples * 100 >= stats.samples
}

/// Render one magenta line (without a trailing newline). Permille
/// shares keep the line free of float formatting.
fn format_present_plane_magenta(
    handle: GraphicsHandle,
    stats: &PresentPlaneMagentaStats,
) -> String {
    let permille = |n: usize| n * 1000 / stats.samples.max(1);
    format!(
        "[PHOENIX-PLANE-MAGENTA] handle={handle:?} samples={} magenta_samples={} magenta_permille={} exact_sentinel_samples={} exact_permille={} mean_magenta_rgb=({},{},{}); sampled magenta-dominant texels in presented plane, diagnostic only, pixels unchanged (exact 255,0,255 share distinguishes a missing-texture sentinel from a purple ambient/sky tint at present time)",
        stats.samples,
        stats.magenta_samples,
        permille(stats.magenta_samples),
        stats.exact_sentinel_samples,
        permille(stats.exact_sentinel_samples),
        stats.mean_magenta_r,
        stats.mean_magenta_g,
        stats.mean_magenta_b,
    )
}

/// Active-magenta set for [`log_present_plane_magenta`]: logging fires
/// on entering the magenta state and re-arms on leaving it, so a
/// persistent purple cast logs once per crossing, not per frame.
/// Bounded FIFO past [`PRESENT_PLANE_ALPHA_SEEN_CAPACITY`].
#[derive(Default)]
struct PresentPlaneMagentaSeen {
    set: std::collections::BTreeSet<(u64, u64)>,
    order: std::collections::VecDeque<(u64, u64)>,
}

impl PresentPlaneMagentaSeen {
    fn observe(&mut self, context: u64, handle: GraphicsHandle, magenta: bool) -> bool {
        let key = (context, handle.to_u64());
        if magenta {
            if !self.set.insert(key) {
                return false;
            }
            self.order.push_back(key);
            while self.set.len() > PRESENT_PLANE_ALPHA_SEEN_CAPACITY {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.set.remove(&oldest);
            }
            true
        } else {
            self.order.retain(|queued| *queued != key);
            self.set.remove(&key);
            false
        }
    }
}

/// Sample `pixels` (bounded, like the alpha walk) and log once per
/// entry into the magenta state for this (context, handle).
fn log_present_plane_magenta(context: u64, handle: GraphicsHandle, pixels: &[u8]) {
    let Some(stats) = present_plane_magenta_stats(pixels) else {
        return;
    };
    static SEEN: std::sync::OnceLock<std::sync::Mutex<PresentPlaneMagentaSeen>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(PresentPlaneMagentaSeen::default()));
    let entered = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .observe(context, handle, present_plane_is_magenta(&stats));
    if entered {
        eprintln!("{}", format_present_plane_magenta(handle, &stats));
    }
}

/// Levels retained per plane for a black-transition report.
const PRESENT_BLACK_RING_CAPACITY: usize = 12;
/// Frames after a non-black→black transition at which it is reported.
const PRESENT_BLACK_REPORT_DELAY: u64 = 6;

#[derive(Clone, Debug)]
struct PresentBlackLevelFrame {
    seq: u64,
    /// Per-plane strided level; `None` when the plane presented
    /// without CPU bytes (texture-routed present-resolve) so the
    /// tracker records no evidence for that frame instead of a
    /// false black.
    levels: Vec<(u64, GraphicsHandle, Option<u8>)>,
}

#[derive(Clone, Copy, Debug)]
struct PendingBlackTransition {
    context: u64,
    handle: GraphicsHandle,
    transition_seq: u64,
    due_seq: u64,
    level_before: u8,
}

#[derive(Clone, Debug)]
struct BlackTransitionReport {
    handle: GraphicsHandle,
    transition_seq: u64,
    due_seq: u64,
    level_before: u8,
    current_level: Option<u8>,
    ring: Vec<(u64, u8)>,
}

/// Per-plane level history: a 12-entry ring of recent present frames plus
/// transitions (a plane present at a positive level, then present black
/// in the next frame naming it) reported [`PRESENT_BLACK_REPORT_DELAY`]
/// frames after they occur, so the log line carries the ring around the
/// transition instead of only the black frame itself. Keyed by
/// (context, handle): the context word keeps same-numbered handles from
/// different contexts (including test contexts) from aliasing.
#[derive(Default)]
struct BlackTransitionTracker {
    ring: std::collections::VecDeque<PresentBlackLevelFrame>,
    pending: Vec<PendingBlackTransition>,
}

impl BlackTransitionTracker {
    fn observe(
        &mut self,
        seq: u64,
        levels: &[(u64, GraphicsHandle, Option<u8>)],
    ) -> Vec<BlackTransitionReport> {
        if let Some(prev) = self.ring.back() {
            for &(context, handle, level) in levels {
                // No level evidence this frame (texture-routed):
                // neither a transition nor a recovery can be claimed.
                let Some(level) = level else {
                    continue;
                };
                // Last KNOWN level for this plane: scan the ring
                // backwards past unknown-level (texture-routed)
                // frames, which carry no evidence either way.
                let before = self
                    .ring
                    .iter()
                    .rev()
                    .find_map(|frame| {
                        frame
                            .levels
                            .iter()
                            .find(|&&(c, h, _)| c == context && h == handle)
                            .and_then(|&(_, _, l)| l)
                    })
                    .or_else(|| {
                        prev.levels
                            .iter()
                            .find(|&&(c, h, _)| c == context && h == handle)
                            .and_then(|&(_, _, l)| l)
                    });
                if let Some(before) = before.filter(|&l| l > 0)
                    && level == 0
                {
                    self.pending.push(PendingBlackTransition {
                        context,
                        handle,
                        transition_seq: seq,
                        due_seq: seq.saturating_add(PRESENT_BLACK_REPORT_DELAY),
                        level_before: before,
                    });
                }
            }
        }
        self.ring.push_back(PresentBlackLevelFrame {
            seq,
            levels: levels.to_vec(),
        });
        while self.ring.len() > PRESENT_BLACK_RING_CAPACITY {
            self.ring.pop_front();
        }
        let pending = std::mem::take(&mut self.pending);
        let mut reports = Vec::new();
        for entry in pending {
            if entry.due_seq <= seq {
                let ring = self
                    .ring
                    .iter()
                    .filter_map(|frame| {
                        frame
                            .levels
                            .iter()
                            .find(|&&(c, h, _)| c == entry.context && h == entry.handle)
                            .and_then(|&(_, _, l)| l)
                            .map(|l| (frame.seq, l))
                    })
                    .collect();
                let current_level = levels
                    .iter()
                    .find(|&&(c, h, _)| c == entry.context && h == entry.handle)
                    .and_then(|&(_, _, l)| l);
                reports.push(BlackTransitionReport {
                    handle: entry.handle,
                    transition_seq: entry.transition_seq,
                    due_seq: entry.due_seq,
                    level_before: entry.level_before,
                    current_level,
                    ring,
                });
            } else {
                self.pending.push(entry);
            }
        }
        reports
    }
}

/// Feed one presented frame's per-plane levels to the process-wide tracker
/// and return any transition reports due at this frame. Default-on by
/// design: the tracker costs one bounded strided walk per plane and the
/// lines fire only on a non-black→black edge, so steady-state presenting
/// stays quiet without an env gate.
fn observe_presented_plane_levels(
    seq: u64,
    levels: &[(u64, GraphicsHandle, Option<u8>)],
) -> Vec<BlackTransitionReport> {
    static TRACKER: std::sync::OnceLock<std::sync::Mutex<BlackTransitionTracker>> =
        std::sync::OnceLock::new();
    let tracker = TRACKER.get_or_init(|| std::sync::Mutex::new(BlackTransitionTracker::default()));
    tracker
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .observe(seq, levels)
}

/// One admitted plane's contribution to a [`PresentPlaneLayout`]: the
/// host handle in presented order, its snapshot size, its recorded
/// DXGI format (0 when unknown), and its guest colour space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PresentPlaneLayoutPlane {
    /// Guest `PresentX` index, preserved through host filtering, so a
    /// layout line can tell a promoted guest plane 1 (`p0g1=...`) from a
    /// true guest plane 0 (`p0g0=...`) at a glance.
    guest_index: usize,
    handle: GraphicsHandle,
    width: usize,
    height: usize,
    dxgi_format: u32,
    colour_space: u32,
}

/// Layout of one successful present, for the `PHOENIX-PLANE-LAYOUT`
/// change logging: the admitted plane set in order with per-plane
/// size/format, the shown (base) index the selection chose, and whether
/// the present composites multiple planes over the base. This is the
/// instrument that separates "plane never discovered", "discovered but
/// not selected as shown", and "selected but black" in a run log: a
/// layout line naming only plane 0 while a later plane was expected
/// means discovery/parse never admitted it, whatever the frame content
/// then shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PresentPlaneLayout {
    context: u64,
    planes: Vec<PresentPlaneLayoutPlane>,
    shown: usize,
    composite: bool,
}

/// Build a layout: composite is on exactly when more than one plane is
/// admitted (the overlays are blended over the shown base).
fn present_plane_layout(
    context: u64,
    planes: Vec<PresentPlaneLayoutPlane>,
    shown: usize,
) -> PresentPlaneLayout {
    let composite = planes.len() > 1;
    PresentPlaneLayout {
        context,
        planes,
        shown,
        composite,
    }
}

/// Render one layout as its log line (without a trailing newline).
fn format_present_plane_layout(layout: &PresentPlaneLayout) -> String {
    let planes: Vec<String> = layout
        .planes
        .iter()
        .enumerate()
        .map(|(index, plane)| {
            format!(
                "p{index}g{}={:?} {}x{} fmt={} cs={}",
                plane.guest_index,
                plane.handle,
                plane.width,
                plane.height,
                plane.dxgi_format,
                plane.colour_space
            )
        })
        .collect();
    format!(
        "[PHOENIX-PLANE-LAYOUT] planes={} shown={} composite={} layout=[{}]",
        layout.planes.len(),
        layout.shown,
        layout.composite,
        planes.join("; ")
    )
}

/// Last layout seen for one context; `observe` returns true exactly
/// when `layout` differs from it (including the first observation), so
/// the caller logs once per plane-set/size/format/shown/composite
/// change and never per steady-state frame.
#[derive(Default)]
struct PresentPlaneLayoutTracker {
    last: Option<PresentPlaneLayout>,
}

impl PresentPlaneLayoutTracker {
    fn observe(&mut self, layout: &PresentPlaneLayout) -> bool {
        if self.last.as_ref() == Some(layout) {
            return false;
        }
        self.last = Some(layout.clone());
        true
    }
}

/// Log `layout` under `[PHOENIX-PLANE-LAYOUT]` only when it differs from
/// the last layout logged for this context (keyed by the same context
/// word the black-transition tracker uses). Steady-state presents with
/// an unchanged layout stay silent.
fn log_present_plane_layout_if_changed(layout: &PresentPlaneLayout) {
    static TRACKERS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<u64, PresentPlaneLayoutTracker>>,
    > = std::sync::OnceLock::new();
    let trackers = TRACKERS.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let changed = {
        let mut trackers = trackers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        trackers.entry(layout.context).or_default().observe(layout)
    };
    if changed {
        // Sampled: an alternating two-layout present defeats the
        // single-entry change tracker and would log every frame.
        static PLANE_LAYOUT_LOG_COUNT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        if submit_sync_log_sample(&PLANE_LAYOUT_LOG_COUNT).is_some() {
            eprintln!("{}", format_present_plane_layout(layout));
        }
    }
}

/// Epoch state of a plane snapshot taken at present time, relative to the
/// epoch that plane had already presented when the snapshot was taken.
/// `stale-repeat` is the bound-from-a-different-frame shape: this handle's
/// rendered epoch has not advanced since it was last presented, so the
/// snapshot re-presents an earlier frame's pixels (the correct picture
/// sitting at an intermediate while the named present resource is black).
/// A present-resolved snapshot carries its source draw's bytes, not this
/// handle's epoch, so it is never stale by this measure.
fn present_epoch_state(
    rendered_epoch: u64,
    presented_epoch: u64,
    present_resolved: bool,
) -> &'static str {
    if present_resolved {
        "resolved"
    } else if rendered_epoch > presented_epoch {
        "fresh"
    } else if presented_epoch > 0 {
        "stale-repeat"
    } else {
        "never-drawn"
    }
}

fn present_snapshot_is_stale(
    rendered_epoch: u64,
    presented_epoch: u64,
    present_resolved: bool,
) -> bool {
    present_epoch_state(rendered_epoch, presented_epoch, present_resolved) == "stale-repeat"
}

impl GraphicsContext {
    /// Install an optional native presenter invoked during explicit swapchain Present.
    pub fn set_native_presenter<F>(&mut self, presenter: F)
    where
        F: Fn(&[u8], usize, usize, u64) -> Result<(), GraphicsError> + Send + Sync + 'static,
    {
        self.set_resource_presenter(move |pixels, width, height, seq, _| {
            presenter(pixels, width, height, seq)
        });
    }

    /// Composited images have no single resource identity.
    pub fn set_resource_presenter<F>(&mut self, presenter: F)
    where
        F: Fn(&[u8], usize, usize, u64, Option<GraphicsHandle>) -> Result<(), GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.native_presenter = Some(Box::new(presenter));
    }

    /// Install the texture-route resolve hook (see
    /// [`PresentResolveTextureHook`]) used by the PHOENIX_V36.8
    /// present-resolve path to skip the CPU readback when the
    /// resolved source can be handed to the presenter as a retained
    /// GPU texture instead. Registration is process-wide (see the
    /// hook's documentation); the hosted CLI installs it once when a
    /// texture observer is present.
    pub fn set_present_resolve_texture_hook<F>(&mut self, hook: F)
    where
        F: Fn(
                &PhoenixV16MsaaToken,
                GraphicsHandle,
                GraphicsHandle,
                usize,
                usize,
                u64,
            ) -> Result<(), GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        *PRESENT_RESOLVE_TEXTURE_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(hook));
    }

    /// Install the admission-time texture query hook (see
    /// [`PresentTextureQueryHook`]). Registration is process-wide;
    /// the hosted CLI installs it once when a texture observer is
    /// present.
    pub fn set_present_texture_query_hook<F>(&mut self, hook: F)
    where
        F: Fn(GraphicsHandle, usize, usize, u64) -> bool + Send + Sync + 'static,
    {
        *PRESENT_TEXTURE_QUERY_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(hook));
    }

    /// Total committed bytes across all live resources in this context.
    pub fn total_allocated_resource_bytes(&self) -> usize {
        self.resources.values().map(|r| r.shadow_len as usize).sum()
    }

    /// Snapshot of all explicitly presented swapchain frames in presentation order.
    /// Retained presented-frame history, in presentation order.
    ///
    /// Retention is opt-in (`XENORA_PRESENT_HISTORY=1` or
    /// [`Self::set_presented_frame_history`]); with it off this returns an
    /// empty list and presents keep only the latest frame in
    /// `last_swapchain_presentation`. With it on, the history is bounded by
    /// [`PRESENTED_FRAMES_MAX_ENTRIES`] and [`PRESENTED_FRAMES_MAX_BYTES`].
    ///
    /// The `pixel_sha256` digest of each returned record is materialized
    /// here, on the reading thread, instead of at present time: the
    /// default-on SHA-256 walk over one 4K RGBA8 frame measures ~13.6 ms
    /// on an Apple M5 (2.4 GB/s through `CC_SHA256`), and the present
    /// thread that would pay it never has a consumer for the digest --
    /// no production path reads it, only acceptance tests and evidence
    /// dumps through this accessor. Records are stored with a zero
    /// digest; an explicit `XENORA_PRESENT_SHA256=0` still leaves it
    /// zero (see [`present_swapchain_sha256_enabled`]).
    pub fn presented_frames_snapshot(&self) -> Vec<SwapChainPresentedFrame> {
        let mut frames: Vec<_> = self.presented_frames.lock().unwrap().clone().into();
        if present_swapchain_sha256_enabled() {
            for frame in &mut frames {
                if frame.pixel_sha256 == [0; 32] {
                    frame.pixel_sha256 = present_frame_sha256(&frame.pixels);
                }
            }
        }
        frames
    }

    /// Opt in or out of retaining the presented-frame history read by
    /// [`Self::presented_frames_snapshot`]. The initial value comes from
    /// `XENORA_PRESENT_HISTORY=1` at context creation. Disabling drops the
    /// retained frames immediately and releases their cache charge, so the
    /// memory is returned rather than kept until the context dies. This
    /// never touches `last_swapchain_presentation` or `last_presentation`,
    /// which keep serving the latest frame either way.
    pub fn set_presented_frame_history(&mut self, enabled: bool) {
        self.presented_frame_history = enabled;
        if !enabled {
            if let Ok(mut list) = self.presented_frames.lock() {
                list.clear();
            }
            let _ = self.history_charge.resize(0);
        }
    }

    /// Append one presented frame to the opt-in history, trimming to the
    /// retention ceilings and keeping the cache charge in step with the
    /// retained bytes (the newest frame is never charged, as before: it is
    /// always kept even when it alone exceeds the byte ceiling). A no-op
    /// when the history is disabled.
    fn retain_presented_frame(&mut self, frame: SwapChainPresentedFrame) {
        if !self.presented_frame_history {
            return;
        }
        if let Ok(mut list) = self.presented_frames.lock() {
            list.push_back(frame);
            let mut history = trim_presented_frames(&mut list);
            while !self.history_charge.resize(history) {
                history -= list.pop_front().expect("charged frame").pixels.len();
            }
        }
    }

    fn supported_swapchain_format(format: u32) -> bool {
        matches!(format, 28 | 29 | 87 | 91)
    }

    /// Create swapchain back-buffer Texture2D resources on `desc.device` in PRESENT state.
    pub fn create_swapchain_resources(
        &mut self,
        desc: SwapChainDesc,
    ) -> Result<(u32, Vec<GraphicsHandle>), GraphicsError> {
        let queue = self
            .queues
            .get(&desc.queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if queue.device != desc.device || !self.devices.contains_key(&desc.device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if queue.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "swapchain requires direct command queue",
            ));
        }
        if !(1..=4096).contains(&desc.width)
            || !(1..=4096).contains(&desc.height)
            || !(2..=8).contains(&desc.buffer_count)
            || !Self::supported_swapchain_format(desc.format)
            || !matches!(desc.swap_effect, 3 | 4)
        {
            return Err(GraphicsError::Unsupported("unsupported swapchain desc"));
        }
        let mut buffers = Vec::with_capacity(desc.buffer_count as usize);
        let rdesc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: u64::from(desc.width),
            height: desc.height,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        for _ in 0..desc.buffer_count {
            match self.create_committed_resource(
                desc.device,
                rdesc.clone(),
                ResourceStates::PRESENT,
                None,
            ) {
                Ok(h) => {
                    if let Some(res) = self.resources.get_mut(&h) {
                        res.dxgi_format = desc.format;
                    }
                    buffers.push(h);
                }
                Err(err) => {
                    for allocated in buffers {
                        let _ = self.destroy_resource(allocated);
                    }
                    return Err(err);
                }
            }
        }
        let id = self.next_swapchain_id;
        self.next_swapchain_id = self.next_swapchain_id.wrapping_add(1).max(1);
        self.swapchains.insert(
            id,
            SwapChainInstance {
                desc,
                buffers: buffers.clone(),
                current_index: 0,
                present_count: 0,
            },
        );
        Ok((id, buffers))
    }

    pub fn swapchain_buffers(&self, swapchain_id: u32) -> Result<&[GraphicsHandle], GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.buffers.as_slice())
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_current_index(&self, swapchain_id: u32) -> Result<u32, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.current_index as u32)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_desc(&self, swapchain_id: u32) -> Result<SwapChainDesc, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.desc)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_present_count(&self, swapchain_id: u32) -> Result<u32, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.present_count)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Startup-milestone counters for the scheduler's periodic snapshot:
    /// explicit presents issued (`present_sequence`, counting swapchain
    /// and multi-plane presents), pipelines admitted into this context's
    /// registries, and draws finalized by `phoenix_v36_finish_list`
    /// (the synchronous and V36-pump executors; frame-API draws are not
    /// included). Diagnostics only.
    pub fn milestone_counters(&self) -> (u64, u64, u64) {
        (
            self.present_sequence,
            self.milestone_pipelines_created,
            self.milestone_draws_total,
        )
    }

    /// Replace swapchain back buffers once no back buffer has live GPU/recorded/external refs.
    pub fn resize_swapchain_resources(
        &mut self,
        swapchain_id: u32,
        buffer_count: u32,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> Result<(Vec<GraphicsHandle>, Vec<GraphicsHandle>), GraphicsError> {
        let sc = self
            .swapchains
            .get(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?
            .clone();
        let new_count = if buffer_count == 0 {
            sc.desc.buffer_count
        } else {
            buffer_count
        };
        let new_w = if width == 0 { sc.desc.width } else { width };
        let new_h = if height == 0 { sc.desc.height } else { height };
        let new_fmt = if format == 0 { sc.desc.format } else { format };
        if !(2..=8).contains(&new_count)
            || !(1..=4096).contains(&new_w)
            || !(1..=4096).contains(&new_h)
            || !Self::supported_swapchain_format(new_fmt)
        {
            return Err(GraphicsError::Unsupported(
                "invalid swapchain resize params",
            ));
        }
        for &buf in &sc.buffers {
            if self.resource_reference_count(buf) != 0 {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
        }
        let mut new_buffers = Vec::with_capacity(new_count as usize);
        let rdesc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: u64::from(new_w),
            height: new_h,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        for _ in 0..new_count {
            match self.create_committed_resource(
                sc.desc.device,
                rdesc.clone(),
                ResourceStates::PRESENT,
                None,
            ) {
                Ok(h) => {
                    if let Some(res) = self.resources.get_mut(&h) {
                        res.dxgi_format = new_fmt;
                    }
                    new_buffers.push(h);
                }
                Err(err) => {
                    for allocated in new_buffers {
                        let _ = self.destroy_resource(allocated);
                    }
                    return Err(err);
                }
            }
        }
        let old_buffers = sc.buffers.clone();
        for &old in &old_buffers {
            self.destroy_resource(old)?;
        }
        let entry = self.swapchains.get_mut(&swapchain_id).unwrap();
        entry.desc.buffer_count = new_count;
        entry.desc.width = new_w;
        entry.desc.height = new_h;
        entry.desc.format = new_fmt;
        entry.desc.flags = flags;
        entry.buffers = new_buffers.clone();
        entry.current_index = 0;
        Ok((old_buffers, new_buffers))
    }

    /// PresentX may advance either queue model. The pumps publish cells during
    /// a pass, even on error. Restore the entry words and prior failure flags
    /// on error without undoing completed jobs or inventing fence progress.
    pub(crate) fn pump_present_fences(
        &mut self,
        memory: &mut GuestMemory,
        cells: &[(GraphicsHandle, u64)],
    ) -> Vec<u64> {
        let mut before = Vec::with_capacity(cells.len());
        for &(_, address) in cells {
            let Ok(word) = memory.read_u64(address) else {
                eprintln!("[PresentX] unreadable fence cell {address:#x}");
                return Vec::new();
            };
            before.push((address, word));
        }
        let flags: Vec<_> = self
            .queues
            .iter()
            .filter(|(_, q)| !q.phoenix_v33_jobs.is_empty() || !q.phoenix_v36_jobs.is_empty())
            .map(|(&h, q)| (h, q.phoenix_v33_failed, q.phoenix_v36_failed))
            .collect();
        let first = self.phoenix_v33_pump_with_cells(memory, cells);
        let second = self.phoenix_v36_pump_with_cells(memory, cells);
        if let Err(error) = first.and(second) {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| eprintln!("[PresentX] queue pump failed: {error:?}"));
            for (handle, v33, v36) in flags {
                if let Some(q) = self.queues.get_mut(&handle) {
                    q.phoenix_v33_failed = v33;
                    q.phoenix_v36_failed = v36;
                }
            }
            for (address, word) in before {
                if memory.read_u64(address) != Ok(word)
                    && let Err(error) = memory.write_u64(address, word)
                {
                    eprintln!("[PresentX] cannot restore cell {address:#x}: {error:?}");
                }
            }
            return Vec::new();
        }
        before
            .into_iter()
            .filter_map(|(addr, old)| {
                memory
                    .read_u64(addr)
                    .is_ok_and(|value| value != old)
                    .then_some(addr)
            })
            .collect()
    }

    /// Sticky evidence of a completed draw. A clear alone never sets it.
    pub fn phoenix_v36_5_native_draw_presented(&self) -> bool {
        self.phoenix_v36_5_presented_draw
    }

    #[cfg(test)]
    pub(crate) fn phoenix_v36_4_present_display(
        &mut self,
        queue: GraphicsHandle,
        target: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.present_display_planes(
            queue,
            &[PresentPlane {
                guest_index: 0,
                token: 0,
                count: 1,
                resources_null: false,
                resource: target,
                colour_space: 0,
            }],
        )
    }

    /// Present one or more guest display planes through the native
    /// presenter, composing them into a single frame buffer first.
    ///
    /// Use the latest available guest-backed RGBA8 snapshots, but defer
    /// (present nothing, advance no epoch) while work is still pending
    /// on the queue or in flight on a named plane (see `work_pending`
    /// below). Skip unusable planes. Base selection, in rule
    /// order over the admitted planes (see [`select_present_base_plane`]):
    /// `XENORA_PRESENT_PLANE` override (by preserved guest index),
    /// `XENORA_PRESENT_ORDER=bottom-first` (guest plane 0, dropping the
    /// present when it is missing), first usable HDR10 plane, the Series
    /// S two-plane shape (guest plane 0 smaller than the later plane:
    /// bottom-first with premultiplied overlays), largest drawn plane
    /// strictly larger than plane 0, then plane 0. Remaining planes are
    /// blended over it in the order given (see [`compose_present_planes`]);
    /// a compose failure presents the base plane alone that frame. The
    /// `MULTIPLANE-PRESENTED` line logs requested (input) vs encoded
    /// (admitted/composited) plane counts. The output size is the base plane's
    /// size. Epoch and resource-state bookkeeping are evidence fields
    /// (`genuine_draw` below), not admission gates: a structurally valid
    /// plane that was never drawn or cleared on this path — or whose state
    /// word was left by a copy/resolve — is presented as-is. Rejecting it
    /// would silently re-index the admitted list and promote a later
    /// (e.g. UI-only) plane to base, the black-frame-with-subtitles shape
    /// ScarlettMac PRs #22/#23 traced to showing the wrong plane, while
    /// here the first plane is the scene and the next is the UI. Structural
    /// gates (device, guest backing, Texture2D, a presentable pixel format
    /// — RGBA8 identity, or BGRA8 / R10G10B10A2 / RGBA16F native bytes
    /// converted to RGBA8 at snapshot time; see
    /// [`present_pixel_conversion`] — one array/mip, bounded extent, exact
    /// data length for the format) still apply, and every rejected plane
    /// is logged once per handle/format/reason instead of dropped
    /// silently. Exception: an
    /// HDR10-selected base plane that is inadmissible presents nothing
    /// rather than promoting another plane to base (larp computes its
    /// base on every guest plane and shows nothing when that plane's
    /// resource is unknown); the SDR first-known-plane shape above is
    /// unchanged.
    /// On success every plane's presented epoch advances to its
    /// rendered epoch and its draw count since present resets, the total
    /// draw count is recorded, and a genuine draw on any plane (including
    /// a HUD plane over a clear-only transparent base) sets the sticky
    /// presented-draw evidence. A clear-only frame never sets that bit.
    ///
    /// Snapshot identity is captured when the snapshot is taken, at
    /// present time, from the handle the guest's `PresentX` plane names:
    /// backing address, rendered and already-presented epochs and draw
    /// count all come from that resource in the same read. Before
    /// presenting, each snapshot is re-verified against its handle; an
    /// epoch/backing drift re-takes the snapshot and logs it. A snapshot
    /// whose rendered epoch has not advanced past its presented epoch
    /// (`stale-repeat`: bound from a different frame, no draw into this
    /// handle since its last present) is still presented as-is — epoch
    /// state is an evidence field, not an admission gate above — but is
    /// logged as stale instead of silently, and the presented epoch
    /// never regresses to a snapshot's older rendered epoch. Under
    /// `XENORA_PHOENIX_V36_8_FRAME_CONTENT` sampled frames also log a
    /// per-plane content hash with its epoch state.
    pub(crate) fn present_display_planes(
        &mut self,
        queue: GraphicsHandle,
        planes: &[PresentPlane],
    ) -> Result<(), GraphicsError> {
        self.present_display_planes_with_memory(queue, planes, None)
    }

    /// As [`Self::present_display_planes`], but CPU-written planes
    /// (guest-backed, never GPU-drawn: Bink decode writeback targets)
    /// snapshot their *live guest bytes* instead of the creation-time
    /// host shadow, which for such planes is zeros forever. Render-
    /// produced planes keep shadow semantics (their bytes live host-side
    /// after a draw); on any live-read failure the shadow is the
    /// fallback, byte-identical to the no-memory path.
    pub(crate) fn present_display_planes_with_memory(
        &mut self,
        queue: GraphicsHandle,
        planes: &[PresentPlane],
        memory: Option<&GuestMemory>,
    ) -> Result<(), GraphicsError> {
        if planes.len() > MAX_PRESENT_PLANES {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Requested plane count for the per-present log: what this call
        // was asked to present, before admission filtering. The encoded
        // count logged alongside it is the admitted snapshot count.
        let requested_plane_count = planes.len();
        // Release loader-held ABI prepared states only when their
        // charged bytes reach the registry budget (the same gate as
        // `bump_rdna2_pipelines_version`): the dominant V44/V36 entries
        // compile with `prepared: None`, so an unconditional release
        // scanned every registered pipeline on each present and freed
        // nothing. Handle death drops entries in
        // `destroy_rdna2_pipeline`; released ABI states re-prepare
        // from retained MSL/descriptor on next draw.
        if self.rdna2_pipelines.prepared_bytes >= PipelineRegistry::BUDGET {
            self.release_abi_pipeline_prepared();
        }
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.list_type != CommandListType::Direct {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let device = q.device;
        // Work still queued on this present's queue (or in flight on a
        // named plane) has not run yet, so the shadow snapshot is stale
        // by construction. Defer the present instead of showing it: the
        // guest presents again next frame, and presenting now would
        // advance every plane's presented epoch and reset its draw count
        // for a frame that never drew. The native reference port queues PresentX
        // behind the queue's held work for the same reason
        // (`native/title.rs` `present`: the action joins the held FIFO
        // and runs only once earlier work and fences release it), and
        // `present_swapchain` below already rejects a present while an
        // in-flight submission owns the buffer. A failed queue with no
        // work pending is not deferred: its pairs are already paid on
        // the CPU (see `waits.rs`) and the snapshot is the best frame
        // available.
        // `busy` is exactly the failed-queue flags over this same
        // pending scan, so the scan (in particular the in-flight
        // submission walk, the expensive term when a boot draw flood
        // leaves many submissions in flight) runs once per present
        // instead of twice.
        let work_pending = self.phoenix_v36_pending(queue)
            || self.phoenix_v33_pending(queue)
            || self.frame.pending_on(queue)
            || self.queues.values().any(|q| {
                q.in_flight.iter().any(|submission| {
                    planes
                        .iter()
                        .any(|plane| submission.resources.contains(&plane.resource))
                })
            });
        let busy = q.phoenix_v36_failed || q.phoenix_v33_failed || work_pending;
        // Frame boundary (larp `queue::release_held_at_present`): after the
        // normal drain attempt inside the helper, held ordinary signals
        // force-apply in order even if their waits are unmet, before
        // anything is shown and regardless of plane validity — a wait is
        // not kept across frames. Only ordinary pending signals are
        // forced; V33/V36 job semantics are unchanged (see waits.rs).
        let forced = self.force_drain_pending_signals_at_present();
        if forced > 0 {
            eprintln!(
                "[PresentX] forced {forced} held ordinary fence signal(s) at present; unmet waits bypassed at frame boundary"
            );
        }
        if busy {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                eprintln!("[PresentX] using available snapshots with suspended or in-flight work")
            });
        }
        if work_pending {
            if present_log_once_new((queue.to_u64(), planes.len() as u64, "busy-defer")) {
                eprintln!(
                    "[PresentX] deferring present: queue work pending on queue {queue:?} ({} plane(s)); snapshot kept for the next present instead of showing stale pixels",
                    planes.len()
                );
            }
            return Ok(());
        }
        struct PlaneSnapshot {
            handle: GraphicsHandle,
            width: usize,
            height: usize,
            pixels: Vec<u8>,
            draws: usize,
            rendered_epoch: u64,
            presented_epoch: u64,
            guest_write_epoch: u64,
            presented_guest_epoch: u64,
            clear_epoch: u64,
            backing: u64,
            present_resolved: bool,
            /// Base present-resolved through the texture hook: `pixels`
            /// is intentionally empty (the retained destination texture
            /// is the frame) and every byte-based consumer below must
            /// skip this snapshot instead of reading levels/stats or
            /// re-taking pixels from the shadow.
            texture_routed: bool,
            /// Admission deferred this snapshot's pixel conversion
            /// (empty `pixels`) because a texture route was predicted
            /// for it as the effective base plane. Cleared when the
            /// pixels are materialized again on any fallback path.
            deferred_pixels: bool,
            /// The prediction is certain (texture query hook answered
            /// true at admission): materialization is skipped unless
            /// the final selection disagrees (different base or
            /// effective overlays), in which case deferred pixels are
            /// materialized before composition regardless.
            skip_materialize: bool,
            content_hash: u64,
            content_varied: bool,
            content_nonblack: usize,
            first_texel: [u8; 4],
            source: &'static str,
            genuine_draw: bool,
            conversion: PresentPixelConversion,
        }
        // Sampled like the FRAME-CONTENT block below: hashing at snapshot
        // time (before a single-plane snapshot's pixels are taken for the
        // presenter) only pays on the frames that will log it. The first
        // eight presents are always sampled (in addition to seq 1 and
        // every 120th) so the early-draw-to-present transition — wr111
        // drew the splash quad into both planes in the first two frames
        // and only the strip draw thereafter — is hashed at the snapshot
        // hop instead of staying silent for exactly those frames.
        let frame_content_sampled = frame_content_enabled()
            && matches!(self.present_sequence.checked_add(1), Some(seq) if present_trace_sampled(seq));
        let now = monotonic_nanos();
        // larp selects the base on every guest plane, then shows nothing
        // when that plane's resource is not host-known (`queue::present`).
        // Record an HDR10-selected base here so the admission loop below
        // cannot silently promote another plane (the UI plane, in the
        // HDR guest order) when the HDR10 plane itself is inadmissible.
        let hdr10_base_resource = present_base_plane_index(planes)
            .and_then(|index| planes.get(index))
            .filter(|plane| {
                plane.colour_space == HDR10_COLOUR_SPACE && plane.count > 0 && !plane.resources_null
            })
            .map(|plane| plane.resource);
        // Deferred-conversion pre-pass (zero-copy admission): when a
        // texture route is predictable for the would-be base plane —
        // the texture query hook reports a pending packet certain to
        // be taken for it on this present, or every PHOENIX_V36.8
        // present-resolve validation already passes with the texture
        // hook installed — admission below skips that plane's
        // snapshot pixel clone entirely. The prediction replicates
        // admission's structural rejects, evidence and base selection
        // from the resource records; it is an optimization gate only:
        // real admission, selection and resolve validation re-derive
        // everything, and any disagreement materializes the deferred
        // pixels before composition (see the materialize step after
        // the resolve block), so a wrong prediction loses only the
        // optimization, never bytes. Returns the plane handle and
        // whether the prediction is query-certain (skip
        // materialization when the final selection agrees).
        let deferred_base: Option<(GraphicsHandle, bool)> = (|| {
            let next_seq = self.present_sequence.checked_add(1)?;
            if !present_texture_bypass_sequence(next_seq) {
                return None;
            }
            let resolve_hook = present_resolve_texture_hook();
            let query_hook = present_texture_query_hook();
            if resolve_hook.is_none() && query_hook.is_none() {
                return None;
            }
            let peek = present_resolve_switch()
                .then(|| self.phoenix_v36_8_present_source)
                .flatten();
            let mut pre: Vec<PresentPlane> = Vec::with_capacity(planes.len());
            let mut areas: Vec<usize> = Vec::with_capacity(planes.len());
            let mut drawn: Vec<bool> = Vec::with_capacity(planes.len());
            let mut fresh: Vec<bool> = Vec::with_capacity(planes.len());
            for plane in planes {
                if plane.count == 0
                    || plane.resources_null
                    || pre.iter().any(|other| other.resource == plane.resource)
                {
                    continue;
                }
                let Some(r) = self.resources.get(&plane.resource) else {
                    continue;
                };
                let Ok(conversion) = present_pixel_conversion(r.texture_format, r.dxgi_format)
                else {
                    continue;
                };
                let Ok(w) = usize::try_from(r.desc.width) else {
                    continue;
                };
                let h = r.desc.height as usize;
                let effective_backing = self.effective_guest_backing_addr(plane.resource);
                if r.device != device
                    || effective_backing.is_none()
                    || r.desc.dimension != ResourceDimension::Texture2D
                    || r.desc.depth_or_array_size != 1
                    || r.desc.mip_levels != 1
                    || w == 0
                    || h == 0
                    || w > 4096
                    || h > 4096
                {
                    continue;
                }
                let Some(expected) = w
                    .checked_mul(h)
                    .and_then(|n| n.checked_mul(conversion.bytes_per_texel()))
                else {
                    continue;
                };
                if expected != r.shadow_len as usize {
                    continue;
                }
                // Conversion-length outcome, mirroring admission:
                // live-guest reads fill a shadow_len buffer (the gate
                // above makes that exact); otherwise the shadow must
                // already hold the bytes or the dropped-shadow
                // recovery must apply.
                let live_guest = matches!(memory, Some(_))
                    && effective_backing.is_some()
                    && !Self::resource_is_render_produced(r);
                if !live_guest && r.data.len() != expected {
                    let recoverable = conversion == PresentPixelConversion::Rgba8
                        && Self::resource_is_render_produced(r)
                        && (r.draw_count_since_present > 0 || r.rendered_epoch > r.presented_epoch)
                        && match self.last_presentation.lock() {
                            Ok(pres) => {
                                pres.width == w
                                    && pres.height == h
                                    && pres.draw_count > 0
                                    && pres.pixels.len() == r.shadow_len as usize
                            }
                            Err(_) => false,
                        };
                    if !recoverable {
                        continue;
                    }
                }
                areas.push(w * h);
                drawn.push(
                    r.rendered_epoch > 0
                        || r.draw_count_since_present > 0
                        || r.guest_write_epoch > r.presented_guest_epoch,
                );
                fresh.push(
                    r.draw_count_since_present > 0
                        || r.rendered_epoch > r.presented_epoch
                        || r.guest_write_epoch > r.presented_guest_epoch,
                );
                pre.push(*plane);
            }
            let demote_plane0 = pre.first().is_some_and(|plane| {
                self.resources.get(&plane.resource).is_some_and(|r| {
                    (r.rendered_epoch > 0
                        && r.rendered_epoch <= r.presented_epoch
                        && r.draw_count_since_present == 0)
                        || (r.rendered_epoch == 0
                            && r.draw_count_since_present == 0
                            && r.phoenix_v36_4_clear_epoch > 0)
                        || (r.rendered_epoch == 0
                            && r.draw_count_since_present == 0
                            && r.guest_write_epoch > 0
                            && r.guest_write_epoch <= r.presented_guest_epoch)
                })
            });
            let (base_idx, rule) = select_present_base_plane_with_rule(
                &pre,
                &areas,
                &drawn,
                &fresh,
                demote_plane0,
                present_bottom_first_override(),
                present_plane_env_override(),
            )?;
            let overlays_pre = pre
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    *index != base_idx && !(rule == "fresh-equal-area" && *index == 0)
                })
                .count();
            if overlays_pre != 0 {
                return None;
            }
            let base_plane = &pre[base_idx];
            let base_res = self.resources.get(&base_plane.resource)?;
            let base_w = usize::try_from(base_res.desc.width).ok()?;
            let base_h = base_res.desc.height as usize;
            // Query-certain same-handle packet for the base: the
            // presenter will take the texture route for this frame.
            if let Some(query) = &query_hook
                && query(
                    base_plane.resource,
                    base_w,
                    base_h,
                    self.identity,
                )
            {
                return Some((base_plane.resource, true));
            }
            // Present-resolve texture prediction: every validation
            // the resolve block below will run, replicated.
            let (src_handle, seq) = peek?;
            if resolve_hook.is_none() {
                return None;
            }
            let conversion =
                present_pixel_conversion(base_res.texture_format, base_res.dxgi_format).ok()?;
            if conversion != PresentPixelConversion::Rgba8 || src_handle == base_plane.resource {
                return None;
            }
            let clear_only = present_resolve_clear_only_gate(
                base_res.phoenix_v36_4_clear_epoch,
                base_res.rendered_epoch,
                base_res.draw_count_since_present,
                present_clear_advanced_since_last_present(
                    self.identity,
                    base_plane.resource,
                    base_res.phoenix_v36_4_clear_epoch,
                ),
                // The shadow is the bytes admission would convert
                // only for render-produced planes; a CPU-written
                // plane's shadow is creation-time content, never its
                // presented bytes, so it proves nothing here.
                Self::resource_is_render_produced(base_res)
                    && present_plane_shadow_is_uniform(&base_res.data),
            );
            if !clear_only {
                return None;
            }
            let entry = self.phoenix_v16_msaa.get(&src_handle)?;
            let fmt = u32::from_le_bytes(entry.desc.clear[..4].try_into().ok()?);
            let dst_overlap = base_res.guest_backing_addr.is_some_and(|dst_base| {
                entry
                    .desc
                    .base
                    .checked_add(entry.desc.bytes)
                    .is_some_and(|src_end| {
                        u64::try_from(base_res.shadow_len)
                            .ok()
                            .and_then(|len| dst_base.checked_add(len))
                            .is_some_and(|dst_end| entry.desc.base < dst_end && dst_base < src_end)
                    })
            });
            let valid = seq != 0
                && seq == entry.phoenix_v36_8_draw_seq
                && seq == self.phoenix_v36_8_draw_seq
                && entry.device == device
                && !entry.desc.depth
                && entry.desc.base != 0
                && entry.desc.bytes != 0
                && !dst_overlap
                && fmt == 28
                && entry.desc.width == base_w
                && entry.desc.height == base_h
                && !self.phoenix_v16_msaa.iter().any(|(h, x)| {
                    *h != src_handle
                        && x.device == device
                        && (x.desc.base == entry.desc.base || Arc::ptr_eq(&x.token, &entry.token))
                });
            valid.then_some((base_plane.resource, false))
        })();
        let mut snapshots = Vec::with_capacity(planes.len());
        let mut admitted = Vec::with_capacity(planes.len());
        for plane in planes {
            // Recorded format/backing for a rejection line when the resource
            // is known; unknown handles report format 0/None in the line.
            let recorded = self
                .resources
                .get(&plane.resource)
                .map(|r| (r.dxgi_format, r.texture_format));
            if plane.count == 0
                || plane.resources_null
                || admitted
                    .iter()
                    .any(|other: &PresentPlane| other.resource == plane.resource)
            {
                let (dxgi_format, texture_format) = recorded.unwrap_or((0, None));
                log_present_plane_rejection(
                    plane.resource,
                    dxgi_format,
                    texture_format,
                    if plane.count == 0 {
                        "empty resource list"
                    } else if plane.resources_null {
                        "null resource list"
                    } else {
                        "duplicate resource"
                    },
                );
                continue;
            }
            let Some(r) = self.resources.get(&plane.resource) else {
                log_present_plane_rejection(plane.resource, 0, None, "unknown resource handle");
                continue;
            };
            let w = usize::try_from(r.desc.width).map_err(|_| GraphicsError::InvalidDescriptor)?;
            let h = r.desc.height as usize;
            // Structural gates, first failure wins, in the order they were
            // previously checked silently. The format gate now admits the
            // conversions in `present_pixel_conversion` (native snapshot
            // bytes decoded to RGBA8 here) instead of RGBA8 alone; every
            // other gate is unchanged.
            let conversion = present_pixel_conversion(r.texture_format, r.dxgi_format);
            // Effective backing (bound or proven whole-resource mapping):
            // a proven-mapped CPU plane that sampled-reads perfectly must
            // not be rejected here for lacking a bound address.
            let effective_backing = self.effective_guest_backing_addr(plane.resource);
            let reject_reason: Option<&'static str> = if r.device != device {
                Some("device mismatch")
            } else if effective_backing.is_none() {
                Some("no guest backing")
            } else if r.desc.dimension != ResourceDimension::Texture2D {
                Some("not a Texture2D")
            } else if let Err(reason) = conversion {
                Some(reason)
            } else if r.desc.depth_or_array_size != 1 {
                Some("depth/array size is not 1")
            } else if r.desc.mip_levels != 1 {
                Some("mip levels is not 1")
            } else if w == 0 || h == 0 || w > 4096 || h > 4096 {
                Some("extent out of range")
            } else if w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(conversion.unwrap().bytes_per_texel()))
                != Some(r.shadow_len as usize)
            {
                Some("data length does not match format and extent")
            } else {
                None
            };
            if let Some(reason) = reject_reason {
                log_present_plane_rejection(
                    plane.resource,
                    r.dxgi_format,
                    r.texture_format,
                    reason,
                );
                continue;
            }
            let conversion = conversion.unwrap();
            // Snapshot fields are captured before the conversion attempt
            // so the dropped-shadow recovery below can re-materialize the
            // shadow through `get_mut` without a live `r` borrow.
            let snap_dxgi_format = r.dxgi_format;
            let snap_texture_format = r.texture_format;
            let snap_data_len = r.data.len();
            let snap_shadow_len = r.shadow_len as usize;
            let snap_draws = r.draw_count_since_present;
            let snap_rendered_epoch = r.rendered_epoch;
            let snap_presented_epoch = r.presented_epoch;
            let snap_guest_write_epoch = r.guest_write_epoch;
            let snap_presented_guest_epoch = r.presented_guest_epoch;
            let snap_clear_epoch = r.phoenix_v36_4_clear_epoch;
            let snap_last_submitted_ns = r.last_submitted_ns;
            let snap_last_gpu_completed_ns = r.last_gpu_completed_ns;
            let snap_render_produced = Self::resource_is_render_produced(r);
            // CPU-written planes: live-read guest bytes (the shadow is
            // creation-time zeros). Render-produced planes and the
            // no-memory (test) path keep shadow semantics.
            let live_guest =
                matches!(memory, Some(_)) && effective_backing.is_some() && !snap_render_produced;
            let genuine_draw = (snap_draws > 0
                && snap_rendered_epoch > snap_presented_epoch
                && snap_last_submitted_ns <= snap_last_gpu_completed_ns
                && snap_last_gpu_completed_ns <= now)
                || (live_guest && snap_guest_write_epoch > snap_presented_guest_epoch);
            // Convert straight from the source bytes: the shadow path
            // previously cloned `r.data` into `raw_pixels` and then copied
            // it again into the converted allocation (two full-frame
            // memcpy + allocation pairs per plane per present). The
            // live-guest buffer moves through the identity conversion
            // instead of being copied a second time.
            let mut live_read_failed = false;
            // Deferred-conversion prediction for this plane (see the
            // pre-pass above): skip the snapshot clone entirely; the
            // pixels are materialized after the resolve block on any
            // fallback path.
            let defer_pixels = deferred_base.is_some_and(|(handle, _)| handle == plane.resource);
            let converted = if defer_pixels {
                Some(Vec::new())
            } else if live_guest {
                let mut buf = vec![0u8; snap_shadow_len];
                match Self::read_resource_with_backing(
                    r,
                    memory.expect("live_guest implies memory"),
                    0,
                    &mut buf,
                    effective_backing,
                ) {
                    Ok(()) => convert_present_plane_pixels_owned(conversion, buf, w, h),
                    Err(_) => {
                        live_read_failed = true;
                        convert_present_plane_pixels(conversion, &r.data, w, h)
                    }
                }
            } else {
                convert_present_plane_pixels(conversion, &r.data, w, h)
            };
            // Dropped-shadow accounting: admission above validated
            // `shadow_len` against the extent, but conversion validates
            // the actual source length. A guest-backed plane bound
            // through `bind_proven_guest_backing` (CLXVI display
            // resources) has `data` cleared at bind while `shadow_len`
            // is retained; a draw into such a plane does not
            // re-materialize the shadow (the draw commit copies into
            // `data` only when it is already full-length), so the
            // shadow source converts as empty (wr105: handle 1037,
            // 3840x2160 RGBA8, `data.len() = 0` vs
            // `shadow_len = 3840*2160*4`). The drawn pixels survive in
            // `last_presentation`, which `phoenix_v36_finish_list`
            // publishes from the finished list's rendered output.
            // Recover them only under fresh-draw evidence for this
            // plane and an exact geometry/length match, then
            // re-materialize the shadow so later presents and sampled
            // reads see the same bytes through the shadow again.
            let mut recovered_dropped_shadow = false;
            let converted = if converted.is_none()
                && conversion == PresentPixelConversion::Rgba8
                && snap_data_len != snap_shadow_len
                && snap_render_produced
                && (snap_draws > 0 || snap_rendered_epoch > snap_presented_epoch)
            {
                let recovered = match self.last_presentation.lock() {
                    Ok(pres) => (pres.width == w
                        && pres.height == h
                        && pres.draw_count > 0
                        && pres.pixels.len() == snap_shadow_len)
                        .then(|| pres.pixels.clone()),
                    Err(_) => None,
                };
                recovered_dropped_shadow = recovered.is_some();
                recovered
            } else {
                converted
            };
            let Some(pixels) = converted else {
                let reason = if live_read_failed {
                    "live guest read failed and shadow dropped (data shorter than shadow_len)"
                } else if snap_data_len != snap_shadow_len {
                    "shadow dropped at bind (data shorter than shadow_len); no shadow pixels to convert"
                } else {
                    "pixel conversion failed"
                };
                log_present_plane_rejection(
                    plane.resource,
                    snap_dxgi_format,
                    snap_texture_format,
                    reason,
                );
                continue;
            };
            if recovered_dropped_shadow {
                if let Some(res) = self.resources.get_mut(&plane.resource)
                    && res.data.len() != pixels.len()
                {
                    res.materialize_shadow();
                    if res.data.len() == pixels.len() {
                        res.data.copy_from_slice(&pixels);
                    }
                }
                if present_log_once_new((
                    plane.resource.to_u64(),
                    u64::from(snap_dxgi_format),
                    "dropped-shadow-recover",
                )) {
                    eprintln!(
                        "[PHOENIX-PRESENT-DROPPED-SHADOW-RECOVER] handle={:?} size={}x{} draws={} rendered_epoch={} data_len={} shadow_len={}; presenting last_presentation pixels and re-materializing shadow (draw commit did not write the bind-dropped shadow)",
                        plane.resource,
                        w,
                        h,
                        snap_draws,
                        snap_rendered_epoch,
                        snap_data_len,
                        snap_shadow_len
                    );
                }
            }
            admitted.push(*plane);
            let (content_hash, content_varied, content_nonblack) = if frame_content_sampled {
                present_plane_content_stats(&pixels)
            } else {
                (0, false, 0)
            };
            let first_texel: [u8; 4] = pixels
                .get(..4)
                .and_then(|p| p.try_into().ok())
                .unwrap_or_default();
            // Which byte source this snapshot was converted from, named
            // on the sampled per-plane line so a black snapshot can be
            // told apart by origin (host shadow after a draw commit,
            // live guest bytes for a CPU-written plane, the
            // dropped-shadow recovery, or the shadow fallback after a
            // failed live read) without re-deriving it from epochs.
            let source = if defer_pixels {
                "deferred-texture"
            } else if live_read_failed {
                "shadow-after-live-read-failed"
            } else if recovered_dropped_shadow {
                "shadow-recovered"
            } else if live_guest {
                "live-guest"
            } else {
                "shadow"
            };
            snapshots.push(PlaneSnapshot {
                handle: plane.resource,
                width: w,
                height: h,
                pixels,
                draws: snap_draws,
                rendered_epoch: snap_rendered_epoch,
                presented_epoch: snap_presented_epoch,
                guest_write_epoch: snap_guest_write_epoch,
                presented_guest_epoch: snap_presented_guest_epoch,
                clear_epoch: snap_clear_epoch,
                backing: effective_backing.unwrap_or(0),
                present_resolved: false,
                texture_routed: false,
                deferred_pixels: defer_pixels,
                skip_materialize: deferred_base
                    .is_some_and(|(handle, certain)| handle == plane.resource && certain),
                content_hash,
                content_varied,
                content_nonblack,
                first_texel,
                source,
                genuine_draw,
                conversion,
            });
        }
        if let Some(resource) = hdr10_base_resource
            && !admitted.iter().any(|plane| plane.resource == resource)
        {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                eprintln!("[PresentX] HDR10 base plane inadmissible; not promoting another plane")
            });
            return Ok(());
        }
        let planes = admitted.as_slice();
        // Largest-drawn step evidence from the snapshots, parallel to the
        // admitted planes: first-resource area, and drawn = rendered at
        // least once on this path (a rendered epoch or a draw since the
        // last present). A clear-only plane (clear epoch but no rendered
        // epoch and no draws) is not drawn evidence, so a larger
        // never-drawn later plane cannot displace plane 0 either.
        let areas: Vec<usize> = snapshots.iter().map(|s| s.width * s.height).collect();
        let drawn: Vec<bool> = snapshots
            .iter()
            .map(|s| {
                s.rendered_epoch > 0 || s.draws > 0 || s.guest_write_epoch > s.presented_guest_epoch
            })
            .collect();
        // Rule 3b evidence: a plane is fresh when it drew since the
        // last present or rendered a new epoch since it was last
        // presented. Plane 0 is demotable when it is a stale repeat
        // (rendered once but already presented, no new draws) or
        // clear-only (cleared, never rendered, no draws).
        let fresh: Vec<bool> = snapshots
            .iter()
            .map(|s| {
                s.draws > 0
                    || s.rendered_epoch > s.presented_epoch
                    || s.guest_write_epoch > s.presented_guest_epoch
            })
            .collect();
        let demote_plane0 = snapshots.first().is_some_and(|s| {
            (s.rendered_epoch > 0 && s.rendered_epoch <= s.presented_epoch && s.draws == 0)
                || (s.rendered_epoch == 0 && s.draws == 0 && s.clear_epoch > 0)
                || (s.rendered_epoch == 0
                    && s.draws == 0
                    && s.guest_write_epoch > 0
                    && s.guest_write_epoch <= s.presented_guest_epoch)
        });
        let guest_indices: Vec<usize> = planes.iter().map(|plane| plane.guest_index).collect();
        let bottom_first = present_bottom_first_override();
        let Some((base_index, selection_rule)) = select_present_base_plane_with_rule(
            planes,
            &areas,
            &drawn,
            &fresh,
            demote_plane0,
            bottom_first,
            present_plane_env_override(),
        ) else {
            // Bottom-first with no admitted guest plane 0 (it was
            // unregistered at the service layer or rejected above):
            // drop the present rather than promoting a later plane to
            // base, mirroring native-reference/the Metal reference port. The guest re-presents
            // next frame; no epoch or draw count advances.
            if bottom_first
                && present_log_once_new((queue.to_u64(), planes.len() as u64, "bottom-first"))
            {
                eprintln!(
                    "[PresentX] bottom-first: guest plane 0 missing from admitted planes {guest_indices:?}; dropping present instead of promoting a later plane (unset XENORA_PRESENT_ORDER to use the default rule)"
                );
            }
            return Ok(());
        };
        if self.backend_id != GraphicsBackendId::MetalNative {
            return Err(GraphicsError::NativeMetalRequired);
        }
        // PHOENIX_V36.8_PRESENT_RESOLVE (experimental, opt-in): the measured
        // guest shape clears the display plane (draws=0, clear_epoch>0) and
        // draws the frame into a same-geometry retained target, issuing no
        // copy/resolve call anywhere in the stream. Present the last
        // successful in-place draw's pixels for that clear-only plane
        // (the selected base plane in a multi-plane present; overlays
        // compose over the resolved base pixels below), consuming the
        // association exactly once. Any validation failure falls back to
        // presenting the plane as-is.
        //
        // Identity audit: the association is a single (handle, draw_seq)
        // slot stamped by the last successful in-place draw. Taking it at
        // the first present that reaches this point — including a busy
        // present, which cannot apply it — stops a draw from being bound
        // to a plane presented frames later. A multi-plane present is
        // eligible through its selected base plane: the validations below
        // already key on `snapshots[base_index]` (clear-only, geometry,
        // format, backing overlap, exact draw_seq), and the multi-plane
        // composition below blends overlays over that same base snapshot,
        // so resolving the base before composition applies the
        // association in the present following the draw instead of
        // expiring it unused. Applying it still
        // requires the entry found by handle to carry that exact draw_seq
        // (and still be the context's latest stamped draw), on this device,
        // non-depth, format 28, same geometry, with a unique backing base
        // and token, not overlapping the plane's guest backing. Handles are
        // never reused (monotonic ids; destroy removes the entry), so a
        // destroyed source fails the lookup. Residual: writes that do not
        // stamp (other retained draw paths, clears, copies into the token)
        // are not epoch-tracked — `phoenix_v368_clear_mask` is cumulative
        // "ever cleared", so it cannot prove clear-after-draw either.
        let context_key = self.identity;
        // Overlays the composition below will actually blend (the
        // fresh-equal-area exclusion of a demoted plane 0 mirrors the
        // compose filter): zero means the presented frame is the base
        // plane alone, the only shape eligible for the texture-route
        // bypass (a composed frame has no single texture to present).
        let effective_overlay_count = snapshots
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                *index != base_index && !(selection_rule == "fresh-equal-area" && *index == 0)
            })
            .count();
        let resolve_candidate = present_resolve_switch()
            .then(|| self.phoenix_v36_8_present_source.take())
            .flatten();
        if let Some((src_handle, seq)) = resolve_candidate {
            if busy {
                static PRESENT_RESOLVE_REJECT_LOG_COUNT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                if submit_sync_log_sample(&PRESENT_RESOLVE_REJECT_LOG_COUNT).is_some() {
                    eprintln!(
                        "[PHOENIX-V36.8-PRESENT-RESOLVE-REJECT] dst={:?} src={src_handle:?} draw_seq={seq} reason={}; presenting planes as-is (association consumed)",
                        snapshots[base_index].handle, "queue busy or work in flight"
                    );
                }
            } else {
                let snapshot = &snapshots[base_index];
                let dst = snapshot.handle;
                // A destination is clear-only when the guest cleared it and
                // has not rendered into it since. `snapshot.draws` counts
                // draws since the previous present, so a frame that renders
                // and then clears the display plane still reports draws
                // while holding only the clear. The guest's scanout flow is
                // exactly that order: clear the display plane, render the
                // scene into its target, resolve the target into the plane,
                // present. Comparing the clear epoch with the render epoch is
                // what proves the clear is the last write; the draw counter
                // alone cannot, and treating it as proof presented a plane
                // that had been cleared after its last draw (verified black).
                let (clear_epoch, render_epoch) = self
                    .resources
                    .get(&dst)
                    .map_or((0, 0), |r| (r.phoenix_v36_4_clear_epoch, r.rendered_epoch));
                let cleared_since_render = clear_epoch > 0 && clear_epoch > render_epoch;
                // Uniform-shadow clause (see
                // `present_resolve_clear_only_gate`): the snapshot
                // bytes are authoritative when present; a deferred
                // snapshot is empty by construction, so fall back to
                // the render-produced shadow the pre-pass sampled.
                let shadow_uniform = if !snapshot.pixels.is_empty() {
                    present_plane_shadow_is_uniform(&snapshot.pixels)
                } else {
                    self.resources.get(&dst).is_some_and(|r| {
                        Self::resource_is_render_produced(r)
                            && present_plane_shadow_is_uniform(&r.data)
                    })
                };
                let clear_only = present_resolve_clear_only_gate(
                    clear_epoch,
                    render_epoch,
                    snapshot.draws,
                    present_clear_advanced_since_last_present(context_key, dst, clear_epoch),
                    shadow_uniform,
                );
                let admission = if snapshot.draws == 0 {
                    "clear-only"
                } else if cleared_since_render {
                    "cleared-after-render"
                } else {
                    "cleared-uniform-shadow"
                };
                let mut reject: Option<String> = None;
                let mut raw: Option<Vec<u8>> = None;
                let mut texture_routed = false;
                let mut src_base = 0u64;
                let mut src_samples = 0usize;
                if !clear_only {
                    reject = Some("plane not clear-only".to_string());
                } else if src_handle == dst {
                    reject = Some("source is the presented plane".to_string());
                } else if snapshot.conversion != PresentPixelConversion::Rgba8 {
                    // The resolve overwrites the destination shadow with
                    // RGBA8 readback; on a converted (BGRA8/R10/RGBA16F)
                    // plane that would corrupt its native-format bytes.
                    // Present the converted snapshot as-is instead.
                    reject = Some("plane pixel format is not RGBA8".to_string());
                } else {
                    let dst_backing = self
                        .resources
                        .get(&dst)
                        .and_then(|resource| resource.guest_backing_addr);
                    let checked = self.phoenix_v16_msaa.get(&src_handle).and_then(|entry| {
                        let fmt = u32::from_le_bytes(entry.desc.clear[..4].try_into().ok()?);
                        let dst_overlap =
                            dst_backing.is_some_and(|dst_base| {
                                entry.desc.base.checked_add(entry.desc.bytes).is_some_and(
                                    |src_end| {
                                        u64::try_from(snapshot.pixels.len())
                                            .ok()
                                            .and_then(|len| dst_base.checked_add(len))
                                            .is_some_and(|dst_end| {
                                                entry.desc.base < dst_end && dst_base < src_end
                                            })
                                    },
                                )
                            });
                        (seq != 0
                            && seq == entry.phoenix_v36_8_draw_seq
                            && seq == self.phoenix_v36_8_draw_seq
                            && entry.device == device
                            && !entry.desc.depth
                            && entry.desc.base != 0
                            && entry.desc.bytes != 0
                            && !dst_overlap
                            && fmt == 28
                            && entry.desc.width == snapshot.width
                            && entry.desc.height == snapshot.height
                            && !self.phoenix_v16_msaa.iter().any(|(h, x)| {
                                *h != src_handle
                                    && x.device == device
                                    && (x.desc.base == entry.desc.base
                                        || Arc::ptr_eq(&x.token, &entry.token))
                            }))
                        .then(|| (entry.token.clone(), entry.desc.samples, entry.desc.base))
                    });
                    match checked {
                        None => {
                            reject = Some(
                                "source stale, foreign, identity, or geometry/format mismatch"
                                    .to_string(),
                            )
                        }
                        Some((token, samples, base)) => {
                            src_base = base;
                            src_samples = samples;
                            // Texture bypass first: when the hook is
                            // installed (CLI texture observer present),
                            // the frame is the base plane alone, and
                            // this sequence is not a sampled-stats/dump
                            // frame, the hook resolves (MSAA) or copies
                            // (single-sample) the source token into a
                            // retained destination texture and publishes
                            // it for this present. Success skips the
                            // token readback (blit + sync wait + CPU
                            // copy), the shadow fill, and every
                            // downstream CPU byte copy; any refusal
                            // falls through to the pixel readback below
                            // unchanged.
                            let texture_hook = if effective_overlay_count == 0
                                && matches!(
                                    self.present_sequence.checked_add(1),
                                    Some(next)
                                        if present_texture_bypass_sequence(next)
                                ) {
                                present_resolve_texture_hook()
                            } else {
                                None
                            };
                            if let Some(hook) = texture_hook
                                && match hook(
                                    &token,
                                    dst,
                                    src_handle,
                                    snapshot.width,
                                    snapshot.height,
                                    context_key,
                                ) {
                                    Ok(()) => true,
                                    Err(error) => {
                                        eprintln!(
                                            "[PHOENIX-V36.8-PRESENT-RESOLVE-TEXTURE-FALLBACK] dst={dst:?} src={src_handle:?} draw_seq={seq} error={error:?}; falling back to pixel readback this present"
                                        );
                                        false
                                    }
                                }
                            {
                                texture_routed = true;
                            }
                            let callback = if texture_routed {
                                None
                            } else if samples > 1 {
                                self.phoenix_v368_resolve.as_ref()
                            } else {
                                self.phoenix_v369_alpha_read.as_ref()
                            };
                            match callback {
                                // Texture-routed: no readback ran and
                                // no reject is recorded; the routed arm
                                // of the match below applies the frame.
                                None if texture_routed => {}
                                None => reject = Some("no token readback callback".to_string()),
                                Some(cb) => {
                                    // A deferred snapshot's `pixels` are
                                    // empty by construction (admission
                                    // above fills them only when the
                                    // texture route is not predicted), so
                                    // the readback is measured against the
                                    // plane's extent conversion, exactly
                                    // what admission proved equals the
                                    // shadow length - never against that
                                    // deferred buffer.
                                    let expected = snapshot
                                        .width
                                        .checked_mul(snapshot.height)
                                        .and_then(|n| {
                                            n.checked_mul(snapshot.conversion.bytes_per_texel())
                                        });
                                    match cb(&token) {
                                        Ok(bytes) if expected == Some(bytes.len()) => {
                                            raw = Some(bytes);
                                        }
                                        Ok(bytes) => {
                                            reject = Some(format!(
                                                "readback {} bytes != plane {} bytes",
                                                bytes.len(),
                                                expected.unwrap_or(0)
                                            ))
                                        }
                                        Err(e) => reject = Some(format!("readback failed: {e:?}")),
                                    }
                                }
                            }
                        }
                    }
                }
                match (raw, reject) {
                    _ if texture_routed => {
                        // Texture route: the retained destination
                        // texture the hook published is the resolved
                        // frame (see `PresentResolveTextureHook`). No
                        // CPU bytes exist for this snapshot: the
                        // admission allocation is dropped, the shadow
                        // is deliberately not filled (a later sampled
                        // or pixel present re-resolves and fills it),
                        // and downstream byte consumers skip this
                        // snapshot. Epochs, draws and genuine-draw
                        // evidence advance exactly as on the pixel
                        // resolve route.
                        let snapshot = &mut snapshots[base_index];
                        let byte_len = snapshot.width * snapshot.height * 4;
                        snapshot.pixels = Vec::new();
                        snapshot.draws += 1;
                        snapshot.genuine_draw = true;
                        snapshot.present_resolved = true;
                        snapshot.texture_routed = true;
                        snapshot.source = "present-resolved-texture";
                        snapshot.first_texel = [0; 4];
                        // Sampled like the other present traces (first
                        // frames plus a periodic cadence): this fires on
                        // every texture-routed present, and the line is
                        // pure diagnostics on the guest present thread.
                        if present_trace_sampled(seq) {
                            eprintln!(
                                "[PHOENIX-V36.8-PRESENT-RESOLVE-TEXTURE] dst={dst:?} src={src_handle:?} src_base={src_base:#x} draw_seq={seq} samples={src_samples} admission={admission} clear_epoch={clear_epoch} render_epoch={render_epoch} bytes={byte_len} genuine_draw=true; texture route: source resolved/copied into retained destination texture, no readback, no shadow fill"
                            );
                        }
                    }
                    (Some(bytes), _) => {
                        // Move the readback allocation into the snapshot
                        // and copy from there into the shadow: one
                        // full-frame memcpy instead of copy-into-shadow
                        // plus a clone into the snapshot. Final bytes in
                        // both buffers are identical to the previous
                        // order.
                        let snapshot = &mut snapshots[base_index];
                        let (dst_pre_hash, dst_pre_varied) =
                            (snapshot.content_hash, snapshot.content_varied);
                        snapshot.pixels = bytes;
                        let byte_len = snapshot.pixels.len();
                        if let Some(r) = self.resources.get_mut(&dst) {
                            // A guest-backed plane's shadow may have been
                            // dropped at bind time; re-materialize it so
                            // the copy lands instead of panicking.
                            r.materialize_shadow();
                            r.data.copy_from_slice(&snapshot.pixels);
                        }
                        snapshot.draws += 1;
                        snapshot.genuine_draw = true;
                        snapshot.present_resolved = true;
                        snapshot.deferred_pixels = false;
                        snapshot.source = "present-resolved";
                        snapshot.first_texel = snapshot
                            .pixels
                            .get(..4)
                            .and_then(|p| p.try_into().ok())
                            .unwrap_or_default();
                        if frame_content_sampled {
                            (
                                snapshot.content_hash,
                                snapshot.content_varied,
                                snapshot.content_nonblack,
                            ) = present_plane_content_stats(&snapshot.pixels);
                        }
                        let (src_hash, src_varied) = if frame_content_sampled {
                            (snapshot.content_hash, snapshot.content_varied)
                        } else {
                            (0, false)
                        };
                        // Sampled like the other present traces; this is
                        // per-present diagnostics on the present thread.
                        if present_trace_sampled(seq) {
                            eprintln!(
                                "[PHOENIX-V36.8-PRESENT-RESOLVE] dst={dst:?} src={src_handle:?} src_base={src_base:#x} draw_seq={seq} samples={src_samples} admission={admission} clear_epoch={clear_epoch} render_epoch={render_epoch} bytes={byte_len} src_hash={src_hash:016x} src_varied={src_varied} dst_pre_hash={dst_pre_hash:016x} dst_pre_varied={dst_pre_varied} genuine_draw=true; experimental present-time association, no guest copy/resolve call"
                            );
                        }
                    }
                    (None, reject) => {
                        let entry_evidence = self
                            .phoenix_v16_msaa
                            .get(&src_handle)
                            .map(|entry| {
                                format!(
                                    "entry_base={:#x} entry_draw_seq={} entry_samples={}",
                                    entry.desc.base,
                                    entry.phoenix_v36_8_draw_seq,
                                    entry.desc.samples
                                )
                            })
                            .unwrap_or_else(|| "entry=absent".to_string());
                        static PRESENT_RESOLVE_ADMISSION_REJECT_LOG_COUNT:
                            std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                        if submit_sync_log_sample(&PRESENT_RESOLVE_ADMISSION_REJECT_LOG_COUNT)
                            .is_some()
                        {
                            eprintln!(
                                "[PHOENIX-V36.8-PRESENT-RESOLVE-REJECT] dst={dst:?} src={src_handle:?} draw_seq={seq} reason={} {}; presenting plane as-is",
                                reject.unwrap_or_else(|| "unknown".to_string()),
                                entry_evidence
                            );
                        }
                    }
                }
            }
        }
        // Deferred-pixel materialization: snapshots whose admission
        // conversion was deferred (texture route predicted) get
        // their pixels back here unless the prediction held exactly
        // — texture-routed by the resolve hook, or query-certain for
        // the actual base with no effective overlays. Any other
        // outcome (hook refusal with a rejected resolve, selection
        // disagreement, overlays present) materializes through the
        // same conversion admission would have used, including
        // dropped-shadow recovery and shadow refill.
        for (index, snapshot) in snapshots.iter_mut().enumerate() {
            if !snapshot.deferred_pixels || snapshot.texture_routed || !snapshot.pixels.is_empty() {
                continue;
            }
            let certain =
                snapshot.skip_materialize && index == base_index && effective_overlay_count == 0;
            if certain {
                continue;
            }
            snapshot.deferred_pixels = false;
            let effective_now = self
                .effective_guest_backing_addr(snapshot.handle)
                .unwrap_or(0);
            let Some(r) = self.resources.get(&snapshot.handle) else {
                continue;
            };
            let live_now = matches!(memory, Some(_))
                && effective_now != 0
                && !Self::resource_is_render_produced(r);
            let mut recovered = false;
            let converted_now = if live_now {
                let mut buf = vec![0u8; r.shadow_len as usize];
                match Self::read_resource_with_backing(
                    r,
                    memory.expect("live_now implies memory"),
                    0,
                    &mut buf,
                    Some(effective_now),
                ) {
                    Ok(()) => convert_present_plane_pixels_owned(
                        snapshot.conversion,
                        buf,
                        snapshot.width,
                        snapshot.height,
                    ),
                    Err(_) => convert_present_plane_pixels(
                        snapshot.conversion,
                        &r.data,
                        snapshot.width,
                        snapshot.height,
                    ),
                }
            } else {
                convert_present_plane_pixels(
                    snapshot.conversion,
                    &r.data,
                    snapshot.width,
                    snapshot.height,
                )
            };
            let converted_now = if converted_now.is_none()
                && snapshot.conversion == PresentPixelConversion::Rgba8
                && r.data.len() != r.shadow_len as usize
                && Self::resource_is_render_produced(r)
                && (snapshot.draws > 0 || snapshot.rendered_epoch > snapshot.presented_epoch)
            {
                let rec = match self.last_presentation.lock() {
                    Ok(pres) => (pres.width == snapshot.width
                        && pres.height == snapshot.height
                        && pres.draw_count > 0
                        && pres.pixels.len() == r.shadow_len as usize)
                        .then(|| pres.pixels.clone()),
                    Err(_) => None,
                };
                recovered = rec.is_some();
                rec
            } else {
                converted_now
            };
            match converted_now {
                Some(pixels) => {
                    snapshot.pixels = pixels;
                    if recovered
                        && let Some(res) = self.resources.get_mut(&snapshot.handle)
                        && res.data.len() != snapshot.pixels.len()
                    {
                        res.materialize_shadow();
                        if res.data.len() == snapshot.pixels.len() {
                            res.data.copy_from_slice(&snapshot.pixels);
                        }
                    }
                    snapshot.source = if recovered {
                        "shadow-recovered"
                    } else if live_now {
                        "live-guest"
                    } else {
                        "shadow"
                    };
                    snapshot.first_texel = snapshot
                        .pixels
                        .get(..4)
                        .and_then(|p| p.try_into().ok())
                        .unwrap_or_default();
                    if frame_content_sampled {
                        (
                            snapshot.content_hash,
                            snapshot.content_varied,
                            snapshot.content_nonblack,
                        ) = present_plane_content_stats(&snapshot.pixels);
                    }
                }
                None => {
                    eprintln!(
                        "[PHOENIX-PRESENT-DEFERRED-MATERIALIZE] handle={:?} size={}x{}; deferred pixels could not be materialized on the fallback path, snapshot presents empty (admission predicted this plane admissible)",
                        snapshot.handle, snapshot.width, snapshot.height
                    );
                }
            }
        }
        // Re-verify every snapshot's identity at present time: the handle
        // the guest plane names must still carry the epoch and backing
        // captured above. A drift means the snapshot was bound from a
        // different frame than the last draw into that handle; log it and
        // re-take the snapshot rather than presenting the stale bound
        // pixels. The opt-in resolve above changes only the destination
        // bytes, never its rendered epoch or backing, so it cannot drift.
        for snapshot in &mut snapshots {
            let effective_now = self
                .effective_guest_backing_addr(snapshot.handle)
                .unwrap_or(0);
            let drifted = self.resources.get(&snapshot.handle).is_none_or(|r| {
                r.rendered_epoch != snapshot.rendered_epoch
                    || r.guest_write_epoch != snapshot.guest_write_epoch
                    || effective_now != snapshot.backing
            });
            // A texture-routed snapshot carries no pixels to re-take:
            // its frame is the retained texture the hook published for
            // the stamped source draw, and the destination plane's
            // epochs are unchanged by the resolve, so there is nothing
            // to re-verify against the shadow.
            if drifted
                && !snapshot.texture_routed
                && !(snapshot.deferred_pixels && snapshot.skip_materialize)
            {
                eprintln!(
                    "[PHOENIX-PRESENT-SNAPSHOT-DRIFT] handle={:?} snapshot_rendered_epoch={} snapshot_backing={:#x}; re-taking at present time",
                    snapshot.handle, snapshot.rendered_epoch, snapshot.backing
                );
                if let Some(r) = self.resources.get(&snapshot.handle) {
                    // Re-take through the same conversion as admission, so a
                    // drifted BGRA8/R10/RGBA16F plane still presents RGBA8;
                    // CPU-written planes re-read live guest bytes.
                    let live_now = matches!(memory, Some(_))
                        && effective_now != 0
                        && !Self::resource_is_render_produced(r);
                    // Same copy shape as admission: convert straight from
                    // the source bytes, moving the live-guest buffer
                    // through the identity conversion.
                    let converted_now = if live_now {
                        let mut buf = vec![0u8; r.shadow_len as usize];
                        match Self::read_resource_with_backing(
                            r,
                            memory.expect("live_now implies memory"),
                            0,
                            &mut buf,
                            Some(effective_now),
                        ) {
                            Ok(()) => convert_present_plane_pixels_owned(
                                snapshot.conversion,
                                buf,
                                snapshot.width,
                                snapshot.height,
                            ),
                            Err(_) => convert_present_plane_pixels(
                                snapshot.conversion,
                                &r.data,
                                snapshot.width,
                                snapshot.height,
                            ),
                        }
                    } else {
                        convert_present_plane_pixels(
                            snapshot.conversion,
                            &r.data,
                            snapshot.width,
                            snapshot.height,
                        )
                    };
                    if let Some(pixels) = converted_now {
                        snapshot.pixels = pixels;
                    }
                    snapshot.draws = r.draw_count_since_present;
                    snapshot.rendered_epoch = r.rendered_epoch;
                    snapshot.presented_epoch = r.presented_epoch;
                    snapshot.guest_write_epoch = r.guest_write_epoch;
                    snapshot.presented_guest_epoch = r.presented_guest_epoch;
                    snapshot.clear_epoch = r.phoenix_v36_4_clear_epoch;
                    snapshot.backing = effective_now;
                    snapshot.present_resolved = false;
                    snapshot.texture_routed = false;
                    snapshot.deferred_pixels = false;
                    snapshot.source = if live_now { "live-guest" } else { "shadow" };
                    snapshot.first_texel = snapshot
                        .pixels
                        .get(..4)
                        .and_then(|p| p.try_into().ok())
                        .unwrap_or_default();
                    snapshot.genuine_draw = (r.draw_count_since_present > 0
                        && r.rendered_epoch > r.presented_epoch
                        && r.last_submitted_ns <= r.last_gpu_completed_ns
                        && r.last_gpu_completed_ns <= now)
                        || (live_now && r.guest_write_epoch > r.presented_guest_epoch);
                    if frame_content_sampled {
                        (
                            snapshot.content_hash,
                            snapshot.content_varied,
                            snapshot.content_nonblack,
                        ) = present_plane_content_stats(&snapshot.pixels);
                    }
                }
            }
        }
        let (width, height) = (snapshots[base_index].width, snapshots[base_index].height);
        // Per-plane strided levels on the final (converted/resolved)
        // snapshot bytes, for the black-transition tracker below. Computed
        // before the single-plane take moves the base pixels out.
        // Texture-routed snapshots contribute no level evidence
        // (`None`): the tracker must not mistake their empty byte
        // buffer for a black frame.
        let plane_levels: Vec<(u64, GraphicsHandle, Option<u8>)> = snapshots
            .iter()
            .map(|snapshot| {
                (
                    context_key,
                    snapshot.handle,
                    (!snapshot.texture_routed
                        && snapshot.pixels.len() == snapshot.width * snapshot.height * 4)
                        .then(|| present_plane_strided_level(&snapshot.pixels)),
                )
            })
            .collect();
        // One-shot sampled alpha statistics for each non-base plane in a
        // multi-plane present (hint only; see `present_plane_alpha_stats`).
        // The filter mirrors the overlay set composed below, including
        // the fresh-equal-area exclusion of a demoted plane 0.
        if snapshots.len() > 1 {
            for (index, snapshot) in snapshots.iter().enumerate().filter(|(index, snapshot)| {
                *index != base_index
                    && !snapshot.texture_routed
                    && !snapshot.pixels.is_empty()
                    && !(selection_rule == "fresh-equal-area" && *index == 0)
            }) {
                log_present_plane_alpha_once(context_key, snapshot.handle, &snapshot.pixels);
            }
        }
        // Magenta diagnostic on every admitted plane, base included (the
        // closed-over alpha walk above only sees overlays, while a
        // purple/magenta scene cast sits in the base framebuffer):
        // sampled and logged once per entry into the magenta state, so
        // steady-state presents pay only the bounded sample walk.
        for snapshot in snapshots
            .iter()
            .filter(|s| !s.texture_routed && !s.pixels.is_empty())
        {
            log_present_plane_magenta(context_key, snapshot.handle, &snapshot.pixels);
        }
        // Single-plane presents skip compose_present_planes' base.to_vec()
        // clone (~33MB/frame at 4K): take the snapshot pixels directly.
        // The snapshot is taken after the opt-in present-resolve above, so
        // a resolved frame presents the resolved bytes; multi-plane
        // composition reads the same snapshots. A texture-routed base
        // takes this branch too: its pixels are empty by construction
        // and no overlays were composed over it (bypass eligibility
        // required an effective overlay count of zero).
        let pixels = if snapshots.len() == 1
            || snapshots[base_index].texture_routed
            || snapshots[base_index].deferred_pixels
        {
            std::mem::take(&mut snapshots[base_index].pixels)
        } else {
            // Series S two-plane shape: premultiplied overlays by default
            // (bottom-first base already chosen above), matching the
            // guest UI plane's weighted colours. Other selections keep
            // the `XENORA_PRESENT_PREMULTIPLIED` opt-in. A compose error
            // falls back to the base plane alone this frame.
            let premultiplied =
                present_overlay_premultiplied() || selection_rule == "series-s-2plane";
            let overlay_count = snapshots
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    *index != base_index && !(selection_rule == "fresh-equal-area" && *index == 0)
                })
                .count();
            let fallback_context = format!(
                "base_handle={:?} base_guest={} overlays={}",
                snapshots[base_index].handle, guest_indices[base_index], overlay_count
            );
            // Take the base snapshot's allocation as the compose output
            // (taken before the overlay slices are collected, which
            // exclude the base): the multi-plane path then needs no
            // base clone, matching the single-plane take above. The
            // snapshot's pixels are not read again after this point.
            let base_pixels = std::mem::take(&mut snapshots[base_index].pixels);
            let overlays: Vec<(usize, usize, &[u8])> = snapshots
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    *index != base_index && !(selection_rule == "fresh-equal-area" && *index == 0)
                })
                .map(|(_, snapshot)| (snapshot.width, snapshot.height, snapshot.pixels.as_slice()))
                .collect();
            compose_present_planes_or_base_owned(
                width,
                height,
                base_pixels,
                &overlays,
                premultiplied,
                &fallback_context,
            )
        };
        let total_draws = snapshots
            .iter()
            .fold(0usize, |acc, snapshot| acc.saturating_add(snapshot.draws));
        let genuine_draw = snapshots.iter().any(|snapshot| snapshot.genuine_draw);
        let stale_planes: Vec<usize> = snapshots
            .iter()
            .enumerate()
            .filter(|(_, snapshot)| {
                present_snapshot_is_stale(
                    snapshot.rendered_epoch,
                    snapshot.presented_epoch,
                    snapshot.present_resolved,
                )
            })
            .map(|(index, _)| index)
            .collect();
        let seq = self
            .present_sequence
            .checked_add(1)
            .ok_or(GraphicsError::SubmissionFailed)?;
        self.native_presenter
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(
            &pixels,
            width,
            height,
            seq,
            // The base handle whenever the presented frame is the base
            // plane alone (single-plane, or multi-plane with every
            // overlay excluded by the selection rule): the presenter
            // can then match a pending per-plane texture packet for it
            // — including the packet a texture-routed present-resolve
            // published for `dst` — instead of only ever matching
            // single-plane presents. Composed frames keep `None`
            // (no single resource identity).
            (effective_overlay_count == 0).then_some(snapshots[base_index].handle),
        )?;
        self.phoenix_v36_5_presented_draw |= genuine_draw;
        if frame_content_enabled() {
            // Sampled: the serial FNV walk over a 4K frame costs tens of ms
            // on the guest thread (measured in the traced maintainer run).
            // Hash the first eight frames and every 120th frame; skipped
            // frames stay silent. The first-eight arm matches the snapshot
            // sampling above so the early splash frames are hashed at
            // every hop instead of only at the draw.
            if present_trace_sampled(seq) {
                // With no effective overlays the output is the final base
                // snapshot, including any resolve or late materialization.
                let base = &snapshots[base_index];
                let (hash, varied, nonblack, level) = if frame_content_sampled
                    && effective_overlay_count == 0
                    && let Some(level) = plane_levels[base_index].2
                {
                    (
                        base.content_hash,
                        base.content_varied,
                        base.content_nonblack,
                        level,
                    )
                } else {
                    let (hash, varied, nonblack) = present_plane_content_stats(&pixels);
                    (hash, varied, nonblack, present_plane_strided_level(&pixels))
                };
                eprintln!(
                    "[PHOENIX-V36.8-FRAME-CONTENT] hash={hash:016x} varied_pixels={varied} draws={total_draws} nonblack_texels={nonblack} first_texel={:?} strided_level={}",
                    pixels.get(..4),
                    level
                );
                // Per-plane identity for the sampled frame: which handle
                // actually supplied each plane, the epoch it was bound at
                // versus the epoch it had already presented, and its
                // content hash — so a correct intermediate beside a black
                // named present resource shows up as a stale-repeat plane
                // here instead of only as a black composed frame above.
                for (index, snapshot) in snapshots.iter().enumerate() {
                    let epoch_state = present_epoch_state(
                        snapshot.rendered_epoch,
                        snapshot.presented_epoch,
                        snapshot.present_resolved,
                    );
                    eprintln!(
                        "[PHOENIX-V36.8-FRAME-CONTENT-PLANE] seq={seq} plane={index} handle={:?} backing={:#x} rendered_epoch={} presented_epoch={} draws={} clear_epoch={} epoch_state={epoch_state} hash={:016x} varied_pixels={} nonblack_texels={} first_texel={:?} strided_level={} source={}",
                        snapshot.handle,
                        snapshot.backing,
                        snapshot.rendered_epoch,
                        snapshot.presented_epoch,
                        snapshot.draws,
                        snapshot.clear_epoch,
                        snapshot.content_hash,
                        snapshot.content_varied,
                        snapshot.content_nonblack,
                        snapshot.first_texel,
                        plane_levels
                            .get(index)
                            .map_or(0, |level| level.2.unwrap_or(0)),
                        snapshot.source,
                    );
                    if epoch_state == "stale-repeat" {
                        eprintln!(
                            "[PHOENIX-PRESENT-STALE-EPOCH] seq={seq} plane={index} handle={:?} rendered_epoch={} presented_epoch_at_snapshot={} draws={} clear_epoch={}; no draw into this handle since its last present, presenting the already-presented epoch",
                            snapshot.handle,
                            snapshot.rendered_epoch,
                            snapshot.presented_epoch,
                            snapshot.draws,
                            snapshot.clear_epoch,
                        );
                    }
                }
            }
        }
        // Per-present stderr line: sampled like FRAME-CONTENT above so
        // untraced steady-state presenting pays no formatting/IO cost.
        if present_trace_sampled(seq) {
            eprintln!(
                "[PHOENIX-V36.5-FRAME-EVIDENCE] sequence={seq} genuine_draw={genuine_draw} draws={total_draws} stale_epoch_planes={stale_planes:?}"
            );
        }
        for snapshot in &snapshots {
            // Successful-present baseline for the resolve gate's
            // cleared-since-last-present clause (see
            // `present_resolve_clear_only_gate`).
            record_present_clear_epoch(context_key, snapshot.handle, snapshot.clear_epoch);
            let r = self
                .resources
                .get_mut(&snapshot.handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            // Monotonic: a stale-repeat snapshot must not regress the
            // presented epoch below the last epoch actually presented.
            if snapshot.rendered_epoch > r.presented_epoch {
                r.presented_epoch = snapshot.rendered_epoch;
            }
            if snapshot.guest_write_epoch > r.presented_guest_epoch {
                r.presented_guest_epoch = snapshot.guest_write_epoch;
            }
            r.draw_count_since_present = 0;
        }
        self.present_sequence = seq;
        if let Ok(mut pres) = self.last_presentation.lock() {
            pres.width = width;
            pres.height = height;
            // Empty exactly when the base was texture-routed (no CPU
            // bytes were ever produced for this frame); sampled
            // presents always take the pixel route and repopulate.
            pres.pixels = pixels;
            pres.frame_index = seq;
            pres.draw_count = total_draws;
            pres.backend = Some(self.backend_id);
        }
        // Layout-change line only (see `PresentPlaneLayout`): the first
        // present of each distinct admitted plane set / sizes / formats
        // / shown index, never per steady-state frame.
        log_present_plane_layout_if_changed(&present_plane_layout(
            context_key,
            snapshots
                .iter()
                .zip(planes.iter())
                .map(|(snapshot, plane)| PresentPlaneLayoutPlane {
                    guest_index: plane.guest_index,
                    handle: snapshot.handle,
                    width: snapshot.width,
                    height: snapshot.height,
                    dxgi_format: self
                        .resources
                        .get(&snapshot.handle)
                        .map_or(0, |resource| resource.dxgi_format),
                    colour_space: plane.colour_space,
                })
                .collect(),
            base_index,
        ));
        // Sampled on the FRAME-EVIDENCE cadence above: two formatted
        // stderr writes (with a debug-formatted guest-index list) on
        // every present cost a stderr lock and a write syscall each on
        // the guest present thread, which is exactly the thread a boot
        // draw flood is trying to produce the next frame on. The
        // sequence numbers stay available on the sampled lines and in
        // the [fps] buckets.
        if present_trace_sampled(seq) {
            eprintln!(
                "[PHOENIX-MULTIPLANE-PRESENTED] seq={seq} planes={} requested_planes={requested_plane_count} encoded_planes={} base={base_index} base_guest={} guest={guest_indices:?} selection={selection_rule} size={width}x{height} draws={total_draws}",
                planes.len(),
                planes.len(),
                guest_indices[base_index]
            );
            eprintln!(
                "[PHOENIX-V36.4-PRESENTED] seq={seq} target={:?} size={width}x{height} draws={total_draws}; explicit guest planes",
                snapshots[base_index].handle
            );
        }
        for report in observe_presented_plane_levels(seq, &plane_levels) {
            eprintln!(
                "[PHOENIX-MULTIPLANE-BLACK-TRANSITION] seq={seq} handle={:?} transition_seq={} due_seq={} level_before={} current_level={:?} ring={:?}; plane went non-black to black {} frames earlier",
                report.handle,
                report.transition_seq,
                report.due_seq,
                report.level_before,
                report.current_level,
                report.ring,
                PRESENT_BLACK_REPORT_DELAY
            );
        }
        Ok(())
    }

    pub fn present_swapchain(
        &mut self,
        swapchain_id: u32,
        sync_interval: u32,
        flags: u32,
    ) -> Result<Option<SwapChainPresentedFrame>, GraphicsError> {
        if sync_interval > 4 {
            return Err(GraphicsError::Unsupported("invalid DXGI sync interval"));
        }
        // Budget-gated prepared release (see `present_display_planes`).
        if self.rdna2_pipelines.prepared_bytes >= PipelineRegistry::BUDGET {
            self.release_abi_pipeline_prepared();
        }
        let sc = self
            .swapchains
            .get(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let buffer_index = sc.current_index as u32;
        let buf_handle = *sc
            .buffers
            .get(sc.current_index)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        // Reject while any in-flight queue submission still owns this buffer.
        if self.queues.values().any(|q| {
            q.in_flight
                .iter()
                .any(|s| s.resources.contains(&buf_handle))
        }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if flags & 0x1 != 0 {
            // DXGI_PRESENT_TEST: verify swapchain + queue state without advancing frames.
            return Ok(None);
        }
        // Frame boundary, as in present_display_planes (larp
        // `queue::release_held_at_present`): a real present (not the
        // TEST probe above) force-applies held ordinary signals after
        // the normal drain attempt, bypassing unmet waits.
        let forced = self.force_drain_pending_signals_at_present();
        if forced > 0 {
            eprintln!(
                "[PresentX] forced {forced} held ordinary fence signal(s) at present; unmet waits bypassed at frame boundary"
            );
        }
        let (width, height, pixels, draw_count, submitted_ns, gpu_completed_ns) = {
            let res = self
                .resources
                .get(&buf_handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.desc.dimension != ResourceDimension::Texture2D
                || res.state != ResourceStates::PRESENT
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let fresh_draw =
                res.rendered_epoch > res.presented_epoch && res.draw_count_since_present > 0;
            if !fresh_draw && !res.explicit_clear_since_present {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let w = res.desc.width as usize;
            let h = res.desc.height as usize;
            let expected_len = w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(4))
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.data.len() != expected_len {
                return Err(GraphicsError::InvalidResourceHandle);
            }
            (
                w,
                h,
                res.data.clone(),
                res.draw_count_since_present,
                res.last_submitted_ns,
                res.last_gpu_completed_ns,
            )
        };
        let next_seq = self.present_sequence.saturating_add(1);
        if let Some(native_presenter) = &self.native_presenter {
            native_presenter(&pixels, width, height, next_seq, Some(buf_handle))?;
        }
        // The digest is evidence, not a present-time input: it is
        // materialized by `presented_frames_snapshot` when a consumer
        // asks for the retained history (default-on there, opt out with
        // `XENORA_PRESENT_SHA256=0`). Hashing here would spend ~13.6 ms
        // of the present thread's time per 4K frame (measured through
        // `CC_SHA256` on an M5) for a value no production path reads.
        // Records are stored with a zero digest until then.
        let digest: [u8; 32] = [0; 32];
        let presented_ns = monotonic_nanos().max(gpu_completed_ns);
        {
            let res = self.resources.get_mut(&buf_handle).unwrap();
            res.explicit_clear_since_present = false;
            res.presented_epoch = res.rendered_epoch;
            res.draw_count_since_present = 0;
        }
        self.present_sequence = next_seq;
        let frame_record = SwapChainPresentedFrame {
            swapchain_id,
            buffer_index,
            width,
            height,
            pixels: pixels.clone(),
            pixel_sha256: digest,
            present_sequence: next_seq,
            draw_count,
            submitted_ns,
            gpu_completed_ns,
            presented_ns,
            backend: self.backend_id,
        };
        if let Ok(mut latest) = self.last_swapchain_presentation.lock() {
            *latest = Some(frame_record.clone());
        }
        if self.presented_frame_history {
            self.retain_presented_frame(frame_record.clone());
        }
        if let Ok(mut pres) = self.last_presentation.lock() {
            pres.width = width;
            pres.height = height;
            pres.pixels = pixels;
            pres.frame_index = next_seq;
            pres.draw_count = draw_count;
            pres.backend = Some(self.backend_id);
        }
        let entry = self.swapchains.get_mut(&swapchain_id).unwrap();
        entry.current_index = (entry.current_index + 1) % entry.buffers.len();
        entry.present_count = entry.present_count.saturating_add(1);
        Ok(Some(frame_record))
    }

    pub fn destroy_swapchain(
        &mut self,
        swapchain_id: u32,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let sc = self
            .swapchains
            .remove(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Ok(sc.buffers)
    }
}

#[cfg(test)]
mod multiplane_present_tests {
    use super::*;

    #[test]
    fn converted_planes_keep_final_alpha_and_validate_clear_lengths() {
        use PresentPixelConversion as C;
        for (format, tail) in [
            (C::Bgra8, &[0, 0, 0, 255][..]),
            (C::Rgb10A2, &[0, 0, 0, 192]),
            (C::Rgba16Float, &[0, 0, 0, 0, 0, 0, 0, 60]),
        ] {
            let mut raw = vec![0; 67 * tail.len()];
            let convert = |bytes: &[u8]| convert_present_plane_pixels(format, bytes, 67, 1);
            assert_eq!(convert(&raw[..raw.len() - 1]), None);
            let mut expected = vec![0; 268];
            assert_eq!(convert(&raw).unwrap(), expected);
            raw[66 * tail.len()..].copy_from_slice(tail);
            expected[267] = 255;
            assert_eq!(convert(&raw).unwrap(), expected);
        }
        assert_eq!(
            convert_present_plane_pixels(C::R8, &[0; 67], 67, 1).unwrap(),
            [0, 0, 0, 255].repeat(67)
        );
    }

    #[test]
    fn compose_sparse_rows_keep_last_sample_after_vertical_scaling() {
        let base = [10, 20, 30, 40].repeat(65 * 5);
        let mut overlay = vec![0; 65 * 3 * 4];
        overlay[65 * 3 * 4 - 4] = 250;
        for premultiplied in [false, true] {
            let mut expected = base.clone();
            if premultiplied {
                expected[65 * 5 * 4 - 4] = 255;
            }
            assert_eq!(
                compose_present_planes_with_alpha_mode(
                    65,
                    5,
                    &base,
                    &[(65, 3, &overlay)],
                    premultiplied,
                )
                .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn rgba_shadow_preserves_clears_and_late_nonzero_channels() {
        let convert = |bytes: &[u8]| {
            convert_present_plane_pixels(PresentPixelConversion::Rgba8, bytes, 43, 1)
        };
        let mut shadow = [0u8; 172];
        assert_eq!(convert(&shadow).unwrap(), shadow);
        for index in [0, 31, 32, 159, 160, 168, 171] {
            shadow[index] = 73;
            assert_eq!(convert(&shadow).unwrap(), shadow);
            shadow[index] = 0;
        }
        assert!(convert(&shadow[..168]).is_none());
    }

    fn presentable_plane(
        g: &mut GraphicsContext,
        device: GraphicsHandle,
        backing: u64,
        width: u64,
        height: u32,
        pixels: &[u8],
        rendered_epoch: u64,
        clear_epoch: u64,
        draws: usize,
    ) -> GraphicsHandle {
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width,
                    height,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, backing).unwrap();
        let resource = g.resources.get_mut(&handle).unwrap();
        assert_eq!(resource.shadow_len as usize, pixels.len());
        // Binding dropped the shadow; re-materialize before poking the
        // produced-plane pixels in, as a draw into the resource would.
        resource.materialize_shadow();
        resource.data.copy_from_slice(pixels);
        resource.rendered_epoch = rendered_epoch;
        resource.phoenix_v36_4_clear_epoch = clear_epoch;
        resource.draw_count_since_present = draws;
        resource.last_submitted_ns = 1;
        resource.last_gpu_completed_ns = 1;
        handle
    }

    fn custom_format_plane(
        g: &mut GraphicsContext,
        device: GraphicsHandle,
        backing: u64,
        width: u64,
        height: u32,
        texture_format: Option<TextureFormat>,
        dxgi_format: u32,
        pixels: &[u8],
    ) -> GraphicsHandle {
        let handle = g
            .create_committed_resource_with_texture_format(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width,
                    height,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: texture_format == Some(TextureFormat::Rgba8Unorm),
                },
                texture_format,
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.resources.get_mut(&handle).unwrap().dxgi_format = dxgi_format;
        g.clxvi_bind_guest_backing(handle, backing).unwrap();
        let resource = g.resources.get_mut(&handle).unwrap();
        assert_eq!(resource.shadow_len as usize, pixels.len());
        // Binding dropped the shadow; re-materialize before poking the
        // produced-plane pixels in, as a draw into the resource would.
        resource.materialize_shadow();
        resource.data.copy_from_slice(pixels);
        resource.rendered_epoch = 1;
        resource.draw_count_since_present = 1;
        resource.last_submitted_ns = 1;
        resource.last_gpu_completed_ns = 1;
        handle
    }

    fn capturing_presenter(
        g: &mut GraphicsContext,
    ) -> Arc<Mutex<Vec<(Vec<u8>, usize, usize, u64)>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        g.set_native_presenter(move |pixels, width, height, sequence| {
            captured
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence));
            Ok(())
        });
        seen
    }

    #[test]
    fn compose_blends_overlays_in_order_straight_by_default() {
        // A transparent overlay leaves the base unchanged in either mode.
        assert_eq!(
            compose_present_planes(1, 1, &[10, 20, 30, 255], &[(1, 1, &[0, 0, 0, 0])]).unwrap(),
            vec![10, 20, 30, 255]
        );
        // An opaque overlay replaces the base in either mode.
        assert_eq!(
            compose_present_planes(1, 1, &[10, 20, 30, 255], &[(1, 1, &[200, 100, 50, 255])])
                .unwrap(),
            vec![200, 100, 50, 255]
        );
        // Straight-alpha half overlay (the default, the Metal reference port's native
        // present): the overlay colour is weighted by its alpha, so
        // r = 50*128/255 + 100*127/255 = 75, g = b = 50, and the alpha
        // channel still blends as a = 128 + 255*127/255 = 255.
        assert_eq!(
            compose_present_planes_with_alpha_mode(
                1,
                1,
                &[100, 100, 100, 255],
                &[(1, 1, &[50, 0, 0, 128])],
                false,
            )
            .unwrap(),
            vec![75, 50, 50, 255]
        );
        // Premultiplied half overlay (`XENORA_PRESENT_PREMULTIPLIED=1`,
        // larp's plane pass): the colour adds over dst * (1 - alpha),
        // so r = 50 + 100*127/255 = 100, g = b = 50.
        assert_eq!(
            compose_present_planes_with_alpha_mode(
                1,
                1,
                &[100, 100, 100, 255],
                &[(1, 1, &[50, 0, 0, 128])],
                true,
            )
            .unwrap(),
            vec![100, 50, 50, 255]
        );
        // A fully transparent overlay's colour contributes nothing
        // under straight alpha, whatever RGB it carries; under
        // premultiplied alpha that RGB would add over the base.
        assert_eq!(
            compose_present_planes_with_alpha_mode(
                1,
                1,
                &[10, 20, 30, 255],
                &[(1, 1, &[200, 100, 50, 0])],
                false,
            )
            .unwrap(),
            vec![10, 20, 30, 255]
        );
        // Zero-alpha scene under a half-alpha UI texel (the Metal reference port's
        // measured present test shape): straight blending weights the
        // UI colour by its alpha and blends the resulting alpha over
        // the scene's zero alpha.
        assert_eq!(
            compose_present_planes_with_alpha_mode(
                1,
                1,
                &[160, 40, 80, 0],
                &[(1, 1, &[32, 180, 64, 128])],
                false,
            )
            .unwrap(),
            vec![96, 110, 72, 128]
        );
        // Order matters: opaque red first, then half-blue over it.
        // Straight: r = 255*127/255 = 127, b = 255*128/255 = 128.
        assert_eq!(
            compose_present_planes_with_alpha_mode(
                1,
                1,
                &[0, 0, 0, 255],
                &[(1, 1, &[255, 0, 0, 255]), (1, 1, &[0, 0, 255, 128])],
                false,
            )
            .unwrap(),
            vec![127, 0, 128, 255]
        );
        // Premultiplied in the same order gives b = 255 instead.
        assert_eq!(
            compose_present_planes_with_alpha_mode(
                1,
                1,
                &[0, 0, 0, 255],
                &[(1, 1, &[255, 0, 0, 255]), (1, 1, &[0, 0, 255, 128])],
                true,
            )
            .unwrap(),
            vec![127, 0, 255, 255]
        );
    }

    #[test]
    fn compose_stretches_overlays_over_the_whole_base() {
        // A 1x1 opaque overlay fills a 2x2 base.
        assert_eq!(
            compose_present_planes(
                2,
                2,
                &[10, 10, 10, 255].repeat(4).as_slice(),
                &[(1, 1, &[200, 200, 200, 255])],
            )
            .unwrap(),
            vec![200, 200, 200, 255].repeat(4)
        );
        // A wider overlay is sampled nearest-neighbour over the base:
        // dst x 0,1 map to src x 0,2 of a 4-wide overlay.
        let overlay: Vec<u8> = [1u8, 2, 3, 4]
            .iter()
            .flat_map(|&v| [v, v, v, 255])
            .collect();
        assert_eq!(
            compose_present_planes(
                2,
                1,
                &[0, 0, 0, 255].repeat(2).as_slice(),
                &[(4, 1, &overlay)]
            )
            .unwrap(),
            vec![1, 1, 1, 255, 3, 3, 3, 255]
        );
    }

    #[test]
    fn compose_cleared_planes_preserve_base_and_nonzero_tail() {
        let base = [7, 8, 9, 17].repeat(65);
        let clear = [0; 260];
        let mut overlay = clear;
        overlay[256] = 11;
        for premultiplied in [false, true] {
            let result = compose_present_planes_with_alpha_mode(
                65,
                1,
                &base,
                &[(65, 1, &clear), (65, 1, &overlay), (65, 1, &clear)],
                premultiplied,
            )
            .unwrap();
            let mut expected = base.clone();
            if premultiplied {
                expected[256] = 18;
            }
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn compose_owned_matches_reference_loop() {
        // The owned-base compose (which the multi-plane present path
        // uses) must stay byte-identical to the blend loop spelled out
        // here. Compare over deterministic pseudo-random buffers at
        // up-, down- and equal-scaled sizes, in both alpha modes, with
        // alpha 0 and 255 texels forced in.
        fn reference(
            base_width: usize,
            base_height: usize,
            base: &[u8],
            overlays: &[(usize, usize, &[u8])],
            premultiplied: bool,
        ) -> Vec<u8> {
            let mut out = base.to_vec();
            for &(overlay_width, overlay_height, source) in overlays {
                for dst_y in 0..base_height {
                    let src_y = dst_y * overlay_height / base_height;
                    for dst_x in 0..base_width {
                        let src_x = dst_x * overlay_width / base_width;
                        let src_index = (src_y * overlay_width + src_x) * 4;
                        let dst_index = (dst_y * base_width + dst_x) * 4;
                        let alpha = u32::from(source[src_index + 3]);
                        let inverse = 255 - alpha;
                        for channel in 0..3 {
                            let source_channel = u32::from(source[src_index + channel]);
                            let weighted = if premultiplied {
                                source_channel
                            } else {
                                (source_channel * alpha + 127) / 255
                            };
                            let blended = weighted
                                + (u32::from(out[dst_index + channel]) * inverse + 127) / 255;
                            out[dst_index + channel] = blended.min(255) as u8;
                        }
                        let blended_alpha =
                            alpha + (u32::from(out[dst_index + 3]) * inverse + 127) / 255;
                        out[dst_index + 3] = blended_alpha.min(255) as u8;
                    }
                }
            }
            out
        }
        fn pseudo_random(len: usize, mut state: u32) -> Vec<u8> {
            (0..len)
                .map(|_| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    (state >> 24) as u8
                })
                .collect()
        }
        for &(base_w, base_h, over_w, over_h) in &[
            (7usize, 5usize, 13usize, 9usize),
            (16, 16, 4, 4),
            (13, 11, 13, 11),
            (64, 48, 128, 96),
        ] {
            let mut base = pseudo_random(base_w * base_h * 4, 0x1234_5678);
            let mut overlay = pseudo_random(over_w * over_h * 4, 0x9abc_def0);
            // Force the shortcut branches onto known texels.
            base[3] = 0;
            overlay[3] = 0;
            overlay[7] = 255;
            overlay[11] = 1;
            overlay[15] = 254;
            let overlays = [(over_w, over_h, overlay.as_slice())];
            for premultiplied in [false, true] {
                assert_eq!(
                    compose_present_planes_with_alpha_mode(
                        base_w,
                        base_h,
                        &base,
                        &overlays,
                        premultiplied,
                    )
                    .unwrap(),
                    reference(base_w, base_h, &base, &overlays, premultiplied),
                    "base={base_w}x{base_h} overlay={over_w}x{over_h} premultiplied={premultiplied}"
                );
            }
        }
        // The owned fallback hands the base buffer back on a compose
        // error instead of cloning it.
        assert_eq!(
            compose_present_planes_or_base_owned(
                1,
                1,
                vec![10, 20, 30, 255],
                &[(2, 2, &[0; 15])],
                false,
                "base_handle=test overlays=1",
            ),
            vec![10, 20, 30, 255]
        );
    }

    #[test]
    fn compose_rejects_mismatched_buffers() {
        assert_eq!(
            compose_present_planes(2, 2, &[0; 15], &[]),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            compose_present_planes(1, 1, &[0; 4], &[(2, 2, &[0; 15])]),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            compose_present_planes(0, 1, &[], &[]),
            Err(GraphicsError::InvalidDescriptor)
        );
    }

    #[test]
    fn plane_alpha_stats_hint_matches_synthetic_alpha_styles() {
        // Straight alpha: bright colour under partial alpha, so RGB
        // exceeds alpha on every sampled texel.
        let straight: Vec<u8> = [200, 100, 50, 128].repeat(4);
        let straight = present_plane_alpha_stats(&straight).unwrap();
        assert_eq!(
            (
                straight.amin,
                straight.amax,
                straight.amean,
                straight.samples
            ),
            (128, 128, 128, 4)
        );
        assert_eq!(straight.premultiplied_hint, "likely-straight");
        let line = format_present_plane_alpha(GraphicsHandle::NULL, &straight);
        assert!(line.starts_with("[PHOENIX-PLANE-ALPHA] handle="), "{line}");
        assert!(line.contains("amin=128 amax=128 amean=128"), "{line}");
        assert!(
            line.contains("premultiplied_hint=likely-straight"),
            "{line}"
        );

        // Premultiplied alpha: colour already weighted by alpha, so
        // every channel is at most alpha.
        let premultiplied: Vec<u8> = [50, 25, 12, 128].repeat(4);
        let premultiplied = present_plane_alpha_stats(&premultiplied).unwrap();
        assert_eq!(
            (premultiplied.amin, premultiplied.amax, premultiplied.amean),
            (128, 128, 128)
        );
        assert_eq!(premultiplied.premultiplied_hint, "likely-premultiplied");

        // Opaque texels carry no hint evidence.
        let opaque: Vec<u8> = [200, 100, 50, 255].repeat(4);
        let opaque = present_plane_alpha_stats(&opaque).unwrap();
        assert_eq!((opaque.amin, opaque.amax, opaque.amean), (255, 255, 255));
        assert_eq!(opaque.premultiplied_hint, "inconclusive");

        // Mixed alphas still report the sampled range and mean.
        let mixed = present_plane_alpha_stats(&[255, 255, 255, 128, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            (mixed.amin, mixed.amax, mixed.amean, mixed.samples),
            (0, 128, 64, 2)
        );
        assert_eq!(present_plane_alpha_stats(&[]), None);
        assert_eq!(present_plane_alpha_stats(&[1, 2, 3]), None);

        // Sampling stays bounded on a large plane.
        let large: Vec<u8> = [10, 10, 10, 128].repeat(5000);
        let large = present_plane_alpha_stats(&large).unwrap();
        assert!(
            large.samples <= PRESENT_PLANE_ALPHA_MAX_SAMPLES,
            "samples={}",
            large.samples
        );

        // The once-per-handle set claims each pair once and evicts FIFO.
        let mut seen = PresentPlaneAlphaSeen::default();
        assert!(seen.claim(7, GraphicsHandle::NULL));
        assert!(!seen.claim(7, GraphicsHandle::NULL));
        assert!(seen.claim(8, GraphicsHandle::NULL));
        for id in 1..=PRESENT_PLANE_ALPHA_SEEN_CAPACITY as u32 {
            assert!(seen.claim(7, GraphicsHandle::from_u64(u64::from(id))));
        }
        // The oldest pair was evicted past capacity, so it claims again.
        assert!(seen.claim(7, GraphicsHandle::NULL));
    }

    #[test]
    fn plane_magenta_stats_separate_sentinel_from_purple_tint() {
        // Exact missing-texture sentinel: dominant and exact alike.
        let sentinel: Vec<u8> = [255, 0, 255, 255].repeat(8);
        let sentinel = present_plane_magenta_stats(&sentinel).unwrap();
        assert_eq!(
            (sentinel.magenta_samples, sentinel.exact_sentinel_samples),
            (8, 8)
        );
        assert_eq!(
            (
                sentinel.mean_magenta_r,
                sentinel.mean_magenta_g,
                sentinel.mean_magenta_b
            ),
            (255, 0, 255)
        );
        assert!(present_plane_is_magenta(&sentinel));
        let line = format_present_plane_magenta(GraphicsHandle::NULL, &sentinel);
        assert!(
            line.starts_with("[PHOENIX-PLANE-MAGENTA] handle="),
            "{line}"
        );
        assert!(line.contains("exact_permille=1000"), "{line}");
        assert!(line.contains("mean_magenta_rgb=(255,0,255)"), "{line}");

        // Purple ambient-sky tint shape (92, 3, 102): dominant, but no
        // exact-sentinel texel — the distinction the line exists for.
        let tint: Vec<u8> = [92, 3, 102, 255].repeat(8);
        let tint = present_plane_magenta_stats(&tint).unwrap();
        assert_eq!((tint.magenta_samples, tint.exact_sentinel_samples), (8, 0));
        assert!(present_plane_is_magenta(&tint));

        // Ordinary green foliage and a lone magenta texel do not trip it.
        let foliage: Vec<u8> = [40, 120, 40, 255].repeat(8);
        let foliage = present_plane_magenta_stats(&foliage).unwrap();
        assert_eq!(foliage.magenta_samples, 0);
        assert!(!present_plane_is_magenta(&foliage));
        let sparse = present_plane_magenta_stats(&[255, 0, 255, 255, 40, 120, 40, 255]).unwrap();
        assert!(!present_plane_is_magenta(&sparse));
        assert_eq!(present_plane_magenta_stats(&[]), None);

        // Entry logging: fires on entering, re-arms on leaving.
        let mut seen = PresentPlaneMagentaSeen::default();
        assert!(seen.observe(7, GraphicsHandle::NULL, true));
        assert!(!seen.observe(7, GraphicsHandle::NULL, true));
        assert!(!seen.observe(7, GraphicsHandle::NULL, false));
        assert!(seen.observe(7, GraphicsHandle::NULL, true));
    }

    #[test]
    fn base_plane_is_the_first_hdr10_plane() {
        let plane = |colour_space| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space,
        };
        assert_eq!(present_base_plane_index(&[]), None);
        assert_eq!(present_base_plane_index(&[plane(0)]), Some(0));
        assert_eq!(present_base_plane_index(&[plane(0), plane(12)]), Some(1));
        assert_eq!(present_base_plane_index(&[plane(12), plane(12)]), Some(0));
        // The HDR10 pick requires a nonempty resource list, mirroring
        // larp's base-plane predicate; otherwise fall back to plane 0.
        let hdr10_no_resources = PresentPlane {
            guest_index: 0,
            token: 0,
            count: 0,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space: HDR10_COLOUR_SPACE,
        };
        let hdr10_null_resources = PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: true,
            resource: GraphicsHandle::NULL,
            colour_space: HDR10_COLOUR_SPACE,
        };
        assert_eq!(
            present_base_plane_index(&[plane(0), hdr10_no_resources, plane(12)]),
            Some(2)
        );
        assert_eq!(
            present_base_plane_index(&[plane(0), hdr10_null_resources]),
            Some(0)
        );
        assert_eq!(present_base_plane_index(&[hdr10_no_resources]), Some(0));
    }

    #[test]
    fn present_plane_override_parses_and_wins_over_hdr10() {
        assert_eq!(parse_present_plane_override(Some("1")), Some(1));
        assert_eq!(parse_present_plane_override(Some(" 2 ")), Some(2));
        assert_eq!(parse_present_plane_override(Some("-1")), None);
        assert_eq!(parse_present_plane_override(Some("scene")), None);
        assert_eq!(parse_present_plane_override(Some("")), None);
        assert_eq!(parse_present_plane_override(None), None);

        let plane = |guest_index, colour_space| PresentPlane {
            guest_index,
            token: 0,
            count: 1,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space,
        };
        let planes = [plane(0, 0), plane(1, HDR10_COLOUR_SPACE), plane(2, 0)];
        // In-range override beats the HDR10 rule in either direction.
        assert_eq!(
            select_present_base_plane(&planes, &[], &[], Some(2)),
            Some(2)
        );
        assert_eq!(
            select_present_base_plane(&planes, &[], &[], Some(0)),
            Some(0)
        );
        // Out-of-range override is ignored: the HDR10 rule applies.
        assert_eq!(
            select_present_base_plane(&planes, &[], &[], Some(3)),
            Some(1)
        );
        assert_eq!(
            select_present_base_plane(&planes, &[], &[], Some(99)),
            Some(1)
        );
        // The override matches the preserved guest index, not the slice
        // position: with guest plane 0 dropped upstream, `Some(0)` must
        // not select the surviving first plane (guest 1); it falls
        // through to the HDR10 rule (guest 2 at slice position 1).
        let dropped0 = [plane(1, 0), plane(2, HDR10_COLOUR_SPACE)];
        assert_eq!(
            select_present_base_plane(&dropped0, &[], &[], Some(0)),
            Some(1)
        );
        assert_eq!(
            select_present_base_plane(&dropped0, &[], &[], Some(2)),
            Some(1)
        );
        assert_eq!(
            select_present_base_plane(&dropped0, &[], &[], Some(1)),
            Some(0)
        );
        assert_eq!(select_present_base_plane(&[], &[], &[], Some(0)), None);
    }

    #[test]
    fn present_base_selection_largest_drawn_only_when_strictly_larger_than_plane0() {
        let plane = |guest_index, colour_space| PresentPlane {
            guest_index,
            token: 0,
            count: 1,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space,
        };
        let sdr_pair = [plane(0, 0), plane(1, 0)];
        let sdr_trio = [plane(0, 0), plane(1, 0), plane(2, 0)];
        // Small (clear/UI) plane 0, larger drawn scene behind it: the
        // largest drawn plane is the base.
        assert_eq!(
            select_present_base_plane(&sdr_trio, &[4, 16, 9], &[false, true, true], None),
            Some(1)
        );
        // Tie among larger drawn planes: the earliest wins.
        assert_eq!(
            select_present_base_plane(&sdr_trio, &[1, 16, 16], &[false, true, true], None),
            Some(1)
        );
        // Equal area never displaces plane 0, even when plane 0 was never
        // drawn and the later plane was (Series S / transparent-base
        // shapes; `present_keeps_never_drawn_first_plane_as_base`).
        assert_eq!(
            select_present_base_plane(&sdr_pair, &[4, 4], &[false, true], None),
            Some(0)
        );
        // Plane 0 already the largest: it stays the base.
        assert_eq!(
            select_present_base_plane(&sdr_pair, &[16, 4], &[true, true], None),
            Some(0)
        );
        // A larger later plane with no drawn evidence does not displace
        // plane 0: drawn evidence fails largest-drawn, and the Series S
        // two-plane shape (guest plane 0 smaller) keeps plane 0 anyway,
        // now regardless of drawn evidence.
        assert_eq!(
            select_present_base_plane(&sdr_pair, &[4, 16], &[false, false], None),
            Some(0)
        );
        // HDR10 still beats a larger drawn SDR plane.
        let hdr_last = [plane(0, 0), plane(1, 0), plane(2, HDR10_COLOUR_SPACE)];
        assert_eq!(
            select_present_base_plane(&hdr_last, &[4, 64, 4], &[true, true, true], None),
            Some(2)
        );
        // No area/drawn evidence (the `present_base_plane_index` path):
        // the largest-drawn step yields nothing and plane 0 is kept.
        assert_eq!(
            select_present_base_plane(&sdr_pair, &[], &[], None),
            Some(0)
        );
    }

    #[test]
    fn parse_reads_every_plane_record() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        // Plane 0 at 0x10000: token, one resource, sRGB colour space.
        memory.write_u64(0x10000, 0xaa).unwrap();
        memory.write_u32(0x10008, 1).unwrap();
        memory.write_u64(0x10010, 0x10100).unwrap();
        memory.write_u32(0x10028, 0).unwrap();
        // Plane 1 at 0x10048: token, two resources, HDR10 colour space.
        memory.write_u64(0x10048, 0xbb).unwrap();
        memory.write_u32(0x10050, 2).unwrap();
        memory.write_u64(0x10058, 0x10108).unwrap();
        memory.write_u32(0x10070, HDR10_COLOUR_SPACE).unwrap();
        memory.write_u64(0x10100, 0x20000).unwrap();
        memory.write_u64(0x10108, 0x21000).unwrap();

        assert_eq!(
            parse_guest_present_planes(&memory, 2, 0x10000).unwrap(),
            vec![
                GuestPresentPlane {
                    guest_index: 0,
                    token: 0xaa,
                    count: 1,
                    resources_null: false,
                    first_resource: 0x20000,
                    colour_space: 0,
                },
                GuestPresentPlane {
                    guest_index: 1,
                    token: 0xbb,
                    count: 2,
                    resources_null: false,
                    first_resource: 0x21000,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ]
        );
        assert!(parse_guest_present_planes(&memory, 0, 0x10000).is_err());
        assert!(parse_guest_present_planes(&memory, 9, 0x10000).is_err());
        assert!(parse_guest_present_planes(&memory, 1, 0x10004).is_err());
        assert!(parse_guest_present_planes(&memory, 1, 0x30000).is_err());
        // An empty plane leaves later records intact.
        memory.write_u32(0x10008, 0).unwrap();
        assert!(
            parse_guest_present_planes(&memory, 1, 0x10000)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            parse_guest_present_planes(&memory, 2, 0x10000).unwrap()[0].first_resource,
            0x21000
        );
    }

    #[test]
    fn same_extent_planes_keep_identity_and_composites_have_none() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let a = presentable_plane(&mut g, device, 0x10000, 2, 2, &[0; 16], 1, 0, 1);
        let b = presentable_plane(&mut g, device, 0x20000, 2, 2, &[255; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        g.set_resource_presenter(move |_, _, _, seq, resource| {
            assert_eq!(resource, [Some(a), Some(b), None][seq as usize - 1]);
            Ok(())
        });
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            resource,
            count: 1,
            resources_null: false,
            colour_space: 0,
        };
        g.present_display_planes(queue, &[plane(a)]).unwrap();
        g.present_display_planes(queue, &[plane(b)]).unwrap();
        g.present_display_planes(queue, &[plane(a), plane(b)])
            .unwrap();
        assert_eq!(g.present_sequence, 3);
    }

    #[test]
    fn present_composes_a_hud_over_a_transparent_base() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        // Plane 0 alone is transparent black (clear-only, never drawn);
        // the HUD plane carries the picture.
        let base = presentable_plane(&mut g, device, 0x10000, 2, 2, &[0; 16], 0, 1, 0);
        let hud_pixels: Vec<u8> = [200, 30, 10, 255].repeat(4);
        let hud = presentable_plane(&mut g, device, 0x20000, 2, 2, &hud_pixels, 1, 0, 2);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: base,
                    colour_space: 0,
                },
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: hud,
                    colour_space: 0,
                },
            ],
        )
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(hud_pixels.clone(), 2, 2, 1)]);
        assert!(g.phoenix_v36_5_native_draw_presented());
        assert_eq!(g.present_sequence, 1);
        assert_eq!(g.resources[&base].presented_epoch, 0);
        assert_eq!(g.resources[&base].draw_count_since_present, 0);
        assert_eq!(g.resources[&hud].presented_epoch, 1);
        assert_eq!(g.resources[&hud].draw_count_since_present, 0);
        let presentation = g.last_presentation.lock().unwrap();
        assert_eq!(presentation.pixels, hud_pixels);
        assert_eq!(presentation.draw_count, 2);
    }

    #[test]
    fn present_honours_the_hdr10_base_plane() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        // Guest order: interface plane first, HDR10 scene second. The
        // scene is the base; the interface is laid over it.
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 1, 0, 1);
        let mut ui_pixels = vec![0, 0, 0, 0].repeat(2);
        ui_pixels.extend([100, 110, 120, 255].repeat(2));
        let ui = presentable_plane(&mut g, device, 0x20000, 2, 2, &ui_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: ui,
                    colour_space: 0,
                },
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: scene,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ],
        )
        .unwrap();

        let mut expected = vec![10, 20, 30, 255].repeat(2);
        expected.extend([100, 110, 120, 255].repeat(2));
        assert_eq!(*seen.lock().unwrap(), vec![(expected, 2, 2, 1)]);
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        assert_eq!(g.resources[&ui].presented_epoch, 1);
        assert_eq!(g.resources[&scene].draw_count_since_present, 0);
        assert_eq!(g.resources[&ui].draw_count_since_present, 0);
    }

    #[test]
    fn present_does_not_promote_ui_when_hdr10_scene_plane_inadmissible() {
        // HDR guest order (larp `queue::base_plane`): interface plane
        // first (sRGB), HDR10 scene second. If the HDR10 scene plane is
        // not admitted here, larp shows nothing; promoting the admitted
        // interface plane would present black with only the UI on it
        // (the ScarlettMac PR #22/#23 failure shape) and would consume
        // its presented epoch as if a real frame had been shown.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let ui = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: ui,
                    colour_space: 0,
                },
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: GraphicsHandle::NULL,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ],
        )
        .unwrap();

        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(g.present_sequence, 0);
        assert_eq!(g.resources[&ui].presented_epoch, 0);
        assert_eq!(g.resources[&ui].draw_count_since_present, 1);
        assert!(!g.phoenix_v36_5_native_draw_presented());
    }

    #[test]
    fn present_still_shows_first_known_plane_in_sdr_when_first_is_unknown() {
        // SDR counterpart (ScarlettMac PR #23, "the first plane with a
        // known resource"): no HDR10 plane is selected, so an unknown
        // first plane does not block the known scene plane behind it.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(GraphicsHandle::NULL), plane(scene)])
            .unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
    }

    #[test]
    fn present_keeps_never_drawn_first_plane_as_base() {
        // Series S shape from ScarlettMac PRs #22/#23: plane 0 is the
        // scene, plane 1 is the UI over black. If plane 0 is dropped for
        // having no rendered/clear epoch on this path (or for a state
        // word left by a copy), plane 1 becomes the base and the frame
        // is black with only the UI on it. Present plane 0 as-is.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 0, 0, 0);
        g.resources.get_mut(&scene).unwrap().state = ResourceStates::COPY_SOURCE;
        let ui = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene), plane(ui)])
            .unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.resources[&scene].presented_epoch, 0);
        assert_eq!(g.resources[&ui].presented_epoch, 1);
    }

    #[test]
    fn present_uses_largest_drawn_plane_as_base_when_clear_plane_first() {
        // Series X largest-area shape / failure shape: a small clear-only
        // plane first, the larger drawn scene second. Presenting plane 0
        // as base would show a 1x1 black frame while the scene varies in
        // the second plane; the largest drawn plane is the base instead.
        // Three planes are used so the Series S two-plane default
        // (exactly two admitted planes) does not apply here; the
        // two-plane shape is covered by
        // `present_series_s_two_plane_uses_bottom_first_premultiplied`.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let clear = presentable_plane(&mut g, device, 0x10000, 1, 1, &[0, 0, 0, 0], 0, 1, 0);
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(8);
        let scene = presentable_plane(&mut g, device, 0x20000, 4, 2, &scene_pixels, 1, 0, 1);
        let tail = presentable_plane(&mut g, device, 0x30000, 1, 1, &[0, 0, 0, 0], 0, 0, 0);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(clear), plane(scene), plane(tail)])
            .unwrap();

        // The transparent clear plane overlays the scene base unchanged.
        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 4, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        assert_eq!(g.resources[&clear].presented_epoch, 0);
    }

    #[test]
    fn present_series_s_two_plane_uses_bottom_first_premultiplied() {
        // Series S shape: guest plane 0 is the smaller scene plane
        // (black in menus), guest plane 1 is the larger UI plane.
        // Default is now bottom-first (plane 0 base, output at plane 0
        // size) with premultiplied overlays, instead of promoting the
        // larger UI plane to base under straight alpha. The UI texel
        // [50,0,0,128] over opaque black gives r=50 premultiplied,
        // where straight alpha would give r=25.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let base_pixels: Vec<u8> = [0, 0, 0, 255].repeat(4);
        let base = presentable_plane(&mut g, device, 0x10000, 2, 2, &base_pixels, 1, 0, 1);
        let ui_pixels: Vec<u8> = [50, 0, 0, 128].repeat(8);
        let ui = presentable_plane(&mut g, device, 0x20000, 4, 2, &ui_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |guest_index, resource| PresentPlane {
            guest_index,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(0, base), plane(1, ui)])
            .unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![(vec![50, 0, 0, 255].repeat(4), 2, 2, 1)]
        );
        assert_eq!(g.present_sequence, 1);
        assert_eq!(g.resources[&base].presented_epoch, 1);
        assert_eq!(g.resources[&ui].presented_epoch, 1);
    }

    #[test]
    fn compose_fallback_presents_base_alone_on_compose_error() {
        // A mismatched overlay fails composition; the fallback returns
        // the base bytes unchanged instead of propagating the error and
        // dropping the whole present.
        let base = [10, 20, 30, 255];
        assert_eq!(
            compose_present_planes_or_base(
                1,
                1,
                &base,
                &[(2, 2, &[0; 15])],
                false,
                "base_handle=test overlays=1",
            ),
            base.to_vec()
        );
        // Successful composition passes through unchanged.
        assert_eq!(
            compose_present_planes_or_base(
                1,
                1,
                &base,
                &[(1, 1, &[200, 100, 50, 255])],
                false,
                "base_handle=test overlays=1",
            ),
            vec![200, 100, 50, 255]
        );
    }

    #[test]
    fn present_keeps_first_plane_when_larger_later_plane_never_drawn() {
        // Drawn gate: a larger later plane with no rendered epoch and no
        // draws is not largest-drawn evidence, so plane 0 stays the base
        // exactly as when the areas are equal.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 0, 0, 0);
        let later = presentable_plane(&mut g, device, 0x20000, 4, 4, &vec![0; 64], 0, 0, 0);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene), plane(later)])
            .unwrap();

        // The transparent later plane overlays the plane-0 base unchanged.
        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
    }

    #[test]
    fn present_hdr10_base_beats_larger_drawn_sdr_plane() {
        // Rule order: HDR10-with-resource outranks largest-drawn, so a
        // larger drawn SDR plane does not displace a smaller HDR10 scene.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let large = presentable_plane(&mut g, device, 0x10000, 4, 2, &vec![0; 32], 1, 0, 1);
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x20000, 2, 2, &scene_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: large,
                    colour_space: 0,
                },
                PresentPlane {
                    guest_index: 0,
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: scene,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ],
        )
        .unwrap();

        // The transparent large plane overlays the HDR10 base unchanged.
        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.resources[&scene].presented_epoch, 1);
    }

    #[test]
    fn present_skips_unusable_planes_and_defers_while_queue_work_pending() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let base = presentable_plane(&mut g, device, 0x10000, 2, 2, &[9; 16], 1, 0, 1);
        let unrendered = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 0, 0, 0);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[]).unwrap();
        // An unknown handle is skipped; a never-drawn guest-backed plane
        // is presented as-is rather than dropped (dropping it here would
        // re-index later planes into the base slot).
        g.present_display_planes(queue, &[plane(GraphicsHandle::NULL)])
            .unwrap();
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(g.present_sequence, 0);
        g.present_display_planes(queue, &[plane(GraphicsHandle::NULL), plane(unrendered)])
            .unwrap();
        assert_eq!(seen.lock().unwrap()[0].0, vec![0; 16]);
        assert_eq!(g.present_sequence, 1);
        assert!(!g.phoenix_v36_5_native_draw_presented());
        g.present_display_planes(queue, &[plane(unrendered), plane(base), plane(base)])
            .unwrap();
        // Straight-alpha default: the duplicate `base` plane is dropped,
        // and the surviving overlay's [9, 9, 9, 9] texels weight its
        // colour by alpha 9/255 over the transparent-black base, so
        // only the alpha channel survives at 9.
        assert_eq!(seen.lock().unwrap()[1].0, vec![0, 0, 0, 9].repeat(4));
        let q = g.queues.get_mut(&queue).unwrap();
        q.phoenix_v33_failed = true;
        q.phoenix_v36_jobs.push_back(PhoenixV36Job::Wait {
            fence: GraphicsHandle::NULL,
            value: 1,
        });
        // Work pending on the queue defers the present: nothing is
        // shown, no epoch advances, and the snapshot is kept for the
        // next present once the queued work has run (the native reference port holds
        // PresentX behind held queue work the same way). The failed
        // flag alone, with the job queue drained, does not defer.
        g.present_display_planes(queue, &[plane(base)]).unwrap();
        assert_eq!(g.present_sequence, 2);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(g.phoenix_v36_pending(queue));
        g.queues.get_mut(&queue).unwrap().phoenix_v36_jobs.clear();
        g.present_display_planes(queue, &[plane(base)]).unwrap();
        assert_eq!(g.present_sequence, 3);
        assert_eq!(seen.lock().unwrap()[2].0, vec![9; 16]);
        assert!(!g.phoenix_v36_pending(queue));
    }

    #[test]
    fn present_pumps_publish_changes_and_restore_cells_on_failure() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let fence = g.create_fence(d, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let cells = [(fence, 0x10000)];
        g.queues
            .get_mut(&q)
            .unwrap()
            .phoenix_v33_jobs
            .push_back(PhoenixV33Job::Signal { fence, value: 2 });
        g.queues
            .get_mut(&q)
            .unwrap()
            .phoenix_v36_jobs
            .push_back(PhoenixV36Job::Signal { fence, value: 3 });
        assert_eq!(g.pump_present_fences(&mut m, &cells), vec![0x10000]);
        assert_eq!(m.read_u64(0x10000).unwrap(), 3);
        assert!(g.pump_present_fences(&mut m, &cells).is_empty());
        m.write_u64(0x10000, 1).unwrap();
        g.queues
            .get_mut(&q)
            .unwrap()
            .phoenix_v36_jobs
            .push_back(PhoenixV36Job::Wait {
                fence: GraphicsHandle::NULL,
                value: 4,
            });
        assert!(g.pump_present_fences(&mut m, &cells).is_empty());
        assert_eq!(m.read_u64(0x10000).unwrap(), 1);
        assert!(!g.queues[&q].phoenix_v36_failed);
    }

    #[test]
    fn present_does_not_force_held_ordinary_signals_behind_unmet_wait() {
        // MetalWatch trap-baremetal-valuewait-stall (#1085): a present must
        // not invent producer completion. An ordinary signal held behind an
        // unmet wait stays held across the present and releases only when
        // the wait's producer genuinely signals.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);

        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[PresentPlane {
                guest_index: 0,
                token: 0,
                count: 1,
                resources_null: false,
                resource: scene,
                colour_space: 0,
            }],
        )
        .unwrap();

        // Not forced by the present: the held signal survives the frame.
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        assert_eq!(g.fence_completed_value(gate).unwrap(), 0);
        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
        // Genuine producer signal releases the held signal via normal drain
        // (restore the CPU backend the fences were created under first).
        g.backend_id = GraphicsBackendId::SoftwareReference;
        g.fence_signal(gate, 3).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        g.destroy_fence(out).unwrap();
    }

    #[test]
    fn present_epoch_state_classifies_stale_repeat_snapshots() {
        // Fresh draw since last present: rendered advanced past presented.
        assert_eq!(present_epoch_state(6, 5, false), "fresh");
        assert!(!present_snapshot_is_stale(6, 5, false));
        // Bound from a different frame: presented epoch already reached
        // (or passed) the rendered epoch — no draw into this handle
        // since its last present.
        assert_eq!(present_epoch_state(5, 5, false), "stale-repeat");
        assert!(present_snapshot_is_stale(5, 5, false));
        assert_eq!(present_epoch_state(2, 5, false), "stale-repeat");
        assert!(present_snapshot_is_stale(2, 5, false));
        // Never drawn on this path: distinct from a repeat, and not stale.
        assert_eq!(present_epoch_state(0, 0, false), "never-drawn");
        assert!(!present_snapshot_is_stale(0, 0, false));
        // Present-resolved bytes come from the stamped source draw, not
        // this handle's epoch, so an equal epoch is not stale.
        assert_eq!(present_epoch_state(5, 5, true), "resolved");
        assert!(!present_snapshot_is_stale(5, 5, true));
    }

    #[test]
    fn present_plane_hash_distinguishes_content() {
        let black = present_plane_content_hash(&[0; 16]);
        // First pixel transparent black, the rest opaque black: content
        // differs from all-zero and pixels vary. (Four identical opaque
        // pixels would not be "varied" under this helper's definition.)
        let other =
            present_plane_content_hash(&[0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!(black, present_plane_content_hash(&[0; 16]));
        assert_ne!(black.0, other.0);
        assert!(!black.1);
        assert!(other.1);
        assert_eq!(present_plane_content_hash(&[]), (0xcbf29ce484222325, false));
    }

    #[test]
    fn present_plane_stats_count_nonblack_rgb_texels() {
        // Hand-derived: [0,0,0,255] is opaque black (not counted),
        // [30,0,46,255] has nonzero RGB (counted), [0,0,0,0] is
        // transparent black (not counted).
        let pixels = [0, 0, 0, 255, 30, 0, 46, 255, 0, 0, 0, 0];
        let (hash, varied, nonblack) = present_plane_content_stats(&pixels);
        assert_eq!((hash, varied), present_plane_content_hash(&pixels));
        assert!(varied);
        assert_eq!(nonblack, 1);
        // Uniform opaque black: hash equals the hash helper's, nothing
        // varies, and no texel counts as non-black — the shape a
        // varied=true hash alone cannot distinguish from a painted frame.
        let black = [0, 0, 0, 255, 0, 0, 0, 255];
        let (_, varied, nonblack) = present_plane_content_stats(&black);
        assert!(!varied);
        assert_eq!(nonblack, 0);
        assert_eq!(
            present_plane_content_stats(&[]),
            (0xcbf29ce484222325, false, 0)
        );
    }

    #[test]
    fn present_stale_epoch_snapshot_does_not_regress_presented_epoch() {
        // A plane whose snapshot rendered epoch is behind the epoch it
        // already presented (stale-repeat) is still presented as-is —
        // epoch state is evidence, not an admission gate — but committing
        // it must not regress presented_epoch to the older snapshot epoch.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &[30; 16], 2, 0, 0);
        g.resources.get_mut(&scene).unwrap().presented_epoch = 5;
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene)]).unwrap();
        // Presented as-is (no silent drop, no plane promotion) ...
        assert_eq!(*seen.lock().unwrap(), vec![(vec![30u8; 16], 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
        // ... but the presented epoch stays at 5, never regresses to 2.
        assert_eq!(g.resources[&scene].presented_epoch, 5);
        assert_eq!(g.resources[&scene].draw_count_since_present, 0);
        assert!(!g.phoenix_v36_5_native_draw_presented());
    }

    #[test]
    fn present_repeat_of_same_epoch_keeps_presented_epoch() {
        // First present consumes epoch 1; a second PresentX naming the
        // same handle with no intervening draw re-presents that epoch
        // (classified stale-repeat for the sampled logs) and the
        // presented epoch remains 1 rather than churning.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &[7; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene)]).unwrap();
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        g.present_display_planes(queue, &[plane(scene)]).unwrap();
        assert_eq!(g.present_sequence, 2);
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    static PRESENT_RESOLVE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn present_resolve_setup() -> (
        GraphicsContext,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        g.set_phoenix_v16_msaa_factory(|_, alias| {
            Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
        });
        let mut clear = [0u8; 20];
        clear[..4].copy_from_slice(&28u32.to_le_bytes());
        let src = g
            .create_phoenix_v16_msaa(
                device,
                PhoenixV16MsaaDesc {
                    base: 0x300000,
                    bytes: 4096,
                    width: 2,
                    height: 2,
                    samples: 1,
                    mip_levels: 1,
                    depth: false,
                    clear,
                },
            )
            .unwrap();
        // Clear-only display plane: never drawn, cleared once.
        let dst = presentable_plane(&mut g, device, 0x10000, 2, 2, &[0; 16], 0, 1, 0);
        g.set_phoenix_v369_alpha_read(|_| Ok(vec![77u8; 16]));
        g.backend_id = GraphicsBackendId::MetalNative;
        (g, queue, dst, src)
    }

    #[test]
    fn present_resolve_binds_only_the_stamped_current_source() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        // Matching stamp: the source bytes replace the clear-only plane.
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(vec![77u8; 16], 2, 2, 1)]);
        assert!(g.phoenix_v36_8_present_source.is_none());
        assert!(g.phoenix_v36_5_native_draw_presented());

        // Stale stamp: stored seq no longer matches the entry's draw seq,
        // so the plane presents as-is and the association is consumed.
        // (Reset the plane bytes the successful resolve copied in, as the
        // guest's next clear would.)
        g.resources
            .get_mut(&dst)
            .unwrap()
            .data
            .copy_from_slice(&[0; 16]);
        g.phoenix_v36_8_present_source = Some((src, 999));
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(seen.lock().unwrap()[1].0, vec![0u8; 16]);

        // Superseded stamp: entry seq matches the stored seq but a later
        // stamped draw exists, so the source is no longer the latest draw.
        g.phoenix_v36_8_draw_seq = 9;
        g.phoenix_v36_8_present_source = Some((src, 5));
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(seen.lock().unwrap()[2].0, vec![0u8; 16]);
        assert!(g.phoenix_v36_8_present_source.is_none());
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
    }

    #[test]
    fn present_resolve_multiplane_rejects_non_clear_only_base() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let device = g.resources[&dst].device;
        let hud = presentable_plane(&mut g, device, 0x20000, 2, 2, &[200u8; 16], 1, 0, 1);
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        // A multi-plane present resolves through its selected base plane;
        // here base selection picks the drawn HUD plane (fresh equal area
        // over the demoted clear-only plane 0), which is not clear-only,
        // so the usual validation rejects and consumes the stamp exactly
        // once instead of binding a later present.
        g.present_display_planes(queue, &[plane(dst), plane(hud)])
            .unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
        assert!(g.phoenix_v36_8_present_source.is_none());
        assert_eq!(*seen.lock().unwrap(), vec![(vec![200u8; 16], 2, 2, 1)]);
    }

    #[test]
    fn present_resolve_applies_to_base_plane_of_multiplane_present() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let device = g.resources[&dst].device;
        // Transparent HUD overlay: composition leaves the base unchanged
        // in either alpha mode, so the presented bytes prove the resolve.
        let hud = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 1, 0, 1);
        let seen = capturing_presenter(&mut g);
        let plane = |guest_index, resource| PresentPlane {
            guest_index,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        // Keep the clear-only dst (draws=0, clear_epoch=1 from the setup)
        // as plane 0 base: a rendered epoch ahead of its presented epoch
        // means it is not demotable, and the equal-area drawn HUD cannot
        // displace it under the largest-drawn or fresh-equal-area rules
        // (see `select_present_base_plane_with_rule`).
        g.resources.get_mut(&dst).unwrap().rendered_epoch = 1;
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        g.present_display_planes(queue, &[plane(0, dst), plane(1, hud)])
            .unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };

        // The stamped source bytes resolve the base plane before the HUD
        // composes over it, and the association is consumed exactly once.
        assert_eq!(*seen.lock().unwrap(), vec![(vec![77u8; 16], 2, 2, 1)]);
        assert_eq!(g.resources[&dst].data, vec![77u8; 16]);
        assert!(g.phoenix_v36_8_present_source.is_none());
    }

    #[test]
    fn present_resolve_texture_bypass_skips_readback_and_shadow() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let seen: Arc<Mutex<Vec<(Vec<u8>, usize, usize, u64, Option<GraphicsHandle>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_presenter = Arc::clone(&seen);
        g.set_resource_presenter(move |pixels, width, height, sequence, handle| {
            seen_presenter
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence, handle));
            Ok(())
        });
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        // Hook scoped to this context and this dst/src pair; the
        // process-wide slot is cleared below before the env lock
        // releases, so no other present can observe it.
        let calls = Arc::new(Mutex::new(0usize));
        let calls_hook = Arc::clone(&calls);
        let expected_context = g.identity;
        g.set_present_resolve_texture_hook(
            move |_token, hook_dst, hook_src, width, height, context| {
                *calls_hook.lock().unwrap() += 1;
                if context == expected_context
                    && hook_dst == dst
                    && hook_src == src
                    && (width, height) == (2, 2)
                {
                    Ok(())
                } else {
                    Err(GraphicsError::InvalidDescriptor)
                }
            },
        );
        // Sequence 21 is past the sampled window (first eight and
        // every 120th always present pixels).
        g.present_sequence = 20;
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(Vec::new(), 2, 2, 21, Some(dst))]
        );
        // No shadow fill on the texture route.
        assert_eq!(g.resources[&dst].data, vec![0u8; 16]);
        assert!(g.phoenix_v36_8_present_source.is_none());
        assert!(g.phoenix_v36_5_native_draw_presented());
        let pres = g.last_presentation.lock().unwrap().clone();
        assert_eq!((pres.width, pres.height, pres.frame_index), (2, 2, 21));
        assert!(pres.pixels.is_empty());

        // With the hook cleared, the same stamped association takes
        // the pixel readback route again, byte for byte, shadow fill
        // included.
        *PRESENT_RESOLVE_TEXTURE_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;
        g.phoenix_v36_8_present_source = Some((src, 5));
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(
            seen.lock().unwrap()[1],
            (vec![77u8; 16], 2, 2, 22, Some(dst))
        );
        assert_eq!(g.resources[&dst].data, vec![77u8; 16]);
    }

    #[test]
    fn present_resolve_readback_survives_texture_hook_refusal() {
        // The texture route is predicted at admission (so the snapshot's
        // pixels are deferred and empty) but the hook refuses, as the live
        // run's busy ring does. The CPU readback then returns the full
        // plane; it must be applied, not rejected against the deferred
        // empty buffer, or the cleared plane is presented (a black frame).
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let seen: Arc<Mutex<Vec<(Vec<u8>, usize, usize, u64, Option<GraphicsHandle>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_presenter = Arc::clone(&seen);
        g.set_resource_presenter(move |pixels, width, height, sequence, handle| {
            seen_presenter
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence, handle));
            Ok(())
        });
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        // Ring slot busy: the route is predicted but the hook refuses.
        g.set_present_resolve_texture_hook(|_, _, _, _, _, _| {
            Err(GraphicsError::InvalidDescriptor)
        });
        // Sequence 21 is past the sampled window (first eight and every
        // 120th always present pixels).
        g.present_sequence = 20;
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
        *PRESENT_RESOLVE_TEXTURE_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;

        // The 2x2 RGBA8 plane is 16 bytes: the readback must reach the
        // presenter and fill the shadow, despite the deferred snapshot.
        assert_eq!(seen.lock().unwrap()[0].0, vec![77u8; 16]);
        assert_eq!(g.resources[&dst].data, vec![77u8; 16]);
    }

    #[test]
    fn present_query_certain_texture_skips_snapshot_clone() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, _src) = present_resolve_setup();
        // Make dst an ordinarily drawn plane (same-handle retained
        // draw shape): rendered once, one draw since present.
        let resource = g.resources.get_mut(&dst).unwrap();
        resource.rendered_epoch = 1;
        resource.phoenix_v36_4_clear_epoch = 0;
        resource.draw_count_since_present = 1;
        resource.data.copy_from_slice(&[9u8; 16]);
        let seen: Arc<Mutex<Vec<(Vec<u8>, usize, usize, u64, Option<GraphicsHandle>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_presenter = Arc::clone(&seen);
        g.set_resource_presenter(move |pixels, width, height, sequence, handle| {
            seen_presenter
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence, handle));
            Ok(())
        });
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        let expected_context = g.identity;
        g.set_present_texture_query_hook(move |handle, width, height, context| {
            context == expected_context && handle == dst && (width, height) == (2, 2)
        });
        // Sequence 21: non-sampled, so the query-certain deferral applies.
        g.present_sequence = 20;
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(Vec::new(), 2, 2, 21, Some(dst))]
        );
        // Shadow untouched (no snapshot clone, no fill).
        assert_eq!(g.resources[&dst].data, vec![9u8; 16]);

        // Query cleared: the next present materializes through the
        // ordinary shadow conversion again.
        *PRESENT_TEXTURE_QUERY_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;
        g.resources.get_mut(&dst).unwrap().draw_count_since_present = 1;
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(
            seen.lock().unwrap()[1],
            (vec![9u8; 16], 2, 2, 22, Some(dst))
        );
    }

    #[test]
    fn present_texture_bypass_sequence_excludes_sampled_frames() {
        for seq in [1u64, 8, 120, 240] {
            assert!(!present_texture_bypass_sequence(seq), "seq {seq}");
        }
        for seq in [9u64, 21, 119, 121] {
            assert!(present_texture_bypass_sequence(seq), "seq {seq}");
        }
    }

    #[test]
    fn present_resolve_clear_only_gate_truth_table() {
        // (clear, render, draws, cleared_since_last, uniform) -> eligible
        let cases: [((u64, u64, usize, bool, bool), bool); 8] = [
            ((1, 0, 0, false, false), true),   // original: no draws
            ((2, 1, 3, false, false), true),   // original: cleared after render
            ((41, 87, 3, true, true), true),   // splash shape: credited draws, lagging clear epoch
            ((41, 87, 3, true, false), false), // shadow holds drawn content
            ((41, 87, 3, false, true), false), // no clear since last present
            ((0, 0, 0, true, true), false),    // never cleared
            ((41, 87, 0, false, false), true), // draws clause needs nothing else
            ((0, 9, 2, true, true), false),    // uniform shadow without a clear proves nothing
        ];
        for ((clear, render, draws, since, uniform), expected) in cases {
            assert_eq!(
                present_resolve_clear_only_gate(clear, render, draws, since, uniform),
                expected,
                "clear={clear} render={render} draws={draws} since={since} uniform={uniform}"
            );
        }
    }

    #[test]
    fn present_plane_shadow_is_uniform_samples() {
        assert!(!present_plane_shadow_is_uniform(&[]));
        assert!(present_plane_shadow_is_uniform(&[9, 8, 7, 6]));
        assert!(present_plane_shadow_is_uniform(&[0; 16]));
        assert!(present_plane_shadow_is_uniform(&[
            0, 0, 0, 255, 0, 0, 0, 255
        ]));
        assert!(!present_plane_shadow_is_uniform(&[
            0, 0, 0, 255, 1, 0, 0, 255
        ]));
        // A varied texel the strided walk reaches in a 5000-texel plane
        // (step 2: even indices sampled) still breaks uniformity.
        let mut big = vec![3u8; 5000 * 4];
        big[4998 * 4] = 4;
        assert!(!present_plane_shadow_is_uniform(&big));
    }

    #[test]
    fn present_clear_epoch_tracker_advances_only_after_record() {
        let mut tracker = PresentClearEpochTracker::default();
        let handle = GraphicsHandle {
            id: 977_001,
            generation: 1,
        };
        assert!(tracker.advanced_since_last_present(7, handle, 41));
        assert!(!tracker.advanced_since_last_present(7, handle, 0));
        tracker.record(7, handle, 41);
        assert!(!tracker.advanced_since_last_present(7, handle, 41));
        assert!(tracker.advanced_since_last_present(7, handle, 42));
        // A different context word tracks independently.
        assert!(tracker.advanced_since_last_present(8, handle, 41));
    }

    /// Splash steady state from the live log: the display plane is
    /// credited 3 draws and its render epoch (87) runs permanently
    /// ahead of its clear epoch (41), yet its shadow still holds only
    /// the scoped clear. The resolve must apply; a second present
    /// with no intervening clear must reject again.
    #[test]
    fn present_resolve_applies_when_draws_credited_but_shadow_only_clear() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        *PRESENT_RESOLVE_TEXTURE_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;
        *PRESENT_TEXTURE_QUERY_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;
        let (mut g, queue, dst, src) = present_resolve_setup();
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        let splash_dst = g.resources.get_mut(&dst).unwrap();
        splash_dst.rendered_epoch = 87;
        splash_dst.phoenix_v36_4_clear_epoch = 41;
        splash_dst.draw_count_since_present = 3;
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(vec![77u8; 16], 2, 2, 1)]);
        assert!(g.phoenix_v36_8_present_source.is_none());

        // No clear since that present: restore the as-cleared shadow
        // and credited draws, restamp, and the gate rejects again.
        let dst_res = g.resources.get_mut(&dst).unwrap();
        dst_res.data.copy_from_slice(&[0; 16]);
        dst_res.draw_count_since_present = 3;
        g.phoenix_v36_8_present_source = Some((src, 5));
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
        assert_eq!(seen.lock().unwrap()[1].0, vec![0u8; 16]);
        assert!(g.phoenix_v36_8_present_source.is_none());
    }

    /// Same credited-draws shape, but the shadow holds varied drawn
    /// pixels: the plane was genuinely drawn into, so the stamped
    /// source must not overwrite it.
    #[test]
    fn present_resolve_rejects_drawn_shadow_despite_credited_draws() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        *PRESENT_RESOLVE_TEXTURE_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;
        *PRESENT_TEXTURE_QUERY_HOOK
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = None;
        let (mut g, queue, dst, src) = present_resolve_setup();
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        let varied: [u8; 16] = [
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let splash_dst = g.resources.get_mut(&dst).unwrap();
        splash_dst.data.copy_from_slice(&varied);
        splash_dst.rendered_epoch = 87;
        splash_dst.phoenix_v36_4_clear_epoch = 41;
        splash_dst.draw_count_since_present = 3;
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
        assert_eq!(*seen.lock().unwrap(), vec![(varied.to_vec(), 2, 2, 1)]);
        assert!(g.phoenix_v36_8_present_source.is_none());
    }

    #[test]
    fn parse_sniffs_stride_64_when_72_byte_parse_undercounts() {
        // Two records spaced 64 bytes (not 72), sharing one frame token.
        // The 72-byte parse reads record 1 in the filler and undercounts;
        // the sniff must recover both planes with colour_space unknown/0.
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_u64(0x10000, 7).unwrap();
        memory.write_u32(0x10008, 1).unwrap();
        memory.write_u64(0x10010, 0x10100).unwrap();
        memory.write_u64(0x10040, 7).unwrap();
        memory.write_u32(0x10048, 1).unwrap();
        memory.write_u64(0x10050, 0x10108).unwrap();
        memory.write_u64(0x10100, 0x20000).unwrap();
        memory.write_u64(0x10108, 0x21000).unwrap();

        assert_eq!(
            parse_guest_present_planes(&memory, 2, 0x10000).unwrap(),
            vec![
                GuestPresentPlane {
                    guest_index: 0,
                    token: 7,
                    count: 1,
                    resources_null: false,
                    first_resource: 0x20000,
                    colour_space: 0,
                },
                GuestPresentPlane {
                    guest_index: 1,
                    token: 7,
                    count: 1,
                    resources_null: false,
                    first_resource: 0x21000,
                    colour_space: 0,
                },
            ]
        );
    }

    #[test]
    fn zero_prefix_preserves_mixed_frame_statistics() {
        for index in [255, 256, 259, 511, 512, 515, 516] {
            let mut bytes = [0u8; 517];
            bytes[index] = 127;
            let hash = bytes[..516].iter().fold(0xcbf29ce484222325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
            let nonblack = usize::from(index < 516 && index % 4 != 3);
            assert_eq!(
                present_plane_content_stats(&bytes),
                (hash, index < 516, nonblack)
            );
        }
    }

    #[test]
    fn zero_frame_hash_matches_bytewise_fnv_and_checks_boundaries() {
        for len in [0, 1, 4, 255, 256, 257, 511, 512, 1025] {
            let mut bytes = vec![0u8; len];
            let expected = bytes.iter().fold(0xcbf29ce484222325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
            assert_eq!(super::zero_frame_hash(&bytes), Some(expected));
            for index in 0..len {
                bytes[index] = 1;
                assert_eq!(super::zero_frame_hash(&bytes), None);
                bytes[index] = 0;
            }
        }
        assert_eq!(
            present_plane_content_stats(&[0, 0, 0, 0, 1]),
            present_plane_content_stats(&[0; 4])
        );
    }

    #[test]
    fn present_pixel_conversion_determination() {
        use PresentPixelConversion as C;
        let t = TextureFormat::Rgba8Unorm;
        assert_eq!(present_pixel_conversion(Some(t), 28), Ok(C::Rgba8));
        assert_eq!(present_pixel_conversion(Some(t), 29), Ok(C::Rgba8));
        // Swapchain BGRA stamp over the RGBA8 texture metadata.
        assert_eq!(present_pixel_conversion(Some(t), 87), Ok(C::Bgra8));
        assert_eq!(present_pixel_conversion(Some(t), 91), Ok(C::Bgra8));
        assert_eq!(
            present_pixel_conversion(Some(TextureFormat::Rgba8UnormSrgb), 29),
            Ok(C::Rgba8)
        );
        assert_eq!(
            present_pixel_conversion(Some(TextureFormat::Rgb10A2Unorm), 24),
            Ok(C::Rgb10A2)
        );
        assert_eq!(
            present_pixel_conversion(Some(TextureFormat::Rgb10A2Uint), 25),
            Ok(C::Rgb10A2)
        );
        assert_eq!(
            present_pixel_conversion(Some(TextureFormat::Rgba16Float), 10),
            Ok(C::Rgba16Float)
        );
        assert_eq!(present_pixel_conversion(None, 87), Ok(C::Bgra8));
        assert_eq!(present_pixel_conversion(None, 24), Ok(C::Rgb10A2));
        assert_eq!(present_pixel_conversion(None, 10), Ok(C::Rgba16Float));
        // No codebase mapping exists for 90, and non-float 16-bit formats
        // (11..=14) are not half floats: both reject rather than guess.
        assert!(present_pixel_conversion(None, 90).is_err());
        assert!(present_pixel_conversion(None, 0).is_err());
        assert!(present_pixel_conversion(Some(TextureFormat::Bc1Unorm), 71).is_err());
        // BC3/BC7 refuse by name, not by the generic wildcard message.
        for (format, dxgi) in [(TextureFormat::Bc3Unorm, 77), (TextureFormat::Bc7Unorm, 98)] {
            let reason = present_pixel_conversion(Some(format), dxgi).unwrap_err();
            assert!(reason.contains("not a presentable plane"), "{reason}");
            assert_eq!(present_pixel_conversion(None, dxgi).unwrap_err(), reason);
        }
        assert!(present_pixel_conversion(Some(TextureFormat::Rgba16Unorm), 11).is_err());
        assert!(present_pixel_conversion(Some(t), 10).is_err());
    }

    #[test]
    fn owned_bgra_conversion_preserves_storage_and_alpha() {
        let raw = vec![30, 20, 10, 0, 60, 50, 40, 77, 90, 80, 70, 255];
        let ptr = raw.as_ptr();
        let result =
            convert_present_plane_pixels_owned(PresentPixelConversion::Bgra8, raw, 3, 1).unwrap();
        assert_eq!(ptr, result.as_ptr());
        assert_eq!(result, [10, 20, 30, 0, 40, 50, 60, 77, 70, 80, 90, 255]);
    }

    #[test]
    fn present_pixel_conversions_decode_native_bytes() {
        use PresentPixelConversion as C;
        // BGRA -> RGBA8 swizzle.
        assert_eq!(
            convert_present_plane_pixels(C::Bgra8, &[30, 20, 10, 255, 1, 2, 3, 4], 2, 1).unwrap(),
            vec![10, 20, 30, 255, 3, 2, 1, 4]
        );
        // R10G10B10A2: full red, full green, alpha 3 -> 255.
        let packed: Vec<u8> = [0xfff0_0000u32, 0xc00f_fc00]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            convert_present_plane_pixels(C::Rgb10A2, &packed, 2, 1).unwrap(),
            vec![255, 0, 0, 255, 0, 255, 0, 255]
        );
        // Mid components scale by /1023 (341 -> 85, 512 -> 128), alpha by /3.
        let mid = ((2u32) << 30) | (512 << 20) | (341 << 10);
        let mid_bytes = mid.to_le_bytes();
        assert_eq!(
            convert_present_plane_pixels(C::Rgb10A2, &mid_bytes, 1, 1).unwrap(),
            vec![128, 85, 0, 170]
        );
        // RGBA16F: 1.0 -> 255, 0.5 -> 128, 0.0 -> 0.
        let half_px: Vec<u8> = [0x3c00u16, 0x3800, 0x0000, 0x3c00]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            convert_present_plane_pixels(C::Rgba16Float, &half_px, 1, 1).unwrap(),
            vec![255, 128, 0, 255]
        );
        // Negative clamps to 0, >1 clamps to 255.
        let extreme: Vec<u8> = [0xbc00u16, 0x4000, 0x0000, 0x3c00]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            convert_present_plane_pixels(C::Rgba16Float, &extreme, 1, 1).unwrap(),
            vec![0, 255, 0, 255]
        );
        // Exact-length guard.
        assert_eq!(convert_present_plane_pixels(C::Bgra8, &[0; 3], 1, 1), None);
        assert_eq!(convert_present_plane_pixels(C::Rgba8, &[0; 8], 1, 1), None);
        // Owned form: RGBA8 identity passes the buffer through, other
        // conversions delegate to the slice form byte-identically.
        assert_eq!(
            convert_present_plane_pixels_owned(C::Rgba8, vec![1, 2, 3, 4], 1, 1).unwrap(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            convert_present_plane_pixels_owned(C::Rgba8, vec![0; 8], 1, 1),
            None
        );
        assert_eq!(
            convert_present_plane_pixels_owned(C::Bgra8, vec![30, 20, 10, 255], 1, 1).unwrap(),
            vec![10, 20, 30, 255]
        );
        // Reconstructed wr105 plane shape, scaled down: dxgi 28 identity
        // over a 2x2 RGBA8 extent passes its exact bytes through, and
        // the bind-dropped shadow (empty source where
        // `shadow_len = 2*2*4`) is the length failure that used to
        // surface as a generic conversion rejection at 3840x2160.
        let quad: Vec<u8> = vec![
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        assert_eq!(
            convert_present_plane_pixels(C::Rgba8, &quad, 2, 2).unwrap(),
            quad
        );
        assert_eq!(convert_present_plane_pixels(C::Rgba8, &[], 2, 2), None);
        assert_eq!(
            convert_present_plane_pixels_owned(C::Rgba8, Vec::new(), 2, 2),
            None
        );
    }

    #[test]
    fn present_converts_bgra_and_rgb10_planes_at_present() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        // BGRA8 stored bytes over RGBA8 texture metadata (swapchain shape).
        let bgra = custom_format_plane(
            &mut g,
            device,
            0x10000,
            2,
            1,
            Some(TextureFormat::Rgba8Unorm),
            87,
            &[30, 20, 10, 255, 60, 50, 40, 255],
        );
        // R10G10B10A2 typed plane: red, green.
        let packed: Vec<u8> = [0xfff0_0000u32, 0xc00f_fc00]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let rgb10 = custom_format_plane(
            &mut g,
            device,
            0x20000,
            2,
            1,
            Some(TextureFormat::Rgb10A2Unorm),
            24,
            &packed,
        );
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            guest_index: 0,
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        g.present_display_planes(queue, &[plane(bgra)]).unwrap();
        g.present_display_planes(queue, &[plane(rgb10)]).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (vec![10, 20, 30, 255, 40, 50, 60, 255], 2, 1, 1),
                (vec![255, 0, 0, 255, 0, 255, 0, 255], 2, 1, 2),
            ]
        );
        // The native-format shadows are not rewritten by conversion.
        assert_eq!(
            g.resources[&bgra].data,
            vec![30, 20, 10, 255, 60, 50, 40, 255]
        );
        assert_eq!(g.resources[&rgb10].data, packed);
    }

    /// Scaled-down reconstruction of the wr105 handle-1037 shape: a
    /// CLXVI-bound 2x2 RGBA8 plane (`shadow_len = 2*2*4`) whose shadow
    /// was dropped at bind and never re-materialized by the draw, with
    /// fresh draw evidence and matching `last_presentation` pixels.
    /// Hand-derived expected frame: red, green, blue, white texels.
    fn dropped_shadow_plane(g: &mut GraphicsContext, device: GraphicsHandle) -> GraphicsHandle {
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, 0x10000).unwrap();
        let resource = g.resources.get_mut(&handle).unwrap();
        assert_eq!(resource.shadow_len, 16);
        assert!(resource.data.is_empty(), "bind drops the shadow");
        assert_eq!(resource.dxgi_format, 28);
        resource.rendered_epoch = 1;
        resource.draw_count_since_present = 1;
        resource.last_submitted_ns = 1;
        resource.last_gpu_completed_ns = 1;
        handle
    }

    #[test]
    fn present_recovers_dropped_shadow_render_produced_plane() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let handle = dropped_shadow_plane(&mut g, device);
        let expected: Vec<u8> = vec![
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        {
            let mut pres = g.last_presentation.lock().unwrap();
            pres.width = 2;
            pres.height = 2;
            pres.pixels = expected.clone();
            pres.draw_count = 1;
            pres.backend = Some(GraphicsBackendId::MetalNative);
        }
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = PresentPlane {
            guest_index: 0,
            token: 2,
            count: 1,
            resources_null: false,
            resource: handle,
            colour_space: 0,
        };
        g.present_display_planes(queue, &[plane]).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(expected.clone(), 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
        // Recovery re-materializes the shadow with the presented bytes,
        // so a repeat present (no new draw) now reads the shadow path.
        assert_eq!(g.resources[&handle].data, expected);
        assert_eq!(g.resources[&handle].presented_epoch, 1);
        assert_eq!(g.resources[&handle].draw_count_since_present, 0);
        g.present_display_planes(queue, &[plane]).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(expected.clone(), 2, 2, 1), (expected, 2, 2, 2)]
        );
        assert_eq!(g.present_sequence, 2);
    }

    #[test]
    fn present_rejects_dropped_shadow_plane_without_matching_last_presentation() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let handle = dropped_shadow_plane(&mut g, device);
        // No drawn pixels to recover: `last_presentation` is empty, so
        // the plane rejects (with the dropped-shadow reason) instead
        // of presenting empty or stale bytes.
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        g.present_display_planes(
            queue,
            &[PresentPlane {
                guest_index: 0,
                token: 2,
                count: 1,
                resources_null: false,
                resource: handle,
                colour_space: 0,
            }],
        )
        .unwrap();
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(g.present_sequence, 0);
        assert_eq!(g.resources[&handle].presented_epoch, 0);
        assert!(g.resources[&handle].data.is_empty());
    }

    #[test]
    fn present_rejects_unsupported_format_plane_without_presenting() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let bc1 = custom_format_plane(
            &mut g,
            device,
            0x10000,
            2,
            2,
            Some(TextureFormat::Bc1Unorm),
            71,
            &[0; 8],
        );
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        g.present_display_planes(
            queue,
            &[PresentPlane {
                guest_index: 0,
                token: 0,
                count: 1,
                resources_null: false,
                resource: bc1,
                colour_space: 0,
            }],
        )
        .unwrap();
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(g.present_sequence, 0);
    }

    #[test]
    fn present_rejection_log_key_is_once_per_handle_format_reason() {
        let key = (0xfeed_0001u64, 71u64, "unit-test-rejection-dedup");
        assert!(present_log_once_new(key));
        assert!(!present_log_once_new(key));
        // A different reason on the same handle/format logs again.
        assert!(present_log_once_new((
            key.0,
            key.1,
            "unit-test-rejection-dedup-2"
        )));
    }

    #[test]
    fn present_selection_rule_tags_each_rule() {
        let plane = |guest_index, colour_space| PresentPlane {
            guest_index,
            token: 0,
            count: 1,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space,
        };
        let hdr = [plane(0, 0), plane(1, HDR10_COLOUR_SPACE)];
        assert_eq!(
            select_present_base_plane_with_rule(&hdr, &[], &[], &[], false, false, None),
            Some((1, "hdr10"))
        );
        assert_eq!(
            select_present_base_plane_with_rule(&hdr, &[], &[], &[], false, false, Some(0)),
            Some((0, "env-override"))
        );
        // Bottom-first: guest plane 0 is the base even over HDR10 and a
        // larger drawn later plane (the native-reference/the Metal reference port order), and
        // with guest plane 0 absent there is no base at all — the
        // caller drops the present instead of promoting a later plane.
        assert_eq!(
            select_present_base_plane_with_rule(
                &hdr,
                &[4, 64],
                &[true, true],
                &[],
                false,
                true,
                None
            ),
            Some((0, "bottom-first"))
        );
        let without_guest0 = [plane(1, 0), plane(2, HDR10_COLOUR_SPACE)];
        assert_eq!(
            select_present_base_plane_with_rule(&without_guest0, &[], &[], &[], false, true, None),
            None
        );
        // The env override still wins over bottom-first when it names a
        // present guest plane.
        assert_eq!(
            select_present_base_plane_with_rule(&hdr, &[], &[], &[], false, true, Some(1)),
            Some((1, "env-override"))
        );
        assert!(parse_present_bottom_first(Some("bottom-first")));
        assert!(parse_present_bottom_first(Some("in-order")));
        assert!(parse_present_bottom_first(Some("guest-order")));
        assert!(!parse_present_bottom_first(Some("largest")));
        assert!(!parse_present_bottom_first(None));
        let sdr = [plane(0, 0), plane(1, 0)];
        // Two planes with guest plane 0 smaller: the Series S default
        // is bottom-first (`series-s-2plane`), not largest-drawn.
        assert_eq!(
            select_present_base_plane_with_rule(
                &sdr,
                &[4, 16],
                &[false, true],
                &[],
                false,
                false,
                None
            ),
            Some((0, "series-s-2plane"))
        );
        // HDR10 keeps precedence over the Series S shape: colour space
        // plus a resource list explicitly encodes the scene base.
        assert_eq!(
            select_present_base_plane_with_rule(
                &hdr,
                &[4, 16],
                &[true, true],
                &[],
                false,
                false,
                None
            ),
            Some((1, "hdr10"))
        );
        // Without guest plane 0 admitted there is no Series S shape;
        // the larger drawn later plane still wins via largest-drawn.
        let without_guest0_pair = [plane(1, 0), plane(2, 0)];
        assert_eq!(
            select_present_base_plane_with_rule(
                &without_guest0_pair,
                &[4, 16],
                &[false, true],
                &[],
                false,
                false,
                None
            ),
            Some((1, "largest-drawn"))
        );
        // Equal area: without demotion the tie keeps plane 0; with
        // demotion and a fresh equal-area plane 1, rule 3b fires.
        assert_eq!(
            select_present_base_plane_with_rule(
                &sdr,
                &[4, 4],
                &[false, true],
                &[false, true],
                false,
                false,
                None
            ),
            Some((0, "plane0"))
        );
        assert_eq!(
            select_present_base_plane_with_rule(
                &sdr,
                &[4, 4],
                &[false, true],
                &[false, true],
                true,
                false,
                None
            ),
            Some((1, "fresh-equal-area"))
        );
        // Trio of equal-area planes: the earliest fresh one wins.
        let trio = [plane(0, 0), plane(1, 0), plane(2, 0)];
        assert_eq!(
            select_present_base_plane_with_rule(
                &trio,
                &[4, 4, 4],
                &[false, true, true],
                &[false, true, true],
                true,
                false,
                None
            ),
            Some((1, "fresh-equal-area"))
        );
        assert_eq!(
            select_present_base_plane_with_rule(
                &trio,
                &[4, 4, 4],
                &[false, true, true],
                &[false, false, true],
                true,
                false,
                None
            ),
            Some((2, "fresh-equal-area"))
        );
        // Largest-drawn takes precedence over fresh-equal-area: a
        // strictly larger drawn plane wins even when plane 0 is
        // demotable and an earlier plane is fresh equal-area.
        assert_eq!(
            select_present_base_plane_with_rule(
                &trio,
                &[4, 4, 16],
                &[false, true, true],
                &[false, true, true],
                true,
                false,
                None
            ),
            Some((2, "largest-drawn"))
        );
        assert_eq!(
            select_present_base_plane_with_rule(&[], &[], &[], &[], false, false, None),
            None
        );
        // The wrapped selector agrees on the index.
        assert_eq!(select_present_base_plane(&hdr, &[], &[], None), Some(1));
    }

    #[test]
    fn present_plane_level_ignores_alpha_and_strides() {
        assert_eq!(present_plane_strided_level(&[0, 0, 0, 255]), 0);
        assert_eq!(present_plane_strided_level(&[0, 0, 0, 0]), 0);
        assert_eq!(present_plane_strided_level(&[]), 0);
        assert_eq!(present_plane_strided_level(&[9, 200, 30, 255]), 200);
        // A single bright texel among many still registers (small plane:
        // step 1).
        let mut pixels = vec![0u8; 4 * 16];
        pixels[4 * 7 + 1] = 77;
        assert_eq!(present_plane_strided_level(&pixels), 77);
        // Large plane: stride > 1 still finds sampled brightness and the
        // walk is bounded (texels 0, step, 2*step, ...).
        let mut big = vec![0u8; 4 * 9000];
        big[4 * 4500 + 2] = 123;
        assert_eq!(present_plane_strided_level(&big), 123);
    }

    #[test]
    fn black_transition_reports_six_frames_later_with_ring() {
        let handle = GraphicsHandle {
            id: 9101,
            generation: 1,
        };
        let frame = |level: u8| [(7u64, handle, Some(level))];
        let mut tracker = BlackTransitionTracker::default();
        // Black from the start is not a transition.
        assert!(tracker.observe(1, &frame(0)).is_empty());
        assert!(tracker.observe(2, &frame(0)).is_empty());
        // Non-black, then black at seq 4: no report until seq 10.
        assert!(tracker.observe(3, &frame(120)).is_empty());
        assert!(tracker.observe(4, &frame(0)).is_empty());
        for seq in 5..10 {
            assert!(tracker.observe(seq, &frame(0)).is_empty(), "seq {seq}");
        }
        let reports = tracker.observe(10, &frame(0));
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.handle, handle);
        assert_eq!(report.transition_seq, 4);
        assert_eq!(report.due_seq, 10);
        assert_eq!(report.level_before, 120);
        assert_eq!(report.current_level, Some(0));
        // Ring holds seq 1..=10 here (cap 12 not yet reached), including
        // the non-black level that preceded the transition.
        assert_eq!(report.ring.first(), Some(&(1, 0)));
        assert!(report.ring.contains(&(3, 120)));
        assert_eq!(report.ring.last(), Some(&(10, 0)));
        // Staying black does not re-trigger.
        assert!(tracker.observe(11, &frame(0)).is_empty());
    }

    #[test]
    fn black_transition_skips_unknown_level_frames() {
        // Texture-routed presents report `None` (no CPU bytes read):
        // they must neither trigger a transition nor count as the
        // black frame of one, in either direction.
        let handle = GraphicsHandle {
            id: 9103,
            generation: 1,
        };
        let mut tracker = BlackTransitionTracker::default();
        assert!(tracker.observe(1, &[(7u64, handle, Some(120))]).is_empty());
        // Unknown level: no transition claimed from the bright frame.
        assert!(tracker.observe(2, &[(7u64, handle, None)]).is_empty());
        // Black after an unknown frame: the previous known level is
        // still the bright one, so the transition fires here.
        assert!(tracker.observe(3, &[(7u64, handle, Some(0))]).is_empty());
        for seq in 4..9u64 {
            assert!(
                tracker.observe(seq, &[(7u64, handle, Some(0))]).is_empty(),
                "seq {seq}"
            );
        }
        let reports = tracker.observe(9, &[(7u64, handle, None)]);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].transition_seq, 3);
        // The due frame itself has no level evidence.
        assert_eq!(reports[0].current_level, None);
    }

    #[test]
    fn black_transition_ring_is_capped_at_twelve_and_sees_recovery() {
        let handle = GraphicsHandle {
            id: 9102,
            generation: 1,
        };
        let frame = |level: u8| [(7u64, handle, Some(level))];
        let mut tracker = BlackTransitionTracker::default();
        for seq in 1..=14u64 {
            assert!(tracker.observe(seq, &frame(100)).is_empty());
        }
        // Transition at 15 (due 21); recovery at 18 is the current level
        // when the +6 report fires.
        assert!(tracker.observe(15, &frame(0)).is_empty());
        assert!(tracker.observe(16, &frame(0)).is_empty());
        assert!(tracker.observe(17, &frame(0)).is_empty());
        assert!(tracker.observe(18, &frame(55)).is_empty());
        for seq in 19..21u64 {
            assert!(tracker.observe(seq, &frame(55)).is_empty(), "seq {seq}");
        }
        let reports = tracker.observe(21, &frame(55));
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].transition_seq, 15);
        assert_eq!(reports[0].level_before, 100);
        assert_eq!(reports[0].current_level, Some(55));
        // Ring holds only the newest 12 frames (seq 10..=21 at due time).
        assert_eq!(reports[0].ring.len(), 12);
        assert_eq!(reports[0].ring.first(), Some(&(10, 100)));
        assert_eq!(reports[0].ring.last(), Some(&(21, 55)));
    }

    fn write_sniff_record(memory: &mut GuestMemory, base: u64, token: u64, resources: u64) {
        memory.write_u64(base, token).unwrap();
        memory.write_u32(base + 8, 1).unwrap();
        memory.write_u64(base + 16, resources).unwrap();
    }

    #[test]
    fn plane_discovery_finds_plane_beyond_claimed_one_at_stride_64() {
        // The guest claims one plane, but a second record repeating the
        // frame token sits at stride 64 past plane 0. The fixed 72-byte
        // parse yields only plane 0 and the full-array sniff needs a
        // claimed count of at least two, so additive discovery must
        // append the stride-64 record to the fixed plane 0 (keeping
        // plane 0's fixed colour space; the discovered plane's is
        // unknown/0).
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        write_sniff_record(&mut memory, 0x10000, 0x2a, 0x10100);
        memory.write_u32(0x10028, HDR10_COLOUR_SPACE).unwrap();
        write_sniff_record(&mut memory, 0x10040, 0x2a, 0x10108);
        memory.write_u64(0x10100, 0x20000).unwrap();
        memory.write_u64(0x10108, 0x21000).unwrap();

        assert_eq!(
            parse_guest_present_planes(&memory, 1, 0x10000).unwrap(),
            vec![
                GuestPresentPlane {
                    guest_index: 0,
                    token: 0x2a,
                    count: 1,
                    resources_null: false,
                    first_resource: 0x20000,
                    colour_space: HDR10_COLOUR_SPACE,
                },
                GuestPresentPlane {
                    guest_index: 1,
                    token: 0x2a,
                    count: 1,
                    resources_null: false,
                    first_resource: 0x21000,
                    colour_space: 0,
                },
            ]
        );
    }

    #[test]
    fn plane_discovery_stops_at_first_invalid_record_and_caps_at_four() {
        // Prefix: stride-40 records repeat the token, but record 2 has a
        // null resources pointer. Claimed is 3, so the full-array sniff
        // (every claimed record valid) fails; discovery must return the
        // fixed plane 0 plus record 1 only, never reaching past the gap.
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        write_sniff_record(&mut memory, 0x10000, 9, 0x10200);
        write_sniff_record(&mut memory, 0x10028, 9, 0x10208);
        // Record 2 at +80: token and count present, resources null.
        memory.write_u64(0x10050, 9).unwrap();
        memory.write_u32(0x10058, 1).unwrap();
        memory.write_u64(0x10200, 0x20000).unwrap();
        memory.write_u64(0x10208, 0x21000).unwrap();

        let parsed = parse_guest_present_planes(&memory, 3, 0x10000).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].first_resource, 0x20000);
        assert_eq!(parsed[1].first_resource, 0x21000);
        assert_eq!(parsed[1].colour_space, 0);

        // Cap: five valid stride-40 records, one claimed. Discovery is
        // bounded to four planes total, so record 4 is never admitted.
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        for index in 0..5u64 {
            write_sniff_record(&mut memory, 0x10000 + index * 40, 9, 0x10200 + index * 8);
            memory
                .write_u64(0x10200 + index * 8, 0x20000 + index * 0x1000)
                .unwrap();
        }
        let parsed = parse_guest_present_planes(&memory, 1, 0x10000).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(
            parsed.iter().map(|p| p.first_resource).collect::<Vec<_>>(),
            vec![0x20000, 0x21000, 0x22000, 0x23000]
        );
    }

    #[test]
    fn plane_discovery_never_runs_when_fixed_parse_finds_two_planes() {
        // Fixed parse wins: both claimed 72-byte records validate (with
        // distinct tokens), and a repeated-token record at stride 64
        // index 2 sits in plane 1's filler. Discovery must not append
        // it — the result is exactly the two fixed planes.
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_u64(0x10000, 0xaa).unwrap();
        memory.write_u32(0x10008, 1).unwrap();
        memory.write_u64(0x10010, 0x10100).unwrap();
        memory.write_u64(0x10048, 0xbb).unwrap();
        memory.write_u32(0x10050, 1).unwrap();
        memory.write_u64(0x10058, 0x10108).unwrap();
        write_sniff_record(&mut memory, 0x10080, 0xaa, 0x10100);
        memory.write_u64(0x10100, 0x20000).unwrap();
        memory.write_u64(0x10108, 0x21000).unwrap();

        let parsed = parse_guest_present_planes(&memory, 2, 0x10000).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].first_resource, 0x20000);
        assert_eq!(parsed[1].first_resource, 0x21000);
    }

    #[test]
    fn plane_discovery_requires_a_validated_fixed_plane0_anchor() {
        // Plane 0 is invalid (resource count 0), so the one fixed plane
        // is record 1 at 72 bytes. A repeated-token record at stride
        // 128 must not be appended: without a validated fixed plane 0
        // there is no anchor, and inventing planes past a later record
        // would misorder the admitted list.
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_u64(0x10000, 7).unwrap();
        memory.write_u32(0x10008, 0).unwrap();
        memory.write_u64(0x10010, 0x10100).unwrap();
        memory.write_u64(0x10048, 8).unwrap();
        memory.write_u32(0x10050, 1).unwrap();
        memory.write_u64(0x10058, 0x10108).unwrap();
        write_sniff_record(&mut memory, 0x10080, 7, 0x10100);
        memory.write_u64(0x10100, 0x20000).unwrap();
        memory.write_u64(0x10108, 0x21000).unwrap();

        let parsed = parse_guest_present_planes(&memory, 2, 0x10000).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].token, 8);
        assert_eq!(parsed[0].first_resource, 0x21000);
    }

    #[test]
    fn plane_layout_tracker_emits_once_per_layout_change() {
        let layout_plane =
            |id: u32, width: usize, height: usize, dxgi_format: u32| PresentPlaneLayoutPlane {
                guest_index: (id - 1) as usize,
                handle: GraphicsHandle { id, generation: 1 },
                width,
                height,
                dxgi_format,
                colour_space: 0,
            };
        let mut tracker = PresentPlaneLayoutTracker::default();

        // First sighting of a layout reports; the identical layout again
        // (steady-state presents) does not.
        let single = present_plane_layout(42, vec![layout_plane(1, 2, 2, 28)], 0);
        assert!(!single.composite);
        assert!(tracker.observe(&single));
        assert!(!tracker.observe(&single));

        // Adding a plane changes the plane set and turns compositing on.
        let pair = vec![layout_plane(1, 2, 2, 28), layout_plane(2, 2, 2, 28)];
        let pair_shown0 = present_plane_layout(42, pair.clone(), 0);
        assert!(pair_shown0.composite);
        assert!(tracker.observe(&pair_shown0));
        assert!(!tracker.observe(&pair_shown0));

        // Shown-index change alone reports exactly once.
        let pair_shown1 = present_plane_layout(42, pair.clone(), 1);
        assert!(tracker.observe(&pair_shown1));
        assert!(!tracker.observe(&pair_shown1));

        // Size change alone reports exactly once.
        let resized = vec![layout_plane(1, 4, 2, 28), layout_plane(2, 2, 2, 28)];
        let resized_layout = present_plane_layout(42, resized, 1);
        assert!(tracker.observe(&resized_layout));
        assert!(!tracker.observe(&resized_layout));

        // Format change alone reports exactly once.
        let reformatted = vec![layout_plane(1, 4, 2, 87), layout_plane(2, 2, 2, 28)];
        assert!(tracker.observe(&present_plane_layout(42, reformatted, 1)));

        // A composite-flag-only difference is a layout change too.
        let mut composite_off = present_plane_layout(
            42,
            vec![layout_plane(1, 4, 2, 87), layout_plane(2, 2, 2, 28)],
            1,
        );
        composite_off.composite = false;
        assert!(tracker.observe(&composite_off));
        assert!(!tracker.observe(&composite_off));
    }

    #[test]
    fn plane_layout_line_names_count_sizes_formats_shown_and_composite() {
        let layout = present_plane_layout(
            42,
            vec![
                PresentPlaneLayoutPlane {
                    guest_index: 1,
                    handle: GraphicsHandle {
                        id: 1,
                        generation: 1,
                    },
                    width: 640,
                    height: 360,
                    dxgi_format: 28,
                    colour_space: 0,
                },
                PresentPlaneLayoutPlane {
                    guest_index: 2,
                    handle: GraphicsHandle {
                        id: 2,
                        generation: 1,
                    },
                    width: 1280,
                    height: 720,
                    dxgi_format: 87,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ],
            1,
        );
        let line = format_present_plane_layout(&layout);
        assert!(line.starts_with("[PHOENIX-PLANE-LAYOUT]"), "{line}");
        assert!(line.contains("planes=2"), "{line}");
        assert!(line.contains("640x360 fmt=28 cs=0"), "{line}");
        assert!(line.contains("1280x720 fmt=87 cs=12"), "{line}");
        // Guest indices survive host filtering: a promoted guest plane 1
        // at slice position 0 reads p0g1, never p0g0.
        assert!(line.contains("p0g1="), "{line}");
        assert!(line.contains("p1g2="), "{line}");
        assert!(line.contains("shown=1"), "{line}");
        assert!(line.contains("composite=true"), "{line}");
    }

    #[test]
    fn present_cpu_conversion_stats_count_the_scalar_path_per_format() {
        let before = present_cpu_conversion_stats();
        assert!(
            convert_present_plane_pixels(PresentPixelConversion::Rgb10A2, &[0; 4], 1, 1).is_some()
        );
        assert!(convert_present_plane_pixels(PresentPixelConversion::R8, &[7], 1, 1).is_some());
        // A length mismatch is rejected before the counter is touched; the
        // assertion below only checks the successful calls because tests in
        // this binary run in parallel and share the counters.
        assert!(
            convert_present_plane_pixels(PresentPixelConversion::Rgba16Float, &[0; 4], 1, 1)
                .is_none()
        );
        let after = present_cpu_conversion_stats();
        // Monotonic: other tests may convert concurrently, never backwards.
        assert!(after.rgb10a2 >= before.rgb10a2 + 1);
        assert!(after.r8 >= before.r8 + 1);
        assert!(after.total() >= before.total() + 2);
        assert_eq!(
            after.total(),
            after.rgba8 + after.bgra8 + after.rgb10a2 + after.rgba16f + after.r8
        );
    }

    #[test]
    fn presented_frame_history_is_opt_in() {
        // Gate: off unless the value is exactly "1" (the default).
        assert!(!parse_present_history_enabled(None));
        assert!(!parse_present_history_enabled(Some("")));
        assert!(!parse_present_history_enabled(Some("0")));
        assert!(!parse_present_history_enabled(Some("true")));
        assert!(parse_present_history_enabled(Some("1")));

        let frame = |seq: u64| SwapChainPresentedFrame {
            swapchain_id: 1,
            buffer_index: 0,
            width: 1,
            height: 1,
            pixels: vec![10, 20, 30, 255],
            pixel_sha256: [0; 32],
            present_sequence: seq,
            draw_count: 1,
            submitted_ns: 0,
            gpu_completed_ns: 0,
            presented_ns: 0,
            backend: GraphicsBackendId::MetalNative,
        };
        let mut g = GraphicsContext::new();
        // Explicitly off, so the assertions hold even if the test runner
        // exported the opt-in: retention must follow the switch.
        g.set_presented_frame_history(false);
        g.retain_presented_frame(frame(1));
        assert!(g.presented_frames_snapshot().is_empty());
        assert!(g.presented_frames.lock().unwrap().is_empty());

        g.set_presented_frame_history(true);
        g.retain_presented_frame(frame(2));
        let history = g.presented_frames_snapshot();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].present_sequence, 2);
        assert_eq!(history[0].pixels, vec![10, 20, 30, 255]);

        // Turning it off releases what was retained.
        g.set_presented_frame_history(false);
        assert!(g.presented_frames.lock().unwrap().is_empty());
    }

    #[test]
    fn presented_frame_history_trim_bounds_entries_and_bytes() {
        use std::collections::VecDeque;
        let frame = |seq: u64, bytes: usize| SwapChainPresentedFrame {
            swapchain_id: 1,
            buffer_index: 0,
            width: 1,
            height: 1,
            pixels: vec![0; bytes],
            pixel_sha256: [0; 32],
            present_sequence: seq,
            draw_count: 0,
            submitted_ns: 0,
            gpu_completed_ns: 0,
            presented_ns: 0,
            backend: GraphicsBackendId::MetalNative,
        };
        let seqs = |frames: &VecDeque<SwapChainPresentedFrame>| {
            frames
                .iter()
                .map(|frame| frame.present_sequence)
                .collect::<Vec<_>>()
        };

        // Entry cap: oldest evict first, newest kept in order.
        let mut frames: VecDeque<_> = (1..=4).map(|seq| frame(seq, 4)).collect();
        assert_eq!(trim_presented_frames_with_caps(&mut frames, 2, usize::MAX), 4);
        assert_eq!(seqs(&frames), vec![3, 4]);

        // Byte cap: evict oldest until the retained total fits.
        let mut frames: VecDeque<_> = (1..=4).map(|seq| frame(seq, 4)).collect();
        trim_presented_frames_with_caps(&mut frames, 256, 8);
        assert_eq!(seqs(&frames), vec![3, 4]);

        // The single newest frame is kept even when it alone exceeds the
        // byte ceiling (a ceiling, not a drop rule for the latest frame).
        let mut frames = VecDeque::from([frame(0, 4), frame(1, 0), frame(2, 16)]);
        assert_eq!(trim_presented_frames_with_caps(&mut frames, 256, 8), 0);
        assert_eq!(seqs(&frames), vec![2]);

        // Under both ceilings nothing is evicted, including the empty and
        // small-frame shapes that must keep the old 256-entry behaviour.
        let mut frames: VecDeque<_> = (1..=3).map(|seq| frame(seq, 4)).collect();
        trim_presented_frames(&mut frames);
        assert_eq!(seqs(&frames), vec![1, 2, 3]);
        let mut empty = VecDeque::new();
        trim_presented_frames(&mut empty);
        assert!(empty.is_empty());
    }

    #[test]
    fn present_sha256_gate_defaults_on_and_only_exact_zero_disables() {
        // The digest is stored evidence on retained frames (acceptance
        // checks assert distinct frames carry distinct digests), so
        // the gate is default-on: only an explicit trimmed `0` opts out.
        assert!(parse_present_sha256_enabled(None));
        assert!(parse_present_sha256_enabled(Some("")));
        assert!(parse_present_sha256_enabled(Some("1")));
        assert!(parse_present_sha256_enabled(Some("00")));
        assert!(parse_present_sha256_enabled(Some("false")));
        assert!(!parse_present_sha256_enabled(Some("0")));
        assert!(!parse_present_sha256_enabled(Some(" 0 ")));
    }

    #[test]
    fn present_trace_sampling_keeps_first_eight_and_every_120th() {
        // The sampled diagnostic lines (FRAME-EVIDENCE, FRAME-CONTENT,
        // MULTIPLANE/V36.4-PRESENTED) share this cadence: hand-derived
        // boundaries of the first-eight splash window and the 120-step.
        assert!(present_trace_sampled(1));
        assert!(present_trace_sampled(8));
        assert!(!present_trace_sampled(9));
        assert!(!present_trace_sampled(119));
        assert!(present_trace_sampled(120));
        assert!(!present_trace_sampled(121));
        assert!(present_trace_sampled(240));
    }

    #[test]
    fn frame_content_gate_is_exact_one_only() {
        // Mirrors the previous per-present `var_os == "1"` reads: no
        // trimming and no other truthy spellings enable the trace.
        assert!(parse_frame_content_enabled(Some("1")));
        assert!(!parse_frame_content_enabled(None));
        assert!(!parse_frame_content_enabled(Some("")));
        assert!(!parse_frame_content_enabled(Some("0")));
        assert!(!parse_frame_content_enabled(Some("true")));
        assert!(!parse_frame_content_enabled(Some(" 1")));
        assert!(!parse_frame_content_enabled(Some("1 ")));
    }

    /// History/latest/returned retention after a swapchain present:
    /// every retained copy must carry the exact hand-derived clear
    /// bytes for its buffer, in presentation order. The SHA-256 digest
    /// is deferred: the present-time record carries zero and the
    /// evidence accessor (`presented_frames_snapshot`) materializes it
    /// (default-on) from the retained bytes.
    #[test]
    fn swapchain_present_history_retains_identical_bytes() {
        use sha2::Digest;
        let mut g = GraphicsContext::new();
        // The history is opt-in; this test is the evidence reader.
        g.set_presented_frame_history(true);
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let (id, buffers) = g
            .create_swapchain_resources(SwapChainDesc {
                queue,
                device,
                hwnd: 1,
                width: 4,
                height: 4,
                format: 28,
                buffer_count: 2,
                swap_effect: 3,
                flags: 0,
            })
            .unwrap();
        // Hand-derived 4x4 clears: one RGBA texel repeated 16 times.
        let colors: [[u8; 4]; 2] = [[10, 20, 30, 255], [200, 100, 50, 255]];
        let mut returned = Vec::new();
        for (index, target) in buffers.into_iter().enumerate() {
            let list = g
                .create_command_list(device, alloc, CommandListType::Direct)
                .unwrap();
            g.cmd_resource_barrier(
                list,
                target,
                ResourceStates::PRESENT,
                ResourceStates::RENDER_TARGET,
            )
            .unwrap();
            g.cmd_clear_render_target(list, target, colors[index])
                .unwrap();
            g.cmd_resource_barrier(
                list,
                target,
                ResourceStates::RENDER_TARGET,
                ResourceStates::PRESENT,
            )
            .unwrap();
            g.close_command_list(list).unwrap();
            g.execute_command_list(queue, list, &GuestMemory::new())
                .unwrap();
            returned.push(g.present_swapchain(id, 1, 0).unwrap().unwrap());
        }

        let expected: Vec<Vec<u8>> = colors.iter().map(|c| c.repeat(16)).collect();
        for (index, frame) in returned.iter().enumerate() {
            assert_eq!(frame.pixels, expected[index]);
            assert_eq!(frame.buffer_index, index as u32);
            assert_eq!(frame.present_sequence, index as u64 + 1);
            // The present-time record defers the digest: computing it
            // would cost a full-frame SHA-256 walk on the present
            // thread for a value no production consumer reads.
            assert_eq!(frame.pixel_sha256, [0; 32]);
        }

        // The retained history returns the identical bytes in order
        // with the materialized digest, the latest record is the
        // second frame, and the generic last-presentation slot holds
        // the same second frame.
        let history = g.presented_frames_snapshot();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].pixels, expected[0]);
        assert_eq!(history[1].pixels, expected[1]);
        for (index, frame) in history.iter().enumerate() {
            let digest: [u8; 32] = sha2::Sha256::digest(&expected[index]).into();
            assert_eq!(frame.pixel_sha256, digest);
            assert_ne!(frame.pixel_sha256, [0; 32]);
        }
        assert_ne!(history[0].pixel_sha256, history[1].pixel_sha256);
        let latest = g
            .last_swapchain_presentation
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(latest.pixels, expected[1]);
        assert_eq!(latest.present_sequence, 2);
        let last = g.last_presentation.lock().unwrap().clone();
        assert_eq!(last.pixels, expected[1]);
        assert_eq!(last.frame_index, 2);
    }
}
