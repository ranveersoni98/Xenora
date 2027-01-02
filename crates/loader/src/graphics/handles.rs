/// Monotonic nanosecond clock anchored at first graphics activity in this process.
pub fn monotonic_nanos() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

/// Generation-checked opaque guest graphics handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphicsHandle {
    pub id: u32,
    pub generation: u32,
}

impl GraphicsHandle {
    pub const NULL: Self = Self {
        id: 0,
        generation: 0,
    };

    pub fn to_u64(self) -> u64 {
        ((self.generation as u64) << 32) | (self.id as u64)
    }

    pub fn from_u64(val: u64) -> Self {
        Self {
            id: val as u32,
            generation: (val >> 32) as u32,
        }
    }

    /// The next monotonic handle id after `id`, or a named exhaustion
    /// error at [`MAX_GRAPHICS_HANDLE_ID`]. Ids start at 1 (0 is `NULL`)
    /// and are never recycled, so the successor must fail closed at the
    /// ceiling instead of wrapping onto `NULL` or a live object.
    pub const fn checked_successor_id(id: u32) -> Result<u32, GraphicsError> {
        if id >= MAX_GRAPHICS_HANDLE_ID {
            Err(GraphicsError::HandleIdPoolExhausted { last_id: id })
        } else {
            Ok(id + 1)
        }
    }
}

/// D3D12 Command List Type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandListType {
    Direct = 0,
    Bundle = 1,
    Compute = 2,
    Copy = 3,
}

/// D3D12 Resource Dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceDimension {
    Unknown = 0,
    Buffer = 1,
    Texture1D = 2,
    Texture2D = 3,
    Texture3D = 4,
}

/// D3D12 Resource State flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceStates(pub u32);

impl ResourceStates {
    pub const COMMON: Self = Self(0);
    pub const VERTEX_AND_CONSTANT_BUFFER: Self = Self(0x1);
    pub const INDEX_BUFFER: Self = Self(0x2);
    pub const RENDER_TARGET: Self = Self(0x4);
    pub const UNORDERED_ACCESS: Self = Self(0x8);
    pub const DEPTH_WRITE: Self = Self(0x10);
    pub const DEPTH_READ: Self = Self(0x20);
    pub const NON_PIXEL_SHADER_RESOURCE: Self = Self(0x40);
    pub const PIXEL_SHADER_RESOURCE: Self = Self(0x80);
    pub const INDIRECT_ARGUMENT: Self = Self(0x200);
    pub const COPY_DEST: Self = Self(0x400);
    pub const COPY_SOURCE: Self = Self(0x800);
    pub const PRESENT: Self = Self(0);
}

/// Identity of the graphics execution backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsBackendId {
    /// Deterministic software reference rasterizer (strictly for tests/CI without Metal).
    SoftwareReference,
    /// Native Apple Silicon Metal GPU rendering pipeline.
    MetalNative,
}

/// Explicit result of graphics command execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionOutcome {
    pub backend: GraphicsBackendId,
    pub pixels: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub draw_count: usize,
}

/// Typed error for graphics operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphicsError {
    InvalidDeviceHandle,
    InvalidQueueHandle,
    InvalidFenceHandle,
    FenceLimitExceeded,
    FenceTimeout {
        fence: GraphicsHandle,
        /// Queue whose wait timed out, or `GraphicsHandle::NULL` for a
        /// host-side `wait_for_fence` that waited on no queue.
        queue: GraphicsHandle,
        requested: u64,
        completed: u64,
    },
    InvalidAllocatorHandle,
    InvalidCommandListHandle,
    InvalidResourceHandle,
    ResourceLifetimeViolation,
    CommandListNotRecording,
    CommandListAlreadyClosed,
    EmptyCommandList,
    InvalidDescriptor,
    /// A descriptor range or heap request exceeds the capacity of the heap
    /// class it was validated against: 64 for the public and execution
    /// paths, `MAX_COM_DESCRIPTORS_PER_HEAP` for COM heaps and COM root
    /// tables. The numbers travel with the error so a trace can tell a
    /// title-scale range from a small public table without guessing.
    DescriptorRangeBeyondCapacity {
        start: u32,
        count: u32,
        capacity: u32,
    },
    /// The monotonic graphics handle id pool reached its ceiling. Ids are
    /// never recycled, so the next id must fail closed instead of wrapping
    /// to `NULL` (0) or onto a live object.
    HandleIdPoolExhausted {
        last_id: u32,
    },
    InvalidViewport,
    /// A scissor rectangle with `right < left` or `bottom < top`.
    InvalidScissorRect,
    Memory(MemoryError),
    DeviceCreationFailure(String),
    BackendError(String),
    NativeMetalRequired,
    /// An index buffer format other than DXGI `R16_UINT` (57) or `R32_UINT` (42).
    InvalidIndexFormat(u32),
    /// An indexed draw reads past its index buffer or fetches a vertex,
    /// after applying the base vertex, outside its vertex buffer, or a flat
    /// draw reads its vertices outside the vertex buffer.
    IndexOutOfRange,
    /// A buffer copy range outside the source or destination buffer, or one
    /// whose end overflows.
    CopyOutOfRange,
    /// CopyResource between resources that differ in type, size or format.
    CopyResourceMismatch,
    /// A guest GPU virtual address is zero, unaligned, empty or wraps.
    InvalidGpuAddress,
    /// A guest GPU virtual address range overlaps a live reservation.
    GpuAddressConflict,
    /// No reservation covers the translated address, or it is not mapped.
    GpuAddressNotMapped,
    /// A previous execution failed and the list has not been reset. The
    /// partially applied work cannot be retried safely.
    SubmissionFailed,
    /// A descriptor heap, view, sampler, root signature, binding or draw
    /// outside the supported subset. Nothing is drawn.
    Unsupported(&'static str),
}

impl std::fmt::Display for GraphicsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDeviceHandle => write!(f, "invalid or stale graphics device handle"),
            Self::InvalidQueueHandle => write!(f, "invalid or stale command queue handle"),
            Self::InvalidFenceHandle => write!(f, "invalid or stale graphics fence handle"),
            Self::FenceLimitExceeded => write!(f, "graphics fence or queue wait limit exceeded"),
            Self::FenceTimeout {
                fence,
                queue,
                requested,
                completed,
            } => {
                write!(
                    f,
                    "graphics fence timed out waiting for {requested}; completed {completed} (fence={:#x} queue={:#x})",
                    fence.to_u64(),
                    queue.to_u64()
                )
            }
            Self::InvalidAllocatorHandle => write!(f, "invalid or stale command allocator handle"),
            Self::InvalidCommandListHandle => write!(f, "invalid or stale command list handle"),
            Self::InvalidResourceHandle => write!(f, "invalid or stale graphics resource handle"),
            Self::ResourceLifetimeViolation => write!(f, "graphics resource lifetime violation"),
            Self::CommandListNotRecording => write!(f, "command list is not in recording state"),
            Self::CommandListAlreadyClosed => write!(f, "command list has already been closed"),
            Self::EmptyCommandList => write!(f, "attempted to submit an empty command list"),
            Self::InvalidDescriptor => write!(f, "invalid descriptor or descriptor range"),
            Self::DescriptorRangeBeyondCapacity {
                start,
                count,
                capacity,
            } => write!(
                f,
                "[descriptor-capacity] range start={start} count={count} end={} exceeds heap capacity {capacity}",
                u64::from(*start) + u64::from(*count)
            ),
            Self::HandleIdPoolExhausted { last_id } => write!(
                f,
                "[handle-pool] graphics handle id pool exhausted at last_id={last_id} (max {MAX_GRAPHICS_HANDLE_ID}); refusing to wrap"
            ),
            Self::InvalidViewport => write!(f, "invalid viewport extent or bounds"),
            Self::InvalidScissorRect => write!(f, "invalid scissor rectangle bounds"),
            Self::Memory(e) => write!(f, "guest memory error: {e}"),
            Self::DeviceCreationFailure(msg) => write!(f, "device creation failure: {msg}"),
            Self::BackendError(msg) => write!(f, "metal backend error: {msg}"),
            Self::NativeMetalRequired => write!(
                f,
                "native Metal backend required but not provided or failed"
            ),
            Self::InvalidIndexFormat(format) => {
                write!(f, "unsupported index buffer format {format}")
            }
            Self::IndexOutOfRange => write!(f, "draw outside its index or vertex buffer"),
            Self::CopyOutOfRange => write!(
                f,
                "buffer copy range outside the source or destination buffer"
            ),
            Self::CopyResourceMismatch => write!(
                f,
                "copy between resources that differ in type, size or format"
            ),
            Self::InvalidGpuAddress => write!(f, "invalid guest GPU virtual address range"),
            Self::GpuAddressConflict => write!(f, "guest GPU virtual address range overlaps"),
            Self::GpuAddressNotMapped => write!(f, "guest GPU virtual address is not mapped"),
            Self::SubmissionFailed => write!(
                f,
                "a previous submission failed; reset the command list before submitting it again"
            ),
            Self::Unsupported(what) => write!(f, "unsupported graphics operation: {what}"),
        }
    }
}

impl std::error::Error for GraphicsError {}

impl From<MemoryError> for GraphicsError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

/// Resource description for buffer/texture creation.
#[derive(Clone, Debug)]
pub struct ResourceDesc {
    pub dimension: ResourceDimension,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format_rgba8: bool,
}

/// Guest Graphics Resource.
#[derive(Clone, Debug)]
pub struct GraphicsResource {
    pub handle: GraphicsHandle,
    /// The device that created this resource.
    pub device: GraphicsHandle,
    pub desc: ResourceDesc,
    pub state: ResourceStates,
    pub guest_backing_addr: Option<u64>,
    /// True when `guest_backing_addr` was bound by
    /// [`GraphicsContext::bind_proven_guest_backing`], i.e. this texture is
    /// a host mirror of guest bytes rather than a resource the guest owns.
    /// A guest placement over that address revokes the borrow (the guest
    /// reclaimed the VA); a placement over a guest-owned resource is still
    /// refused. See `PHOENIX_V86` in `pipelines.rs`.
    pub guest_borrowed: bool,
    pub data: Vec<u8>,
    /// Logical shadow size in bytes: the resource's capacity, set at
    /// creation to the allocated shadow size. `data.len()` equals this
    /// except after `bind_proven_guest_backing` drops the shadow bytes
    /// of a guest-backed resource (sampled reads then live-read guest
    /// memory), when `data` is empty. Span/capacity math on a resource
    /// that may be guest-backed must use `shadow_len`, never
    /// `data.len()`; code that writes into the shadow must call
    /// `materialize_shadow` first.
    pub shadow_len: u64,
    /// The texel format of a `Texture2D` that a shader resource view may
    /// read; `None` for buffers and textures without a supported format.
    pub texture_format: Option<TextureFormat>,
    /// Monotonic render generation incremented on genuine draw completion.
    pub rendered_epoch: u64,
    /// Monotonic counter bumped when a host-visible guest write lands in
    /// this resource's guest-backed span through Xenora's own write paths
    /// (DirectStorage landings, copy commands, CPU map writes; see
    /// [`GraphicsContext::note_guest_write`]). Distinct from
    /// `rendered_epoch` (GPU draw completion): sampled-texture cache/hash
    /// logic can key on `(handle, guest_write_epoch)` instead of
    /// rehashing the full level whenever the epoch is unchanged.
    /// CPU stores are counted inside `with_guest_write_epochs` and
    /// published at scope exit. The span is the *effective* backing:
    /// a bound `guest_backing_addr`, or a proven whole-resource
    /// GPU-address mapping (see `proven_mapped_guest_backing`) for a
    /// CPU-written plane that was never explicitly bound. Keep content
    /// hashing for unobserved writes (host writes straight into guest
    /// memory, and stores landing outside any counted scope). DBT
    /// stores are not in that class: scalar/vector store helpers and
    /// the shared semantics call the counted `guest_write_*` entries,
    /// so DBT slices inside `with_guest_write_epochs` publish epochs
    /// exactly like interpreter slices.
    pub guest_write_epoch: u64,
    pub phoenix_v36_4_clear_epoch: u64,
    /// Last render generation presented explicitly via a swapchain.
    pub presented_epoch: u64,
    /// `guest_write_epoch` value at the last completed present of this
    /// resource. A CPU-written plane (Bink decode writeback) is fresh
    /// when `guest_write_epoch > presented_guest_epoch`, independent of
    /// any GPU draw into the handle.
    pub presented_guest_epoch: u64,
    /// Number of genuine draws targeting this resource since its last present.
    pub draw_count_since_present: usize,
    /// One completed explicit RTV clear, independent of genuine draw evidence.
    pub explicit_clear_since_present: bool,
    /// Monotonic nanosecond timestamp when the latest drawing submission began.
    pub last_submitted_ns: u64,
    /// Monotonic nanosecond timestamp when that drawing submission completed.
    pub last_gpu_completed_ns: u64,
    /// DXGI format code for swapchain back-buffers or resources (`28` = RGBA8).
    pub dxgi_format: u32,
}

/// Sampled-texture hash check and first-write tracking at use (adapted
/// from larp's `texevents::fed_check`/`check` cadence, which re-hashes at
/// most 64 MiB per frame round-robin and at most once per frame per
/// address at a use, then follows a mismatch for 120 frames). The check
/// never alters the bytes a sampled read returns, so guest-backed planes
/// keep their live-read semantics exactly (a Bink plane's bytes are
/// whatever guest memory holds at the read).
///
/// Per-resource state lives in a bounded side registry rather than as
/// fields on [`GraphicsResource`]/`GraphicsContext`: the sampled-read
/// paths borrow `&self`, so plain fields could not be updated at the use
/// site without re-signaturing every caller, and literal constructors in
/// `resources.rs`/`recording.rs`/`pipelines.rs` would all have to change
/// in lockstep. Entries are keyed by (context identity, handle), where
/// the identity is the context's `last_presentation` Arc address: a
/// context can move while its entries stay keyed, and a later context at
/// the same address must not inherit them. The frame is the context's
/// present sequence.
///
/// First-write tracking: the state also remembers the first content hash
/// seen (and whether those bytes were blank), the frame of every later
/// change, and how many changes were observed. A texture that has not
/// changed yet, or changed within [`TEX_HASH_HOT_FRAMES`], is *hot* and
/// is hashed on every sampled use - subject to the per-frame probe
/// rotation below - so a plane the guest rewrites in place without an
/// epoch-visible store is seen at its next sample instead of waiting for
/// the once-per-frame cadence. Observed changes are published into the
/// owning resource's `guest_write_epoch` at the next scheduler slice
/// (`with_guest_write_epochs`) and folded into
/// `GraphicsContext::sampled_texture_freshness_key`, so caches keyed on
/// either invalidate even when no counted store saw the write. The shape
/// guess (one mip, one or two bytes a texel, no unordered-access view)
/// is adapted from the native reference port's `textures::awaits_first_write`; the hot
/// window and probe rotation follow its `hot_keys` notes and the Metal reference port
/// movie-plane notes.
pub(crate) const TEX_HASH_FRAME_BYTE_BUDGET: u64 = 64 << 20;
/// Frames a mismatch is followed (its `doubt_until_frame` stays ahead)
/// before it stops being current evidence.
pub(crate) const TEX_HASH_DOUBT_FRAMES: u64 = 120;
/// Mismatch log lines emitted process-wide; the counter always advances.
pub(crate) const TEX_HASH_SAID_BOUND: u64 = 16;
/// Registry entries kept at once; on overflow the states are dropped and
/// rebuilt, counters survive.
const TEX_HASH_MAX_STATES: usize = 8192;
/// Frames a texture stays hot after its last observed content change
/// (the native reference port's `HOT`, 600 submissions). A plane rewritten every frame
/// keeps renewing it; one never written stays hot through `written`.
pub(crate) const TEX_HASH_HOT_FRAMES: u64 = 600;
/// Textures the first-write/hot rotation probes per present frame
/// (`XENORA_TEX_FIRST_WRITE_PROBES`; 0 turns the rotation off and keeps
/// the pre-existing cadence exactly). Each admitted probe still spends
/// the shared [`TEX_HASH_FRAME_BYTE_BUDGET`]. The rotation resumes after
/// the last admitted key, so a hot set larger than the budget is covered
/// over successive frames (the reference's resuming probe cursor).
pub(crate) const TEX_HASH_FIRST_WRITE_PROBES_DEFAULT: u64 = 64;

/// Per-frame first-write probe limit, latched once from
/// `XENORA_TEX_FIRST_WRITE_PROBES` (default
/// [`TEX_HASH_FIRST_WRITE_PROBES_DEFAULT`], 0 disables).
pub(crate) fn tex_hash_first_write_probe_limit() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var_os("XENORA_TEX_FIRST_WRITE_PROBES")
            .and_then(|value| value.to_str().and_then(|text| text.parse::<u64>().ok()))
            .unwrap_or(TEX_HASH_FIRST_WRITE_PROBES_DEFAULT)
    })
}

/// Whether the first-write/hot rotation is enabled at all.
pub(crate) fn tex_hash_first_write_enabled() -> bool {
    tex_hash_first_write_probe_limit() != 0
}

/// Registry key for one sampled texture level: (context identity,
/// handle, mip level). The level is part of the key so a read of one
/// level can never compare its hash against another level's stored one.
type SampledHashKey = (usize, u64, u32);

/// One resource level's sampled-read check cadence and first-write
/// tracking.
pub(crate) struct SampledHashCheckState {
    /// Mip level this state tracks (also part of the registry key).
    pub level: u32,
    /// Hash of the level bytes at the last completed check (`None`
    /// before the first completed check).
    pub last_hash: Option<(u64, u64)>,
    /// `guest_write_epoch` at the last completed (budget-admitted)
    /// check. A later guest write bumps the epoch, so a same-frame
    /// repeat use after a CPU-written plane rewrite (Bink writeback)
    /// re-checks instead of trusting the stored hash for the rest of
    /// the frame. `None` until a check completes.
    pub last_epoch: Option<u64>,
    /// Present-sequence frame of the last check attempt for this
    /// resource (recorded even when the byte budget skipped the stored
    /// hash, so a same-frame repeat use does not recompute it).
    pub last_check_frame: u64,
    /// Frame through which the last mismatch is followed.
    pub doubt_until_frame: u64,
    /// Hash of the first budget-admitted check, and whether those bytes
    /// were all zero (a plane realized before its decode).
    pub first_hash: Option<(u64, u64)>,
    pub first_blank: bool,
    /// A content change after the first sight was observed, so the
    /// texture is no longer "hot until first write".
    pub written: bool,
    /// Present frame of the first observed change (test/report surface;
    /// the hot window uses `last_write_frame`).
    #[allow(dead_code)] // reporting/test API
    pub first_write_frame: Option<u64>,
    /// Present frame of the latest observed change.
    pub last_write_frame: u64,
    /// Budget-admitted checks so far (test/report surface).
    #[allow(dead_code)] // reporting/test API
    pub probes: u64,
    /// Observed content changes, monotonic.
    pub observed_writes: u64,
    /// `observed_writes` already published into the resource's
    /// `guest_write_epoch` (see `take_observed_guest_writes`).
    pub published_writes: u64,
    /// A descriptor heap named this resource through a UAV: a dispatch
    /// may rewrite it, so it is never treated as a movie plane again.
    pub uav_seen: bool,
    /// Last present frame that consumed a first-write probe slot.
    pub last_probe_frame: u64,
}

impl SampledHashCheckState {
    fn new(frame: u64, level: u32) -> Self {
        Self {
            level,
            last_hash: None,
            last_epoch: None,
            last_check_frame: frame,
            doubt_until_frame: 0,
            first_hash: None,
            first_blank: false,
            written: false,
            first_write_frame: None,
            last_write_frame: 0,
            probes: 0,
            observed_writes: 0,
            published_writes: 0,
            uav_seen: false,
            last_probe_frame: u64::MAX,
        }
    }

    /// Hot while no write was seen, or within [`TEX_HASH_HOT_FRAMES`] of
    /// the last one; a UAV-named texture is never hot.
    fn hot(&self, frame: u64) -> bool {
        !self.uav_seen
            && (!self.written || frame.saturating_sub(self.last_write_frame) < TEX_HASH_HOT_FRAMES)
    }
}

/// Outcome of recording one at-use check.
pub(crate) enum TexHashOutcome {
    FirstSight,
    Match,
    Mismatch { doubt_until_frame: u64 },
    BudgetSkipped,
}

/// What one recorded check learned, for the caller's bounded logging.
pub(crate) struct TexHashRecord {
    pub outcome: TexHashOutcome,
    /// This check was the first admitted one for the resource.
    #[allow(dead_code)] // reporting/test API
    pub first_sight: bool,
    /// The bytes of this read were all zero.
    #[allow(dead_code)] // reporting/test API
    pub blank: bool,
    /// The first content change after the first sight.
    pub first_write: bool,
    /// Whether the first sight was blank.
    pub first_blank: bool,
    pub observed_writes: u64,
}

/// Round-robin admission of first-write/hot probes: at most `limit` keys
/// per present frame and context, one probe per key per frame, resuming
/// after the last admitted key so a hot set larger than the limit is
/// covered over successive frames.
struct FirstWriteProbeBudget {
    context: usize,
    frame: u64,
    limit: Option<u64>,
    cursor: Option<SampledHashKey>,
    admitted: Vec<SampledHashKey>,
    next_scan: u64,
    rest_shift: u8,
}

impl FirstWriteProbeBudget {
    const fn new() -> Self {
        Self {
            context: 0,
            frame: u64::MAX,
            limit: None,
            cursor: None,
            admitted: Vec::new(),
            next_scan: 0,
            rest_shift: 0,
        }
    }

    fn wake(&mut self) {
        self.next_scan = 0;
        self.rest_shift = 0;
    }

    fn limit(&mut self) -> u64 {
        *self
            .limit
            .get_or_insert_with(tex_hash_first_write_probe_limit)
    }

    fn begin(
        &mut self,
        frame: u64,
        context: usize,
        states: &BTreeMap<SampledHashKey, SampledHashCheckState>,
        eligible: impl Fn(u64) -> bool,
    ) {
        if self.frame == frame && self.context == context {
            return;
        }
        if self.context != context {
            self.context = context;
            self.cursor = None;
            self.wake();
        } else if frame < self.frame {
            self.wake();
        }
        self.frame = frame;
        self.admitted.clear();
        if frame < self.next_scan {
            return;
        }
        let limit = self.limit();
        if limit == 0 {
            return;
        }
        // Only skip rotation work when *all* states are cold. Eligibility
        // can change independently of writes, so even an ineligible hot
        // key prevents sleep. At-use hashes continue on their usual cadence.
        let keys: Vec<SampledHashKey> = states
            .range((context, 0, 0)..=(context, u64::MAX, u32::MAX))
            .filter(|(_, state)| state.hot(frame))
            .map(|(&key, _)| key)
            .collect();
        if keys.is_empty() {
            self.next_scan = frame.saturating_add(8 << self.rest_shift);
            self.rest_shift = (self.rest_shift + 1).min(5);
            return;
        }
        self.wake();
        // Resume after the last admitted key, wrapping to the first.
        let start = self
            .cursor
            .map(|cursor| keys.partition_point(|&key| key <= cursor))
            .unwrap_or(0)
            % keys.len();
        for step in 0..keys.len() {
            if self.admitted.len() as u64 >= limit {
                break;
            }
            let key = keys[(start + step) % keys.len()];
            let state = &states[&key];
            if state.last_probe_frame == frame || !eligible(key.1) {
                continue;
            }
            self.admitted.push(key);
            self.cursor = Some(key);
        }
    }

    fn wants(
        &self,
        key: SampledHashKey,
        states: &BTreeMap<SampledHashKey, SampledHashCheckState>,
    ) -> bool {
        self.admitted.contains(&key)
            && states
                .get(&key)
                .is_none_or(|state| state.last_probe_frame != self.frame)
    }
}

/// Per-frame cache of the resources named by unordered-access views: the
/// view-level write watch. Rebuilt from the descriptor heaps when a
/// descriptor slot changed (`descriptor_slot_generation`), at most
/// [`UAV_WATCH_SCANS_PER_FRAME`] times a present frame, so repeated
/// sampled reads of one resource cost one binary search and a descriptor
/// rewrite burst is still seen promptly. A resource named by a UAV is
/// never a movie plane (the native reference port's "no unordered-access flag" rule).
struct UavWatch {
    context: usize,
    generation: u64,
    frame: u64,
    scans: u32,
    resources: Vec<u64>,
}

/// Heap rescans the UAV watch may run in one present frame. The first scan
/// of a frame covers everything already written; the rest catch views
/// created while the frame runs. Beyond them the index is at most one
/// frame stale, which only costs a wasted probe of a UAV-written texture.
const UAV_WATCH_SCANS_PER_FRAME: u32 = 4;

impl UavWatch {
    const fn new() -> Self {
        Self {
            context: 0,
            generation: u64::MAX,
            frame: u64::MAX,
            scans: 0,
            resources: Vec::new(),
        }
    }
}

struct TexHashRegistry {
    states: BTreeMap<SampledHashKey, SampledHashCheckState>,
    budget_frame: u64,
    budget_spent: u64,
    first_write: BTreeMap<usize, FirstWriteProbeBudget>,
    uav_watch: UavWatch,
}

impl TexHashRegistry {
    fn wants_check(&self, key: SampledHashKey, frame: u64, epoch: u64) -> bool {
        !self
            .states
            .get(&key)
            .is_some_and(|state| state.last_check_frame == frame && state.last_epoch == Some(epoch))
    }

    /// Admission for a first-write/hot probe of `key` in `frame`. Builds
    /// the frame's rotating admitted set on the first call (bounded by the
    /// configured limit), then admits each key at most once per frame.
    fn wants_first_write_probe(
        &mut self,
        key: SampledHashKey,
        frame: u64,
        eligible: impl Fn(u64) -> bool,
    ) -> bool {
        let budget = self.first_write.entry(key.0).or_insert_with(FirstWriteProbeBudget::new);
        budget.begin(frame, key.0, &self.states, eligible);
        budget.wants(key, &self.states)
    }

    /// Resources a live UAV view names, cached per frame and descriptor
    /// generation; `rebuild` scans the heaps only when the cache misses.
    fn uav_resources(
        &mut self,
        context: usize,
        generation: u64,
        frame: u64,
        rebuild: impl FnOnce() -> Vec<u64>,
    ) -> &[u64] {
        let watch = &mut self.uav_watch;
        if watch.context != context {
            watch.context = context;
            watch.generation = u64::MAX;
            watch.frame = u64::MAX;
            watch.scans = 0;
        }
        if watch.frame != frame {
            watch.frame = frame;
            watch.scans = 0;
        }
        if watch.generation != generation && watch.scans < UAV_WATCH_SCANS_PER_FRAME {
            let mut resources = rebuild();
            resources.sort_unstable();
            resources.dedup();
            watch.resources = resources;
            watch.generation = generation;
            watch.scans += 1;
        }
        &watch.resources
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        key: SampledHashKey,
        frame: u64,
        len: u64,
        hash: (u64, u64),
        epoch: u64,
        blank: bool,
        probe: bool,
        uav: bool,
    ) -> TexHashRecord {
        use std::sync::atomic::Ordering::Relaxed;
        if self.budget_frame != frame {
            self.budget_frame = frame;
            self.budget_spent = 0;
        }
        if self.states.len() >= TEX_HASH_MAX_STATES && !self.states.contains_key(&key) {
            self.states.clear();
            // Every pending publication lived in the cleared states.
            OBSERVED_WRITES_PENDING.store(0, Relaxed);
        }
        let state = self
            .states
            .entry(key)
            .or_insert_with(|| {
                if let Some(budget) = self.first_write.get_mut(&key.0) {
                    budget.wake();
                }
                SampledHashCheckState::new(frame, key.2)
            });
        state.last_check_frame = frame;
        if uav {
            state.uav_seen = true;
        }
        if self.budget_spent.saturating_add(len) > TEX_HASH_FRAME_BYTE_BUDGET {
            TEX_HASH_SKIPPED_BUDGET.fetch_add(1, Relaxed);
            return TexHashRecord {
                outcome: TexHashOutcome::BudgetSkipped,
                first_sight: false,
                blank,
                first_write: false,
                first_blank: state.first_blank,
                observed_writes: state.observed_writes,
            };
        }
        self.budget_spent = self.budget_spent.saturating_add(len);
        TEX_HASH_CHECKS.fetch_add(1, Relaxed);
        // The stored hash now stands for (hash, epoch): publish the
        // epoch only together with an admitted hash, so a budget skip
        // above leaves `last_epoch` stale and the next use re-checks.
        state.last_epoch = Some(epoch);
        state.probes = state.probes.saturating_add(1);
        if probe {
            state.last_probe_frame = frame;
        }
        if state.first_hash.is_none() {
            state.first_hash = Some(hash);
            state.first_blank = blank;
            state.last_hash = Some(hash);
            if blank {
                TEX_HASH_BLANK_SIGHTS.fetch_add(1, Relaxed);
            }
            return TexHashRecord {
                outcome: TexHashOutcome::FirstSight,
                first_sight: true,
                blank,
                first_write: false,
                first_blank: blank,
                observed_writes: 0,
            };
        }
        if state.last_hash == Some(hash) {
            return TexHashRecord {
                outcome: TexHashOutcome::Match,
                first_sight: false,
                blank,
                first_write: false,
                first_blank: state.first_blank,
                observed_writes: state.observed_writes,
            };
        }
        state.last_hash = Some(hash);
        if let Some(budget) = self.first_write.get_mut(&key.0) {
            budget.wake();
        }
        state.observed_writes = state.observed_writes.saturating_add(1);
        OBSERVED_WRITES_PENDING.fetch_add(1, Relaxed);
        let first_write = !state.written;
        state.written = true;
        state.first_write_frame.get_or_insert(frame);
        state.last_write_frame = frame;
        state.doubt_until_frame = frame.saturating_add(TEX_HASH_DOUBT_FRAMES);
        TEX_HASH_MISMATCHES.fetch_add(1, Relaxed);
        if first_write {
            TEX_HASH_FIRST_WRITES.fetch_add(1, Relaxed);
        }
        TexHashRecord {
            outcome: TexHashOutcome::Mismatch {
                doubt_until_frame: state.doubt_until_frame,
            },
            first_sight: false,
            blank,
            first_write,
            first_blank: state.first_blank,
            observed_writes: state.observed_writes,
        }
    }
}

