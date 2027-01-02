// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared graphics adapters for hosted PE workers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;

use crate::frame_profile::MetalRenderProfile;

use xenora_loader::graphics::{
    AbiGeometryDraw, CompiledRdna2Pipeline, D3D12_TEXTURE_ADDRESS_MODE_BORDER,
    D3D12_TEXTURE_ADDRESS_MODE_CLAMP, D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
    D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE, D3D12_TEXTURE_ADDRESS_MODE_WRAP, FenceOperation,
    GraphicsBackendId, GraphicsError, GraphicsHandle, NativeFence, Rdna2Draw,
    SamplerDesc as GuestSamplerDesc, TextureFormat, TextureView, TexturedDraw, zero_rgba_seed,
};
use xenora_loader::memory_ledger::{self, MetalMemoryReading};
use xenora_loader::{ServicesState, log_phase_footprint};
use xenora_metal::frame::MetalFrameBackend;
use xenora_metal::sampler::MetalSampler;
use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_metal::{
    MetalBufferStream, MetalFxMode, MetalPresenter, NativeCompute, PreparedPipelineDesc,
    PreparedRenderPipeline, PresentationResolution, PresentationStats, UpscaleFilter,
    binary_archive_identity_dir, shard_file_names,
};
use xenora_shader::{
    Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics,
    compile_graphics_with_abi,
};
use xenora_texture::{AddressMode, Bc1Upload, Bc1UploadDesc, BorderColor, SamplerDesc};

#[derive(Clone, Copy)]
pub enum Backend {
    Reference,
    Metal,
}

impl Backend {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "reference" => Some(Self::Reference),
            "metal" => Some(Self::Metal),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Metal => "metal",
        }
    }

    pub fn id(self) -> GraphicsBackendId {
        match self {
            Self::Reference => GraphicsBackendId::SoftwareReference,
            Self::Metal => GraphicsBackendId::MetalNative,
        }
    }
}

pub fn compile_rgba_shader() -> Result<String, Box<dyn Error>> {
    Ok(compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-constant-vs.bin"),
        include_bytes!("../../../fixtures/rdna2/x9-constant-ps.bin"),
    )?
    .msl
    .to_string())
}

/// Pixel stage that interpolates parameter 0 and samples `tex0` through
/// `samp0`: the translated `image_sample_lz` pair used by guest texture
/// binding. The vertex stage is the repository's varying fixture.
const IMAGE_SAMPLE_LZ_PS: &[u8] = &[
    0x00, 0x00, 0x08, 0xc8, 0x01, 0x00, 0x09, 0xc8, 0x00, 0x01, 0x0c, 0xc8, 0x01, 0x01, 0x0d, 0xc8,
    0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00, 0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05, 0x06, 0x07,
    0x00, 0x00, 0x81, 0xbf,
];

pub fn compile_sampled_shader() -> Result<String, Box<dyn Error>> {
    Ok(compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin"),
        IMAGE_SAMPLE_LZ_PS,
    )?
    .msl
    .to_string())
}

pub type WindowFrameObserver = Arc<dyn Fn(&[u8], usize, usize, u64) + Send + Sync>;

/// Observer for GPU-resident frames: invoked with the producer's own
/// `MTLTexture` instead of RGBA8 bytes, so the window presenter can
/// sample/blit it directly with zero CPU frame copies (no readback,
/// no mailbox byte clone, no `replaceRegion` upload).
///
/// The texture is the producer's retained render target: the observer
/// (mailbox) retains it until the present command buffer completes,
/// and the producer must not rewrite it before then. See
/// `PresentFrame::encode_present_texture` in xenora-metal for the full
/// validation/ordering contract.
///
/// Only a single plane with the same resource ID, generation and extent
/// as the completed draw may use the retained texture.
pub type WindowTextureFrameObserver = Arc<
    dyn Fn(xenora_metal::presentation::TextureFrame, usize, usize, u64, Option<PresentSlotGuard>)
        + Send
        + Sync,
>;

/// One retained GPU texture produced by an in-place draw and awaiting
/// the next loader present. The `TextureFrameSource` clone retains the
/// texture until the slot is taken and the observer's packet is dropped.
/// On the default queued path the producing renderer has submitted the
/// draw without waiting for GPU completion (same-queue ordering runs
/// the presenting command buffer after it); on the synchronous path it
/// has waited. Either way the producer (loader retained-token registry)
/// must not rewrite the texture until the presenting command buffer
/// completes, per `encode_present_texture`'s ordering contract.
struct PendingTextureFrame {
    handle: GraphicsHandle,
    source: xenora_metal::presentation::TextureFrame,
    width: usize,
    height: usize,
    /// Ring slot this texture came from, when it was produced by the
    /// present-resolve hook. Travels with the packet so the presenter can
    /// order its queue behind the resolve and record the present's
    /// completion before the slot is reused.
    slot: Option<PresentSlotGuard>,
}

/// Consume-once slot shared by the retained-target renderer and the
/// presenter closure in `install_metal_backend`, keyed per plane
/// handle: a frame that draws several planes since the previous
/// present retains one pending packet per drawn handle instead of
/// the last draw overwriting the others. A pending frame is eligible
/// only for the first loader present after the draw that produced
/// it: the presenter takes (clears) the whole map on every call and
/// extracts at most the packet for the presented handle, so a
/// texture can never be reused for a later frame by staleness.
type PendingTextureSlot = Arc<Mutex<HashMap<GraphicsHandle, PendingTextureFrame>>>;

/// Retained destination textures for the present-resolve texture
/// hook, per frame extent: a ring of single-sample RGBA8 textures the
/// hook resolves/copies each source into before publishing it as the
/// present packet. A slot may be reused only after every consumer of
/// its previous contents completed, and the resolve queue is NOT the
/// presenter's queue, so same-queue ordering cannot be relied on.
///
/// The slot count alone cannot establish that rule: a present packet can
/// linger at the front of the newest-first mailbox while resolves keep
/// advancing, so its index is arbitrarily far behind the producer and no
/// finite round-robin ring proves it is no longer sampled (see
/// `present_resolve_ring_sizing_alone_cannot_retire_a_lingering_present`).
/// Final-consumer retirement therefore needs a per-slot present completion
/// token (the present command buffer or a shared-event value signaled at
/// its completion) recorded where the presenter samples the slot, plus
/// backpressure to the pixel path when every slot is busy. That recording
/// lives in `present_window.rs`, which this change did not touch. This
/// fixed capacity is the bounded-ring target for that design; slots are
/// materialized lazily so only used slots cost texture memory.
///
/// The depth must exceed the present pipeline it feeds - the mailbox holds
/// up to six queued packets and three more can be in flight - or a slot is
/// still sampled by a queued present when a frame needs it, which the live
/// run showed as a permanent readback fallback after the first few presents.
/// Twelve leaves margin without materializing more than a few slots in
/// practice (slots are lazy, and each is one present-sized plane).
const PRESENT_RESOLVE_DST_RING: usize = 12;

/// A committed resolve/copy command buffer whose completion has not
/// been checked yet. Retained per ring slot by the present-resolve
/// hook; checked through `xenora_metal::wait_and_check_command` when
/// the slot is next selected for reuse.
struct QueuedResolveCommand(
    objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLCommandBuffer>>,
);

// SAFETY: as with the metal crate's committed-command holders, the
// owned retain may move between threads under exclusive access:
// every completion check in this file runs while holding the cache
// mutex, and dropping the wrapper only releases the ARC retain.
// Deliberately not `Sync`: the wrapper is never shared by reference
// across threads.
unsafe impl Send for QueuedResolveCommand {}

/// Final-consumer token for one use of a present-resolve ring slot.
///
/// The resolve signals `resolve_event` at `resolve_value`; the presenter
/// encodes a wait for that value before sampling. After the presenting command
/// buffer, the presenter signals `present_event` at a value allocated in
/// submission order. The ring reuses the slot only once the packet released it
/// and that present signal has been observed, so a queued present is never
/// overwritten regardless of mailbox order.
struct PresentSlotToken {
    resolve_event: Retained<ProtocolObject<dyn objc2_metal::MTLSharedEvent>>,
    present_event: Retained<ProtocolObject<dyn objc2_metal::MTLSharedEvent>>,
    resolve_value: u64,
    /// Zero until a present actually submits the completion signal.
    present_value: AtomicU64,
    released: AtomicBool,
}

/// Present-completion values are allocated when a present is submitted, not
/// when the ring slot is handed out: presents can leave the mailbox
/// newest-first, so only submission order is monotonic on the presenter queue.
static PRESENT_SIGNAL_NEXT: AtomicU64 = AtomicU64::new(1);

// SAFETY: `MTLSharedEvent` is designed for cross-thread signal/wait value
// observation, and the remaining fields are atomics. The token is shared (via
// `Arc`) between the guest resolve thread and the main-thread presenter.
unsafe impl Send for PresentSlotToken {}
unsafe impl Sync for PresentSlotToken {}

/// Whether a ring slot's previous use is finished: the packet released it and
/// any present that sampled it has signaled completion. Pure so the CPU model
/// exercises the same rule as the token.
fn ring_slot_reusable(released: bool, present_value: u64, signaled_value: u64) -> bool {
    released && (present_value == 0 || signaled_value >= present_value)
}

impl PresentSlotToken {
    fn reusable(&self) -> bool {
        use objc2_metal::MTLSharedEvent as _;
        ring_slot_reusable(
            self.released.load(Ordering::Acquire),
            self.present_value.load(Ordering::Acquire),
            self.present_event.signaledValue(),
        )
    }
}

/// Ownership of one ring use, carried with the present packet until it is
/// dropped or presented. Dropping it releases the slot; a present that sampled
/// the texture also leaves a completion value the ring must observe.
pub struct PresentSlotGuard(Arc<PresentSlotToken>);

impl PresentSlotGuard {
    /// Event and value the presenter must wait for before sampling this
    /// texture (signaled by the resolve on the guest queue).
    pub fn resolve_wait(
        &self,
    ) -> (
        Retained<ProtocolObject<dyn objc2_metal::MTLSharedEvent>>,
        u64,
    ) {
        (self.0.resolve_event.clone(), self.0.resolve_value)
    }

    /// Event and value to signal on the presenter queue after the presenting
    /// command buffer. The value is allocated in submission order and recorded
    /// before the signal is committed, so the ring can never observe a released
    /// slot with an unrecorded consumer.
    pub fn present_completion(
        &self,
    ) -> (
        Retained<ProtocolObject<dyn objc2_metal::MTLSharedEvent>>,
        u64,
    ) {
        let value = PRESENT_SIGNAL_NEXT.fetch_add(1, Ordering::AcqRel);
        self.0.present_value.store(value, Ordering::Release);
        (self.0.present_event.clone(), value)
    }
}

impl Drop for PresentSlotGuard {
    fn drop(&mut self) {
        self.0.released.store(true, Ordering::Release);
    }
}

struct PresentResolveDstRing {
    /// Lazily materialized destinations, parallel to `pending`. A slot stays
    /// `None` until a packet actually needs it; a failed allocation leaves it
    /// `None`, so a ring is never treated as initialized while only partly
    /// filled.
    dsts: Vec<Option<Arc<xenora_metal::resources::PhoenixV16Msaa>>>,
    /// Parallel to `dsts`: the last queued resolve/copy committed
    /// into that slot, unchecked. `present_resolve_dst_for` waits on
    /// and clears the selected slot's entry before handing the slot
    /// out again, so an errored resolve/copy surfaces as a hook error
    /// (loader falls back to the pixel readback route for that
    /// present) instead of being silently presented.
    pending: Vec<Option<QueuedResolveCommand>>,
    /// Parallel to `dsts`: the final-consumer token of the last use. A slot
    /// with a token that is not reusable is never overwritten; the hook
    /// refuses and the loader takes the pixel path (backpressure).
    tokens: Vec<Option<Arc<PresentSlotToken>>>,
    next: usize,
}

/// Cache state: one ring per frame extent plus commands whose ring was
/// evicted before their completion could be checked. Polling those
/// commands (non-blocking status, then the existing completion check)
/// surfaces an error instead of dropping it silently.
#[derive(Default)]
struct PresentResolveDstCacheState {
    rings: HashMap<(usize, usize), PresentResolveDstRing>,
    orphaned: Vec<QueuedResolveCommand>,
    /// One resolve event and one present event shared by every ring slot.
    /// Resolve values are allocated monotonically from `next_event_value`;
    /// present values are allocated at submission time (see
    /// `PRESENT_SIGNAL_NEXT`).
    resolve_event: Option<Retained<ProtocolObject<dyn objc2_metal::MTLSharedEvent>>>,
    present_event: Option<Retained<ProtocolObject<dyn objc2_metal::MTLSharedEvent>>>,
    next_event_value: u64,
}

type PresentResolveDstCache = Arc<Mutex<PresentResolveDstCacheState>>;

/// Materialize `slot` only if it is empty, and publish the allocation only
/// after it succeeded. A failed allocation leaves the slot exactly as it was,
/// so the ring can retry it instead of treating a partly filled set as
/// complete.
fn materialize_slot<T, E>(
    slot: &mut Option<T>,
    allocate: impl FnOnce() -> Result<T, E>,
) -> Result<(), E> {
    if slot.is_none() {
        *slot = Some(allocate()?);
    }
    Ok(())
}

/// Check commands whose ring was evicted, without blocking: a running command
/// stays in the list and is polled on a later call; a terminal one goes
/// through the same completion check as a live slot so its error reaches the
/// loader (pixel readback fallback) instead of being dropped with the evicted
/// ring.
fn poll_orphaned_resolve_commands(
    state: &mut PresentResolveDstCacheState,
) -> Result<(), GraphicsError> {
    use objc2_metal::{MTLCommandBuffer as _, MTLCommandBufferStatus};
    let mut index = 0;
    while index < state.orphaned.len() {
        match state.orphaned[index].0.status() {
            MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error => {
                let cmd = state.orphaned.swap_remove(index);
                xenora_metal::wait_and_check_command(&cmd.0).map_err(backend_error)?;
            }
            _ => index += 1,
        }
    }
    Ok(())
}

/// Reclaim the destination textures of extents other than `current`.
/// Queued packets and committed command buffers retain their own texture
/// references, so dropping the ring's `Arc` cannot free a texture still in
/// use; the ring re-materializes its slots lazily if that extent returns.
/// Pending commands stay so their errors can still be surfaced.
fn reclaim_other_extent_textures(state: &mut PresentResolveDstCacheState, current: (usize, usize)) {
    for (extent, ring) in &mut state.rings {
        if *extent != current {
            for slot in &mut ring.dsts {
                *slot = None;
            }
        }
    }
}

/// Next retained destination texture for `extent`, materializing the ring and
/// the selected slot on demand. Single-sample RGBA8 placements (the scaled
/// token allocation shape): private storage with ShaderRead usage,
/// which is exactly what `encode_present_texture` accepts and what
/// the resolve/copy destination checks require.
fn present_resolve_dst_for(
    gpu: &NativeCompute,
    cache: &PresentResolveDstCache,
    width: usize,
    height: usize,
) -> Result<
    (
        Arc<xenora_metal::resources::PhoenixV16Msaa>,
        usize,
        PresentSlotGuard,
    ),
    GraphicsError,
> {
    use objc2_metal::{MTLDevice as _, MTLTexture as _};
    let bytes = width
        .checked_mul(height)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or(GraphicsError::InvalidDescriptor)?;
    let mut state = cache.lock().unwrap_or_else(PoisonError::into_inner);
    poll_orphaned_resolve_commands(&mut state)?;
    // Bound the cache by extents: a new extent past the bound evicts every
    // ring, moving its unchecked commands to the orphan list rather than
    // dropping their errors (packets already queued hold their own retained
    // texture clones, so eviction cannot free a texture they still use).
    if !state.rings.contains_key(&(width, height)) && state.rings.len() >= 4 {
        let mut evicted = Vec::new();
        for (_, mut ring) in state.rings.drain() {
            evicted.extend(ring.pending.drain(..).flatten());
        }
        state.orphaned.extend(evicted);
    }
    reclaim_other_extent_textures(&mut state, (width, height));
    if state.resolve_event.is_none() {
        state.resolve_event = Some(gpu.device().newSharedEvent().ok_or_else(|| {
            GraphicsError::DeviceCreationFailure("present-resolve event allocation".into())
        })?);
    }
    if state.present_event.is_none() {
        state.present_event = Some(gpu.device().newSharedEvent().ok_or_else(|| {
            GraphicsError::DeviceCreationFailure("present-completion event allocation".into())
        })?);
    }
    let resolve_event = state
        .resolve_event
        .as_ref()
        .expect("resolve event created above")
        .clone();
    let present_event = state
        .present_event
        .as_ref()
        .expect("present event created above")
        .clone();
    // Resolve values are monotonic on the resolve event. Present values are
    // allocated later, in submission order, on the separate present event.
    let resolve_value = state.next_event_value;
    state.next_event_value = state.next_event_value.checked_add(1).ok_or_else(|| {
        GraphicsError::BackendError("present-resolve event value exhausted".into())
    })?;
    let ring = state
        .rings
        .entry((width, height))
        .or_insert_with(|| PresentResolveDstRing {
            dsts: vec![None; PRESENT_RESOLVE_DST_RING],
            pending: (0..PRESENT_RESOLVE_DST_RING).map(|_| None).collect(),
            tokens: (0..PRESENT_RESOLVE_DST_RING).map(|_| None).collect(),
            next: 0,
        });
    let index = ring.next % PRESENT_RESOLVE_DST_RING;
    ring.next = ring.next.wrapping_add(1);
    // Final-consumer gate: a present that sampled this slot must have
    // completed (or the packet must have been dropped) before its texture is
    // overwritten. Refusing here is the backpressure: the loader falls back
    // to the pixel readback route for this present instead of growing the
    // ring or overwriting a live slot.
    if let Some(token) = &ring.tokens[index]
        && !token.reusable()
    {
        return Err(GraphicsError::BackendError(
            "present-resolve ring slot still sampled by a queued present".into(),
        ));
    }
    // Completion check for the slot's previous queued resolve/copy:
    // waited on here, at reuse, where it has long completed in steady
    // state, instead of on the present path of the frame that committed
    // it. An error propagates as a hook error and the loader falls back
    // to the pixel readback route for this present; the taken entry stays
    // cleared either way.
    if let Some(cmd) = ring.pending[index].take() {
        xenora_metal::wait_and_check_command(&cmd.0).map_err(backend_error)?;
    }
    materialize_slot(&mut ring.dsts[index], || {
        gpu.phoenix_v370_place_typed(width, height, 1, false, bytes, None, 28, 1)
            .map(Arc::new)
            .map_err(backend_error)
    })?;
    let dst = Arc::clone(
        ring.dsts[index]
            .as_ref()
            .expect("materialize_slot published the destination"),
    );
    debug_assert_eq!(
        (dst.texture().width(), dst.texture().height()),
        (width, height)
    );
    let token = Arc::new(PresentSlotToken {
        resolve_event,
        present_event,
        resolve_value,
        present_value: AtomicU64::new(0),
        released: AtomicBool::new(false),
    });
    ring.tokens[index] = Some(Arc::clone(&token));
    Ok((dst, index, PresentSlotGuard(token)))
}

fn signal_event_on_queue(
    gpu: &NativeCompute,
    event: &ProtocolObject<dyn objc2_metal::MTLSharedEvent>,
    value: u64,
) -> Result<(), GraphicsError> {
    use objc2_metal::{MTLCommandBuffer as _, MTLCommandQueue as _};
    let command = gpu.queue().commandBuffer().ok_or_else(|| {
        GraphicsError::BackendError("present-resolve signal command buffer".into())
    })?;
    command.encodeSignalEvent_value(event.as_ref(), value);
    command.commit();
    Ok(())
}

/// Record the queued resolve/copy command for ring `slot` at
/// `(width, height)` so the next selection of that slot checks its
/// completion in `present_resolve_dst_for`. If the ring was evicted by the
/// cache bound between selection and store, the command moves to the orphan
/// list instead of being dropped unchecked (see
/// `poll_orphaned_resolve_commands`).
fn store_pending_resolve_command(
    cache: &PresentResolveDstCache,
    width: usize,
    height: usize,
    slot: usize,
    cmd: QueuedResolveCommand,
) {
    let mut state = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(ring) = state.rings.get_mut(&(width, height))
        && slot < ring.pending.len()
    {
        ring.pending[slot] = Some(cmd);
    } else {
        state.orphaned.push(cmd);
    }
}

/// One cached reprepared pipeline plus the descriptor identity it
/// was built from. Identity is by `Arc` allocation (`Arc::ptr_eq` on
/// the MSL: same allocation, same immutable contents) plus the small
/// descriptor fields compared by value — never by hashing the MSL
/// source. The stored `msl` clone keeps the allocation alive while
/// the entry exists, so an address recycled by a freed descriptor
/// can never false-hit: a new descriptor at the same address with a
/// different MSL allocation fails the `ptr_eq` check and reprepares.
struct ReprepareCacheEntry {
    msl: Arc<str>,
    entries: [String; 2],
    color_formats: Vec<xenora_metal::PreparedRenderTargetFormat>,
    depth_format: xenora_metal::PreparedDepthFormat,
    sample_count: u32,
    attachments: Vec<xenora_metal::PreparedBlendAttachment>,
    prepared: Arc<PreparedRenderPipeline>,
}

/// Identity-keyed reprepare cache for the V36 attachment renderer:
/// keyed by the descriptor reference's address (the loader hands the
/// renderer a `&PreparedPipelineDesc` into its pipeline registry
/// entry, stable while that entry lives; an address change is a
/// safe miss). Bounded FIFO by insertion order.
struct ReprepareCache {
    map: HashMap<usize, ReprepareCacheEntry>,
    order: VecDeque<usize>,
}

const REPREPARE_CACHE_MAX_ENTRIES: usize = 64;

fn reprepare_cache_matches(
    entry: &ReprepareCacheEntry,
    desc: &xenora_metal::PreparedPipelineDesc,
) -> bool {
    Arc::ptr_eq(&entry.msl, &desc.msl)
        && entry.entries == desc.entries
        && entry.color_formats == desc.color_formats
        && entry.depth_format == desc.depth_format
        && entry.sample_count == desc.sample_count
        && entry.attachments == desc.attachments
}

/// `prepare_render_pipeline` through the identity cache: on a hit
/// this returns the cached `Arc` (one lock, one integer-key lookup,
/// small-field compares) instead of cloning the full pipeline key
/// and hashing the entire MSL source into `render_pipelines` (plus
/// the key's string/vec clones) on every draw. On a miss it prepares
/// exactly as before and caches the result; `expected_fragment_slots`
/// is not part of the identity on either path (the metal cache key
/// excludes it too — it is validated loader-side, not pipeline
/// state).
fn cached_prepare_render_pipeline(
    cache: &Arc<Mutex<ReprepareCache>>,
    gpu: &NativeCompute,
    desc: &xenora_metal::PreparedPipelineDesc,
) -> Result<Arc<PreparedRenderPipeline>, GraphicsError> {
    let key = desc as *const xenora_metal::PreparedPipelineDesc as usize;
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guard.map.get(&key)
            && reprepare_cache_matches(entry, desc)
        {
            return Ok(Arc::clone(&entry.prepared));
        }
    }
    let prepared = gpu.prepare_render_pipeline(desc).map_err(backend_error)?;
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = guard.map.get(&key)
        && reprepare_cache_matches(entry, desc)
    {
        // A concurrent identical prepare won the race; keep theirs.
        return Ok(Arc::clone(&entry.prepared));
    }
    guard.map.insert(
        key,
        ReprepareCacheEntry {
            msl: Arc::clone(&desc.msl),
            entries: desc.entries.clone(),
            color_formats: desc.color_formats.clone(),
            depth_format: desc.depth_format,
            sample_count: desc.sample_count,
            attachments: desc.attachments.clone(),
            prepared: Arc::clone(&prepared),
        },
    );
    guard.order.push_back(key);
    while guard.map.len() > REPREPARE_CACHE_MAX_ENTRIES
        && let Some(oldest) = guard.order.pop_front()
        && oldest != key
    {
        guard.map.remove(&oldest);
    }
    Ok(prepared)
}

/// Routing decision for one loader present, as a pure function so the
/// full truth table is unit-testable without a GPU or a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentRoute {
    /// A texture observer is installed and a pending retained texture
    /// matches this frame's extent: invoke the texture observer and
    /// send no pixel bytes for this frame.
    Texture,
    /// A window observer (pixel, or texture without a usable pending
    /// texture) is installed: the historical pixel path, unchanged.
    Pixels,
    /// No window observer: the headless verification path below.
    HeadlessVerify,
}

/// Parse `XENORA_RENDER_SCALE`: only a finite value in `[0.5, 1.0)` enables
/// scaling. Unset, unparsable, non-finite, `< 0.5`, or `>= 1.0` is off, and
/// off is byte-identical to the historical full-resolution behavior.
pub fn parse_render_scale_value(raw: Option<&str>) -> Option<f32> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<f32>()
        .ok()
        .filter(|value| value.is_finite() && (0.5..1.0).contains(value))
}

/// The opt-in render scale from the environment, read once at install.
pub fn render_scale_from_env() -> Option<f32> {
    parse_render_scale_value(std::env::var("XENORA_RENDER_SCALE").ok().as_deref())
}

/// Decision for one retained-target draw under opt-in render scaling.
/// `Some(scaled_extent)` only when every gate passes; any refusal falls back
/// to the unscaled draw, unchanged.
///
/// Gates, and the proxy limits that remain:
///
/// - Present-bound classification is a proxy: the runner cannot prove at
///   draw time that a handle's only consumer is presentation, so a handle
///   counts as present-bound only once the presenter closure has recorded
///   it (`present_bound`): either as the presented handle on the
///   single-handle present route, or — for multi-plane presents, which
///   pass no single handle — via consume-once pending frame produced
///   since the previous present whose extent matches the presented frame
///   (see `pending_frame_matches_present_extent`). First frames before any
///   present therefore stay unscaled. The pending-frame leg is weaker
///   evidence (last retained draw of the presented frame, extent-matched)
///   than an explicit presented handle; both remain proxies. A handle
///   that is later sampled, copied/resolved, or read back synchronously
///   for a non-present purpose cannot be distinguished at draw time from
///   the loader's own present-time resolve of the same token; such a
///   consumer would observe the guest token, which a scaled draw does not
///   update. That residual risk is why scaling additionally requires the
///   texture-observer route below.
/// - A pixel observer disables scaling entirely: it consumes full-resolution
///   bytes. Headless verification (no texture observer) likewise refuses,
///   because that route synchronously readback-verifies full frames.
/// - Depth is admitted only when representable at the scaled extent:
///   `depth_compatible` is computed by the caller from the actual depth
///   attachment (single-sample Depth32Float_Stencil8 whose extent equals
///   the color viewport; the loader's guest-DSV and synthesized-depth
///   paths already only hand over tokens of exactly the viewport extent).
///   A compatible draw renders into a cached scaled depth token (see
///   `ScaledDepthEntry`) with the draw's depth/stencil state, and guest
///   depth clears are mirrored onto that token. Depth of any other
///   format/sample count, or not matching the color extent, refuses:
///   there is no scaled counterpart for it. Residual: only clears that
///   execute through the runner's PhoenixV18 clear closure are mirrored;
///   a depth token written by any other means is not observed.
/// - Multi-target draws, non-RGBA8 targets (the texture-observer publish
///   path is RGBA8-only), and multi-sample tokens refuse. Multi-target
///   retained draws do not exist on this path (the non-empty
///   `additional` branch returns earlier through the bytes-in/out
///   renderer), so `single_target` is defense in depth. An MSAA token
///   would need a same-sample scaled allocation plus a resolve to the
///   single-sample texture the observer publishes; no such texture is
///   representable with the single-sample scaled proxy allocation.
#[allow(clippy::too_many_arguments)]
fn scaled_retained_extent(
    scale: Option<f32>,
    extent: (usize, usize),
    present_bound: bool,
    depth_compatible: bool,
    single_target: bool,
    color_is_rgba8: bool,
    single_sample: bool,
    has_pixel_observer: bool,
    has_texture_observer: bool,
) -> Option<(usize, usize)> {
    if !present_bound
        || !depth_compatible
        || !single_target
        || !color_is_rgba8
        || !single_sample
        || has_pixel_observer
        || !has_texture_observer
    {
        return None;
    }
    NativeCompute::scaled_render_extent([extent.0, extent.1], scale?)
        .map(|[width, height]| (width, height))
}

/// One cached scaled counterpart of a guest depth token, plus the last
/// guest clear mirrored onto the source. Keyed by the source texture's
/// identity (`scaled_depth_key`); `source` is held weakly so a freed
/// source token (and a later texture reusing its address) can never
/// inherit a stale scaled entry. `scaled` is allocated lazily on the
/// first scaled draw against the source; until then the entry only
/// records clears so that first allocation starts from the guest's
/// cleared depth/stencil values instead of a default.
struct ScaledDepthEntry {
    source: std::sync::Weak<dyn std::any::Any + Send + Sync>,
    scaled_extent: [usize; 2],
    scaled: Option<Arc<xenora_metal::resources::PhoenixV16Msaa>>,
    clear_depth: Option<f32>,
    clear_stencil: Option<u8>,
}

type ScaledDepthTokens = Arc<Mutex<HashMap<usize, ScaledDepthEntry>>>;

/// Identity of a depth token for the scaled-depth cache: the retained
/// `MTLTexture` object pointer (thin, unlike the fat `Arc<dyn Any>`
/// token pointer). Only meaningful together with the weak-source
/// liveness check in `scaled_depth_entry_matches`.
fn scaled_depth_key(token: &xenora_metal::resources::PhoenixV16Msaa) -> usize {
    objc2::rc::Retained::as_ptr(token.texture()) as usize
}

fn scaled_depth_entry_matches(
    entry: &ScaledDepthEntry,
    source: &xenora_loader::graphics::PhoenixV16MsaaToken,
) -> bool {
    entry
        .source
        .upgrade()
        .is_some_and(|live| Arc::ptr_eq(source, &live))
}

