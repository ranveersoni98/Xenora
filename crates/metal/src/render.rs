// SPDX-License-Identifier: GPL-3.0-or-later

use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLAllocation, MTLAutoreleasedRenderPipelineReflection, MTLBinding, MTLBindingType,
    MTLBlendFactor, MTLBlendOperation, MTLBuffer, MTLClearColor, MTLColorWriteMask,
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLCompareFunction, MTLCompileOptions,
    MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLFunction, MTLIndexType,
    MTLLoadAction, MTLOrigin, MTLPipelineOption, MTLPixelFormat, MTLPrimitiveType, MTLRegion,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResidencySet, MTLResidencySetDescriptor, MTLSamplerState,
    MTLShaderValidation, MTLSharedEvent, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};

use xenora_shader::air::graphics as air_graphics;
use xenora_texture::{Bc1Subresource, Bc1Upload};

enum RenderSource<'a> {
    Msl(&'a str),
    Air(&'a air_graphics::Pipeline),
}

include!("render_parts/direct_air.rs");

use super::{
    ComputeInput, MetalError, NativeCompute, SingleflightSlot, check_command_status,
    compile_options, complete_command, find_function, validate_source,
};

const MAX_PIXELS: usize = 4096;
/// Largest triangle-list vertex count a single geometry draw may submit.
const MAX_GEOMETRY_VERTICES: u32 = 65_535;
/// Largest Metal buffer index a geometry draw may bind.
const MAX_GEOMETRY_SLOT: u8 = 30;
const PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::RGBA8Unorm;
/// Upper bound on cached `render_rgba8_internal` pipeline states.
///
/// Each entry retains one native `MTLRenderPipelineState` and its reflection
/// object. At the bound a new key evicts only the least recently used entry
/// (the recency policy `frame.rs` applies to its `pipelines` map); the cache
/// is never cleared wholesale, so unrelated keys keep their states. Eviction
/// is correctness-neutral: an evicted key simply recreates its state on the
/// next draw.
const MAX_CACHED_SIMPLE_PIPELINES: usize = 64;

/// Identity of the compiled library a pipeline's functions came from.
///
/// The hashed form is the library cache id: source text, every scalar compile
/// option and the latched shader-validation mode. It is used whenever
/// [`crate::archive::library_options_cache_eligible`] holds, which is always
/// true for the sole in-tree option factory (`compile_options`). If a future
/// option carries state the id does not digest (preprocessor macros or an
/// install name), the full source text is kept instead so the key stays
/// exact rather than silently under-covering.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LibraryIdentity {
    Air([u8; 32]),
    Hashed(crate::archive::LibraryCacheId),
    Text(String),
}

/// Every per-color-attachment descriptor input that affects the PSO.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SimpleColorAttachmentKey {
    pixel_format: usize,
    write_mask: usize,
    blending: bool,
    source_rgb: usize,
    destination_rgb: usize,
    rgb_operation: usize,
    source_alpha: usize,
    destination_alpha: usize,
    alpha_operation: usize,
}

/// Complete semantic identity of one `render_rgba8_internal` pipeline state.
///
/// Every `MTLRenderPipelineDescriptor` input that can change the compiled
/// state is read back from the configured descriptor rather than restated by
/// hand: the vertex and fragment entry names, each color attachment's pixel
/// format, write mask, blending flag, blend factors and operations, the depth
/// and stencil attachment formats, the raster sample count, and the input
/// primitive topology. The library identity and the owning device
/// complete the key: identically named functions from different libraries are
/// different objects, and a pipeline state is only valid on the device that
/// created it (the device is identified by `MTLDevice.registryID`, never by
/// pointer).
///
/// Encoder state is deliberately absent, the same argument `frame.rs` makes
/// for its `PipelineKey`: face culling, triangle winding, depth/stencil test
/// and write (a separate `MTLDepthStencilState`), viewport, scissor, load and
/// store actions, clear values, and buffer/texture/sampler bindings are
/// recorded on the `MTLRenderCommandEncoder`, not baked into the pipeline
/// object, so draws that differ only in those reuse one state. Descriptor
/// inputs this path never configures (alpha-to-coverage, rasterization
/// enabled) are constants of every key today and are still read back where
/// Metal exposes a getter.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SimplePipelineKey {
    device: u64,
    library: LibraryIdentity,
    vertex: String,
    fragment: String,
    color: Vec<SimpleColorAttachmentKey>,
    depth_format: usize,
    stencil_format: usize,
    raster_sample_count: usize,
    input_primitive_topology: usize,
}

impl SimplePipelineKey {
    fn from_descriptor(
        device: u64,
        library: LibraryIdentity,
        entries: [&str; 2],
        descriptor: &MTLRenderPipelineDescriptor,
        target_count: usize,
    ) -> Self {
        let color = (0..target_count)
            .map(|index| {
                // SAFETY: target_count is bounded at four contiguous slots.
                let attachment = unsafe {
                    descriptor
                        .colorAttachments()
                        .objectAtIndexedSubscript(index)
                };
                SimpleColorAttachmentKey {
                    pixel_format: attachment.pixelFormat().0,
                    write_mask: attachment.writeMask().0,
                    blending: attachment.isBlendingEnabled(),
                    source_rgb: attachment.sourceRGBBlendFactor().0,
                    destination_rgb: attachment.destinationRGBBlendFactor().0,
                    rgb_operation: attachment.rgbBlendOperation().0,
                    source_alpha: attachment.sourceAlphaBlendFactor().0,
                    destination_alpha: attachment.destinationAlphaBlendFactor().0,
                    alpha_operation: attachment.alphaBlendOperation().0,
                }
            })
            .collect();
        Self {
            device,
            library,
            vertex: entries[0].to_owned(),
            fragment: entries[1].to_owned(),
            color,
            depth_format: descriptor.depthAttachmentPixelFormat().0,
            stencil_format: descriptor.stencilAttachmentPixelFormat().0,
            raster_sample_count: descriptor.rasterSampleCount(),
            input_primitive_topology: descriptor.inputPrimitiveTopology().0,
        }
    }
}

/// Small recency-ordered map: `get` refreshes an entry, `insert` evicts only
/// the least recently used entry at the bound.
///
/// The clock is a wrapping counter. A wrap can only make eviction pick a
/// different victim, never return the wrong value, so it stays
/// correctness-neutral.
struct RecencyCache<K, V> {
    entries: std::collections::HashMap<K, (V, u64)>,
    clock: u64,
}

impl<K, V> RecencyCache<K, V>
where
    K: Eq + std::hash::Hash + Clone,
    V: Clone,
{
    fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            clock: 0,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get(&mut self, key: &K) -> Option<V> {
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        let (value, last_use) = self.entries.get_mut(key)?;
        *last_use = clock;
        Some(value.clone())
    }

    /// Insert `value`, evicting the least recently used entry when at
    /// `bound`. An existing key keeps its value (a concurrent creator lost
    /// the race) and is refreshed instead. Returns the value now stored and
    /// the evicted pair, if any, so the caller can release it outside the
    /// lock.
    fn insert(&mut self, key: K, value: V, bound: usize) -> (V, Option<(K, V)>) {
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        if let Some((existing, last_use)) = self.entries.get_mut(&key) {
            *last_use = clock;
            return (existing.clone(), None);
        }
        let evicted = if bound > 0 && self.entries.len() >= bound {
            self.entries
                .iter()
                .min_by_key(|(_, (_, last_use))| *last_use)
                .map(|(oldest, _)| oldest.clone())
                .and_then(|oldest| self.entries.remove_entry(&oldest))
                .map(|(key, (value, _))| (key, value))
        } else {
            None
        };
        self.entries.insert(key, (value.clone(), clock));
        (value, evicted)
    }
}

/// One native pipeline state plus the reflection its creation returned.
type SimplePipeline = (
    Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    Retained<MTLAutoreleasedRenderPipelineReflection>,
);

/// A pipeline pair shared through the singleflight registry.
#[derive(Clone)]
struct SharedSimplePipeline(SimplePipeline);