static TEX_HASH_REGISTRY: Mutex<TexHashRegistry> = Mutex::new(TexHashRegistry {
    states: BTreeMap::new(),
    budget_frame: u64::MAX,
    budget_spent: 0,
    first_write: BTreeMap::new(),
    uav_watch: UavWatch::new(),
});
/// At-use checks completed (budget-admitted), process-wide.
static TEX_HASH_CHECKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Completed checks whose hash differed from the stored one.
static TEX_HASH_MISMATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// First reads/frame turned away by the per-frame byte budget.
static TEX_HASH_SKIPPED_BUDGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Mismatch lines emitted so far (bounded by [`TEX_HASH_SAID_BOUND`]).
static TEX_HASH_SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// First content changes after a first sight (a movie plane's first decode).
static TEX_HASH_FIRST_WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// First-write lines emitted so far (bounded by [`TEX_HASH_SAID_BOUND`]).
static TEX_HASH_FIRST_WRITE_SAID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// First sights whose bytes were all zero (planes made before their decode).
static TEX_HASH_BLANK_SIGHTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Observed content changes not yet published into a resource epoch.
static OBSERVED_WRITES_PENDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Drop for GraphicsContext {
    /// Retire this context's sampled-hash entries. Keys are the context's
    /// `last_presentation` Arc address, which a later context can reuse
    /// once this one is gone; removing them here keeps a reused address
    /// from inheriting another context's hashes or observed writes (which
    /// would otherwise be published into this one's resources).
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let context = self.sampled_registry_context();
        let mut unpublished = 0u64;
        {
            let mut registry = TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.first_write.remove(&context);
            let keys: Vec<SampledHashKey> = registry
                .states
                .range((context, 0, 0)..=(context, u64::MAX, u32::MAX))
                .map(|(&key, _)| key)
                .collect();
            for key in keys {
                if let Some(state) = registry.states.remove(&key) {
                    unpublished = unpublished.saturating_add(
                        state.observed_writes.saturating_sub(state.published_writes),
                    );
                }
            }
        }
        if unpublished != 0 {
            OBSERVED_WRITES_PENDING
                .try_update(Relaxed, Relaxed, |pending| {
                    Some(pending.saturating_sub(unpublished))
                })
                .ok();
        }
    }
}

/// Completed at-use hash checks so far in this process.
#[allow(dead_code)] // reporting/test API; counters advance regardless
pub(crate) fn sampled_hash_check_count() -> u64 {
    TEX_HASH_CHECKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// At-use checks that found changed sampled bytes so far.
#[allow(dead_code)] // reporting/test API; counters advance regardless
pub(crate) fn sampled_hash_mismatch_count() -> u64 {
    TEX_HASH_MISMATCHES.load(std::sync::atomic::Ordering::Relaxed)
}

/// First reads per frame turned away by the hash byte budget so far.
#[allow(dead_code)] // reporting/test API; counters advance regardless
pub(crate) fn sampled_hash_budget_skipped_count() -> u64 {
    TEX_HASH_SKIPPED_BUDGET.load(std::sync::atomic::Ordering::Relaxed)
}

/// First content changes after a first sight so far (a movie plane's
/// first decode, or any other in-place rewrite the check saw).
#[allow(dead_code)] // reporting/test API; counters advance regardless
pub(crate) fn sampled_first_write_count() -> u64 {
    TEX_HASH_FIRST_WRITES.load(std::sync::atomic::Ordering::Relaxed)
}

/// First sights whose bytes were all zero so far.
#[allow(dead_code)] // reporting/test API; counters advance regardless
pub(crate) fn sampled_blank_first_sight_count() -> u64 {
    TEX_HASH_BLANK_SIGHTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Observed content changes not yet published into a resource epoch.
#[allow(dead_code)] // reporting/test API; counters advance regardless
pub(crate) fn sampled_observed_writes_pending() -> u64 {
    OBSERVED_WRITES_PENDING.load(std::sync::atomic::Ordering::Relaxed)
}

impl GraphicsResource {
    /// Re-materialize a dropped shadow to `shadow_len` zero bytes, for a
    /// caller about to write shadow bytes into a guest-backed resource
    /// whose backing was dropped at bind time. No-op when the shadow is
    /// already at full length.
    pub(crate) fn materialize_shadow(&mut self) {
        if self.data.len() as u64 != self.shadow_len {
            self.data.resize(self.shadow_len as usize, 0);
        }
    }

    /// Advance the guest-write epoch by one (saturating at `u64::MAX`, so
    /// equality checks against a previously sampled epoch stay sound) and
    /// return the new value.
    pub fn bump_guest_write_epoch(&mut self) -> u64 {
        self.guest_write_epoch = self.guest_write_epoch.saturating_add(1);
        self.guest_write_epoch
    }

    /// Record a guest write of `len` bytes at `address`: bump
    /// `guest_write_epoch` and return `true` iff the written range
    /// overlaps this resource's guest-backed span
    /// `[guest_backing_addr, guest_backing_addr + shadow_len)`.
    /// Unbacked and empty resources, zero-length writes, and ranges that
    /// overflow `u64` never bump.
    pub fn note_guest_write(&mut self, address: u64, len: u64) -> bool {
        let Some(base) = self.guest_backing_addr else {
            return false;
        };
        self.note_write_to_backing(base, address, len)
    }

    /// As `note_guest_write`, but against a caller-supplied effective
    /// backing base: the bound address, or a proven whole-resource
    /// mapping resolved by the context (see
    /// `GraphicsContext::effective_guest_backing_addr`). Used for
    /// CPU-written planes whose proof is a GPU-address mapping rather
    /// than an explicit bind, so their epoch bumps on guest stores
    /// exactly like bound planes.
    pub fn note_write_to_backing(&mut self, base: u64, address: u64, len: u64) -> bool {
        if len == 0 || self.shadow_len == 0 {
            return false;
        }
        let (Some(span_end), Some(write_end)) =
            (base.checked_add(self.shadow_len), address.checked_add(len))
        else {
            return false;
        };
        if address < span_end && base < write_end {
            self.bump_guest_write_epoch();
            true
        } else {
            false
        }
    }
}

// A slice borrows its GuestMemory exclusively. Use its address only as an
// identity inside that borrow, never as a dereferenceable pointer. Collect
// counts rather than one record per decoder store. Holding the graphics
// mutex during guest execution would deadlock reentrant graphics imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuWriteRange {
    base: u64,
    end: u64,
    prefix_end: u64,
    handle: GraphicsHandle,
    /// `Some(heap_id)` for a descriptor-heap range (explicit guest
    /// `cpu_base`, span `slots * 32`) instead of a resource range. Heap
    /// ranges publish into `DescriptorHeap::guest_write_epoch` so caches
    /// keyed on `(heap, epoch)` can see plain guest stores to heap
    /// records, which no device call reports.
    heap: Option<u32>,
    /// `true` when the base came from a proven whole-resource mapping
    /// (`proven_mapped_guest_backing`) rather than a bound
    /// `guest_backing_addr`; publication re-proves the mapping instead
    /// of re-checking the bound address.
    mapped: bool,
    stores: u64,
}

struct CpuWriteScope {
    memory: usize,
    ranges: Arc<Vec<CpuWriteRange>>,
    dirty: bool,
    touched: Vec<std::ops::Range<usize>>,
}

// Merge adjacent table indices so publication skips untouched resources.
// Store counts remain per resource, including overlapping guest aliases.
fn touch_write_range(touched: &mut Vec<std::ops::Range<usize>>, index: usize) {
    let at = touched.partition_point(|r| r.end < index);
    if at == touched.len() || touched[at].start > index + 1 {
        touched.insert(at, index..index + 1);
        return;
    }
    touched[at].start = touched[at].start.min(index);
    touched[at].end = touched[at].end.max(index + 1);
    if at + 1 < touched.len() && touched[at].end == touched[at + 1].start {
        let next = touched.remove(at + 1);
        touched[at].end = next.end;
    }
}

#[test]
fn dirty_runs_merge_in_both_directions() {
    let mut runs = Vec::new();
    for i in [6, 2, 4, 3, 3, 1, 9, 5] {
        touch_write_range(&mut runs, i);
    }
    assert_eq!(runs, [1..7, 9..10]);
}

thread_local! {
    static CPU_WRITES: std::cell::RefCell<Option<CpuWriteScope>> =
        const { std::cell::RefCell::new(None) };
}

/// One entry of the counted-store table shared by overlapping wave slices.
///
/// A parallel slice cannot hold `&mut GuestMemory`, so it cannot install the
/// thread-local [`CpuWriteScope`] that [`GraphicsContext::with_guest_write_epochs`]
/// uses on the exclusive path. Its stores still run on the shared memory
/// handle, so they are counted here instead: the same effective-backing
/// ranges as the exclusive scope, with atomic per-range counters any slice may
/// advance without a lock. The wave join
/// ([`GraphicsContext::fold_parallel_cpu_stores`]) drains the counters into
/// the resources' `guest_write_epoch`, so the epoch advances when the wave
/// joins instead of the stores being dropped.
struct ParallelWriteRange {
    base: u64,
    end: u64,
    prefix_end: u64,
    handle: GraphicsHandle,
    heap: Option<u32>,
    mapped: bool,
    stores: std::sync::atomic::AtomicU64,
}

pub(crate) struct ParallelWriteTable {
    ranges: Vec<ParallelWriteRange>,
    touched: Vec<std::sync::atomic::AtomicU64>,
    dirty: std::sync::atomic::AtomicBool,
}

/// Count one store from a parallel wave slice against the shared table.
/// The overlap walk mirrors [`note_cpu_store`]'s exclusive-scope path: the
/// prefix maxima reject gaps between disjoint spans, and only ranges the
/// store actually overlaps are advanced.
fn note_parallel_cpu_store(memory: &GuestMemory, address: u64, len: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(table) = &memory.parallel_writes else {
        return;
    };
    let ranges = &table.ranges;
    let Some(last) = ranges.last() else {
        return;
    };
    if address >= last.prefix_end {
        return;
    }
    let Some(end) = address.checked_add(len) else {
        return;
    };
    if end <= ranges[0].base {
        return;
    }
    let stop = ranges.partition_point(|range| range.base < end);
    for (index, range) in ranges[..stop].iter().enumerate().rev() {
        if range.prefix_end <= address {
            break;
        }
        if address < range.end && range.stores.fetch_add(1, Relaxed) == 0 {
            table.touched[index / 64].fetch_or(1 << (index % 64), Relaxed);
            table.dirty.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Publish an exclusive slice's range snapshot for parallel slices to count
/// into, replacing the previous table. The caller holds the graphics lock and
/// has already folded the old counters, so no count is lost.
fn parallel_write_table(ranges: &[CpuWriteRange]) -> Arc<ParallelWriteTable> {
    Arc::new(ParallelWriteTable {
        touched: (0..ranges.len().div_ceil(64))
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect(),
        dirty: std::sync::atomic::AtomicBool::new(false),
        ranges: ranges
            .iter()
            .map(|range| ParallelWriteRange {
                base: range.base,
                end: range.end,
                prefix_end: range.prefix_end,
                handle: range.handle,
                heap: range.heap,
                mapped: range.mapped,
                stores: std::sync::atomic::AtomicU64::new(0),
            })
            .collect(),
    })
}

/// Publish `stores` counted by parallel slices against one table entry. The
/// checks mirror [`PublishCpuWrites`]: heap identity is `(id, base, span)`,
/// bound ranges re-check the bound address, mapped ranges re-prove the
/// whole-resource mapping, and the shadow length must still match.
fn publish_parallel_range(graphics: &mut GraphicsContext, range: &ParallelWriteRange, stores: u64) {
    if let Some(heap_id) = range.heap {
        if let Some(heap) = graphics.descriptor_heaps.get_mut(&heap_id)
            && heap.cpu_base == Some(range.base)
            && heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT)
                == range.end - range.base
        {
            heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(stores);
        }
        return;
    }
    let publishes = if range.mapped {
        graphics.proven_mapped_guest_backing(range.handle) == Some(range.base)
    } else {
        graphics
            .resources
            .get(&range.handle)
            .is_some_and(|resource| resource.guest_backing_addr == Some(range.base))
    };
    if publishes
        && let Some(resource) = graphics.resources.get_mut(&range.handle)
        && resource.shadow_len == range.end - range.base
    {
        resource.guest_write_epoch = resource.guest_write_epoch.saturating_add(stores);
    }
}

#[inline]
pub(crate) fn note_cpu_store(memory: &GuestMemory, address: u64, len: usize) {
    if len == 0 {
        return;
    }
    // Parallel wave slices run without the exclusive counted-store scope
    // (they share one `&GuestMemory` view), so their stores count into the
    // shared table instead and are folded into epochs at the wave join.
    if CPU_WRITES.with_borrow(Option::is_none) {
        note_parallel_cpu_store(memory, address, len as u64);
        return;
    }
    CPU_WRITES.with_borrow_mut(|slot| {
        let Some(scope) = slot else { return };
        if scope.memory != std::ptr::from_ref(memory) as usize {
            return;
        }
        let ranges = &mut scope.ranges;
        let Some(last) = ranges.last() else { return };
        if address >= last.prefix_end {
            return;
        }
        let Some(end) = address.checked_add(len as u64) else {
            return;
        };
        if end <= ranges[0].base {
            return;
        }
        // Prefix maxima also reject gaps between disjoint spans. Overlapping
        // views can begin before the immediate predecessor of this write.
        let stop = ranges.partition_point(|r| r.base < end);
        if stop == 0 || ranges[stop - 1].prefix_end <= address {
            return;
        }
        for (index, r) in Arc::make_mut(ranges)[..stop].iter_mut().enumerate().rev() {
            if r.prefix_end <= address {
                break;
            }
            if address < r.end {
                if r.stores == 0 {
                    touch_write_range(&mut scope.touched, index);
                }
                r.stores = r.stores.saturating_add(1);
                scope.dirty = true;
            }
        }
    });
}

struct PublishCpuWrites<'a> {
    graphics: &'a Mutex<GraphicsContext>,
    previous: Option<CpuWriteScope>,
}

impl Drop for PublishCpuWrites<'_> {
    fn drop(&mut self) {
        let Some(scope) = CPU_WRITES.replace(self.previous.take()) else {
            return;
        };
        if !scope.dirty {
            return;
        }
        let mut graphics = self.graphics.lock().unwrap_or_else(|e| e.into_inner());
        for range in scope.touched.into_iter().flat_map(|run| &scope.ranges[run]) {
            if range.stores == 0 {
                continue;
            }
            if let Some(heap_id) = range.heap {
                // Heap identity is (id, base, span): a destroyed heap's id
                // is never recycled, and the base/span recheck keeps a
                // heap recreated at a different guest base from inheriting
                // stores counted against its predecessor's range.
                if let Some(heap) = graphics.descriptor_heaps.get_mut(&heap_id)
                    && heap.cpu_base == Some(range.base)
                    && heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT)
                        == range.end - range.base
                {
                    heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(range.stores);
                }
                continue;
            }
            // Bound ranges re-check the bound address; mapped ranges
            // re-prove the whole-resource mapping at publish, so a
            // resource that became render-produced (and therefore no
            // longer live-reads) during the slice does not publish.
            let publishes = if range.mapped {
                graphics.proven_mapped_guest_backing(range.handle) == Some(range.base)
            } else {
                graphics
                    .resources
                    .get(&range.handle)
                    .is_some_and(|r| r.guest_backing_addr == Some(range.base))
            };
            if publishes
                && let Some(r) = graphics.resources.get_mut(&range.handle)
                && r.shadow_len == range.end - range.base
            {
                r.guest_write_epoch = r.guest_write_epoch.saturating_add(range.stores);
            }
        }
    }
}

/// Cache key identifying one guest-backed sampled texture level's
/// current contents generation; see
/// [`GraphicsContext::sampled_texture_freshness_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SampledTextureFreshnessKey {
    pub handle: GraphicsHandle,
    pub level: u32,
    pub guest_write_epoch: u64,
    pub guest_backing_addr: u64,
}

impl GraphicsContext {
    /// Count successful writes to guest virtual spans bound at entry. Run on
    /// the same thread as the stores, outside the graphics lock. Changes are
    /// published on return (including unwind) only for still-live bindings.
    /// Bindings created during the closure participate from the next scope.
    /// Invalidate the cached guest-write range table (see
    /// `range_table_version`). Called at every site that can add,
    /// remove, or re-base a tracked span.
    pub(crate) fn bump_range_table_version(&mut self) {
        self.range_table_version = self.range_table_version.wrapping_add(1);
    }

    /// Current range-table version (diagnostics/tests).
    #[allow(dead_code)] // reporting/test API
    pub(crate) fn range_table_version(&self) -> u64 {
        self.range_table_version
    }

    /// Drain the counters parallel wave slices accumulated (see
    /// [`ParallelWriteTable`]) into their resources' `guest_write_epoch`.
    /// This is the wave-join fold: it takes only `&mut self`, so the
    /// scheduler's join can call it once the wave is quiescent, and every
    /// exclusive slice entry also folds any remainder. The publication
    /// checks are the same ones [`PublishCpuWrites`] applies, so a resource
    /// re-based or destroyed since the table was published is not bumped.
    pub(crate) fn fold_parallel_cpu_stores(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(table) = self.parallel_writes.as_ref() else {
            return;
        };
        if !table.dirty.swap(false, std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let table = Arc::clone(table);
        for (word, touched) in table.touched.iter().enumerate() {
            let mut bits = touched.swap(0, Relaxed);
            while bits != 0 {
                let range = &table.ranges[word * 64 + bits.trailing_zeros() as usize];
                bits &= bits - 1;
                let stores = range.stores.swap(0, Relaxed);
                if stores != 0 {
                    publish_parallel_range(self, range, stores);
                }
            }
        }
    }

    pub fn with_guest_write_epochs<T>(
        graphics: &Mutex<Self>,
        memory: &mut GuestMemory,
        run: impl FnOnce(&mut GuestMemory) -> T,
    ) -> T {
        // A nested scope must not replace the outer scope's shared table.
        let nested = CPU_WRITES.with_borrow(Option::is_some);
        // The sorted table is rebuilt only when its version (or the
        // resource/heap counts) changed since the cached build;
        // otherwise the slice shares the zero-count snapshot until
        // the first overlapping store needs a private copy. The rebuild —
        // snapshot, proven-mapping resolution per resource, heap
        // scan and sort — ran under the graphics lock on every
        // 1024-instruction scheduler slice.
        let ranges: Arc<Vec<CpuWriteRange>> = {
            let mut graphics = graphics.lock().unwrap_or_else(|e| e.into_inner());
            // Content changes the sampled-read check observed since the last
            // slice become epochs here, at the one &mut graphics point on the
            // guest execution path (the read path holds &self).
            let observed = graphics.take_observed_guest_writes();
            // Stores counted by parallel wave slices since the last fold join
            // here: the atomics are drained into the resources' epochs before
            // the table below is (re)published.
            graphics.fold_parallel_cpu_stores();
            for (handle, observed_epoch) in observed {
                if let Some(resource) = graphics.resources.get_mut(&handle) {
                    resource.guest_write_epoch = resource.guest_write_epoch.max(observed_epoch);
                }
            }
            let key = (
                graphics.range_table_version,
                graphics.resources.len(),
                graphics.descriptor_heaps.len(),
            );
            let key_matches = graphics.range_table_cache.as_ref().is_some_and(
                |(version, resources, heaps, _)| (*version, *resources, *heaps) == key,
            );
            let ranges = if key_matches {
                graphics
                    .range_table_cache
                    .as_ref()
                    .expect("key matched")
                    .3
                    .clone()
            } else {
                // Snapshot (handle, bound backing, shadow length) first so
                // the proven-mapping lookup (a `&self` call) does not run
                // under an iterator borrow of the resource map.
                let snapshot: Vec<_> = graphics
                    .resources
                    .iter()
                    .map(|(&handle, r)| (handle, r.guest_backing_addr, r.shadow_len))
                    .collect();
                let mut ranges: Vec<CpuWriteRange> = snapshot
                    .into_iter()
                    .filter_map(|(handle, bound, len)| {
                        // Effective backing: bound address, or a proven
                        // whole-resource mapping. The mapping clause is
                        // what covers CPU-written planes (Bink writeback
                        // stores) whose proof is a GPU-address mapping
                        // rather than an explicit bind.
                        let (base, mapped) = match bound {
                            Some(base) => (base, false),
                            None => (graphics.effective_guest_backing_addr(handle)?, true),
                        };
                        let end = base.checked_add(len)?;
                        (base < end).then_some(CpuWriteRange {
                            base,
                            end,
                            prefix_end: 0,
                            handle,
                            heap: None,
                            mapped,
                            stores: 0,
                        })
                    })
                    .collect();
                // Descriptor heaps addressed at an explicit guest CPU base are
                // guest-writable spans too (console guests write descriptor
                // records directly into heap memory), so their ranges join the
                // same store-count scope and publish into the heap's own epoch.
                // Synthetic pooled ranges are not covered here: the graphics
                // layer cannot know they are mapped (the service maps them), and
                // the draw-time re-mirror in submit_sync re-reads them live when
                // they are, which is the freshness signal that path consumes.
                ranges.extend(graphics.descriptor_heaps.values().filter_map(|heap| {
                    let base = heap.cpu_base?;
                    let span = heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
                    let end = base.checked_add(span)?;
                    (base < end).then_some(CpuWriteRange {
                        base,
                        end,
                        prefix_end: 0,
                        handle: GraphicsHandle::NULL,
                        heap: Some(heap.handle.id),
                        mapped: false,
                        stores: 0,
                    })
                }));
                ranges.sort_unstable_by_key(|r| r.base);
                let mut max_end = 0;
                for range in &mut ranges {
                    max_end = max_end.max(range.end);
                    range.prefix_end = max_end;
                }
                let ranges = Arc::new(ranges);
                graphics.range_table_cache = Some((key.0, key.1, key.2, ranges.clone()));
                ranges
            };
            if !nested {
                if !key_matches || graphics.parallel_writes.is_none() {
                    graphics.parallel_writes = Some(parallel_write_table(&ranges));
                }
                memory.parallel_writes.clone_from(&graphics.parallel_writes);
            }
            ranges
        };
        let scope = CpuWriteScope {
            memory: std::ptr::from_ref(memory) as usize,
            ranges,
            dirty: false,
            touched: Vec::new(),
        };
        let _publish = PublishCpuWrites {
            graphics,
            previous: CPU_WRITES.replace(Some(scope)),
        };
        run(memory)
    }

    /// Bump all overlapping live guest-backed resources immediately for
    /// explicit graphics and DirectStorage publications. Overlap is
    /// tested against each resource's effective backing (bound
    /// address, or proven whole-resource mapping), so a Bink-style
    /// plane writeback span bumps mapped planes too, not only bound
    /// ones.
    pub fn note_guest_write(&mut self, address: u64, len: u64) -> Vec<GraphicsHandle> {
        // Resolve proven mappings before the mutable resource loop.
        let mut mapped: Vec<(GraphicsHandle, u64)> = self
            .resources
            .iter()
            .filter(|(_, r)| r.guest_backing_addr.is_none())
            .filter_map(|(&handle, _)| {
                self.proven_mapped_guest_backing(handle)
                    .map(|b| (handle, b))
            })
            .collect();
        mapped.sort_unstable_by_key(|&(handle, _)| handle.to_u64());
        let mut bumped = Vec::new();
        for (&handle, resource) in &mut self.resources {
            let effective = resource.guest_backing_addr.or_else(|| {
                mapped
                    .binary_search_by_key(&handle.to_u64(), |&(h, _)| h.to_u64())
                    .ok()
                    .map(|index| mapped[index].1)
            });
            if let Some(base) = effective
                && resource.note_write_to_backing(base, address, len)
            {
                bumped.push(handle);
            }
        }
        // Descriptor heaps at an explicit guest CPU base: a write
        // overlapping `[cpu_base, cpu_base + slots * 32)` advances the
        // heap epoch even though heaps are not resources. The returned
        // list stays resource-only (its callers key resource caches on
        // it); heap consumers read `descriptor_heap_guest_epoch`.
        if len != 0
            && let Some(write_end) = address.checked_add(len)
        {
            for heap in self.descriptor_heaps.values_mut() {
                let Some(base) = heap.cpu_base else { continue };
                let span = heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
                let Some(span_end) = base.checked_add(span) else {
                    continue;
                };
                if address < span_end && base < write_end {
                    heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(1);
                }
            }
        }
        bumped
    }

    /// Current guest-write epoch of a live resource, for sampled-texture
    /// cache keying; `None` for an unknown or stale handle.
    pub fn guest_write_epoch(&self, handle: GraphicsHandle) -> Option<u64> {
        self.resources.get(&handle).map(|r| r.guest_write_epoch)
    }

    /// Identity of this context in the process-global sampled-hash
    /// registry. The `last_presentation` Arc address, not the context's
    /// own address: a context can move (into a `Mutex`, between frames)
    /// while its registry entries stay keyed, and a later context at the
    /// same stack or heap address must not inherit them.
    fn sampled_registry_context(&self) -> usize {
        Arc::as_ptr(&self.last_presentation) as usize
    }

    /// Compute epoch floors before folding the parallel stores for this wave.
    /// A sampled change can observe the same store. The join must cover both
    /// counts without adding a second epoch for that observation.
    fn take_observed_guest_writes(&mut self) -> Vec<(GraphicsHandle, u64)> {
        use std::sync::atomic::Ordering::Relaxed;
        if OBSERVED_WRITES_PENDING.load(Relaxed) == 0 {
            return Vec::new();
        }
        let context = self.sampled_registry_context();
        let mut publications: Vec<(GraphicsHandle, u64)> = Vec::new();
        let published = {
            let mut registry = TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let keys: Vec<SampledHashKey> = registry
                .states
                .range((context, 0, 0)..=(context, u64::MAX, u32::MAX))
                .map(|(&key, _)| key)
                .collect();
            let mut published = 0u64;
            for key in keys {
                let Some(state) = registry.states.get_mut(&key) else {
                    continue;
                };
                let pending = state.observed_writes.saturating_sub(state.published_writes);
                if pending == 0 {
                    continue;
                }
                state.published_writes = state.observed_writes;
                published = published.saturating_add(pending);
                publications.push((GraphicsHandle::from_u64(key.1), pending));
            }
            published
        };
        let mut floors = std::collections::HashMap::new();
        for (handle, pending) in publications {
            if let Some(resource) = self.resources.get(&handle) {
                let floor = floors.entry(handle).or_insert(resource.guest_write_epoch);
                *floor = floor.saturating_add(pending);
            }
        }
        OBSERVED_WRITES_PENDING
            .try_update(Relaxed, Relaxed, |pending| {
                Some(pending.saturating_sub(published))
            })
            .ok();
        floors.into_iter().collect()
    }

    /// Freshness key for one level of a CPU-written (guest-backed) sampled
    /// texture: `(handle, level, guest_write_epoch, effective_backing)`. A guest-wave
    /// rewrite of the plane (Bink writeback stores counted by
    /// `with_guest_write_epochs`, or an explicit `note_guest_write`
    /// span) bumps the epoch, so a cache entry keyed on this value is
    /// invalidated and the next sampled read re-uploads instead of
    /// serving the previous frame's texture. Content changes observed at
    /// sampled reads but missed by both write channels are folded in
    /// from the side registry once the first-write rotation is enabled
    /// (see `TEX_HASH_REGISTRY`), so a plane the Bink decoder rewrites in
    /// place still advances the key. `None` when the resource is unknown
    /// or has no effective backing (bound or proven mapped); unbacked
    /// resources keep content-hash keying.
    pub fn sampled_texture_freshness_key(
        &self,
        handle: GraphicsHandle,
        level: u32,
    ) -> Option<SampledTextureFreshnessKey> {
        let resource = self.resources.get(&handle)?;
        let observed = if tex_hash_first_write_enabled() {
            TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .states
                .get(&(self.sampled_registry_context(), handle.to_u64(), level))
                .map_or(0, |state| state.observed_writes)
        } else {
            0
        };
        Some(SampledTextureFreshnessKey {
            handle,
            level,
            guest_write_epoch: resource.guest_write_epoch.saturating_add(observed),
            guest_backing_addr: self.effective_guest_backing_addr(handle)?,
        })
    }

    /// Current guest-write epoch of a live descriptor heap: advances when
    /// guest writes overlap the heap's explicit guest-backed span, and
    /// when the draw-time re-mirror (submit_sync) observes changed guest
    /// records. `None` for an unknown or stale handle.
    pub fn descriptor_heap_guest_epoch(&self, heap: GraphicsHandle) -> Option<u64> {
        self.descriptor_heaps
            .get(&heap.id)
            .filter(|found| found.handle == heap)
            .map(|found| found.guest_write_epoch)
    }
}

#[test]
fn guest_write_epoch_cpu_stores_publish_once_per_overlap() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    for base in [0x10000, 0x11000] {
        memory
            .map_region(base, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    let mut other = memory.clone();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let mut texture = |base| {
        g.create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, Some(base))
            .unwrap()
    };
    let a = texture(0x10ff8);
    let b = texture(0x11000);
    let c = texture(0x11ff8);
    let graphics = Mutex::new(g);
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        other.write_u32(0x11000, 99).unwrap();
        m.guest_write_u32(0x10ff8, 1).unwrap();
        m.write_u32(0x11008, 2).unwrap();
        m.guest_write_bytes(0x10ffe, &[3; 4]).unwrap();
        m.write_u32_bypass(0x11000, 4).unwrap();
        m.wave51_fill_bytes(0x11000, 4, 5).unwrap();
        m.write_bytes(0x11000, &[]).unwrap();
        m.write_u8(0x11010, 6).unwrap();
        m.write_u8(0x10ff7, 7).unwrap();
        assert!(m.guest_write_bytes(0x11fff, &[8; 2]).is_err());
        assert_eq!(m.read_u8(0x11fff).unwrap(), 0);
        assert_eq!(m.read_u32(0x11000).unwrap(), 0x05050505);
    });
    let g = graphics.lock().unwrap();
    assert_eq!(g.guest_write_epoch(a), Some(4));
    assert_eq!(g.guest_write_epoch(b), Some(4));
    assert_eq!(g.guest_write_epoch(c), Some(0));
}