/// Record a guest depth/stencil clear on the source token and mirror it
/// onto the cached scaled token when one exists. Best effort for the
/// mirror: a failed scaled clear evicts the entry so the next scaled
/// draw reallocates (and clears to the recorded values) instead of
/// trusting a token whose contents are unknown.
fn mirror_scaled_depth_clear(
    tokens: &ScaledDepthTokens,
    gpu: &NativeCompute,
    source_token: &xenora_loader::graphics::PhoenixV16MsaaToken,
    source: &xenora_metal::resources::PhoenixV16Msaa,
    depth: Option<f32>,
    stencil: Option<u8>,
    scale: f32,
) {
    use objc2_metal::MTLTexture as _;
    if depth.is_none() && stencil.is_none() {
        return;
    }
    let key = scaled_depth_key(source);
    let texture = source.texture();
    let scaled_extent =
        NativeCompute::scaled_render_extent([texture.width(), texture.height()], scale)
            .unwrap_or([0, 0]);
    let scaled = {
        let mut map = tokens.lock().unwrap_or_else(PoisonError::into_inner);
        if !map.contains_key(&key) {
            map.retain(|_, entry| entry.source.upgrade().is_some());
            map.insert(
                key,
                ScaledDepthEntry {
                    source: Arc::downgrade(source_token),
                    scaled_extent,
                    scaled: None,
                    clear_depth: None,
                    clear_stencil: None,
                },
            );
        }
        let entry = map.get_mut(&key).expect("scaled depth entry just inserted");
        if !scaled_depth_entry_matches(entry, source_token) || entry.scaled_extent != scaled_extent
        {
            *entry = ScaledDepthEntry {
                source: Arc::downgrade(source_token),
                scaled_extent,
                scaled: None,
                clear_depth: None,
                clear_stencil: None,
            };
        }
        if let Some(value) = depth {
            entry.clear_depth = Some(value);
        }
        if let Some(value) = stencil {
            entry.clear_stencil = Some(value);
        }
        entry.scaled.clone()
    };
    if let Some(scaled) = scaled
        && gpu
            .phoenix_v18_clear_msaa(&scaled, None, depth, stencil)
            .is_err()
    {
        tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
    }
}

/// The cached scaled depth token for `source` at the scaled extent,
/// allocating (single-sample Depth32Float_Stencil8) and clearing it to
/// the last mirrored guest clear values (default depth 1.0 / stencil 0,
/// matching the loader's synthesized-depth creation clear) on first
/// use. `None` on allocation/clear failure: the caller falls back to
/// the unscaled draw.
fn scaled_depth_token_for(
    tokens: &ScaledDepthTokens,
    gpu: &NativeCompute,
    source_token: &xenora_loader::graphics::PhoenixV16MsaaToken,
    source: &xenora_metal::resources::PhoenixV16Msaa,
    scaled_w: usize,
    scaled_h: usize,
) -> Option<Arc<xenora_metal::resources::PhoenixV16Msaa>> {
    let key = scaled_depth_key(source);
    {
        let map = tokens.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get(&key)
            && scaled_depth_entry_matches(entry, source_token)
            && entry.scaled_extent == [scaled_w, scaled_h]
            && let Some(scaled) = &entry.scaled
        {
            return Some(Arc::clone(scaled));
        }
    }
    let bytes = scaled_w.checked_mul(scaled_h)?.checked_mul(8)?;
    let allocated = Arc::new(
        gpu.phoenix_v370_place_typed(scaled_w, scaled_h, 1, true, bytes, None, 20, 1)
            .ok()?,
    );
    let (clear_depth, clear_stencil) = {
        let mut map = tokens.lock().unwrap_or_else(PoisonError::into_inner);
        if !map.contains_key(&key) {
            map.retain(|_, entry| entry.source.upgrade().is_some());
        }
        let entry = map.entry(key).or_insert_with(|| ScaledDepthEntry {
            source: Arc::downgrade(source_token),
            scaled_extent: [scaled_w, scaled_h],
            scaled: None,
            clear_depth: None,
            clear_stencil: None,
        });
        if !scaled_depth_entry_matches(entry, source_token)
            || entry.scaled_extent != [scaled_w, scaled_h]
        {
            *entry = ScaledDepthEntry {
                source: Arc::downgrade(source_token),
                scaled_extent: [scaled_w, scaled_h],
                scaled: None,
                clear_depth: None,
                clear_stencil: None,
            };
        }
        (
            entry.clear_depth.unwrap_or(1.0),
            entry.clear_stencil.unwrap_or(0),
        )
    };
    gpu.phoenix_v18_clear_msaa(&allocated, None, Some(clear_depth), Some(clear_stencil))
        .ok()?;
    {
        let mut map = tokens.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&key)
            && scaled_depth_entry_matches(entry, source_token)
            && entry.scaled_extent == [scaled_w, scaled_h]
        {
            entry.scaled = Some(Arc::clone(&allocated));
        }
    }
    Some(allocated)
}

/// Whether a pending frame produced since the previous present can be
/// the frame just presented: its extent is the presented extent, or the
/// scaled extent of it. Used only to learn present-bound handles on
/// multi-plane presents, which pass no single handle to the presenter.
fn pending_frame_matches_present_extent(
    pending_extent: (usize, usize),
    frame_extent: (usize, usize),
    scale: f32,
) -> bool {
    pending_extent == frame_extent
        || NativeCompute::scaled_render_extent([frame_extent.0, frame_extent.1], scale)
            == Some([pending_extent.0, pending_extent.1])
}

/// Whether native fence signals must be host-waited synchronously.
/// Only the headless verification path (no window observer of either
/// kind) publishes completed frame evidence synchronously; a window
/// consumes asynchronous submissions and must not stall the guest on
/// each queue signal. Installing a texture observer alongside the
/// existing pixel observer therefore does not flip this: it was
/// already `false` for the pixel-only window path and stays `false`.
fn synchronous_fences_for(has_pixel_observer: bool, has_texture_observer: bool) -> bool {
    !has_pixel_observer && !has_texture_observer
}

fn present_route(
    has_pixel_observer: bool,
    has_texture_observer: bool,
    pending_extent: Option<(usize, usize)>,
    frame_extent: (usize, usize),
) -> PresentRoute {
    if has_texture_observer && pending_extent == Some(frame_extent) {
        return PresentRoute::Texture;
    }
    if has_pixel_observer || has_texture_observer {
        return PresentRoute::Pixels;
    }
    PresentRoute::HeadlessVerify
}

/// FNV-1a hash, varied flag and non-black RGB texel count for the
/// presenter-seam trace below — the same hash shape the loader uses
/// for its sampled frame/plane lines (`present_plane_content_hash`
/// in xenora-loader's presentation.rs, not re-exported here), plus
/// the black-texel count a hash alone cannot give. Only computed
/// when the trace gate passes (first eight presents, then every
/// 120th), never unconditionally.
/// Seam-trace gate: enabled unless `XENORA_PRESENT_SEAM=0`. Default on
/// preserves the hash evidence; the byte-serial hash costs tens of ms
/// per call at 4K on the guest present thread, so steady-FPS runs can
/// disable it without recompiling.
fn present_seam_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("XENORA_PRESENT_SEAM").as_deref() != Some("0".as_ref()))
}

fn present_seam_content_stats(pixels: &[u8]) -> (u64, bool, usize) {
    xenora_loader::graphics::present_plane_content_stats(pixels)
}

/// Whether a present at `sequence` (the loader present numbering the
/// seam trace uses) is eligible for a pixel dump: the first eight
/// presents plus exactly seq 120 as a late reference frame. Deliberately
/// not the trace's every‑120th gate — dumps are evidence files for the
/// early splash window, not a sampled series.
fn present_dump_sequence(sequence: u64) -> bool {
    sequence <= 8 || sequence == 120
}

/// Keep at most four distinct late samples even when the window is offscreen.
/// The source is the loader's pixel packet, not the composited desktop.
#[derive(Default)]
struct LateSamples(Vec<u64>);

impl LateSamples {
    fn admit(&mut self, hash: u64, varied: bool, nonblack: usize) -> bool {
        if !varied || nonblack == 0 || self.0.len() >= 4 || self.0.contains(&hash) {
            return false;
        }
        self.0.push(hash);
        true
    }
}

fn late_sample_dir(hash: u64, varied: bool, nonblack: usize) -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    static SAMPLES: std::sync::Mutex<LateSamples> =
        std::sync::Mutex::new(LateSamples(Vec::new()));
    let dir = DIR.get_or_init(|| {
        present_dump_dir_from_env(std::env::var_os("XENORA_LATE_FRAME_DIR").as_deref())
            .filter(|path| path.is_absolute())
    }).as_ref()?;
    SAMPLES.lock().ok()?.admit(hash, varied, nonblack).then_some(dir)
}

/// Parse the `XENORA_DUMP_PRESENT_FRAMES` directory value: unset or
/// empty disables dumping entirely; anything else is the directory
/// dumps are written into (created on first dump). Pure so the
/// env-unset contract is unit-testable without mutating process env.
fn present_dump_dir_from_env(value: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let value = value?;
    if value.is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

/// The dump directory from the process environment, read once and
/// cached: `None` (unset/empty) means the seam behaves byte-for-byte
/// as before this instrumentation existed.
fn present_dump_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        present_dump_dir_from_env(std::env::var_os("XENORA_DUMP_PRESENT_FRAMES").as_deref())
    })
    .as_ref()
}

/// Write one present's RGBA8 `pixels` to `<dir>/present-seq<sequence>.ppm`
/// as binary P6 (header `P6\n<width> <height>\n255\n`, then RGB texels
/// with alpha stripped). Row order is exactly the `pixels` order —
/// top-to-bottom as stored, no flip, no scale, no conversion — so a
/// PPM→PNG conversion downstream reads the presented bytes as-is.
/// Fails (writing nothing presented-changing; the caller logs and
/// presents on unchanged) when the extent is zero or
/// `pixels.len() != width * height * 4`.
fn write_present_dump_ppm(
    dir: &std::path::Path,
    sequence: u64,
    pixels: &[u8],
    width: usize,
    height: usize,
) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let expected = width
        .checked_mul(height)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "present dump extent overflow",
            )
        })?;
    if width == 0 || height == 0 || pixels.len() != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "present dump extent {width}x{height} does not match {} pixel bytes",
                pixels.len()
            ),
        ));
    }
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("present-seq{sequence}.ppm"));
    let mut file = std::io::BufWriter::new(std::fs::File::create(&path)?);
    file.write_all(format!("P6\n{width} {height}\n255\n").as_bytes())?;
    // One reusable row buffer: strip alpha row by row in stored order.
    let mut row_rgb = Vec::with_capacity(width * 3);
    for row in pixels.chunks_exact(width * 4) {
        row_rgb.clear();
        for texel in row.chunks_exact(4) {
            row_rgb.extend_from_slice(&texel[..3]);
        }
        file.write_all(&row_rgb)?;
    }
    file.flush()?;
    Ok(path)
}

/// Bytes per `getBytes` call in [`read_present_texture_rgba8_pooled`]:
/// one 16 KiB page, the chunk bound AeroUp/scarlettmac-native #79 found
/// for texture-memory reads. Honest scope note: that PR's mechanism
/// (a large `mach_vm_read_overwrite` into a page-aligned buffer swaps a
/// copy object into the buffer's address-map place, so later touches
/// fault page by page) does not arise for `MTLTexture` `getBytes` or
/// for the resident `&[u8]` guest slices hashed elsewhere in this
/// file; chunking here only bounds each call to a page-sized region.
/// The #82 half transfers directly, and is the point of the pool: a
/// pooled buffer that a read overwrites in full must keep its
/// capacity and bytes between frames instead of being cleared to
/// zero-length and re-faulted (fresh allocation) or memset on every
/// checkout. `getBytes` writes every byte of the extent below, so the
/// previous frame's bytes left in the pooled allocation are never
/// observable through the returned slice.
const PRESENT_READBACK_CHUNK_BYTES: usize = 16 * 1024;

/// Rows in the next readback chunk: the most whole rows that fit in
/// [`PRESENT_READBACK_CHUNK_BYTES`], at least one (a single row wider
/// than the bound still reads as one call), never more than remain.
fn present_readback_chunk_rows(row_bytes: usize, rows_remaining: usize) -> usize {
    if row_bytes == 0 {
        return rows_remaining;
    }
    (PRESENT_READBACK_CHUNK_BYTES / row_bytes)
        .max(1)
        .min(rows_remaining)
}

/// Check out `byte_len` bytes of spare capacity from a pooled readback
/// buffer for a read that overwrites every byte. `clear()` resets only
/// the length — capacity and the previous frame's bytes stay in the
/// allocation, un-zeroed (#82) — and capacity grows only when the new
/// extent needs more than any extent seen so far.
fn prepare_pooled_readback(
    pool: &mut Vec<u8>,
    byte_len: usize,
) -> &mut [std::mem::MaybeUninit<u8>] {
    pool.clear();
    if pool.capacity() < byte_len {
        pool.reserve(byte_len);
    }
    &mut pool.spare_capacity_mut()[..byte_len]
}

/// Read a completed headless-present texture into the pooled buffer,
/// at most one 16 KiB page of rows per `getBytes` call; on success
/// `pool` holds exactly `width * height * 4` tightly packed RGBA8
/// bytes. The validation mirrors `MetalPresenter::read_texture_rgba8`
/// in xenora-metal (same extent bound via
/// [`xenora_metal::MAX_PRESENT_DIMENSION`] and the same shared,
/// single-sample, single-level RGBA8Unorm 2D contract) — keep the two
/// in sync; this reader exists only so the allocation can be pooled
/// across frames, which the xenora-metal helper cannot offer.
///
/// # Safety
/// As for `MetalPresenter::read_texture_rgba8`: every GPU write to
/// `texture` must have completed and no CPU/GPU access may modify it
/// during the read. `getBytes` initializes every byte of the extent,
/// which is what makes the pooled buffer's set-length sound.
unsafe fn read_present_texture_rgba8_pooled(
    pool: &mut Vec<u8>,
    texture: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLTexture>,
    width: usize,
    height: usize,
) -> Result<(), GraphicsError> {
    use objc2_metal::{
        MTLPixelFormat, MTLResource as _, MTLStorageMode, MTLTexture as _, MTLTextureType,
    };
    if width == 0
        || height == 0
        || width > xenora_metal::MAX_PRESENT_DIMENSION
        || height > xenora_metal::MAX_PRESENT_DIMENSION
        || texture.width() != width
        || texture.height() != height
        || texture.pixelFormat() != MTLPixelFormat::RGBA8Unorm
        || texture.storageMode() != MTLStorageMode::Shared
        || texture.textureType() != MTLTextureType::Type2D
        || texture.sampleCount() != 1
        || texture.arrayLength() != 1
        || texture.depth() != 1
        || texture.mipmapLevelCount() != 1
        || texture.isFramebufferOnly()
    {
        return Err(backend_error(
            "pooled presentation readback: expected a shared, single-sample RGBA8 2D texture of the exact extent",
        ));
    }
    // Bounded by the extent validation above (<= 4096 x 4096).
    let byte_len = width * height * 4;
    let row_bytes = width * 4;
    let base = prepare_pooled_readback(pool, byte_len).as_mut_ptr();
    let mut start_row = 0;
    while start_row < height {
        let rows = present_readback_chunk_rows(row_bytes, height - start_row);
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin {
                x: 0,
                y: start_row,
                z: 0,
            },
            size: objc2_metal::MTLSize {
                width,
                height: rows,
                depth: 1,
            },
        };
        let dest: std::ptr::NonNull<std::ffi::c_void> =
            std::ptr::NonNull::new(unsafe { base.add(start_row * row_bytes).cast() })
                .expect("pooled readback allocation is non-null");
        // SAFETY: `dest` points into the pooled allocation at this
        // chunk's row offset, which holds `rows * row_bytes` bytes;
        // rows are tightly packed, so `getBytes` initializes exactly
        // that chunk, and the chunks tile the whole extent.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(dest, row_bytes, region, 0);
        }
        start_row += rows;
    }
    // SAFETY: the chunks above wrote every byte of `width * height * 4`.
    unsafe { pool.set_len(byte_len) };
    Ok(())
}