// SAFETY: `MTLRenderPipelineState` and pipeline reflection objects are
// immutable once created and Metal objects may be used from any thread; the
// value is only cloned and moved between a leader and its waiting followers,
// never mutated. This mirrors the `Send`/`Sync` justification for
// `PreparedRenderPipeline`.
unsafe impl Send for SharedSimplePipeline {}

/// In-flight pipeline creations, one entry per key being built.
type SimplePipelineFlights = std::collections::HashMap<
    SimplePipelineKey,
    std::sync::Arc<SingleflightSlot<SharedSimplePipeline>>,
>;

struct SimplePipelineCache {
    pipelines: RecencyCache<SimplePipelineKey, SharedSimplePipeline>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

static SIMPLE_PIPELINES: std::sync::OnceLock<Mutex<SimplePipelineCache>> =
    std::sync::OnceLock::new();
static SIMPLE_FLIGHTS: std::sync::OnceLock<Mutex<SimplePipelineFlights>> =
    std::sync::OnceLock::new();

fn simple_pipeline_cache() -> &'static Mutex<SimplePipelineCache> {
    SIMPLE_PIPELINES.get_or_init(|| {
        Mutex::new(SimplePipelineCache {
            pipelines: RecencyCache::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
        })
    })
}

fn simple_pipeline_flights() -> &'static Mutex<SimplePipelineFlights> {
    SIMPLE_FLIGHTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn lock_simple_pipelines() -> std::sync::MutexGuard<'static, SimplePipelineCache> {
    simple_pipeline_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SimplePipelineCache {
    fn get(&mut self, key: &SimplePipelineKey) -> Option<SharedSimplePipeline> {
        let hit = self.pipelines.get(key);
        if hit.is_some() {
            self.hits = self.hits.saturating_add(1);
        }
        hit
    }

    fn record_miss(&mut self) {
        self.misses = self.misses.saturating_add(1);
    }

    fn insert(
        &mut self,
        key: SimplePipelineKey,
        state: SharedSimplePipeline,
    ) -> (
        SharedSimplePipeline,
        Option<(SimplePipelineKey, SharedSimplePipeline)>,
    ) {
        let (stored, evicted) = self
            .pipelines
            .insert(key, state, MAX_CACHED_SIMPLE_PIPELINES);
        if evicted.is_some() {
            self.evictions = self.evictions.saturating_add(1);
        }
        (stored, evicted)
    }
}

/// Cache-then-singleflight: return a cached value, or join the one leader
/// building `key`, store its result, and share it with every follower.
///
/// `lookup` and `store` are short lock scopes; `build` runs with no lock held,
/// so independent keys build concurrently and a slow build never blocks a
/// cached key. The leader re-checks `lookup` after registering: a previous
/// leader stores its result before publishing or removing its flight, so a
/// caller that missed the first lookup either joins that flight or finds the
/// stored entry here, and an identical key is never built twice. Failures are
/// shared with followers and never stored, so the next caller retries.
/// [`SingleflightLeaderGuard`](super::SingleflightLeaderGuard) wakes
/// followers and removes the flight if the leader unwinds.
fn cached_single_flight<K, V, Lookup, Build, Store>(
    flights: &Mutex<std::collections::HashMap<K, std::sync::Arc<SingleflightSlot<V>>>>,
    key: K,
    lookup: Lookup,
    build: Build,
    store: Store,
) -> Result<V, MetalError>
where
    K: Eq + std::hash::Hash + Clone + Send,
    V: Clone + Send,
    Lookup: Fn(&K) -> Option<V>,
    Build: FnOnce() -> Result<V, MetalError>,
    Store: FnOnce(&K, &V),
{
    if let Some(hit) = lookup(&key) {
        return Ok(hit);
    }
    let (value, _leader) = super::singleflight(
        flights,
        key.clone(),
        || {
            if let Some(hit) = lookup(&key) {
                return Ok(hit);
            }
            let value = build()?;
            store(&key, &value);
            Ok(value)
        },
        super::SingleflightPoison::Recover,
    )?;
    Ok(value)
}

#[cfg(test)]
fn simple_pipeline_cache_snapshot() -> (usize, u64, u64, u64) {
    let cache = lock_simple_pipelines();
    (
        cache.pipelines.len(),
        cache.hits,
        cache.misses,
        cache.evictions,
    )
}

#[cfg(test)]
fn clear_simple_pipeline_cache() {
    let mut cache = lock_simple_pipelines();
    cache.pipelines.entries.clear();
    cache.hits = 0;
    cache.misses = 0;
    cache.evictions = 0;
}

#[cfg(test)]
static NATIVE_PIPELINE_CREATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Native pipeline creations attempted by the simple render path.
///
/// Incremented immediately before the `MTLDevice` creation call in
/// [`NativeCompute::build_render_pipeline`], so a GPU test can prove
/// single-flight deduplication of ACTUAL native creation rather than of an
/// injected fake builder. It counts entries into the driver call, not
/// driver-internal work.
#[cfg(test)]
fn native_pipeline_creation_count() -> usize {
    NATIVE_PIPELINE_CREATIONS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
fn reset_native_pipeline_creation_count() {
    NATIVE_PIPELINE_CREATIONS.store(0, std::sync::atomic::Ordering::SeqCst);
}

/// Serializes the GPU-gated tests in this module: they share the
/// process-global pipeline cache and native-creation counter.
#[cfg(test)]
fn native_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One vertex or constant buffer bound by its Metal buffer index.
///
/// The caller names the bytes for each slot explicitly. The renderer does not
/// interpret the bytes; the translated shader's declared ABI does.
#[derive(Clone, Copy, Debug)]
pub struct MetalBufferStream<'a> {
    pub slot: u8,
    pub bytes: &'a [u8],
}

// PHOENIX_V37_4_NATIVE_BINDINGS
/// Explicit shader-stage resource namespace. Texture and sampler slots are
/// separate, and the same slot number can legally be used in both stages.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum MetalResourceStage {
    Vertex,
    Fragment,
}

#[derive(Clone, Copy)]
pub struct MetalTextureBinding<'a> {
    pub stage: MetalResourceStage,
    pub slot: u8,
    pub texture: &'a crate::texture_pipeline::MetalRgba8Texture,
}
#[derive(Clone, Copy)]
pub struct MetalSamplerBinding<'a> {
    pub stage: MetalResourceStage,
    pub slot: u8,
    pub sampler: &'a crate::sampler::MetalSampler,
}

fn phoenix_v374_slots<I>(actual: I, expected: &[u8], label: &str) -> Result<(), MetalError>
where
    I: IntoIterator<Item = u8>,
{
    let mut actual: Vec<u8> = actual.into_iter().collect();
    actual.sort_unstable();
    if actual.iter().any(|&s| s > 31)
        || actual.windows(2).any(|p| p[0] == p[1])
        || actual != expected
    {
        return Err(MetalError::new(
            "multi-resource binding",
            format!("{label}: supplied {actual:?}, reflected {expected:?}"),
        ));
    }
    Ok(())
}

struct GeometryStreams<'a> {
    vertex: &'a [MetalBufferStream<'a>],
    constants: &'a [MetalBufferStream<'a>],
    vertex_count: u32,
}

/// Owns one draw's wrap residency set until the enclosing scope ends —
/// always after that draw's command buffer has completed (the render
/// path waits via `complete_command` before returning) — then ends the
/// set's residency claim. Drop is the keep-until-done release point:
/// residency is relinquished only off completed work, on every exit
/// path including early returns, so it can never fault in-flight GPU
/// work. `endResidency` on a set whose command never committed is
/// likewise inert.
struct WrapResidencyGuard(Option<Retained<ProtocolObject<dyn MTLResidencySet>>>);

impl Drop for WrapResidencyGuard {
    fn drop(&mut self) {
        if let Some(set) = &self.0 {
            set.endResidency();
        }
    }
}

include!("render_parts/fence.rs");