#[test]
fn parallel_write_epochs_are_isolated_between_guest_address_spaces() {
    let make = || {
        let mut memory = GuestMemory::new();
        memory.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE).unwrap();
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let plane = g.create_committed_texture2d(
            device, 2, 2, 28, ResourceStates::COMMON, Some(0x11000),
        ).unwrap();
        let graphics = Mutex::new(g);
        GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
        (graphics, memory, plane)
    };
    let (first, mut a, plane_a) = make();
    let (second, mut b, plane_b) = make();
    a.write_bytes(0x11000, &[1; 4]).unwrap();
    GraphicsContext::with_guest_write_epochs(&second, &mut b, |_| {});
    GraphicsContext::with_guest_write_epochs(&first, &mut a, |_| {});
    assert_eq!(second.lock().unwrap().guest_write_epoch(plane_b), Some(0));
    assert_eq!(first.lock().unwrap().guest_write_epoch(plane_a), Some(1));
}

#[test]
fn parallel_dirty_words_publish_aliases_and_rearm() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory.map_region(0x11000, 4096, MemoryPermissions::READ_WRITE).unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let planes: Vec<_> = (0..66)
        .map(|i| {
            let base = if i < 63 { 0x11000 } else { 0x11100 };
            g.create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, Some(base))
                .unwrap()
        })
        .collect();
    let graphics = Mutex::new(g);
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
    for epoch in 1..=2 {
        memory.write_bytes(0x11100, &[1]).unwrap();
        let mut g = graphics.lock().unwrap();
        g.fold_parallel_cpu_stores();
        g.fold_parallel_cpu_stores();
        for (i, &plane) in planes.iter().enumerate() {
            assert_eq!(g.guest_write_epoch(plane), Some(if i < 63 { 0 } else { epoch }));
        }
    }
}

#[test]
fn parallel_wave_cpu_stores_advance_epoch_at_join() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x11000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let plane = g
        .create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, Some(0x11000))
        .unwrap();
    let graphics = Mutex::new(g);
    // An exclusive slice publishes the shared counted-store table...
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
    // ...then two guest threads of one parallel wave store into the same
    // guest-backed sampled texture with no thread-local scope installed.
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let mut slice = memory.clone();
            scope.spawn(move || {
                slice.write_bytes(0x11000, &[0x5A; 16]).unwrap();
            });
        }
    });
    // Wave join: fold the per-range counters into the resource epoch.
    graphics.lock().unwrap().fold_parallel_cpu_stores();
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane), Some(2));
}

#[test]
fn mapped_plane_epoch_bumps_on_cpu_stores_and_writeback_spans() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x11000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    // CPU-written plane shape: no explicit guest bind, proof is a
    // whole-resource GPU-address mapping only.
    let plane = g
        .create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, None)
        .unwrap();
    let unbacked = g
        .create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, None)
        .unwrap();
    g.reserve_gpu_address(device, 0x11000, 16).unwrap();
    g.map_gpu_address(device, 0x11000, 16, plane, 0).unwrap();
    assert_eq!(g.effective_guest_backing_addr(plane), Some(0x11000));
    let key_before = g.sampled_texture_freshness_key(plane, 0).unwrap();
    assert_eq!(key_before.guest_write_epoch, 0);
    assert_eq!(g.sampled_texture_freshness_key(unbacked, 0), None);
    let graphics = Mutex::new(g);
    // Guest CPU stores (the Bink writeback shape) inside a scheduler
    // slice bump the mapped plane's epoch on publish.
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x11000, &[0x5A; 16]).unwrap();
        // Outside the 16-byte plane span: mapped, but must not bump.
        m.write_bytes(0x11010, &[1]).unwrap();
    });
    {
        let g = graphics.lock().unwrap();
        assert_eq!(g.guest_write_epoch(plane), Some(1));
        assert_ne!(g.sampled_texture_freshness_key(plane, 0), Some(key_before));
        assert_eq!(
            g.sampled_texture_freshness_key(plane, 0)
                .unwrap()
                .guest_write_epoch,
            1
        );
    }
    // An explicit 1-byte writeback span at the plane buffer (the
    // `apply_bink_writeback_spans` shape) bumps the mapped plane too;
    // a disjoint span does not.
    let mut g = graphics.lock().unwrap();
    assert_eq!(g.note_guest_write(0x11000, 1), vec![plane]);
    assert_eq!(g.guest_write_epoch(plane), Some(2));
    assert!(g.note_guest_write(0x13000, 4).is_empty());
    assert_eq!(g.guest_write_epoch(plane), Some(2));
    assert_eq!(g.guest_write_epoch(unbacked), Some(0));
}

#[test]
fn descriptor_heap_guest_epoch_covers_plain_stores() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x20000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    // Four slots at the explicit guest base: span [0x20000, 0x20080).
    let heap = g
        .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20000))
        .unwrap();
    let graphics = Mutex::new(g);
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.guest_write_u32(0x20000, 7).unwrap();
        m.guest_write_bytes(0x20020, &[1; 4]).unwrap();
        // Outside the heap span: mapped, but must not bump the epoch.
        m.guest_write_u32(0x20100, 9).unwrap();
    });
    {
        let g = graphics.lock().unwrap();
        assert_eq!(g.descriptor_heap_guest_epoch(heap), Some(2));
    }
    // The explicit note_guest_write path covers heaps too.
    let mut g = graphics.lock().unwrap();
    g.note_guest_write(0x20004, 4);
    g.note_guest_write(0x30000, 4);
    assert_eq!(g.descriptor_heap_guest_epoch(heap), Some(3));
    assert_eq!(g.descriptor_heap_guest_epoch(GraphicsHandle::NULL), None);
}

#[test]
fn cbv_create_seeds_console_guest_record_for_pooled_heap() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let resource = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 4096,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x10000),
        )
        .unwrap();
    // Pooled synthetic heap (no explicit guest cpu_base), slot 1.
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let dest = start.offset(1).unwrap();
    g.create_constant_buffer_view(
        resource,
        &ConstantBufferViewDesc {
            offset_bytes: 256,
            size_bytes: 256,
        },
        dest,
    )
    .unwrap();
    // Expected record derived from the parser layout in submit_sync.rs,
    // written out literally here: addr 0x10000+256, stride 16, 256/16
    // records, dword3 0x0002_403C, rest zero.
    let mut expected = [0u8; 32];
    expected[0..4].copy_from_slice(&0x10100u32.to_le_bytes());
    expected[4..8].copy_from_slice(&(16u32 << 16).to_le_bytes());
    expected[8..12].copy_from_slice(&16u32.to_le_bytes());
    expected[12..16].copy_from_slice(&0x0002_403Cu32.to_le_bytes());
    assert_eq!(g.descriptor_guest_record(dest), Some((dest.0, expected)));
    let found = g.descriptor_heap(heap).unwrap();
    assert_eq!(found.mirror_records.get(&1), Some(&expected));
    assert_eq!(
        g.descriptor_mirror_index
            .get(&expected)
            .map(Vec::as_slice),
        Some([(heap.id, 1usize)].as_slice())
    );
    // Non-CBV descriptors and unencodable CBV shapes fabricate nothing.
    let null_record = Descriptor::NullCbv.console_cbv_record(Some(0x10000));
    assert_eq!(null_record, None);
    let odd = Descriptor::Cbv {
        resource,
        offset: 0,
        size: 260,
    }
    .console_cbv_record(Some(0x10000));
    assert_eq!(odd, None);
    let unbacked = Descriptor::Cbv {
        resource,
        offset: 0,
        size: 256,
    }
    .console_cbv_record(None);
    assert_eq!(unbacked, None);
}

#[test]
fn srv_create_seeds_console_record_round_tripping_through_parser() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    // 4x2 RGBA8 (DXGI 28) texture backed at a 256-aligned guest base.
    let resource = g
        .create_committed_texture2d(device, 4, 2, 28, ResourceStates::COMMON, Some(0x11000))
        .unwrap();
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let dest = start.offset(1).unwrap();
    g.create_shader_resource_view(
        resource,
        &ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        },
        dest,
    )
    .unwrap();
    let (_, record) = g.descriptor_guest_record(dest).unwrap();
    // Expected packed T# built in the test from the parser's stated
    // bit positions (submit_sync.rs phoenix_guest_record_srv):
    // addr>>8 at bits 39:0, format 56 at 60:52, width-1=3 at 77:62,
    // height-1=1 at 93:78, bit 95, 0xFAC at 107:96, type 9 at 127:124.
    let mut packed: u128 = 0;
    packed |= u128::from(0x11000u64 >> 8);
    packed |= 56u128 << 52;
    packed |= 3u128 << 62;
    packed |= 1u128 << 78;
    packed |= 1u128 << 95;
    packed |= 0xFACu128 << 96;
    packed |= 9u128 << 124;
    let mut expected = [0u8; 32];
    expected[0..16].copy_from_slice(&packed.to_le_bytes());
    assert_eq!(record, expected);
    // Round trip: the in-tree parser must read the encoding back as
    // exactly this SRV (same resource by backing identity, level 0).
    let parsed = g.phoenix_guest_record_srv(&record, heap.id);
    assert!(matches!(
        parsed,
        Some(Descriptor::Srv {
            resource: r,
            format: TextureFormat::Rgba8Unorm,
            level: 0,
        }) if r == resource
    ));
    // Seeding via write_descriptor recorded the association.
    let found = g.descriptor_heap(heap).unwrap();
    assert_eq!(found.mirror_records.get(&1), Some(&expected));
    // Refusals: misaligned address, zero/oversize extents fabricate nil.
    assert_eq!(encode_console_srv_record(0x11001, 4, 2), None);
    assert_eq!(encode_console_srv_record(0x11000, 0, 2), None);
    assert_eq!(encode_console_srv_record(0x11000, 65537, 2), None);
    assert_eq!(encode_console_srv_record(0, 4, 2), None);
}

#[test]
fn shared_exponent_placed_srv_requires_matching_format_and_mip() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
    let mut clear = [0; 20];
    clear[..4].copy_from_slice(&67u32.to_le_bytes());
    let placed = g.create_phoenix_v16_msaa(device, PhoenixV16MsaaDesc {
        base: 0x185f4e0000, bytes: 0x7f0000, width: 1920, height: 1080,
        samples: 1, mip_levels: 1, depth: false, clear,
    }).unwrap();
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let mut view = ShaderResourceViewDesc {
        format: 67, view_dimension: SrvDimension::Texture2D,
        most_detailed_mip: 0, mip_levels: 1,
    };
    g.create_shader_resource_view(placed, &view, start).unwrap();
    view.format = 26;
    assert!(g.create_shader_resource_view(placed, &view, start).is_err());
    view.format = 67;
    view.mip_levels = 2;
    assert!(g.create_shader_resource_view(placed, &view, start).is_err());
}

#[cfg(test)]
#[test]
fn placed_texture_srv_record_round_trips_and_literal_bytes_parse() {
    // wr114 slot100: placed (phoenix_v16_msaa, not `resources`) DXGI28
    // 3840x2160 at guest base 0x1c5d9a0000, single-sample, level 0.
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&28u32.to_le_bytes());
    let placed = g
        .create_phoenix_v16_msaa(
            device,
            PhoenixV16MsaaDesc {
                base: 0x1c5d9a0000,
                bytes: 33_226_752,
                width: 3840,
                height: 2160,
                samples: 1,
                mip_levels: 1,
                depth: false,
                clear,
            },
        )
        .unwrap();
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    g.create_shader_resource_view(
        placed,
        &ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        },
        start,
    )
    .unwrap();
    // Hand-packed expectation from the stated T# bit positions (not
    // encoder-generated): addr>>8, format 56, width-1, height-1,
    // bit 95, channel select 0xFAC, type 9.
    let hand_pack = |format_code: u128| {
        let mut packed: u128 = 0;
        packed |= u128::from(0x1c5d9a0000u64 >> 8);
        packed |= format_code << 52;
        packed |= 3839u128 << 62;
        packed |= 2159u128 << 78;
        packed |= 1u128 << 95;
        packed |= 0xFACu128 << 96;
        packed |= 9u128 << 124;
        let mut rec = [0u8; 32];
        rec[0..16].copy_from_slice(&packed.to_le_bytes());
        rec
    };
    let expected = hand_pack(56);
    let (_, record) = g.descriptor_guest_record(start).unwrap();
    assert_eq!(record, expected);
    // The hand-packed literal bytes parse back by placed identity.
    assert!(matches!(
        g.phoenix_guest_record_srv(&expected, heap.id),
        Some(Descriptor::Srv {
            resource: r,
            format: TextureFormat::Rgba8Unorm,
            level: 0,
        }) if r == placed
    ));
    // Unknown format code (57: no Table-45 code in-tree) refuses.
    assert!(g.phoenix_guest_record_srv(&hand_pack(57), heap.id).is_none());
    // A placed entry whose placement format is not DXGI28 refuses at
    // the encoder (its SRV format is Rgba16Float, outside the gate).
    let mut clear41 = [0u8; 20];
    clear41[..4].copy_from_slice(&41u32.to_le_bytes());
    let placed41 = g
        .create_phoenix_v16_msaa(
            device,
            PhoenixV16MsaaDesc {
                base: 0x1c5d9a0000 + 33_226_752,
                bytes: 33_226_752,
                width: 3840,
                height: 2160,
                samples: 1,
                mip_levels: 1,
                depth: false,
                clear: clear41,
            },
        )
        .unwrap();
    let dest41 = start.offset(1).unwrap();
    g.create_shader_resource_view(
        placed41,
        &ShaderResourceViewDesc {
            format: 41,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        },
        dest41,
    )
    .unwrap();
    assert_eq!(g.descriptor_guest_record(dest41), None);
}

#[test]
fn buffer_srv_create_seeds_private_record_with_literal_bytes() {
    // Hand-specified expected bytes for the wr107 Slot70 shape:
    // res600-backed raw view, addr 0x1d1d36de20, offset 0x5de20,
    // 32 elements of 4 bytes. Written out literally (not derived
    // from any decoder): d0 addr lo, d1 addr hi | stride 4<<16,
    // d2 offset, d3 private tag (code 0), d4 count, d5 raw flag.
    let expected: [u8; 32] = [
        0x20, 0xde, 0x36, 0x1d, // dword0 addr lo
        0x1d, 0x00, 0x04, 0x00, // dword1 addr hi=0x1d, stride 4
        0x20, 0xde, 0x05, 0x00, // dword2 offset 0x5de20
        0x31, 0x45, 0x42, 0x58, // dword3 tag 0x58424531 (code 0)
        0x80, 0x00, 0x00, 0x00, // dword4 raw byte extent 128
        0x01, 0x00, 0x00, 0x00, // dword5 flags: raw
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // dwords 6-7
    ];
    assert_eq!(
        encode_xenora_buffer_srv_record(0x1d1d36de20, 0x5de20, BUFFER_SRV_FORMAT_RAW, 4, 32, true),
        Some(expected)
    );
    // R16_UINT code 1: tag adds 1<<16 -> dword3 0x58434531 and
    // dword4 carries the element count unchanged.
    let r16 = encode_xenora_buffer_srv_record(
        0x1d1d310000,
        0x1000,
        BUFFER_SRV_FORMAT_R16_UINT,
        2,
        7,
        false,
    )
    .unwrap();
    assert_eq!(&r16[12..16], &0x5843_4531u32.to_le_bytes());
    assert_eq!(&r16[4..8], &(0x1d_u32 | (2 << 16)).to_le_bytes());
    assert_eq!(&r16[16..20], &7u32.to_le_bytes());
    // Refusals fabricate nothing.
    assert_eq!(
        encode_xenora_buffer_srv_record(0, 0, BUFFER_SRV_FORMAT_RAW, 4, 32, true),
        None
    );
    assert_eq!(
        encode_xenora_buffer_srv_record(1 << 48, 0, BUFFER_SRV_FORMAT_RAW, 4, 32, true),
        None
    );
    assert_eq!(
        encode_xenora_buffer_srv_record(0x10000, 0, 99, 4, 32, true),
        None
    );
    assert_eq!(
        encode_xenora_buffer_srv_record(0x10000, 0, BUFFER_SRV_FORMAT_RAW, 4, 0, true),
        None
    );

    // End to end through creation: seeding associates the slot.
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let resource = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 0x100000,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x1d1d310000),
        )
        .unwrap();
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let dest = start.offset(1).unwrap();
    g.create_raw_buffer_shader_resource_view(resource, 0x5de20, 32, dest)
        .unwrap();
    // addr here is the resource backing 0x1d1d310000 (not the wr107
    // view va), offset 0x5de20, count 32, raw: rebuild expected.
    let mut expected2 = expected;
    // 0x1d1d310000 lo32 = 0x1d310000
    expected2[0..4].copy_from_slice(&0x1d31_0000u32.to_le_bytes());
    assert_eq!(g.descriptor_guest_record(dest), Some((dest.0, expected2)));
    let found = g.descriptor_heap(heap).unwrap();
    assert_eq!(found.mirror_records.get(&1), Some(&expected2));
}

#[test]
fn range_table_cache_reuses_when_unchanged_and_rebuilds_on_create_and_destroy() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    for base in [0x11000u64, 0x12000] {
        memory
            .map_region(base, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let plane = g
        .create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, Some(0x11000))
        .unwrap();
    let graphics = Mutex::new(g);
    let cache_snapshot = |graphics: &Mutex<GraphicsContext>| {
        let g = graphics.lock().unwrap();
        (
            g.range_table_version(),
            g.range_table_cache
                .as_ref()
                .map(|(_, _, _, ranges)| ranges.clone()),
        )
    };
    // First slice builds the cache.
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x11000, &[1; 4]).unwrap();
    });
    let (version1, cache1) = cache_snapshot(&graphics);
    assert!(cache1.as_ref().is_some_and(|ranges| !ranges.is_empty()));
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane), Some(1));
    // Second slice with no version-changing mutation reuses the table:
    // same version, same cached ranges, and stores still publish.
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x11000, &[2; 4]).unwrap();
    });
    let (version2, cache2) = cache_snapshot(&graphics);
    assert_eq!(version2, version1);
    assert_eq!(cache2, cache1);
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane), Some(2));
    // Creating a second bound plane bumps the version; the next slice
    // rebuilds and counts stores to the new plane (a stale cache
    // would miss it entirely).
    let plane2 = {
        let mut g = graphics.lock().unwrap();
        let created = g
            .create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, Some(0x12000))
            .unwrap();
        assert!(g.range_table_version() > version2);
        created
    };
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x12000, &[3; 4]).unwrap();
    });
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane2), Some(1));
    // Destroying it bumps again and drops its range from the rebuild.
    {
        let mut g = graphics.lock().unwrap();
        let before = g.range_table_version();
        g.destroy_resource(plane2).unwrap();
        assert!(g.range_table_version() > before);
    }
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x12000, &[4; 4]).unwrap();
    });
    let (_, cache3) = cache_snapshot(&graphics);
    assert!(
        cache3
            .as_ref()
            .is_some_and(|ranges| ranges.iter().all(|r| r.handle != plane2))
    );
}

#[test]
fn range_table_rebuilds_on_proven_mapping_changes() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x11000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    // Unbound plane: only a whole-resource GPU-address mapping proves
    // its backing, so the range table tracks map/unmap transitions.
    let plane = g
        .create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, None)
        .unwrap();
    g.reserve_gpu_address(device, 0x11000, 16).unwrap();
    g.map_gpu_address(device, 0x11000, 16, plane, 0).unwrap();
    let graphics = Mutex::new(g);
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x11000, &[1; 4]).unwrap();
    });
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane), Some(1));
    // Unmap bumps the version: the rebuild drops the mapped range, so
    // further stores no longer publish (a stale cache would bump).
    {
        let mut g = graphics.lock().unwrap();
        let before = g.range_table_version();
        g.unmap_gpu_address(device, 0x11000).unwrap();
        assert!(g.range_table_version() > before);
    }
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x11000, &[2; 4]).unwrap();
    });
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane), Some(1));
    // Remapping re-adds the range on the next rebuild.
    {
        let mut g = graphics.lock().unwrap();
        g.map_gpu_address(device, 0x11000, 16, plane, 0).unwrap();
    }
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x11000, &[3; 4]).unwrap();
    });
    assert_eq!(graphics.lock().unwrap().guest_write_epoch(plane), Some(2));
}

#[test]
fn range_table_rebuilds_on_heap_create_and_destroy() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x20000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let graphics = Mutex::new(g);
    // Build an (empty) cache first, then create the heap: the create
    // bump must make the next slice see the heap range.
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
    let heap = {
        let mut g = graphics.lock().unwrap();
        let before = g.range_table_version();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20000))
            .unwrap();
        assert!(g.range_table_version() > before);
        heap
    };
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x20000, &[1; 4]).unwrap();
    });
    assert_eq!(
        graphics.lock().unwrap().descriptor_heap_guest_epoch(heap),
        Some(1)
    );
    // Destroy bumps again; the rebuilt table no longer carries the heap.
    {
        let mut g = graphics.lock().unwrap();
        let before = g.range_table_version();
        g.destroy_descriptor_heap(heap).unwrap();
        assert!(g.range_table_version() > before);
    }
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
        m.write_bytes(0x20000, &[2; 4]).unwrap();
    });
    let g = graphics.lock().unwrap();
    assert!(
        g.range_table_cache
            .as_ref()
            .is_some_and(|(_, _, _, ranges)| ranges.iter().all(|r| r.heap.is_none()))
    );
}

#[test]
fn note_guest_write_cpu_misses_do_not_publish() {
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    for base in [0x10100, 0x10e00] {
        g.create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, Some(base))
            .unwrap();
    }
    let graphics = Mutex::new(g);
    GraphicsContext::with_guest_write_epochs(&graphics, &mut m, |m| {
        // The lock is deliberately held while stores miss below, between
        // and above the two bindings. No store may take it recursively.
        let _held = graphics.lock().unwrap();
        for addr in [0x100fc, 0x10110, 0x10800, 0x10dfc, 0x10e10] {
            m.guest_write_u32(addr, 42).unwrap();
        }
        CPU_WRITES.with_borrow(|slot| {
            let scope = slot.as_ref().unwrap();
            assert!(!scope.dirty);
            assert!(Arc::ptr_eq(&scope.ranges, &_held.range_table_cache.as_ref().unwrap().3));
        });
    });
    CPU_WRITES.with_borrow(|slot| assert!(slot.is_none()));
}

#[test]
fn resting_rotation_backs_off_and_wakes_on_new_plane_or_change() {
    let mut registry = TexHashRegistry {
        states: BTreeMap::new(),
        budget_frame: u64::MAX,
        budget_spent: 0,
        first_write: BTreeMap::new(),
        uav_watch: UavWatch::new(),
    };
    let key = (7, 1, 0);
    let mut budget = FirstWriteProbeBudget::new();
    budget.limit = Some(2);
    registry.first_write.insert(7, budget);
    registry.record(key, 0, 16, (1, 2), 0, false, false, false);
    registry.record(key, 1, 16, (3, 4), 0, false, false, false);
    let frame = 1 + TEX_HASH_HOT_FRAMES;
    for delta in [0, 1, 8] {
        assert!(!registry.wants_first_write_probe(key, frame + delta, |_| true));
    }
    assert_eq!(registry.first_write[&7].next_scan, frame + 24);
    assert!(registry.wants_check(key, frame + 9, 0));
    registry.record(key, frame + 9, 16, (5, 6), 0, false, false, false);
    assert!(registry.wants_first_write_probe(key, frame + 10, |_| true));
    let later = frame + 10 + TEX_HASH_HOT_FRAMES;
    assert!(!registry.wants_first_write_probe(key, later, |_| true));
    let new = (7, 2, 0);
    registry.record(new, later, 16, (0, 0), 0, true, false, false);
    assert!(registry.wants_first_write_probe(new, later + 1, |_| true));
}

#[test]
fn first_write_budget_rotates_and_resumes() {
    let mut budget = FirstWriteProbeBudget::new();
    budget.limit = Some(2);
    let mut states = BTreeMap::new();
    for id in 1..=3u64 {
        states.insert((7usize, id, 0), SampledHashCheckState::new(0, 0));
    }
    budget.begin(0, 7, &states, |_| true);
    assert_eq!(budget.admitted, vec![(7, 1, 0), (7, 2, 0)]);
    assert!(budget.wants((7, 1, 0), &states));
    assert!(!budget.wants((7, 3, 0), &states));
    for id in 1..=2u64 {
        states.get_mut(&(7, id, 0)).unwrap().last_probe_frame = 0;
    }
    // The next frame resumes after the last admitted key and wraps.
    budget.begin(1, 7, &states, |_| true);
    assert_eq!(budget.admitted, vec![(7, 3, 0), (7, 1, 0)]);
    budget.begin(2, 7, &states, |_| true);
    assert_eq!(budget.admitted, vec![(7, 2, 0), (7, 3, 0)]);
    // An ineligible key is skipped, not admitted.
    budget.begin(3, 7, &states, |handle| handle != 2);
    assert_eq!(budget.admitted, vec![(7, 1, 0), (7, 3, 0)]);
    // A zero limit admits nothing.
    budget.limit = Some(0);
    budget.begin(4, 7, &states, |_| true);
    assert!(budget.admitted.is_empty());
}

#[test]
fn hot_window_follows_observed_writes() {
    let mut state = SampledHashCheckState::new(0, 0);
    // Never written: hot however long it lives.
    assert!(state.hot(0));
    assert!(state.hot(TEX_HASH_HOT_FRAMES * 10));
    state.written = true;
    state.last_write_frame = 100;
    assert!(state.hot(100 + TEX_HASH_HOT_FRAMES - 1));
    assert!(!state.hot(100 + TEX_HASH_HOT_FRAMES));
    // A UAV-named texture is never hot.
    state.uav_seen = true;
    assert!(!state.hot(100));
}

#[test]
fn first_write_tracking_counts_blank_sight_and_changes() {
    let mut registry = TexHashRegistry {
        states: BTreeMap::new(),
        budget_frame: u64::MAX,
        budget_spent: 0,
        first_write: BTreeMap::new(),
        uav_watch: UavWatch::new(),
    };
    let key = (11usize, 0x1_0000_0001u64, 0);
    let blank = (1u64, 2u64);
    let first = (3u64, 4u64);
    let second = (5u64, 6u64);
    let recorded = registry.record(key, 0, 16, blank, 0, true, true, false);
    assert!(recorded.first_sight && recorded.blank && !recorded.first_write);
    {
        let state = &registry.states[&key];
        assert_eq!(state.first_hash, Some(blank));
        assert!(state.first_blank && !state.written);
        assert_eq!(state.probes, 1);
        assert_eq!(state.last_probe_frame, 0);
    }
    let recorded = registry.record(key, 1, 16, first, 0, false, true, false);
    assert!(recorded.first_write);
    assert_eq!(recorded.observed_writes, 1);
    {
        let state = &registry.states[&key];
        assert!(state.written);
        assert_eq!(state.first_write_frame, Some(1));
        assert_eq!(state.last_write_frame, 1);
        assert_eq!(state.probes, 2);
    }
    // Unchanged bytes are not a write; a second change is not a first one.
    assert!(matches!(
        registry
            .record(key, 2, 16, first, 0, false, true, false)
            .outcome,
        TexHashOutcome::Match
    ));
    let recorded = registry.record(key, 3, 16, second, 0, false, true, false);
    assert!(!recorded.first_write);
    assert_eq!(recorded.observed_writes, 2);
    // A UAV-named texture leaves the hot rotation.
    registry.record(key, 4, 16, second, 0, false, true, true);
    assert!(!registry.states[&key].hot(4));
}