/// Mutex-serialized retained-draw queue slot. The queue's pending
/// draws hold `Retained<dyn MTLCommandBuffer>` etc., which are not
/// auto Send/Sync in objc2; every access here is serialized by this
/// mutex, and `NativeCompute` is already shared across threads by the
/// PSO prewarm pool, so sharing the slot itself is sound.
struct RetainedQueueSlot(Mutex<Option<xenora_metal::RetainedDrawQueue<'static>>>);

// SAFETY: all access to the inner queue goes through the mutex above;
// the queue is never touched unlocked, and dropping it (which finishes
// pending draws) happens under the same lock or at slot destruction.
unsafe impl Send for RetainedQueueSlot {}
unsafe impl Sync for RetainedQueueSlot {}

impl RetainedQueueSlot {
    fn new() -> Self {
        Self(Mutex::new(None))
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<xenora_metal::RetainedDrawQueue<'static>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Submit one checked retained-target draw through the shared
/// [`xenora_metal::RetainedDrawQueue`] (depth 2) instead of waiting for
/// GPU completion inline.
///
/// Retirement policy (frame boundaries): completed draws are polled
/// non-blocking before and after each submit (`retire_completed`); when
/// the queue is full or the target is still in flight, the oldest draw
/// is waited on, surfacing its deferred error in FIFO order before the
/// new submit proceeds. A present encoded later on the same command
/// queue is ordered after this draw by the queue itself, so publishing
/// the pending texture frame right after submit stays correct; the
/// target is never host-read or rewritten while in flight (the wait
/// above enforces that for same-target draws).
#[allow(clippy::too_many_arguments)]
fn submit_retained_queued(
    slot: &RetainedQueueSlot,
    gpu: &Arc<NativeCompute>,
    prepared: &PreparedRenderPipeline,
    root_packet: &[u8],
    indices: Option<(&[u32], u32)>,
    vertex_count: u32,
    extent: [usize; 2],
    blend: [f32; 4],
    depth: Option<(
        &xenora_metal::resources::PhoenixV16Msaa,
        xenora_metal::DepthState,
    )>,
    stencil: Option<([u32; 7], u32)>,
    target: &xenora_metal::resources::PhoenixV16Msaa,
) -> Result<(), GraphicsError> {
    let mut guard = slot.lock();
    let queue = match guard.as_mut() {
        Some(queue) => queue,
        None => {
            let created =
                NativeCompute::retained_draw_queue_from_arc(gpu, 2).map_err(backend_error)?;
            guard.insert(created)
        }
    };
    queue.retire_completed().map_err(backend_error)?;
    while queue.is_full() || queue.target_in_flight(target).map_err(backend_error)? {
        queue.wait_oldest().map_err(backend_error)?;
    }
    queue
        .submit_with_depth_and_stencil(
            prepared,
            MetalBufferStream {
                slot: 0,
                bytes: root_packet,
            },
            indices,
            vertex_count,
            extent,
            xenora_shader::phoenix_v36_graphics::FAULT_SLOT,
            blend,
            depth,
            stencil,
            target,
        )
        .map_err(backend_error)?;
    queue.retire_completed().map_err(backend_error)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresentationConfig {
    pub resolution: PresentationResolution,
    pub fullscreen: bool,
    pub explicit_output_resolution: bool,
    pub metalfx: MetalFxMode,
}

/// Number of binary-archive shards attached for a hosted guest session.
///
/// Sixty-four (the attached-archive policy bound in `xenora-metal`)
/// quadruples the 16-shard total capacity under the per-shard
/// 64 MiB file bound (1 GiB to 4 GiB): at wr114 scale one 16-way shard
/// lineage accumulated gigabytes of harvested functions and every save
/// of it was refused, so nothing persisted. The on-disk format is
/// unchanged (`shard-NN.metallib` files, same load path): shard
/// selection is `hash % shard_count`, so the sixteen pre-existing
/// files still load as shards 0..16 and roughly a quarter of their
/// entries (those whose hash modulo 64 equals their modulo 16) still
/// hit on the first run at the new count; the rest recompile once and
/// re-harvest into the wider distribution. Shards 16..64 are created
/// on first save.
const BINARY_ARCHIVE_SHARDS: usize = 64;

/// Whether a session save attempt is due at `recorded` harvested
/// functions, given the last successful save and the last attempt
/// (successful or not) at their respective recorded counts.
///
/// Exactly-once per recorded epoch: an attempt records its epoch
/// before calling Metal, so `finish` followed by `Drop` (or a second
/// `finish`) cannot serialize the same archive objects twice -- the
/// wr114 double-serialize, where a failed finish save left
/// `last_saved` unchanged and `Drop` retried into the
/// already-serialized latch. A failed attempt is terminal for the
/// session (`terminal_failed`): the objects it latched can never be
/// serialized again, and `save_binary_archives` stops at the first
/// failing shard, so a retry could only fail again at the same shard
/// without ever reaching the later ones. A later attempt is due only
/// when more functions were recorded after the last attempt.
///
/// Periodic in-Metal saves do not consume this guard: a collected
/// render periodic save replaces the shard object in place and clears
/// its serialized latch (`apply_completed_periodic_save` in
/// xenora-metal), and a still-pending one is flushed by
/// `save_to_path` itself, so a due finish save serializes a fresh
/// replacement object, never the already-serialized one. The
/// generation tracked here is the folded `recorded_functions` total,
/// which stays monotonic across those replacements.
fn archive_save_attempt_due(
    recorded: u64,
    last_saved: u64,
    last_attempted: u64,
    terminal_failed: bool,
) -> bool {
    !terminal_failed && recorded > last_saved.max(last_attempted)
}

/// Host session owning the sharded Metal binary archives attached to one
/// `NativeCompute` device.
///
/// Opening is fail-open: every error path logs `[binary-archive] disabled: …`
/// and returns `None`, leaving guest execution on the ordinary compile-from-
/// source path completely unaffected. `XENORA_BINARY_ARCHIVE=0` disables
/// silently (explicit opt-out).
///
/// `finish` is idempotent: the first call saves-if-dirty, writes the
/// drawn-pipelines summary (`drawn-summary.txt` beside the drawn manifest,
/// see `write_drawn_summary`), and prints the one stats line; later calls
/// still save-if-dirty and refresh the summary (in case more was recorded
/// after the first finish) but do not re-print stats. `Drop` saves and
/// writes the summary only when no successful summary write happened and
/// the session saw GPU activity, never prints stats, and never panics by
/// construction: every lock is poison-recovered with `into_inner`
/// (matching the Metal backend), and the Metal calls used return
/// `Result`/`()` instead of panicking.
pub struct BinaryArchiveSession {
    gpu: Arc<NativeCompute>,
    shard_paths: Vec<PathBuf>,
    summary_path: PathBuf,
    summary_written: AtomicBool,
    last_saved_recorded: Mutex<u64>,
    /// Recorded-functions epoch of the last save attempt, successful
    /// or not; set before the Metal save runs (see
    /// `archive_save_attempt_due`).
    last_attempted_recorded: Mutex<u64>,
    /// Latched when a save attempt fails: no further attempt is made
    /// this session (see `archive_save_attempt_due`).
    save_failed_terminal: AtomicBool,
    /// Serializes `save_if_dirty` callers (`finish` vs `Drop`, possibly
    /// from different threads) so the attempt decision and the Metal
    /// save are one exactly-once step.
    save_lock: Mutex<()>,
    finished: AtomicBool,
}

impl BinaryArchiveSession {
    /// Open and attach `BINARY_ARCHIVE_SHARDS` shards on `gpu`, or return
    /// `None` (fail-open) when disabled or any step fails.
    pub fn open(gpu: &Arc<NativeCompute>) -> Option<Self> {
        if std::env::var_os("XENORA_BINARY_ARCHIVE").is_some_and(|value| value == "0") {
            return None;
        }
        let legacy_archive_dir: Option<PathBuf> = if std::env::var_os("XENORA_BINARY_ARCHIVE_DIR")
            .is_none()
        {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .and_then(|home| {
                    if !home.is_absolute() {
                        return None;
                    }
                    let cache = xenora_loader::output_path::macos_cache_directory(&home).ok()?;
                    Some(
                        cache
                            .join("metal-binary-archives")
                            .join(binary_archive_identity_dir(
                                &gpu.device_name(),
                                xenora_metal::macos_version(),
                                gpu.device_memory_snapshot().highest_known_apple_family,
                                xenora_metal::archive::current_shader_validation(),
                            )),
                    )
                })
        } else {
            None
        };
        let dir = match std::env::var_os("XENORA_BINARY_ARCHIVE_DIR") {
            Some(raw) => {
                let dir = PathBuf::from(raw);
                if !dir.is_absolute() {
                    eprintln!(
                        "[binary-archive] disabled: XENORA_BINARY_ARCHIVE_DIR must be absolute (got {})",
                        dir.display()
                    );
                    return None;
                }
                dir
            }
            None => {
                let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
                    eprintln!("[binary-archive] disabled: HOME is not set");
                    return None;
                };
                if !home.is_absolute() {
                    eprintln!("[binary-archive] disabled: HOME must be absolute");
                    return None;
                }
                let shader_validation = xenora_metal::archive::current_shader_validation();
                home.join("Documents")
                    .join("Xenora")
                    .join("ExampleGame")
                    .join("pso-cache")
                    .join(binary_archive_identity_dir(
                        &gpu.device_name(),
                        xenora_metal::macos_version(),
                        gpu.device_memory_snapshot().highest_known_apple_family,
                        shader_validation,
                    ))
            }
        };
        if let Err(error) = std::fs::create_dir_all(&dir) {
            eprintln!(
                "[binary-archive] disabled: cannot create {}: {error}",
                dir.display()
            );
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Best-effort: the cache namespace is private to this user.
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        if let Some(legacy) = &legacy_archive_dir {
            let has_shards = std::fs::read_dir(&dir)
                .map(|mut entries| {
                    entries.any(|entry| {
                        entry
                            .map(|entry| {
                                entry
                                    .path()
                                    .extension()
                                    .is_some_and(|ext| ext == "metallib")
                            })
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if !has_shards && legacy.is_dir() {
                let mut copied = 0u32;
                if let Ok(entries) = std::fs::read_dir(legacy) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().is_some_and(|ext| ext == "metallib")
                            && std::fs::copy(&path, dir.join(entry.file_name())).is_ok()
                        {
                            copied += 1;
                        }
                    }
                }
                if copied > 0 {
                    eprintln!(
                        "[binary-archive] migrated {copied} shard(s) from {} to {}",
                        legacy.display(),
                        dir.display()
                    );
                }
            }
        }
        let shard_paths: Vec<PathBuf> = shard_file_names(BINARY_ARCHIVE_SHARDS)
            .iter()
            .map(|name| dir.join(name))
            .collect();
        log_phase_footprint("binary-archive-before-attach");
        if let Err(error) = gpu.attach_binary_archives_from_paths(&shard_paths) {
            eprintln!("[binary-archive] disabled: {error}");
            return None;
        }
        let device = Arc::downgrade(gpu);
        if let Err(error) = std::thread::Builder::new()
            .name("archive-expiry".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    let Some(device) = device.upgrade() else {
                        break;
                    };
                    device.trim_binary_archives(false);
                }
            })
        {
            eprintln!("[binary-archive] idle expiry unavailable: {error}");
        }
        log_phase_footprint("binary-archive-attach");
        gpu.enable_drawn_pipeline_manifest(dir.join("drawn-pipelines.txt"));
        let summary_path = dir.join("drawn-summary.txt");
        Self::log_previous_drawn_summary(&summary_path);
        if std::env::var_os("XENORA_BINARY_ARCHIVE_STRICT").is_some_and(|value| value == "1") {
            gpu.set_fail_on_binary_archive_miss(true);
            eprintln!("[binary-archive] strict: fail-on-binary-archive-miss enabled");
        }
        Some(Self {
            gpu: Arc::clone(gpu),
            shard_paths,
            summary_path,
            summary_written: AtomicBool::new(false),
            last_saved_recorded: Mutex::new(0),
            last_attempted_recorded: Mutex::new(0),
            save_failed_terminal: AtomicBool::new(false),
            save_lock: Mutex::new(()),
            finished: AtomicBool::new(false),
        })
    }

    /// Save every shard when functions were recorded since the last
    /// save attempt. Exactly-once per recorded epoch across `finish`
    /// and `Drop` (see `archive_save_attempt_due`); the periodic
    /// in-metal autosaves are unaffected and remain the crash-loss
    /// bound during the run. Logs the outcome; never propagates an
    /// error to the guest.
    fn save_if_dirty(&self) {
        // Same kill-switch as metal autosave: XENORA_BINARY_ARCHIVE_AUTOSAVE=0
        // skips finish-time serialization too (Metal archiver crash bisect).
        if std::env::var("XENORA_BINARY_ARCHIVE_AUTOSAVE").as_deref() == Ok("0") {
            return;
        }
        // Held across the decision and the Metal save so concurrent
        // `finish`/`Drop` callers cannot both pass the due check and
        // serialize the same objects twice.
        let _save_guard = self
            .save_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let stats = self.gpu.binary_archive_stats();
        let recorded = stats.map(|stats| stats.recorded_functions).unwrap_or(0);
        let prior_save_count = stats.map(|stats| stats.save_count).unwrap_or(0);
        let last_saved = *self
            .last_saved_recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let last_attempted = *self
            .last_attempted_recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !archive_save_attempt_due(
            recorded,
            last_saved,
            last_attempted,
            self.save_failed_terminal.load(Ordering::SeqCst),
        ) {
            return;
        }
        // Record the attempt before calling Metal: whatever the
        // outcome, this recorded epoch is never attempted again.
        *self
            .last_attempted_recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = recorded;
        match self.gpu.save_binary_archives(&self.shard_paths) {
            Ok(saved) => {
                let bytes = saved
                    .iter()
                    .fold(0u64, |total, count| total.saturating_add(*count));
                eprintln!(
                    "[binary-archive] saved {} shards ({} bytes) recorded_functions={recorded} prior_save_count={prior_save_count}",
                    saved.len(),
                    bytes
                );
                *self
                    .last_saved_recorded
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = recorded;
            }
            Err(error) => {
                self.save_failed_terminal.store(true, Ordering::SeqCst);
                eprintln!(
                    "[binary-archive] save failed: {error} \
                     (not retrying this session: a serialized archive object cannot be serialized again)"
                );
            }
        }
    }

    /// Logs the previous run's drawn-summary counts (the `key=value`
    /// header lines) when a summary from an earlier run is present.
    /// Silent when absent or unparseable; fail-open like the rest of the
    /// session. Only the header is read (bounded lines), never the hash
    /// lists.
    fn log_previous_drawn_summary(summary_path: &std::path::Path) {
        use std::io::BufRead as _;
        let Ok(file) = std::fs::File::open(summary_path) else {
            return;
        };
        let mut drawn = None;
        let mut prepared = None;
        let mut undrawn = None;
        for line in std::io::BufReader::new(file).lines().take(32) {
            let Ok(line) = line else { break };
            if let Some(value) = line.strip_prefix("drawn_pipelines=") {
                drawn = value.trim().parse::<u64>().ok();
            } else if let Some(value) = line.strip_prefix("prepared_pipelines=") {
                prepared = value.trim().parse::<u64>().ok();
            } else if let Some(value) = line.strip_prefix("undrawn_pipelines=") {
                undrawn = value.trim().parse::<u64>().ok();
            }
            if drawn.is_some() && prepared.is_some() && undrawn.is_some() {
                break;
            }
        }
        if let (Some(drawn), Some(prepared), Some(undrawn)) = (drawn, prepared, undrawn) {
            eprintln!(
                "[binary-archive] previous drawn-summary drawn_pipelines={drawn} prepared_pipelines={prepared} undrawn_pipelines={undrawn} path={}",
                summary_path.display()
            );
        }
    }

    /// Writes the drawn-pipelines summary snapshot (`drawn-summary.txt`
    /// in the archive directory, beside `drawn-pipelines.txt`): the
    /// drawn/prepared/undrawn counts, the exact prepared-but-never-drawn
    /// hash set (residency candidates for a later warm-up: a boot
    /// enumeration prepares far more pipelines than any run draws from),
    /// then one `drawn <hash>` line per drawn pipeline. Replaced
    /// atomically (temporary beside the target, then rename) so the
    /// previous run's summary stays readable until the new one is
    /// complete. Plain file IO, so the `XENORA_BINARY_ARCHIVE_AUTOSAVE=0`
    /// Metal-serialization kill-switch does not skip it. Fail-open: logs
    /// and returns `false` on error. Returns whether it was written.
    fn write_drawn_summary(&self) -> bool {
        let drawn = self.gpu.drawn_pipeline_key_hashes();
        let prepared_unique: std::collections::BTreeSet<u64> = self
            .gpu
            .prepared_pipeline_key_hashes()
            .into_iter()
            .collect();
        let undrawn: Vec<u64> = prepared_unique.difference(&drawn).copied().collect();
        let aggregate = self.gpu.binary_archive_stats();
        let opened_existing = self
            .gpu
            .binary_archives_stats()
            .iter()
            .any(|stats| stats.opened_existing);
        let mut text = format!(
            "# drawn-pipelines summary (one run, overwritten at finish)\n# device={}\nshards={}\nopened_existing={opened_existing}\ncompute_lookups={}\nrender_lookups={}\nrecorded_functions={}\ndrawn_pipelines={}\nprepared_pipelines={}\nprepared_unique_pipelines={}\nundrawn_pipelines={}\ndrawn_not_prepared={}\n# residency candidates: prepared but never drawn this run\n",
            self.gpu.device_name(),
            self.shard_paths.len(),
            aggregate.map(|stats| stats.archive_lookups).unwrap_or(0),
            aggregate.map(|stats| stats.render_lookups).unwrap_or(0),
            aggregate.map(|stats| stats.recorded_functions).unwrap_or(0),
            drawn.len(),
            self.gpu.prepared_pipeline_cache_len(),
            prepared_unique.len(),
            undrawn.len(),
            drawn.difference(&prepared_unique).count(),
        );
        for hash in &undrawn {
            text.push_str(&format!("undrawn {hash:016x}\n"));
        }
        for hash in &drawn {
            text.push_str(&format!("drawn {hash:016x}\n"));
        }
        let tmp_extension = format!("tmp-{}", std::process::id());
        let tmp_path = self.summary_path.with_extension(&tmp_extension);
        let written = std::fs::write(&tmp_path, &text)
            .and_then(|()| std::fs::rename(&tmp_path, &self.summary_path));
        match written {
            Ok(()) => {
                self.summary_written.store(true, Ordering::SeqCst);
                true
            }
            Err(error) => {
                let _ = std::fs::remove_file(&tmp_path);
                eprintln!(
                    "[binary-archive] drawn-summary write failed for {}: {error}",
                    self.summary_path.display()
                );
                false
            }
        }
    }

    /// Drop backstop for `write_drawn_summary`: writes only when no
    /// successful summary write happened yet and this session saw guest
    /// activity (recorded functions, or any drawn pipeline). The
    /// activity guard keeps a session dropped immediately after install
    /// (no guest run yet) from overwriting the previous run's summary
    /// with an empty one, while faulted runs that return before
    /// `finish` still leave a summary (and the saved archives) behind.
    fn write_drawn_summary_if_active(&self) {
        if self.summary_written.load(Ordering::SeqCst) {
            return;
        }
        let recorded = self
            .gpu
            .binary_archive_stats()
            .map(|stats| stats.recorded_functions)
            .unwrap_or(0);
        if recorded == 0 && self.gpu.drawn_pipeline_key_hashes().is_empty() {
            return;
        }
        let _ = self.write_drawn_summary();
    }

    /// End the session: save-if-dirty, write the drawn summary, and
    /// print the one stats line on the first call only (see the
    /// type-level idempotence note).
    pub fn finish(&self) {
        let already_finished = self.finished.swap(true, Ordering::SeqCst);
        self.save_if_dirty();
        // Cross-run PSO priority hint: flush the loader's used-pipeline
        // list now, ignoring its mid-run throttle, so pipelines this
        // run bound successfully queue on the priority lane next run
        // even when fewer than its 64-change flush threshold bound.
        xenora_loader::services::d3d12_device::slot86_flush_used_pipelines();
        let summary_written = self.write_drawn_summary();
        if already_finished {
            return;
        }
        let aggregate = self.gpu.binary_archive_stats();
        let opened_existing = self
            .gpu
            .binary_archives_stats()
            .iter()
            .any(|stats| stats.opened_existing);
        let drawn = self.gpu.drawn_pipeline_key_hashes().len();
        let prepared = self.gpu.prepared_pipeline_cache_len();
        eprintln!(
            "[binary-archive] shards={} opened_existing={opened_existing} compute_lookups={} render_lookups={} recorded_functions={} drawn_pipelines={drawn} prepared_pipelines={prepared} undrawn={}",
            self.shard_paths.len(),
            aggregate.map(|stats| stats.archive_lookups).unwrap_or(0),
            aggregate.map(|stats| stats.render_lookups).unwrap_or(0),
            aggregate.map(|stats| stats.recorded_functions).unwrap_or(0),
            prepared.saturating_sub(drawn),
        );
        eprintln!(
            "[binary-archive] drawn-summary written={summary_written} path={}",
            self.summary_path.display()
        );
    }
}

impl Drop for BinaryArchiveSession {
    fn drop(&mut self) {
        // Save-if-dirty plus the summary backstop (see
        // `write_drawn_summary_if_active`): no stats line, and no panic
        // path (poison-recovered locks; Metal save/stats calls return
        // instead of panicking; the summary write is plain file IO,
        // logged on failure).
        self.save_if_dirty();
        // Same finish-time used-pipeline flush as `finish` (a no-op
        // when nothing is unsaved, e.g. a session dropped right after
        // install), so faulted runs that never reach `finish` still
        // persist the cross-run priority hint.
        xenora_loader::services::d3d12_device::slot86_flush_used_pipelines();
        self.write_drawn_summary_if_active();
    }
}

#[cfg(test)]
#[test]
fn archive_save_attempt_due_is_exactly_once_per_recorded_epoch() {
    // Nothing recorded, nothing attempted: not due.
    assert!(!archive_save_attempt_due(0, 0, 0, false));
    // First dirty epoch is due.
    assert!(archive_save_attempt_due(10, 0, 0, false));
    // After a successful save at the same epoch: not due again
    // (finish-then-Drop idempotence).
    assert!(!archive_save_attempt_due(10, 10, 10, false));
    // After a FAILED attempt at the same epoch (last_attempted set,
    // last_saved behind -- the wr114 finish/Drop double-serialize):
    // not due again even before the terminal latch is consulted.
    assert!(!archive_save_attempt_due(10, 0, 10, false));
    // New harvests after a successful save open a new epoch: due.
    assert!(archive_save_attempt_due(11, 10, 10, false));
    // A terminal failure blocks every later epoch this session: the
    // latched objects can never re-serialize, and `save_binary_archives`
    // stops at the first failing shard, so retrying cannot persist
    // the shards behind it either.
    assert!(!archive_save_attempt_due(11, 10, 10, true));
    assert!(!archive_save_attempt_due(u64::MAX, 0, 0, true));
}

pub fn install_metal(state: &ServicesState) -> Result<(), Box<dyn Error>> {
    install_metal_with_config(state, None, None, PresentationConfig::default(), None)
}

pub fn install_metal_with_observer(
    state: &ServicesState,
    observer: WindowFrameObserver,
) -> Result<(), Box<dyn Error>> {
    install_metal_with_config(
        state,
        None,
        Some(observer),
        PresentationConfig::default(),
        None,
    )
}

pub fn install_metal_profiled(
    state: &ServicesState,
    profile: Arc<MetalRenderProfile>,
) -> Result<(), Box<dyn Error>> {
    install_metal_with_config(
        state,
        Some(profile),
        None,
        PresentationConfig::default(),
        None,
    )
}

pub fn install_metal_with_config(
    state: &ServicesState,
    profile: Option<Arc<MetalRenderProfile>>,
    frame_observer: Option<WindowFrameObserver>,
    config: PresentationConfig,
    stats_out: Option<Arc<Mutex<Option<PresentationStats>>>>,
) -> Result<(), Box<dyn Error>> {
    // The session is dropped here: the archives stay attached to the device
    // (and keep autosaving inside xenora-metal), but no finish stats are
    // printed and Drop finds nothing recorded yet to save.
    let _archive_session =
        install_metal_with_archive_session(state, profile, frame_observer, config, stats_out)?;
    Ok(())
}

/// Install the Metal backend with a binary-archive session and (at
/// most) a pixel frame observer; no texture observer is installed, so
/// every present takes the pixel or headless-verification route.
/// Callers whose present window can also consume the producer's
/// retained texture should use
/// [`install_metal_with_archive_session_and_texture_observer`]
/// instead, passing both observers so non-texture presents still
/// fall back to pixels.
pub fn install_metal_with_archive_session(
    state: &ServicesState,
    profile: Option<Arc<MetalRenderProfile>>,
    frame_observer: Option<WindowFrameObserver>,
    config: PresentationConfig,
    stats_out: Option<Arc<Mutex<Option<PresentationStats>>>>,
) -> Result<Option<BinaryArchiveSession>, Box<dyn Error>> {
    config.resolution.validate()?;
    install_metal_backend(state, profile, frame_observer, None, config, stats_out)
}

/// Like [`install_metal_with_archive_session`], plus an optional
/// GPU-texture frame observer. When an in-place retained-target draw
/// completes since the previous loader present and its extent matches
/// the presented frame, the presenter invokes the texture observer
/// with the retained texture instead of the pixel observer with the
/// frame bytes (see [`WindowTextureFrameObserver`] for the current
/// recency-plus-extent eligibility rule); in every other case the
/// pixel observer remains the working path, byte for byte.
pub fn install_metal_with_archive_session_and_texture_observer(
    state: &ServicesState,
    profile: Option<Arc<MetalRenderProfile>>,
    frame_observer: Option<WindowFrameObserver>,
    frame_texture_observer: Option<WindowTextureFrameObserver>,
    config: PresentationConfig,
    stats_out: Option<Arc<Mutex<Option<PresentationStats>>>>,
) -> Result<Option<BinaryArchiveSession>, Box<dyn Error>> {
    config.resolution.validate()?;
    install_metal_backend(
        state,
        profile,
        frame_observer,
        frame_texture_observer,
        config,
        stats_out,
    )
}

fn install_metal_backend(
    state: &ServicesState,
    profile: Option<Arc<MetalRenderProfile>>,
    frame_observer: Option<WindowFrameObserver>,
    frame_texture_observer: Option<WindowTextureFrameObserver>,
    config: PresentationConfig,
    stats_out: Option<Arc<Mutex<Option<PresentationStats>>>>,
) -> Result<Option<BinaryArchiveSession>, Box<dyn Error>> {
    log_phase_footprint("metal-backend-entry");
    let flat_msl = compile_rgba_shader()?;
    let sampled_msl = compile_sampled_shader()?;
    log_phase_footprint("metal-before-device");
    let gpu = Arc::new(NativeCompute::new()?);
    log_phase_footprint("metal-device-ready");
    let archive_session = BinaryArchiveSession::open(&gpu);
    if memory_ledger::is_active() {
        let device_owner = Arc::downgrade(&gpu);
        memory_ledger::register_metal_device(move || {
            let reading = device_owner.upgrade()?.device_memory_snapshot();
            Some(MetalMemoryReading {
                allocated_bytes: reading.allocated_bytes,
                recommended_working_set_bytes: reading.recommended_working_set_bytes,
                max_buffer_length_bytes: reading.max_buffer_length_bytes,
                unified_memory: reading.unified_memory,
                highest_known_apple_family: reading.highest_known_apple_family,
                metal4_family_supported: reading.metal4_family_supported,
                argument_buffer_tier: reading.argument_buffer_tier,
                bc_texture_compression_supported: reading.bc_texture_compression_supported,
                max_threads_per_threadgroup: reading.max_threads_per_threadgroup,
                max_threadgroup_memory_bytes: reading.max_threadgroup_memory_bytes,
            })
        });
    }
    let mut graphics = state
        .graphics
        .lock()
        .map_err(|_| "the hosted graphics context is poisoned")?;
    let msaa_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v16_msaa_factory(move |d, alias| {
        let previous = match alias {
            Some(t) => Some(
                t.as_ref()
                    .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
                    .ok_or(GraphicsError::Unsupported("MSAA token type"))?,
            ),
            None => None,
        };
        let fmt = if d.depth {
            20
        } else if d.samples > 1 {
            28
        } else {
            u32::from_le_bytes(d.clear[..4].try_into().unwrap())
        };
        let result = msaa_gpu
            .phoenix_v370_place_typed(
                d.width,
                d.height,
                d.samples,
                d.depth,
                usize::try_from(d.bytes).map_err(|_| GraphicsError::InvalidDescriptor)?,
                previous,
                fmt,
                d.mip_levels as usize,
            )
            .map_err(backend_error)?;
        Ok(Arc::new(result) as xenora_loader::graphics::PhoenixV16MsaaToken)
    });
    // Opt-in render scaling (default off): parsed once here because the
    // PhoenixV18 clear closure below mirrors guest depth clears onto
    // scaled depth tokens (see `mirror_scaled_depth_clear`).
    let render_scale = render_scale_from_env();
    let scaled_depth_tokens: ScaledDepthTokens = Arc::new(Mutex::new(HashMap::new()));
    let clear_gpu = Arc::clone(&gpu);
    let clear_scaled_depth_tokens = Arc::clone(&scaled_depth_tokens);
    let clear_render_scale = render_scale;
    graphics.set_phoenix_v18_clear(move |token, clear| {
        use xenora_loader::graphics::PhoenixV18Clear;
        let resource = token
            .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let (c, d, s) = match clear {
            PhoenixV18Clear::Color(c) => (Some(c), None, None),
            PhoenixV18Clear::Depth {
                flags,
                depth,
                stencil,
            } => (
                None,
                (flags & 1 != 0).then_some(depth),
                (flags & 2 != 0).then_some(stencil),
            ),
        };
        clear_gpu
            .phoenix_v18_clear_msaa(resource, c, d, s)
            .map_err(backend_error)?;
        // Render-scale depth mirroring: record the guest clear and apply
        // it to the cached scaled depth token, when scaling is on.
        if let Some(scale) = clear_render_scale {
            mirror_scaled_depth_clear(
                &clear_scaled_depth_tokens,
                &clear_gpu,
                token,
                resource,
                d,
                s,
                scale,
            );
        }
        Ok(())
    });
    let v368_resolve_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v368_resolve(move |token| {
        let r = token
            .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        v368_resolve_gpu
            .phoenix_v368_resolve_rgba8(r)
            .map_err(backend_error)
    });
    let v369_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v369_alpha_read(move |token| {
        let native = token
            .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        v369_gpu
            .phoenix_v370_read_color(native)
            .map_err(backend_error)
    });
    let v370_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v370_bgra_write(move |token, bytes| {
        let native = token
            .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        v370_gpu
            .phoenix_v370_write_bgra(native, bytes)
            .map_err(backend_error)
    });
    // Pending per-plane texture packets shared by the V36
    // retained-target renderer, the presenter closure below, and the
    // two loader texture hooks installed here. Created here (not at
    // the V36 renderer) because the hooks must publish into the same
    // slot. The hooks install only when a texture observer is
    // present — the presenter can then actually take the texture
    // route; `XENORA_PRESENT_RESOLVE_TEXTURE=0` opts out for bisect.
    // With no texture observer nothing is installed and every present
    // keeps the byte-exact pixel path.
    let pending_texture: PendingTextureSlot = Arc::new(Mutex::new(HashMap::new()));
    if frame_texture_observer.is_some()
        && std::env::var_os("XENORA_PRESENT_RESOLVE_TEXTURE")
            .is_none_or(|v| v.to_str() != Some("0"))
    {
        // Present-resolve texture hook: resolve (MSAA source) or
        // copy (single-sample source) the stamped source token into
        // a retained destination texture from the ring and publish
        // it as the pending packet for the destination plane. Both
        // metal calls are queued (committed, not waited on): the
        // resolve queue is the guest worker's, NOT the presenter's
        // queue, so the ring slot's previous resolve is
        // completion-checked when the slot is next selected
        // (`present_resolve_dst_for`) and the guest present thread no
        // longer drains the whole queue once per present. Present
        // completion is not tracked here yet; see
        // PRESENT_RESOLVE_DST_RING for the remaining rule and its
        // required `present_window.rs` half.
        // The loader skips readback/shadow/snapshot bytes for this
        // present. Any refusal (foreign token, shared heap, alloc
        // failure, or a failed previous queued command) propagates
        // as `Err` and the loader falls back to the pixel readback
        // route.
        let resolve_gpu = Arc::clone(&gpu);
        let resolve_pending = Arc::clone(&pending_texture);
        let resolve_dst_cache: PresentResolveDstCache =
            Arc::new(Mutex::new(PresentResolveDstCacheState::default()));
        graphics.set_present_resolve_texture_hook(
            move |token, dst_handle, _src_handle, width, height, _context_key| {
                use objc2_metal::MTLTexture as _;
                let native = token
                    .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let (dst, slot, guard) =
                    present_resolve_dst_for(&resolve_gpu, &resolve_dst_cache, width, height)?;
                let cmd = if native.texture().sampleCount() > 1 {
                    resolve_gpu
                        .phoenix_v368_resolve_rgba8_into_queued(native, dst.texture())
                        .map_err(backend_error)?
                } else {
                    resolve_gpu
                        .phoenix_v370_copy_color_to_texture_queued(native, dst.texture())
                        .map_err(backend_error)?
                };
                // The resolve buffer is already committed on the guest
                // queue; a signal buffer committed behind it on the same
                // queue establishes the event value the presenter waits on
                // before sampling. No CPU wait.
                let (event, value) = guard.resolve_wait();
                signal_event_on_queue(&resolve_gpu, &event, value)?;
                store_pending_resolve_command(
                    &resolve_dst_cache,
                    width,
                    height,
                    slot,
                    QueuedResolveCommand(cmd),
                );
                resolve_pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(
                        dst_handle,
                        PendingTextureFrame {
                            handle: dst_handle,
                            source: xenora_metal::presentation::TextureFrameSource(
                                dst.texture().clone(),
                            )
                            .into(),
                            width,
                            height,
                            slot: Some(guard),
                        },
                    );
                Ok(())
            },
        );
        // Admission query hook: certainty that the presenter will
        // take the texture route for this plane on this present
        // (pending packet for the handle at the frame extent, or at
        // its scaled extent under render scaling — the same match
        // the presenter applies). Lets the loader skip the snapshot
        // clone for a same-handle retained draw as well.
        let query_pending = Arc::clone(&pending_texture);
        let query_scale = render_scale;
        graphics.set_present_texture_query_hook(move |handle, width, height, _context_key| {
            let map = query_pending.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(frame) = map.get(&handle) else {
                return false;
            };
            (frame.width, frame.height) == (width, height)
                || matches!(
                    query_scale,
                    Some(scale)
                        if NativeCompute::scaled_render_extent([width, height], scale)
                            == Some([frame.width, frame.height])
                )
        });
    }
    // The headless verification backend publishes completed frame evidence
    // synchronously. A window instead consumes asynchronous submissions and
    // must not stall the guest on each queue signal.
    let synchronous_fences =
        synchronous_fences_for(frame_observer.is_some(), frame_texture_observer.is_some());
    let fence_gpu = Arc::clone(&gpu);
    graphics.set_native_fence_factory(move |initial| {
        let fence = fence_gpu.new_render_fence(initial).map_err(backend_error)?;
        let adapter: NativeFence = Box::new(move |operation| {
            match operation {
                FenceOperation::CompletedValue => fence.completed_value(),
                FenceOperation::Signal(value) if synchronous_fences => {
                    let observed = fence.signal(value).map_err(backend_error)?;
                    if observed >= value {
                        return Ok(observed);
                    }
                    let completed = fence
                        .host_wait(value, Duration::from_secs(1))
                        .map_err(backend_error)?;
                    if completed < value {
                        return Err(backend_error(format!(
                            "headless Metal fence timed out at {completed}, expected {value}"
                        )));
                    }
                    return Ok(completed);
                }
                FenceOperation::Signal(value) => fence.signal(value),
                FenceOperation::QueueWait { value, timeout } => fence.queue_wait(value, timeout),
                FenceOperation::HostWait { value, timeout } => fence.host_wait(value, timeout),
            }
            .map_err(backend_error)
        });
        Ok(adapter)
    })?;
    let mut frames = MetalFrameBackend::new(&gpu)?;
    match std::env::var("XENORA_FRAME_PREWARM").as_deref() {
        Ok("1") => frames.set_pipeline_prewarming(true),
        Ok("used") => {
            let session = archive_session
                .as_ref()
                .ok_or("XENORA_FRAME_PREWARM=used requires an active binary archive directory")?;
            frames.use_pipeline_history(session.summary_path.with_file_name("frame-used.bin"))?;
        }
        Ok("0") | Err(std::env::VarError::NotPresent) => {}
        _ => return Err("XENORA_FRAME_PREWARM must be 0, 1 or used".into()),
    }
    graphics.set_frame_backend(frames)?;
    let flat_gpu = Arc::clone(&gpu);
    let flat_profile = profile.clone();
    graphics.set_metal_backend(move |vertices, (width, height), clear| {
        profile_draw(flat_profile.as_deref(), |profiled| {
            let entries = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
            let colors = &[[0.0; 4]; 3];
            let extent = [width, height];
            if profiled {
                flat_gpu.render_rgba8_profiled(&flat_msl, entries, vertices, colors, extent, clear)
            } else {
                flat_gpu
                    .render_rgba8(&flat_msl, entries, vertices, colors, extent, clear)
                    .map(|pixels| (pixels, None))
            }
            .map_err(backend_error)
        })
    });
    // One content-addressed sampled-texture cache per hosted session,
    // shared by every renderer below that binds sampled RGBA8 textures
    // on this device (see `cached_sampled_rgba8_texture`).
    let sampled_texture_cache = {
        let probe_gpu = Arc::clone(&gpu);
        new_sampled_texture_cache_with_memory_probe(Arc::new(move || {
            let snapshot = probe_gpu.device_memory_snapshot();
            (
                snapshot.allocated_bytes,
                snapshot.recommended_working_set_bytes,
            )
        }))
    };
    let pressure_cache = Arc::downgrade(&sampled_texture_cache);
    let pressure_gpu = Arc::downgrade(&gpu);
    graphics.set_graphics_pressure_handler(Arc::new(move || {
        if let Some(cache) = pressure_cache.upgrade() {
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            trim_sampled_texture_cache(&mut guard);
        }
        if let Some(gpu) = pressure_gpu.upgrade() {
            gpu.clear_prepared_pipeline_cache();
            gpu.trim_binary_archives(true);
        }
        xenora_metal::resources::relieve_idle_heap_residency();
        xenora_metal::resources::purge_staging_pool();
    }));
    let sampled_gpu = Arc::clone(&gpu);
    let sampled_profile = profile.clone();
    let sampled_cache = Arc::clone(&sampled_texture_cache);
    graphics.set_metal_textured_backend(move |draw| {
        profile_draw(sampled_profile.as_deref(), |_| {
            render_sampled(&sampled_gpu, &sampled_msl, draw, &sampled_cache)
                .map(|pixels| (pixels, None))
        })
    });
    let rdna2_gpu = Arc::clone(&gpu);
    let rdna2_profile = profile;
    let rdna2_cache = Arc::clone(&sampled_texture_cache);
    graphics.set_rdna2_pipeline_backend(
        |vs, ps| {
            let compiled = compile_graphics(Architecture::Gfx1030, vs, ps)
                .map_err(|err| GraphicsError::BackendError(format!("RDNA2 compile: {err}")))?;
            Ok(CompiledRdna2Pipeline {
                uses_textures: compiled.msl.contains("texture2d<float>"),
                msl: compiled.msl.into(),
                prepared: None,
                prepared_desc: None,
            })
        },
        move |draw: &Rdna2Draw<'_>| {
            profile_draw(rdna2_profile.as_deref(), |profiled| {
                let entries = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
                if let (Some(texcoords), Some(texture), Some(sampler)) =
                    (draw.texcoords, draw.texture, draw.sampler)
                {
                    let sampled = TexturedDraw {
                        positions: draw.positions,
                        texcoords,
                        viewport: draw.viewport,
                        clear_color: draw.clear_color,
                        texture,
                        sampler,
                    };
                    render_sampled(&rdna2_gpu, draw.msl, &sampled, &rdna2_cache)
                        .map(|pixels| (pixels, None))
                } else {
                    let colors = &[[0.0; 4]; 3];
                    let extent = [draw.viewport.0, draw.viewport.1];
                    if profiled {
                        rdna2_gpu.render_rgba8_profiled(
                            draw.msl,
                            entries,
                            &draw.positions,
                            colors,
                            extent,
                            draw.clear_color,
                        )
                    } else {
                        rdna2_gpu
                            .render_rgba8(
                                draw.msl,
                                entries,
                                &draw.positions,
                                colors,
                                extent,
                                draw.clear_color,
                            )
                            .map(|pixels| (pixels, None))
                    }
                    .map_err(backend_error)
                }
            })
        },
    );

    // Explicit-ABI guest pipelines: the compiler receives the pipeline's
    // declared ABI. The renderer prepares Metal state on first use.

    // PHOENIX_V40_WAVE_RUNNER: the same real device owned by the hosted runner.
    let fragment_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v40_fragment_backend(move |code, snapshot, vgprs, interpolated| {
        phoenix_v40_native_fragment(&fragment_gpu, code, snapshot, vgprs, interpolated)
    });
    let abi_gpu = Arc::clone(&gpu);
    let abi_texture_cache = Arc::clone(&sampled_texture_cache);
    graphics.set_rdna2_abi_pipeline_backend(
        move |vs, ps, abi| {
            let compiled = compile_graphics_with_abi(Architecture::Gfx1030, vs, ps, abi)
                .map_err(|err| GraphicsError::BackendError(format!("RDNA2 ABI compile: {err}")))?;
            Ok(CompiledRdna2Pipeline {
                uses_textures: compiled.msl.contains("texture2d<float>"),
                msl: compiled.msl.into(),
                // The draw backend rebuilds the fixed RGBA8 descriptor from MSL.
                prepared: None,
                prepared_desc: None,
            })
        },
        move |draw: &AbiGeometryDraw<'_>| {
            // PHOENIX_V39_PRODUCTION_DRAW: preserve the declared draw contract.
            let expected = phoenix_v39_rgba_extent(
                draw.viewport,
                draw.vertex_count,
                draw.instance_count,
                draw.initial_pixels,
                draw.texture.is_some(),
                draw.sampler.is_some(),
            )?;
            let vertex: Vec<MetalBufferStream<'_>> = draw
                .vertex_buffers
                .iter()
                .map(|stream| MetalBufferStream {
                    slot: stream.slot,
                    bytes: &stream.bytes,
                })
                .collect();
            let constants: Vec<MetalBufferStream<'_>> = draw
                .constant_buffers
                .iter()
                .map(|stream| MetalBufferStream {
                    slot: stream.slot,
                    bytes: &stream.bytes,
                })
                .collect();
            // Loader releases ABI prepared refs at the present boundary
            // to bound retained pipeline states; re-prepare from the
            // retained MSL here (cache hit while the Metal cache holds
            // the state, correct recompile otherwise — never a silent
            // no-op draw).
            let reprepared;
            let prepared = match draw
                .prepared
                .and_then(|any| any.downcast_ref::<PreparedRenderPipeline>())
            {
                Some(prepared) => prepared,
                None => {
                    reprepared = abi_gpu
                        .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
                            draw.msl.to_string(),
                            VERTEX_ENTRY_POINT,
                            PIXEL_ENTRY_POINT,
                        ))
                        .map_err(backend_error)?;
                    &reprepared
                }
            };
            {
                let uploaded = if let (Some(tex), Some(samp)) = (draw.texture, draw.sampler) {
                    // Validate lengths and key the cache on the source bytes
                    // BEFORE any expansion: R8 uploads natively as R8Unorm
                    // (Metal samples it as (r,0,0,1), identical to the old
                    // [r,0,0,255] CPU expansion), and Rgba16Float decodes
                    // only inside the cache-miss closure below, so a cache
                    // hit allocates and expands nothing.
                    match tex.format {
                        TextureFormat::Rgba8Unorm => {}
                        TextureFormat::Rgba16Float
                        | TextureFormat::R8Unorm
                        | TextureFormat::A8Unorm
                        | TextureFormat::Bc3Unorm
                        | TextureFormat::Bc7Unorm => {
                            if tex.bytes.len() != tex.format.level_size(tex.width, tex.height) {
                                return Err(GraphicsError::InvalidDescriptor);
                            }
                        }
                        _ => return Err(GraphicsError::Unsupported("explicit-ABI texture format")),
                    }
                    let address = |mode| match mode {
                        D3D12_TEXTURE_ADDRESS_MODE_CLAMP => Ok(AddressMode::ClampToEdge),
                        D3D12_TEXTURE_ADDRESS_MODE_WRAP => Ok(AddressMode::Wrap),
                        D3D12_TEXTURE_ADDRESS_MODE_MIRROR => Ok(AddressMode::Mirror),
                        D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => Ok(AddressMode::MirrorOnce),
                        D3D12_TEXTURE_ADDRESS_MODE_BORDER => Ok(AddressMode::ClampToBorder),
                        _ => Err(GraphicsError::Unsupported("sampler address mode")),
                    };
                    let mut sampler_desc = SamplerDesc::nearest_clamp();
                    phoenix_v368_apply_sampler(&mut sampler_desc, &samp)?;
                    sampler_desc.address_u = address(samp.address_u)?;
                    sampler_desc.address_v = address(samp.address_v)?;
                    sampler_desc.border_color = border_color(&samp)?;
                    let sampler = abi_gpu
                        .cached_sampler(sampler_desc)
                        .map_err(backend_error)?;
                    let key = sampled_texture_key_for_level(
                        tex.format,
                        tex.width,
                        tex.height,
                        tex.mip_levels,
                        tex.mip_level,
                        tex.bytes,
                        tex.sampled_content_hash(),
                    )
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                    let texture = cached_sampled_rgba8_texture(&abi_texture_cache, key, || {
                        // Cache miss only: this closure is never run on a hit.
                        let expanded;
                        let upload_bytes = match tex.format {
                            TextureFormat::R8Unorm => {
                                return MetalRgba8Texture::upload_r8_sampled(
                                    abi_gpu.device(),
                                    tex.width as usize,
                                    tex.height as usize,
                                    tex.bytes,
                                )
                                .map_err(backend_error);
                            }
                            TextureFormat::Rgba16Float => {
                                expanded = xenora_loader::graphics::decode_rgba16f_rgba8(tex.bytes);
                                expanded.as_slice()
                            }
                            TextureFormat::A8Unorm => {
                                // Metal has no A8 pixel format; expand the
                                // alpha byte to the (0,0,0,a) value an A8
                                // sample returns instead of reinterpreting
                                // it as red.
                                expanded = xenora_loader::graphics::decode_a8_rgba8(tex.bytes);
                                expanded.as_slice()
                            }
                            TextureFormat::Bc3Unorm => {
                                expanded = xenora_texture::decode_bc3_rgba8(
                                    tex.bytes,
                                    tex.width as usize,
                                    tex.height as usize,
                                )
                                .map_err(|_| GraphicsError::InvalidDescriptor)?;
                                expanded.as_slice()
                            }
                            TextureFormat::Bc7Unorm => {
                                expanded = xenora_texture::decode_bc7_rgba8(
                                    tex.bytes,
                                    tex.width as usize,
                                    tex.height as usize,
                                )
                                .map_err(|_| GraphicsError::InvalidDescriptor)?;
                                expanded.as_slice()
                            }
                            _ => tex.bytes,
                        };
                        let desc =
                            Rgba8TextureDesc::new(tex.width as usize, tex.height as usize, 1)
                                .map_err(backend_error)?;
                        let level = Rgba8MipLevel::new_packed(
                            0,
                            tex.width as usize,
                            tex.height as usize,
                            upload_bytes,
                        );
                        MetalRgba8Texture::upload(abi_gpu.device(), desc, &[level])
                            .map_err(backend_error)
                    })?;
                    Some((texture, sampler))
                } else {
                    None
                };
                let pixels = abi_gpu
                    .render_with_prepared_pipeline(
                        prepared,
                        &vertex,
                        &constants,
                        None,
                        draw.vertex_count,
                        draw.instance_count,
                        [draw.viewport.0, draw.viewport.1],
                        draw.clear_color,
                        draw.initial_pixels,
                        uploaded.as_ref().map(|(t, s)| (&**t, s)),
                    )
                    .map_err(backend_error)?;
                phoenix_v39_exact_pixels(pixels, expected)
            }
        },
    );

    // PHOENIX_V43_STAGE_ABI: compile and prepare the two distinct stage ABIs.
    let stage_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v43_stage_compiler(move |vs, ps, va, pa| {
        let compiled =
            xenora_shader::compile_graphics_with_stage_abi(Architecture::Gfx1030, vs, ps, va, pa)
                .map_err(|e| GraphicsError::BackendError(format!("V43 stage ABI compile: {e}")))?;
        let prepared = stage_gpu
            .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
                compiled.msl.clone(),
                VERTEX_ENTRY_POINT,
                PIXEL_ENTRY_POINT,
            ))
            .map_err(backend_error)?;
        Ok(CompiledRdna2Pipeline {
            uses_textures: compiled.msl.contains("texture2d<float>"),
            msl: compiled.msl.into(),
            prepared: Some(prepared as Arc<dyn std::any::Any + Send + Sync>),
            // Same ABI-entry reconstruction as above (V43 draws go
            // through the ABI geometry renderer).
            prepared_desc: None,
        })
    });

    // PHOENIX_V44_EXPLICIT_NATIVE: translated explicit IA with exact
    // attachment formats and separately bound VS/PS streams.
    let v44_render_gpu = Arc::clone(&gpu);
    // Prepared-state prewarm: the PSO worker builds a pipeline's Metal state
    // ahead of the first draw through this hook (see
    // `PipelinePrepareBackend`); the draw closures below fall back to their
    // own prepare when no state was parked.
    let prepare_gpu = Arc::clone(&gpu);
    graphics.set_pipeline_prepare_backend(move |descriptor| {
        prepare_gpu
            .prepare_render_pipeline(descriptor)
            .map(|prepared| prepared as Arc<dyn std::any::Any + Send + Sync>)
            .map_err(backend_error)
    });
    // Identity-keyed reprepare cache (see `cached_prepare_render_pipeline`):
    // the V44 draw closure prepares from the descriptor on every draw.
    let v44_reprepare_cache = Arc::new(Mutex::new(ReprepareCache {
        map: HashMap::new(),
        order: VecDeque::new(),
    }));
    let v44_texture_cache = Arc::clone(&sampled_texture_cache);
    // The shader compiler already memoizes the full stage pair and both ABIs.
    // Avoid retaining a second copy of its keys, disassembly, IR and MSL here.
    graphics.set_phoenix_v44_attachment_backend(move |vs,ps,va,pa,attachments,depth| {
        let compiled=xenora_shader::compile_graphics_with_stage_abi(Architecture::Gfx1030,vs,ps,va,pa)
            .map_err(|e|GraphicsError::BackendError(format!("V44 explicit shader compile: {e}")))?;
        let mut desc=PreparedPipelineDesc::single_rgba8(compiled.msl,VERTEX_ENTRY_POINT,PIXEL_ENTRY_POINT);
        desc.color_formats = attachments.iter().map(|&(format, _)| phoenix_v44_render_target_format(format)).collect::<Result<_, _>>()?;
        desc.depth_format=xenora_metal::PreparedDepthFormat::from_dxgi(depth).ok_or(GraphicsError::InvalidDescriptor)?;
        desc.attachments = attachments.iter().map(|&(_, blend)| phoenix_v371_native_blend(blend)).collect::<Result<_, _>>()?;
        let mut textures: Vec<_> = pa.texture_bindings.iter().map(|b| b.texture).collect();
        textures.sort_unstable();
        textures.dedup();
        let uses_textures = !textures.is_empty();
        // Loads can declare a sampler that Metal removes. Keep only slots
        // the compiler actually used, including across cache eviction.
        desc.expected_fragment_slots = Some((textures, compiled.used_sampler_slots));
        Ok(CompiledRdna2Pipeline {
            uses_textures,
            msl: Arc::clone(&desc.msl),
            prepared: None,
            prepared_desc: Some(desc),
        })
    },move |draw| {
        let desc = draw.prepared_desc.ok_or(GraphicsError::NativeMetalRequired)?;
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static MSL_DUMP: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if MSL_DUMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2 {
                eprintln!("[PHOENIX-V44-MSL-BEGIN]\n{}\n[PHOENIX-V44-MSL-END]", desc.msl);
            }
        }
        let (expected_t, expected_s) = desc.expected_fragment_slots.as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let pipeline = cached_prepare_render_pipeline(&v44_reprepare_cache, &v44_render_gpu, desc)?;
        let prepared = pipeline.as_ref();
        if &prepared.fragment_texture_slots != expected_t
            || &prepared.fragment_sampler_slots != expected_s
            || !prepared.vertex_texture_slots.is_empty()
            || !prepared.vertex_sampler_slots.is_empty()
        {
            return Err(GraphicsError::BackendError(format!(
                "V46 texture/sampler Metal reflection mismatch: fragment textures reflected={:?} expected={expected_t:?}; fragment samplers reflected={:?} expected={expected_s:?}; vertex textures={:?} vertex samplers={:?}",
                prepared.fragment_texture_slots, prepared.fragment_sampler_slots,
                prepared.vertex_texture_slots, prepared.vertex_sampler_slots
            )));
        }
        let vertex:Vec<_>=draw.vertex_buffers.iter().map(|b|MetalBufferStream{slot:b.slot,bytes:&b.bytes}).collect();
        let constants:Vec<_>=draw.constant_buffers.iter().map(|b|MetalBufferStream{slot:b.slot,bytes:&b.bytes}).collect();
        let depth=if let Some(token)=draw.depth {
            use xenora_metal::{DepthCompare as C,DepthState};
            let compare=match draw.depth_state[0]{1=>C::Never,2=>C::Less,3=>C::Equal,4=>C::LessEqual,5=>C::Greater,6=>C::NotEqual,7=>C::GreaterEqual,8=>C::Always,_=>return Err(GraphicsError::InvalidDescriptor)};
            let d=token.downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>().ok_or(GraphicsError::InvalidDescriptor)?;
            Some((d,DepthState{compare,write:draw.depth_state[1]!=0}))
        }else{None};
        let stencil=if depth.is_some()&&draw.stencil[0]!=0{Some((draw.stencil,draw.stencil_reference))}else{None};

        // PHOENIX_V46_FIRST_DRAW_RECOVERY: upload only the actual resolved
        // view, and bind all reflected fragment texture/sampler slots.
        let mut uploaded=Vec::new();
        for tex in draw.textures {
            if tex.visibility!=5{return Err(GraphicsError::InvalidDescriptor);}
            // Key the cache on the source bytes BEFORE any expansion: R8
            // uploads natively as R8Unorm (samples as (r,0,0,1), identical
            // to the old [r,0,0,255] CPU expansion), and Rgba16Float decodes
            // only inside the cache-miss closure, so a hit expands nothing.
            if tex.format == TextureFormat::A8Unorm && tex.bytes.len() != tex.format.level_size(tex.width, tex.height) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            if !matches!(tex.format,TextureFormat::Rgba8Unorm|TextureFormat::R8Unorm|TextureFormat::A8Unorm|TextureFormat::Rgba16Float|TextureFormat::X32TypelessG8X24Uint|TextureFormat::Bc3Unorm|TextureFormat::Bc7Unorm){return Err(GraphicsError::Unsupported("V46 sampled format"));}
            let key=sampled_texture_key_with_hash(tex.format,tex.width,tex.height,tex.bytes,tex.sampled_content_hash()).ok_or(GraphicsError::InvalidDescriptor)?;
            let texture=cached_sampled_rgba8_texture(&v44_texture_cache,key,||{
                if tex.format==TextureFormat::R8Unorm{
                    return MetalRgba8Texture::upload_r8_sampled(v44_render_gpu.device(),tex.width as usize,tex.height as usize,tex.bytes).map_err(backend_error);
                }
                let expanded;
                let bytes=match tex.format{
                    TextureFormat::A8Unorm => {
                        expanded = xenora_loader::graphics::decode_a8_rgba8(tex.bytes);
                        expanded.as_slice()
                    }
                    TextureFormat::Rgba16Float=>{expanded=xenora_loader::graphics::decode_rgba16f_rgba8(tex.bytes);expanded.as_slice()},
                    // Stencil plane: expand packed depth-stencil texels to
                    // (0, stencil, 0, 255) so the float-typed sample reads
                    // stencil in green (component 1), matching the CPU
                    // reference. A raw X32_Stencil8 Metal view would pass
                    // the stencil byte through as float bits instead.
                    TextureFormat::X32TypelessG8X24Uint=>{expanded=xenora_loader::graphics::decode_stencil_view_rgba8(tex.bytes,tex.width,tex.height);expanded.as_slice()},
                    TextureFormat::Bc3Unorm=>{expanded=xenora_texture::decode_bc3_rgba8(tex.bytes,tex.width as usize,tex.height as usize).map_err(|_|GraphicsError::InvalidDescriptor)?;expanded.as_slice()},
                    TextureFormat::Bc7Unorm=>{expanded=xenora_texture::decode_bc7_rgba8(tex.bytes,tex.width as usize,tex.height as usize).map_err(|_|GraphicsError::InvalidDescriptor)?;expanded.as_slice()},
                    _=>tex.bytes,
                };
                let desc=Rgba8TextureDesc::new(tex.width as usize,tex.height as usize,1).map_err(backend_error)?;
                let level=Rgba8MipLevel::new_packed(0,tex.width as usize,tex.height as usize,bytes);
                MetalRgba8Texture::upload(v44_render_gpu.device(),desc,&[level]).map_err(backend_error)
            })?;
            uploaded.push((tex.slot,texture));
        }
        let mut native_samplers=Vec::new();
        let mut converted_samplers=Vec::new();
        for item in draw.samplers {
            if item.visibility!=5{return Err(GraphicsError::InvalidDescriptor);}
            let s=item.desc;
            let mut desc=SamplerDesc::nearest_clamp();
            use xenora_texture::FilterMode;
            if !matches!(s.filter&0x7f,0|1|4|5|16|17|20|21|0x55)||s.filter&!0x1ff!=0||s.mip_lod_bias!=0.||s.min_lod!=0.||s.max_lod.is_nan()||s.max_lod<0.{return Err(GraphicsError::InvalidDescriptor);}
            let f=|mask|if s.filter&mask!=0{FilterMode::Linear}else{FilterMode::Nearest};
            desc.min_filter=f(0x10);desc.mag_filter=f(4);desc.mip_filter=f(1);desc.min_lod=s.min_lod;desc.max_lod=s.max_lod;desc.max_anisotropy=if s.filter&0x7f==0x55{1<<s.max_aniso_ratio_log2.min(4)}else{1};
            let address=|mode|match mode{D3D12_TEXTURE_ADDRESS_MODE_CLAMP=>Ok(AddressMode::ClampToEdge),D3D12_TEXTURE_ADDRESS_MODE_WRAP=>Ok(AddressMode::Wrap),D3D12_TEXTURE_ADDRESS_MODE_MIRROR=>Ok(AddressMode::Mirror),D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE=>Ok(AddressMode::MirrorOnce),D3D12_TEXTURE_ADDRESS_MODE_BORDER=>Ok(AddressMode::ClampToBorder),_=>Err(GraphicsError::InvalidDescriptor)};
            desc.address_u=address(s.address_u)?;desc.address_v=address(s.address_v)?;desc.border_color=border_color(s)?;
            converted_samplers.push(format!("slot{} loader_filter={:#x} loader_addr=[{},{},{}] loader_lod=[{}..{}] loader_aniso_log2={} metal={:?}",item.slot,s.filter,s.address_u,s.address_v,s.address_w,s.min_lod,s.max_lod,s.max_aniso_ratio_log2,desc));
            native_samplers.push((item.slot,v44_render_gpu.cached_sampler(desc).map_err(backend_error)?));
        }
        // Capped runner-side discriminator (wr110 follow-up): the exact
        // converted blend/depth state and sampler state handed to Metal
        // for this draw. A zero write mask or a Never/Less depth compare
        // against a zeroed token shows up here even when the loader-side
        // plan was correct.
        {
            static V44_RUNNER_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let rseq=V44_RUNNER_SEQ.fetch_add(1,std::sync::atomic::Ordering::Relaxed)+1;
            if rseq<=4||rseq%120==0{
                eprintln!("[PHOENIX-V44-RUNNER] seq={} vertex_count={} viewport={:?} clear={:?} initial_len={:?} depth_state={:?} depth_compare_write={:?} stencil_some={} color_formats={:?} depth_format={:?} attachments={:?} fragment_texture_slots={:?} fragment_sampler_slots={:?} samplers={:?}",rseq,draw.vertex_count,(draw.viewport.0,draw.viewport.1),draw.clear,draw.initial.map(|b|b.len()),draw.depth_state,depth.as_ref().map(|(_,s)|(s.compare,s.write)),stencil.is_some(),desc.color_formats,desc.depth_format,desc.attachments,prepared.fragment_texture_slots,prepared.fragment_sampler_slots,converted_samplers);
            }
        }
        let textures:Vec<_>=uploaded.iter().map(|(slot,texture)|xenora_metal::MetalTextureBinding{stage:xenora_metal::MetalResourceStage::Fragment,slot:*slot,texture:&**texture}).collect();
        let samplers:Vec<_>=native_samplers.iter().map(|(slot,sampler)|xenora_metal::MetalSamplerBinding{stage:xenora_metal::MetalResourceStage::Fragment,slot:*slot,sampler}).collect();
        let attachments: Vec<_> = std::iter::once(draw.initial)
            .chain(draw.additional.iter().copied().map(Some))
            .enumerate()
            .map(|(index, initial)| {
                let rgba8 = desc.color_formats.get(index) == Some(&xenora_metal::PreparedRenderTargetFormat::Rgba8Unorm);
                if rgba8 && initial.is_some_and(|bytes| zero_rgba_seed(bytes, draw.viewport)) {
                    xenora_metal::PreparedColorAttachment { clear: [0; 4], initial: None, retained: None }
                } else {
                    xenora_metal::PreparedColorAttachment { clear: draw.clear, initial, retained: None }
                }
            })
            .collect();
        v44_render_gpu.render_with_prepared_color_targets(prepared,&vertex,&constants,None,draw.vertex_count,1,
            [draw.viewport.0,draw.viewport.1],&attachments,&textures,&samplers,None,depth,stencil).map_err(backend_error)
    });

    // V36: compile the exact shader pair and use the prepared native cache.
    let v36_render_gpu = Arc::clone(&gpu);
    // Identity-keyed reprepare cache for the V36 draw closure's
    // per-draw `prepare_render_pipeline` fallback (see
    // `cached_prepare_render_pipeline`).
    let v36_reprepare_cache = Arc::new(Mutex::new(ReprepareCache {
        map: HashMap::new(),
        order: VecDeque::new(),
    }));
    // Pending retained texture for the presenter closure: the
    // retained-target branch of the V36 renderer below publishes here
    // after submitting (queued path) or completing (synchronous path)
    // the in-place draw; the presenter takes it at the next loader
    // present (see `PendingTextureSlot`).
    // (pending_texture is created earlier, beside the loader texture
    // hook installs that publish into it.)
    let observe_texture = frame_texture_observer.is_some();
    let v36_pending_texture = Arc::clone(&pending_texture);
    // Retained-target draws default to the async RetainedDrawQueue
    // (submit without a per-draw host wait; see `submit_retained_queued`).
    // `XENORA_RETAINED_QUEUE=0` restores the synchronous waits, which
    // remain the path for readback callers and tests.
    let v36_retained_queue: Arc<RetainedQueueSlot> = Arc::new(RetainedQueueSlot::new());
    let v36_retained_queue_enabled = std::env::var("XENORA_RETAINED_QUEUE").as_deref() != Ok("0");
    // Opt-in render scaling (default off): parsed once at the clear
    // closure above. Active only for present-bound retained draws on the
    // texture-observer route (see `scaled_retained_extent`); a pixel
    // observer disables it entirely.
    if let Some(scale) = render_scale {
        eprintln!(
            "[render-scale] XENORA_RENDER_SCALE={scale} enabled for present-bound retained draws (texture observer required)"
        );
    }
    let has_pixel_observer = frame_observer.is_some();
    // Handles the presenter has recorded as present-bound (presented
    // handle, or extent-matched pending frame at a multi-plane present);
    // the conservative present-bound proxy for `scaled_retained_extent`.
    // Tracked only while scaling is enabled.
    let presented_handles: Arc<Mutex<HashSet<GraphicsHandle>>> =
        Arc::new(Mutex::new(HashSet::new()));
    let v36_presented_handles = Arc::clone(&presented_handles);
    // Separate scaled allocations per presented handle, keyed by handle and
    // reallocated when the scaled extent changes. Host-only placements: the
    // guest token, its byte budget, and the loader shadow are untouched.
    let scaled_tokens: Arc<
        Mutex<HashMap<GraphicsHandle, ([usize; 2], Arc<xenora_metal::resources::PhoenixV16Msaa>)>>,
    > = Arc::new(Mutex::new(HashMap::new()));
    let v36_scaled_tokens = Arc::clone(&scaled_tokens);
    let v36_scaled_depth_tokens = Arc::clone(&scaled_depth_tokens);
    let v36_render_scale = render_scale;
    let scaled_alloc_warned = Arc::new(AtomicBool::new(false));
    graphics.set_phoenix_v36_attachment_backend(
        move |vs, ps, attachments, depth_format, topology| {
            use xenora_shader::phoenix_v36_graphics as v36;
            let compiled = v36::compile_with_topology(vs, ps, &v36::Abi::new(0), topology)
                .map_err(|e| GraphicsError::BackendError(format!("V36 graphics compile: {e}")))?;
            let mut desc = PreparedPipelineDesc::single_rgba8(
                compiled.msl,
                v36::VERTEX_ENTRY,
                v36::PIXEL_ENTRY,
            );
            desc.color_formats = attachments
                .iter()
                .map(|&(format, _)| {
                    xenora_metal::PreparedRenderTargetFormat::from_dxgi(format)
                        .ok_or(GraphicsError::InvalidDescriptor)
                })
                .collect::<Result<_, _>>()?;
            desc.depth_format = xenora_metal::PreparedDepthFormat::from_dxgi(depth_format)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            desc.attachments = attachments
                .iter()
                .map(|&(_, blend)| phoenix_v371_native_blend(blend))
                .collect::<Result<_, _>>()?;
            Ok(CompiledRdna2Pipeline {
                uses_textures: false,
                msl: Arc::clone(&desc.msl),
                prepared: None,
                prepared_desc: Some(desc),
            })
        },
        move |draw| {
            let reprepared;
            let prepared = match draw
                .prepared
                .and_then(|any| any.downcast_ref::<PreparedRenderPipeline>())
            {
                Some(prepared) => prepared,
                None => {
                    let desc =
                        draw.prepared_desc.ok_or(GraphicsError::NativeMetalRequired)?;
                    reprepared = cached_prepare_render_pipeline(
                        &v36_reprepare_cache,
                        &v36_render_gpu,
                        desc,
                    )?;
                    &reprepared
                }
            };
            if !prepared.vertex_buffer_slots.contains(&0)
                || !prepared.vertex_buffer_slots.contains(&xenora_shader::phoenix_v36_graphics::FAULT_SLOT)
            {
                return Err(GraphicsError::BackendError(
                    "V36 shader reflection disagrees with root/fault ABI".into(),
                ));
            }
            if observe_texture {
                // Even a rejected draw invalidates the previous
                // candidate for its target plane. A retained-target
                // draw only rewrites its own plane's texture, so
                // other planes' packets survive it (per-plane
                // packets); any other draw shape invalidates
                // everything, as the single-slot version did.
                let mut pending = v36_pending_texture
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if draw.retained_target.is_some() {
                    pending.remove(&draw.target_handle);
                } else {
                    pending.clear();
                }
            }
            if !draw.additional.is_empty() {
                let attachments: Vec<_> = std::iter::once(draw.initial_pixels)
                    .chain(draw.additional.iter().copied().map(Some))
                    .map(|initial| xenora_metal::PreparedColorAttachment {
                        clear: draw.clear_color,
                        initial,
                        retained: None,
                    })
                    .collect();
                let outputs = v36_render_gpu
                    .render_with_prepared_color_targets(
                        prepared,
                        &[MetalBufferStream {
                            slot: 0,
                            bytes: draw.root_packet,
                        }],
                        &[],
                        draw.indices.map(|i| (i, draw.vertex_count)),
                        draw.vertex_count,
                        1,
                        [draw.viewport.0, draw.viewport.1],
                        &attachments,
                        &[],
                        &[],
                        Some(xenora_shader::phoenix_v36_graphics::FAULT_SLOT),
                        None,
                        None,
                    )
                    .map_err(backend_error)?;
                return Ok(outputs);
            }
            if let Some(target_token) = draw.retained_target {
                // In-place render into the retained token texture: no
                // initial upload, no readback; returns empty bytes.
                let native = target_token
                    .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                // Opt-in render scaling: present-bound retained draws only.
                // Any refusal (or a failed scaled allocation) falls through
                // to the unscaled in-place draw below, byte-identical.
                // Mip bias: this V36 retained path binds no textures or
                // samplers (the renderer passes none), so there is no
                // translated sampler bias to adjust by
                // `log2(render_w / target_w)` here; sampled draws on other
                // paths are never scaled. Residual shimmer risk is limited
                // to derivative-based effects inside the guest shader
                // itself at the reduced rasterization density.
                {
                    use objc2_metal::{MTLPixelFormat, MTLTexture as _};
                    let present_bound = v36_render_scale.is_some()
                        && v36_presented_handles
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .contains(&draw.target_handle);
                    // Depth is representable at the scaled extent only
                    // when the actual attachment is a single-sample
                    // Depth32Float_Stencil8 token matching the color
                    // viewport (the loader's guest-DSV and synthesized
                    // paths already hand over only viewport-sized
                    // tokens); its scaled counterpart is cached and its
                    // guest clears mirrored (see `mirror_scaled_depth_clear`).
                    let depth_native = draw.depth.and_then(|token| {
                        token
                            .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
                    });
                    let depth_compatible = match (draw.depth, depth_native) {
                        (None, None) => true,
                        (Some(_), Some(depth_token)) => {
                            let texture = depth_token.texture();
                            texture.pixelFormat()
                                == MTLPixelFormat::Depth32Float_Stencil8
                                && texture.sampleCount() == 1
                                && texture.width() == draw.viewport.0
                                && texture.height() == draw.viewport.1
                        }
                        _ => false,
                    };
                    let scaled = scaled_retained_extent(
                        v36_render_scale,
                        draw.viewport,
                        present_bound,
                        depth_compatible,
                        draw.additional.is_empty(),
                        draw.color_format == 28
                            && native.texture().pixelFormat() == MTLPixelFormat::RGBA8Unorm,
                        native.texture().sampleCount() == 1,
                        has_pixel_observer,
                        observe_texture,
                    );
                    if let Some((scaled_w, scaled_h)) = scaled {
                        let cached = {
                            let cache = v36_scaled_tokens
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            cache
                                .get(&draw.target_handle)
                                .filter(|(extent, _)| *extent == [scaled_w, scaled_h])
                                .map(|(_, token)| Arc::clone(token))
                        };
                        let scaled_token = match cached {
                            Some(token) => Some(token),
                            None => {
                                let allocated = scaled_w
                                    .checked_mul(scaled_h)
                                    .and_then(|pixels| pixels.checked_mul(4))
                                    .and_then(|bytes| {
                                        v36_render_gpu
                                            .phoenix_v370_place_typed(
                                                scaled_w,
                                                scaled_h,
                                                1,
                                                false,
                                                bytes,
                                                None,
                                                28,
                                                1,
                                            )
                                            .ok()
                                    })
                                    .map(Arc::new);
                                if let Some(token) = &allocated {
                                    v36_scaled_tokens
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .insert(
                                            draw.target_handle,
                                            ([scaled_w, scaled_h], Arc::clone(token)),
                                        );
                                }
                                allocated
                            }
                        };
                        // Cached scaled depth counterpart, when this draw
                        // carries a (compatible) depth attachment. Failure
                        // forces the unscaled fallback below: a scaled
                        // color draw without its depth counterpart would
                        // silently drop the depth/stencil test.
                        let scaled_depth_token = match (draw.depth, depth_native) {
                            (Some(source_token), Some(source_depth)) => {
                                scaled_depth_token_for(
                                    &v36_scaled_depth_tokens,
                                    &v36_render_gpu,
                                    source_token,
                                    source_depth,
                                    scaled_w,
                                    scaled_h,
                                )
                            }
                            _ => None,
                        };
                        let scaled_token = if draw.depth.is_some()
                            && scaled_depth_token.is_none()
                        {
                            None
                        } else {
                            scaled_token
                        };
                        match scaled_token {
                            Some(token) => {
                                let scaled_depth_arg = match (&scaled_depth_token, draw.depth) {
                                    (Some(scaled_depth), Some(_)) => {
                                        use xenora_metal::{DepthCompare as C, DepthState};
                                        let compare = match draw.depth_state[0] {
                                            1 => C::Never,
                                            2 => C::Less,
                                            3 => C::Equal,
                                            4 => C::LessEqual,
                                            5 => C::Greater,
                                            6 => C::NotEqual,
                                            7 => C::GreaterEqual,
                                            8 => C::Always,
                                            _ => {
                                                return Err(GraphicsError::InvalidDescriptor);
                                            }
                                        };
                                        Some((
                                            &**scaled_depth,
                                            DepthState {
                                                compare,
                                                write: draw.depth_state[1] != 0,
                                            },
                                        ))
                                    }
                                    _ => None,
                                };
                                let scaled_stencil = draw
                                    .depth
                                    .map(|_| (draw.stencil_state, draw.stencil_reference));
                                if v36_retained_queue_enabled {
                                    submit_retained_queued(
                                        &v36_retained_queue,
                                        &v36_render_gpu,
                                        prepared,
                                        draw.root_packet,
                                        draw.indices.map(|i| (i, draw.vertex_count)),
                                        draw.vertex_count,
                                        [scaled_w, scaled_h],
                                        draw.blend_factor,
                                        scaled_depth_arg,
                                        scaled_stencil,
                                        &token,
                                    )?;
                                } else {
                                    v36_render_gpu
                                        .render_retained_with_stencil_checked(
                                            prepared,
                                            MetalBufferStream {
                                                slot: 0,
                                                bytes: draw.root_packet,
                                            },
                                            draw.indices.map(|i| (i, draw.vertex_count)),
                                            draw.vertex_count,
                                            [scaled_w, scaled_h],
                                            xenora_shader::phoenix_v36_graphics::FAULT_SLOT,
                                            draw.blend_factor,
                                            scaled_depth_arg,
                                            scaled_stencil,
                                            token.checked_color_target().map_err(backend_error)?,
                                        )
                                        .map_err(backend_error)?;
                                }
                                // Publish the scaled extent for the texture
                                // observer; the present stage upscales the
                                // scaled source to the drawable (spatial when
                                // enabled, otherwise the bilinear quad).
                                v36_pending_texture
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .insert(
                                        draw.target_handle,
                                        PendingTextureFrame {
                                            handle: draw.target_handle,
                                            source: xenora_metal::presentation::TextureFrameSource(
                                                token.texture().clone(),
                                            ).into(),
                                            width: scaled_w,
                                            height: scaled_h,
                                            slot: None,
                                        },
                                    );
                                return Ok(vec![Vec::new()]);
                            }
                            None => {
                                if !scaled_alloc_warned.swap(true, Ordering::Relaxed) {
                                    eprintln!(
                                        "[render-scale] scaled token allocation failed; falling back to unscaled retained draws"
                                    );
                                }
                            }
                        }
                    }
                }
                let depth_arg = if let Some(token) = draw.depth {
                    use xenora_metal::{DepthCompare as C, DepthState};
                    let compare = match draw.depth_state[0] {
                        1 => C::Never,
                        2 => C::Less,
                        3 => C::Equal,
                        4 => C::LessEqual,
                        5 => C::Greater,
                        6 => C::NotEqual,
                        7 => C::GreaterEqual,
                        8 => C::Always,
                        _ => return Err(GraphicsError::InvalidDescriptor),
                    };
                    Some((
                        token
                            .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
                            .ok_or(GraphicsError::InvalidDescriptor)?,
                        DepthState {
                            compare,
                            write: draw.depth_state[1] != 0,
                        },
                    ))
                } else {
                    None
                };
                if v36_retained_queue_enabled {
                    submit_retained_queued(
                        &v36_retained_queue,
                        &v36_render_gpu,
                        prepared,
                        draw.root_packet,
                        draw.indices.map(|i| (i, draw.vertex_count)),
                        draw.vertex_count,
                        [draw.viewport.0, draw.viewport.1],
                        draw.blend_factor,
                        depth_arg,
                        draw.depth
                            .map(|_| (draw.stencil_state, draw.stencil_reference)),
                        native,
                    )?;
                } else {
                    v36_render_gpu
                        .render_retained_with_stencil_checked(
                            prepared,
                            MetalBufferStream {
                                slot: 0,
                                bytes: draw.root_packet,
                            },
                            draw.indices.map(|i| (i, draw.vertex_count)),
                            draw.vertex_count,
                            [draw.viewport.0, draw.viewport.1],
                            xenora_shader::phoenix_v36_graphics::FAULT_SLOT,
                            draw.blend_factor,
                            depth_arg,
                            draw.depth
                                .map(|_| (draw.stencil_state, draw.stencil_reference)),
                            native.checked_color_target().map_err(backend_error)?,
                        )
                        .map_err(backend_error)?;
                }
                // Only RGBA textures are eligible for the window observer.
                if draw.color_format == 28 && observe_texture {
                    v36_pending_texture
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(
                            draw.target_handle,
                            PendingTextureFrame {
                                handle: draw.target_handle,
                                source: xenora_metal::presentation::TextureFrameSource(
                                    native.texture().clone(),
                                ).into(),
                                width: draw.viewport.0,
                                height: draw.viewport.1,
                                slot: None,
                            },
                        );
                }
                return Ok(vec![Vec::new()]);
            }
            if let Some(token) = draw.depth {
                use xenora_metal::{DepthCompare as C, DepthState};
                let compare = match draw.depth_state[0] {
                    1 => C::Never,
                    2 => C::Less,
                    3 => C::Equal,
                    4 => C::LessEqual,
                    5 => C::Greater,
                    6 => C::NotEqual,
                    7 => C::GreaterEqual,
                    8 => C::Always,
                    _ => return Err(GraphicsError::InvalidDescriptor),
                };
                let depth = token
                    .downcast_ref::<xenora_metal::resources::PhoenixV16Msaa>()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                return v36_render_gpu
                    .phoenix_v371_render_stencil_checked(
                        prepared,
                        MetalBufferStream {
                            slot: 0,
                            bytes: draw.root_packet,
                        },
                        draw.indices.map(|i| (i, draw.vertex_count)),
                        draw.vertex_count,
                        [draw.viewport.0, draw.viewport.1],
                        draw.clear_color,
                        draw.initial_pixels,
                        xenora_shader::phoenix_v36_graphics::FAULT_SLOT,
                        depth,
                        DepthState {
                            compare,
                            write: draw.depth_state[1] != 0,
                        },
                        draw.stencil_state,
                        draw.stencil_reference,
                        draw.blend_factor,
                    )
                    .map(|pixels| vec![pixels])
                    .map_err(backend_error);
            }
            if draw.color_format != 28 {
                return v36_render_gpu
                    .render_with_prepared_pipeline_raw_checked(
                        prepared,
                        MetalBufferStream {
                            slot: 0,
                            bytes: draw.root_packet,
                        },
                        draw.indices.map(|i| (i, draw.vertex_count)),
                        draw.vertex_count,
                        1,
                        [draw.viewport.0, draw.viewport.1],
                        draw.clear_color,
                        draw.initial_pixels,
                        xenora_shader::phoenix_v36_graphics::FAULT_SLOT,
                        draw.blend_factor,
                    )
                    .map(|pixels| vec![pixels])
                    .map_err(backend_error);
            }
            v36_render_gpu
                .render_with_prepared_pipeline_checked(
                    prepared,
                    MetalBufferStream {
                        slot: 0,
                        bytes: draw.root_packet,
                    },
                    draw.indices.map(|i| (i, draw.vertex_count)),
                    draw.vertex_count,
                    1,
                    [draw.viewport.0, draw.viewport.1],
                    draw.clear_color,
                    draw.initial_pixels,
                    xenora_shader::phoenix_v36_graphics::FAULT_SLOT,
                    draw.blend_factor,
                )
                .map(|pixels| vec![pixels])
                .map_err(backend_error)
        },
    );
    let v366_clear_gpu = Arc::clone(&gpu);
    graphics.set_phoenix_v36_6_color_clear(move |format, extent, color| {
        let format = xenora_metal::PreparedRenderTargetFormat::from_dxgi(format)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        v366_clear_gpu
            .phoenix_v366_clear_color(format, extent, color)
            .map_err(backend_error)
    });
    struct HeadlessPresenter(MetalPresenter);

    // SAFETY: Constructed exclusively with `new_headless_presenter` (which holds
    // Metal device/queue/shared-event/ring textures, without a CoreAnimation layer)
    // and synchronized behind a `Mutex`.
    unsafe impl Send for HeadlessPresenter {}

    // Async retirement must not lose command errors silently: frames
    // submitted with `finish()` are normally collected by the next
    // flight-limit retirement in `acquire_frame` (or by `flush` on sampled
    // readback frames), but the final in-flight frames of a session would
    // otherwise never be retired. Flush on drop and report any error,
    // mirroring `RetainedDrawQueue`'s drop in xenora-metal. Never panics.
    impl Drop for HeadlessPresenter {
        fn drop(&mut self) {
            if let Err(error) = self.0.flush() {
                eprintln!("[presentation] unretired headless frames failed on teardown: {error}");
            }
        }
    }

    let present_gpu = Arc::clone(&gpu);
    let presenter_pending_texture = Arc::clone(&pending_texture);
    let presenter_presented_handles = Arc::clone(&presented_handles);
    let presenter_render_scale = render_scale;
    let presenter_texture_cache = Arc::clone(&sampled_texture_cache);
    // Last reported `(sequence, uploads, hits, upload_bytes)` snapshot
    // for the periodic uploads-per-frame report below.
    let presenter_upload_report: Arc<Mutex<(u64, u64, u64, u64)>> =
        Arc::new(Mutex::new((0, 0, 0, 0)));
    // Pooled verification-readback buffer for the headless routes
    // below: capacity (and bytes) survive between frames; see
    // `prepare_pooled_readback`. The presenter-slot lock already
    // serializes the headless route, so this lock is uncontended.
    let presenter_readback_pool: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let presenter_slot: Mutex<Option<HeadlessPresenter>> = Mutex::new(None);
    let scaled_headless = config.explicit_output_resolution && frame_observer.is_none();
    graphics.set_resource_presenter(move |pixels, width, height, sequence, handle| {
        // Present-bound proxy bookkeeping for render scaling: remember
        // every handle ever presented on the single-handle present route.
        // Multi-plane presents pass no single handle; their present-bound
        // handles are learned from the pending frame below instead.
        if presenter_render_scale.is_some()
            && let Some(handle) = handle
        {
            presenter_presented_handles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(handle);
        }
        // A loader present ends the guest frame: textures sampled up
        // to this present stop being current-frame protected, and
        // draws after it start a fresh protected frame (see
        // `SampledTextureCache`). Before every present route so all
        // routes advance the frame exactly once.
        advance_sampled_texture_frame(&presenter_texture_cache);
        // Periodic sampled-texture upload accounting (every 120
        // presents, the same cadence as the readback verification
        // below): uploads/frame rising with changed binds is the
        // same-frame upload path working; see `SampledTextureCache`.
        // Runs before every present route so texture/pixel-observer
        // sessions report too, not only the headless route.
        if sequence != 0
            && sequence % 120 == 0
            && let Ok(mut previous) = presenter_upload_report.lock()
        {
            let now = sampled_texture_cache_counters(&presenter_texture_cache);
            if let Some(report) =
                sampled_texture_upload_report(*previous, sequence, now)
            {
                eprintln!(
                    "[sampled-texture] sequence={sequence} frames={} uploads={} ({:.3}/frame) hits={} ({:.3}/frame) upload_bytes={} ({:.1}/frame) retained_bytes={}",
                    report.frames,
                    report.uploads,
                    report.uploads as f64 / report.frames as f64,
                    report.hits,
                    report.hits as f64 / report.frames as f64,
                    report.upload_bytes,
                    report.upload_bytes as f64 / report.frames as f64,
                    report.retained_bytes,
                );
                *previous = (sequence, now.0, now.1, now.2);
            }
        }
        // Consume-once: take the whole per-plane map (see
        // `PendingTextureSlot`); packets for handles other than this
        // present's are dropped with the map, never carried over.
        let mut pending_map = std::mem::take(
            &mut *presenter_pending_texture
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        // Present-bound learning for multi-plane presents: they may
        // pass no single handle above, so also record each pending
        // frame's handle when a frame produced since the previous
        // present matches this presented extent.
        if presenter_render_scale.is_some() {
            for pending_frame in pending_map.values() {
                if pending_frame_matches_present_extent(
                    (pending_frame.width, pending_frame.height),
                    (width, height),
                    presenter_render_scale.unwrap_or(1.0),
                ) {
                    presenter_presented_handles
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(pending_frame.handle);
                }
            }
        }
        // Pre-filter pending identity for the seam trace below: the
        // extraction drops packets whose handle is not this present's
        // handle, and that drop is exactly the difference between
        // the Texture and Pixels routes.
        let mut pending_before_filter: Vec<(GraphicsHandle, usize, usize)> = pending_map
            .values()
            .map(|frame| (frame.handle, frame.width, frame.height))
            .collect();
        pending_before_filter.sort_by_key(|(frame_handle, _, _)| frame_handle.to_u64());
        let pending = handle.and_then(|handle| pending_map.remove(&handle));
        let pending_extent = pending.as_ref().map(|p| (p.width, p.height));
        // A scaled pending texture legitimately differs from the loader
        // frame extent; route it as a match so the texture observer (and
        // its present-stage upscale) consumes it instead of the full-res
        // shadow bytes. Unscaled pending extents are unchanged.
        let scaled_pending_match = match (presenter_render_scale, pending_extent) {
            (Some(scale), Some(pending)) => {
                NativeCompute::scaled_render_extent([width, height], scale)
                    == Some([pending.0, pending.1])
            }
            _ => false,
        };
        let routed_frame_extent = if scaled_pending_match {
            pending_extent.unwrap_or((width, height))
        } else {
            (width, height)
        };
        let route = present_route(
            frame_observer.is_some(),
            frame_texture_observer.is_some(),
            pending_extent,
            routed_frame_extent,
        );
        // Capped observer-seam trace: which packet kind this present
        // hands the window, and the loader pixels it was handed.
        // On the Texture route the pixels are dropped in favour of
        // the retained texture, so their hash is the evidence that
        // the two payloads diverged; on the Pixels route this hash
        // must equal the loader's composed-frame hash for the same
        // sequence, which narrows any later loss to the window-side
        // packet/encode hops. First eight presents, then every 120th.
        if present_seam_enabled() && (sequence <= 8 || sequence % 120 == 0) {
            let (hash, varied, nonblack) = present_seam_content_stats(pixels);
            eprintln!(
                "[PHOENIX-PRESENT-SEAM] seq={sequence} route={route:?} handle={handle:?} pending_before_filter={pending_before_filter:?} pending_extent={pending_extent:?} pixels_hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} bytes={} has_pixel_observer={} has_texture_observer={}",
                pixels.get(..4),
                pixels.len(),
                frame_observer.is_some(),
                frame_texture_observer.is_some(),
            );
            // Opt-in pixel dump (XENORA_DUMP_PRESENT_FRAMES, unset =
            // zero behaviour): the exact loader bytes above, written
            // before routing so the file captures what the seam was
            // handed even on the Texture route, which drops `pixels`
            // downstream. Dump gate is seq<=8 + exactly seq120 (see
            // `present_dump_sequence`); the hash in the DUMP line is
            // the seam stats hash just computed, never recomputed.
            // A failed dump logs loudly and the present proceeds
            // unchanged — evidence collection must not break a present.
            let dump_dir = if present_dump_sequence(sequence) {
                present_dump_dir()
            } else {
                late_sample_dir(hash, varied, nonblack)
            };
            if let Some(dir) = dump_dir {
                match write_present_dump_ppm(dir, sequence, pixels, width, height) {
                    Ok(path) => eprintln!(
                        "[PHOENIX-PRESENT-DUMP] seq={sequence} path={} width={width} height={height} hash={hash:016x} varied={varied} nonblack_texels={nonblack} route={route:?}; RGBA8 pixels as-is, alpha stripped, rows top-to-bottom in stored order",
                        path.display()
                    ),
                    Err(error) => eprintln!(
                        "[PHOENIX-PRESENT-DUMP-SKIP] seq={sequence} dir={} width={width} height={height} bytes={} error={error}; frame presented unchanged",
                        dir.display(),
                        pixels.len()
                    ),
                }
            }
        }
        match route {
            PresentRoute::Texture => {
                // `present_route` only returns `Texture` when a
                // texture observer is installed and a pending texture
                // matched; the `if let` keeps this panic-free regardless.
                // Publish the pending texture's own extent (the scaled
                // extent on the render-scale route, the frame extent
                // otherwise).
                if let (Some(observer), Some(pending)) = (&frame_texture_observer, pending) {
                    let PendingTextureFrame {
                        source,
                        width: pending_width,
                        height: pending_height,
                        slot,
                        ..
                    } = pending;
                    observer(source, pending_width, pending_height, sequence, slot);
                }
                return Ok(());
            }
            PresentRoute::Pixels => {
                if let Some(observer) = &frame_observer {
                    observer(pixels, width, height, sequence);
                }
                return Ok(());
            }
            PresentRoute::HeadlessVerify => {
                drop(pending);
                drop(pending_map);
            }
        }
        let verify_sampled = sequence == 1 || sequence % 120 == 0;
        let mut guard = presenter_slot
            .lock()
            .map_err(|_| backend_error("presenter lock poisoned"))?;
        let target_extent = if scaled_headless {
            config.resolution.extent()
        } else {
            (width, height)
        };
        let presenter = &mut match guard.as_mut() {
            Some(existing) => {
                if existing.0.extent() != target_extent {
                    existing
                        .0
                        .resize(target_extent.0, target_extent.1)
                        .map_err(backend_error)?;
                }
                existing
            }
            None => {
                let created = present_gpu
                    .new_headless_presenter(target_extent.0, target_extent.1)
                    .map_err(backend_error)?;
                guard.insert(HeadlessPresenter(created))
            }
        }
        .0;
        let mut frame = presenter.acquire_frame().map_err(backend_error)?;
        if scaled_headless {
            frame
                .encode_present_rgba8_scaled(
                    pixels,
                    width,
                    height,
                    UpscaleFilter::Bilinear,
                    config.resolution.aspect_ratio(),
                )
                .map_err(backend_error)?;
            // Async handoff: `finish` commits and returns without draining
            // the GPU. The presenter enforces the three-frame flight limit
            // at the next `acquire_frame`, whose retirement surfaces any
            // command-buffer error as this closure's error (delayed, in
            // submission order, never swallowed); `flush` on teardown (see
            // `HeadlessPresenter`'s `Drop`) collects the final frames.
            let presented = frame.finish().map_err(backend_error)?;
            // Verify full-frame RGBA8 readback on the first and milestone frames
            // without imposing per-frame multi-megabyte CPU readbacks on every frame.
            if verify_sampled {
                // Waiting is reserved for this readback: `flush` completes
                // every submitted frame (surfacing async errors in order)
                // before the CPU touches the texture.
                presenter.flush().map_err(backend_error)?;
                // SAFETY: `flush` completed the GPU render pass writing
                // to `presented.texture`, and the mutex prevents concurrent reuse.
                let mut pool = presenter_readback_pool
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                unsafe {
                    read_present_texture_rgba8_pooled(
                        &mut pool,
                        &presented.texture,
                        target_extent.0,
                        target_extent.1,
                    )
                }
                .map_err(backend_error)?;
                if pool.len() != target_extent.0 * target_extent.1 * 4 {
                    return Err(backend_error(
                        "native Metal scaled presentation readback size mismatch",
                    ));
                }
            }
        } else {
            frame.encode_upload_rgba8(pixels).map_err(backend_error)?;
            // Deliberately synchronous: this route (no window/texture
            // observer, native extent) exists to verify every frame by
            // CPU readback below, and the mismatch must surface from this
            // present call. Waiting is reserved for readback; the async
            // `finish` handoff above covers the production scaled path.
            let presented = frame.finish_and_wait().map_err(backend_error)?;
            // SAFETY: `finish_and_wait` completed the Metal command buffer writing to
            // `presented.texture`, and the lock prevents any concurrent reuse.
            let mut pool = presenter_readback_pool
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            unsafe {
                read_present_texture_rgba8_pooled(&mut pool, &presented.texture, width, height)
            }
            .map_err(backend_error)?;
            let matches = pool.as_slice() == pixels;
            drop(pool);
            if !matches {
                return Err(backend_error("native Metal presentation readback mismatch"));
            }
        }
        if let Some(stats_sink) = &stats_out
            && let Ok(mut slot) = stats_sink.lock()
        {
            *slot = Some(presenter.stats().clone());
        }
        if let Some(observer) = &frame_observer {
            observer(pixels, width, height, sequence);
        }
        Ok(())
    });
    Ok(archive_session)
}