impl NativeCompute {
    /// Create a shared event on this context's Metal device.
    pub fn new_render_fence(&self, initial_value: u64) -> Result<MetalRenderFence, MetalError> {
        if initial_value == u64::MAX {
            return Err(MetalError::new("render fence", "reserved initial value"));
        }
        autoreleasepool(|_| {
            let event = self
                .device
                .newSharedEvent()
                .ok_or_else(|| MetalError::new("newSharedEvent", "render fence unavailable"))?;
            let wait_queue = self.device.newCommandQueue().ok_or_else(|| {
                MetalError::new("newCommandQueue", "render fence wait queue unavailable")
            })?;
            event.setSignaledValue(initial_value);
            Ok(MetalRenderFence {
                event,
                signal_queue: self.queue.clone(),
                wait_queue,
                state: Mutex::new(RenderFenceState {
                    pending_signal: None,
                    enqueued_value: initial_value,
                    failed: false,
                }),
            })
        })
    }

    /// Draw one triangle with trusted MSL into a cleared RGBA8Unorm target.
    ///
    /// The entries are ordered vertex, then fragment. Vertex slot zero holds
    /// three clip-space float4 positions. Vertex slot one holds three float4
    /// RGBA colors. The stages must restrict accesses to these inputs and
    /// the single color output. Use only trusted MSL in a process with a wall
    /// deadline. The returned bytes are tightly packed in top-to-bottom rows.
    ///
    /// # Errors
    ///
    /// Returns an error for non-finite inputs, invalid source or extent, or
    /// Metal compilation, setup or completion failure.
    pub fn render_rgba8(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        [width, height]: [usize; 2],
        clear: [u8; 4],
    ) -> Result<Vec<u8>, MetalError> {
        self.render_rgba8_sampled(
            source,
            entries,
            vertices,
            colors,
            [width, height],
            clear,
            None,
        )
    }

    /// Draw one offscreen triangle and return readback and GPU command time in seconds.
    /// Timing is absent if Metal supplies no usable command timestamps.
    pub fn render_rgba8_profiled(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
    ) -> Result<(Vec<u8>, Option<f64>), MetalError> {
        self.render_rgba8_internal(
            RenderSource::Msl(source),
            entries,
            vertices,
            colors,
            extent,
            clear,
            None,
            None,
            1,
            None,
        )
        .map(|(mut pixels, gpu_time)| (pixels.remove(0), gpu_time))
    }