#[test]
fn uav_watch_rescans_are_bounded_per_frame() {
    let mut registry = TexHashRegistry {
        states: BTreeMap::new(),
        budget_frame: u64::MAX,
        budget_spent: 0,
        first_write: BTreeMap::new(),
        uav_watch: UavWatch::new(),
    };
    let scans = std::cell::Cell::new(0u64);
    let ask = |registry: &mut TexHashRegistry, generation: u64, frame: u64| {
        registry
            .uav_resources(9, generation, frame, || {
                scans.set(scans.get() + 1);
                vec![scans.get()]
            })
            .to_vec()
    };
    assert_eq!(ask(&mut registry, 1, 0), vec![1]);
    // The same generation is served from the cache.
    assert_eq!(ask(&mut registry, 1, 0), vec![1]);
    assert_eq!(scans.get(), 1);
    // A changed generation rescans within the frame, up to the cap...
    assert_eq!(ask(&mut registry, 2, 0), vec![2]);
    assert_eq!(ask(&mut registry, 3, 0), vec![3]);
    assert_eq!(ask(&mut registry, 4, 0), vec![4]);
    assert_eq!(scans.get(), 4);
    // ...past it the index is at most one frame stale...
    assert_eq!(ask(&mut registry, 5, 0), vec![4]);
    assert_eq!(scans.get(), 4);
    // ...and the next frame resumes scanning.
    assert_eq!(ask(&mut registry, 5, 1), vec![5]);
}

#[test]
fn descriptor_direct_cache_handles_collisions_compaction_and_replacement() {
    let count = MAX_COM_DESCRIPTORS_PER_HEAP;
    let mut slots = DescriptorSlots::new(count).unwrap();
    let other = (1..4096).find(|&i| descriptor_bucket(i) == 0).unwrap();
    let view = Descriptor::NullSrv {
        dimension: SrvDimension::Texture2D,
        format: 28,
    };
    slots.set(0, Some(Descriptor::NullCbv)).unwrap();
    slots.set(other, Some(view)).unwrap();
    for _ in 0..2 {
        assert!(matches!(slots.get(0), Some(Descriptor::NullCbv)));
        assert!(matches!(slots.get(other), Some(Descriptor::NullSrv { .. })));
    }
    slots.set(0, None).unwrap();
    assert!(slots.get(0).is_none());
    assert!(matches!(slots.get(other), Some(Descriptor::NullSrv { .. })));
    slots.set(other, Some(Descriptor::NullCbv)).unwrap();
    assert!(matches!(slots.get(other), Some(Descriptor::NullCbv)));
    slots.set(other, None).unwrap();
    assert!(slots.get(other).is_none());
    slots.set(other, Some(view)).unwrap();
    assert!(matches!(slots.get(other), Some(Descriptor::NullSrv { .. })));
    drop(slots);
    assert!(DescriptorSlots::new(count).unwrap().get(other).is_none());
}

#[test]
fn descriptor_slot_generation_advances_on_writes() {
    let mut slots = DescriptorSlots::new(4).unwrap();
    let before = descriptor_slot_generation();
    slots.set(0, Some(Descriptor::NullCbv)).unwrap();
    assert!(descriptor_slot_generation() > before);
}

#[test]
fn observed_sampled_writes_publish_into_epoch_at_slice_entry() {
    use crate::memory::MemoryPermissions;
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let plane = g
        .create_committed_texture2d(device, 2, 2, 61, ResourceStates::COMMON, None)
        .unwrap();
    g.reserve_gpu_address(device, 0x80000, 4).unwrap();
    g.map_gpu_address(device, 0x80000, 4, plane, 0).unwrap();
    let graphics = Mutex::new(g);
    let read = |memory: &GuestMemory| {
        graphics
            .lock()
            .unwrap()
            .read_sampled_texture_level(plane, memory, TextureFormat::R8Unorm, 0)
            .unwrap()
            .3
    };
    let observed = |graphics: &Mutex<GraphicsContext>| {
        let g = graphics.lock().unwrap();
        let context = g.sampled_registry_context();
        TEX_HASH_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .states
            .get(&(context, plane.to_u64(), 0))
            .map_or(0, |state| state.observed_writes)
    };
    let epoch = |graphics: &Mutex<GraphicsContext>| {
        graphics.lock().unwrap().guest_write_epoch(plane).unwrap()
    };

    // First sample: a blank plane, first sight.
    assert_eq!(read(&memory), vec![0; 4]);
    assert_eq!(observed(&graphics), 0);
    assert_eq!(epoch(&graphics), 0);

    // The guest decodes a frame into the plane with no counted store.
    memory.write_bytes(0x80000, &[1, 2, 3, 4]).unwrap();
    assert_eq!(read(&memory), vec![1, 2, 3, 4]);
    assert_eq!(observed(&graphics), 1);
    // Observed but not yet published: the epoch moves at the next slice.
    assert_eq!(epoch(&graphics), 0);
    assert_eq!(
        graphics
            .lock()
            .unwrap()
            .sampled_texture_freshness_key(plane, 0)
            .unwrap()
            .guest_write_epoch,
        1
    );

    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
    assert_eq!(epoch(&graphics), 1);
    // Publishing is once per observed write.
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
    assert_eq!(epoch(&graphics), 1);

    memory.write_bytes(0x80000, &[5, 6, 7, 8]).unwrap();
    assert_eq!(read(&memory), vec![5, 6, 7, 8]);
    assert_eq!(observed(&graphics), 2);
    GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |_| {});
    assert_eq!(epoch(&graphics), 2);
}

/// Index size of an index buffer view, as `D3D12_INDEX_BUFFER_VIEW::Format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexFormat {
    R16Uint,
    R32Uint,
}

impl IndexFormat {
    /// The format for a DXGI format code: `R16_UINT` (57) or `R32_UINT` (42).
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            57 => Some(Self::R16Uint),
            42 => Some(Self::R32Uint),
            _ => None,
        }
    }

    /// Bytes per index.
    pub const fn size(self) -> usize {
        match self {
            Self::R16Uint => 2,
            Self::R32Uint => 4,
        }
    }
}

/// Descriptors the public graphics API and the execution-side root-table
/// planner admit. COM root tables describing title-scale ranges are
/// validated against `MAX_COM_DESCRIPTORS_PER_HEAP` instead; binding
/// such a table still fails closed against the actually bound heap.
pub const MAX_DESCRIPTORS_PER_HEAP: u32 = 64;
/// Bound COM heap storage independently of the smaller public limit. This
/// is the uncapped host view-heap size (2^21) the larp title binds against;
/// empty slots above [`DENSE_DESCRIPTOR_SLOT_LIMIT`] are sparse, so
/// admitting a title-sized heap costs no dense per-slot allocation.
pub(crate) const MAX_COM_DESCRIPTORS_PER_HEAP: u32 = 2_097_152;
/// Descriptor slots in the shader heap a title was observed requesting
/// (Phoenix CXXXI / the first-light handoff): within the COM ceiling and
/// stored sparsely here. Larp's portable 1,000,000-view host layout ends
/// the title's slots at 606,782 (1,000,000 less 2 and its 131,072 single
/// plus 262,144 staged reserves); the 2^21 uncapped layout ends them at
/// 1,702,934, which covers this request.
pub const OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS: u32 = 1_245_184;
/// Largest monotonic graphics handle id. Descriptor-heap creation already
/// refuses ids at 2^31 (their synthetic handle bases would reach the GPU
/// descriptor space), so the pool ceiling is 2^31 - 1: the checked
/// successor in [`GraphicsHandle::checked_successor_id`] fails closed
/// there instead of wrapping.
pub const MAX_GRAPHICS_HANDLE_ID: u32 = (1 << 31) - 1;
/// Heaps with more than this many descriptors store only filled slots.
pub(crate) const DENSE_DESCRIPTOR_SLOT_LIMIT: u32 = 4096;

const _: () = assert!(OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS <= MAX_COM_DESCRIPTORS_PER_HEAP);
const _: () = assert!(MAX_DESCRIPTORS_PER_HEAP < MAX_COM_DESCRIPTORS_PER_HEAP);
/// Largest width and height of a texture that a shader resource view reads.
pub const MAX_TEXTURE_DIMENSION: u32 = 64;
pub const MAX_STANDARD_TILED_DIMENSION: u32 = 256;
/// Largest width and height of a *linear* texture the loader will bind. A
/// linear surface has no tile grid, so the standard-tile bound does not
/// apply; this is the D3D12 Texture2D limit and the value the guest's own
/// 1920-wide splash surface fits inside.
pub const MAX_LINEAR_TEXTURE_DIMENSION: u32 = 16384;
/// Most mip levels a committed 2D texture may have.
pub const MAX_TEXTURE_MIP_LEVELS: u32 = 8;
/// `GetDescriptorHandleIncrementSize` for both supported heap types. Guests
/// must query it rather than assume a value, as on D3D12. The 16-byte RDNA2
/// sampler encoding (an S# is four dwords) is the hardware descriptor
/// payload, not this heap stride: the runtime reports 32 for both heap types
/// and decodes every recorded handle with that reported stride.
pub const DESCRIPTOR_HANDLE_INCREMENT: u32 = 32;
/// `D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND`.
pub const DESCRIPTOR_RANGE_OFFSET_APPEND: u32 = 0xffff_ffff;
/// DXGI format code of `R8G8B8A8_UNORM`.
pub const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;
/// DXGI format code of `R32_UINT`.
pub const DXGI_FORMAT_R32_UINT: u32 = 42;
/// DXGI format code of `BC1_UNORM`.
pub const DXGI_FORMAT_BC1_UNORM: u32 = 71;
/// DXGI format code of `BC3_UNORM`.
pub const DXGI_FORMAT_BC3_UNORM: u32 = 77;
/// DXGI format code of `BC4_UNORM` (single red channel, 8 bytes per 4x4
/// block). Codes follow the DXGI_FORMAT enumeration between BC3 (77) and
/// BC5 (83): BC4_TYPELESS is 79, BC4_UNORM 80, BC4_SNORM 81.
pub const DXGI_FORMAT_BC4_UNORM: u32 = 80;
/// DXGI format code of `BC4_SNORM`.
pub const DXGI_FORMAT_BC4_SNORM: u32 = 81;
/// DXGI format code of `BC5_UNORM` (red+green, 16 bytes per 4x4 block):
/// BC5_TYPELESS is 82, BC5_UNORM 83, BC5_SNORM 84.
pub const DXGI_FORMAT_BC5_UNORM: u32 = 83;
/// DXGI format code of `BC5_SNORM`.
pub const DXGI_FORMAT_BC5_SNORM: u32 = 84;
/// DXGI format code of `BC7_UNORM`.
pub const DXGI_FORMAT_BC7_UNORM: u32 = 98;
/// `D3D12_FILTER_MIN_MAG_MIP_POINT`.
pub const D3D12_FILTER_MIN_MAG_MIP_POINT: u32 = 0;
/// `D3D12_TEXTURE_ADDRESS_MODE_WRAP`: coordinates repeat with the period of
/// the texture, so a texel index outside the texture wraps around to the
/// opposite edge.
pub const D3D12_TEXTURE_ADDRESS_MODE_WRAP: u32 = 1;
/// `D3D12_TEXTURE_ADDRESS_MODE_MIRROR`: coordinates mirror around the texture
/// edges, with the period of twice the texture size.
pub const D3D12_TEXTURE_ADDRESS_MODE_MIRROR: u32 = 2;
/// `D3D12_TEXTURE_ADDRESS_MODE_CLAMP`.
pub const D3D12_TEXTURE_ADDRESS_MODE_CLAMP: u32 = 3;
/// `D3D12_TEXTURE_ADDRESS_MODE_BORDER`: a texel index outside the texture
/// reads the sampler's border colour instead of a texel. The colour matters
/// only when an axis uses this mode.
pub const D3D12_TEXTURE_ADDRESS_MODE_BORDER: u32 = 4;
/// `D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE`: coordinates are mirrored once
/// about zero and then clamped, so a coordinate below zero reads the texel
/// its absolute value selects and coordinates past the far edge clamp to the
/// last texel.
pub const D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE: u32 = 5;

/// The public `D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED`:
/// shaders in a pipeline created with this signature may index the
/// `CBV_SRV_UAV` descriptor heap directly.
pub(crate) const D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: u32 = 0x400;
/// The public `D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT`.
/// PHOENIX_GRAPHICS_BATCH_V4: observed in IA-only and IA+sampler signatures.
/// Admission preserves the flag; it does not implement direct heap indexing.
pub(crate) const D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT: u32 = 0x1;
/// The public `D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED`:
/// shaders in a pipeline created with this signature may index the sampler
/// descriptor heap directly.
pub(crate) const D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED: u32 = 0x800;

/// The root signature flag bits COM creation admits.
///
/// Both are the documented desktop SM 6.6 direct heap-indexing flags from
/// the Windows SDK `d3d12.h`; the locally observed signature carries
/// `0xc00`, which enables both. Admitting the flags only covers root
/// signature object creation: executable direct heap indexing from translated
/// shaders is a separate, currently unsupported, execution capability and
/// must never be reported as working because these flags validate. The
/// remaining public flag bits are admitted only after a runtime observation
/// or documented need appears, so an unobserved signature is never silently
/// accepted.
pub(crate) const ADMITTED_ROOT_SIGNATURE_FLAGS: u32 =
    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;

/// Largest image the software reference draws for a textured draw.
pub const MAX_SOFTWARE_TEXTURED_PIXELS: usize = 4096;

/// Largest magnitude a scaled texture coordinate may reach before the
/// software reference converts it to an integer texel index. It is the
/// largest `f64` below `i64::MAX`, so the conversion stays inside `i64`
/// instead of saturating or overflowing.
const MAX_SAFE_TEXTURE_COORD: f64 = 9_223_372_036_854_775_000.0;
/// The read-only `D3D12_RESOURCE_STATES`: vertex and constant buffer, index
/// buffer, depth read, both shader resources, indirect argument and copy source.
const READ_STATES: u32 = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x200 | 0x800;

/// Bit that separates GPU descriptor handles from CPU ones.
const GPU_DESCRIPTOR_SPACE: u64 = 1 << 63;

/// Slot capacity of the shared shader-visible descriptor pool: every
/// pooled heap owns one contiguous range of this single slot space, so a
/// GPU handle is `GPU_DESCRIPTOR_SPACE | (range_base + slot) * increment`
/// and bind-side resolution goes through the shared index rather than a
/// heap ID embedded in the handle. 2^21 slots is also the largest single
/// COM heap, so one maximal heap exactly fills the pool. Heaps that find
/// no room (pool exhausted, or their pooled CPU-synthetic range would
/// collide with an explicitly addressed guest range) keep their own
/// `id << 32` space instead; see `DescriptorHeap::range_base`.
pub(crate) const SHARED_DESCRIPTOR_POOL_SLOTS: u32 = 1 << 21;

/// `D3D12_DESCRIPTOR_HEAP_TYPE`; only the two shader-visible types exist here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorHeapType {
    CbvSrvUav,
    Sampler,
}

impl DescriptorHeapType {
    /// The heap type for a `D3D12_DESCRIPTOR_HEAP_TYPE` value: `CBV_SRV_UAV`
    /// (0) or `SAMPLER` (1). `RTV` (2) and `DSV` (3) are not supported.
    pub const fn from_d3d12(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::CbvSrvUav),
            1 => Some(Self::Sampler),
            _ => None,
        }
    }
}

/// `D3D12_CPU_DESCRIPTOR_HANDLE`: the destination of descriptor creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuDescriptorHandle(pub u64);

/// `D3D12_GPU_DESCRIPTOR_HANDLE`: the base of a bound descriptor table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuDescriptorHandle(pub u64);

/// `handle + index × increment`, or `None` when the sum leaves the heap's
/// 32-bit offset field and would carry into its heap ID.
const fn offset_handle(handle: u64, index: u32) -> Option<u64> {
    let offset = (handle as u32 as u64) + index as u64 * DESCRIPTOR_HANDLE_INCREMENT as u64;
    if offset > u32::MAX as u64 {
        None
    } else {
        Some(handle & !(u32::MAX as u64) | offset)
    }
}

impl CpuDescriptorHandle {
    /// The handle `index` increments past this one, if it stays in its heap's range.
    pub const fn offset(self, index: u32) -> Option<Self> {
        match offset_handle(self.0, index) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

impl GpuDescriptorHandle {
    /// The handle `index` increments past this one, if it stays in its heap's range.
    pub const fn offset(self, index: u32) -> Option<Self> {
        match offset_handle(self.0, index) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

/// Texel format of a texture a shader resource view reads. Rows are linear
/// and tightly packed: four bytes per texel, or eight bytes per 4×4 block
/// (BC1), or sixteen bytes per 4×4 block (BC3/BC7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureFormat {
    Rgba8Unorm,
    R8Unorm,
    /// DXGI A8_UNORM (65), 1 byte per texel. A shader samples it as
    /// `(0, 0, 0, a)`, so the byte is alpha, not colour. Metal has no A8
    /// pixel format: the native placement stores the byte in `R8Unorm` and
    /// the sampled upload expands it to RGBA8 (see
    /// [`decode_a8_rgba8`](crate::graphics::decode_a8_rgba8)).
    A8Unorm,
    /// DXGI R8_UINT (62), 1 byte per texel (integer, not normalized).
    R8Uint,
    R32Uint,
    Bc1Unorm,
    /// DXGI BC3_UNORM (77), 16 bytes per 4x4 block.
    Bc3Unorm,
    /// DXGI BC7_UNORM (98), 16 bytes per 4x4 block.
    Bc7Unorm,
    /// DXGI R16G16B16A16_FLOAT (10), 8 bytes per texel (four half floats).
    Rgba16Float,
    /// DXGI R16G16_FLOAT (34), 4 bytes per texel (two half floats).
    Rg16Float,
    /// DXGI R16G16_UNORM (35), 4 bytes per texel (two unorm16).
    Rg16Unorm,
    /// DXGI R32G32_FLOAT (16), 8 bytes per texel (two float32).
    Rg32Float,
    /// DXGI R32_FLOAT (41), 4 bytes per texel (one float32).
    R32Float,
    /// DXGI R32G32B32A32_FLOAT (2), 16 bytes per texel.
    Rgba32Float,
    /// DXGI R32G32B32A32_UINT (3), 16 bytes per texel.
    Rgba32Uint,
    /// DXGI R32G32B32A32_SINT (4), 16 bytes per texel.
    Rgba32Sint,
    /// DXGI R16G16B16A16_UNORM (11), 8 bytes per texel.
    Rgba16Unorm,
    /// DXGI R16G16B16A16_UINT (12), 8 bytes per texel.
    Rgba16Uint,
    /// DXGI R16G16B16A16_SNORM (13), 8 bytes per texel.
    Rgba16Snorm,
    /// DXGI R16G16B16A16_SINT (14), 8 bytes per texel.
    Rgba16Sint,
    /// DXGI R32G32_UINT (17), 8 bytes per texel.
    Rg32Uint,
    /// DXGI R32G32_SINT (18), 8 bytes per texel.
    Rg32Sint,
    /// DXGI R10G10B10A2_UNORM (24), 4 bytes per texel.
    Rgb10A2Unorm,
    /// DXGI R10G10B10A2_UINT (25), 4 bytes per texel.
    Rgb10A2Uint,
    /// DXGI R8G8B8A8_UNORM_SRGB (29), 4 bytes per texel.
    Rgba8UnormSrgb,
    /// DXGI R8G8B8A8_UINT (30), 4 bytes per texel.
    Rgba8Uint,
    /// DXGI R8G8B8A8_SNORM (31), 4 bytes per texel.
    Rgba8Snorm,
    /// DXGI R8G8B8A8_SINT (32), 4 bytes per texel.
    Rgba8Sint,
    /// DXGI R16G16_UINT (36), 4 bytes per texel.
    Rg16Uint,
    /// DXGI R16G16_SNORM (37), 4 bytes per texel.
    Rg16Snorm,
    /// DXGI R16G16_SINT (38), 4 bytes per texel.
    Rg16Sint,
    /// DXGI R32_SINT (43), 4 bytes per texel.
    R32Sint,
    /// DXGI R8G8_UNORM (49), 2 bytes per texel.
    Rg8Unorm,
    /// DXGI R8G8_UINT (50), 2 bytes per texel.
    Rg8Uint,
    /// DXGI R8G8_SNORM (51), 2 bytes per texel.
    Rg8Snorm,
    /// DXGI R8G8_SINT (52), 2 bytes per texel.
    Rg8Sint,
    /// DXGI R16_FLOAT (54), 2 bytes per texel.
    R16Float,
    /// DXGI R16_UNORM (56), 2 bytes per texel.
    R16Unorm,
    /// DXGI R16_UINT (57), 2 bytes per texel.
    R16Uint,
    /// DXGI R16_SNORM (58), 2 bytes per texel.
    R16Snorm,
    /// DXGI R16_SINT (59), 2 bytes per texel.
    R16Sint,
    /// DXGI R8_SNORM (63), 1 bytes per texel.
    R8Snorm,
    /// DXGI R8_SINT (64), 1 bytes per texel.
    R8Sint,
    /// DXGI R11G11B10_FLOAT (26), 4 bytes per texel (packed 11/11/10
    /// floats). Distinct from R9G9B9E5_SHAREDEXP (67), which has no
    /// TextureFormat variant: it is only admitted as a null descriptor.
    R11G11B10Float,
    /// DXGI R32_FLOAT_X8X24_TYPELESS (21), 8 bytes per texel: the typeless
    /// SRV companion of D32_FLOAT_S8X24_UINT (19) depth resources.
    R32FloatX8X24Typeless,
    /// DXGI X32_TYPELESS_G8X24_UINT (22), the stencil plane of an
    /// R32G8X24_TYPELESS (19) / D32_FLOAT_S8X24_UINT (20) resource: an
    /// 8-byte texel whose stencil byte is at offset 4 (the low byte of the
    /// second dword). View-only: this format cannot be a standalone
    /// texture's own format (see
    /// [`TextureFormat::refuse_as_standalone_texture_format`]). Its
    /// 24-bit-depth sibling DXGI X24_TYPELESS_G8_UINT (47, 4-byte texel,
    /// stencil in the top byte) is not mapped by
    /// [`TextureFormat::from_dxgi`]; see
    /// [`TextureFormat::stencil_plane_layout`]. Shader loads read
    /// component 1 (green) as the stencil value, with the other
    /// components `(0, stencil, 0, 1)`; see the CPU expansion in
    /// `graphics/decode_helpers.rs` and the Metal X32_Stencil8 view in
    /// `xenora-metal`'s `resources.rs`.
    X32TypelessG8X24Uint,
}

impl TextureFormat {
    /// The format for a DXGI format code, `R8G8B8A8_UNORM` (28),
    /// `R32_UINT` (42) or `BC1_UNORM` (71).
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            DXGI_FORMAT_R8G8B8A8_UNORM => Some(Self::Rgba8Unorm),
            61 => Some(Self::R8Unorm),
            65 => Some(Self::A8Unorm),
            62 => Some(Self::R8Uint),
            DXGI_FORMAT_R32_UINT => Some(Self::R32Uint),
            DXGI_FORMAT_BC1_UNORM => Some(Self::Bc1Unorm),
            DXGI_FORMAT_BC3_UNORM => Some(Self::Bc3Unorm),
            DXGI_FORMAT_BC7_UNORM => Some(Self::Bc7Unorm),
            10 => Some(Self::Rgba16Float),
            34 => Some(Self::Rg16Float),
            35 => Some(Self::Rg16Unorm),
            16 => Some(Self::Rg32Float),
            41 => Some(Self::R32Float),
            2 => Some(Self::Rgba32Float),
            3 => Some(Self::Rgba32Uint),
            4 => Some(Self::Rgba32Sint),
            11 => Some(Self::Rgba16Unorm),
            12 => Some(Self::Rgba16Uint),
            13 => Some(Self::Rgba16Snorm),
            14 => Some(Self::Rgba16Sint),
            17 => Some(Self::Rg32Uint),
            18 => Some(Self::Rg32Sint),
            24 => Some(Self::Rgb10A2Unorm),
            25 => Some(Self::Rgb10A2Uint),
            29 => Some(Self::Rgba8UnormSrgb),
            30 => Some(Self::Rgba8Uint),
            31 => Some(Self::Rgba8Snorm),
            32 => Some(Self::Rgba8Sint),
            36 => Some(Self::Rg16Uint),
            37 => Some(Self::Rg16Snorm),
            38 => Some(Self::Rg16Sint),
            43 => Some(Self::R32Sint),
            49 => Some(Self::Rg8Unorm),
            50 => Some(Self::Rg8Uint),
            51 => Some(Self::Rg8Snorm),
            52 => Some(Self::Rg8Sint),
            54 => Some(Self::R16Float),
            56 => Some(Self::R16Unorm),
            57 => Some(Self::R16Uint),
            58 => Some(Self::R16Snorm),
            59 => Some(Self::R16Sint),
            63 => Some(Self::R8Snorm),
            64 => Some(Self::R8Sint),
            26 => Some(Self::R11G11B10Float),
            21 => Some(Self::R32FloatX8X24Typeless),
            22 => Some(Self::X32TypelessG8X24Uint),
            _ => None,
        }
    }

    /// Bytes of one level of `width` × `height` texels.
    pub const fn level_size(self, width: u32, height: u32) -> usize {
        match self {
            Self::Rgba8Unorm
            | Self::R32Uint
            | Self::R11G11B10Float
            | Self::Rg16Float
            | Self::Rg16Unorm
            | Self::R32Float
            | Self::Rgb10A2Unorm
            | Self::Rgb10A2Uint
            | Self::Rgba8UnormSrgb
            | Self::Rgba8Uint
            | Self::Rgba8Snorm
            | Self::Rgba8Sint
            | Self::Rg16Uint
            | Self::Rg16Snorm
            | Self::Rg16Sint
            | Self::R32Sint => width as usize * height as usize * 4,
            Self::Rgba16Float
            | Self::Rg32Float
            | Self::Rgba16Unorm
            | Self::Rgba16Uint
            | Self::Rgba16Snorm
            | Self::Rgba16Sint
            | Self::Rg32Uint
            | Self::Rg32Sint
            | Self::R32FloatX8X24Typeless
            | Self::X32TypelessG8X24Uint => width as usize * height as usize * 8,
            Self::Rgba32Float | Self::Rgba32Uint | Self::Rgba32Sint => {
                width as usize * height as usize * 16
            }
            Self::Rg8Unorm
            | Self::Rg8Uint
            | Self::Rg8Snorm
            | Self::Rg8Sint
            | Self::R16Float
            | Self::R16Unorm
            | Self::R16Uint
            | Self::R16Snorm
            | Self::R16Sint => width as usize * height as usize * 2,
            Self::R8Unorm | Self::A8Unorm | Self::R8Uint | Self::R8Snorm | Self::R8Sint => {
                width as usize * height as usize
            }
            Self::Bc1Unorm => width.div_ceil(4) as usize * height.div_ceil(4) as usize * 8,
            Self::Bc3Unorm | Self::Bc7Unorm => {
                width.div_ceil(4) as usize * height.div_ceil(4) as usize * 16
            }
        }
    }

    /// Width and height of mip `level` of a `width` × `height` texture.
    /// A level past the 32-bit shift domain saturates to the 1×1 level
    /// instead of overflowing the shift.
    pub const fn level_extent(width: u32, height: u32, level: u32) -> (u32, u32) {
        if level >= u32::BITS {
            return (1, 1);
        }
        let width = width >> level;
        let height = height >> level;
        (
            if width == 0 { 1 } else { width },
            if height == 0 { 1 } else { height },
        )
    }

    /// Offset of mip `level` in a tightly packed chain of a `width` ×
    /// `height` texture, which is also the size of the levels before it.
    /// Levels past the chain end (where every level is 1×1) all share the
    /// chain's total size, so the offset never runs past the allocation.
    pub fn level_offset(self, width: u32, height: u32, level: u32) -> usize {
        let chain = u32::BITS - width.max(height).max(1).leading_zeros();
        (0..level.min(chain))
            .map(|before| {
                let (width, height) = Self::level_extent(width, height, before);
                self.level_size(width, height)
            })
            .sum()
    }

    /// Whether this format is a stencil-plane *view* format:
    /// `X32_TYPELESS_G8X24_UINT` (22) only. A view in this format reads
    /// the stencil component (component 1, green) of a depth-stencil
    /// resource; the underlying resource keeps a typeless or typed
    /// depth-stencil format (19/20 for the 32-bit pair).
    pub const fn is_stencil_plane_view_only(self) -> bool {
        matches!(self, Self::X32TypelessG8X24Uint)
    }

    /// Refuse `X32_TYPELESS_G8X24_UINT` (22) as a standalone texture's
    /// own format, mirroring the reference implementation's
    /// `TextureInfo::desc` refusal (ScarlettMac #67): the format names
    /// only the stencil plane of an `R32G8X24_TYPELESS` (19) /
    /// `D32_FLOAT_S8X24_UINT` (20) resource, so a resource created with
    /// format 22 as its own format has no defined depth component,
    /// allocation size or typed view pairing. Every other format
    /// passes unchanged. Resource-creation callers must invoke this on
    /// the format they are about to store; the committed/placed
    /// creation paths outside this file are the wiring sites.
    pub fn refuse_as_standalone_texture_format(self) -> Result<(), GraphicsError> {
        if self.is_stencil_plane_view_only() {
            return Err(GraphicsError::Unsupported(
                "X32_TYPELESS_G8X24_UINT (22) is a stencil-plane view format only and cannot be a standalone texture format; create an R32G8X24_TYPELESS (19) or D32_FLOAT_S8X24_UINT (20) depth-stencil resource and view its stencil plane",
            ));
        }
        Ok(())
    }

    /// `(stencil byte offset, texel size)` for a stencil-plane SRV
    /// format code: DXGI 22 (`X32_TYPELESS_G8X24_UINT`, 8-byte texel,
    /// stencil at byte 4 — the low byte of the second dword, after the
    /// 32-bit depth component) and DXGI 47 (`X24_TYPELESS_G8_UINT`,
    /// 4-byte texel, stencil in the top byte, mirroring the in-tree
    /// `D24_UNORM_S8_UINT` packing `depth | stencil << 24` in
    /// `xenora-frame`'s `formats.rs`). Other codes return `None`.
    /// DXGI 47 deliberately has no [`TextureFormat::from_dxgi`] mapping
    /// yet: its sampled-read sizing lives outside this file, and
    /// mapping it to the 8-byte DXGI-22 variant would misstate its
    /// texel size everywhere `level_size` is consulted.
    pub const fn stencil_plane_layout(dxgi_format: u32) -> Option<(usize, usize)> {
        match dxgi_format {
            22 => Some((4, 8)),
            47 => Some((3, 4)),
            _ => None,
        }
    }
}

/// `D3D12_SRV_DIMENSION`.
///
/// Value 11 is `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE`; it is
/// not a buffer variant. Xenora recognises it so a raytracing descriptor fails
/// with an explicit unsupported error instead of being reinterpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrvDimension {
    Buffer,
    Texture1D,
    Texture1DArray,
    Texture2D,
    Texture2DArray,
    Texture2DMs,
    Texture2DMsArray,
    Texture3D,
    TextureCube,
    TextureCubeArray,
    RaytracingAccelerationStructure,
}