fn profile_draw(
    profile: Option<&MetalRenderProfile>,
    draw: impl FnOnce(bool) -> Result<(Vec<u8>, Option<f64>), GraphicsError>,
) -> Result<Vec<u8>, GraphicsError> {
    let Some(profile) = profile else {
        return draw(false).map(|(pixels, _)| pixels);
    };
    let started = Instant::now();
    let (pixels, gpu_seconds) = draw(true)?;
    let elapsed = Instant::now()
        .checked_duration_since(started)
        .ok_or_else(|| backend_error("Metal profile clock moved backwards"))?;
    let gpu_elapsed = gpu_seconds
        .filter(|&seconds| seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    profile
        .record(elapsed, gpu_elapsed)
        .map_err(backend_error)?;
    Ok(pixels)
}

/// Content-addressed cache for sampled RGBA8 textures.
///
/// The guest draws above hand this module only texel bytes (see
/// `TextureView` in xenora-loader: no resource ID or generation), so the
/// only identity a repeated draw can be recognised by is its content.
/// Every draw re-hashes the current source bytes, which is what makes
/// the cache safe for CPU-written textures (movie planes and the like):
/// a frame whose bytes changed hashes differently, misses, and is
/// uploaded afresh exactly as before this cache existed; a frame whose
/// bytes are unchanged hits and skips the allocation and the
/// `replaceRegion` copy entirely.
///
/// On a miss the upload allocates a *new* texture rather than rewriting
/// the cached one with `replaceRegion`. Apple's docs put coherence for
/// Shared-storage textures on the caller ("ensure that all changes you
/// schedule … complete before accessing that resource on the other
/// processor", MTLStorageMode.shared), and a cached texture may still
/// be sampled by an in-flight draw; never mutating a cached texture
/// keeps the previous per-draw aliasing semantics intact. The cost of
/// a miss is the same upload the code always paid.
///
/// Bounded FIFO (hits refresh position): at most
/// `SAMPLED_TEXTURE_CACHE_MAX_ENTRIES` textures and
/// `SAMPLED_TEXTURE_CACHE_MAX_BYTES` of RGBA8 texels are retained; a
/// single texture larger than the byte budget is never cached.
/// `XENORA_TEXTURE_CACHE=0` disables the cache (every draw uploads,
/// byte for byte the pre-cache behaviour).
///
/// Eviction uses hysteresis so a cache sitting at its cap does not shed
/// one texture per insert (only for the title to re-request it on the
/// next frame): inserts below the high-water marks above evict nothing,
/// and an insert that crosses a high-water mark evicts least-recently
/// used entries in one batch down to the low-water marks
/// (`SAMPLED_TEXTURE_CACHE_LOW_ENTRIES` / `..._LOW_BYTES`, three quarters
/// of the high marks), so following inserts pay no eviction scan until
/// the high marks are crossed again.
///
/// Two classes are never evicted:
/// - textures sampled in the current frame (their `sampled_frame`
///   equals the cache's current frame, advanced by
///   `advance_sampled_texture_frame` at each loader present): evicting
///   one mid-frame would force a re-upload when a later draw in the
///   same frame binds it again;
/// - pinned UI-atlas-sized textures (at most 256x256, see
///   `sampled_texture_is_pinned`): small, hot, and cheap to keep.
///
/// If every retained entry is protected or pinned and the incoming
/// texture still would not fit under the high-water marks, the incoming
/// texture is used uncached (the pre-cache upload path) instead of
/// evicting a protected entry or exceeding the bounds, and no entry is
/// evicted for an insert that cannot be retained anyway. Eviction only
/// ever drops the cache's own reference; guest data is unaffected and a
/// caller still holding the texture keeps it alive.
///
/// Wired-memory guardrail (ScarlettMac post-opening lesson: two native
/// streaming attempts there hit the macOS memory guard at 231 s / 105 s;
/// its surviving config also dropped the finest mip and cut draw
/// distance to stop post-opening texture growth, and this runner's
/// sampled uploads are single-level level-0 only, so there is no mip
/// chain here to drop): the byte/entry caps above bound this cache,
/// but not device-wide wired allocation. When the device probe in
/// `SampledTextureCache::memory_probe` reports allocated bytes at or
/// above the recommended working set, a freshly uploaded texture is
/// used for its draw uncached instead of being retained, and one LRU
/// batch is evicted down to the low-water byte mark. The same probe
/// also runs at frame advance (see `advance_sampled_texture_frame`):
/// at most every 120 presents, over-target pressure sheds one LRU
/// batch down to the much lower pressure low-water mark
/// (`SAMPLED_TEXTURE_PRESSURE_LOW_BYTES`), so an idle cache under
/// pressure shrinks at present boundaries instead of only on the
/// next miss-insert; below the target it never shrinks there. The
/// draw itself
/// is never refused or deferred; only retention changes. Apple
/// describes the recommended working set as an approximation for good
/// performance, not a quota (see `MetalDeviceMemory` in xenora-metal),
/// so this is a conservative retention policy, and an unknown (zero)
/// recommendation never refuses.
///
/// Scheduling: there is deliberately no per-frame time slice or
/// per-frame byte budget for uploads in this module, and no deferral
/// queue. The Victory-xmem evidence
/// (`artifacts/oracle/VIctory-xmem/docs/DESIGN-TEXTURE-PASS.md`)
/// measured a 5 ms per 33 ms time-sliced texture pass on the recording
/// thread: 88% of passes cut for time, mean write-to-screen 1.48 s
/// and p90 over 8 s, against 25 ms with no bound. Xenora's equivalent
/// path must not reproduce that: changed bytes hash to a new key,
/// miss, and the `upload()` closure runs synchronously inside the
/// same draw call that binds the texture, before that draw renders.
/// Nothing waits for a later frame. The cache caps above are
/// retention bounds only — eviction and the oversize bypass change
/// what is kept, never when an upload happens; an oversize texture
/// still uploads in the draw that binds it. The uncaching BC1 path in
/// `render_sampled` likewise uploads on every draw that binds it.
///
/// Counters: `uploads`, `hits` and `upload_bytes` on
/// `SampledTextureCache` count completed uploads (a miss whose
/// upload succeeded; a duplicate peer upload that loses the insert
/// race was still performed and still counts), cache hits, and the
/// RGBA8 bytes uploaded; `bytes` is the retained-bytes gauge,
/// reported as `retained_bytes` alongside those rates. The presenter
/// reports their per-frame rates
/// every 120 present sequences (see `sampled_texture_upload_report`)
/// so a future deferral would show up as uploads lagging changed
/// binds instead of landing in the frame that binds them.
///
/// No turn gate: between a draw building its key and the pick below
/// there is no frame counter, modulo, sampling or backoff — every
/// submit of these single-level, tightly packed textures hashes the
/// live bytes its slice points at right now, so a guest rewriting a
/// movie plane between submits always hashes to a different key and
/// can never be handed the previous frame's texture, however many
/// unchanged submits came before it. (The longroad failure this
/// guards against hashed guarded textures only every eighth frame,
/// cycling stale frames from a three-buffer ring.) The `% 120`
/// cadences in this file sample only the periodic report above,
/// presenter readback verification, and the frame-advance pressure
/// probe, never uploads; the
/// uncached BC1 path uploads on every draw and reuses nothing.
/// `stale_frame_uploads_prevented` counts the submits where this
/// mattered: content changed since the last submit of the same
/// shape, resolved from the current bytes (a fresh upload, or a
/// retained texture for identical content, e.g. a ring turn back).
const SAMPLED_TEXTURE_CACHE_MAX_ENTRIES: usize = 512;
const SAMPLED_TEXTURE_CACHE_MAX_BYTES: usize = 512 * 1024 * 1024;
const SAMPLED_TEXTURE_CACHE_LOW_ENTRIES: usize = 384;
const SAMPLED_TEXTURE_CACHE_LOW_BYTES: usize = 384 * 1024 * 1024;
/// Retained-byte low-water mark for device-pressure eviction at frame
/// advance (see `advance_sampled_texture_frame`): far below the
/// miss-insert low-water mark above, because pressure — not the cache
/// caps — is what is being shed.
const SAMPLED_TEXTURE_PRESSURE_LOW_BYTES: usize = 64 * 1024 * 1024;
/// Presents between device-memory probes at frame advance, matching
/// the periodic upload-report cadence (every 120 present sequences).
const SAMPLED_TEXTURE_PRESSURE_PROBE_INTERVAL_PRESENTS: u64 = 120;
/// Largest width/height (inclusive) of a texture pinned from eviction.
const SAMPLED_TEXTURE_PIN_MAX_DIMENSION: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SampledTextureKey {
    hash_lo: u64,
    hash_hi: u64,
    width: u32,
    height: u32,
    /// Levels in the source view from `mip_level`, and the guest level these
    /// bytes were read from. Part of the key so two levels of one resource
    /// never share (or evict) each other's entry: eviction is per mip.
    mip_levels: u32,
    mip_level: u32,
    /// Codes the source formats the RGBA8 renderers accept.
    format_code: u8,
}

/// The part of a key that stays fixed when a guest rewrites the same
/// plane in place between submits: extent, source format and the mip
/// subresource. The runner receives no resource identity (`TextureView`
/// is only format, extent, mip metadata and the current bytes), so this
/// shape is the finest "same texture, new frame" identity a submit can be
/// compared against; the exact-content key above still makes the
/// pick itself, so conflating two same-shape textures here can only
/// move the diagnostic counter, never reuse wrong bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SampledTextureShape {
    width: u32,
    height: u32,
    mip_levels: u32,
    mip_level: u32,
    format_code: u8,
}