    /// Draw one triangle with trusted MSL and optional bound sampled texture into a cleared RGBA8Unorm target.
    ///
    /// When `sampled` is provided, the texture is bound to fragment texture slot 0 and
    /// the sampler to fragment sampler slot 0. A standalone (non-heap) sampled
    /// texture is paired with this draw's render targets in a small per-draw
    /// wrap residency set (see `render_wrap_residency_set`), attached to the
    /// draw's command buffer and released after completion; under `High`
    /// device-memory pressure the wrap set is skipped and Metal makes the
    /// resources resident on demand, exactly as without it.
    ///
    /// # Errors
    ///
    /// Returns an error for non-finite inputs, invalid source or extent, or
    /// Metal compilation, setup or completion failure.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_sampled(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        [width, height]: [usize; 2],
        clear: [u8; 4],
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
    ) -> Result<Vec<u8>, MetalError> {
        self.render_rgba8_internal(
            RenderSource::Msl(source),
            entries,
            vertices,
            colors,
            [width, height],
            clear,
            sampled.map(|(texture, sampler)| (texture.raw(), sampler)),
            None,
            1,
            None,
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// Draw using a live placement texture without a staging copy. The owning
    /// heap's residency set is attached to this draw before encoding begins.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_sampled_heap(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
        texture: &crate::HeapTexture,
        sampler: &crate::MetalSampler,
    ) -> Result<Vec<u8>, MetalError> {
        let binding = texture.sample_on(self.device())?;
        if !std::ptr::eq(Retained::as_ptr(&sampler.raw().device()), self.device()) {
            return Err(MetalError::new(
                "device mismatch",
                "sampler belongs to a different Metal device",
            ));
        }
        self.render_rgba8_internal(
            RenderSource::Msl(source),
            entries,
            vertices,
            colors,
            extent,
            clear,
            Some((binding.texture, sampler)),
            Some(&binding.residency),
            1,
            None,
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// As [`Self::render_rgba8_sampled`], with level 0 of a BC1 upload bound
    /// natively as a `BC1_RGBA` texture to fragment texture slot 0 and the
    /// sampler to fragment sampler slot 0.
    ///
    /// # Errors
    ///
    /// As [`Self::render_rgba8_sampled`], and for an invalid BC1 level.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_sampled_bc1(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
        texture: &Bc1Upload<'_>,
        sampler: &crate::sampler::MetalSampler,
    ) -> Result<Vec<u8>, MetalError> {
        let level = texture
            .subresource(0, 0)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        self.validate_bc_sampled_extent(level.width, level.height, "BC1")?;
        let bc1 = self.new_bc1_texture(&level)?;
        self.render_rgba8_internal(
            RenderSource::Msl(source),
            entries,
            vertices,
            colors,
            extent,
            clear,
            Some((&bc1, sampler)),
            None,
            1,
            None,
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// Draw one triangle into one through four contiguous RGBA8 color
    /// attachments and return each tightly packed readback in attachment order.
    /// The shader and vertex-input contract is the same as
    /// [`Self::render_rgba8`]; only the number of enabled color targets differs.
    ///
    /// # Errors
    ///
    /// As [`Self::render_rgba8`], plus an error when `target_count` is outside
    /// the bounded 1..=4 range.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_mrt(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
        target_count: usize,
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        self.render_rgba8_internal(
            RenderSource::Msl(source),
            entries,
            vertices,
            colors,
            extent,
            clear,
            None,
            None,
            target_count,
            None,
        )
        .map(|(pixels, _)| pixels)
    }

    /// Draw a triangle list with the caller's explicit buffer bindings into a
    /// cleared RGBA8Unorm target.
    ///
    /// Vertex buffers are bound at their named vertex buffer indices and
    /// constant buffers at their named indices in both the vertex and fragment
    /// stages. Every bound stream must be a non-empty multiple of four bytes,
    /// every slot must be unique across both sets and at most 30, and the
    /// vertex count must be a nonzero multiple of three. The shader's used
    /// bindings are checked against these slots before encoding, so a shader
    /// that reads an unbound buffer is rejected instead of being given
    /// undefined data.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid binding, count or extent, or for Metal
    /// compilation, setup or completion failure.
    #[allow(clippy::too_many_arguments)]
    pub fn render_geometry_rgba8(
        &self,
        source: &str,
        entries: [&str; 2],
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        vertex_count: u32,
        [width, height]: [usize; 2],
        clear: [u8; 4],
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
    ) -> Result<Vec<u8>, MetalError> {
        validate_geometry_streams(vertex_buffers, constant_buffers)?;
        if vertex_count == 0 || vertex_count > MAX_GEOMETRY_VERTICES || vertex_count % 3 != 0 {
            return Err(MetalError::new(
                "geometry draw",
                "expected a nonzero triangle-list vertex count",
            ));
        }
        let streams = GeometryStreams {
            vertex: vertex_buffers,
            constants: constant_buffers,
            vertex_count,
        };
        self.render_rgba8_internal(
            RenderSource::Msl(source),
            entries,
            &[[0.0; 4]; 3],
            &[[0.0; 4]; 3],
            [width, height],
            clear,
            sampled.map(|(texture, sampler)| (texture.raw(), sampler)),
            None,
            1,
            Some(&streams),
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// Upload one caller buffer as a shared Metal buffer of whole words.
    fn new_stream_buffer(
        &self,
        bytes: &[u8],
    ) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, MetalError> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
            return Err(MetalError::new(
                "stream buffer",
                "empty or unaligned stream",
            ));
        }
        // SAFETY: Metal copies the entire initialized slice synchronously.
        // Native ARM64 and the guest both use little-endian stream bytes.
        unsafe {
            self.device.newBufferWithBytes_length_options(
                NonNull::from(bytes).cast(),
                bytes.len(),
                objc2_metal::MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| MetalError::new("newBufferWithBytes", "stream allocation failed"))
    }

    /// Second, small residency set pairing one standalone sampled texture
    /// with this draw's render targets (`1 + targets.len()` allocations,
    /// at most five here), for draws whose sampled texture is not already
    /// heap-resident through a caller-supplied set.
    ///
    /// Advisory only: every failure path returns `None` and the draw
    /// proceeds exactly as before (Metal makes non-heap resources
    /// resident on demand). Creation is pressure-gated rather than at
    /// any price: under `High` [`crate::device_memory::ResidencyPressure`]
    /// no new set is created/committed for the draw. When a set is
    /// built it is committed and residency requested before any command
    /// buffer attaches it, and the caller holds it in a
    /// [`WrapResidencyGuard`] until after the draw's command completes
    /// (keep-until-done) — the claim ends only off completed work,
    /// never against an in-flight command.
    fn render_wrap_residency_set(
        &self,
        sampled_texture: &ProtocolObject<dyn MTLTexture>,
        targets: &[Retained<ProtocolObject<dyn MTLTexture>>],
    ) -> Option<Retained<ProtocolObject<dyn MTLResidencySet>>> {
        if self.allocated_reading().pressure(0) == crate::device_memory::ResidencyPressure::High {
            return None;
        }
        let device = self.device();
        if !device.respondsToSelector(sel!(newResidencySetWithDescriptor:error:)) {
            return None;
        }
        autoreleasepool(|_| {
            let descriptor = MTLResidencySetDescriptor::new();
            descriptor.setLabel(Some(&NSString::from_str("xenora.render.wrap.residency")));
            // SAFETY: capacity 1 + targets.len() (bounded by the caller's
            // 1..=4 target count) exactly pre-sizes the set's arrays.
            unsafe {
                descriptor.setInitialCapacity(1 + targets.len());
            }
            let set = device
                .newResidencySetWithDescriptor_error(&descriptor)
                .ok()?;
            // `MTLTexture` conforms to `MTLAllocation` through
            // `MTLResource`; all allocations outlive the set (the sampled
            // texture is caller-retained, targets are retained by this
            // call until after completion and readback).
            let sampled_alloc: &ProtocolObject<dyn MTLAllocation> =
                ProtocolObject::from_ref(sampled_texture);
            set.addAllocation(sampled_alloc);
            for target in targets {
                let target_alloc: &ProtocolObject<dyn MTLAllocation> =
                    ProtocolObject::from_ref(&**target);
                set.addAllocation(target_alloc);
            }
            set.commit();
            set.requestResidency();
            Some(set)
        })
    }

    /// Create or reuse the native pipeline state for one
    /// `render_rgba8_internal` descriptor.
    ///
    /// Lookup and insertion are separate short lock scopes and the expensive
    /// Metal creation runs outside the lock, so an unrelated key is never
    /// blocked behind another key's creation. A concurrent creator of the
    /// same key may therefore build twice transiently, but only one state is
    /// stored and every caller returns that one.
    fn cached_render_pipeline(
        &self,
        descriptor: &MTLRenderPipelineDescriptor,
        key: SimplePipelineKey,
    ) -> Result<SimplePipeline, MetalError> {
        cached_single_flight(
            simple_pipeline_flights(),
            key,
            |key| lock_simple_pipelines().get(key),
            || {
                lock_simple_pipelines().record_miss();
                self.build_render_pipeline(descriptor)
                    .map(SharedSimplePipeline)
            },
            |key, state| {
                let evicted = lock_simple_pipelines().insert(key.clone(), state.clone()).1;
                drop(evicted);
            },
        )
        .map(|state| state.0)
    }

    /// Create one native pipeline state with reflection. Runs with no cache
    /// or registry lock held.
    fn build_render_pipeline(
        &self,
        descriptor: &MTLRenderPipelineDescriptor,
    ) -> Result<SimplePipeline, MetalError> {
        #[cfg(test)]
        NATIVE_PIPELINE_CREATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut reflection: Option<Retained<MTLAutoreleasedRenderPipelineReflection>> = None;
        let pipeline = self
            .device
            .newRenderPipelineStateWithDescriptor_options_reflection_error(
                descriptor,
                MTLPipelineOption::BindingInfo,
                Some(&mut reflection),
            )
            .map_err(|error| {
                MetalError::new(
                    "newRenderPipelineStateWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            })?;
        let reflection = reflection.ok_or_else(|| {
            MetalError::new(
                "newRenderPipelineStateWithDescriptor",
                "pipeline reflection was unavailable",
            )
        })?;
        Ok((pipeline, reflection))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rgba8_internal(
        &self,
        source: RenderSource<'_>,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        [width, height]: [usize; 2],
        clear: [u8; 4],
        sampled: Option<(
            &ProtocolObject<dyn MTLTexture>,
            &crate::sampler::MetalSampler,
        )>,
        residency: Option<&ProtocolObject<dyn MTLResidencySet>>,
        target_count: usize,
        geometry: Option<&GeometryStreams<'_>>,
    ) -> Result<(Vec<Vec<u8>>, Option<f64>), MetalError> {
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        if !(1..=4).contains(&target_count) {
            return Err(MetalError::new(
                "render bounds",
                "expected 1..=4 contiguous color targets",
            ));
        }
        if let RenderSource::Msl(text) = &source {
            validate_source(text, &entries)?;
        }
        if geometry.is_none()
            && vertices
                .iter()
                .chain(colors)
                .flatten()
                .any(|value| !value.is_finite())
        {
            return Err(MetalError::new(
                "render input",
                "expected finite vertex data",
            ));
        }

        autoreleasepool(|_| {
            let (vertex, fragment, library_identity) = match source {
                RenderSource::Msl(text) => {
                    let options = compile_options()?;
                    let content = crate::archive::msl_content_hasher(text);
                    let library =
                        self.compile_library_with_content(text, &options, Some(content.clone()))?;
                    let identity = if crate::archive::library_options_cache_eligible(&options) {
                        LibraryIdentity::Hashed(crate::archive::library_cache_id_from_hasher(
                            content, &options,
                        ))
                    } else {
                        LibraryIdentity::Text(text.to_owned())
                    };
                    (
                        find_function(&library, entries[0])?,
                        find_function(&library, entries[1])?,
                        identity,
                    )
                }
                RenderSource::Air(program) => {
                    let [vs, ps] = program.libraries();
                    (
                        self.load_air_stage(vs, entries[0])?,
                        self.load_air_stage(ps, entries[1])?,
                        LibraryIdentity::Air(program.cache_key()),
                    )
                }
            };
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(Some(&vertex));
            descriptor.setFragmentFunction(Some(&fragment));
            for index in 0..target_count {
                // SAFETY: target_count is bounded at four contiguous slots.
                unsafe {
                    descriptor
                        .colorAttachments()
                        .objectAtIndexedSubscript(index)
                }
                .setPixelFormat(PIXEL_FORMAT);
            }
            let key = SimplePipelineKey::from_descriptor(
                self.device.registryID(),
                library_identity,
                entries,
                &descriptor,
                target_count,
            );
            let (pipeline, reflection) = self.cached_render_pipeline(&descriptor, key)?;
            match geometry {
                Some(streams) => validate_geometry_render_bindings(
                    &reflection,
                    streams.vertex,
                    streams.constants,
                    sampled.is_some(),
                )?,
                None => validate_sampled_render_bindings(&reflection, sampled.is_some())?,
            }
            verify_render_validation(&pipeline)?;

            // SAFETY: The nonzero dimensions are bounded by MAX_PIXELS, and
            // RGBA8Unorm is a renderable format on the selected Apple family.
            let texture_descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    PIXEL_FORMAT,
                    width,
                    height,
                    false,
                )
            };
            texture_descriptor.setStorageMode(MTLStorageMode::Shared);
            texture_descriptor.setUsage(MTLTextureUsage::RenderTarget);
            // These targets are read back with `getBytes` below (CPU
            // readback), so refuse the GPU-optimized layout: implicit
            // optimization would only make that readback pay decompression.
            texture_descriptor.setAllowGPUOptimizedContents(false);
            let textures = (0..target_count)
                .map(|_| {
                    self.device
                        .newTextureWithDescriptor(&texture_descriptor)
                        .ok_or_else(|| {
                            MetalError::new(
                                "newTextureWithDescriptor",
                                "render target allocation failed",
                            )
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let [red, green, blue, alpha] = clear.map(|value| f64::from(value) / 255.0);
            for (index, texture) in textures.iter().enumerate() {
                // SAFETY: target_count is bounded at four contiguous slots.
                let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(index) };
                attachment.setTexture(Some(texture));
                // Clear (not DontCare) load: a single triangle does not
                // provably cover every texel, and the clear color is part
                // of this API's contract. Store (not DontCare): every
                // target is read back with `getBytes` after completion.
                attachment.setLoadAction(MTLLoadAction::Clear);
                attachment.setClearColor(MTLClearColor {
                    red,
                    green,
                    blue,
                    alpha,
                });
                attachment.setStoreAction(MTLStoreAction::Store);
            }

            let mut fixed_buffers = None;
            if geometry.is_none() {
                let positions = self.new_buffer(
                    vertices
                        .map(|vertex| vertex.map(f32::to_bits))
                        .as_flattened(),
                )?;
                let colors =
                    self.new_buffer(colors.map(|color| color.map(f32::to_bits)).as_flattened())?;
                fixed_buffers = Some((positions, colors));
            }
            let mut geometry_vertex = Vec::new();
            let mut geometry_constants = Vec::new();
            if let Some(streams) = geometry {
                for stream in streams.vertex {
                    geometry_vertex.push((stream.slot, self.new_stream_buffer(stream.bytes)?));
                }
                for stream in streams.constants {
                    geometry_constants.push((stream.slot, self.new_stream_buffer(stream.bytes)?));
                }
            }
            // Per-draw wrap set for a standalone sampled texture (heap
            // draws carry their heap set through `residency` instead).
            // Built before the command buffer exists so it is committed
            // and requested ahead of attachment; the guard holds it past
            // completion below (keep-until-done) on every exit path.
            let wrap_residency = WrapResidencyGuard(if residency.is_none() {
                sampled.and_then(|(texture, _)| self.render_wrap_residency_set(texture, &textures))
            } else {
                None
            });
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "render command buffer creation failed")
            })?;
            if let Some(set) = residency {
                if !command.respondsToSelector(sel!(useResidencySet:)) {
                    return Err(MetalError::new(
                        MetalError::RESIDENCY_UNAVAILABLE,
                        "MTLCommandBuffer lacks useResidencySet:",
                    ));
                }
                command.useResidencySet(set);
            }
            // The wrap set is advisory: attach it when the command buffer
            // supports it, never fail the draw over it.
            if let Some(set) = &wrap_residency.0 {
                if command.respondsToSelector(sel!(useResidencySet:)) {
                    command.useResidencySet(set);
                }
            }
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(&pipeline);
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            // SAFETY: Every buffer is allocated by this device, and the caller
            // validated that each bound stream is a non-empty multiple of four
            // bytes. A fixed draw always supplies three float4 records, and a
            // geometry draw binds only the slots the caller named.
            unsafe {
                if let Some((positions, colors)) = &fixed_buffers {
                    encoder.setVertexBuffer_offset_atIndex(Some(positions), 0, 0);
                    encoder.setVertexBuffer_offset_atIndex(Some(colors), 0, 1);
                }
                for (slot, buffer) in &geometry_vertex {
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                }
                for (slot, buffer) in &geometry_constants {
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                    encoder.setFragmentBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                }
                if let Some((tex, samp)) = sampled {
                    encoder.setFragmentTexture_atIndex(Some(tex), 0);
                    encoder.setFragmentSamplerState_atIndex(Some(samp.raw()), 0);
                }
                let vertex_count = geometry.map(|streams| streams.vertex_count).unwrap_or(3);
                encoder.drawPrimitives_vertexStart_vertexCount(
                    MTLPrimitiveType::Triangle,
                    0,
                    usize::try_from(vertex_count).unwrap_or(3),
                );
            }
            encoder.endEncoding();
            complete_command(&command)?;

            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            let mut output = Vec::with_capacity(target_count);
            for texture in &textures {
                let mut target = vec![0; pixels * 4];
                // SAFETY: GPU writes have completed, and the initialized output
                // allocation fits the entire shared texture with tightly packed rows.
                unsafe {
                    texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                        NonNull::from(target.as_mut_slice()).cast(),
                        width * 4,
                        region,
                        0,
                    );
                }
                output.push(target);
            }
            let gpu_start = command.GPUStartTime();
            let gpu_seconds = command.GPUEndTime() - gpu_start;
            let gpu_time = (gpu_start > 0.0 && gpu_seconds.is_finite() && gpu_seconds > 0.0)
                .then_some(gpu_seconds);
            Ok((output, gpu_time))
        })
    }
}

include!("render_parts/validations.rs");

include!("render_parts/depth.rs");

include!("render_parts/indexed.rs");

fn whole(width: usize, height: usize) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    }
}

include!("render_parts/blend.rs");

include!("render_parts/prepared_types.rs");

include!("render_parts/prepared_prepare.rs");
include!("render_parts/retained_queue.rs");
include!("render_parts/prepared_wrappers.rs");
include!("render_parts/prepared_impl.rs");

/// One draw in a prepared native attachment pass. The pipeline's color and
/// depth formats must match the pass; buffer bindings are checked against
/// Metal reflection. This is a bounded host API, not a console DSV contract.
pub struct PhoenixV366DepthDraw<'a> {
    pub pipeline: &'a PreparedRenderPipeline,
    pub vertex_buffers: &'a [MetalBufferStream<'a>],
    pub constants: &'a [MetalBufferStream<'a>],
    pub vertex_count: u32,
    pub depth: DepthState,
}