impl SrvDimension {
    /// Whether the executing 2D float texture pipeline can bind a view of this
    /// dimension. The current shader ABI performs a `Texture2D.Sample`, so only
    /// `TEXTURE2D` is compatible. Descriptor creation accepts the other
    /// documented dimensions; that is a separate capability from shader
    /// execution.
    #[must_use]
    pub const fn supports_texture2d_sample(self) -> bool {
        matches!(self, Self::Texture2D)
    }

    /// Refuse a raytracing-acceleration-structure descriptor before any
    /// BVH decode or builder dispatch is attempted. Lesson mined from
    /// saltignefer/MetalX's intro cutscene (external observation, not a
    /// Xenora measurement): `VICTORY_RT_XBOX_DECODE=0` (no full BVH
    /// decode) ran at 13.5 fps versus 9.3 fps with full decode, even
    /// though the decoded BVH work sat post-opening on the critical path.
    /// Xenora has no RT execution, so the desktop cost to avoid here is
    /// the repeated attempt itself: refuse at the descriptor/handle
    /// boundary, count every refusal, and emit a sampled log line
    /// (first refusal and every 120th, the `submit_sync.rs` cadence)
    /// instead of paying decode/dispatch entry per cutscene frame.
    /// Every other dimension passes unchanged.
    #[allow(dead_code)] // wired by descriptor-creation callers outside this file
    pub(crate) fn refuse_raytracing_acceleration_structure(self) -> Result<(), GraphicsError> {
        if !matches!(self, Self::RaytracingAccelerationStructure) {
            return Ok(());
        }
        let n = BVH_BUILDER_REFUSALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n == 1 || n % 120 == 0 {
            eprintln!(
                "[bvh-builder-refused] count={n} dimension=RAYTRACING_ACCELERATION_STRUCTURE \
                 action=refuse-before-decode-or-dispatch \
                 reason=MetalX post-opening: no-decode 13.5fps vs full-decode 9.3fps"
            );
        }
        Err(GraphicsError::Unsupported(
            "raytracing acceleration structure (BVH builder) descriptor; refused before any BVH decode or builder dispatch",
        ))
    }
}

/// RT acceleration-structure descriptors refused by
/// [`SrvDimension::refuse_raytracing_acceleration_structure`], process-wide.
static BVH_BUILDER_REFUSALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// BVH-builder refusals so far in this process (reporting/test API).
#[allow(dead_code)]
pub(crate) fn bvh_builder_refusal_count() -> u64 {
    BVH_BUILDER_REFUSALS.load(std::sync::atomic::Ordering::Relaxed)
}

#[test]
fn handles_bvh_builder_refusal_is_counted_and_non_rt_passes() {
    let before = bvh_builder_refusal_count();
    // Non-RT dimensions are untouched by the guard.
    for dimension in [
        SrvDimension::Buffer,
        SrvDimension::Texture2D,
        SrvDimension::TextureCube,
    ] {
        assert_eq!(dimension.refuse_raytracing_acceleration_structure(), Ok(()));
    }
    assert_eq!(bvh_builder_refusal_count(), before);
    // The RT dimension is refused by name before decode/dispatch, and
    // every refusal advances the counter (the log line is sampled, the
    // refusal and the count are not).
    let err = SrvDimension::RaytracingAccelerationStructure
        .refuse_raytracing_acceleration_structure()
        .unwrap_err();
    assert!(matches!(err, GraphicsError::Unsupported(_)), "{err}");
    assert!(format!("{err}").contains("BVH builder"), "{err}");
    assert_eq!(bvh_builder_refusal_count(), before + 1);
    assert!(
        SrvDimension::RaytracingAccelerationStructure
            .refuse_raytracing_acceleration_structure()
            .is_err()
    );
    assert_eq!(bvh_builder_refusal_count(), before + 2);
}

/// Whether an SRV format can feed the executing float `Texture2D.Sample`
/// contract. `R32_UINT` and other integer formats are sampled as integers and
/// are not interchangeable with a float sample, even for a null view.
#[must_use]
pub const fn float_sample_compatible_format(format: u32) -> bool {
    matches!(format, 28 | 29 | 40 | 45 | 61 | 71 | 87 | 91)
}

/// `D3D12_SHADER_RESOURCE_VIEW_DESC` for a single-level 2D texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderResourceViewDesc {
    /// DXGI format code; it must equal the resource's format.
    pub format: u32,
    pub view_dimension: SrvDimension,
    pub most_detailed_mip: u32,
    pub mip_levels: u32,
}

/// Bounded constant buffer view description (`D3D12_CONSTANT_BUFFER_VIEW_DESC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstantBufferViewDesc {
    pub offset_bytes: u64,
    pub size_bytes: u32,
}

/// Bounded unordered access view description (`D3D12_UNORDERED_ACCESS_VIEW_DESC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnorderedAccessViewDesc {
    pub element_count: u32,
    pub stride_bytes: u32,
}

/// `D3D12_SAMPLER_DESC` without the fields that point sampling ignores.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerDesc {
    pub filter: u32,
    pub address_u: u32,
    pub address_v: u32,
    pub address_w: u32,
    pub mip_lod_bias: f32,
    pub min_lod: f32,
    pub max_lod: f32,
    /// The border colour an axis with border addressing reads outside the
    /// texture. Only three colours are supported: transparent black, opaque
    /// black and opaque white. D3D12 ignores the colour when no axis uses
    /// border addressing.
    pub border_color: [f32; 4],
    /// Raw SQ_IMG_SAMP word-0 bits 9-11: log2 of the maximum anisotropy
    /// ratio (anisotropy = 1 << min(code, 4); codes 5-7 clamp to 16).
    /// Read only by anisotropic filters; ignored otherwise. The heap
    /// creation path still requires MaxAnisotropy == 1 — this field is
    /// carried for the v46 immediate/static sampler paths.
    pub max_aniso_ratio_log2: u32,
}

impl SamplerDesc {
    /// Point filtering with clamp addressing. Wrap, mirror, border and
    /// mirror-once addressing are supported as well; see
    /// [`SamplerDesc::validate`].
    pub const fn point_clamp() -> Self {
        Self {
            filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            address_u: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            address_v: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            address_w: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            mip_lod_bias: 0.0,
            min_lod: 0.0,
            max_lod: f32::MAX,
            border_color: [0.0; 4],
            max_aniso_ratio_log2: 0,
        }
    }

    fn validate(&self) -> Result<(), GraphicsError> {
        if self.filter != D3D12_FILTER_MIN_MAG_MIP_POINT {
            return Err(GraphicsError::Unsupported(
                "sampler filter other than point",
            ));
        }
        let axes = [self.address_u, self.address_v, self.address_w];
        if axes.iter().any(|&mode| {
            !matches!(
                mode,
                D3D12_TEXTURE_ADDRESS_MODE_WRAP
                    | D3D12_TEXTURE_ADDRESS_MODE_MIRROR
                    | D3D12_TEXTURE_ADDRESS_MODE_CLAMP
                    | D3D12_TEXTURE_ADDRESS_MODE_BORDER
                    | D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE
            )
        }) {
            return Err(GraphicsError::Unsupported(
                "sampler address mode other than wrap, mirror, clamp, border or mirror-once",
            ));
        }
        // The border colour is read only by an axis with border addressing,
        // and Metal can represent only three of them.
        if axes.contains(&D3D12_TEXTURE_ADDRESS_MODE_BORDER)
            && !self.border_color_is_representable()
        {
            return Err(GraphicsError::Unsupported(
                "sampler border colour other than transparent black, opaque black or opaque white",
            ));
        }
        if self.mip_lod_bias != 0.0
            || self.min_lod != 0.0
            || self.max_lod.is_nan()
            || self.max_lod < 0.0
        {
            return Err(GraphicsError::Unsupported("sampler LOD bias or range"));
        }
        Ok(())
    }

    /// Whether the border colour is one of the three colours a native Metal
    /// sampler can hold. A colour with a NaN component is not one of them.
    fn border_color_is_representable(&self) -> bool {
        let colour = self.border_color;
        colour == [0.0, 0.0, 0.0, 0.0]
            || colour == [0.0, 0.0, 0.0, 1.0]
            || colour == [1.0, 1.0, 1.0, 1.0]
    }
}

/// `D3D12_DESCRIPTOR_RANGE_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorRangeType {
    Srv,
    Uav,
    Cbv,
    Sampler,
}

/// `D3D12_DESCRIPTOR_RANGE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorRange {
    pub range_type: DescriptorRangeType,
    pub num_descriptors: u32,
    pub base_shader_register: u32,
    pub register_space: u32,
    pub offset_in_descriptors_from_table_start: u32,
}

/// `D3D12_SHADER_VISIBILITY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderVisibility {
    All,
    Vertex,
    Hull,
    Domain,
    Geometry,
    Pixel,
}

/// `D3D12_ROOT_PARAMETER`, by parameter type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootParameter {
    DescriptorTable {
        ranges: Vec<DescriptorRange>,
        visibility: ShaderVisibility,
    },
    Constants32Bit {
        visibility: ShaderVisibility,
    },
    Cbv {
        visibility: ShaderVisibility,
    },
    Srv {
        visibility: ShaderVisibility,
    },
    Uav {
        visibility: ShaderVisibility,
    },
}

/// `D3D12_ROOT_SIGNATURE_DESC`, unserialized. Static samplers are carried as a
/// count only: the record array (filter, address modes, LOD range, border,
/// register/space/visibility) is not part of this description, so a nonzero
/// count cannot be validated or bound and is refused by name. The RTS0 payload
/// path carries the records and does support them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootSignatureDesc {
    pub parameters: Vec<RootParameter>,
    pub static_sampler_count: u32,
}

/// One t0/s0 binding the current translated graphics ABI requires,
/// independent of how the root signature names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequiredBinding {
    /// A descriptor table at `parameter`; the descriptor naming register zero
    /// sits `descriptor_offset` slots past the table base.
    Table {
        parameter: usize,
        descriptor_offset: u32,
    },
    /// A root descriptor (CBV/SRV/UAV) set directly at `parameter`.
    RootDescriptor { parameter: usize },
    /// The static sampler record at `index` in the root signature model.
    StaticSampler { index: usize },
}

/// The runtime root signature. The validated RTS0 model is the authoritative
/// layout; pixel-stage `t0` and `s0` are present for textured pipelines, while
/// COM root signatures may be empty or contain root constants / CBV / UAV tables.
/// The t0/s0 sources are recorded by origin (table, root descriptor, root
/// constants or static sampler), not by one hard-coded table shape.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RootSignature {
    preserve_equal_com_layout: bool,
    /// The device that created this root signature.
    device: GraphicsHandle,
    model: Rts0RootSignature,
    srv: Option<RequiredBinding>,
    sampler: Option<RequiredBinding>,
}

impl RootSignature {
    fn visibility_code(visibility: ShaderVisibility) -> u32 {
        match visibility {
            ShaderVisibility::All => 0,
            ShaderVisibility::Vertex => 1,
            ShaderVisibility::Hull => 2,
            ShaderVisibility::Domain => 3,
            ShaderVisibility::Geometry => 4,
            ShaderVisibility::Pixel => 5,
        }
    }

    fn range_kind(kind: u32) -> Result<DescriptorRangeType, GraphicsError> {
        match kind {
            0 => Ok(DescriptorRangeType::Srv),
            1 => Ok(DescriptorRangeType::Uav),
            2 => Ok(DescriptorRangeType::Cbv),
            3 => Ok(DescriptorRangeType::Sampler),
            _ => Err(GraphicsError::Unsupported("descriptor range type")),
        }
    }

    /// Resolve APPEND offsets under the public/execution table capacity.
    /// Execution-side planners keep this bound; COM signature creation
    /// uses [`Self::table_offsets_with_capacity`] with the COM ceiling.
    fn table_offsets(ranges: &[Rts0Range]) -> Result<Vec<u32>, GraphicsError> {
        Self::table_offsets_with_capacity(ranges, MAX_DESCRIPTORS_PER_HEAP)
    }

    /// Resolve APPEND offsets and enforce `capacity` as the end of the
    /// last range. A count, an end past `capacity`, or a start-plus-count
    /// that wraps `u32` fails with the range numbers attached
    /// ([`GraphicsError::DescriptorRangeBeyondCapacity`]); nothing is
    /// clamped or wrapped.
    fn table_offsets_with_capacity(
        ranges: &[Rts0Range],
        capacity: u32,
    ) -> Result<Vec<u32>, GraphicsError> {
        let mut cursor = 0u32;
        let mut offsets = Vec::with_capacity(ranges.len());
        for range in ranges {
            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                cursor
            } else {
                range.offset
            };
            if range.count == 0 {
                return Err(GraphicsError::Unsupported("empty descriptor range"));
            }
            if range.count > capacity {
                return Err(GraphicsError::DescriptorRangeBeyondCapacity {
                    start,
                    count: range.count,
                    capacity,
                });
            }
            let end = start.checked_add(range.count).ok_or(
                GraphicsError::DescriptorRangeBeyondCapacity {
                    start,
                    count: range.count,
                    capacity,
                },
            )?;
            if end > capacity {
                return Err(GraphicsError::DescriptorRangeBeyondCapacity {
                    start,
                    count: range.count,
                    capacity,
                });
            }
            offsets.push(start);
            cursor = end;
        }
        Ok(offsets)
    }

    /// Record the one source for a shader binding. Two sources for the same
    /// register are ambiguous and fail closed instead of picking one.
    fn require_unique(
        slot: &mut Option<RequiredBinding>,
        binding: RequiredBinding,
    ) -> Result<(), GraphicsError> {
        if slot.replace(binding).is_some() {
            return Err(GraphicsError::Unsupported(
                "ambiguous pixel register-zero descriptor binding",
            ));
        }
        Ok(())
    }

    fn from_model(device: GraphicsHandle, model: Rts0RootSignature) -> Result<Self, GraphicsError> {
        Self::from_model_policy(device, model, true)
    }

    fn from_com_model(
        device: GraphicsHandle,
        model: Rts0RootSignature,
    ) -> Result<Self, GraphicsError> {
        Self::from_model_policy(device, model, false)
    }

    fn from_model_policy(
        device: GraphicsHandle,
        model: Rts0RootSignature,
        require_textured_pair: bool,
    ) -> Result<Self, GraphicsError> {
        model
            .validate()
            .map_err(|_| GraphicsError::Unsupported("invalid root signature layout"))?;
        if model.flags & !ADMITTED_ROOT_SIGNATURE_FLAGS != 0 {
            return Err(GraphicsError::Unsupported("root signature flags"));
        }
        let mut srv = None;
        let mut sampler = None;
        // Static samplers stay in the model (the codec validated every record).
        // Only a pixel-visible record naming s0 in register space 0 is the
        // sampler source; one the draw never references is preserved but never
        // bound. The register space is part of the identity: a static sampler
        // in another space cannot shadow the space-0 sampler a draw reads.
        for (index, record) in model.static_samplers.iter().enumerate() {
            if matches!(record[12], 0 | 5)
                && record[10] == 0
                && (!require_textured_pair || record[11] == 0)
            {
                Self::require_unique(&mut sampler, RequiredBinding::StaticSampler { index })?;
            }
        }
        // The native static-sampler identity authority is
        // `xenora_metal::resources::find_static_sampler`: it matches the
        // s-register, register space and stage visibility and refuses
        // ambiguity. Confirm the record selected above is the one it names,
        // so the runtime and the Metal sampler plan cannot disagree.
        if require_textured_pair {
            if let Some(RequiredBinding::StaticSampler { index }) = sampler {
                let records = model
                    .static_samplers
                    .iter()
                    .map(|words| {
                        xenora_metal::resources::StaticSamplerDesc::from_words(*words)
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| GraphicsError::Unsupported("static sampler record"))?;
                let selected =
                    xenora_metal::resources::find_static_sampler(&records, 0, 0, 5)
                        .map_err(|_| GraphicsError::Unsupported("static sampler s0"))?;
                if selected.words() != records[index].words() {
                    return Err(GraphicsError::Unsupported("static sampler s0"));
                }
            }
        }
        for (parameter, parameter_desc) in model.parameters.iter().enumerate() {
            match &parameter_desc.binding {
                Binding::Table(ranges) => {
                    // Public signatures keep the 64-descriptor execution
                    // bound. COM signatures may describe ranges at the
                    // title's heap scale (up to MAX_COM_DESCRIPTORS_PER_HEAP)
                    // as metadata: binding a table is still validated
                    // against the bound heap's real slot count at execution,
                    // so a small heap fails closed there, never by wrapping
                    // or clamping the declared range here.
                    let capacity = if require_textured_pair {
                        MAX_DESCRIPTORS_PER_HEAP
                    } else {
                        MAX_COM_DESCRIPTORS_PER_HEAP
                    };
                    // Validate APPEND resolution and capacity in a first
                    // allocation-free pass, mirroring
                    // `table_offsets_with_capacity` error-for-error (same
                    // checks, same order, same error values); the derivation
                    // pass below recomputes each start from the cursor
                    // instead of materialising an offsets Vec per table.
                    {
                        let mut cursor = 0u32;
                        for range in ranges {
                            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                                cursor
                            } else {
                                range.offset
                            };
                            if range.count == 0 {
                                return Err(GraphicsError::Unsupported("empty descriptor range"));
                            }
                            if range.count > capacity {
                                return Err(GraphicsError::DescriptorRangeBeyondCapacity {
                                    start,
                                    count: range.count,
                                    capacity,
                                });
                            }
                            let end = start.checked_add(range.count).ok_or(
                                GraphicsError::DescriptorRangeBeyondCapacity {
                                    start,
                                    count: range.count,
                                    capacity,
                                },
                            )?;
                            if end > capacity {
                                return Err(GraphicsError::DescriptorRangeBeyondCapacity {
                                    start,
                                    count: range.count,
                                    capacity,
                                });
                            }
                            cursor = end;
                        }
                    }
                    let pixel_visible = matches!(parameter_desc.visibility, 0 | 5);
                    let mut cursor = 0u32;
                    for range in ranges {
                        let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                            cursor
                        } else {
                            range.offset
                        };
                        cursor = start
                            .checked_add(range.count)
                            .expect("range extent validated in the pass above");
                        // CBV and UAV ranges are metadata here: they are
                        // capacity-checked and bound like every other range,
                        // while only SRV/sampler ranges name t0/s0.
                        let kind = Self::range_kind(range.kind)?;
                        // Range flags describe descriptor/data lifetime. The
                        // codec already validated them (version, mask, one
                        // data lifetime, sampler restriction); resolution reads
                        // the live descriptor and checks the recorded heap
                        // revision at the draw, which is conservative for every
                        // admitted flag. They are preserved, never ignored.
                        // t0/s0 are identified by register, not by origin:
                        // a table range in any register space resolves the
                        // same way a root descriptor or static sampler does.
                        if !pixel_visible || range.register != 0 {
                            continue;
                        }
                        let required = RequiredBinding::Table {
                            parameter,
                            descriptor_offset: start,
                        };
                        match kind {
                            DescriptorRangeType::Srv => {
                                Self::require_unique(&mut srv, required)?;
                            }
                            DescriptorRangeType::Sampler => {
                                Self::require_unique(&mut sampler, required)?;
                            }
                            DescriptorRangeType::Cbv | DescriptorRangeType::Uav => {}
                        }
                    }
                }
                Binding::Constants { count, .. } => {
                    if *count == 0 || *count > 64 {
                        return Err(GraphicsError::Unsupported("invalid root constant count"));
                    }
                    // Root constants can back a constant buffer (resolved by
                    // the draw's constant-buffer path); they never name t0/s0.
                }
                Binding::Descriptor {
                    kind,
                    register,
                    space,
                    flags,
                } => {
                    // Root CBV, SRV and UAV descriptors are bounded by
                    // `RootSignature::validate` (kind, version-2 flag bits,
                    // visibility, 64-dword root cost). A root SRV at t0 is the
                    // same t0 source as a table range; a root CBV backs a
                    // constant buffer; a root UAV is not a pixel texture.
                    let _ = (space, flags);
                    if !matches!(parameter_desc.visibility, 0 | 5) || *register != 0 {
                        continue;
                    }
                    match kind {
                        3 => Self::require_unique(
                            &mut srv,
                            RequiredBinding::RootDescriptor { parameter },
                        )?,
                        2 | 4 => {}
                        _ => {
                            return Err(GraphicsError::Unsupported("root descriptor kind"));
                        }
                    }
                }
            }
        }
        if require_textured_pair && (srv.is_none() || sampler.is_none()) {
            return Err(GraphicsError::Unsupported(
                "root signature without both an SRV and a sampler",
            ));
        }
        if srv.is_some() != sampler.is_some() {
            if require_textured_pair {
                return Err(GraphicsError::Unsupported(
                    "root signature without both an SRV and a sampler",
                ));
            }
            // No incomplete legacy pair is exposed. Typed V46 resolves each
            // register and range against the actual COM signature instead.
            srv = None;
            sampler = None;
        }
        Ok(Self {
            preserve_equal_com_layout: !require_textured_pair,
            device,
            model,
            srv,
            sampler,
        })
    }

    fn from_desc(device: GraphicsHandle, desc: &RootSignatureDesc) -> Result<Self, GraphicsError> {
        if desc.static_sampler_count != 0 {
            // A count alone names no filter/address/LOD/border/register/
            // space/visibility, so no record can be validated or bound.
            return Err(GraphicsError::Unsupported(
                "static samplers require the RTS0 record path",
            ));
        }
        let mut parameters = Vec::with_capacity(desc.parameters.len());
        for parameter in &desc.parameters {
            let RootParameter::DescriptorTable { ranges, visibility } = parameter else {
                return Err(GraphicsError::Unsupported(
                    "root constants or root descriptors",
                ));
            };
            let ranges = ranges
                .iter()
                .map(|range| {
                    let kind = match range.range_type {
                        DescriptorRangeType::Srv => 0,
                        DescriptorRangeType::Sampler => 3,
                        DescriptorRangeType::Uav | DescriptorRangeType::Cbv => {
                            return Err(GraphicsError::Unsupported("CBV or UAV descriptor range"));
                        }
                    };
                    Ok(Rts0Range {
                        kind,
                        count: range.num_descriptors,
                        register: range.base_shader_register,
                        space: range.register_space,
                        flags: 0,
                        offset: range.offset_in_descriptors_from_table_start,
                    })
                })
                .collect::<Result<Vec<_>, GraphicsError>>()?;
            parameters.push(Rts0Parameter {
                visibility: Self::visibility_code(*visibility),
                binding: Binding::Table(ranges),
            });
        }
        Self::from_model(
            device,
            Rts0RootSignature {
                static_samplers: vec![],
                version: 1,
                flags: 0,
                parameters,
            },
        )
    }
}