impl SampledTextureShape {
    fn of(key: SampledTextureKey) -> Self {
        Self {
            width: key.width,
            height: key.height,
            mip_levels: key.mip_levels,
            mip_level: key.mip_level,
            format_code: key.format_code,
        }
    }
}

struct SampledTextureEntry {
    texture: Arc<MetalRgba8Texture>,
    /// Cache frame in which this texture was last sampled (hit or
    /// inserted). Entries whose frame equals the cache's current frame
    /// are protected from eviction for the rest of that frame.
    sampled_frame: u64,
}

#[derive(Default)]
struct SampledTextureCache {
    textures: HashMap<SampledTextureKey, SampledTextureEntry>,
    /// Insertion order, refreshed on hit; the front is evicted first.
    order: VecDeque<SampledTextureKey>,
    /// Retained RGBA8 texel bytes (`width * height * 4` per entry).
    bytes: usize,
    /// Frame epoch, advanced at each loader present
    /// (`advance_sampled_texture_frame`); starts at 0, so entries
    /// sampled before the first present are protected until then.
    current_frame: u64,
    /// Completed sampled-texture uploads (cache misses and the
    /// uncached BC1 path), whether or not the result was retained.
    uploads: u64,
    /// Draws served by a cache hit (no upload performed).
    hits: u64,
    /// RGBA8-equivalent texel bytes uploaded by the uploads above.
    upload_bytes: u64,
    /// Content key of the most recent successful submit per shape
    /// (see `SampledTextureShape`); diagnostic only — the pick never
    /// reads this. Bounded at `SAMPLED_TEXTURE_CACHE_MAX_ENTRIES`
    /// shapes, beyond which new shapes are simply not tracked.
    last_submitted: HashMap<SampledTextureShape, SampledTextureKey>,
    /// Successful submits whose content differed from the previous
    /// successful submit of the same shape, and which therefore
    /// resolved to a texture built from the current bytes rather
    /// than the previous frame's texture for that shape. First
    /// submits of a shape and unchanged resubmits do not count.
    /// Under concurrent same-shape submits this reflects lock
    /// acquisition order; it is a diagnostic, not a gate.
    stale_frame_uploads_prevented: u64,
    /// `(allocated_bytes, recommended_working_set_bytes)` probe for
    /// the wired-memory guardrail above; `None` (tests) disables it.
    /// The probe only queries the device and never touches this
    /// cache, so it may run under the cache lock.
    memory_probe: Option<SampledTextureMemoryProbe>,
    /// Cache-miss uploads whose retention was refused by the
    /// wired-memory guardrail; diagnostic only.
    retention_refused_over_working_set: u64,
}

impl SampledTextureCache {
    /// Record one successful submit (a hit, or a completed upload)
    /// of `key` and report whether its content changed since the
    /// previous submit of the same shape. Every changed submit
    /// increments `stale_frame_uploads_prevented`: by construction
    /// of the exact-key pick such a submit is never served the
    /// previous frame's texture, so the stale use it would have
    /// been under any turn-skipping scheme is prevented. Called
    /// under the cache lock on every resolution path of
    /// `cached_sampled_rgba8_texture` (hit, disabled, oversize and
    /// duplicate-peer included), never before or instead of the
    /// upload itself.
    fn record_submit(&mut self, key: SampledTextureKey) -> bool {
        let shape = SampledTextureShape::of(key);
        let changed = self
            .last_submitted
            .get(&shape)
            .is_some_and(|&last| last != key);
        if changed {
            self.stale_frame_uploads_prevented =
                self.stale_frame_uploads_prevented.saturating_add(1);
        }
        if self.last_submitted.contains_key(&shape)
            || self.last_submitted.len() < SAMPLED_TEXTURE_CACHE_MAX_ENTRIES
        {
            self.last_submitted.insert(shape, key);
        }
        changed
    }
}