impl NativeCompute {
    /// Execute explicit color clear in its actual native pixel format.
    pub fn phoenix_v366_clear_color(
        &self,
        format: PreparedRenderTargetFormat,
        [w, h]: [usize; 2],
        rgba: [f32; 4],
    ) -> Result<Vec<u8>, MetalError> {
        if w == 0 || h == 0 || w > 4096 || h > 4096 || rgba.iter().any(|x| !x.is_finite()) {
            return Err(MetalError::new("V36.6 clear", "invalid extent or color"));
        }
        autoreleasepool(|_| {
            let texture = self.new_target(
                format.metal(),
                w,
                h,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&texture));
            // Clear+Store retained: the clear *is* this operation, and the
            // result is read back with `getBytes` below.
            color.setLoadAction(MTLLoadAction::Clear);
            color.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = rgba.map(f64::from);
            color.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.6 clear", "command buffer"))?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| MetalError::new("V36.6 clear", "encoder"))?;
            encoder.endEncoding();
            complete_command(&command)?;
            let bpp = format.phoenix_v366_bpp();
            let mut output = vec![0; w * h * bpp];
            // SAFETY: shared texture, GPU completion observed, exact allocation.
            unsafe {
                texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    w * bpp,
                    whole(w, h),
                    0,
                );
            }
            Ok(output)
        })
    }

    /// Native single-sample depth pass. Color is returned in its true storage
    /// representation; D32 depth is read back through the existing compute
    /// path. D32S8 uses an actual combined attachment, with stencil testing
    /// disabled, and returns color only. No depth state is inferred from MSL.
    pub fn phoenix_v366_depth_pass(
        &self,
        extent: [usize; 2],
        format: PreparedRenderTargetFormat,
        depth_format: PreparedDepthFormat,
        clear_color: [f32; 4],
        clear_depth: f32,
        draws: &[PhoenixV366DepthDraw<'_>],
    ) -> Result<(Vec<u8>, Option<Vec<f32>>), MetalError> {
        let [w, h] = extent;
        let pixels = w
            .checked_mul(h)
            .filter(|n| *n > 0 && *n <= MAX_PIXELS)
            .ok_or_else(|| MetalError::new("V36.6 depth pass", "invalid extent"))?;
        if !matches!(
            depth_format,
            PreparedDepthFormat::Depth32Float | PreparedDepthFormat::Depth32FloatStencil8
        ) || !clear_depth.is_finite()
            || !(0.0..=1.0).contains(&clear_depth)
            || clear_color.iter().any(|x| !x.is_finite())
            || draws.is_empty()
            || draws.len() > 16
        {
            return Err(MetalError::new(
                "V36.6 depth pass",
                "invalid attachment or draw count",
            ));
        }
        for d in draws {
            let p = d.pipeline;
            validate_geometry_streams(d.vertex_buffers, d.constants)?;
            if p.color_formats.as_slice() != [format]
                || p.depth_format != depth_format
                || p.sample_count != 1
                || d.vertex_count == 0
                || d.vertex_count > MAX_GEOMETRY_VERTICES
                || !d.vertex_count.is_multiple_of(3)
                || !p.fragment_texture_slots.is_empty()
                || !p.fragment_sampler_slots.is_empty()
                || p.vertex_buffer_slots.iter().any(|slot| {
                    !d.vertex_buffers
                        .iter()
                        .chain(d.constants.iter())
                        .any(|s| s.slot == *slot)
                })
                || p.fragment_buffer_slots
                    .iter()
                    .any(|slot| !d.constants.iter().any(|s| s.slot == *slot))
            {
                return Err(MetalError::new(
                    "V36.6 depth pass",
                    "pipeline attachment or reflected binding mismatch",
                ));
            }
        }
        autoreleasepool(|_| {
            let color = self.new_target(
                format.metal(),
                w,
                h,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            // Depth32Float depth is read back below by a compute dispatch,
            // so it needs ShaderRead usage, a Store and Private backing.
            // Depth32FloatStencil8 depth/stencil is never read back (this
            // API returns `None` for it) and the texture is local to this
            // call, so it lives only inside this pass: memoryless tile memory
            // with no backing allocation, paired with the DontCare store
            // below (memoryless attachments cannot be loaded or stored).
            let depth_read_back = depth_format == PreparedDepthFormat::Depth32Float;
            let depth_usage = if depth_read_back {
                MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead
            } else {
                MTLTextureUsage::RenderTarget
            };
            let depth_storage = if depth_read_back {
                MTLStorageMode::Private
            } else {
                MTLStorageMode::Memoryless
            };
            let depth = self.new_target(depth_format.metal(), w, h, depth_storage, depth_usage)?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&color));
            // Clear+Store retained: color is read back with `getBytes` below.
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = clear_color.map(f64::from);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            // DontCare store for the stencil format skips the TBDR tile
            // writeback of a texture nothing reads afterwards; the clear
            // values still define the in-pass depth/stencil state.
            let depth_store = if depth_read_back {
                MTLStoreAction::Store
            } else {
                MTLStoreAction::DontCare
            };
            let z = pass.depthAttachment();
            z.setTexture(Some(&depth));
            z.setLoadAction(MTLLoadAction::Clear);
            z.setClearDepth(f64::from(clear_depth));
            z.setStoreAction(depth_store);
            if depth_format == PreparedDepthFormat::Depth32FloatStencil8 {
                let stencil = pass.stencilAttachment();
                stencil.setTexture(Some(&depth));
                stencil.setLoadAction(MTLLoadAction::Clear);
                stencil.setClearStencil(0);
                stencil.setStoreAction(depth_store);
            }
            // Build all fallible buffers and depth states before beginning an encoder.
            let mut jobs = Vec::with_capacity(draws.len());
            for d in draws {
                let state = self.depth_state(d.depth)?;
                let mut buffers = Vec::new();
                for (stream, is_constant) in d
                    .vertex_buffers
                    .iter()
                    .map(|s| (s, false))
                    .chain(d.constants.iter().map(|s| (s, true)))
                {
                    buffers.push((
                        stream.slot,
                        is_constant,
                        self.new_stream_buffer(stream.bytes)?,
                    ));
                }
                jobs.push((state, buffers));
            }
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.6 depth pass", "command buffer"))?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| MetalError::new("V36.6 depth pass", "encoder"))?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: w as f64,
                height: h as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            for (draw, (state, buffers)) in draws.iter().zip(jobs.iter()) {
                encoder.setRenderPipelineState(&draw.pipeline.pipeline);
                encoder.setDepthStencilState(Some(state));
                for (slot, both, buffer) in buffers {
                    unsafe {
                        encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                        if *both {
                            encoder.setFragmentBuffer_offset_atIndex(
                                Some(buffer),
                                0,
                                usize::from(*slot),
                            );
                        }
                    }
                }
                unsafe {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        draw.vertex_count as usize,
                        1,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;
            let bpp = format.phoenix_v366_bpp();
            let mut output = vec![0; pixels * bpp];
            unsafe {
                color.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    w * bpp,
                    whole(w, h),
                    0,
                );
            }
            let depth = if depth_format == PreparedDepthFormat::Depth32Float {
                Some(
                    self.run(
                        DEPTH_READBACK,
                        "read_depth",
                        ComputeInput::Texture(&depth, pixels),
                    )?
                    .output
                    .into_iter()
                    .map(f32::from_bits)
                    .collect(),
                )
            } else {
                None
            };
            Ok((output, depth))
        })
    }
}