/// One filled descriptor.
#[derive(Clone, Copy, Debug)]
enum Descriptor {
    /// Deferred metadata only. No address extraction or sampling until
    /// the tiled backing and its layout have been resolved.
    #[allow(dead_code)]
    ReservedTexture {
        dimension: u32,
        layers: u16,
        first_slice: u32,
        slice_count: u32,
        address: u64,
        format: u32,
        width: u32,
        height: u32,
        levels: u16,
        first: u32,
        count: u32,
    },
    // V23 non-owning structured buffer view, distinct from raw/typed SRVs.
    PhoenixV23Structured {
        base: u64,
        width: u64,
        first: u64,
        count: u32,
        stride: u32,
        extension: u32,
    },
    // A non-owning linear sRGB 1D view, never a normalized RGBA8 2D alias.
    PhoenixV22Srgb1d {
        address: u64,
        width: u32,
        bytes: u64,
    },
    #[allow(dead_code)]
    PhoenixV19CubeSrv {
        address: u64,
        bytes: u64,
        dimension: u32,
        faces: u32,
        format: u32,
    },
    /// A view of an actual native MSAA allocation, not a single-sample alias.
    PhoenixV17MsaaSrv {
        resource: GraphicsHandle,
        format: u32,
    },
    /// Experimental console sampler metadata.
    /// Native S# encoding and shader execution are unsupported.
    ConsoleSampler {
        _words: [u32; 21],
        _arg4: u64,
        _arg5: u64,
    },
    /// Single-level DXGI 67 view. No guest encoding or shader sampling yet.
    SharedExponentSrv { resource: GraphicsHandle },
    R32Float1DView { resource: GraphicsHandle, _writable: bool },
    TiledVolumeView {
        resource: GraphicsHandle,
        // None is a whole-volume SRV; UAVs select a range of W slices.
        _uav_slices: Option<(u16, u16)>,
    },
    /// Large texture descriptor; native sampling remains unsupported.
    LargeTextureSrv {
        resource: GraphicsHandle,
        _format: TextureFormat,
        _first_mip: u32,
        _mip_count: u32,
    },
    /// Typed buffer view with a byte offset and an element count.
    TypedBufferUav {
        resource: GraphicsHandle,
        format: u32,
        offset: u64,
        count: u32,
    },
    /// Resource-backed raw unordered access view.
    RawBufferUav {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    /// Resource-backed raw buffer view.
    /// Shader execution requires a compatible buffer binding.
    /// PHOENIX_V71_STRUCTURED_SRV: resource-backed structured buffer view
    /// (UNKNOWN format, nonzero stride) created by CreateSrv over a placed
    /// buffer. Range-validated at creation; draw-time execution remains
    /// unsupported (same status as RawBufferSrv today).
    StructuredBufferSrv {
        resource: GraphicsHandle,
        first: u64,
        count: u32,
        stride: u32,
    },
    RawBufferSrv {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    /// Typed unsigned 16-bit buffer view.
    /// Creation does not imply shader execution support.

    /// Non-owning sparse guest-memory descriptor.
    /// Admission only: shader execution is unsupported.
    // PHOENIX_GRAPHICS_BATCH_V3: raw non-owning view of live sparse backing.
    // This descriptor is admission-only until shader binding revalidates it.
    #[allow(dead_code)]
    SparseRawSrv {
        _allocation_base: u64,
        _allocation_size: u64,
        _address: u64,
        _element_count: u32,
    },
    // PHOENIX_GRAPHICS_BATCH_V7: preserve UINT texture identity without
    // falsely treating integer channels as normalized floating-point samples.
    #[allow(dead_code)]
    // PHOENIX_NATIVE_BATCH_V9: preserve exact DXGI identity for typed
    // non-owning views; do not interpret integer/float bits as RGBA8.
    // PHOENIX_NATIVE_BATCH_V10: preserve volume identity in metadata.
    SparseTypedTextureSrv {
        _format: u32,
        _dimension: u32,
        _address: u64,
        _bytes: u64,
        _width: u32,
        _height: u32,
        _depth: u16,
    },
    // Metadata only. Never expose the volume address as a buffer UAV.
    Rgba16FloatVolumeUav {
        _edge: u16,
        _address: u64,
        _first_w: u16,
        _w_size: u16,
    },
    /// Non-owning typed buffer metadata; shader execution requires a live resource.
    SparseTypedSrv {
        _format: u32,
        _allocation_base: u64,
        _allocation_size: u64,
        _address: u64,
        _element_count: u32,
    },
    R16UintBufferSrv {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    /// PHOENIX_V77_R32UINT_BUFFER_SRV: typed R32_UINT buffer view.
    /// Creation does not imply shader execution support.
    R32UintBufferSrv {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    TypedBufferSrv {
        resource: GraphicsHandle,
        format: u32,
        _offset: u64,
        _element_count: u32,
    },
    /// Typed R8_UINT buffer view (DXGI 62, 1 byte per element).
    /// Creation does not imply shader execution support.
    R8UintBufferSrv {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    /// Non-owning sparse texture view over a live guest span whose owning
    /// Xenora resource could not be resolved. `_address` is the guest VA of
    /// the first texel and `_bytes` its length in bytes. Execution is
    /// supported only for the DXGI 65 (A8_UNORM) TEXTURE2D shape whose byte
    /// length is exactly `_width * _height` (see
    /// `GraphicsContext::read_sparse_texture_srv_level` in
    /// `textured_execute.rs`); every other shape is rejected by name at
    /// draw time instead of being silently sampled.
    SparseTextureSrv {
        _address: u64,
        _bytes: u64,
        _format: u32,
        _dimension: u32,
        _width: u32,
        _height: u32,
    },
    Cbv {
        resource: GraphicsHandle,
        offset: u64,
        size: u32,
    },
    /// An unbound constant-buffer view has no resource lifetime dependency.
    NullCbv,
    Srv {
        resource: GraphicsHandle,
        format: TextureFormat,
        /// The view's most detailed mip, which a level-zero sample reads.
        level: u32,
    },
    /// A typed null view. It owns no resource. The dimension and DXGI format
    /// are retained so shader binding can reject a null view whose access
    /// contract differs from the executing pipeline.
    NullSrv {
        dimension: SrvDimension,
        format: u32,
    },
    Uav {
        resource: GraphicsHandle,
        _element_count: u32,
        _stride_bytes: u32,
    },
    /// A null UAV owns no resource; unsupported UAV execution remains rejected.
    /// The raw `D3D12_UAV_DIMENSION` and DXGI format are retained so descriptor
    /// identity survives copies and diagnostics.
    #[allow(dead_code)] // read once a UAV execution path exists
    NullUav {
        dimension: u32,
        format: u32,
    },
    Sampler(SamplerDesc),
}

impl Descriptor {
    /// The console CBV guest record for this descriptor, when it is a CBV
    /// whose resource has guest base `resource_guest_base`: dword0 is the
    /// address low word, dword1 packs the address high low 16 bits with a
    /// stride of 16 in bits 16..30, dword2 is the size in 16-byte records,
    /// and dword3 is `0x0002_403C`; the remaining dwords are zero. This is
    /// the exact inverse of `phoenix_guest_record_cbv` in `submit_sync.rs`
    /// (which cites the GDK reference layout), so a record encoded here
    /// parses back to the same address and size there. Shapes that parser
    /// rejects (zero address or size, size over 65536, size not a whole
    /// number of 16-byte records) and every non-CBV descriptor encode to
    /// `None`: no in-tree evidence pins their guest record layouts beyond
    /// the narrow SRV parser shape, so no bytes are fabricated for them.
    fn console_cbv_record(&self, resource_guest_base: Option<u64>) -> Option<[u8; 32]> {
        let Descriptor::Cbv { offset, size, .. } = self else {
            return None;
        };
        let addr = resource_guest_base?.checked_add(*offset)?;
        encode_console_cbv_record(addr, *size)
    }
}

/// Encode one console CBV guest record from a guest address and byte
/// size (see [`Descriptor::console_cbv_record`] for the layout and its
/// parser-inverse evidence). `pub(crate)` so the service layer, which
/// owns the guest memory a `CreateCbv` destination names, writes the
/// same bytes this layer seeds its re-mirror association with, instead
/// of duplicating the layout. `None` for shapes the parser rejects.
pub(crate) fn encode_console_cbv_record(addr: u64, size: u32) -> Option<[u8; 32]> {
    if addr == 0 || size == 0 || size > 65536 || !size.is_multiple_of(16) {
        return None;
    }
    let mut record = [0u8; 32];
    record[0..4].copy_from_slice(&(addr as u32).to_le_bytes());
    record[4..8].copy_from_slice(&(((addr >> 32) as u32 & 0xffff) | (16 << 16)).to_le_bytes());
    record[8..12].copy_from_slice(&(size / 16).to_le_bytes());
    record[12..16].copy_from_slice(&0x0002_403Cu32.to_le_bytes());
    Some(record)
}

/// Encode one console texture-SRV guest record (T# dwords 0–3; dwords
/// 4–7 zero) for the single shape `phoenix_guest_record_srv` in
/// `submit_sync.rs` can parse back: a linear RGBA8 2D texture at guest
/// base `addr` with extent `width`×`height`. The packing is that
/// parser's exact inverse — base address field (`addr >> 8`) in bits
/// 39:0, data format 56 in bits 60:52, `width-1` in bits 77:62,
/// `height-1` in bits 93:78, bit 95 set, identity channel select
/// `0xFAC` in bits 107:96, type 9 (2D) in bits 127:124, every other
/// parser-checked bit zero. Shapes the parser would reject or
/// misread (zero/misaligned/over-wide address, zero or over-65536
/// extents) encode to `None`; the caller must not widen this to other
/// formats or dimensions without a matching parser.
pub(crate) fn encode_console_srv_record(
    addr: u64,
    width: u32,
    height: u32,
) -> Option<[u8; 32]> {
    if addr == 0
        || addr % 256 != 0
        || addr >> 8 >= 1 << 40
        || !(1..=65536).contains(&width)
        || !(1..=65536).contains(&height)
    {
        return None;
    }
    let mut packed: u128 = 0;
    packed |= u128::from(addr >> 8);
    packed |= 56u128 << 52;
    packed |= u128::from(width - 1) << 62;
    packed |= u128::from(height - 1) << 78;
    packed |= 1u128 << 95;
    packed |= 0xFACu128 << 96;
    packed |= 9u128 << 124;
    let mut record = [0u8; 32];
    record[0..16].copy_from_slice(&packed.to_le_bytes());
    Some(record)
}

/// Format codes for the Xenora-private buffer-SRV record below, one
/// per resource-backed buffer-SRV `Descriptor` variant, matching
/// the landed parser (`phoenix_guest_record_buffer_srv` in
/// `submit_sync.rs`).
pub(crate) const BUFFER_SRV_FORMAT_RAW: u32 = 0;
pub(crate) const BUFFER_SRV_FORMAT_R16_UINT: u32 = 1;
pub(crate) const BUFFER_SRV_FORMAT_R32_UINT: u32 = 2;
pub(crate) const BUFFER_SRV_FORMAT_R8_UINT: u32 = 3;
pub(crate) const BUFFER_SRV_FORMAT_RGBA32_FLOAT: u32 = 5;

/// DXGI element sizes for resource-backed typed buffer views. Excludes
/// typeless, depth/stencil, compressed and sRGB texture formats.
pub(crate) fn typed_buffer_element_bytes(format: u32) -> Option<u64> {
    match format {
        2..=4 => Some(16),                // RGBA32
        6..=8 => Some(12),                // RGB32
        10..=14 | 16..=18 => Some(8),     // RGBA16, RG32
        24..=26 | 28 | 30..=32 | 34..=38 | 41..=43 => Some(4),
        49..=52 | 54 | 56..=59 => Some(2), // RG8, R16
        61..=64 => Some(1),               // R8
        _ => None,
    }
}

// Preserve existing record tags. Additional private tags start at 8 + DXGI.
fn typed_buffer_code(format: u32) -> Option<u32> {
    typed_buffer_element_bytes(format)?;
    Some(match format {
        2 => BUFFER_SRV_FORMAT_RGBA32_FLOAT,
        42 => BUFFER_SRV_FORMAT_R32_UINT,
        57 => BUFFER_SRV_FORMAT_R16_UINT,
        62 => BUFFER_SRV_FORMAT_R8_UINT,
        _ => 8 + format,
    })
}

fn extended_buffer_format(code: u32) -> Option<u32> {
    let format = if code == BUFFER_SRV_FORMAT_RGBA32_FLOAT {
        2
    } else {
        code.checked_sub(8)?
    };
    (typed_buffer_code(format)? == code).then_some(format)
}
/// Base dword3 tag of the Xenora-private buffer-SRV record. The
/// parser checks low 16 bits and top byte and recovers the format
/// code by `((dword3 >> 16) & 0xFF).wrapping_sub(0x42)`; see
/// [`encode_xenora_buffer_srv_record`].
pub(crate) const PRIVATE_BUFFER_SRV_TAG: u32 = 0x5842_4531;

/// Encode one **Xenora-private** buffer-SRV guest record. This is
/// deliberately NOT the console V# record: the only in-tree layout
/// for buffer V#s (the native reference port `buffer_dword3`) is marked a guess, so
/// no console encoding is claimed. The guest copies these bytes
/// opaquely (plain-store transport, as with CBV/SRV records); the
/// draw-time re-mirror parses them back with the exact inverse
/// packing:
///
/// - dword0: resource guest backing address, low 32 bits.
/// - dword1: address bits 32..48 in bits 0..16 (CBV packing), stride
///   (element size in bytes; the structured view's own stride) in
///   bits 16..30.
/// - dword2: view byte offset within the resource guest backing.
/// - dword3: `PRIVATE_BUFFER_SRV_TAG + (format_code << 16)`
///   (addition, not OR — OR-ing code 0 and code 2 into tag byte
///   `0x42` would collide; addition is invertible: the parser
///   checks low 16 bits `0x4531` and top byte `0x58`, then
///   `format_code = ((dword3 >> 16) & 0xFF).wrapping_sub(0x42)`).
/// - dword4: extent — byte count for raw (element count × 4),
///   element count for typed views.
/// - dword5: flags; bit 0 set only for the raw format.
/// - dwords 6–7: zero.
///
/// Collision analysis: the CBV parser requires dword3 ==
/// `0x0002_403C` exactly; this record's dword3 low 16 bits are
/// invariantly `0x4531`, so it never matches. The texture-SRV
/// parser requires packed type bits 124..128 == 9 (dword3 bits
/// 28..32); here those bits are `0x5` (top byte `0x58`), so it never
/// parses as a texture SRV regardless of address/format bits.
/// Refuses (`None`) zero or ≥2⁴⁸ addresses, offsets that do not fit
/// u32, strides over the 14-bit field, zero counts, and unknown
/// format codes — no bytes are fabricated for other shapes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_xenora_buffer_srv_record(
    addr: u64,
    offset_bytes: u64,
    format_code: u32,
    stride_bytes: u32,
    count_elements: u32,
    raw: bool,
) -> Option<[u8; 32]> {
    if addr == 0
        || addr >> 48 != 0
        || offset_bytes > u64::from(u32::MAX)
        || stride_bytes > 0x3FFF
        || count_elements == 0
        || (format_code > BUFFER_SRV_FORMAT_R8_UINT
            && extended_buffer_format(format_code).and_then(typed_buffer_element_bytes)
                != Some(u64::from(stride_bytes)))
        || raw != (format_code == BUFFER_SRV_FORMAT_RAW)
    {
        return None;
    }
    let extent = if format_code == BUFFER_SRV_FORMAT_RAW {
        count_elements.checked_mul(4)?
    } else {
        count_elements
    };
    let mut record = [0u8; 32];
    record[0..4].copy_from_slice(&(addr as u32).to_le_bytes());
    record[4..8].copy_from_slice(
        &(((addr >> 32) as u32 & 0xffff) | (stride_bytes << 16)).to_le_bytes(),
    );
    record[8..12].copy_from_slice(&(offset_bytes as u32).to_le_bytes());
    record[12..16]
        .copy_from_slice(&PRIVATE_BUFFER_SRV_TAG.wrapping_add(format_code << 16).to_le_bytes());
    record[16..20].copy_from_slice(&extent.to_le_bytes());
    record[20..24].copy_from_slice(&(u32::from(raw)).to_le_bytes());
    Some(record)
}

const DESCRIPTORS_PER_PAGE: usize = 4096;

fn descriptor_bucket(index: usize) -> usize {
    ((index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize
}

// One-based offsets let a zero-filled page represent vacant slots. Only
// populated descriptors occupy space in the packed vector.
#[derive(Default)]
struct DescriptorPage {
    offsets: Vec<u16>,
    entries: Vec<(usize, Descriptor)>,
}

impl DescriptorPage {
    fn set(&mut self, index: usize, value: Option<Descriptor>) -> Result<(), GraphicsError> {
        let slot = index % DESCRIPTORS_PER_PAGE;
        let old = self.offsets.get(slot).copied().unwrap_or(0);
        let failed = |_| GraphicsError::Unsupported("descriptor heap allocation failed");
        match (usize::from(old).checked_sub(1), value) {
            (Some(at), Some(view)) => self.entries[at].1 = view,
            (None, Some(view)) => {
                if self.offsets.is_empty() {
                    self.offsets.try_reserve_exact(DESCRIPTORS_PER_PAGE).map_err(failed)?;
                    self.offsets.resize(DESCRIPTORS_PER_PAGE, 0);
                }
                self.entries.try_reserve(1).map_err(failed)?;
                self.entries.push((index, view));
                self.offsets[slot] = self.entries.len() as u16;
            }
            (Some(at), None) => {
                self.entries.swap_remove(at);
                self.offsets[slot] = 0;
                if let Some(&(moved, _)) = self.entries.get(at) {
                    self.offsets[moved % DESCRIPTORS_PER_PAGE] = old;
                }
                if self.entries.is_empty() {
                    *self = Self::default();
                }
            }
            (None, None) => {}
        }
        Ok(())
    }
}

/// Large COM heaps reserve logical indices without materializing empty slots.
enum DescriptorSlots {
    Dense(Vec<Option<Descriptor>>),
    Sparse {
        len: usize,
        pages: Vec<DescriptorPage>,
        // One-based packed offsets, owned by this heap. A collision or
        // swap_remove can only miss: always verify the full logical index.
        direct: Vec<std::sync::atomic::AtomicU16>,
    },
}

impl DescriptorSlots {
    fn new(count: u32) -> Result<Self, GraphicsError> {
        // Callers already bound COM heaps at this ceiling; keep the
        // storage layer fail-closed with the numbers attached so no
        // future caller can mint an over-ceiling sparse heap by omission.
        if count > MAX_COM_DESCRIPTORS_PER_HEAP {
            return Err(GraphicsError::DescriptorRangeBeyondCapacity {
                start: 0,
                count,
                capacity: MAX_COM_DESCRIPTORS_PER_HEAP,
            });
        }
        let len = count as usize;
        if count > DENSE_DESCRIPTOR_SLOT_LIMIT {
            let count = len.div_ceil(DESCRIPTORS_PER_PAGE);
            let mut pages = Vec::new();
            pages.try_reserve_exact(count)
                .map_err(|_| GraphicsError::Unsupported("descriptor heap allocation failed"))?;
            pages.resize_with(count, DescriptorPage::default);
            let mut direct = Vec::new();
            direct.try_reserve_exact(256)
                .map_err(|_| GraphicsError::Unsupported("descriptor heap allocation failed"))?;
            direct.resize_with(256, std::sync::atomic::AtomicU16::default);
            return Ok(Self::Sparse { len, pages, direct });
        }
        let mut slots = Vec::new();
        // Keep this exact message: the D3D12 heap service matches it to
        // map host allocation failure to E_OUTOFMEMORY.
        slots
            .try_reserve_exact(len)
            .map_err(|_| GraphicsError::Unsupported("descriptor heap allocation failed"))?;
        slots.resize(len, None);
        Ok(Self::Dense(slots))
    }

    fn len(&self) -> usize {
        match self {
            Self::Dense(slots) => slots.len(),
            Self::Sparse { len, .. } => *len,
        }
    }

    fn get(&self, index: usize) -> Option<Descriptor> {
        if index >= self.len() {
            return None;
        }
        match self {
            Self::Dense(slots) => slots[index],
            Self::Sparse { pages, direct, .. } => {
                let page = &pages[index / DESCRIPTORS_PER_PAGE];
                let bucket = &direct[descriptor_bucket(index)];
                let cached = bucket.load(std::sync::atomic::Ordering::Relaxed);
                if let Some(&(tag, view)) = page.entries.get(usize::from(cached).wrapping_sub(1))
                    && tag == index
                {
                    return Some(view);
                }
                let offset = *page.offsets.get(index % DESCRIPTORS_PER_PAGE)?;
                let view = page.entries[usize::from(offset).checked_sub(1)?].1;
                bucket.store(offset, std::sync::atomic::Ordering::Relaxed);
                Some(view)
            }
        }
    }

    fn set(&mut self, index: usize, value: Option<Descriptor>) -> Result<(), GraphicsError> {
        if index >= self.len() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        DESCRIPTOR_SLOT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self {
            Self::Dense(slots) => slots[index] = value,
            Self::Sparse { pages, direct, .. } => {
                let page = &mut pages[index / DESCRIPTORS_PER_PAGE];
                *direct[descriptor_bucket(index)].get_mut() = 0;
                if value.is_none() && let Some(&(tail, _)) = page.entries.last() {
                    *direct[descriptor_bucket(tail)].get_mut() = 0;
                }
                page.set(index, value)?;
            }
        }
        Ok(())
    }

    fn any(&self, predicate: impl Fn(Descriptor) -> bool) -> bool {
        match self {
            Self::Dense(slots) => slots.iter().flatten().copied().any(predicate),
            Self::Sparse { pages, .. } => pages.iter().flat_map(|p| &p.entries).any(|&(_, view)| predicate(view)),
        }
    }

    /// Call `visit` for every filled slot (dense: in index order; sparse:
    /// in page order). Used by the UAV write watch.
    fn visit(&self, mut visit: impl FnMut(Descriptor)) {
        match self {
            Self::Dense(slots) => slots.iter().flatten().copied().for_each(&mut visit),
            Self::Sparse { pages, .. } => pages.iter().flat_map(|p| &p.entries).for_each(|&(_, view)| visit(view)),
        }
    }
}

/// Monotonic count of descriptor-slot writes, process-wide. The UAV
/// write watch caches its heap scan against it: any descriptor rewrite (a
/// new unordered-access view included) invalidates the cache.
static DESCRIPTOR_SLOT_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Current descriptor-slot generation (see [`DESCRIPTOR_SLOT_GENERATION`]).
pub(crate) fn descriptor_slot_generation() -> u64 {
    DESCRIPTOR_SLOT_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

#[test]
fn handles_descriptor_range_reports_capacity_numbers() {
    let range = |count: u32, offset: u32| Rts0Range {
        kind: 0,
        count,
        register: 0,
        space: 0,
        flags: 0,
        offset,
    };
    // One past the public capacity, at the legacy entry point.
    assert!(matches!(
        RootSignature::table_offsets(&[range(MAX_DESCRIPTORS_PER_HEAP + 1, 0)]),
        Err(GraphicsError::DescriptorRangeBeyondCapacity {
            start: 0,
            count: 65,
            capacity: 64,
        })
    ));
    // Two in-capacity ranges whose APPEND end crosses the capacity.
    assert!(matches!(
        RootSignature::table_offsets(&[
            range(40, DESCRIPTOR_RANGE_OFFSET_APPEND),
            range(40, DESCRIPTOR_RANGE_OFFSET_APPEND),
        ]),
        Err(GraphicsError::DescriptorRangeBeyondCapacity {
            start: 40,
            count: 40,
            capacity: 64,
        })
    ));
    // A start whose end wraps u32 fails closed, never wraps to a small end.
    let wrapped = RootSignature::table_offsets(&[range(2, u32::MAX - 1)]).unwrap_err();
    assert_eq!(
        wrapped,
        GraphicsError::DescriptorRangeBeyondCapacity {
            start: u32::MAX - 1,
            count: 2,
            capacity: 64,
        }
    );
    let shown = format!("{wrapped}");
    assert!(shown.contains("[descriptor-capacity]"), "{shown}");
    assert!(shown.contains("capacity 64"), "{shown}");
    // Empty ranges stay a named rejection, not a zero-width admission.
    assert!(matches!(
        RootSignature::table_offsets(&[range(0, 0)]),
        Err(GraphicsError::Unsupported("empty descriptor range"))
    ));
}

#[test]
fn handles_com_root_table_admits_title_scale_but_public_does_not() {
    let model = |count: u32| Rts0RootSignature {
        static_samplers: vec![],
        version: 2,
        flags: 0,
        parameters: vec![Rts0Parameter {
            visibility: 0,
            binding: Binding::Table(vec![Rts0Range {
                kind: 0,
                count,
                register: 0,
                space: 0,
                flags: 0,
                offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
            }]),
        }],
    };
    let device = GraphicsHandle {
        id: 1,
        generation: 1,
    };
    // The observed title heap scale is admitted as COM signature metadata.
    let admitted =
        RootSignature::from_com_model(device, model(OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS)).unwrap();
    assert!(admitted.srv.is_none() && admitted.sampler.is_none());
    // The same range on the public, textured-pair path keeps the 64 bound
    // and now says so with its numbers.
    assert!(matches!(
        RootSignature::from_model(device, model(OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS)),
        Err(GraphicsError::DescriptorRangeBeyondCapacity {
            start: 0,
            count: OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS,
            capacity: MAX_DESCRIPTORS_PER_HEAP,
        })
    ));
    // Past the COM ceiling fails closed even on the COM path.
    assert!(matches!(
        RootSignature::from_com_model(device, model(MAX_COM_DESCRIPTORS_PER_HEAP + 1)),
        Err(GraphicsError::DescriptorRangeBeyondCapacity {
            start: 0,
            count,
            capacity: MAX_COM_DESCRIPTORS_PER_HEAP,
        }) if count == MAX_COM_DESCRIPTORS_PER_HEAP + 1
    ));
}

#[test]
fn descriptor_page_removal_repairs_moved_slot() {
    let mut slots = DescriptorSlots::new(MAX_COM_DESCRIPTORS_PER_HEAP).unwrap();
    for i in [0, 4095, 4096] {
        slots.set(i, Some(Descriptor::NullCbv)).unwrap();
    }
    slots.set(0, None).unwrap();
    assert!(slots.get(0).is_none());
    assert!(matches!(slots.get(4095), Some(Descriptor::NullCbv)));
    slots.set(4095, None).unwrap();
    assert!(slots.get(4095).is_none());
    assert!(matches!(slots.get(4096), Some(Descriptor::NullCbv)));
}

#[test]
fn handles_sparse_descriptor_slots_cover_the_title_heap() {
    let mut slots = DescriptorSlots::new(OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS).unwrap();
    assert_eq!(slots.len(), OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS as usize);
    let last = (OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS - 1) as usize;
    assert!(slots.get(last).is_none());
    slots.set(last, Some(Descriptor::NullCbv)).unwrap();
    assert!(matches!(slots.get(last), Some(Descriptor::NullCbv)));
    // Past the logical end is an error, not a wrap onto slot 0.
    assert!(matches!(
        slots.set(
            OBSERVED_TITLE_DESCRIPTOR_HEAP_SLOTS as usize,
            Some(Descriptor::NullCbv)
        ),
        Err(GraphicsError::InvalidDescriptor)
    ));
    assert!(matches!(
        DescriptorSlots::new(MAX_COM_DESCRIPTORS_PER_HEAP + 1),
        Err(GraphicsError::DescriptorRangeBeyondCapacity {
            start: 0,
            count,
            capacity: MAX_COM_DESCRIPTORS_PER_HEAP,
        }) if count == MAX_COM_DESCRIPTORS_PER_HEAP + 1
    ));
}

#[test]
fn handles_handle_id_pool_fails_closed_at_its_ceiling() {
    assert_eq!(GraphicsHandle::checked_successor_id(0), Ok(1));
    assert_eq!(
        GraphicsHandle::checked_successor_id(MAX_GRAPHICS_HANDLE_ID - 1),
        Ok(MAX_GRAPHICS_HANDLE_ID)
    );
    // At and past the ceiling the successor is a named error: never the
    // wrapped NULL id 0 and never a recycled live id.
    for stuck in [MAX_GRAPHICS_HANDLE_ID, MAX_GRAPHICS_HANDLE_ID + 1, u32::MAX] {
        let err = GraphicsHandle::checked_successor_id(stuck).unwrap_err();
        assert_eq!(err, GraphicsError::HandleIdPoolExhausted { last_id: stuck });
        assert!(format!("{err}").contains("[handle-pool]"), "{err}");
    }
}

/// Per-execution root signature, heap and table bindings.
#[derive(Clone, Debug)]
struct TableBindings {
    root_signature: Option<(GraphicsHandle, RootSignature)>,
    srv_heap: Option<u32>,
    sampler_heap: Option<u32>,
    tables: [Option<GpuDescriptorHandle>; 64],
    /// Heap revision observed when each table was bound. A draw compares it
    /// with the live heap so a rewritten or copied descriptor is never
    /// mistaken for the contents the table was recorded against.
    table_revisions: [Option<u64>; 64],
    phoenix_v44_written: BTreeMap<usize, std::collections::BTreeSet<u32>>,
    root_constants: BTreeMap<usize, Vec<u32>>,
    root_cbvs: BTreeMap<usize, u64>,
    root_srvs: BTreeMap<usize, u64>,
}

impl Default for TableBindings {
    fn default() -> Self {
        Self {
            root_signature: None,
            srv_heap: None,
            sampler_heap: None,
            tables: [None; 64],
            table_revisions: [None; 64],
            phoenix_v44_written: BTreeMap::new(),
            root_constants: BTreeMap::new(),
            root_cbvs: BTreeMap::new(),
            root_srvs: BTreeMap::new(),
        }
    }
}

impl TableBindings {
    fn clear_tables(&mut self) {
        self.tables = [None; 64];
        self.table_revisions = [None; 64];
    }

    fn clear_root_bindings(&mut self) {
        self.clear_tables();
        self.phoenix_v44_written.clear();
        self.root_constants.clear();
        self.root_cbvs.clear();
        self.root_srvs.clear();
    }

    fn root_constant_tint(&self) -> Option<[u8; 4]> {
        for vals in self.root_constants.values() {
            if vals.len() >= 4 {
                let f = [
                    f32::from_bits(vals[0]),
                    f32::from_bits(vals[1]),
                    f32::from_bits(vals[2]),
                    f32::from_bits(vals[3]),
                ];
                if f.iter().all(|x| x.is_finite()) {
                    return Some([
                        (f[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                        (f[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                        (f[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                        (f[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                    ]);
                }
            }
        }
        None
    }
}

/// A descriptor heap (`CBV_SRV_UAV` or `SAMPLER`, shader-visible or staging).
struct DescriptorHeap {
    handle: GraphicsHandle,
    /// The device that created this heap.
    device: GraphicsHandle,
    heap_type: DescriptorHeapType,
    shader_visible: bool,
    /// A validated guest range used as CPU descriptor handles, when requested.
    cpu_base: Option<u64>,
    /// First slot index of this heap's contiguous range in the shared
    /// shader-visible descriptor pool (capacity
    /// [`SHARED_DESCRIPTOR_POOL_SLOTS`]), assigned at creation by bump
    /// over the live ranges. `Some(base)` heaps mint GPU handles as
    /// `GPU_DESCRIPTOR_SPACE | (base + slot) * DESCRIPTOR_HANDLE_INCREMENT`
    /// and, unless `cpu_base` addresses them explicitly, CPU-synthetic
    /// handles as `(base + slot) * increment` — the shared index, with no
    /// heap ID in the handle, so a handle computed by arithmetic across
    /// heap ranges resolves through the shared space at bind. `None`
    /// keeps the heap's own `id << 32` space in both handle spaces
    /// (pool exhausted or CPU-range collision at creation; logged there).
    ///
    /// The bump is derived from live heaps only (no stored cursor on
    /// `GraphicsContext`): destroying a non-maximal heap leaves a hole
    /// that is never reused, while destroying the maximal heap lets the
    /// next heap reuse its range. A stale GPU handle naming the destroyed
    /// maximal heap could then alias the new heap's slot; recorded binds
    /// are additionally guarded by heap revision checks at the draw.
    range_base: Option<u32>,
    slots: DescriptorSlots,
    /// Monotonic count of descriptor writes and copies. A binding cache can
    /// compare this value with the revision it observed to detect a rewritten
    /// descriptor instead of reusing a stale host resource.
    revision: u64,
    /// Plain guest stores to this heap's guest-backed span
    /// (`[cpu_base, cpu_base + slots * 32)` for explicitly addressed
    /// heaps), counted by `note_guest_write` /
    /// `with_guest_write_epochs` and advanced by the draw-time
    /// re-mirror when it observes changed guest records. Descriptor
    /// heaps are not `GraphicsResource`s, so the resource epoch never
    /// covered them before this field; caches resolving heap contents
    /// key on `(heap handle, guest_write_epoch, revision)` instead.
    guest_write_epoch: u64,
    /// Last guest record bytes observed per slot by the draw-time
    /// re-mirror (submit_sync), for the slots it checks. Console guests
    /// copy view records into heaps with plain stores that no device
    /// call reports, so the host slot mirror alone cannot see them; the
    /// re-mirror compares live guest bytes against this map and
    /// re-resolves changed entries (verbatim-copy adoption from a
    /// mirrored source slot, else revision/epoch invalidation). Bounded
    /// by the re-mirror's checked set (head + bound-table entries); a
    /// device write to a slot drops its entry so the next draw re-learns
    /// the association.
    mirror_records: HashMap<usize, [u8; 32]>,
}

impl DescriptorHeap {
    /// Byte offset of this heap's pooled range in the shared descriptor
    /// space, or `None` for an own-space (fallback) heap.
    fn shared_byte_base(&self) -> Option<u64> {
        self.range_base
            .map(|base| u64::from(base) * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
    }

    /// The CPU-space base this heap's handles are minted from: its
    /// explicit guest `cpu_base` if it has one, else its pooled byte
    /// base, else its own `id << 32` synthetic space. Creation-time
    /// overlap checks compare these effective ranges in both directions.
    fn effective_cpu_base(&self) -> u64 {
        self.cpu_base
            .or_else(|| self.shared_byte_base())
            .unwrap_or(u64::from(self.handle.id) << 32)
    }

    /// Guest address of `slot`'s 32-byte record: the CPU handle value
    /// minted for this slot (`cpu_base + slot * increment` for explicitly
    /// addressed heaps, the pooled or own synthetic byte base otherwise).
    /// Whether that address is mapped in guest memory is the service
    /// layer's concern (synthetic ranges are mapped best-effort at heap
    /// creation in `heaps.rs`); this only computes the address.
    fn guest_slot_address(&self, slot: usize) -> Option<u64> {
        self.effective_cpu_base()
            .checked_add(slot as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
    }
}

impl GraphicsContext {
    /// `(guest address, 32-byte console record)` for the descriptor at
    /// `dest`, when it has a console encoding: a CBV (see
    /// [`Descriptor::console_cbv_record`]) or the narrow linear-RGBA8
    /// level-0 texture SRV `encode_console_srv_record` inverts (ordinary
    /// or placed backing, identical packing), or a
    /// resource-backed buffer SRV in the Xenora-private format of
    /// `encode_xenora_buffer_srv_record`. The
    /// graphics layer holds no
    /// guest memory, so the service layer that owns the calling guest
    /// thread's memory writes these bytes at `Create*View` time; until
    /// it does, a guest that copies the record out of this heap with
    /// plain stores copies whatever bytes were already there. Returns
    /// `None` for undecodable destinations and descriptors with no
    /// evidenced encoding, never invented bytes.
    pub(crate) fn descriptor_guest_record(
        &self,
        dest: CpuDescriptorHandle,
    ) -> Option<(u64, [u8; 32])> {
        let (handle, index) = self.decode_cpu_descriptor_handle(dest.0)?;
        let heap = self.descriptor_heap(handle).ok()?;
        let descriptor = heap.slots.get(index as usize)?;
        let record = match descriptor {
            Descriptor::Cbv { resource, .. } => {
                let base = self
                    .resources
                    .get(&resource)
                    .and_then(|res| res.guest_backing_addr);
                descriptor.console_cbv_record(base)?
            }
            Descriptor::Srv {
                resource,
                format,
                level,
            } => {
                // Only the parser's exact shape round-trips: RGBA8
                // (the sole Table-45 format code in-tree, ref crate
                // T_FORMAT_RGBA8_UNORM=56), level 0 (the parser always
                // yields level 0), a single-slice 2D surface. Identity
                // is by guest backing + extent + format, over both
                // backing stores the parser searches: ordinary
                // `resources` and placed entries in
                // `phoenix_v16_msaa` (wr114 slot100: placed 3840x2160
                // DXGI28 at 0x1c5d9a0000, whose record the guest copies
                // into its rotating arena verbatim).
                if !matches!(format, TextureFormat::Rgba8Unorm) || level != 0 {
                    return None;
                }
                if let Some(res) = self.resources.get(&resource) {
                    if res.desc.dimension != ResourceDimension::Texture2D
                        || !matches!(res.texture_format, Some(TextureFormat::Rgba8Unorm))
                    {
                        return None;
                    }
                    let width = u32::try_from(res.desc.width).ok()?;
                    encode_console_srv_record(res.guest_backing_addr?, width, res.desc.height)?
                } else if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
                    if entry.device != heap.device
                        || entry.desc.depth
                        || entry.desc.samples != 1
                        || u32::from_le_bytes(entry.desc.clear[..4].try_into().unwrap()) != 28
                    {
                        return None;
                    }
                    encode_console_srv_record(
                        entry.desc.base,
                        u32::try_from(entry.desc.width).ok()?,
                        u32::try_from(entry.desc.height).ok()?,
                    )?
                } else {
                    return None;
                }
            }
            // Xenora-private buffer-SRV records (see
            // `encode_xenora_buffer_srv_record`): resource-backed
            // buffer views only; sparse/non-owning variants carry no
            // resource to resolve and refuse below.
            Descriptor::RawBufferSrv {
                resource,
                _offset,
                _element_count,
            } => {
                let base = self
                    .resources
                    .get(&resource)
                    .and_then(|res| res.guest_backing_addr)?;
                encode_xenora_buffer_srv_record(
                    base,
                    _offset,
                    BUFFER_SRV_FORMAT_RAW,
                    4,
                    _element_count,
                    true,
                )?
            }
            Descriptor::R16UintBufferSrv {
                resource,
                _offset,
                _element_count,
            } => {
                let base = self
                    .resources
                    .get(&resource)
                    .and_then(|res| res.guest_backing_addr)?;
                encode_xenora_buffer_srv_record(
                    base,
                    _offset,
                    BUFFER_SRV_FORMAT_R16_UINT,
                    2,
                    _element_count,
                    false,
                )?
            }
            Descriptor::TypedBufferSrv { resource, format, _offset, _element_count } => {
                let base = self.resources.get(&resource)?.guest_backing_addr?;
                encode_xenora_buffer_srv_record(
                    base, _offset, typed_buffer_code(format)?,
                    typed_buffer_element_bytes(format)? as u32, _element_count, false,
                )?
            }
            Descriptor::R32UintBufferSrv {
                resource,
                _offset,
                _element_count,
            } => {
                let base = self
                    .resources
                    .get(&resource)
                    .and_then(|res| res.guest_backing_addr)?;
                encode_xenora_buffer_srv_record(
                    base,
                    _offset,
                    BUFFER_SRV_FORMAT_R32_UINT,
                    4,
                    _element_count,
                    false,
                )?
            }
            Descriptor::R8UintBufferSrv {
                resource,
                _offset,
                _element_count,
            } => {
                let base = self
                    .resources
                    .get(&resource)
                    .and_then(|res| res.guest_backing_addr)?;
                encode_xenora_buffer_srv_record(
                    base,
                    _offset,
                    BUFFER_SRV_FORMAT_R8_UINT,
                    1,
                    _element_count,
                    false,
                )?
            }
            // StructuredBufferSrv refuses: the landed parser admits
            // no format code beyond R8_UINT.
            _ => return None,
        };
        let address = heap.guest_slot_address(index as usize)?;
        Some((address, record))
    }

    /// Seed the draw-time re-mirror association for the descriptor just
    /// written at `dest` with its encoded console record, so the verbatim
    /// copy adoption (`descriptor_copy_source` in `submit_sync.rs`) can
    /// resolve a plain-store copy of this slot's record even when the
    /// source slot was never itself re-mirrored at a draw. Seeding does
    /// not write guest memory (this layer has none); adoption still
    /// verifies the source slot's live guest bytes read back equal to
    /// the record, so a seeded entry whose bytes were never published
    /// to guest memory can never lend its descriptor. Bounded like the
    /// re-mirror's per-heap learn cap (`MAX_MIRRORED_SLOTS` in
    /// `submit_sync.rs`): beyond it, new slots are left unseeded.
    pub(crate) fn seed_descriptor_guest_record(&mut self, dest: CpuDescriptorHandle) {
        let Some((_, record)) = self.descriptor_guest_record(dest) else {
            return;
        };
        let Some((handle, index)) = self.decode_cpu_descriptor_handle(dest.0) else {
            return;
        };
        let Some(heap) = self.descriptor_heaps.get_mut(&handle.id) else {
            return;
        };
        if heap.handle != handle {
            return;
        }
        if heap.mirror_records.len() >= 4096
            && !heap.mirror_records.contains_key(&(index as usize))
        {
            return;
        }
        heap.mirror_records.insert(index as usize, record);
        Self::mirror_index_insert(
            &mut self.descriptor_mirror_index,
            &record,
            handle.id,
            index as usize,
        );
    }
}

/// The texture a textured draw samples, as bound through its SRV table.
#[derive(Clone, Copy, Debug)]
pub struct TextureView<'a> {
    pub format: TextureFormat,
    pub width: u32,
    pub height: u32,
    /// The single level: tightly packed rows of texels or BC1 blocks.
    pub bytes: &'a [u8],
    /// Levels remaining in the source resource from
    /// [`TextureView::mip_level`] (at least one; an upper bound on the
    /// SRV's own level count, which the descriptor does not carry).
    /// The backend can declare this count on the uploaded texture so a
    /// sampler's LOD selects a coarser level instead of clamping every
    /// LOD above zero to the view's first level.
    pub mip_levels: u32,
    /// Guest mip level `bytes` was read from (zero for the base level).
    /// Together with [`TextureView::mip_levels`] this identifies one
    /// subresource of the source texture: a sampled-texture cache keys its
    /// entries on it so two levels of the same resource never evict or hit
    /// each other.
    pub mip_level: u32,
    /// Content hash `(hash_lo, hash_hi)` of `bytes` as computed by the
    /// loader's sampled-read staging (`GraphicsContext`'s
    /// `sampled_texture_content_hash`, byte-identical to the runner's
    /// copy — see the vector-pinning test in `textured_execute.rs`), so
    /// a backend cache key can use it instead of rehashing the whole
    /// level per frame. `Some` exactly when the bytes came through a
    /// hashed sampled read (film-classified textures always; other
    /// textures on their first read per present frame at the current
    /// guest-write epoch). `None` when the bytes were constructed
    /// outside that read (null SRV, PhoenixV17 MSAA sample arms,
    /// caller-built views): such callers hash locally or key without
    /// a hash.
    pub content_hash: Option<(u64, u64)>,
}

impl<'a> TextureView<'a> {
    /// The loader-computed content hash of `bytes`, when the sampled
    /// read that produced them computed one (see [`TextureView::content_hash`]).
    pub fn sampled_content_hash(&self) -> Option<(u64, u64)> {
        self.content_hash
    }
}

// Positions and texture coordinates returned together for one triangle.
type TexturedTriangleVertices = ([[f32; 4]; 3], [[f32; 4]; 3]);

/// One triangle that samples a bound texture in the pixel stage.
///
/// Each vertex supplies a float4 position and a float4 texture coordinate,
/// whose `xy` are the normalized `uv` the pixel stage samples at.
#[derive(Clone, Copy, Debug)]
pub struct TexturedDraw<'a> {
    pub positions: [[f32; 4]; 3],
    pub texcoords: [[f32; 4]; 3],
    pub viewport: (usize, usize),
    pub clear_color: [u8; 4],
    pub texture: TextureView<'a>,
    pub sampler: SamplerDesc,
}

/// Backend renderer for textured draws.
pub type TexturedBackendRenderer<'a> =
    dyn Fn(&TexturedDraw<'_>) -> Result<Vec<u8>, GraphicsError> + 'a;

/// Shared thread-safe textured backend renderer instance.
pub type SharedTexturedBackendRenderer =
    Arc<dyn Fn(&TexturedDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

/// Draw parameters passed to a guest-compiled RDNA2->MSL pipeline renderer.
pub struct Rdna2Draw<'a> {
    pub msl: &'a str,
    pub positions: [[f32; 4]; 3],
    pub texcoords: Option<[[f32; 4]; 3]>,
    pub viewport: (usize, usize),
    pub clear_color: [u8; 4],
    pub texture: Option<TextureView<'a>>,
    pub sampler: Option<SamplerDesc>,
}

/// Translated RDNA2 graphics pipeline metadata produced by `xenora-shader`.
#[derive(Clone, Debug)]
pub struct CompiledRdna2Pipeline {
    /// Interned MSL source, shared (not copied) when an entry is cloned
    /// into a pipelines snapshot; see `rdna2_pipelines_snapshot_arc`.
    pub msl: Arc<str>,
    pub uses_textures: bool,
    pub prepared: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// The exact descriptor `prepared` was built from, when the backend
    /// filled it. Presence means the prepared state is reconstructible:
    /// the loader may drop `prepared` at the present boundary (bounding
    /// retained Metal pipeline states) and the backend re-prepares from
    /// this descriptor on the next draw. Backends that cannot store a
    /// reconstructible descriptor leave this `None` and keep their
    /// prepared reference for the process life.
    pub prepared_desc: Option<xenora_metal::PreparedPipelineDesc>,
}

impl CompiledRdna2Pipeline {
    /// Whether `prepared` can be dropped and rebuilt from `prepared_desc`.
    pub fn can_reprepare(&self) -> bool {
        self.prepared_desc.is_some()
    }

    /// Drop the prepared reference if it can be re-prepared from the
    /// stored descriptor. Returns true when a reference was released.
    pub fn release_reconstructible_prepared(&mut self) -> bool {
        if self.can_reprepare() {
            self.prepared.take().is_some()
        } else {
            false
        }
    }
}

pub type Rdna2PipelineCompiler =
    Arc<dyn Fn(&[u8], &[u8]) -> Result<CompiledRdna2Pipeline, GraphicsError> + Send + Sync>;
pub type Rdna2PipelineRenderer =
    Arc<dyn Fn(&Rdna2Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

/// A vertex or constant buffer stream for an explicit-ABI draw.
///
/// `slot` is the Metal buffer index the shader's ABI declares. The bytes are
/// supplied by the caller; the runtime does not invent a console register
/// assignment for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiBufferStream {
    pub slot: u8,
    pub bytes: Vec<u8>,
}

/// One explicit-ABI triangle-list draw.
pub struct AbiGeometryDraw<'a> {
    pub msl: &'a str,
    pub abi: &'a GraphicsAbi,
    pub prepared: Option<&'a Arc<dyn std::any::Any + Send + Sync>>,
    pub vertex_buffers: &'a [AbiBufferStream],
    pub constant_buffers: &'a [AbiBufferStream],
    pub vertex_count: u32,
    pub instance_count: u32,
    pub viewport: (usize, usize),
    pub clear_color: [u8; 4],
    pub initial_pixels: Option<&'a [u8]>,
    pub texture: Option<TextureView<'a>>,
    pub sampler: Option<SamplerDesc>,
}

/// Compiler for guest native code with explicit ABI metadata.
// PHOENIX_V43_STAGE_ABI
pub type PhoenixV43StageCompiler = Arc<
    dyn Fn(&[u8], &[u8], &GraphicsAbi, &GraphicsAbi) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;

pub type Rdna2AbiPipelineCompiler = Arc<
    dyn Fn(&[u8], &[u8], &GraphicsAbi) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;

/// Prepares a translated pipeline descriptor into the opaque prepared state a
/// draw backend consumes (`CompiledRdna2Pipeline::prepared`).
///
/// Installed by the runner so the PSO prewarm worker can run the Metal pipeline
/// build that would otherwise happen on the first draw. The descriptor is the
/// exact one stored in the pipeline registry entry, so a state prepared here is
/// interchangeable with one the draw path builds from the same descriptor.
/// `None` (the default, and every headless test) means nothing can be prepared
/// ahead of time and the draw path prepares as before.
pub type PipelinePrepareBackend = Arc<
    dyn Fn(
            &xenora_metal::PreparedPipelineDesc,
        ) -> Result<Arc<dyn std::any::Any + Send + Sync>, GraphicsError>
        + Send
        + Sync,
>;
/// Renderer for an explicit-ABI triangle-list draw.
pub type Rdna2GeometryRenderer =
    Arc<dyn Fn(&AbiGeometryDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

// Native root records identify root slot and register, not register space.
// Resolve space from the actual signature and preserve it at draw time.
fn phoenix_v36_2_root_space(binding: &Binding, expected: u32) -> Option<u32> {
    match binding {
        Binding::Descriptor {
            kind: 3,
            register,
            space,
            ..
        } if *register == expected && matches!(*space, 0 | 3) => Some(*space),
        _ => None,
    }
}
#[cfg(test)]
#[test]
fn phoenix_v36_2_root_identity() {
    let mk = |kind, register, space| Binding::Descriptor {
        kind,
        register,
        space,
        flags: 0,
    };
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 0, 0), 0), Some(0));
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 0, 3), 0), Some(3));
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 1, 3), 0), None);
    assert_eq!(phoenix_v36_2_root_space(&mk(2, 0, 3), 0), None);
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 0, 7), 0), None);
}

#[test]
fn guest_write_epoch_bumps_only_on_backing_overlap() {
    fn resource(backing: Option<u64>, len: usize) -> GraphicsResource {
        GraphicsResource {
            handle: GraphicsHandle {
                id: 7,
                generation: 1,
            },
            device: GraphicsHandle {
                id: 1,
                generation: 1,
            },
            desc: ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: 4,
                height: 4,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            state: ResourceStates::COMMON,
            guest_backing_addr: backing,
            guest_borrowed: false,
            data: vec![0; len],
            shadow_len: len as u64,
            texture_format: Some(TextureFormat::Rgba8Unorm),
            rendered_epoch: 0,
            guest_write_epoch: 0,
            phoenix_v36_4_clear_epoch: 0,
            presented_epoch: 0,
            presented_guest_epoch: 0,
            draw_count_since_present: 0,
            explicit_clear_since_present: false,
            last_submitted_ns: 0,
            last_gpu_completed_ns: 0,
            dxgi_format: DXGI_FORMAT_R8G8B8A8_UNORM,
        }
    }
    // Fully inside, and straddling each edge of, the span [0x1000, 0x1010).
    let mut r = resource(Some(0x1000), 16);
    assert!(r.note_guest_write(0x1004, 4));
    assert!(r.note_guest_write(0x0ff8, 16));
    assert!(r.note_guest_write(0x1008, 16));
    assert_eq!(r.guest_write_epoch, 3);
    // Adjacent/disjoint, zero-length, and overflowing writes do not bump.
    assert!(!r.note_guest_write(0x1010, 4));
    assert!(!r.note_guest_write(0x0ff0, 16));
    assert!(!r.note_guest_write(0x1000, 0));
    assert!(!r.note_guest_write(u64::MAX - 2, 16));
    assert_eq!(r.guest_write_epoch, 3);
    // Unbacked and empty resources never bump.
    assert!(!resource(None, 16).note_guest_write(0x1000, 16));
    assert!(!resource(Some(0x1000), 0).note_guest_write(0x0ff8, 16));
    // A saturated epoch stays put under further bumps.
    let mut saturated = resource(Some(0x1000), 16);
    saturated.guest_write_epoch = u64::MAX;
    assert!(saturated.note_guest_write(0x1000, 4));
    assert_eq!(saturated.bump_guest_write_epoch(), u64::MAX);

    // The context hook bumps only overlapping live resources.
    let mut g = GraphicsContext::new();
    g.resources.insert(
        GraphicsHandle {
            id: 11,
            generation: 1,
        },
        resource(Some(0x1000), 16),
    );
    g.resources.insert(
        GraphicsHandle {
            id: 12,
            generation: 1,
        },
        resource(Some(0x2000), 16),
    );
    let bumped = g.note_guest_write(0x1008, 4);
    assert_eq!(
        bumped,
        vec![GraphicsHandle {
            id: 11,
            generation: 1
        }]
    );
    assert_eq!(
        g.guest_write_epoch(GraphicsHandle {
            id: 11,
            generation: 1
        }),
        Some(1)
    );
    assert_eq!(
        g.guest_write_epoch(GraphicsHandle {
            id: 12,
            generation: 1
        }),
        Some(0)
    );
    assert_eq!(g.guest_write_epoch(GraphicsHandle::NULL), None);
}

#[derive(Clone, Debug)]
struct PhoenixV36GraphicsPlan {
    pixel_code: Arc<[u8]>,
    attachments: Arc<[(u32, [u8; 8])]>,
    code: Vec<u8>,
    stage: xenora_shader::phoenix_v36_graphics::Stage,
    root_signature: GraphicsHandle,
    root_slot: u8,
    register: u32,
    register_space: u32,
    color_format: u32,
    additional_formats: Vec<u32>,
    depth_format: u32,
    depth_state: [u32; 2],
    stencil_state: [u32; 7],
    topology: xenora_shader::phoenix_v36_graphics::Topology,
}

/// Draw contract for the opt-in V36 vertex-pulling renderer.
pub struct PhoenixV36GraphicsDraw<'a> {
    pub additional: &'a [&'a [u8]],
    /// Includes the registry generation, so a reused slot cannot match a stale draw.
    pub target_handle: GraphicsHandle,
    /// Live prepared pipeline state, or `None` when the loader released
    /// it at a present boundary because `prepared_desc` can rebuild it.
    pub prepared: Option<&'a Arc<dyn std::any::Any + Send + Sync>>,
    /// Descriptor the prepared state was built from; the backend
    /// re-prepares from it when `prepared` is `None`.
    pub prepared_desc: Option<&'a xenora_metal::PreparedPipelineDesc>,
    pub root_packet: &'a [u8],
    pub indices: Option<&'a [u32]>,
    pub vertex_count: u32,
    pub viewport: (usize, usize),
    pub color_format: u32,
    pub depth: Option<&'a PhoenixV16MsaaToken>,
    pub depth_state: [u32; 2],
    pub stencil_state: [u32; 7],
    pub stencil_reference: u32,
    pub blend_factor: [f32; 4],
    /// Sample/quad mask recorded by console list slot 142. `u64::MAX`
    /// (all samples enabled) is the default. Recorded and carried to the
    /// draw here; applying it via a killed-pixel pipeline variant is
    /// future work and is not yet done by any renderer.
    pub quad_mask: u64,
    /// Retained target token to render into directly (no initial upload,
    /// no readback); `None` keeps the bytes-in/bytes-out renderer path.
    pub retained_target: Option<&'a PhoenixV16MsaaToken>,
    /// Depth bounds recorded by console list slot 70/68. Carried to the
    /// draw here; Metal applies depth bounds at pipeline-descriptor
    /// level, so no renderer applies this dynamic state yet.
    pub depth_bounds: (f32, f32),
    pub clear_color: [u8; 4],
    pub initial_pixels: Option<&'a [u8]>,
}
type PhoenixV366Compiler = Arc<
    dyn Fn(
            &[u8],
            &[u8],
            &[(u32, [u8; 8])],
            u32,
            xenora_shader::phoenix_v36_graphics::Topology,
        ) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;
type PhoenixV366ColorClear =
    Arc<dyn Fn(u32, [usize; 2], [f32; 4]) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;
type PhoenixV36GraphicsRenderer =
    Arc<dyn Fn(&PhoenixV36GraphicsDraw<'_>) -> Result<Vec<Vec<u8>>, GraphicsError> + Send + Sync>;

#[derive(Clone, Debug)]
struct Rdna2PipelineEntry<C = Arc<CompiledRdna2Pipeline>> {
    phoenix_v44: Option<PhoenixV44Plan>,
    phoenix_v36_graphics: Option<PhoenixV36GraphicsPlan>,
    phoenix_v27_roots: Option<Vec<PhoenixV27StageRoots>>,
    device: GraphicsHandle,
    compiled: Option<C>,
    /// Present only for a pipeline created with explicit ABI metadata.
    abi: Option<GraphicsAbi>,
}

/// Primitive Draw Command recorded in a Command List.
#[derive(Clone, Debug)]
pub enum GraphicsCommand {
    BuildAccelerationStructures(Arc<ray_build::Batch>),
    // V30: console memory synchronization in the ordered guest executor.
    PhoenixV30WaitValue {
        address: u64,
        width: u8,
        comparison: u32,
        value: u64,
        mask: u64,
    },
    PhoenixV30WriteValue {
        address: u64,
        width: u8,
        value: u64,
    },
    PhoenixV33bTimestamp {
        address: u64,
        width: u8,
    },
    PhoenixV18AttachmentClear {
        target: GraphicsHandle,
        clear: PhoenixV18Clear,
    },
    PhoenixV368DepthTarget {
        depth: Option<GraphicsHandle>,
    },
    PhoenixV371StencilRef {
        reference: u32,
    },
    PhoenixV372BlendFactor {
        factor: [f32; 4],
    },
    PhoenixV373QuadMask {
        mask: u64,
    },
    PhoenixV374DepthBounds {
        min: f32,
        max: f32,
    },
    PhoenixV368Resolve {
        dst: GraphicsHandle,
        src: GraphicsHandle,
    },
    PhoenixV366ColorClear {
        target: GraphicsHandle,
        color: [f32; 4],
    },
    SetProvisionedDxilPipeline {
        id: u32,
    },
    SetRdna2Pipeline {
        pipeline: GraphicsHandle,
    },
    SetProvisionedDxilRoot,
    SetProvisionedDxilTarget {
        target: GraphicsHandle,
    },
    SetProvisionedDxilTopology,
    /// Console command-list primitive topology (4 triangle list,
    /// 5 triangle strip, 6 triangle fan, 17 rectangles, 18 line loop,
    /// 19 quads, 20 quad strip). Recorded by
    /// `cmd_set_primitive_topology`; execution tracks the latest value
    /// as list state. Only topology 5 changes draw handling (strip
    /// expansion at staging); the rest execute as triangle lists.
    SetPrimitiveTopology {
        topology: u32,
    },
    DrawProvisionedDxilTriangle,
    ResourceBarrier {
        resource: GraphicsHandle,
        before: ResourceStates,
        after: ResourceStates,
    },
    UavBarrier {
        resource: Option<GraphicsHandle>,
    },
    SetRenderTargets {
        additional: [Option<GraphicsHandle>; 7],
        color_target: Option<GraphicsHandle>,
        clear_color: [u8; 4],
    },
    /// `ClearRenderTargetView` with no rectangles: fill the whole target
    /// with one colour when the command is reached.
    ClearRenderTarget {
        target: GraphicsHandle,
        color: [u8; 4],
    },
    SetViewport {
        width: usize,
        height: usize,
    },
    /// `RSSetScissorRects` with one rectangle; a later one replaces it.
    SetScissorRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    },
    SetVertexBuffer {
        resource: GraphicsHandle,
        offset: usize,
        stride: usize,
    },
    /// `CopyBufferRegion`: copy bytes from one buffer into another.
    CopyBufferRegion {
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
    },
    /// `CopyResource`: copy a whole resource into another one.
    CopyResource {
        dst: GraphicsHandle,
        src: GraphicsHandle,
    },
    DrawInstanced {
        vertex_count_per_instance: u32,
        instance_count: u32,
        start_vertex_location: u32,
        start_instance_location: u32,
    },
    SetIndexBuffer {
        resource: GraphicsHandle,
        offset: usize,
        format: IndexFormat,
    },
    ClearIndexBuffer,
    DrawIndexedInstanced {
        index_count_per_instance: u32,
        instance_count: u32,
        start_index_location: u32,
        base_vertex_location: i32,
        start_instance_location: u32,
    },
    /// `Dispatch`: run `pipeline`'s compute program over a grid of
    /// `group_count_x` × `group_count_y` × `group_count_z` thread groups.
    /// Recording only for now: no execution arm exists yet, so submitting a
    /// list containing a `Dispatch` fails at execution with
    /// `GraphicsError::Unsupported` instead of dropping the work silently.
    /// Root signature, descriptor heaps and tables are not captured here;
    /// like `DrawInstanced`, they remain execution-time bound state set by
    /// the preceding `Set*` commands in the same list.
    Dispatch {
        pipeline: GraphicsHandle,
        group_count_x: u32,
        group_count_y: u32,
        group_count_z: u32,
    },
    /// `ExecuteIndirect` (COM slots 59 desktop / 61 newer console):
    /// the guest's call recorded verbatim. `signature` is the validated
    /// single-argument descriptor `[stride, kind, node]` exactly as
    /// `CreateCommandSignature` stored it (kinds 0 draw, 1 indexed draw,
    /// 2 dispatch, 10 dispatch mesh, 105 console dispatch).
    /// `arg_buffer`/`count_buffer` are the resolved buffer resources
    /// (never their bytes): argument and count records may be written
    /// by earlier GPU work, so they are read only at execution, in list
    /// order after this list's queue waits and every preceding command
    /// have applied (see `phoenix_v36_apply_execute_indirect`).
    /// `bound_pipeline_snapshot` is the last pipeline bind recorded
    /// before this call (`None` when none, or a provisioned-DXIL bind
    /// was latest), mirroring `cmd_dispatch_with_bound_pipeline`.
    /// `flags` is carried verbatim (0 from the verified slots 59/61
    /// COM ABI, which has no flags argument); a nonzero value is a
    /// loud counted drop at execution, never silently ignored.
    ExecuteIndirect {
        signature: [u32; 3],
        max_count: u32,
        arg_buffer: GraphicsHandle,
        arg_offset: u64,
        count_buffer: Option<(GraphicsHandle, u64)>,
        flags: u32,
        bound_pipeline_snapshot: Option<GraphicsHandle>,
    },
    /// Draw a triangle list through a pipeline created with explicit ABI
    /// metadata. The caller supplies the exact buffer streams the ABI names.
    DrawAbiGeometry {
        pipeline: GraphicsHandle,
        vertex_buffers: Vec<AbiBufferStream>,
        constant_buffers: Vec<AbiBufferStream>,
        vertex_count: u32,
    },
    /// `SetDescriptorHeaps`: at most one heap of each type.
    SetDescriptorHeaps {
        heaps: Vec<GraphicsHandle>,
    },
    /// `SetGraphicsRootSignature`; it clears every bound table.
    SetGraphicsRootSignature {
        root_signature: GraphicsHandle,
    },
    /// `SetGraphicsRootDescriptorTable`.
    SetGraphicsRootDescriptorTable {
        root_parameter_index: u32,
        base: GpuDescriptorHandle,
    },
    /// `SetGraphicsRoot32BitConstant` / `SetGraphicsRoot32BitConstants`.
    SetGraphicsRoot32BitConstants {
        root_parameter_index: u32,
        dest_offset: u32,
        values: Vec<u32>,
    },
    /// `SetGraphicsRootConstantBufferView`.
    SetGraphicsRootConstantBufferView {
        root_parameter_index: u32,
        buffer_location: u64,
    },
    /// `SetGraphicsRootShaderResourceView`.
    SetGraphicsRootShaderResourceView {
        root_parameter_index: u32,
        buffer_location: u64,
    },
    /// Upload one mip level from a staging upload buffer into a Texture2D.
    CopyBufferToTextureMip {
        dst: GraphicsHandle,
        dst_mip: u32,
        src: GraphicsHandle,
        src_offset: u64,
        row_pitch: u32,
    },
}

/// Command List in recording or closed state.
pub struct GraphicsCommandList {
    pub handle: GraphicsHandle,
    /// The device that created this command list.
    pub device: GraphicsHandle,
    /// The command allocator this list was created from.
    pub allocator: GraphicsHandle,
    pub list_type: CommandListType,
    pub is_recording: bool,
    pub commands: Vec<GraphicsCommand>,
}

/// Command Allocator tracking command recording buffers.
pub struct GraphicsCommandAllocator {
    pub handle: GraphicsHandle,
    /// The device that created this allocator.
    pub device: GraphicsHandle,
    pub list_type: CommandListType,
    pub is_reset: bool,
}

// PHOENIX_FIRST_LIGHT_V33: only memory operations can be resumed without
// reconstructing the renderer's local pipeline state. Keep the list alive.
#[derive(Clone, Copy, Debug)]
enum PhoenixV33Job {
    List { list: GraphicsHandle, next: usize },
    Wait { fence: GraphicsHandle, value: u64 },
    Signal { fence: GraphicsHandle, value: u64 },
}

/// PHOENIX_V36_MIXED_QUEUE: cooperative job for a queue that can suspend on
/// an unmet memory wait and resume full graphics lists. A list job carries a
/// persistent execution cursor plus the renderer-local bound state, so a
/// resumed list continues exactly where it blocked and never replays a
/// completed command.
#[derive(Clone, Debug)]
enum PhoenixV36Job {
    List {
        list: GraphicsHandle,
        next: usize,
        state: Option<PhoenixV36ExecState>,
    },
    Wait {
        fence: GraphicsHandle,
        value: u64,
    },
    Signal {
        fence: GraphicsHandle,
        value: u64,
    },
}

/// Renderer-local bound state for one executing command list. V36 suspends
/// between commands and must preserve every binding across suspension.
#[derive(Clone, Debug)]
struct PhoenixV36ExecState {
    viewport: (usize, usize),
    scissor: Option<(i32, i32, i32, i32)>,
    clear_color: [u8; 4],
    additional: [Option<GraphicsHandle>; 7],
    target_handle: Option<GraphicsHandle>,
    depth_target: Option<GraphicsHandle>,
    stencil_reference: u32,
    blend_factor: [f32; 4],
    quad_mask: u64,
    depth_bounds: (f32, f32),
    /// Depth token synthesized for a draw whose pipeline declares a depth
    /// format but the guest bound no DSV; cached per list execution by
    /// (width, height). Token only — no guest resource entry is created.
    synth_depth: Option<(PhoenixV16MsaaToken, (usize, usize))>,
    vertex_resource: Option<GraphicsHandle>,
    vertex_offset: usize,
    vertex_stride: usize,
    index_buffer: Option<(GraphicsHandle, usize, IndexFormat)>,
    rendered_output: Option<((usize, usize), Vec<u8>)>,
    explicit_clears: std::collections::HashSet<GraphicsHandle>,
    color_draws: std::collections::HashMap<GraphicsHandle, usize>,
    multi_draw_count: usize,
    pending_clear: bool,
    draw_count: usize,
    phoenix_v18_attachment_work: bool,
    bindings: TableBindings,
    dxil_id: Option<u32>,
    dxil_root: bool,
    dxil_target: Option<GraphicsHandle>,
    dxil_triangle: bool,
    /// Latest console list topology (4 until a `SetPrimitiveTopology`
    /// command applies, preserving the historical triangle-list
    /// default for lists that never set one). 5 selects triangle-strip
    /// expansion at draw staging.
    primitive_topology: u32,
    active_rdna2_pipeline: Option<GraphicsHandle>,
}

impl PhoenixV36ExecState {
    fn new() -> Self {
        Self {
            viewport: (4, 3),
            scissor: None,
            clear_color: [0, 0, 0, 255],
            additional: [None; 7],
            target_handle: None,
            depth_target: None,
            stencil_reference: 0,
            // D3D12 default blend factor used by BLEND_FACTOR before any
            // OMSetBlendFactor call.
            blend_factor: [1.0; 4],
            // All samples enabled until slot 142 records otherwise; this
            // matches the measured PE call (rdx = u64::MAX).
            quad_mask: u64::MAX,
            depth_bounds: (0.0, 1.0),
            synth_depth: None,
            vertex_resource: None,
            vertex_offset: 0,
            vertex_stride: 0,
            index_buffer: None,
            rendered_output: None,
            explicit_clears: Default::default(),
            color_draws: Default::default(),
            multi_draw_count: 0,
            pending_clear: false,
            draw_count: 0,
            phoenix_v18_attachment_work: false,
            bindings: TableBindings::default(),
            dxil_id: None,
            dxil_root: false,
            dxil_target: None,
            dxil_triangle: false,
            primitive_topology: 4,
            active_rdna2_pipeline: None,
        }
    }
}

/// Everything one command application needs besides the executor itself and
/// the per-list state. Rebuilt per step so the cooperative scheduler never
/// holds a borrow of the context across suspension.
struct PhoenixV36ExecCtx<'a> {
    queue: GraphicsHandle,
    list: GraphicsHandle,
    device: GraphicsHandle,
    list_type: CommandListType,
    memory_access: PhoenixV27Memory<'a>,
    backend_renderer: Option<&'a BackendRenderer<'a>>,
    textured_renderer: Option<&'a TexturedBackendRenderer<'a>>,
    backend_id: GraphicsBackendId,
    rdna2_backend: Option<Rdna2PipelineRenderer>,
    rdna2_geometry_backend: Option<Rdna2GeometryRenderer>,
    rdna2_pipelines_snapshot: Arc<PipelineMap>,
}