// SAFETY: every access to the cache is serialized by its `Mutex`. A
// texture is published into the cache only after its upload completed
// on the uploading thread, and a cached texture is never rewritten
// afterwards (`replaceRegion` runs only on a freshly allocated texture
// before publication), so sharing a cached texture between draw
// threads only ever reads immutable contents. The `objc2` MTLTexture
// trait object carries no Send/Sync markers; Metal textures may be
// shared between encoders.
unsafe impl Send for SampledTextureCache {}

type SampledTextureCacheHandle = Arc<Mutex<SampledTextureCache>>;

/// Device-memory probe returning `(allocated_bytes,
/// recommended_working_set_bytes)`; see
/// `SampledTextureCache::memory_probe`.
type SampledTextureMemoryProbe = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;

fn new_sampled_texture_cache() -> SampledTextureCacheHandle {
    Arc::new(Mutex::new(SampledTextureCache::default()))
}

fn new_sampled_texture_cache_with_memory_probe(
    probe: SampledTextureMemoryProbe,
) -> SampledTextureCacheHandle {
    Arc::new(Mutex::new(SampledTextureCache {
        memory_probe: Some(probe),
        ..SampledTextureCache::default()
    }))
}

fn sampled_texture_cache_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("XENORA_TEXTURE_CACHE").as_deref() != Ok("0"))
}

fn splitmix64(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11ae);
    value ^ (value >> 31)
}

/// Two independent 64-bit mixes over the byte stream (8-byte words plus
/// the tail), seeded with the length. Deliberately not cryptographic:
/// it only has to tell "this frame's bytes differ" from "they do not"
/// for textures the guest itself supplied.
fn sampled_texture_content_hash(bytes: &[u8]) -> (u64, u64) {
    let len = bytes.len() as u64;
    let mut lo = 0xcbf2_9ce4_8422_2325 ^ len.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut hi = 0x8422_2325_cbf2_9ce4 ^ len.rotate_left(31);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
        lo = (lo ^ word).wrapping_mul(0x0000_0100_0000_01b3);
        hi = hi
            .wrapping_add(word.rotate_left(23))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        hi ^= hi >> 29;
    }
    for &byte in chunks.remainder() {
        let word = u64::from(byte);
        lo = (lo ^ word).wrapping_mul(0x0000_0100_0000_01b3);
        hi = hi
            .wrapping_add(word.rotate_left(17))
            .wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    (splitmix64(lo), splitmix64(hi ^ lo.rotate_left(27)))
}

/// Cache key for one sampled texture, or `None` for a format the RGBA8
/// renderers do not accept (callers reject those before reaching here).
fn sampled_texture_key(
    format: TextureFormat,
    width: u32,
    height: u32,
    source_bytes: &[u8],
) -> Option<SampledTextureKey> {
    sampled_texture_key_with_hash(format, width, height, source_bytes, None)
}

fn sampled_texture_key_with_hash(
    format: TextureFormat,
    width: u32,
    height: u32,
    source_bytes: &[u8],
    known_hash: Option<(u64, u64)>,
) -> Option<SampledTextureKey> {
    sampled_texture_key_for_level(format, width, height, 1, 0, source_bytes, known_hash)
}

/// As [`sampled_texture_key_with_hash`], with the source view's mip metadata
/// (see [`SampledTextureKey::mip_levels`]) so each guest level keys its own
/// cache entry.
fn sampled_texture_key_for_level(
    format: TextureFormat,
    width: u32,
    height: u32,
    mip_levels: u32,
    mip_level: u32,
    source_bytes: &[u8],
    known_hash: Option<(u64, u64)>,
) -> Option<SampledTextureKey> {
    let format_code = match format {
        TextureFormat::Rgba8Unorm => 0,
        TextureFormat::R8Unorm => 1,
        TextureFormat::Rgba16Float => 2,
        // Stencil plane (DXGI 22): distinct cache code so its packed
        // bytes never hit an entry uploaded for another format; the
        // uploaded texture itself is the (0, stencil, 0, 255) expansion.
        TextureFormat::X32TypelessG8X24Uint => 3,
        TextureFormat::Bc3Unorm => 4,
        TextureFormat::Bc7Unorm => 5,
        // A8 and R8 have identical source sizes but different sampled channels.
        TextureFormat::A8Unorm => 6,
        _ => return None,
    };
    let (hash_lo, hash_hi) =
        known_hash.unwrap_or_else(|| sampled_texture_content_hash(source_bytes));
    Some(SampledTextureKey {
        hash_lo,
        hash_hi,
        width,
        height,
        mip_levels,
        mip_level,
        format_code,
    })
}

fn sampled_texture_bytes(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
}

/// UI-atlas-sized textures are pinned: never evicted, however old.
/// Bounded by the cache caps themselves (at most
/// `SAMPLED_TEXTURE_CACHE_MAX_ENTRIES` entries of at most 256x256x4
/// bytes each), so pinning cannot grow retention past the bounds.
fn sampled_texture_is_pinned(width: u32, height: u32) -> bool {
    (1..=SAMPLED_TEXTURE_PIN_MAX_DIMENSION).contains(&width)
        && (1..=SAMPLED_TEXTURE_PIN_MAX_DIMENSION).contains(&height)
}

/// Whether retaining a just-uploaded sampled texture is refused by
/// the wired-memory guardrail: the device already reports allocated
/// bytes at or above the governor *target* — the recommended working
/// set minus the Wine reference launcher headroom (`max(budget/16, 256 MiB)`, mirroring
/// `MetalDeviceMemory::target_bytes` in xenora-metal) — so retention
/// stops before the hard recommendation, leaving headroom for the
/// upload itself (already included in that reading). A zero
/// recommendation is unknown and never refuses; see the
/// advisory-not-a-quota note on `MetalDeviceMemory`. Pure so the
/// policy is unit-testable without a GPU.
fn sampled_texture_retention_refused(
    allocated_bytes: u64,
    recommended_working_set_bytes: u64,
) -> bool {
    if recommended_working_set_bytes == 0 {
        return false;
    }
    let margin = (recommended_working_set_bytes / 16).max(256 << 20);
    let target = recommended_working_set_bytes.saturating_sub(margin);
    allocated_bytes >= target
}

/// LRU victims shedding the cache to `low_bytes` after a wired-memory
/// refusal (miss-insert, down to `SAMPLED_TEXTURE_CACHE_LOW_BYTES`) or
/// under device pressure at frame advance (down to
/// `SAMPLED_TEXTURE_PRESSURE_LOW_BYTES`), skipping non-evictable
/// (pinned / current-frame) entries; empty when already at or below
/// the mark, in which case the refusal alone stops further growth.
/// Pure, like [`plan_sampled_texture_eviction`].
fn sampled_texture_over_budget_victims(
    candidates: &[SampledTextureCandidate],
    current_bytes: usize,
    low_bytes: usize,
) -> Vec<SampledTextureKey> {
    let mut victims = Vec::new();
    let mut bytes = current_bytes;
    for candidate in candidates {
        if bytes <= low_bytes {
            break;
        }
        if candidate.evictable {
            victims.push(candidate.key);
            bytes = bytes.saturating_sub(candidate.bytes);
        }
    }
    victims
}

/// One cache entry as the eviction planner sees it, in LRU order.
/// `evictable` is false for pinned textures and for textures sampled
/// in the current frame.
struct SampledTextureCandidate {
    key: SampledTextureKey,
    bytes: usize,
    evictable: bool,
}

/// Plan one insert against the high/low-water marks. Pure (no cache
/// state beyond the candidates and totals passed in) so the hysteresis
/// is unit-testable without a Metal texture.
///
/// Returns the LRU victim keys to drop, and whether the incoming
/// texture fits under the high-water marks after dropping them. Below
/// the high-water marks there are no victims and the insert fits.
/// Above them, victims are taken oldest-first, skipping
/// non-evictable entries, until the totals *including the incoming
/// texture* are at or below the low-water marks; if the evictable
/// entries run out first, the insert still fits when it lands at or
/// below the high-water marks, and does not fit otherwise (the caller
/// then drops nothing and uses the incoming texture uncached).
fn plan_sampled_texture_eviction(
    candidates: &[SampledTextureCandidate],
    current_entries: usize,
    current_bytes: usize,
    incoming_bytes: usize,
) -> (Vec<SampledTextureKey>, bool) {
    let over_high_water = current_entries >= SAMPLED_TEXTURE_CACHE_MAX_ENTRIES
        || current_bytes.saturating_add(incoming_bytes) > SAMPLED_TEXTURE_CACHE_MAX_BYTES;
    if !over_high_water {
        return (Vec::new(), true);
    }
    let mut victims = Vec::new();
    let mut entries = current_entries;
    let mut bytes = current_bytes;
    for candidate in candidates {
        if entries + 1 <= SAMPLED_TEXTURE_CACHE_LOW_ENTRIES
            && bytes.saturating_add(incoming_bytes) <= SAMPLED_TEXTURE_CACHE_LOW_BYTES
        {
            break;
        }
        if !candidate.evictable {
            continue;
        }
        victims.push(candidate.key);
        entries = entries.saturating_sub(1);
        bytes = bytes.saturating_sub(candidate.bytes);
    }
    let fits = entries + 1 <= SAMPLED_TEXTURE_CACHE_MAX_ENTRIES
        && bytes.saturating_add(incoming_bytes) <= SAMPLED_TEXTURE_CACHE_MAX_BYTES;
    (victims, fits)
}

/// End the current frame for `cache`: entries sampled up to now become
/// evictable, and entries sampled afterwards are protected. Called by
/// the presenter closure at each loader present, before any present
/// route runs, so every route advances the frame exactly once.
///
/// Device pressure is also probed here, at most once every
/// `SAMPLED_TEXTURE_PRESSURE_PROBE_INTERVAL_PRESENTS` presents (the
/// upload-report cadence; the frame counter advanced above is the
/// gate, so non-probe presents pay only the increment): when the
/// device probe reports allocated bytes at or above the governor
/// target (`sampled_texture_retention_refused`), one LRU batch is
/// evicted down to `SAMPLED_TEXTURE_PRESSURE_LOW_BYTES`, skipping
/// pinned and current-frame entries exactly as on the miss-insert
/// path. Below the target — and when there is no probe — the cache
/// never shrinks at frame advance: idle retention is untouched.
fn advance_sampled_texture_frame(cache: &SampledTextureCacheHandle) {
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    guard.current_frame = guard.current_frame.saturating_add(1);
    if guard.current_frame % SAMPLED_TEXTURE_PRESSURE_PROBE_INTERVAL_PRESENTS != 0 {
        return;
    }
    let Some(probe) = guard.memory_probe.as_ref() else {
        return;
    };
    // The probe only queries the device; it never re-enters this cache.
    let (allocated, recommended) = probe();
    if !sampled_texture_retention_refused(allocated, recommended) {
        return;
    }
    trim_sampled_texture_cache(&mut guard);
}

fn trim_sampled_texture_cache(guard: &mut SampledTextureCache) {
    let current_frame = guard.current_frame;
    let candidates: Vec<SampledTextureCandidate> = guard
        .order
        .iter()
        .filter_map(|queued| {
            let entry = guard.textures.get(queued)?;
            Some(SampledTextureCandidate {
                key: *queued,
                bytes: sampled_texture_bytes(queued.width, queued.height).unwrap_or(0),
                evictable: !sampled_texture_is_pinned(queued.width, queued.height)
                    && entry.sampled_frame != current_frame,
            })
        })
        .collect();
    let victims = sampled_texture_over_budget_victims(
        &candidates,
        guard.bytes,
        SAMPLED_TEXTURE_PRESSURE_LOW_BYTES,
    );
    if victims.is_empty() {
        return;
    }
    let victim_set: std::collections::HashSet<&SampledTextureKey> = victims.iter().collect();
    guard.order.retain(|queued| !victim_set.contains(queued));
    for victim in victims {
        if guard.textures.remove(&victim).is_some()
            && let Some(evicted_bytes) = sampled_texture_bytes(victim.width, victim.height)
        {
            guard.bytes = guard.bytes.saturating_sub(evicted_bytes);
        }
    }
}

/// Return the texture for `key`, uploading via `upload` on a miss (or
/// unconditionally when the cache is disabled). The upload runs
/// outside the cache lock so concurrent draws are not serialised on
/// Metal work; if a peer inserted the same content first, its texture
/// wins and the duplicate upload is dropped.
fn cached_sampled_rgba8_texture(
    cache: &SampledTextureCacheHandle,
    key: SampledTextureKey,
    upload: impl FnOnce() -> Result<MetalRgba8Texture, GraphicsError>,
) -> Result<Arc<MetalRgba8Texture>, GraphicsError> {
    let enabled = sampled_texture_cache_enabled();
    if enabled {
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let current_frame = guard.current_frame;
        let hit = guard.textures.get_mut(&key).map(|entry| {
            // Sampled by this draw: protect it from eviction for
            // the rest of the current frame.
            entry.sampled_frame = current_frame;
            Arc::clone(&entry.texture)
        });
        if let Some(texture) = hit {
            guard.hits = guard.hits.saturating_add(1);
            guard.record_submit(key);
            if let Some(position) = guard.order.iter().position(|&queued| queued == key)
                && let Some(queued) = guard.order.remove(position)
            {
                guard.order.push_back(queued);
            }
            return Ok(texture);
        }
    }
    let texture = Arc::new(upload()?);
    // The upload has happened, in this draw, whatever the retention
    // decisions below: count it before any return so disabled,
    // oversize and duplicate-peer uploads are all counted.
    record_sampled_texture_upload(
        cache,
        sampled_texture_bytes(key.width, key.height).unwrap_or(0) as u64,
    );
    // The completed upload above is this submit's resolution on every
    // path below (disabled, oversize, duplicate-peer, retained), so
    // record it here, once, after the upload succeeded.
    record_sampled_texture_submit(cache, key);
    if !enabled {
        return Ok(texture);
    }
    let Some(bytes) = sampled_texture_bytes(key.width, key.height) else {
        return Ok(texture);
    };
    if bytes > SAMPLED_TEXTURE_CACHE_MAX_BYTES {
        return Ok(texture);
    }
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    let current_frame = guard.current_frame;
    if let Some(existing) = guard.textures.get_mut(&key) {
        // A peer inserted this content while we uploaded; this draw
        // samples it now, so it joins the current frame's protected set.
        existing.sampled_frame = current_frame;
        return Ok(Arc::clone(&existing.texture));
    }
    // Hysteresis: below the high-water marks this plans no victims; at
    // or above them it plans one LRU batch down to the low-water
    // marks, skipping pinned and current-frame entries. The scan is
    // the retained order, bounded by the entry cap.
    let candidates: Vec<SampledTextureCandidate> = guard
        .order
        .iter()
        .filter_map(|queued| {
            let entry = guard.textures.get(queued)?;
            Some(SampledTextureCandidate {
                key: *queued,
                bytes: sampled_texture_bytes(queued.width, queued.height).unwrap_or(0),
                evictable: !sampled_texture_is_pinned(queued.width, queued.height)
                    && entry.sampled_frame != current_frame,
            })
        })
        .collect();
    // Wired-memory guardrail: over the device's recommended working
    // set, retain nothing new (this draw still uses its upload) and
    // shed one LRU batch to the low-water mark. The probe only
    // queries the device; it never re-enters this cache.
    let over_working_set = guard.memory_probe.as_ref().is_some_and(|probe| {
        let (allocated, recommended) = probe();
        sampled_texture_retention_refused(allocated, recommended)
    });
    if over_working_set {
        guard.retention_refused_over_working_set =
            guard.retention_refused_over_working_set.saturating_add(1);
        let victims = sampled_texture_over_budget_victims(
            &candidates,
            guard.bytes,
            SAMPLED_TEXTURE_CACHE_LOW_BYTES,
        );
        if !victims.is_empty() {
            let victim_set: std::collections::HashSet<&SampledTextureKey> =
                victims.iter().collect();
            guard.order.retain(|queued| !victim_set.contains(queued));
            for victim in victims {
                if guard.textures.remove(&victim).is_some()
                    && let Some(evicted_bytes) = sampled_texture_bytes(victim.width, victim.height)
                {
                    guard.bytes = guard.bytes.saturating_sub(evicted_bytes);
                }
            }
        }
        return Ok(texture);
    }
    let (victims, fits) =
        plan_sampled_texture_eviction(&candidates, guard.textures.len(), guard.bytes, bytes);
    if !fits {
        // Everything retainable is pinned or protected this frame:
        // drop nothing, and let this draw use its fresh upload
        // uncached rather than breaking either protection.
        return Ok(texture);
    }
    if !victims.is_empty() {
        let victim_set: std::collections::HashSet<&SampledTextureKey> = victims.iter().collect();
        guard.order.retain(|queued| !victim_set.contains(queued));
        for victim in victims {
            if guard.textures.remove(&victim).is_some()
                && let Some(evicted_bytes) = sampled_texture_bytes(victim.width, victim.height)
            {
                guard.bytes = guard.bytes.saturating_sub(evicted_bytes);
            }
        }
    }
    guard.textures.insert(
        key,
        SampledTextureEntry {
            texture: Arc::clone(&texture),
            sampled_frame: current_frame,
        },
    );
    guard.order.push_back(key);
    guard.bytes += bytes;
    Ok(texture)
}

/// Count one completed sampled-texture upload of `bytes` RGBA8-equivalent
/// texel bytes. Called on the uploading draw thread, in the same draw
/// that binds the texture; never deferred.
fn record_sampled_texture_upload(cache: &SampledTextureCacheHandle, bytes: u64) {
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    guard.uploads = guard.uploads.saturating_add(1);
    guard.upload_bytes = guard.upload_bytes.saturating_add(bytes);
}

/// `(uploads, hits, upload_bytes, retained_bytes)` counters for
/// `cache`. The first three are cumulative; `retained_bytes` is a
/// gauge — the RGBA8 texel bytes retained right now (`guard.bytes`),
/// not a delta.
fn sampled_texture_cache_counters(cache: &SampledTextureCacheHandle) -> (u64, u64, u64, u64) {
    let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    (
        guard.uploads,
        guard.hits,
        guard.upload_bytes,
        guard.bytes as u64,
    )
}

/// Record a successful upload-resolved submit of `key` (see
/// `SampledTextureCache::record_submit`); the hit path records under
/// the lock it already holds instead of calling this.
fn record_sampled_texture_submit(
    cache: &SampledTextureCacheHandle,
    key: SampledTextureKey,
) -> bool {
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    guard.record_submit(key)
}

/// Per-interval upload rates between two counter snapshots.
/// `previous` and the return carry `(sequence, uploads, hits,
/// upload_bytes)`; `None` when no present sequence advanced, so a
/// repeated report at the same sequence never divides by zero or
/// double-counts. Deltas saturate at zero if a counter ever went
/// backwards (it cannot today: counters only increase).
struct SampledTextureUploadReport {
    frames: u64,
    uploads: u64,
    hits: u64,
    upload_bytes: u64,
    /// Retained texel bytes at `now` (gauge snapshot, not a delta).
    retained_bytes: u64,
}

fn sampled_texture_upload_report(
    previous: (u64, u64, u64, u64),
    sequence: u64,
    now: (u64, u64, u64, u64),
) -> Option<SampledTextureUploadReport> {
    let frames = sequence.checked_sub(previous.0)?;
    if frames == 0 {
        return None;
    }
    Some(SampledTextureUploadReport {
        frames,
        uploads: now.0.saturating_sub(previous.1),
        hits: now.1.saturating_sub(previous.2),
        upload_bytes: now.2.saturating_sub(previous.3),
        retained_bytes: now.3,
    })
}

/// PHOENIX_V87 research dump: `XENORA_DUMP_SAMPLED_TEXTURE=1` writes the first
/// sampled texture uploaded by this process to `artifacts/` as a PPM (RGBA8 and
/// R8 sources) and prints its shape, format, content hash and a few statistics.
///
/// This separates a black *frame* from a black *source*: the window presented
/// 2,000+ black frames while drawing one fullscreen triangle each (record 78),
/// and nothing recorded what bytes the draw actually sampled. One-shot so a
/// per-frame draw path pays no cost after the first texture.
fn phoenix_v87_dump_sampled_texture(tex: &TextureView<'_>) {
    use std::sync::atomic::AtomicBool;
    static DUMPED: AtomicBool = AtomicBool::new(false);
    if std::env::var_os("XENORA_DUMP_SAMPLED_TEXTURE").is_none() {
        return;
    }
    if DUMPED.swap(true, Ordering::Relaxed) {
        return;
    }
    let width = tex.width as usize;
    let height = tex.height as usize;
    let nonzero = tex.bytes.iter().filter(|b| **b != 0).count();
    let mut distinct: HashSet<[u8; 4]> = HashSet::new();
    for px in tex.bytes.chunks_exact(4) {
        distinct.insert([px[0], px[1], px[2], px[3]]);
        if distinct.len() > 4096 {
            break;
        }
    }
    let hash = tex
        .content_hash
        .map(|(lo, _hi)| format!("{lo:016x}"))
        .unwrap_or_else(|| "none".to_string());
    let pixels = width.saturating_mul(height);
    let first = tex.bytes.get(..8.min(tex.bytes.len())).unwrap_or(&[]);
    eprintln!(
        "[PHOENIX-V87-SAMPLED-TEXTURE] {width}x{height} format={:?} bytes={} pixels={pixels} nonzero_bytes={nonzero} distinct_rgba8={}{} hash={hash} first={first:02x?}",
        tex.format,
        tex.bytes.len(),
        distinct.len(),
        if distinct.len() > 4096 { "+" } else { "" },
    );
    // Only the uncompressed 4- and 1-byte formats can be written as a PPM.
    let rgb: Option<Vec<u8>> = match tex.format {
        TextureFormat::Rgba8Unorm if tex.bytes.len() == pixels * 4 => Some(
            tex.bytes
                .chunks_exact(4)
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect(),
        ),
        TextureFormat::R8Unorm if tex.bytes.len() == pixels => {
            Some(tex.bytes.iter().flat_map(|b| [*b, *b, *b]).collect())
        }
        _ => None,
    };
    let Some(rgb) = rgb else {
        eprintln!(
            "[PHOENIX-V87-SAMPLED-TEXTURE] no PPM for {:?} (uncompressed RGBA8/R8 only)",
            tex.format
        );
        return;
    };
    let path = PathBuf::from(format!(
        "artifacts/sampled-texture-{}x{}-{}.ppm",
        width,
        height,
        std::process::id()
    ));
    let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
    out.extend_from_slice(&rgb);
    match std::fs::write(&path, out) {
        Ok(()) => eprintln!("[PHOENIX-V87-SAMPLED-TEXTURE] wrote {}", path.display()),
        Err(err) => eprintln!(
            "[PHOENIX-V87-SAMPLED-TEXTURE] write {} failed: {err}",
            path.display()
        ),
    }
}

/// Submit one guest textured draw through the production Metal device.
fn render_sampled(
    gpu: &NativeCompute,
    msl: &str,
    draw: &TexturedDraw<'_>,
    texture_cache: &SampledTextureCacheHandle,
) -> Result<Vec<u8>, GraphicsError> {
    phoenix_v87_dump_sampled_texture(&draw.texture);
    let address = |mode| match mode {
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP => Ok(AddressMode::ClampToEdge),
        D3D12_TEXTURE_ADDRESS_MODE_WRAP => Ok(AddressMode::Wrap),
        D3D12_TEXTURE_ADDRESS_MODE_MIRROR => Ok(AddressMode::Mirror),
        D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => Ok(AddressMode::MirrorOnce),
        D3D12_TEXTURE_ADDRESS_MODE_BORDER => Ok(AddressMode::ClampToBorder),
        _ => Err(GraphicsError::Unsupported("sampler address mode")),
    };
    let mut sampler_desc = SamplerDesc::nearest_clamp();
    phoenix_v368_apply_sampler(&mut sampler_desc, &draw.sampler)?;
    sampler_desc.address_u = address(draw.sampler.address_u)?;
    sampler_desc.address_v = address(draw.sampler.address_v)?;
    sampler_desc.border_color = border_color(&draw.sampler)?;
    let sampler = gpu.cached_sampler(sampler_desc).map_err(backend_error)?;
    let entries = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
    let extent = [draw.viewport.0, draw.viewport.1];
    let width = draw.texture.width as usize;
    let height = draw.texture.height as usize;
    match draw.texture.format {
        TextureFormat::Rgba8Unorm
        | TextureFormat::R8Unorm
        | TextureFormat::A8Unorm
        | TextureFormat::Rgba16Float
        | TextureFormat::X32TypelessG8X24Uint
        | TextureFormat::Bc3Unorm
        | TextureFormat::Bc7Unorm => {
            // Validate lengths and key the cache on the source bytes BEFORE
            // any expansion: R8 uploads natively as R8Unorm (Metal samples
            // it as (r,0,0,1), identical to the old [r,0,0,255] CPU
            // expansion), and Rgba16Float decodes only inside the
            // cache-miss closure, so a cache hit allocates nothing.
            // The stencil-plane format likewise expands only on a miss,
            // to (0, stencil, 0, 255); its 4-byte DXGI-47 texel layout
            // shares the variant and is accepted by byte length here.
            let stencil_x24_bytes = draw.texture.format == TextureFormat::X32TypelessG8X24Uint
                && (draw.texture.width as usize)
                    .checked_mul(draw.texture.height as usize)
                    .and_then(|texels| texels.checked_mul(4))
                    .is_some_and(|expected| expected == draw.texture.bytes.len());
            if draw.texture.format != TextureFormat::Rgba8Unorm
                && draw.texture.bytes.len()
                    != draw
                        .texture
                        .format
                        .level_size(draw.texture.width, draw.texture.height)
                && !stencil_x24_bytes
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let key = sampled_texture_key_for_level(
                draw.texture.format,
                draw.texture.width,
                draw.texture.height,
                draw.texture.mip_levels,
                draw.texture.mip_level,
                draw.texture.bytes,
                draw.texture.sampled_content_hash(),
            )
            .ok_or(GraphicsError::InvalidDescriptor)?;
            let texture = cached_sampled_rgba8_texture(texture_cache, key, || {
                // Cache miss only: never run on a hit.
                if draw.texture.format == TextureFormat::R8Unorm {
                    return MetalRgba8Texture::upload_r8_sampled(
                        gpu.device(),
                        width,
                        height,
                        draw.texture.bytes,
                    )
                    .map_err(backend_error);
                }
                let expanded;
                let bytes = if draw.texture.format == TextureFormat::Rgba16Float {
                    expanded = xenora_loader::graphics::decode_rgba16f_rgba8(draw.texture.bytes);
                    expanded.as_slice()
                } else if draw.texture.format == TextureFormat::A8Unorm {
                    // A8 is alpha, not red: expand to (0,0,0,a) rather than
                    // uploading the byte as Metal R8 and losing alpha.
                    expanded = xenora_loader::graphics::decode_a8_rgba8(draw.texture.bytes);
                    expanded.as_slice()
                } else if draw.texture.format == TextureFormat::X32TypelessG8X24Uint {
                    expanded = xenora_loader::graphics::decode_stencil_view_rgba8(
                        draw.texture.bytes,
                        draw.texture.width,
                        draw.texture.height,
                    );
                    expanded.as_slice()
                } else if draw.texture.format == TextureFormat::Bc3Unorm {
                    expanded = xenora_texture::decode_bc3_rgba8(draw.texture.bytes, width, height)
                        .map_err(|_| GraphicsError::InvalidDescriptor)?;
                    expanded.as_slice()
                } else if draw.texture.format == TextureFormat::Bc7Unorm {
                    expanded = xenora_texture::decode_bc7_rgba8(draw.texture.bytes, width, height)
                        .map_err(|_| GraphicsError::InvalidDescriptor)?;
                    expanded.as_slice()
                } else {
                    draw.texture.bytes
                };
                let desc = Rgba8TextureDesc::new(width, height, 1).map_err(backend_error)?;
                let level = Rgba8MipLevel::new_packed(0, width, height, bytes);
                MetalRgba8Texture::upload(gpu.device(), desc, &[level]).map_err(backend_error)
            })?;
            gpu.render_rgba8_sampled(
                msl,
                entries,
                &draw.positions,
                &draw.texcoords,
                extent,
                draw.clear_color,
                Some((&*texture, &sampler)),
            )
            .map_err(backend_error)
        }
        TextureFormat::R32Uint => Err(GraphicsError::Unsupported(
            "integer (R32_UINT) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg16Float => Err(GraphicsError::Unsupported(
            "two-component float (R16G16_FLOAT) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg16Unorm => Err(GraphicsError::Unsupported(
            "two-component unorm (R16G16_UNORM) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg32Float => Err(GraphicsError::Unsupported(
            "two-component float (R32G32_FLOAT) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R32Float => Err(GraphicsError::Unsupported(
            "single-component float (R32_FLOAT) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba32Float => Err(GraphicsError::Unsupported(
            "r32g32b32a32_float texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba32Uint => Err(GraphicsError::Unsupported(
            "r32g32b32a32_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba32Sint => Err(GraphicsError::Unsupported(
            "r32g32b32a32_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba16Unorm => Err(GraphicsError::Unsupported(
            "r16g16b16a16_unorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba16Uint => Err(GraphicsError::Unsupported(
            "r16g16b16a16_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba16Snorm => Err(GraphicsError::Unsupported(
            "r16g16b16a16_snorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba16Sint => Err(GraphicsError::Unsupported(
            "r16g16b16a16_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg32Uint => Err(GraphicsError::Unsupported(
            "r32g32_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg32Sint => Err(GraphicsError::Unsupported(
            "r32g32_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgb10A2Unorm => Err(GraphicsError::Unsupported(
            "r10g10b10a2_unorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgb10A2Uint => Err(GraphicsError::Unsupported(
            "r10g10b10a2_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba8UnormSrgb => Err(GraphicsError::Unsupported(
            "r8g8b8a8_unorm_srgb texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba8Uint => Err(GraphicsError::Unsupported(
            "r8g8b8a8_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba8Snorm => Err(GraphicsError::Unsupported(
            "r8g8b8a8_snorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rgba8Sint => Err(GraphicsError::Unsupported(
            "r8g8b8a8_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg16Uint => Err(GraphicsError::Unsupported(
            "r16g16_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg16Snorm => Err(GraphicsError::Unsupported(
            "r16g16_snorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg16Sint => Err(GraphicsError::Unsupported(
            "r16g16_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R32Sint => Err(GraphicsError::Unsupported(
            "r32_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg8Unorm => Err(GraphicsError::Unsupported(
            "r8g8_unorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg8Uint => Err(GraphicsError::Unsupported(
            "r8g8_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg8Snorm => Err(GraphicsError::Unsupported(
            "r8g8_snorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Rg8Sint => Err(GraphicsError::Unsupported(
            "r8g8_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R16Float => Err(GraphicsError::Unsupported(
            "r16_float texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R16Unorm => Err(GraphicsError::Unsupported(
            "r16_unorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R16Uint => Err(GraphicsError::Unsupported(
            "r16_uint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R16Snorm => Err(GraphicsError::Unsupported(
            "r16_snorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R16Sint => Err(GraphicsError::Unsupported(
            "r16_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R8Snorm => Err(GraphicsError::Unsupported(
            "r8_snorm texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R8Sint => Err(GraphicsError::Unsupported(
            "r8_sint texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R11G11B10Float => Err(GraphicsError::Unsupported(
            "packed-float (R11G11B10_FLOAT) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R8Uint => Err(GraphicsError::Unsupported(
            "integer (R8_UINT) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::R32FloatX8X24Typeless => Err(GraphicsError::Unsupported(
            "typeless depth companion (R32_FLOAT_X8X24) texture sampling in the native RGBA8 renderer",
        )),
        TextureFormat::Bc1Unorm => {
            let row_pitch = width.div_ceil(4) * 8;
            let desc = Bc1UploadDesc {
                width,
                height,
                mips: 1,
                layers: 1,
                format: 1,
                usage: 1,
                row_pitch,
                slice_pitch: row_pitch * height.div_ceil(4),
            };
            let upload = Bc1Upload::new(draw.texture.bytes, desc)
                .map_err(|error| GraphicsError::BackendError(format!("BC1 upload: {error:?}")))?;
            // Uncached path: this draw uploads its BC1 bytes now, like
            // every cache miss above — count it with the same counters.
            record_sampled_texture_upload(texture_cache, draw.texture.bytes.len() as u64);
            gpu.render_rgba8_sampled_bc1(
                msl,
                entries,
                &draw.positions,
                &draw.texcoords,
                extent,
                draw.clear_color,
                &upload,
                &sampler,
            )
            .map_err(backend_error)
        }
    }
}