#[cfg(test)]
mod simple_pipeline_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestFlights = Mutex<std::collections::HashMap<u32, std::sync::Arc<SingleflightSlot<u32>>>>;

    /// Drive the production cache-then-singleflight composition against plain
    /// `HashMap` stores, so concurrency is exercised without a Metal device.
    fn test_cached_single_flight(
        cache: &Mutex<std::collections::HashMap<u32, u32>>,
        flights: &TestFlights,
        key: u32,
        build: impl FnOnce() -> Result<u32, MetalError>,
    ) -> Result<u32, MetalError> {
        cached_single_flight(
            flights,
            key,
            |key| {
                cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(key)
                    .copied()
            },
            build,
            |key, value| {
                cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(*key, *value);
            },
        )
    }

    /// Spin (bounded) until `expected` followers wait on `key`, so a leader
    /// releases only once the group it must deduplicate has really joined.
    fn wait_for_waiters(flights: &TestFlights, key: u32, expected: usize) {
        for _ in 0..10_000_000 {
            let slot = flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .map(std::sync::Arc::clone);
            if slot.is_some_and(|slot| slot.waiter_count() >= expected) {
                return;
            }
            std::thread::yield_now();
        }
        panic!("followers did not join key {key}");
    }

    #[test]
    fn identical_keys_reuse_one_entry() {
        let mut cache: RecencyCache<u32, u32> = RecencyCache::new();
        assert_eq!(cache.insert(7, 70, 4), (70, None));
        assert_eq!(cache.get(&7), Some(70));
        // A second creator of the same key gets the stored value, not a new one.
        assert_eq!(cache.insert(7, 71, 4), (70, None));
        assert_eq!(cache.len(), 1);
        let started = Instant::now();
        for _ in 0..100_000 {
            std::hint::black_box(cache.get(&7));
        }
        println!(
            "recency-cache hit latency (debug build): {:.1} ns/lookup",
            started.elapsed().as_nanos() as f64 / 100_000.0
        );
    }

    #[test]
    fn distinct_keys_coexist() {
        let mut cache: RecencyCache<u32, u32> = RecencyCache::new();
        cache.insert(1, 10, 4);
        cache.insert(2, 20, 4);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), Some(10));
        assert_eq!(cache.get(&2), Some(20));
    }

    #[test]
    fn bound_evicts_the_least_recently_used_key_only() {
        let mut cache: RecencyCache<u32, u32> = RecencyCache::new();
        cache.insert(1, 10, 2);
        cache.insert(2, 20, 2);
        // A hit on 1 makes 2 the least recently used entry.
        assert_eq!(cache.get(&1), Some(10));
        assert_eq!(cache.insert(3, 30, 2), (30, Some((2, 20))));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), Some(10));
        assert_eq!(cache.get(&2), None);
    }

    #[test]
    fn a_miss_never_disturbs_a_stored_key() {
        let mut cache: RecencyCache<u32, u32> = RecencyCache::new();
        cache.insert(1, 10, 2);
        assert_eq!(cache.get(&9), None);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&1), Some(10));
    }

    #[test]
    fn pipeline_key_covers_every_descriptor_input() {
        let descriptor = MTLRenderPipelineDescriptor::new();
        let key = |descriptor: &MTLRenderPipelineDescriptor, entries: [&str; 2], targets| {
            SimplePipelineKey::from_descriptor(
                7,
                LibraryIdentity::Text("shader".to_owned()),
                entries,
                descriptor,
                targets,
            )
        };
        let base = key(&descriptor, ["vertex_main", "fragment_main"], 1);
        assert_eq!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        // Entry names, target count, device and library identity.
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_other"], 1));
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 2));
        assert_ne!(
            base,
            SimplePipelineKey::from_descriptor(
                8,
                LibraryIdentity::Text("shader".to_owned()),
                ["vertex_main", "fragment_main"],
                &descriptor,
                1,
            )
        );
        assert_ne!(
            base,
            SimplePipelineKey::from_descriptor(
                7,
                LibraryIdentity::Text("other".to_owned()),
                ["vertex_main", "fragment_main"],
                &descriptor,
                1,
            )
        );
        // Every per-attachment and pipeline-wide descriptor input.
        // SAFETY: attachment slot zero exists on every render pipeline.
        let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        attachment.setWriteMask(MTLColorWriteMask::Alpha);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        attachment.setBlendingEnabled(true);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        attachment.setSourceRGBBlendFactor(MTLBlendFactor::SourceAlpha);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        descriptor.setRasterSampleCount(2);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        descriptor.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
        descriptor.setStencilAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
        assert_ne!(base, key(&descriptor, ["vertex_main", "fragment_main"], 1));
    }

    #[test]
    #[ignore = "requires a native Metal device"]
    fn identical_descriptors_create_one_native_pipeline() {
        let _serial = native_test_lock();
        let gpu = NativeCompute::new().expect("Metal device");
        clear_simple_pipeline_cache();
        let source = r"
#include <metal_stdlib>
using namespace metal;
vertex float4 cover(uint vertex_id [[vertex_id]]) {
    return float4(vertex_id == 1u ? 3.0 : -1.0, vertex_id == 2u ? 3.0 : -1.0, 0.5, 1.0);
}
fragment float4 paint_a() { return float4(1.0, 0.0, 0.0, 1.0); }
fragment float4 paint_b() { return float4(0.0, 1.0, 0.0, 1.0); }
";
        let vertices = [[0.0; 4]; 3];
        let colors = [[1.0, 0.0, 0.0, 1.0]; 3];
        let (len_before, hits_before, misses_before, _) = simple_pipeline_cache_snapshot();
        gpu.render_rgba8(
            source,
            ["cover", "paint_a"],
            &vertices,
            &colors,
            [2, 2],
            [0; 4],
        )
        .expect("first draw");
        gpu.render_rgba8(
            source,
            ["cover", "paint_a"],
            &vertices,
            &colors,
            [2, 2],
            [0; 4],
        )
        .expect("identical draw");
        let (len, hits, misses, _) = simple_pipeline_cache_snapshot();
        assert_eq!(len - len_before, 1, "identical descriptors share one state");
        assert_eq!(hits - hits_before, 1, "the second draw hits the cache");
        assert_eq!(misses - misses_before, 1);
        gpu.render_rgba8(
            source,
            ["cover", "paint_b"],
            &vertices,
            &colors,
            [2, 2],
            [0; 4],
        )
        .expect("distinct draw");
        let (len, ..) = simple_pipeline_cache_snapshot();
        assert_eq!(
            len - len_before,
            2,
            "a distinct descriptor creates a second state"
        );
    }

    // ---- Native (GPU) tests ----
    //
    // These are #[ignore]d like every GPU test in this crate and count ACTUAL
    // `MTLDevice::newRenderPipelineState` call-site entries through
    // `native_pipeline_creation_count`, not the simulated builder used by the
    // `simulated_*` tests below. Run them on a Metal host with:
    //
    //   cargo test -p xenora-metal --lib simple_pipeline_cache_tests -- --ignored --nocapture

    const NATIVE_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;