/// Matches the cooperative queue capacity. Validate a whole batch before admission.
pub(crate) const MAX_SUBMISSION_LISTS: usize = 4096;

/// Command Queue for command list submission and execution.
pub struct GraphicsCommandQueue {
    pub handle: GraphicsHandle,
    /// The device that created this queue.
    pub device: GraphicsHandle,
    pub list_type: CommandListType,
    pub submitted_lists: Vec<GraphicsHandle>,
    // Accepted guest submissions since the last trailing queue signal.
    sent_lists: std::collections::HashSet<GraphicsHandle>,
    failed_signal_lists: std::collections::HashSet<GraphicsHandle>,
    fence_waits: Vec<(GraphicsHandle, u64)>,
    /// Ordinary-path queue signals recorded behind unmet fence waits, in
    /// submission order. A signal behind a wait is legal queueing, not an
    /// error: it is held here and applied once the waits ahead of it are
    /// satisfied (checked on later signals, executes and presents).
    pending_signals: std::collections::VecDeque<(GraphicsHandle, u64)>,
    phoenix_v33_jobs: std::collections::VecDeque<PhoenixV33Job>,
    phoenix_v33_failed: bool,
    /// V36 mixed-command cooperative jobs. Enabled with
    /// `XENORA_PHOENIX_V36_MIXED_QUEUE=1`; a list job suspends on an unmet
    /// memory wait and resumes from its persistent cursor with its bound
    /// state intact.
    phoenix_v36_jobs: std::collections::VecDeque<PhoenixV36Job>,
    phoenix_v36_failed: bool,
    /// Submissions that were started but not retired. The synchronous executor
    /// retires one when `execute_command_list` returns successfully; a failed
    /// submission stays here until its list is reset, because the executor
    /// cannot prove that no partial work is outstanding.
    in_flight: Vec<InFlightSubmission>,
    /// Successful submissions retired by the synchronous executor. This is
    /// not GPU-fence retirement and never advances asynchronously.
    retired_submissions: u64,
    /// Total command-list submissions accepted onto this queue.
    submitted_submissions: u64,
    /// Submissions whose GPU work is known to have completed.
    gpu_completed_submissions: u64,
    /// Monotonic timestamp (ns) when the latest GPU completion was observed.
    last_completed_ns: u64,
}