// PHOENIX_V39_PRODUCTION_DRAW
/// The explicit-ABI adapter must not silently lose state in a legacy fallback.
fn phoenix_v39_rgba_extent(
    extent: (usize, usize),
    vertices: u32,
    instances: u32,
    initial: Option<&[u8]>,
    has_texture: bool,
    has_sampler: bool,
) -> Result<usize, GraphicsError> {
    if vertices == 0
        || vertices % 3 != 0
        || instances == 0
        || extent.0 == 0
        || extent.1 == 0
        || has_texture != has_sampler
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let bytes = extent
        .0
        .checked_mul(extent.1)
        .and_then(|n| n.checked_mul(4))
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if initial.is_some_and(|p| p.len() != bytes) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(bytes)
}

fn phoenix_v39_exact_pixels(pixels: Vec<u8>, expected: usize) -> Result<Vec<u8>, GraphicsError> {
    if pixels.len() != expected {
        return Err(GraphicsError::BackendError(format!(
            "native explicit-ABI readback: expected {expected} bytes, got {}",
            pixels.len()
        )));
    }
    Ok(pixels)
}

#[cfg(test)]
#[test]
fn phoenix_v39_explicit_abi_contract() {
    let initial = [0u8; 64];
    assert_eq!(
        phoenix_v39_rgba_extent((4, 4), 3, 2, Some(&initial), false, false).unwrap(),
        64
    );
    assert!(phoenix_v39_rgba_extent((4, 4), 3, 0, None, false, false).is_err());
    assert!(phoenix_v39_rgba_extent((4, 4), 4, 1, None, false, false).is_err());
    assert!(phoenix_v39_rgba_extent((0, 4), 3, 1, None, false, false).is_err());
    assert!(phoenix_v39_rgba_extent((usize::MAX, 2), 3, 1, None, false, false).is_err());
    assert!(phoenix_v39_rgba_extent((4, 4), 3, 1, Some(&initial[..63]), false, false).is_err());
    assert!(phoenix_v39_rgba_extent((4, 4), 3, 1, None, true, false).is_err());
    assert!(phoenix_v39_rgba_extent((4, 4), 3, 1, None, false, true).is_err());
    assert_eq!(
        phoenix_v39_exact_pixels(initial.to_vec(), 64).unwrap(),
        initial
    );
    assert!(phoenix_v39_exact_pixels(vec![0; 63], 64).is_err());
    assert!(phoenix_v39_exact_pixels(vec![0; 65], 64).is_err());
}

#[cfg(test)]
#[test]
fn zero_rgba_seed_requires_every_channel_and_exact_extent() {
    let mut seed = vec![0; 4100];
    assert!(zero_rgba_seed(&seed, (1025, 1)));
    assert!(!zero_rgba_seed(&seed, (1024, 1)));
    assert!(!zero_rgba_seed(&seed, (1026, 1)));
    assert!(!zero_rgba_seed(&seed, (usize::MAX, 2)));
    assert!(!zero_rgba_seed(&[], (0, 0)));
    for i in [0, 2049, 4094, 4099] {
        seed[i] = 1;
        assert!(!zero_rgba_seed(&seed, (1025, 1)));
        seed[i] = 0;
    }
}

#[cfg(test)]
#[test]
fn sampled_texture_key_codes_stencil_plane_distinctly() {
    // The stencil-plane format expands to RGBA8 only on a cache miss;
    // its key must not collide with another format's entry for the
    // same packed bytes/extent.
    let bytes = [0u8; 32];
    let stencil =
        sampled_texture_key_with_hash(TextureFormat::X32TypelessG8X24Uint, 2, 2, &bytes, None)
            .expect("stencil-plane format is keyable");
    assert_eq!(stencil.format_code, 3);
    for (format, code) in [
        (TextureFormat::Rgba8Unorm, 0),
        (TextureFormat::R8Unorm, 1),
        (TextureFormat::Rgba16Float, 2),
        (TextureFormat::Bc3Unorm, 4),
        (TextureFormat::Bc7Unorm, 5),
        (TextureFormat::A8Unorm, 6),
    ] {
        let key = sampled_texture_key_with_hash(format, 2, 2, &bytes, None).unwrap();
        assert_eq!(key.format_code, code);
        assert_ne!(key.format_code, stencil.format_code);
    }
    // Formats outside the sampled set stay unkeyable.
    assert_eq!(
        sampled_texture_key_with_hash(TextureFormat::R32Uint, 2, 2, &bytes, None),
        None
    );
}

#[cfg(test)]
#[test]
fn present_route_prefers_texture_only_for_matching_pending_frame() {
    let frame = (1920, 1080);
    // Texture observer installed + pending retained texture at this
    // frame's extent: zero-copy texture path, with or without a pixel
    // observer also installed.
    assert_eq!(
        present_route(false, true, Some(frame), frame),
        PresentRoute::Texture
    );
    assert_eq!(
        present_route(true, true, Some(frame), frame),
        PresentRoute::Texture
    );
    // No pending texture (the loader seam's usual state): the pixel
    // path, byte for byte, whenever any window observer is installed.
    assert_eq!(present_route(true, true, None, frame), PresentRoute::Pixels);
    assert_eq!(
        present_route(true, false, None, frame),
        PresentRoute::Pixels
    );
    assert_eq!(
        present_route(false, true, None, frame),
        PresentRoute::Pixels
    );
    // A pending texture is never used without a texture observer, and
    // never on an extent mismatch -- no guessing across frames/sizes.
    assert_eq!(
        present_route(true, false, Some(frame), frame),
        PresentRoute::Pixels
    );
    assert_eq!(
        present_route(true, true, Some((1280, 720)), frame),
        PresentRoute::Pixels
    );
    assert_eq!(
        present_route(false, true, Some((1280, 720)), frame),
        PresentRoute::Pixels
    );
    // No window observer at all: headless verification, pending or not.
    assert_eq!(
        present_route(false, false, Some(frame), frame),
        PresentRoute::HeadlessVerify
    );
    assert_eq!(
        present_route(false, false, None, frame),
        PresentRoute::HeadlessVerify
    );
}

#[cfg(test)]
#[test]
fn present_resolve_ring_sizing_alone_cannot_retire_a_lingering_present() {
    // Non-tautological hazard model: a packet can linger at the front of the
    // newest-first mailbox while resolves keep advancing (the drain only ever
    // takes the back, and pushes at the back never reach the front until the
    // queue empties). Its index is then arbitrarily far behind the producer,
    // so no finite round-robin ring can prove it is no longer sampled. The
    // slot is reused while that present token is still live.
    for ring_slots in [3usize, 6, PRESENT_RESOLVE_DST_RING] {
        let mut last_use = vec![None; ring_slots];
        let mut reused_live = None;
        for packet in 0..10_000usize {
            let slot = packet % ring_slots;
            // Packet 0 is the lingering present: it never completes.
            if let Some(previous) = last_use[slot]
                && previous == 0
            {
                reused_live = Some((packet, previous));
                break;
            }
            last_use[slot] = Some(packet);
        }
        assert_eq!(
            reused_live,
            Some((ring_slots, 0)),
            "a never-completing present must be overwritten at ring size {ring_slots}"
        );
    }
}

#[cfg(test)]
#[test]
fn present_resolve_slot_materialization_recovers_from_every_allocation_failure() {
    // Every failure position in a full ring: a failed allocation must leave
    // its slot unpublished (never half-initialized), the other slots usable,
    // and a retry of the failed slot must complete the ring.
    for failing in 0..PRESENT_RESOLVE_DST_RING {
        let mut slots: Vec<Option<usize>> = vec![None; PRESENT_RESOLVE_DST_RING];
        for index in 0..PRESENT_RESOLVE_DST_RING {
            let result = materialize_slot(&mut slots[index], || {
                if index == failing {
                    Err("injected allocation failure")
                } else {
                    Ok(index)
                }
            });
            if index == failing {
                assert_eq!(result, Err("injected allocation failure"));
                assert!(
                    slots[index].is_none(),
                    "failed slot {index} must not be published as initialized"
                );
            } else {
                assert_eq!(result, Ok(()));
                assert_eq!(slots[index], Some(index));
            }
        }
        assert_eq!(
            slots.iter().filter(|slot| slot.is_some()).count(),
            PRESENT_RESOLVE_DST_RING - 1,
            "only the failed slot may be missing"
        );
        assert_eq!(
            materialize_slot(&mut slots[failing], || Ok::<_, &str>(failing)),
            Ok(())
        );
        assert!(
            slots.iter().all(Option::is_some),
            "retrying the failed slot must leave a fully usable ring"
        );
    }
}

#[cfg(test)]
#[test]
fn present_token_and_cross_queue_wait_retire_slots_without_a_suffix_assumption() {
    #[derive(Clone, Copy)]
    struct Packet {
        slot: usize,
        generation: usize,
        resolve: u64,
        present: u64,
    }
    #[derive(Clone, Copy)]
    struct Slot {
        generation: usize,
        present: u64,
        released: bool,
    }
    const MAILBOX: usize = 6;
    const FLIGHT: usize = 3;
    let mut slots = vec![
        Slot {
            generation: 0,
            present: 0,
            released: true,
        };
        PRESENT_RESOLVE_DST_RING
    ];
    let mut mailbox: VecDeque<Packet> = VecDeque::new();
    let mut presenting: VecDeque<Packet> = VecDeque::new();
    let mut resolve_queue: VecDeque<u64> = VecDeque::new();
    let mut resolve_signaled = 0u64;
    let mut present_signaled = 0u64;
    let mut next_resolve = 1u64;
    let mut next_present = 1u64;
    let mut observed = Vec::new();
    let mut refused = 0usize;

    for generation in 1..=2000usize {
        let slot = generation % PRESENT_RESOLVE_DST_RING;
        if ring_slot_reusable(slots[slot].released, slots[slot].present, present_signaled) {
            let resolve = next_resolve;
            next_resolve += 1;
            slots[slot] = Slot {
                generation,
                present: 0,
                released: false,
            };
            resolve_queue.push_back(resolve);
            mailbox.push_back(Packet {
                slot,
                generation,
                resolve,
                present: 0,
            });
            if mailbox.len() > MAILBOX {
                // With a six-slot ring the mailbox is never deeper than its
                // capacity, but bound it anyway so a larger ring in a future
                // change cannot make this model unbounded.
                let packet = mailbox.pop_front().expect("overflow packet");
                if slots[packet.slot].generation == packet.generation {
                    slots[packet.slot].released = true;
                }
            }
        } else {
            // All slots busy: backpressure, never overwrite.
            refused += 1;
        }
        // Resolves run on the guest queue, deliberately lagging behind.
        if resolve_queue.len() > 2 {
            resolve_signaled = resolve_queue.pop_front().expect("queued resolve");
        }
        // The presenter drains newest-first when it has a flight slot. The
        // completion value is allocated at submission, matching the token.
        if presenting.len() < FLIGHT
            && let Some(mut packet) = mailbox.pop_back()
        {
            packet.present = next_present;
            next_present += 1;
            if slots[packet.slot].generation == packet.generation {
                slots[packet.slot].present = packet.present;
            }
            presenting.push_back(packet);
        }
        // A presenting command buffer executes only after its resolve wait.
        // Deliberately stall execution for a window so every slot can be busy
        // at once and the producer must refuse (backpressure) instead of
        // overwriting.
        let presenter_stalled = (500..=560).contains(&generation);
        if !presenter_stalled
            && let Some(packet) = presenting.front().copied()
            && resolve_signaled >= packet.resolve
        {
            presenting.pop_front();
            present_signaled = packet.present;
            slots[packet.slot].released = true;
            observed.push((packet.generation, slots[packet.slot].generation));
        }
    }
    // Finish the tail in submission order.
    while let Some(packet) = presenting.pop_front() {
        resolve_signaled = resolve_signaled.max(packet.resolve);
        present_signaled = present_signaled.max(packet.present);
        slots[packet.slot].released = true;
        observed.push((packet.generation, slots[packet.slot].generation));
    }
    assert!(
        observed.iter().all(|(queued, sampled)| queued == sampled),
        "a present sampled another packet's texels"
    );
    assert!(
        refused > 0,
        "all slots busy must refuse instead of overwriting"
    );
}

#[cfg(test)]
#[test]
fn synchronous_fences_only_for_headless_verification() {
    // Headless (no observer of either kind): synchronous.
    assert!(synchronous_fences_for(false, false));
    // Pixel-only window path: already asynchronous.
    assert!(!synchronous_fences_for(true, false));
    // A texture observer alone flips synchronous fences off
    // relative to headless, by design.
    assert!(!synchronous_fences_for(false, true));
    // The present-window wiring installs both observers, so it adds
    // no flip relative to the pixel-only window path.
    assert!(!synchronous_fences_for(true, true));
}

#[cfg(test)]
#[test]
fn present_seam_stats_count_nonblack_rgb_texels() {
    // Hand-derived: opaque black does not count, a texel with any
    // nonzero RGB channel counts, transparent black does not.
    let pixels = [0, 0, 0, 255, 30, 0, 46, 255, 0, 0, 0, 0];
    let (_, varied, nonblack) = present_seam_content_stats(&pixels);
    assert!(varied);
    assert_eq!(nonblack, 1);
    let black = [0, 0, 0, 255, 0, 0, 0, 255];
    let (_, varied, nonblack) = present_seam_content_stats(&black);
    assert!(!varied);
    assert_eq!(nonblack, 0);
    assert_eq!(
        present_seam_content_stats(&[]),
        (0xcbf29ce484222325, false, 0)
    );
}

#[cfg(test)]
#[test]
fn late_samples_skip_blank_and_duplicate_frames_and_stop_at_four() {
    let mut samples = LateSamples::default();
    assert!(!samples.admit(1, false, 0));
    assert!(!samples.admit(1, true, 0));
    assert!(!samples.admit(1, false, 100));
    for hash in 1..=4 {
        assert!(samples.admit(hash, true, 20));
        assert!(!samples.admit(hash, true, 20));
    }
    assert!(!samples.admit(5, true, 20));
}