vertex float4 cover(uint vertex_id [[vertex_id]]) {
    return float4(vertex_id == 1u ? 3.0 : -1.0, vertex_id == 2u ? 3.0 : -1.0, 0.5, 1.0);
}
fragment float4 paint() { return float4(1.0, 0.0, 0.0, 1.0); }
";
    const NATIVE_ENTRIES: [&str; 2] = ["cover", "paint"];
    const NATIVE_VERTICES: [[f32; 4]; 3] = [[0.0; 4]; 3];
    const NATIVE_COLORS: [[f32; 4]; 3] = [[1.0, 0.0, 0.0, 1.0]; 3];
    /// Every pixel a full-viewport red triangle writes on a 2x2 target.
    const NATIVE_PIXELS: [u8; 16] = [
        255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
    ];

    fn native_render(gpu: &NativeCompute, source: &str) -> Vec<u8> {
        gpu.render_rgba8(
            source,
            NATIVE_ENTRIES,
            &NATIVE_VERTICES,
            &NATIVE_COLORS,
            [2, 2],
            [0; 4],
        )
        .expect("native draw")
    }

    fn native_descriptor(gpu: &NativeCompute) -> Retained<MTLRenderPipelineDescriptor> {
        let options = compile_options().expect("options");
        let library = gpu
            .compile_library(NATIVE_SOURCE, &options)
            .expect("library");
        let vertex = find_function(&library, NATIVE_ENTRIES[0]).expect("vertex");
        let fragment = find_function(&library, NATIVE_ENTRIES[1]).expect("fragment");
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment slot zero exists on every render pipeline.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(PIXEL_FORMAT);
        descriptor
    }

    #[test]
    #[ignore = "requires a native Metal device"]
    fn native_concurrent_identical_keys_create_one_pipeline() {
        let _serial = native_test_lock();
        for width in [1usize, 2, 4, 8] {
            clear_simple_pipeline_cache();
            reset_native_pipeline_creation_count();
            let start = std::sync::Barrier::new(width);
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..width)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            // Each thread owns a context; the pipeline cache
                            // and singleflight registry are process-global and
                            // keyed by device registry id + library identity.
                            let gpu = NativeCompute::new().expect("Metal device");
                            native_render(&gpu, NATIVE_SOURCE)
                        })
                    })
                    .collect();
                for handle in handles {
                    assert_eq!(handle.join().expect("thread"), NATIVE_PIXELS);
                }
            });
            assert_eq!(
                native_pipeline_creation_count(),
                1,
                "width {width}: one actual native creation for one identical-key group"
            );
            assert_eq!(simple_pipeline_cache_snapshot().0, 1, "width {width}");
        }
    }

    #[test]
    #[ignore = "requires a native Metal device"]
    fn native_concurrent_distinct_keys_create_one_pipeline_each() {
        let _serial = native_test_lock();
        for width in [1usize, 2, 4, 8] {
            clear_simple_pipeline_cache();
            reset_native_pipeline_creation_count();
            let start = std::sync::Barrier::new(width);
            // A trailing comment changes the library content id, so each
            // thread asks for a genuinely distinct key.
            let sources: Vec<String> = (0..width)
                .map(|index| format!("{NATIVE_SOURCE}\n// distinct pipeline key {index}\n"))
                .collect();
            std::thread::scope(|scope| {
                let handles: Vec<_> = sources
                    .iter()
                    .map(|source| {
                        scope.spawn(|| {
                            start.wait();
                            let gpu = NativeCompute::new().expect("Metal device");
                            native_render(&gpu, source)
                        })
                    })
                    .collect();
                for handle in handles {
                    assert_eq!(handle.join().expect("thread"), NATIVE_PIXELS);
                }
            });
            assert_eq!(
                native_pipeline_creation_count(),
                width,
                "width {width}: one actual native creation per distinct key"
            );
            assert_eq!(simple_pipeline_cache_snapshot().0, width, "width {width}");
        }
    }

    #[test]
    #[ignore = "requires a native Metal device"]
    fn native_failed_creation_is_not_cached_and_retries() {
        let _serial = native_test_lock();
        clear_simple_pipeline_cache();
        reset_native_pipeline_creation_count();
        let gpu = NativeCompute::new().expect("Metal device");
        let good = native_descriptor(&gpu);
        // No functions: Metal rejects this descriptor natively. The key is
        // held fixed across both calls to prove a failure is not cached.
        let bad = MTLRenderPipelineDescriptor::new();
        let key = SimplePipelineKey::from_descriptor(
            gpu.device().registryID(),
            LibraryIdentity::Text(NATIVE_SOURCE.to_owned()),
            NATIVE_ENTRIES,
            &bad,
            1,
        );
        assert!(
            gpu.cached_render_pipeline(&bad, key.clone()).is_err(),
            "native creation must fail for a descriptor without functions"
        );
        assert_eq!(native_pipeline_creation_count(), 1);
        assert_eq!(
            simple_pipeline_cache_snapshot().0,
            0,
            "failure is not stored"
        );
        gpu.cached_render_pipeline(&good, key)
            .expect("retry succeeds after a failed native creation");
        assert_eq!(
            native_pipeline_creation_count(),
            2,
            "retry created natively"
        );
        assert_eq!(simple_pipeline_cache_snapshot().0, 1);
    }

    #[test]
    #[ignore = "requires a native Metal device"]
    fn native_eviction_recreates_a_pipeline() {
        let _serial = native_test_lock();
        clear_simple_pipeline_cache();
        reset_native_pipeline_creation_count();
        let gpu = NativeCompute::new().expect("Metal device");
        let descriptor = native_descriptor(&gpu);
        let state = SharedSimplePipeline(gpu.build_render_pipeline(&descriptor).expect("pipeline"));
        let key = |index: usize| {
            SimplePipelineKey::from_descriptor(
                gpu.device().registryID(),
                LibraryIdentity::Text(format!("synthetic-{index}")),
                NATIVE_ENTRIES,
                &descriptor,
                1,
            )
        };
        let evicted = {
            let mut cache = lock_simple_pipelines();
            for index in 0..MAX_CACHED_SIMPLE_PIPELINES {
                cache.insert(key(index), state.clone());
            }
            assert_eq!(cache.pipelines.len(), MAX_CACHED_SIMPLE_PIPELINES);
            let (_, evicted) = cache.insert(key(MAX_CACHED_SIMPLE_PIPELINES), state.clone());
            evicted.expect("the bound evicts one entry").0
        };
        assert!(
            lock_simple_pipelines().get(&evicted).is_none(),
            "the least recently used key was evicted"
        );
        reset_native_pipeline_creation_count();
        gpu.cached_render_pipeline(&descriptor, evicted.clone())
            .expect("an evicted key recreates successfully");
        assert_eq!(native_pipeline_creation_count(), 1);
        assert!(lock_simple_pipelines().get(&evicted).is_some());
    }

    #[test]
    #[ignore = "requires a native Metal device"]
    fn native_reused_pipeline_renders_correct_output() {
        let _serial = native_test_lock();
        clear_simple_pipeline_cache();
        reset_native_pipeline_creation_count();
        let gpu = NativeCompute::new().expect("Metal device");
        let first = native_render(&gpu, NATIVE_SOURCE);
        let second = native_render(&gpu, NATIVE_SOURCE);
        assert_eq!(first, NATIVE_PIXELS, "the first draw is correct");
        assert_eq!(second, first, "the reused pipeline renders the same output");
        assert_eq!(native_pipeline_creation_count(), 1, "one native creation");
        assert_eq!(simple_pipeline_cache_snapshot().1, 1, "the second draw hit");
    }

    /// Simulated, not native: an injected builder stands in for PSO creation.
    #[test]
    fn simulated_concurrent_identical_keys_build_once() {
        for width in [1usize, 2, 4, 8] {
            let cache = Mutex::new(std::collections::HashMap::<u32, u32>::new());
            let flights: TestFlights = Mutex::new(std::collections::HashMap::new());
            let builds = AtomicUsize::new(0);
            let start = std::sync::Barrier::new(width);
            let elapsed = Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..width)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            let began = Instant::now();
                            let value = test_cached_single_flight(&cache, &flights, 7, || {
                                builds.fetch_add(1, Ordering::SeqCst);
                                if width > 1 {
                                    wait_for_waiters(&flights, 7, width - 1);
                                }
                                Ok(99)
                            })
                            .expect("single flight");
                            elapsed.lock().unwrap().push(began.elapsed());
                            value
                        })
                    })
                    .collect();
                for handle in handles {
                    assert_eq!(handle.join().expect("thread"), 99);
                }
            });
            assert_eq!(
                builds.load(Ordering::SeqCst),
                1,
                "width {width}: one native creation for one identical-key group"
            );
            let elapsed = elapsed.into_inner().unwrap();
            println!(
                "same-key width {width}: builds=1, slowest request {:?}, fastest {:?}",
                elapsed.iter().max().unwrap(),
                elapsed.iter().min().unwrap()
            );
        }
    }

    /// Simulated, not native: an injected builder stands in for PSO creation.
    #[test]
    fn simulated_concurrent_distinct_keys_build_concurrently() {
        for width in [1usize, 2, 4, 8] {
            let cache = Mutex::new(std::collections::HashMap::<u32, u32>::new());
            let flights: TestFlights = Mutex::new(std::collections::HashMap::new());
            let builds = AtomicUsize::new(0);
            let live = AtomicUsize::new(0);
            let peak = AtomicUsize::new(0);
            let start = std::sync::Barrier::new(width);
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..width)
                    .map(|index| {
                        let cache = &cache;
                        let flights = &flights;
                        let builds = &builds;
                        let live = &live;
                        let peak = &peak;
                        let start = &start;
                        scope.spawn(move || {
                            start.wait();
                            test_cached_single_flight(cache, flights, index as u32, || {
                                builds.fetch_add(1, Ordering::SeqCst);
                                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(now, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(30));
                                live.fetch_sub(1, Ordering::SeqCst);
                                Ok(index as u32)
                            })
                            .expect("single flight")
                        })
                    })
                    .collect();
                for (index, handle) in handles.into_iter().enumerate() {
                    assert_eq!(handle.join().expect("thread"), index as u32);
                }
            });
            assert_eq!(
                builds.load(Ordering::SeqCst),
                width,
                "width {width}: every distinct key builds"
            );
            if width > 1 {
                assert!(
                    peak.load(Ordering::SeqCst) > 1,
                    "width {width}: distinct keys build concurrently"
                );
            }
            println!(
                "distinct keys width {width}: builds={width}, peak concurrent builds={}",
                peak.load(Ordering::SeqCst)
            );
        }
    }

    /// Simulated, not native: an injected builder stands in for PSO creation.
    #[test]
    fn simulated_shared_failure_is_not_cached_and_allows_retry() {
        let cache = Mutex::new(std::collections::HashMap::<u32, u32>::new());
        let flights: TestFlights = Mutex::new(std::collections::HashMap::new());
        let builds = AtomicUsize::new(0);
        let errors = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let result = test_cached_single_flight(&cache, &flights, 7, || {
                            builds.fetch_add(1, Ordering::SeqCst);
                            wait_for_waiters(&flights, 7, 3);
                            Err(MetalError::new("test build", "synthetic failure"))
                        });
                        errors
                            .lock()
                            .unwrap()
                            .push(result.map_err(|error| error.detail));
                    })
                })
                .collect();
            for handle in handles {
                handle.join().expect("thread");
            }
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        let errors = errors.into_inner().unwrap();
        assert_eq!(errors.len(), 4);
        assert!(
            errors
                .iter()
                .all(|error| error.as_ref().unwrap_err().as_str() == "synthetic failure"),
            "every follower shares the leader's failure: {errors:?}"
        );
        // A failure is never stored, so the next request retries.
        assert_eq!(
            test_cached_single_flight(&cache, &flights, 7, || Ok(5)).expect("retry"),
            5
        );
        assert_eq!(cache.lock().unwrap().get(&7), Some(&5));
        println!("shared failure: builds=1 for 4 requests, retry built the stored value");
    }

    /// Simulated, not native: an injected builder stands in for PSO creation.
    #[test]
    fn simulated_leader_unwind_removes_the_flight_and_allows_retry() {
        let cache = Mutex::new(std::collections::HashMap::<u32, u32>::new());
        let flights: TestFlights = Mutex::new(std::collections::HashMap::new());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            test_cached_single_flight(&cache, &flights, 7, || panic!("synthetic leader unwind"))
        }));
        assert!(outcome.is_err());
        assert!(
            flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "the leader guard removes its flight"
        );
        assert_eq!(
            test_cached_single_flight(&cache, &flights, 7, || Ok(3)).expect("retry"),
            3
        );
        println!("leader unwind: flight removed, retry succeeded");
    }
}