/// Queue submission vs GPU completion progress counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueCompletionStats {
    pub submitted: u64,
    pub retired: u64,
    pub gpu_completed: u64,
    pub last_completed_ns: u64,
}

/// One submission whose GPU ownership is still attributed to the queue.
struct InFlightSubmission {
    list: GraphicsHandle,
    /// Resources recorded by the list at submission time.
    resources: Vec<GraphicsHandle>,
}

/// How a live resource is referenced, split by the kind of reference rather
/// than collapsed into one count.
///
/// A recorded reference is a command in a recording or closed command list.
/// A descriptor reference is a shader resource view in a descriptor heap.
/// A mapping reference is a guest GPU virtual address range. `in_flight` is a
/// submission that has started but not retired; in the synchronous executor
/// it is nonzero only after a failed submission, until that list is reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceReferences {
    pub recorded: usize,
    pub descriptors: usize,
    pub mappings: usize,
    pub in_flight: usize,
}

impl ResourceReferences {
    pub fn total(&self) -> usize {
        self.recorded + self.descriptors + self.mappings + self.in_flight
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// A native fence operation. The adapter returns the completed value it
/// observed. Queue signals and waits are encoded on the GPU. A host wait
/// that reaches its deadline returns the last observed value.
#[derive(Clone, Copy, Debug)]
pub enum FenceOperation {
    CompletedValue,
    Signal(u64),
    QueueWait { value: u64, timeout: Duration },
    HostWait { value: u64, timeout: Duration },
}

pub type NativeFence = Box<dyn Fn(FenceOperation) -> Result<u64, GraphicsError> + Send + Sync>;
type NativeFenceFactory = Box<dyn Fn(u64) -> Result<NativeFence, GraphicsError> + Send + Sync>;

struct GraphicsFence {
    device: GraphicsHandle,
    // The software model executes serially, so a submitted signal has already
    // completed. The native adapter reads its own shared event.
    last_signal: u64,
    native: Option<NativeFence>,
    completed_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingFenceEvent {
    fence: GraphicsHandle,
    value: u64,
    event: u64,
}

/// An explicitly registered queue completion event.
///
/// `target` is the queue's submitted-list count at registration and the
/// event becomes ready once the queue has retired that many lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingQueueCompletion {
    queue: GraphicsHandle,
    target: u64,
    event: u64,
}

impl GraphicsFence {
    fn completed_value(&self) -> Result<u64, GraphicsError> {
        match &self.native {
            Some(native) => native(FenceOperation::CompletedValue),
            None => Ok(self.last_signal),
        }
    }
}

/// Custom backend renderer signature for testing or Metal dispatch.
pub type BackendRenderer<'a> =
    dyn Fn(&[[f32; 4]; 3], (usize, usize), [u8; 4]) -> Result<Vec<u8>, GraphicsError> + 'a;

/// Shared thread-safe backend renderer instance.
pub type SharedBackendRenderer = Arc<
    dyn Fn(&[[f32; 4]; 3], (usize, usize), [u8; 4]) -> Result<Vec<u8>, GraphicsError> + Send + Sync,
>;

/// Frame presentation capture holding the last presented frame.
#[derive(Clone, Debug, Default)]
pub struct FramePresentation {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    pub frame_index: u64,
    /// The number of draws the last executed command list performed.
    pub draw_count: usize,
    pub backend: Option<GraphicsBackendId>,
}

/// Optional native presentation callback invoked on explicit swapchain Present.
pub type NativePresenter =
    Box<dyn Fn(&[u8], usize, usize, u64) -> Result<(), GraphicsError> + Send + Sync>;

type ResourcePresenter = Box<
    dyn Fn(&[u8], usize, usize, u64, Option<GraphicsHandle>) -> Result<(), GraphicsError>
        + Send
        + Sync,
>;

/// Parameters of a DXGI swapchain managed by [`GraphicsContext`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapChainDesc {
    pub queue: GraphicsHandle,
    pub device: GraphicsHandle,
    pub hwnd: u64,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub buffer_count: u32,
    pub swap_effect: u32,
    pub flags: u32,
}

#[derive(Clone, Debug)]
struct SwapChainInstance {
    desc: SwapChainDesc,
    buffers: Vec<GraphicsHandle>,
    current_index: usize,
    present_count: u32,
}

/// Record of an explicitly presented, GPU-completed, genuinely drawn frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapChainPresentedFrame {
    pub swapchain_id: u32,
    pub buffer_index: u32,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    pub pixel_sha256: [u8; 32],
    pub present_sequence: u64,
    pub draw_count: usize,
    pub submitted_ns: u64,
    pub gpu_completed_ns: u64,
    pub presented_ns: u64,
    pub backend: GraphicsBackendId,
}

/// One explicit guest GPU virtual address reservation. The address is an
/// opaque guest identifier: it is never dereferenced or converted to a host
/// pointer. The layout is chosen by the caller, not inferred from an Xbox
/// address map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GpuAddressRange {
    device: GraphicsHandle,
    base: u64,
    size: u64,
    /// The resource and its byte offset that occupy this reservation.
    mapped: Option<(GraphicsHandle, u64)>,
}

/// Bounded guest GPU virtual address reservations and resource mappings.
///
/// This is a neutral address-space model with no claim about the Xbox GPU
/// page-table layout. A caller reserves a nonzero, 4-byte-aligned range, maps
/// a committed resource into it, and translates a guest address back to that
/// resource plus an offset. Overlaps, unmapped translations, resource
/// destruction while mapped and device destruction with live ranges are
/// explicit errors.
#[derive(Default)]
struct GpuAddressSpace {
    ranges: BTreeMap<u64, GpuAddressRange>,
}

#[test]
fn batch_unmap_validates_before_mutation() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let plane = g.create_committed_texture2d(device, 2, 2, 28, ResourceStates::COMMON, None).unwrap();
    for base in [0x1000, 0x1010] {
        g.reserve_gpu_address(device, base, 16).unwrap();
        g.map_gpu_address(device, base, 16, plane, 0).unwrap();
    }
    assert_eq!(g.reserve_gpu_address(device, 0xffc, 8), Err(GraphicsError::GpuAddressConflict));
    assert!(g.translate_gpu_address(device, 0x100c, 8).is_err());
    let version = g.range_table_version();
    for bases in [[0x1000, 0x1000], [0x1010, 0x1020]] {
        assert!(g.unmap_gpu_addresses(device, &bases).is_err());
        assert_eq!(g.range_table_version(), version);
    }
    g.unmap_gpu_addresses(device, &[0x1010, 0x1000]).unwrap();
    assert_eq!(g.range_table_version(), version + 1);
    for base in [0x1000, 0x1010] {
        g.release_gpu_address(device, base).unwrap();
    }
}

impl GpuAddressSpace {
    fn checked_range(base: u64, size: u64) -> Result<(u64, u64), GraphicsError> {
        if base == 0 || !base.is_multiple_of(GPU_ADDRESS_ALIGNMENT) || size == 0 {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let end = base
            .checked_add(size)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        Ok((base, end))
    }

    fn overlaps(&self, base: u64, end: u64) -> bool {
        // Reservations are disjoint; only the last start below end can intersect.
        self.ranges
            .range(..end)
            .next_back()
            .is_some_and(|(_, range)| base < range.base + range.size)
    }

    fn reserve(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
    ) -> Result<(), GraphicsError> {
        let (base, end) = Self::checked_range(base, size)?;
        if self.overlaps(base, end) {
            return Err(GraphicsError::GpuAddressConflict);
        }
        self.ranges.insert(
            base,
            GpuAddressRange {
                device,
                base,
                size,
                mapped: None,
            },
        );
        Ok(())
    }

    fn map(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
        resource: GraphicsHandle,
        offset: u64,
        resource_len: u64,
    ) -> Result<(), GraphicsError> {
        let (_base, _end) = Self::checked_range(base, size)?;
        if !offset.is_multiple_of(GPU_ADDRESS_ALIGNMENT)
            || offset
                .checked_add(size)
                .is_none_or(|mapped_end| mapped_end > resource_len)
        {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let range = self
            .ranges
            .get_mut(&base)
            .filter(|range| range.device == device && range.size == size)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        if range.mapped.is_some() {
            return Err(GraphicsError::GpuAddressConflict);
        }
        range.mapped = Some((resource, offset));
        Ok(())
    }

    fn unmap(&mut self, device: GraphicsHandle, base: u64) -> Result<(), GraphicsError> {
        let range = self
            .ranges
            .get_mut(&base)
            .filter(|range| range.device == device)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        if range.mapped.take().is_none() {
            return Err(GraphicsError::GpuAddressNotMapped);
        }
        Ok(())
    }

    fn release(&mut self, device: GraphicsHandle, base: u64) -> Result<(), GraphicsError> {
        let range = self
            .ranges
            .get(&base)
            .filter(|range| range.device == device)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        if range.mapped.is_some() {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.ranges.remove(&base);
        Ok(())
    }

    fn translate(
        &self,
        device: GraphicsHandle,
        address: u64,
        len: u64,
    ) -> Result<(GraphicsHandle, usize), GraphicsError> {
        if len == 0 {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let end = address
            .checked_add(len)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        let range = self
            .ranges
            .range(..=address)
            .next_back()
            .map(|(_, range)| range)
            .filter(|range| range.device == device && end <= range.base + range.size)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        let (resource, offset) = range.mapped.ok_or(GraphicsError::GpuAddressNotMapped)?;
        let relative =
            usize::try_from(address - range.base).map_err(|_| GraphicsError::InvalidGpuAddress)?;
        let offset = usize::try_from(offset).map_err(|_| GraphicsError::InvalidGpuAddress)?;
        let offset = offset
            .checked_add(relative)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        Ok((resource, offset))
    }

    fn contains_resource(&self, resource: GraphicsHandle) -> bool {
        self.ranges
            .values()
            .any(|range| range.mapped.is_some_and(|(mapped, _)| mapped == resource))
    }

    fn has_device(&self, device: GraphicsHandle) -> bool {
        self.ranges.values().any(|range| range.device == device)
    }
}

const GPU_ADDRESS_ALIGNMENT: u64 = 4;

/// Central Graphics Context maintaining guest-visible objects and mapping them to Metal.
type ProvisionedDxilRender =
    Arc<dyn Fn(u32, (usize, usize), &[u8]) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;
struct ProvisionedDxil {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    render: ProvisionedDxilRender,
}

pub type PhoenixV16MsaaToken = Arc<dyn std::any::Any + Send + Sync>;
#[derive(Clone, Copy, Debug)]
pub struct PhoenixV16MsaaDesc {
    pub base: u64,
    pub bytes: u64,
    pub width: usize,
    pub height: usize,
    pub samples: usize,
    pub mip_levels: u32,
    pub depth: bool,
    pub clear: [u8; 20],
}
type PhoenixV16MsaaFactory = Arc<
    dyn Fn(
            PhoenixV16MsaaDesc,
            Option<&PhoenixV16MsaaToken>,
        ) -> Result<PhoenixV16MsaaToken, GraphicsError>
        + Send
        + Sync,
>;
struct PhoenixV16MsaaEntry {
    device: GraphicsHandle,
    desc: PhoenixV16MsaaDesc,
    token: PhoenixV16MsaaToken,
    state: ResourceStates,
    phoenix_v368_clear_mask: u32,
    // PHOENIX_V36.8_PRESENT_RESOLVE: context draw sequence of the last
    // successful in-place (retained-token) draw into this entry; 0 = never.
    phoenix_v36_8_draw_seq: u64,
}
#[derive(Clone, Copy, Debug)]
pub enum PhoenixV18Clear {
    Color([u8; 4]),
    Depth { flags: u32, depth: f32, stencil: u8 },
}
type PhoenixV18ClearBackend =
    Arc<dyn Fn(&PhoenixV16MsaaToken, PhoenixV18Clear) -> Result<(), GraphicsError> + Send + Sync>;

// PHOENIX_V40_WAVE_RUNNER
/// Explicit, complete fragment waves with caller-established lane order and
/// interpolation. Not a draw command, rasterizer, or presentation result.
pub type PhoenixV40FragmentBackend = Arc<
    dyn Fn(
            &[u8],
            &crate::cci::V38FragmentSnapshot,
            &[u32],
            &[f32],
        ) -> Result<Vec<[f32; 4]>, GraphicsError>
        + Send
        + Sync,
>;

pub struct GraphicsContext {
    ray_structures: BTreeMap<u64, ray_build::Entry>,
    phoenix_v16_msaa: HashMap<GraphicsHandle, PhoenixV16MsaaEntry>,
    phoenix_v16_msaa_factory: Option<PhoenixV16MsaaFactory>,
    phoenix_v18_clear: Option<PhoenixV18ClearBackend>,
    phoenix_v369_alpha_read:
        Option<Arc<dyn Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync>>,
    phoenix_v370_bgra_write:
        Option<Arc<dyn Fn(&PhoenixV16MsaaToken, &[u8]) -> Result<(), GraphicsError> + Send + Sync>>,
    phoenix_v368_resolve:
        Option<Arc<dyn Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync>>,
    // PHOENIX_V36.8_PRESENT_RESOLVE: monotonic in-place draw sequence and
    // the (source handle, seq) of the last successful in-place draw, for
    // present-time association with a clear-only display plane. See
    // presentation.rs present_display_planes.
    phoenix_v36_8_draw_seq: u64,
    phoenix_v36_8_present_source: Option<(GraphicsHandle, u64)>,
    provisioned_dxil: Option<ProvisionedDxil>,
    rdna2_pipelines: PipelineRegistry,
    /// Bumped on every rdna2_pipelines insert/remove; the snapshot cache
    /// below is reused while the version is unchanged (the map holds
    /// ~17k entries with MSL strings — cloning it per pump step was the
    /// dominant host cost in the PE frame loop).
    rdna2_pipelines_version: u64,
    rdna2_snapshot_cache: Option<(u64, Arc<PipelineMap>)>,
    swizzle_modes: HashMap<GraphicsHandle, xenora_texture::SwizzleMode>,
    address_r8_resources: Vec<GraphicsHandle>,
    released_back_buffers: Vec<GraphicsHandle>,
    rdna2_compiler: Option<Rdna2PipelineCompiler>,
    rdna2_renderer: Option<Rdna2PipelineRenderer>,
    phoenix_v36_graphics_compiler: Option<PhoenixV366Compiler>,
    phoenix_v36_6_color_clear: Option<PhoenixV366ColorClear>,
    phoenix_v36_graphics_renderer: Option<PhoenixV36GraphicsRenderer>,
    phoenix_v40_fragment_backend: Option<PhoenixV40FragmentBackend>,
    phoenix_v43_stage_compiler: Option<PhoenixV43StageCompiler>,
    phoenix_v44_compiler: Option<PhoenixV44Compiler>,
    phoenix_v44_renderer: Option<PhoenixV44Renderer>,
    rdna2_abi_compiler: Option<Rdna2AbiPipelineCompiler>,
    /// Optional backend that prepares a stored pipeline descriptor ahead of
    /// its first draw (see [`PipelinePrepareBackend`]).
    pipeline_prepare: Option<PipelinePrepareBackend>,
    rdna2_geometry_renderer: Option<Rdna2GeometryRenderer>,
    next_id: u32,
    /// Process-unique identity of this context. Process-wide caches keyed by
    /// context (present clear-epoch tracker, log-once sets) use it instead of
    /// the context's address, which a later context can reuse once an earlier
    /// one is dropped.
    pub(super) identity: u64,
    devices: HashMap<GraphicsHandle, bool>,
    queues: HashMap<GraphicsHandle, GraphicsCommandQueue>,
    fences: HashMap<GraphicsHandle, GraphicsFence>,
    fence_events: Vec<PendingFenceEvent>,
    queue_completion_events: Vec<PendingQueueCompletion>,
    native_fences: Option<NativeFenceFactory>,
    allocators: HashMap<GraphicsHandle, GraphicsCommandAllocator>,
    command_lists: HashMap<GraphicsHandle, GraphicsCommandList>,
    /// QueueExecute batches held back because a list was still
    /// recording; the V36 pump runs them once all their lists close.
    deferred_executes: Vec<DeferredExecute>,
    /// Guest TEB of the thread that last opened a command list; the
    /// scheduler reads it (through `recording_owner_teb`) to prefer that
    /// thread while a list is open.
    recording_owner_teb: Option<u64>,
    resources: HashMap<GraphicsHandle, GraphicsResource>,
    /// Version counter for the sorted guest-write range table cached
    /// below. Bumped on every mutation that can change the table's
    /// contents: resource create/destroy, proven guest-backing bind,
    /// GPU-address map/unmap (the proven whole-resource mapping
    /// source), and descriptor-heap create/destroy. Reserve/release
    /// of a GPU-address range cannot change proven mappings (reserve
    /// creates an unmapped range; release refuses a mapped one), so
    /// they do not bump. A mapped resource that later becomes
    /// render-produced drops out of `proven_mapped_guest_backing`
    /// without a bump, which is safe: the stale mapped range only
    /// over-counts stores and publication re-proves the mapping
    /// before bumping the epoch, exactly as a fresh table omission
    /// would behave. The map lengths are part of the cache key as
    /// well, so direct inserts/removals bypassing the bump sites
    /// (test helpers) still rebuild.
    range_table_version: u64,
    /// Cached sorted range table for `with_guest_write_epochs`,
    /// keyed by `(range_table_version, resources.len(),
    /// descriptor_heaps.len())`. Entries carry `stores == 0`; each
    /// slice clones the table and counts into its own copy.
    range_table_cache: Option<(u64, usize, usize, Arc<Vec<CpuWriteRange>>)>,
    parallel_writes: Option<Arc<ParallelWriteTable>>,
    /// Descriptor heaps by handle ID, which descriptor handles encode.
    descriptor_heaps: HashMap<u32, DescriptorHeap>,
    /// Reverse index over every heap's `mirror_records`: guest record
    /// bytes -> the `(heap id, slot)` candidates holding those bytes.
    /// Maintained at every mirror insert/remove site (draw-time re-mirror
    /// in submit_sync, device writes/copies/destroy in recording) so a
    /// changed slot resolves its verbatim-copy source with one hash
    /// lookup instead of scanning every heap's mirrored slots. Duplicate
    /// records keep every candidate; resolution re-verifies the mirror
    /// entry and live guest bytes before adopting, so a stale candidate
    /// can never lend a descriptor. Total entries stay bounded by the
    /// per-heap mirror caps (`MAX_MIRRORED_SLOTS` in the re-mirror).
    descriptor_mirror_index: HashMap<[u8; 32], Vec<(u32, usize)>>,
    /// Non-overlapping, explicitly addressed CPU heaps only.
    cpu_heap_bases: std::collections::BTreeMap<u64, u32>,
    root_signatures: HashMap<GraphicsHandle, RootSignature>,
    pub last_presentation: Arc<Mutex<FramePresentation>>,
    pub presented_frames: Arc<Mutex<std::collections::VecDeque<SwapChainPresentedFrame>>>,
    /// Whether presents retain `presented_frames` (opt-in; see
    /// `GraphicsContext::set_presented_frame_history`). Off by default, so
    /// the 256-entry / 320 MiB evidence history costs nothing unless asked
    /// for; `last_swapchain_presentation` keeps the newest frame regardless.
    presented_frame_history: bool,
    history_charge: GraphicsCacheCharge,
    pressure_owner: Option<Arc<dyn Fn() + Send + Sync>>,
    pub last_swapchain_presentation: Arc<Mutex<Option<SwapChainPresentedFrame>>>,
    swapchains: HashMap<u32, SwapChainInstance>,
    next_swapchain_id: u32,
    present_sequence: u64,
    /// Startup-milestone diagnostics (see `milestone_counters`): pipelines
    /// admitted into this context's registries, cumulative.
    milestone_pipelines_created: u64,
    /// Draws finalized by `phoenix_v36_finish_list`, cumulative.
    milestone_draws_total: u64,
    phoenix_v36_5_presented_draw: bool,
    native_presenter: Option<ResourcePresenter>,
    /// Optional active backend renderer (e.g. Native Metal).
    backend: Option<SharedBackendRenderer>,
    /// Optional backend renderer for textured draws.
    textured_backend: Option<SharedTexturedBackendRenderer>,
    backend_id: GraphicsBackendId,
    /// The objects of the frame pipeline, which share devices and queues.
    frame: frame::FrameState,
    /// Explicit guest GPU virtual address reservations and mappings.
    gpu_addresses: GpuAddressSpace,
}

impl Default for GraphicsContext {
    fn default() -> Self {
        Self::new()
    }
}

#[test]
fn texture_level_arithmetic_saturates_past_the_chain() {
    // A guest-supplied level is clamped to the texture's axes, as the Vulkan reference's
    // subresource ranges clamp each axis with `saturating_add(..).min(axis)`.
    assert_eq!(TextureFormat::level_extent(8, 4, 0), (8, 4));
    assert_eq!(TextureFormat::level_extent(8, 4, 3), (1, 1));
    assert_eq!(TextureFormat::level_extent(8, 4, 32), (1, 1));
    assert_eq!(TextureFormat::level_extent(8, 4, u32::MAX), (1, 1));

    let format = TextureFormat::Rgba8Unorm;
    // 8x4 has four levels: 8x4, 4x2, 2x1 and 1x1.
    let chain = u32::BITS - 8u32.max(4).leading_zeros();
    assert_eq!(chain, 4);
    let whole: usize = (0..chain)
        .map(|level| {
            let (width, height) = TextureFormat::level_extent(8, 4, level);
            format.level_size(width, height)
        })
        .sum();
    assert_eq!(format.level_offset(8, 4, 0), 0);
    assert_eq!(format.level_offset(8, 4, chain), whole);
    // Past the chain there is no further level: the offset stays at the
    // chain's end instead of adding one 1x1 level per extra level.
    assert_eq!(format.level_offset(8, 4, chain + 1), whole);
    assert_eq!(format.level_offset(8, 4, u32::MAX), whole);
}