#[cfg(test)]
#[test]
fn present_dump_writer_writes_exact_ppm_bytes() {
    // Hand-built 2x2 RGBA8 frame (row-major, stored order):
    //   row0: red opaque, green opaque
    //   row1: blue opaque, (10,20,30) alpha 40 — alpha must be stripped
    let pixels: [u8; 16] = [
        255, 0, 0, 255, //
        0, 255, 0, 255, //
        0, 0, 255, 255, //
        10, 20, 30, 40,
    ];
    let dir = std::env::temp_dir().join(format!(
        "xenora-present-dump-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let path = write_present_dump_ppm(&dir, 3, &pixels, 2, 2).unwrap();
    assert_eq!(path.file_name().unwrap(), "present-seq3.ppm");
    let bytes = std::fs::read(&path).unwrap();
    // Exact expected file: P6 header, then RGB texels in stored
    // row order (top row first), alpha stripped, nothing else.
    let mut expected: Vec<u8> = b"P6\n2 2\n255\n".to_vec();
    expected.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 10, 20, 30]);
    assert_eq!(bytes, expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
#[test]
fn present_dump_writer_refuses_extent_mismatch_and_gates_sequences() {
    let dir = std::env::temp_dir().join("xenora-present-dump-test-mismatch");
    // 2x2 RGBA8 needs 16 bytes; 15 must refuse before any file write.
    assert!(write_present_dump_ppm(&dir, 1, &[0u8; 15], 2, 2).is_err());
    assert!(write_present_dump_ppm(&dir, 1, &[0u8; 16], 0, 2).is_err());
    // Dump gate: first eight presents plus exactly seq120 — not the
    // seam trace's every-120th sampling (240 must not dump).
    assert!(present_dump_sequence(1));
    assert!(present_dump_sequence(8));
    assert!(!present_dump_sequence(9));
    assert!(!present_dump_sequence(119));
    assert!(present_dump_sequence(120));
    assert!(!present_dump_sequence(240));
    // Env contract: unset and empty both disable dumping.
    assert_eq!(present_dump_dir_from_env(None), None);
    assert_eq!(present_dump_dir_from_env(Some("".as_ref())), None);
    assert_eq!(
        present_dump_dir_from_env(Some("artifacts/present-dumps-wr114".as_ref())),
        Some(PathBuf::from("artifacts/present-dumps-wr114"))
    );
}

#[cfg(test)]
#[test]
fn present_readback_chunks_tile_every_row_within_16kib() {
    // Exact planner values, including the wider-than-a-page row and
    // the degenerate zero row width (unreachable after validation).
    assert_eq!(present_readback_chunk_rows(1920 * 4, 1080), 2);
    assert_eq!(present_readback_chunk_rows(4096 * 4, 10), 1);
    assert_eq!(present_readback_chunk_rows(16 * 4, 1000), 256);
    assert_eq!(present_readback_chunk_rows(0, 7), 7);
    for (width, height) in [
        (1920, 1080),
        (4096, 4096),
        (1, 1),
        (16, 37),
        (17, 3),
        (256, 256),
    ] {
        let row_bytes = width * 4;
        let (mut start_row, mut chunks) = (0, 0);
        while start_row < height {
            let rows = present_readback_chunk_rows(row_bytes, height - start_row);
            assert!(rows >= 1 && start_row + rows <= height);
            // At most one page per call, except a single oversized row.
            assert!(
                rows * row_bytes <= 16 * 1024 || rows == 1,
                "{width}x{height}"
            );
            start_row += rows;
            chunks += 1;
            assert!(chunks <= height);
        }
        assert_eq!(start_row, height, "{width}x{height} fully covered");
    }
}

#[cfg(test)]
#[test]
fn pooled_readback_keeps_capacity_and_bytes_without_zeroing() {
    // A used buffer checked back in full of the previous frame's bytes.
    let mut pool = vec![0xABu8; 64];
    let capacity = pool.capacity();
    {
        let spare = prepare_pooled_readback(&mut pool, 16);
        assert_eq!(spare.len(), 16);
        // Checkout reset the length only: the marker byte is still in
        // the allocation until the read overwrites it (#82: no zeroing,
        // no fresh allocation).
        assert_eq!(unsafe { spare[0].assume_init() }, 0xAB);
    }
    assert!(pool.is_empty());
    assert_eq!(pool.capacity(), capacity);
    // A larger extent grows capacity exactly once; a smaller one after
    // that keeps it.
    assert_eq!(prepare_pooled_readback(&mut pool, 128).len(), 128);
    let grown = pool.capacity();
    assert!(grown >= 128);
    assert_eq!(prepare_pooled_readback(&mut pool, 8).len(), 8);
    assert_eq!(pool.capacity(), grown);
}

#[cfg(test)]
#[test]
fn render_scale_env_parsing_defaults_off_outside_range() {
    // Unset/empty/invalid and out-of-range values are all off.
    assert_eq!(parse_render_scale_value(None), None);
    assert_eq!(parse_render_scale_value(Some("")), None);
    assert_eq!(parse_render_scale_value(Some("   ")), None);
    assert_eq!(parse_render_scale_value(Some("abc")), None);
    assert_eq!(parse_render_scale_value(Some("0.49")), None);
    assert_eq!(parse_render_scale_value(Some("0")), None);
    assert_eq!(parse_render_scale_value(Some("1.0")), None);
    assert_eq!(parse_render_scale_value(Some("1.5")), None);
    assert_eq!(parse_render_scale_value(Some("NaN")), None);
    assert_eq!(parse_render_scale_value(Some("inf")), None);
    // In-range values parse (with surrounding whitespace tolerated).
    assert_eq!(parse_render_scale_value(Some("0.5")), Some(0.5));
    assert_eq!(parse_render_scale_value(Some(" 0.75 ")), Some(0.75));
}

#[cfg(test)]
#[test]
fn scaled_retained_extent_gates_and_refusals() {
    let scale = Some(0.75);
    let frame = (1920, 1080);
    // Happy path: present-bound, no depth, single RGBA8 target, single
    // sample, texture observer only.
    let eligible =
        |present_bound, depth_compatible, single_target, rgba, single_sample, pixel, texture| {
            scaled_retained_extent(
                scale,
                frame,
                present_bound,
                depth_compatible,
                single_target,
                rgba,
                single_sample,
                pixel,
                texture,
            )
        };
    assert_eq!(
        eligible(true, true, true, true, true, false, true),
        Some((1440, 810))
    );
    // Depth present and representable (caller verified single-sample
    // D32_S8 at the color extent; scaled depth token is cached and guest
    // clears mirrored): scale with the depth state intact.
    assert_eq!(
        eligible(true, true, true, true, true, false, true),
        Some((1440, 810))
    );
    // Pixel observer active (full-res byte consumer): scaling disabled.
    assert_eq!(eligible(true, true, true, true, true, true, true), None);
    // No texture observer (headless synchronous-readback route): refuse.
    assert_eq!(eligible(true, true, true, true, true, false, false), None);
    // Never presented: present-bound proxy does not hold yet.
    assert_eq!(eligible(false, true, true, true, true, false, true), None);
    // Multi-target, non-RGBA8, and MSAA (multi-sample resolve candidate).
    assert_eq!(eligible(true, true, false, true, true, false, true), None);
    assert_eq!(eligible(true, true, true, false, true, false, true), None);
    assert_eq!(eligible(true, true, true, true, false, false, true), None);
    // Scale off entirely.
    assert_eq!(
        scaled_retained_extent(None, frame, true, true, true, true, true, false, true),
        None
    );
}

#[cfg(test)]
#[test]
fn pending_frame_matches_present_extent_covers_unscaled_and_scaled() {
    let frame = (1920, 1080);
    // Produced by an unscaled retained draw into the presented plane.
    assert!(pending_frame_matches_present_extent(frame, frame, 0.75));
    // Produced by a scaled retained draw into the presented plane.
    assert!(pending_frame_matches_present_extent(
        (1440, 810),
        frame,
        0.75
    ));
    // An intermediate target of any other extent does not mark its
    // handle present-bound at a multi-plane present.
    assert!(!pending_frame_matches_present_extent(
        (1024, 1024),
        frame,
        0.75
    ));
    assert!(!pending_frame_matches_present_extent(
        (1440, 811),
        frame,
        0.75
    ));
}

#[cfg(test)]
#[test]
fn scaled_depth_entry_matches_only_the_live_source_token() {
    type Token = xenora_loader::graphics::PhoenixV16MsaaToken;
    let source: Token = Arc::new(7u32);
    let other: Token = Arc::new(7u32);
    let entry = ScaledDepthEntry {
        source: Arc::downgrade(&source),
        scaled_extent: [1440, 810],
        scaled: None,
        clear_depth: Some(1.0),
        clear_stencil: Some(0),
    };
    assert!(scaled_depth_entry_matches(&entry, &source));
    // A different allocation at the same cache key never matches.
    assert!(!scaled_depth_entry_matches(&entry, &other));
    // Once the source drops, the weak entry no longer matches anyone:
    // a recycled texture address cannot inherit the stale entry.
    drop(source);
    assert!(!scaled_depth_entry_matches(&entry, &other));
}

#[cfg(test)]
#[test]
fn sampled_texture_key_matches_only_identical_content() {
    let frame_a = [1u8, 2, 3, 255, 5, 6, 7, 255];
    let format = TextureFormat::Rgba8Unorm;
    let key = sampled_texture_key(format, 2, 1, &frame_a).unwrap();

    // Same bytes again (a repeated draw of an unchanged texture): the
    // same key, so the cached texture is reused and nothing uploads.
    assert_eq!(sampled_texture_key(format, 2, 1, &frame_a), Some(key));
    assert_eq!(
        sampled_texture_content_hash(&frame_a),
        sampled_texture_content_hash(&frame_a)
    );

    // A CPU-written next frame (movie-plane style) differs in one byte:
    // a different key, so the draw uploads fresh bytes instead of
    // sampling the stale cached texture.
    let mut frame_b = frame_a;
    frame_b[4] = 9;
    assert_ne!(sampled_texture_key(format, 2, 1, &frame_b), Some(key));

    // Extent and format are part of the identity even for equal bytes.
    assert_ne!(sampled_texture_key(format, 1, 2, &frame_a), Some(key));
    assert_ne!(
        sampled_texture_key(TextureFormat::R8Unorm, 2, 1, &frame_a),
        Some(key)
    );

    // Hashing is length-sensitive in the tail path too, and formats
    // the RGBA8 renderers reject never produce a cache key.
    assert_ne!(
        sampled_texture_content_hash(&frame_a),
        sampled_texture_content_hash(&frame_a[..7])
    );
    assert_eq!(
        sampled_texture_key(TextureFormat::Bc1Unorm, 2, 1, &frame_a),
        None
    );
    assert_eq!(sampled_texture_bytes(0, 4), Some(0));
    assert_eq!(sampled_texture_bytes(u32::MAX, u32::MAX), None);
}

#[cfg(test)]
#[test]
fn sampled_texture_key_separates_mip_levels() {
    // Same bytes, same extent, same format: only the mip metadata differs.
    // Each guest level must key its own entry, or a coarse level could hit
    // (and later evict) the fine level's texture.
    let bytes = [9u8, 8, 7, 255];
    let level0 =
        sampled_texture_key_for_level(TextureFormat::Rgba8Unorm, 1, 1, 2, 0, &bytes, None).unwrap();
    let level1 =
        sampled_texture_key_for_level(TextureFormat::Rgba8Unorm, 1, 1, 2, 1, &bytes, None).unwrap();
    assert_ne!(level0, level1);
    // The remaining-level count is part of the identity too: a one-level
    // view of the same level is a different subresource shape.
    let single =
        sampled_texture_key_for_level(TextureFormat::Rgba8Unorm, 1, 1, 1, 0, &bytes, None).unwrap();
    assert_ne!(level0, single);
    // Repeating the same metadata is stable, so a redraw of the same
    // level reuses its entry.
    assert_eq!(
        level1,
        sampled_texture_key_for_level(TextureFormat::Rgba8Unorm, 1, 1, 2, 1, &bytes, None).unwrap()
    );
}

#[cfg(test)]
#[test]
fn sampled_texture_eviction_hysteresis_pins_and_protects() {
    let key = |ordinal: u64, width: u32, height: u32| SampledTextureKey {
        hash_lo: ordinal,
        hash_hi: 0,
        width,
        height,
        mip_levels: 1,
        mip_level: 0,
        format_code: 0,
    };
    let candidate = |ordinal: u64, width: u32, height: u32, bytes: usize, evictable: bool| {
        SampledTextureCandidate {
            key: key(ordinal, width, height),
            bytes,
            evictable,
        }
    };

    // Pinning is exactly the at-most-256x256 box, on both axes.
    assert!(sampled_texture_is_pinned(256, 256));
    assert!(sampled_texture_is_pinned(1, 256));
    assert!(!sampled_texture_is_pinned(257, 256));
    assert!(!sampled_texture_is_pinned(256, 257));
    assert!(!sampled_texture_is_pinned(0, 256));

    // Below both high-water marks: no victims, insert fits (the
    // hysteresis dead zone — no per-insert eviction at the cap).
    let candidates = vec![candidate(0, 512, 512, 1024, true)];
    let (victims, fits) = plan_sampled_texture_eviction(&candidates, 511, 1000, 1000);
    assert!(victims.is_empty() && fits);

    // At the entry high-water mark: one batch down to the low-water
    // mark (129 victims bring 512 entries + the incoming one to 384),
    // oldest first.
    let mib = 1024 * 1024;
    let candidates: Vec<_> = (0..512)
        .map(|ordinal| candidate(ordinal, 512, 512, mib, true))
        .collect();
    let (victims, fits) = plan_sampled_texture_eviction(
        &candidates,
        SAMPLED_TEXTURE_CACHE_MAX_ENTRIES,
        SAMPLED_TEXTURE_CACHE_MAX_BYTES,
        mib,
    );
    assert!(fits);
    assert_eq!(victims.len(), 129);
    assert_eq!(victims[0], key(0, 512, 512));
    assert_eq!(victims[128], key(128, 512, 512));

    // The byte high-water mark alone triggers the same batch logic,
    // down to the byte low-water mark including the incoming texture.
    let candidates: Vec<_> = (0..4)
        .map(|ordinal| candidate(ordinal, 4096, 4096, 128 * mib, true))
        .collect();
    let (victims, fits) =
        plan_sampled_texture_eviction(&candidates, 4, SAMPLED_TEXTURE_CACHE_MAX_BYTES, 128 * mib);
    assert!(fits);
    assert_eq!(victims, vec![key(0, 4096, 4096), key(1, 4096, 4096)]);

    // Pinned and current-frame (non-evictable) entries are skipped in
    // LRU order; when the evictable ones cannot make room under the
    // high-water marks the insert does not fit (caller retains the
    // incoming texture uncached and evicts nothing).
    let candidates = vec![
        candidate(0, 256, 256, 256 * 1024, false),
        candidate(1, 512, 512, mib, false),
        candidate(2, 512, 512, mib, true),
    ];
    let (victims, fits) = plan_sampled_texture_eviction(
        &candidates,
        SAMPLED_TEXTURE_CACHE_MAX_ENTRIES,
        SAMPLED_TEXTURE_CACHE_MAX_BYTES,
        2 * mib,
    );
    assert_eq!(victims, vec![key(2, 512, 512)]);
    assert!(!fits);
}

#[cfg(test)]
#[test]
fn sampled_texture_wired_memory_guard_refuses_retention_over_recommendation() {
    // Unknown (zero) recommendation never refuses, at any allocation.
    assert!(!sampled_texture_retention_refused(0, 0));
    assert!(!sampled_texture_retention_refused(u64::MAX, 0));
    // Headroom left: retain. At/over the governor target (recommended
    // minus max(recommended/16, 256 MiB)): refuse retention (the draw
    // still uses its upload uncached; see the caller). At a 16 GiB
    // recommendation the target is 15 GiB.
    let recommended: u64 = 16 << 30;
    let target: u64 = 15 << 30;
    assert!(!sampled_texture_retention_refused(target - 1, recommended));
    assert!(sampled_texture_retention_refused(target, recommended));
    assert!(sampled_texture_retention_refused(recommended, recommended));

    let key = |ordinal: u64| SampledTextureKey {
        hash_lo: ordinal,
        hash_hi: 0,
        width: 512,
        height: 512,
        mip_levels: 1,
        mip_level: 0,
        format_code: 0,
    };
    let candidate = |ordinal: u64, bytes: usize, evictable: bool| SampledTextureCandidate {
        key: key(ordinal),
        bytes,
        evictable,
    };
    let mib128 = 128 * 1024 * 1024;
    let candidates = vec![
        candidate(0, mib128, false),
        candidate(1, mib128, true),
        candidate(2, mib128, true),
        candidate(3, mib128, true),
    ];
    // 512 MiB retained: shed LRU evictable entries (skipping the
    // protected head) until the 384 MiB low-water mark is reached.
    assert_eq!(
        sampled_texture_over_budget_victims(
            &candidates,
            SAMPLED_TEXTURE_CACHE_MAX_BYTES,
            SAMPLED_TEXTURE_CACHE_LOW_BYTES,
        ),
        vec![key(1)]
    );
    // Already at the low-water mark: refusal alone stops growth.
    assert!(
        sampled_texture_over_budget_victims(
            &candidates,
            SAMPLED_TEXTURE_CACHE_LOW_BYTES,
            SAMPLED_TEXTURE_CACHE_LOW_BYTES,
        )
        .is_empty()
    );
    // Pressure at frame advance sheds to the 64 MiB pressure mark,
    // still skipping the protected head (128 MiB retained there).
    assert_eq!(
        sampled_texture_over_budget_victims(
            &candidates,
            SAMPLED_TEXTURE_CACHE_MAX_BYTES,
            SAMPLED_TEXTURE_PRESSURE_LOW_BYTES,
        ),
        vec![key(1), key(2), key(3)]
    );

    // The probe-less cache used by the other tests has the guard
    // disabled; the probed constructor stores its probe.
    assert!(
        new_sampled_texture_cache()
            .lock()
            .unwrap()
            .memory_probe
            .is_none()
    );
    let probed = new_sampled_texture_cache_with_memory_probe(Arc::new(|| (10, 10)));
    assert!(probed.lock().unwrap().memory_probe.is_some());
}

#[cfg(test)]
#[test]
fn sampled_texture_upload_counters_and_per_frame_report() {
    let cache = new_sampled_texture_cache();
    assert_eq!(sampled_texture_cache_counters(&cache), (0, 0, 0, 0));

    // Completed uploads count with their bytes; a hit increments only
    // the hit counter (set directly here: the hit path increments it
    // under the cache lock it already holds). Retained bytes is the
    // `bytes` gauge, set directly here for the same reason.
    record_sampled_texture_upload(&cache, 100);
    record_sampled_texture_upload(&cache, 0);
    cache.lock().unwrap().hits = 1;
    cache.lock().unwrap().bytes = 77;
    assert_eq!(sampled_texture_cache_counters(&cache), (2, 1, 100, 77));

    // 240 frames later: 2 uploads and 1 hit over the interval.
    let report = sampled_texture_upload_report((0, 0, 0, 0), 240, (2, 1, 100, 77)).unwrap();
    assert_eq!(report.frames, 240);
    assert_eq!(report.uploads, 2);
    assert_eq!(report.hits, 1);
    assert_eq!(report.upload_bytes, 100);
    // Retained bytes passes through as a gauge snapshot, not a delta.
    assert_eq!(report.retained_bytes, 77);

    // Same sequence again: no interval, no report (no double count).
    assert!(sampled_texture_upload_report((240, 2, 1, 100), 240, (2, 1, 100, 77)).is_none());
    // A rewound sequence yields no report rather than a bogus rate.
    assert!(sampled_texture_upload_report((240, 2, 1, 100), 120, (9, 9, 9, 9)).is_none());
    // Counters that did not advance report zero deltas, saturating.
    let idle = sampled_texture_upload_report((240, 2, 1, 100), 360, (2, 1, 100, 77)).unwrap();
    assert_eq!(
        (idle.frames, idle.uploads, idle.hits, idle.upload_bytes),
        (120, 0, 0, 0)
    );
}

#[cfg(test)]
#[test]
fn sampled_texture_submit_counts_only_changed_content_per_shape() {
    let cache = new_sampled_texture_cache();
    let preventive_count =
        |cache: &SampledTextureCacheHandle| cache.lock().unwrap().stale_frame_uploads_prevented;
    let format = TextureFormat::Rgba8Unorm;
    let frame_a = [1u8, 2, 3, 255, 5, 6, 7, 255];
    let mut frame_b = frame_a;
    frame_b[4] = 9;
    let key_a = sampled_texture_key(format, 2, 1, &frame_a).unwrap();
    let key_b = sampled_texture_key(format, 2, 1, &frame_b).unwrap();

    // First submit of a shape and unchanged resubmits: nothing stale
    // was there to prevent.
    assert!(!record_sampled_texture_submit(&cache, key_a));
    assert!(!record_sampled_texture_submit(&cache, key_a));
    assert_eq!(preventive_count(&cache), 0);

    // A rewritten plane (one byte changed, as a movie frame would)
    // counts, and a ring turn back to the earlier frame counts
    // again: each differed from the previous frame of this shape.
    assert!(record_sampled_texture_submit(&cache, key_b));
    assert_eq!(preventive_count(&cache), 1);
    assert!(record_sampled_texture_submit(&cache, key_a));
    assert_eq!(preventive_count(&cache), 2);
    assert!(!record_sampled_texture_submit(&cache, key_a));
    assert_eq!(preventive_count(&cache), 2);

    // A different shape is tracked independently: its first submit
    // is not a change, whatever this shape last submitted.
    let key_a_tall = sampled_texture_key(format, 1, 2, &frame_a).unwrap();
    assert!(!record_sampled_texture_submit(&cache, key_a_tall));
    assert_eq!(preventive_count(&cache), 2);
}

// PHOENIX_V40_WAVE_RUNNER
/// Evaluate complete, pre-interpolated waves. All payloads come from the
/// V38 snapshot and caller; no fake shader or implicit raster coverage.
fn phoenix_v40_native_fragment(
    gpu: &NativeCompute,
    code: &[u8],
    snapshot: &xenora_loader::cci::V38FragmentSnapshot,
    vgprs: &[u32],
    interpolated: &[f32],
) -> Result<Vec<[f32; 4]>, GraphicsError> {
    use xenora_metal::MetalComputeBufferLayout;
    use xenora_shader::phoenix_v36_wave::{ENTRY, compile_fragment_runtime};
    let abi = snapshot.abi().map_err(backend_error)?;
    let invocations = abi.runtime.base.invocations as usize;
    if invocations == 0 || invocations % 64 != 0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let output_words = invocations
        .checked_mul(4)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    let input = snapshot
        .packet(vgprs, interpolated)
        .map_err(backend_error)?;
    if input.len() != abi.packet_words().map_err(backend_error)? {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let source = compile_fragment_runtime(code, &abi).map_err(backend_error)?;
    let layouts = [
        MetalComputeBufferLayout {
            slot: 0,
            words: input.len(),
            writable: false,
        },
        MetalComputeBufferLayout {
            slot: 1,
            words: output_words,
            writable: true,
        },
    ];
    let prepared = gpu
        .prepare_compute_bindings(&source, ENTRY, [64, 1, 1], &layouts)
        .map_err(backend_error)?;
    // A non-finite sentinel makes missing writes observable rather than black.
    let output = vec![f32::NAN.to_bits(); output_words];
    let groups = u32::try_from(invocations / 64).map_err(backend_error)?;
    let result = gpu
        .dispatch_compute_bindings(&prepared, [groups as _, 1, 1], &[(0, &input), (1, &output)])
        .map_err(backend_error)?;
    if result.len() != 1 || result[0].0 != 1 || result[0].1.len() != output_words {
        return Err(GraphicsError::BackendError(
            "V40 unexpected Metal readback bindings".into(),
        ));
    }
    abi.read_colors(&result[0].1).map_err(backend_error)
}

fn backend_error(error: impl std::fmt::Display) -> GraphicsError {
    GraphicsError::BackendError(error.to_string())
}

/// The border colour a native Metal sampler can hold. The loader refuses a
/// colour Metal cannot represent when an axis reads the border, and D3D12
/// ignores the colour when no axis does.
fn phoenix_v368_apply_sampler(
    out: &mut SamplerDesc,
    guest: &GuestSamplerDesc,
) -> Result<(), GraphicsError> {
    use xenora_texture::FilterMode;
    if !std::env::var_os("XENORA_PHOENIX_V36_8_SAMPLERS").is_some_and(|v| v == "1") {
        return Ok(());
    }
    if !matches!(
        guest.filter & 0x7f,
        0 | 1 | 4 | 5 | 16 | 17 | 20 | 21 | 0x55
    ) || guest.filter & !0x1ff != 0
        || guest.mip_lod_bias != 0.0
        || guest.min_lod != 0.0
        || guest.max_lod.is_nan()
        || guest.max_lod < 0.0
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let f = |mask| {
        if guest.filter & mask != 0 {
            FilterMode::Linear
        } else {
            FilterMode::Nearest
        }
    };
    out.min_filter = f(0x10);
    out.mag_filter = f(4);
    out.mip_filter = f(1);
    out.min_lod = guest.min_lod;
    out.max_lod = guest.max_lod;
    out.max_anisotropy = if guest.filter & 0x7f == 0x55 {
        1 << guest.max_aniso_ratio_log2.min(4)
    } else {
        1
    };
    Ok(())
}
fn border_color(sampler: &GuestSamplerDesc) -> Result<BorderColor, GraphicsError> {
    let colour = sampler.border_color;
    if colour == [0.0, 0.0, 0.0, 0.0] {
        return Ok(BorderColor::TransparentBlack);
    }
    if colour == [0.0, 0.0, 0.0, 1.0] {
        return Ok(BorderColor::OpaqueBlack);
    }
    if colour == [1.0, 1.0, 1.0, 1.0] {
        return Ok(BorderColor::OpaqueWhite);
    }
    if [sampler.address_u, sampler.address_v, sampler.address_w]
        .contains(&D3D12_TEXTURE_ADDRESS_MODE_BORDER)
    {
        return Err(GraphicsError::Unsupported(
            "sampler border colour other than transparent black, opaque black or opaque white",
        ));
    }
    // No axis reads the border, so D3D12 ignores the colour.
    Ok(BorderColor::TransparentBlack)
}

pub fn trace(state: &ServicesState) {
    let Ok(graphics) = state.graphics.lock() else {
        return;
    };
    let swapchain = Arc::clone(&graphics.last_swapchain_presentation);
    let presentation = Arc::clone(&graphics.last_presentation);
    drop(graphics);
    if let Ok(sc_guard) = swapchain.lock()
        && let Some(frame) = sc_guard.as_ref()
    {
        let backend = match frame.backend {
            GraphicsBackendId::SoftwareReference => Backend::Reference.name(),
            GraphicsBackendId::MetalNative => Backend::Metal.name(),
        };
        eprintln!(
            "trace graphics backend={backend} frames={} last_draws={} width={} height={}",
            frame.present_sequence, frame.draw_count, frame.width, frame.height,
        );
        return;
    }
    let Ok(frame) = presentation.lock() else {
        return;
    };
    let backend = match frame.backend {
        Some(GraphicsBackendId::SoftwareReference) => Backend::Reference.name(),
        Some(GraphicsBackendId::MetalNative) => Backend::Metal.name(),
        None => "none",
    };
    eprintln!(
        "trace graphics backend={backend} frames={} last_draws={} width={} height={}",
        frame.frame_index, frame.draw_count, frame.width, frame.height,
    );
}

/// True only when at least one genuinely rendered guest frame completed on
/// native Metal and was explicitly presented through DXGI `Present`/`Present1`.
pub fn native_frame_presented(state: &ServicesState) -> bool {
    let Ok(g) = state.graphics.lock() else {
        return false;
    };
    if g.phoenix_v36_5_native_draw_presented() {
        return true;
    }
    let Ok(latest) = g.last_swapchain_presentation.lock() else {
        return false;
    };
    let Some(f) = latest.as_ref() else {
        return false;
    };
    f.backend == GraphicsBackendId::MetalNative
        && f.draw_count > 0
        && f.present_sequence > 0
        && f.submitted_ns <= f.gpu_completed_ns
        && f.gpu_completed_ns <= f.presented_ns
        && f.width.checked_mul(f.height).and_then(|n| n.checked_mul(4)) == Some(f.pixels.len())
        && !f.pixels.is_empty()
}

/// Explicit opt-in for the independently authored, digest-pinned DXIL witness.
/// The host prepares every input and the trusted native renderer. The guest
/// supplies only the already supported exact shader pair; no guest pathname
/// or executable is ever forwarded to the host.
pub fn install_phoenix_fixture_dxil(
    state: &ServicesState,
    guest: &[u8],
) -> Result<(), Box<dyn Error>> {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Some(dir) = std::env::var_os("XENORA_PHOENIX_FIXTURE_DIR") else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(dir).canonicalize()?;
    let pin = std::fs::read_to_string(dir.join("guest.sha256"))?;
    if format!("{:x}", Sha256::digest(guest)) != pin.trim() {
        return Err("PHOENIX fixture provider requires the exact authored PE".into());
    }
    let read = |name: &str| -> Result<Vec<u8>, Box<dyn Error>> {
        let path = dir.join(name);
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > 1024 * 1024 {
            return Err("invalid provisioned fixture artifact".into());
        }
        Ok(std::fs::read(path)?)
    };
    let vs = read("vertex.dxil")?;
    let red = read("red.dxil")?;
    let green = read("green.dxil")?;
    let expected = [read("red.rgba")?, read("green.rgba")?];
    if expected.iter().any(|b| b.len() != 64 * 64 * 4) {
        return Err("unexpected fixture reference extent".into());
    }
    let helper = dir.join("draw");
    if !std::fs::symlink_metadata(&helper)?.is_file() {
        return Err("native fixture helper missing".into());
    }
    let sequence = AtomicUsize::new(0);
    state.graphics.lock().map_err(|_| "graphics context poisoned")?.set_provisioned_dxil_renderer(
        vec![(vs.clone(),red),(vs,green)],
        move |id,(w,h),background| {
            if (w,h)!=(64,64) || id>1 || background.len()!=64*64*4 {
                return Err(GraphicsError::Unsupported("authored DXIL witness extent or shader"));
            }
            let n = sequence.fetch_add(1,Ordering::Relaxed);
            if n>=2 {return Err(GraphicsError::Unsupported("authored DXIL witness draw limit"));}
            let input=dir.join(format!("input-{n}.rgba"));
            let output=dir.join(format!("output-{n}.rgba"));
            std::fs::write(&input,background).map_err(backend_error)?;
            let ps=if id==0{"red.metallib"}else{"green.metallib"};
            let result=std::process::Command::new(&helper)
                .arg(dir.join("vertex.metallib")).arg(dir.join(ps))
                .arg("64").arg("64").arg(&input).arg(&output)
                .output().map_err(backend_error)?;
            if !result.status.success(){return Err(backend_error(String::from_utf8_lossy(&result.stderr)));}
            let pixels=std::fs::read(output).map_err(backend_error)?;
            if pixels!=expected[id as usize] {return Err(backend_error("native DXIL fixture pixel mismatch"));}
            eprintln!("PHOENIX standalone DXIL native draw verified: sequence={} shader={} extent=64x64",n+1,id);
            Ok(pixels)
        }
    )?;
    Ok(())
}

/// A completed GPU draw is not a DXGI presentation. Do not treat a clear or
/// copy-only submission as GPU rendering evidence.
pub fn native_draw_completed(state: &ServicesState) -> bool {
    let Ok(g) = state.graphics.lock() else {
        return false;
    };
    if let Ok(latest) = g.last_swapchain_presentation.lock()
        && let Some(f) = latest.as_ref()
    {
        return f.backend == GraphicsBackendId::MetalNative
            && f.draw_count > 0
            && f.present_sequence > 0
            && f.width.checked_mul(f.height).and_then(|n| n.checked_mul(4))
                == Some(f.pixels.len())
            && !f.pixels.is_empty();
    }
    if g.phoenix_v36_5_native_draw_presented() {
        // Texture-routed presents carry no CPU pixels in
        // `last_presentation` (the retained texture was the frame);
        // the loader's presented-draw flag is the same genuine-draw
        // evidence the pixel check below validates, and a presented
        // genuine draw implies a completed native draw.
        return true;
    }
    let Ok(f) = g.last_presentation.lock() else {
        return false;
    };
    f.backend == Some(GraphicsBackendId::MetalNative)
        && f.draw_count > 0
        && f.frame_index > 0
        && f.width.checked_mul(f.height).and_then(|n| n.checked_mul(4)) == Some(f.pixels.len())
        && !f.pixels.is_empty()
}

#[cfg(test)]
mod sampler_tests {
    use super::*;
    use xenora_loader::graphics::{SamplerDesc as GuestSampler, TextureView};

    #[test]
    fn failed_draw_callback_does_not_add_to_profile() {
        use crate::frame_profile::FrameProfiler;

        let profile = Arc::new(MetalRenderProfile::default());
        let mut frame = FrameProfiler::new(Some(Arc::clone(&profile)));
        let now = Instant::now();
        frame.begin_input(now).unwrap();
        let result = profile_draw(Some(&profile), |profiled| {
            assert!(profiled);
            Err(GraphicsError::Unsupported("test"))
        });
        assert!(matches!(result, Err(GraphicsError::Unsupported("test"))));
        assert_eq!(
            frame.present(1, now).unwrap().report_line(),
            "frame-profile sequence=1 input_to_present_ns=0 present_to_present_ns=none metal_render_readback_ns=none metal_draws=0 metal_gpu_command_ns=none metal_gpu_timed_draws=0"
        );
    }

    #[test]
    fn profile_draw_preserves_pixels_and_records_only_usable_gpu_times() {
        use crate::frame_profile::FrameProfiler;

        let pixels = [1, 2, 3, 4];
        let result = profile_draw(None, |profiled| {
            assert!(!profiled);
            Ok((pixels.to_vec(), None))
        });
        assert_eq!(result.unwrap(), pixels);
        assert!(matches!(
            profile_draw(None, |profiled| {
                assert!(!profiled);
                Err(GraphicsError::Unsupported("test"))
            }),
            Err(GraphicsError::Unsupported("test"))
        ));

        let profile = Arc::new(MetalRenderProfile::default());
        let mut frame = FrameProfiler::new(Some(Arc::clone(&profile)));
        frame.begin_input(Instant::now()).unwrap();
        let result = profile_draw(Some(&profile), |profiled| {
            assert!(profiled);
            Ok((pixels.to_vec(), Some(0.000_000_125)))
        });
        assert_eq!(result.unwrap(), pixels);
        let line = frame.present(1, Instant::now()).unwrap().report_line();
        assert!(line.ends_with("metal_draws=1 metal_gpu_command_ns=125 metal_gpu_timed_draws=1"));
        frame.begin_input(Instant::now()).unwrap();
        for seconds in [f64::NAN, f64::INFINITY, f64::MAX, -1.0, 0.0] {
            let result = profile_draw(Some(&profile), |_| Ok((pixels.to_vec(), Some(seconds))));
            assert_eq!(result.unwrap(), pixels);
        }
        let line = frame.present(2, Instant::now()).unwrap().report_line();
        assert!(line.ends_with("metal_draws=5 metal_gpu_command_ns=none metal_gpu_timed_draws=0"));
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn hosted_sampler_honours_address_modes_on_both_axes() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let msl = compile_sampled_shader().expect("translated shader");
        let texture_cache = new_sampled_texture_cache();
        let rgba = [10, 0, 0, 255, 20, 0, 0, 255, 30, 0, 0, 255, 40, 0, 0, 255];
        for vertical in [false, true] {
            for (mode, coordinate, expected) in [
                (D3D12_TEXTURE_ADDRESS_MODE_CLAMP, -0.375, 10),
                (D3D12_TEXTURE_ADDRESS_MODE_WRAP, -0.375, 30),
                (D3D12_TEXTURE_ADDRESS_MODE_MIRROR, -0.375, 20),
                (D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE, -0.375, 20),
                (D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE, -1.375, 40),
            ] {
                let mut guest_sampler = GuestSampler::point_clamp();
                if vertical {
                    guest_sampler.address_v = mode;
                } else {
                    guest_sampler.address_u = mode;
                }
                let coord = if vertical {
                    [0.5, coordinate, 0.0, 0.0]
                } else {
                    [coordinate, 0.5, 0.0, 0.0]
                };
                let draw = TexturedDraw {
                    positions: [
                        [-1.0, 1.0, 0.5, 1.0],
                        [3.0, 1.0, 0.5, 1.0],
                        [-1.0, -3.0, 0.5, 1.0],
                    ],
                    texcoords: [coord; 3],
                    viewport: (1, 1),
                    clear_color: [0, 0, 255, 255],
                    texture: TextureView {
                        format: TextureFormat::Rgba8Unorm,
                        width: if vertical { 1 } else { 4 },
                        height: if vertical { 4 } else { 1 },
                        bytes: &rgba,
                        mip_levels: 1,
                        mip_level: 0,
                        content_hash: None,
                    },
                    sampler: guest_sampler,
                };
                assert_eq!(
                    render_sampled(&gpu, &msl, &draw, &texture_cache).unwrap(),
                    [expected, 0, 0, 255],
                    "mode {mode}, vertical {vertical}"
                );
            }
        }
    }

    /// BORDER (#2085): coordinate -0.375 is texel index -2, outside the
    /// four-texel texture, so it reads the border colour; 0.375 is texel 1.
    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn hosted_sampler_reads_each_border_colour_outside_the_texture() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let msl = compile_sampled_shader().expect("translated shader");
        let texture_cache = new_sampled_texture_cache();
        let rgba = [10, 0, 0, 255, 20, 0, 0, 255, 30, 0, 0, 255, 40, 0, 0, 255];
        for vertical in [false, true] {
            for (colour, outside) in [
                ([0.0, 0.0, 0.0, 0.0], [0, 0, 0, 0]),
                ([0.0, 0.0, 0.0, 1.0], [0, 0, 0, 255]),
                ([1.0, 1.0, 1.0, 1.0], [255, 255, 255, 255]),
            ] {
                for (coordinate, expected) in [(-0.375, outside), (0.375, [20, 0, 0, 255])] {
                    let mut guest_sampler = GuestSampler::point_clamp();
                    guest_sampler.border_color = colour;
                    if vertical {
                        guest_sampler.address_v = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
                    } else {
                        guest_sampler.address_u = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
                    }
                    let coord = if vertical {
                        [0.5, coordinate, 0.0, 0.0]
                    } else {
                        [coordinate, 0.5, 0.0, 0.0]
                    };
                    let draw = TexturedDraw {
                        positions: [
                            [-1.0, 1.0, 0.5, 1.0],
                            [3.0, 1.0, 0.5, 1.0],
                            [-1.0, -3.0, 0.5, 1.0],
                        ],
                        texcoords: [coord; 3],
                        viewport: (1, 1),
                        clear_color: [0, 0, 255, 255],
                        texture: TextureView {
                            format: TextureFormat::Rgba8Unorm,
                            width: if vertical { 1 } else { 4 },
                            height: if vertical { 4 } else { 1 },
                            bytes: &rgba,
                            mip_levels: 1,
                            mip_level: 0,
                            content_hash: None,
                        },
                        sampler: guest_sampler,
                    };
                    assert_eq!(
                        render_sampled(&gpu, &msl, &draw, &texture_cache).unwrap(),
                        expected,
                        "{colour:?} at {coordinate}, vertical {vertical}"
                    );
                }
            }
        }
    }
}

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V18

// PHOENIX_V44_FORMATS: render-target formats the V44 explicit closure may
// prepare. `PreparedRenderTargetFormat::from_dxgi` also admits 26, which is
// excluded here: 26 (R11G11B10_FLOAT) has alpha-less blending semantics that
// are not yet verified against guest blend state. 65 (A8_UNORM) is admitted
// because Metal has an exact A8Unorm format (alpha-only, one byte per texel),
// so the guest's alpha masks/coverage targets keep their D3D12 meaning rather
// than being redirected into a red channel.
// The loader gate in phoenix_v44_parts/impl_v44.rs admits this same set; this
// rejection is the runner-side contract if that gate widens further. Draw and
// readback for the admitted formats need no other runner change: the closure
// already prepares the exact format and `render_with_resource_bindings`
// returns native-format bytes.
fn phoenix_v44_render_target_format(
    color: u32,
) -> Result<xenora_metal::PreparedRenderTargetFormat, GraphicsError> {
    match color {
        28 | 87 | 10 | 24 | 29 | 34 | 49 | 54 | 61 | 65 | 91 => {
            xenora_metal::PreparedRenderTargetFormat::from_dxgi(color)
                .ok_or(GraphicsError::InvalidDescriptor)
        }
        26 => Err(GraphicsError::Unsupported(
            "V44 R11G11B10_FLOAT render target: alpha-less blend semantics unverified",
        )),
        _ => Err(GraphicsError::InvalidDescriptor),
    }
}

fn phoenix_v371_native_blend(
    b: [u8; 8],
) -> Result<xenora_metal::PreparedBlendAttachment, GraphicsError> {
    use xenora_metal::{
        BlendFactor as F, BlendOperation as O, BlendState, ColorWriteMask, PreparedBlendAttachment,
    };
    let factor = |n| {
        Ok(match n {
            1 => F::Zero,
            2 => F::One,
            3 => F::SourceColor,
            4 => F::OneMinusSourceColor,
            5 => F::SourceAlpha,
            6 => F::OneMinusSourceAlpha,
            7 => F::DestinationAlpha,
            8 => F::OneMinusDestinationAlpha,
            9 => F::DestinationColor,
            10 => F::OneMinusDestinationColor,
            // D3D12 BLEND_FACTOR/INV_BLEND_FACTOR use the vec4 blend
            // constant, which is exactly Metal's blend color.
            12 => F::BlendColor,
            13 => F::OneMinusBlendColor,
            // Everything else stays an error, including SRC_ALPHA_SAT (11)
            // (unmapped here) and the dual-source SRC1_*/INV_SRC1_* factors
            // (14-17), which have no Metal equivalent.
            _ => return Err(GraphicsError::InvalidDescriptor),
        })
    };
    let operation = |n| {
        Ok(match n {
            1 => O::Add,
            2 => O::Subtract,
            3 => O::ReverseSubtract,
            4 => O::Min,
            5 => O::Max,
            _ => return Err(GraphicsError::InvalidDescriptor),
        })
    };
    if b[0] > 1 || b[1] & !15 != 0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(PreparedBlendAttachment {
        blend: if b[0] == 0 {
            None
        } else {
            Some(BlendState {
                source_rgb: factor(b[2])?,
                destination_rgb: factor(b[3])?,
                rgb_operation: operation(b[4])?,
                source_alpha: factor(b[5])?,
                destination_alpha: factor(b[6])?,
                alpha_operation: operation(b[7])?,
            })
        },
        write_mask: ColorWriteMask {
            red: b[1] & 1 != 0,
            green: b[1] & 2 != 0,
            blue: b[1] & 4 != 0,
            alpha: b[1] & 8 != 0,
        },
    })
}
#[cfg(test)]
#[test]
fn phoenix_v37_1_blend_map() {
    use xenora_metal::BlendFactor as F;
    let b = phoenix_v371_native_blend([1, 15, 9, 6, 1, 2, 6, 1]).unwrap();
    let z = b.blend.unwrap();
    assert_eq!(z.source_rgb, F::DestinationColor);
    assert_eq!(z.destination_rgb, F::OneMinusSourceAlpha);
    assert!(b.write_mask.alpha);
    let b = phoenix_v371_native_blend([0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    assert!(b.blend.is_none());
    assert!(!b.write_mask.red);
}
#[cfg(test)]
#[test]
fn phoenix_v44_render_target_format_subset() {
    use xenora_metal::PreparedRenderTargetFormat as F;
    for (dxgi, expected) in [
        (28, F::Rgba8Unorm),
        (87, F::Bgra8Unorm),
        (10, F::Rgba16Float),
        (24, F::Rgb10A2Unorm),
        (29, F::Rgba8Srgb),
        (34, F::Rg16Float),
        (49, F::Rg8Unorm),
        (54, F::R16Float),
        (61, F::R8Unorm),
        (65, F::A8Unorm),
        (91, F::Bgra8Srgb),
    ] {
        assert_eq!(
            phoenix_v44_render_target_format(dxgi).unwrap(),
            expected,
            "dxgi {dxgi}"
        );
    }
    for dxgi in [26] {
        assert!(
            matches!(
                phoenix_v44_render_target_format(dxgi),
                Err(GraphicsError::Unsupported(_))
            ),
            "dxgi {dxgi}"
        );
    }
    for dxgi in [0, 11, 42, 71] {
        assert!(
            matches!(
                phoenix_v44_render_target_format(dxgi),
                Err(GraphicsError::InvalidDescriptor)
            ),
            "dxgi {dxgi}"
        );
    }
}
