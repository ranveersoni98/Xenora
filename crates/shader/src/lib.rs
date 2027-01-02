// SPDX-License-Identifier: GPL-3.0-or-later

//! Verified compilation for Xenora's synthetic compute and graphics ABIs.

use std::collections::HashMap;
use std::fmt::{self, Write};

pub mod air;
mod graphics;
// PHOENIX_FIRST_LIGHT_V11
pub mod native_wave64;
// PHOENIX_FIRST_LIGHT_V13
pub mod wave64_execution;
// PHOENIX_FIRST_LIGHT_V14
pub mod native_resources;
pub mod native_v15;
pub use graphics::{
    ConstantBuffer, GraphicsAbi, InputRate, PIXEL_ENTRY_POINT, ScalarBuffer, ScalarConstant,
    TextureBinding, VERTEX_ENTRY_POINT, VertexAttribute, VertexBuffer, VertexFormat,
    compile_graphics, compile_graphics_with_abi, compile_graphics_with_stage_abi,
    compile_graphics_with_stage_abi_and_enabled_color_targets, validate_graphics_abi,
};

pub use xenora_decoder::Architecture;
use xenora_decoder::{
    BufferLoadWidth, BufferStoreWidth, CompareRelation, DataShareArithmeticOp, DataShareBitwiseOp,
    DataShareExchangeOp, DataShareMinMaxOp, DataSharePairStride, DataShareReadWidth,
    DataShareWriteWidth, Signedness, SoppControlOp,
};
use xenora_decoder::{
    DecodeError, DecodedInstruction, Instruction, PackedSelect, ScalarSource, ScalarUnaryOp,
    VectorAluOp, VectorAluVop3Op, VectorBinary, VectorCompareOp, VectorF16TernaryVop3Op,
    VectorLowering, VectorPacked, VectorSource, VectorTernary, VectorUnary, VectorVcc,
};

/// SGPR index of `vcc_lo`.
const VCC_LO: usize = 106;
/// SGPR index of `vcc_hi`.
const VCC_HI: usize = 107;
/// Scalar selector for the LDS base register M0.
const M0: usize = 124;
/// SGPR index of `exec_lo`.
const EXEC_LO: usize = 126;

/// Entry point of all kernels produced by this compiler.
pub const ENTRY_POINT: &str = "xenora_compute";
// PHOENIX_NATIVE_BATCH_V9: admit larger programs while retaining lifting fuel.
const MAX_CODE_BYTES: usize = 4096;

/// Output buffer size and initialization required by a translated compute kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeOutputMemory {
    /// Each invocation writes its own word. Use the diagnostic poison fill.
    LaneLocal,
    /// Indexed memory shares the dispatch-wide output image. Initialize it to zero.
    SharedIndexed,
    /// Flat memory output aperture contains four zero-initialized words per invocation.
    FlatAperture,
}

#[derive(Clone, Debug)]
pub struct CompiledShader {
    // Shared text payloads: a cache hit or a pipeline creation clones
    // this struct per pipeline (tens of thousands of times during a
    // guest PSO enumeration burst), and with `String` fields every
    // clone copied all three texts. `Arc<str>` makes the clone three
    // refcount bumps, mirroring `PreparedPipelineDesc::msl` and
    // `CompiledRdna2Pipeline::msl` in the loader/metal crates.
    pub disassembly: std::sync::Arc<str>,
    pub ir: std::sync::Arc<str>,
    pub msl: std::sync::Arc<str>,
    /// Compute output memory contract. Graphics pipelines have no compute output.
    pub compute_output: Option<ComputeOutputMemory>,
    /// Fragment sampler slots actually consumed by sampled operations,
    /// sorted and deduplicated. Empty for compute shaders and for pixel
    /// stages that only load texels. Metal reflection drops unused
    /// sampler arguments, so backend checks must compare against this
    /// used set rather than every declared binding.
    pub used_sampler_slots: Vec<u8>,
}

/// In-process memoization of whole translations, following the `larp`
/// oracle's shader-cache pattern (`larp-gpu` `shader_cache`): a translation
/// is a pure function of its input bytes, architecture, options/ABI and the
/// environment switches the lifter reads, so recompiling the same shader
/// for many pipelines (a title may build tens of thousands of pipelines
/// from far fewer distinct shaders) reuses the first result byte-for-byte.
/// Only successful translations are kept, and the compile itself runs
/// outside the lock.
///
/// Keys are 32-byte SHA-256 digests of the inputs, computed by streaming
/// the bytes through the hasher at the call sites. The former key was the
/// concatenated input `Vec<u8>` itself: every lookup copied the full
/// shader bytes into a fresh allocation and SipHash-hashed all of them
/// inside the `HashMap`, and every retained entry kept its own key copy
/// alive for the process life. A digest lookup hashes 32 bytes, and a
/// retained entry holds no byte copy (the same digest-key pattern the
/// loader's plan/slot86 caches already use).
///
/// Retention is bounded by charged bytes (key + the three shared texts,
/// which are retained once per entry regardless of clones) plus an entry
/// cap as a secondary guard. When full, arbitrary entries are evicted
/// down to a quarter below the budget instead of clearing the whole map:
/// the former clear-all at 2048 entries discarded every hot translation
/// at once, so a working set modestly larger than the cap (the guest
/// enumerates ~50k pipelines from a few thousand distinct shader/ABI
/// pairs) paid a full decode/lift/emit recompile per pipeline on nearly
/// every pass instead of reusing the first translation.
const TRANSLATION_CACHE_MAX_ENTRIES: usize = 8192;
const TRANSLATION_CACHE_BYTE_BUDGET: usize = 256 * 1024 * 1024;

/// One in-flight translation per digest key. The first caller for a key
/// becomes the leader and compiles outside every lock; later callers for
/// the same key wait on `done` and share the leader's result instead of
/// compiling the same shader again. Distinct keys have distinct flights,
/// so a slow translation never blocks another key.
struct TranslationFlight {
    /// `None` while the leader compiles, then the shared outcome.
    result: std::sync::Mutex<Option<Result<CompiledShader, CompileError>>>,
    done: std::sync::Condvar,
}

/// `(charged_bytes, translation)` per digest key, plus the in-flight
/// translations for keys currently being compiled.
struct TranslationCache {
    map: HashMap<[u8; 32], (usize, CompiledShader)>,
    bytes: usize,
    flights: HashMap<[u8; 32], std::sync::Arc<TranslationFlight>>,
}

static TRANSLATION_CACHE: std::sync::OnceLock<std::sync::Mutex<TranslationCache>> =
    std::sync::OnceLock::new();

fn translation_cache() -> &'static std::sync::Mutex<TranslationCache> {
    TRANSLATION_CACHE.get_or_init(|| {
        std::sync::Mutex::new(TranslationCache {
            map: HashMap::new(),
            bytes: 0,
            flights: HashMap::new(),
        })
    })
}

fn translation_cache_charge(shader: &CompiledShader) -> usize {
    32usize
        .saturating_add(shader.disassembly.len())
        .saturating_add(shader.ir.len())
        .saturating_add(shader.msl.len())
        .saturating_add(shader.used_sampler_slots.len())
}

// Keep the original key bytes without formatting a Debug string on every cache hit.
fn translation_architecture_tag(architecture: Architecture) -> &'static [u8] {
    match architecture {
        Architecture::Gfx1030 => b"Gfx1030",
    }
}

/// Feed the lifter-read environment switches into a cache-key hasher:
/// `lift` accepts different instruction forms depending on them, so a key
/// without them could serve a translation made under other settings.
fn push_translation_cache_env(hasher: &mut sha2::Sha256) {
    use sha2::Digest;
    for name in ["XENORA_PHOENIX_V63_INTERP_M0", "XENORA_SLOT86_TRACE"] {
        match std::env::var_os(name) {
            Some(value) => {
                hasher.update([1u8]);
                hasher.update((value.len() as u32).to_le_bytes());
                hasher.update(value.as_encoded_bytes());
            }
            None => hasher.update([0u8]),
        }
    }
}

/// Apple `os_signpost` interval around one cache-miss translation (the
/// decode/lift/emit closure in [`cached_translation`]). Follows the
/// generated-id pattern in `crates/metal/src/archive.rs`: a
/// process-lifetime log handle (category `DynamicTracing`, created once)
/// and one `os_signpost_enabled` check at `begin` — the single
/// enablement check per interval. When Instruments is not recording,
/// that check is false, no id is generated, and nothing is emitted, so
/// the interval costs ~nothing off-trace; `Drop` emits END with the
/// stored generated id without re-checking, keeping the pair matched on
/// every exit path (`?`, early return, unwind). Generated ids (not the
/// scheduler's exclusive id) because translations compile in parallel
/// on several pipeline-builder threads. Targets without the macOS
/// signpost ABI get a no-op interval of the same shape.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[used]
static SHADER_TRANSLATE_SIGNPOST_DSO: u8 = 0;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn _os_log_create(
        dso: *mut std::ffi::c_void,
        subsystem: *const std::ffi::c_char,
        category: *const std::ffi::c_char,
    ) -> *mut std::ffi::c_void;
    fn os_signpost_enabled(log: *mut std::ffi::c_void) -> bool;
    fn os_signpost_id_generate(log: *mut std::ffi::c_void) -> u64;
    fn _os_signpost_emit_with_name_impl(
        dso: *mut std::ffi::c_void,
        log: *mut std::ffi::c_void,
        signpost_type: u8,
        signpost_id: u64,
        name: *const std::ffi::c_char,
        format: *const std::ffi::c_char,
        buf: *mut u8,
        size: u32,
    );
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const SHADER_TRANSLATE_INTERVAL_BEGIN: u8 = 1;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const SHADER_TRANSLATE_INTERVAL_END: u8 = 2;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn shader_translate_signpost_log() -> *mut std::ffi::c_void {
    // Stored as an address: raw pointers are neither `Send` nor `Sync`
    // for the `OnceLock`, while `os_log_t` handles are thread-safe and
    // this one is process-lifetime.
    static LOG: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LOG.get_or_init(|| unsafe {
        _os_log_create(
            &raw const SHADER_TRANSLATE_SIGNPOST_DSO as *mut std::ffi::c_void,
            c"org.xenora.app".as_ptr(),
            c"DynamicTracing".as_ptr(),
        ) as usize
    }) as *mut std::ffi::c_void
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn shader_translate_signpost_emit(signpost_type: u8, signpost_id: u64, name: &std::ffi::CStr) {
    // SAFETY: `shader_translate_signpost_log` is process-lifetime,
    // `name` is a `&'static CStr`, and the empty format carries no
    // arguments. The buffer replicates the SDK macro's no-argument form
    // exactly: `__builtin_os_log_format_buffer_size("")` is 2 and the
    // packed bytes for an empty format are `00 00`, so a zeroed buffer
    // passed with size 2 matches `OS_LOG_CALL_WITH_FORMAT_NAME`.
    let mut buf = [0u64; 1];
    unsafe {
        _os_signpost_emit_with_name_impl(
            &raw const SHADER_TRANSLATE_SIGNPOST_DSO as *mut std::ffi::c_void,
            shader_translate_signpost_log(),
            signpost_type,
            signpost_id,
            name.as_ptr(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast::<u8>(),
            2,
        );
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn shader_translate_signpost_emit(_signpost_type: u8, _signpost_id: u64, _name: &std::ffi::CStr) {}

/// One `os_signpost` interval; `id == 0` (`OS_SIGNPOST_ID_NULL`, also
/// what id generation returns while disabled) is the inactive interval.
struct ShaderTranslateSignpost {
    id: u64,
    name: &'static std::ffi::CStr,
}

impl ShaderTranslateSignpost {
    fn begin(name: &'static std::ffi::CStr) -> Self {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let id = {
            let log = shader_translate_signpost_log();
            // SAFETY: `log` is the process-lifetime handle from
            // `shader_translate_signpost_log`. This is the interval's
            // single `os_signpost_enabled` check.
            let generated = unsafe {
                if log.is_null() || !os_signpost_enabled(log) {
                    0
                } else {
                    os_signpost_id_generate(log)
                }
            };
            if generated != 0 {
                shader_translate_signpost_emit(SHADER_TRANSLATE_INTERVAL_BEGIN, generated, name);
            }
            generated
        };
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let id = 0;
        Self { id, name }
    }
}

impl Drop for ShaderTranslateSignpost {
    fn drop(&mut self) {
        if self.id != 0 {
            shader_translate_signpost_emit(SHADER_TRANSLATE_INTERVAL_END, self.id, self.name);
        }
    }
}

/// Install one finished translation, evicting arbitrary entries until it
/// fits. The caller holds the cache lock.
fn insert_translation(cache: &mut TranslationCache, key: [u8; 32], shader: &CompiledShader) {
    let charge = translation_cache_charge(shader);
    // An entry that alone exceeds the budget is never cached; its
    // caller still gets the freshly compiled result, as on a miss.
    if charge > TRANSLATION_CACHE_BYTE_BUDGET {
        return;
    }
    if let Some((old_bytes, _)) = cache.map.remove(&key) {
        cache.bytes = cache.bytes.saturating_sub(old_bytes);
    }
    // Evict arbitrary entries (hash iteration order) until the new
    // entry fits with headroom: partial eviction keeps the hot
    // majority instead of the former clear-all at the cap. The
    // budget and cap both bound retained memory; an entry is only
    // ever skipped (never served wrongly) when they cannot fit it.
    while cache.bytes.saturating_add(charge) > TRANSLATION_CACHE_BYTE_BUDGET
        || cache.map.len() >= TRANSLATION_CACHE_MAX_ENTRIES
    {
        let Some(victim) = cache.map.keys().next().copied() else {
            break;
        };
        let (evicted_bytes, _) = cache
            .map
            .remove(&victim)
            .expect("victim key taken from the same map");
        cache.bytes = cache.bytes.saturating_sub(evicted_bytes);
    }
    if cache.bytes.saturating_add(charge) <= TRANSLATION_CACHE_BYTE_BUDGET {
        cache.bytes = cache.bytes.saturating_add(charge);
        cache.map.insert(key, (charge, shader.clone()));
    }
}

fn cached_translation(
    key: [u8; 32],
    compile: impl FnOnce() -> Result<CompiledShader, CompileError>,
) -> Result<CompiledShader, CompileError> {
    // Which side of the per-key flight this caller is on. The cache lock
    // is held only for the map check and the registration: compilation
    // runs outside every lock, so distinct keys never serialize.
    enum FlightRole {
        Leader(std::sync::Arc<TranslationFlight>),
        Follower(std::sync::Arc<TranslationFlight>),
    }
    let role = {
        let cache = translation_cache();
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, shader)) = cache.map.get(&key) {
            // Cheap now: the three texts are `Arc<str>`, so the clone
            // under the lock is three refcount bumps, not three copies.
            return Ok(shader.clone());
        }
        match cache.flights.get(&key) {
            Some(flight) => FlightRole::Follower(std::sync::Arc::clone(flight)),
            None => {
                let flight = std::sync::Arc::new(TranslationFlight {
                    result: std::sync::Mutex::new(None),
                    done: std::sync::Condvar::new(),
                });
                cache.flights.insert(key, std::sync::Arc::clone(&flight));
                FlightRole::Leader(flight)
            }
        }
    };
    let flight = match role {
        FlightRole::Follower(flight) => {
            // This caller will not compile: release its closure before
            // blocking. Poisoning is ignored (`into_inner`) so a
            // panicking participant cannot make the others panic, and
            // dropping this waiter's `Arc` on unwind is harmless: only
            // the leader removes the registry entry, which is freed once
            // the last participant leaves.
            drop(compile);
            let mut shared = flight.result.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(result) = shared.as_ref() {
                    return result.clone();
                }
                shared = flight.done.wait(shared).unwrap_or_else(|e| e.into_inner());
            }
        }
        FlightRole::Leader(flight) => flight,
    };
    // Signpost only the cache-miss translation itself (cache hits and
    // followers return above); the guard drops before the result is
    // published.
    let result = {
        let _signpost = ShaderTranslateSignpost::begin(c"shader_translate");
        compile()
    };
    // Settle the cache and the flight under one cache lock so a caller
    // arriving now sees either the cached translation or the finished
    // flight, never a second leader for the same key.
    {
        let cache = translation_cache();
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(shader) = &result {
            insert_translation(&mut cache, key, shader);
        }
        // Only the leader that registered this flight removes it, and
        // only while it is still the registered one (`Arc::ptr_eq`). A
        // follower never removes it, and a failed translation leaves no
        // entry behind, so a later request retries instead of replaying
        // the error.
        if cache
            .flights
            .get(&key)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &flight))
        {
            cache.flights.remove(&key);
        }
        let mut shared = flight.result.lock().unwrap_or_else(|e| e.into_inner());
        *shared = Some(result.clone());
        drop(shared);
        flight.done.notify_all();
    }
    result
}

/// Optional translation passes applied after verification.
///
/// Default options preserve the historical IR shape: constants from scalar
/// evaluation and immediates remain, pure vector expressions between
/// constants are not rewritten, and duplicate pure expressions are not reused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompileOptions {
    /// Replace pure vector unary/binary ops whose operands are already
    /// `const.u32` with a single constant. Floating-point ops fold only when
    /// the existing exact positive-normal rules accept the result. Loads,
    /// stores, lane masks, merges and branches are never folded.
    pub fold_constants: bool,
    /// Reuse the first result of an equivalent pure vector unary or binary
    /// expression. Equivalence is the same operation and the same operand
    /// values in the same order; constant operands compare by bit pattern.
    /// Loads, stores, constants, lane masks, merges, branches and other
    /// mask-dependent or side-effecting ops are never reused.
    pub eliminate_common_subexpressions: bool,
}

#[derive(Clone, Debug)]
pub enum CompileError {
    InvalidLength {
        bytes: usize,
    },
    Decode(DecodeError),
    GraphicsStage {
        stage: &'static str,
        error: Box<CompileError>,
    },
    GraphicsLink {
        reason: &'static str,
    },
    /// The explicit graphics ABI metadata is malformed or ambiguous.
    GraphicsAbi {
        reason: &'static str,
    },
    Verify {
        offset: usize,
        reason: &'static str,
    },
    /// An image sample must read descriptors that were loaded into s[8:19] by
    /// the synthetic binding ABI's `s_buffer_load_dwordx4` sequence.
    DescriptorProvenance {
        offset: usize,
        register: u8,
        expected: &'static str,
    },
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength { bytes } => write!(
                formatter,
                "fixture length must be a nonzero multiple of four up to {MAX_CODE_BYTES} bytes, got {bytes}"
            ),
            Self::Decode(error) => error.fmt(formatter),
            Self::GraphicsStage { stage, error } => write!(formatter, "{stage} shader: {error}"),
            Self::GraphicsLink { reason } => write!(formatter, "graphics linking: {reason}"),
            Self::GraphicsAbi { reason } => write!(formatter, "graphics ABI: {reason}"),
            Self::Verify { offset, reason } => {
                write!(
                    formatter,
                    "shader verification at byte 0x{offset:x}: {reason}"
                )
            }
            Self::DescriptorProvenance {
                offset,
                register,
                expected,
            } => write!(
                formatter,
                "shader verification at byte 0x{offset:x}: s{register} was not written by {expected}"
            ),
        }
    }
}

impl std::error::Error for CompileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::GraphicsStage { error, .. } => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Value(usize);

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "t{}", self.0)
    }
}

/// A statically tractable per-lane affine word index `lane * coefficient +
/// constant`. Multiplication and addition are accepted only while no lane of
/// the maximum synthetic dispatch can wrap a 32-bit VGPR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AffineIndex {
    coefficient: u64,
    constant: u64,
}

impl AffineIndex {
    const MAX_LANES: u64 = 4096;

    fn lane() -> Self {
        Self {
            coefficient: 1,
            constant: 0,
        }
    }

    fn constant(value: u32) -> Self {
        Self {
            coefficient: 0,
            constant: u64::from(value),
        }
    }

    fn valid(self) -> bool {
        self.coefficient
            .saturating_mul(Self::MAX_LANES - 1)
            .saturating_add(self.constant)
            <= u64::from(u32::MAX)
    }

    fn add(self, other: Self) -> Option<Self> {
        let result = Self {
            coefficient: self.coefficient.checked_add(other.coefficient)?,
            constant: self.constant.checked_add(other.constant)?,
        };
        result.valid().then_some(result)
    }

    fn scale(self, shift: u32) -> Option<Self> {
        if shift >= 32 {
            return None;
        }
        let factor = 1_u64 << shift;
        let result = Self {
            coefficient: self.coefficient.checked_mul(factor)?,
            constant: self.constant.checked_mul(factor)?,
        };
        result.valid().then_some(result)
    }

    fn at(self, lane: u64) -> u64 {
        self.coefficient * lane + self.constant
    }
}

/// One output-memory footprint: `width` consecutive words at the affine base.
#[derive(Clone, Copy, Debug)]
struct MemoryFootprint {
    base: AffineIndex,
    width: u8,
}

fn footprints_overlap(first: MemoryFootprint, second: MemoryFootprint) -> bool {
    // Solve `first.base(a) + i == second.base(b) + j` exactly over the bounded
    // lane domains. Iterating one side and solving the other affine equation
    // avoids a quadratic lane search while preserving the same result.
    for first_lane in 0..AffineIndex::MAX_LANES {
        let first_base = first.base.at(first_lane) as i128;
        for first_component in 0..i128::from(first.width) {
            for second_component in 0..i128::from(second.width) {
                let difference =
                    first_base + first_component - second.base.constant as i128 - second_component;
                let coefficient = second.base.coefficient as i128;
                if coefficient == 0 {
                    if difference == 0 {
                        return true;
                    }
                } else if difference >= 0
                    && difference % coefficient == 0
                    && difference / coefficient < AffineIndex::MAX_LANES as i128
                {
                    return true;
                }
            }
        }
    }
    false
}

fn self_disjoint(base: AffineIndex, width: u8) -> bool {
    // A positive stride of at least the access width keeps consecutive lanes
    // disjoint for every nonnegative lane. The bounded affine validator rules
    // out 32-bit wraparound, so no modular aliasing is hidden here.
    base.coefficient >= u64::from(width)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchLoadKind {
    U8,
    S8,
    U16,
    S16,
    Dword,
}

impl ScratchLoadKind {
    fn bytes(self) -> u8 {
        match self {
            Self::U8 | Self::S8 => 1,
            Self::U16 | Self::S16 => 2,
            Self::Dword => 4,
        }
    }

    fn mnemonic(self) -> &'static str {
        match self {
            Self::U8 => "u8",
            Self::S8 => "s8",
            Self::U16 => "u16",
            Self::S16 => "s16",
            Self::Dword => "u32",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchStoreKind {
    Byte,
    Short,
    Dword,
}

impl ScratchStoreKind {
    fn bytes(self) -> u8 {
        match self {
            Self::Byte => 1,
            Self::Short => 2,
            Self::Dword => 4,
        }
    }

    fn mnemonic(self) -> &'static str {
        match self {
            Self::Byte => "u8",
            Self::Short => "u16",
            Self::Dword => "u32",
        }
    }
}

#[derive(Clone, Copy)]
enum DsAtomicKind {
    Add,
    AddF32,
    Bitwise(DataShareBitwiseOp),
    MinMax(DataShareMinMaxOp),
    Arithmetic(DataShareArithmeticOp),
    Exchange(DataShareExchangeOp, Option<Value>),
}

#[derive(Clone, Copy)]
enum DsLaneSelection {
    Indexed {
        address: Value,
        byte_offset: u16,
        scatter: bool,
    },
    Swizzle(u16),
}

#[derive(Clone, Copy)]
enum Op {
    Load(BufferLoadWidth),
    /// The immutable dispatch index initially present in v0.
    LaneIndex,
    /// Byte offset of this lane within its Wave32 LDS span.
    DsLaneAddress,
    /// One component of an indexed input-buffer read.
    BufferLoad {
        address: Value,
        component: u8,
    },
    /// One component of an indexed output-buffer write.
    BufferStore {
        address: Value,
        value: Value,
        component: u8,
    },
    /// One component of an MTBUF typed-buffer read. `address` is already the
    /// record index scaled to dwords. Unlike component-wise MUBUF accesses,
    /// formatted typed-buffer accesses are all-or-nothing.
    TypedBufferLoad {
        address: Value,
        component: u8,
        components: u8,
    },
    /// One component of an MTBUF typed-buffer write under the same
    /// all-or-nothing bounds rule as [`Op::TypedBufferLoad`].
    TypedBufferStore {
        address: Value,
        value: Value,
        component: u8,
        components: u8,
    },
    /// Indexed wrapping unsigned add in the output buffer.
    BufferAtomicAdd {
        address: Value,
        value: Value,
    },
    /// Indexed compare-and-swap in the output buffer.
    BufferAtomicCmpSwap {
        address: Value,
        source: Value,
        compare: Value,
    },
    /// One component of a flat input-aperture read: word
    /// `(offset >> 2) + component`, zero where the input has no such word.
    FlatLoad {
        offset: Value,
        component: u8,
    },
    /// One component of a flat output-aperture write at word
    /// `(offset >> 2) + component`.
    FlatStore {
        offset: Value,
        value: Value,
        component: u8,
    },
    /// One component of a scratch private-memory read. Dword accesses read at
    /// byte offset `offset + component * 4`; subword accesses have only
    /// component zero. `width_bytes` is the whole instruction's access width;
    /// the bounded model returns zero for the whole access when any part is
    /// outside the 64-byte per-thread allocation.
    ScratchLoad {
        offset: Value,
        component: u8,
        width_bytes: u8,
        kind: ScratchLoadKind,
        imm: i16,
    },
    /// One component of a scratch private-memory write under the same
    /// whole-access bounds rule as [`Op::ScratchLoad`].
    ScratchStore {
        offset: Value,
        value: Value,
        component: u8,
        width_bytes: u8,
        kind: ScratchStoreKind,
        imm: i16,
    },
    /// One word of a scalar buffer load: `input[word]`, or the register's old
    /// value where the dispatch has no such word. Wave-uniform.
    ScalarLoad {
        word: u32,
        old: Value,
    },
    Constant(u32),
    Binary(Binary, Value, Value),
    Ternary(VectorTernary, Value, Value, Value),
    /// VOP3P packed 16-bit operation on two dword operands, with the per-half
    /// OP_SEL selection and CLAMP fields.
    Packed {
        op: VectorPacked,
        first: Value,
        second: Value,
        select: PackedSelect,
    },
    /// VOP3P packed 16-bit multiply-add on three dword operands.
    PackedMad {
        op: VectorPacked,
        first: Value,
        second: Value,
        third: Value,
        select: PackedSelect,
    },
    /// VOP3P integer dot product on two lane source dwords and a 32-bit
    /// accumulator, producing one dword.
    PackedDot(VectorPacked, Value, Value, Value),
    /// VOP3P packed binary16 form on two dword operands, with the low-half and
    /// high-half negate masks transported from the encoding.
    PackedF16 {
        op: VectorPacked,
        first: Value,
        second: Value,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    /// VOP3P packed binary16 fused multiply-add on three dword operands.
    PackedF16Fma {
        op: VectorPacked,
        first: Value,
        second: Value,
        third: Value,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    Unary(VectorUnary, Value),
    MergeLanes {
        mask: u32,
        active: Value,
        inactive: Value,
    },
    /// Per-lane select under a run-time EXEC mask: the lane keeps its previous
    /// value when its bit of the wave-uniform recomputed mask is clear.
    MergeRuntime {
        mask: Value,
        active: Value,
        inactive: Value,
    },
    Store {
        value: Value,
        width: BufferStoreWidth,
    },
    VccArithmetic {
        primitive: VectorVcc,
        left: Value,
        right: Value,
        mask: Value,
        flag: bool,
    },
    CarryMask {
        flag: Value,
        exec: u32,
        exec_runtime: Option<Value>,
    },
    ScalarBranch {
        target: usize,
        taken: bool,
    },
    /// Wave32 VOPC result: bit n is EXEC[n] & (lane n exists) & test(lane n).
    /// The value is wave-uniform; every thread computes it for its own wave.
    LaneMask {
        op: VectorCompareOp,
        /// Assembly name of the decoded encoding (`_e32` or `_e64`).
        name: &'static str,
        /// The explicit SGPR destination of the VOP3A encoding (IR text only).
        sdst: Option<usize>,
        src0: Value,
        src1: Value,
        high: Option<(Value, Value)>,
        /// VOP3A binary32 input modifier bits for SRC0/SRC1, zero otherwise.
        abs: u8,
        neg: u8,
        exec: u32,
        /// The run-time EXEC mask when the compare executes under one: the
        /// per-lane gate of the recomputation loop reads this wave-uniform
        /// value instead of the compile-time `exec` constant.
        exec_runtime: Option<Value>,
    },
    /// A wave-uniform SOPC or SOPK compare with a run-time operand: the SCC bit.
    ScalarTest {
        relation: CompareRelation,
        signed: bool,
        left: Value,
        right: Value,
    },
    /// A wave-uniform 64-bit SOPC equality compare (`s_cmp_{eq,lg}_u64`).
    ScalarTest64Eq {
        not_equal: bool,
        left_lo: Value,
        left_hi: Value,
        right_lo: Value,
        right_hi: Value,
    },
    /// A wave-uniform 32- or 64-bit SOPC bit test (`s_bitcmp{0,1}_b{32,64}`).
    ScalarBitTest {
        expected: bool,
        low: Value,
        high: Option<Value>,
        bit_index: Value,
    },
    /// A branch taken when `mask` is zero: `s_cbranch_vccz` on a lane-derived
    /// VCC_LO or `s_cbranch_scc0` on a run-time SCC (IR annotation only).
    RuntimeBranch {
        test: &'static str,
        mask: Value,
        target: usize,
    },
    /// The `s_branch` between the two parts of a run-time `if`/`else` (IR
    /// annotation only).
    RuntimeElse {
        target: usize,
    },
    /// Join after a runtime branch: the fall-through value when the mask is
    /// nonzero (branch not taken), else the value on the taken path.
    JoinRuntime {
        test: &'static str,
        mask: Value,
        fallthrough: Value,
        taken: Value,
    },
    /// The value is the earlier pure result `source`. The definition index stays
    /// so later operands do not need renumbering.
    Reuse(Value),
    /// DS indexed dword write at `address + offset` in the wave's bounded LDS.
    DsWrite {
        address: Value,
        value: Value,
        offset: u16,
        width: Option<DataShareWriteWidth>,
    },
    /// DS indexed pair of dword writes. When the scaled offsets are equal the
    /// second write is suppressed, as guide 10.4.3 requires.
    DsWrite2 {
        address: Value,
        first: Value,
        second: Value,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// DS indexed read. `second` is only an IR annotation for the second
    /// word of a DS_READ2 pair. `width` is `None` for dword and read2
    /// (u32) forms and `Some` for narrow byte/word forms.
    DsRead {
        address: Value,
        offset: u16,
        second: bool,
        width: Option<DataShareReadWidth>,
    },
    /// DS indexed dword atomic. A returning form yields the previous word.
    DsAtomic {
        kind: DsAtomicKind,
        address: Value,
        value: Value,
        offset: u16,
        returns: bool,
    },
    /// `s_barrier`: synchronize the synthetic workgroup's threadgroup memory.
    /// A wave-local LDS-hardware permutation with its issue-time EXEC mask.
    DsPermute {
        selection: DsLaneSelection,
        data: Value,
        previous: Option<Value>,
        exec: u32,
    },
    DsBarrier,
    /// MIMG 2D typed texel load: the selected channel of `tex0.read` as float bits.
    /// Coordinates and the mip are integer bit patterns. Out-of-range lanes read zero
    /// under Xenora's explicit bounded image-memory contract.
    ImageLoad {
        x: Value,
        y: Value,
        mip: Value,
        component: u8,
        explicit_mip: bool,
    },
    /// MIMG 2D resource-information query. `component` is 0 width, 1 height,
    /// 2 depth or 3 mip count. An out-of-range mip yields zero under Xenora's
    /// explicit bounded query contract.
    ImageGetResInfo {
        mip: Value,
        component: u8,
    },
    /// MIMG 2D typed texel store. The four values are the R,G,B,A source bits;
    /// unselected entries are ignored. Active out-of-range lanes or non-finite
    /// data set the typed-store fault word instead of writing.
    ImageStore {
        x: Value,
        y: Value,
        mip: Value,
        components: [Value; 4],
        dmask: u8,
        explicit_mip: bool,
        exec: u32,
    },
    /// Completion point of outstanding typed-image stores. Metal requires a
    /// texture-memory barrier before a later read can rely on those writes.
    ImageStoreBarrier,
    /// MIMG 2D texture sample: the selected channel of
    /// `tex0.sample(samp0, float2(u, v), level(lod))` as float bits. The texture
    /// and sampler are the synthetic ABI bindings, not register operands.
    /// `exec` is the compile-time EXEC mask: only its lanes check the sample
    /// domain (finite coordinates and, for `explicit_lod`, a whole mip level).
    Sample {
        u: Value,
        v: Value,
        lod: Value,
        component: u8,
        explicit_lod: bool,
        /// Whether `lod` is the leading instruction bias of IMAGE_SAMPLE_B and
        /// the coordinate operands are the following two address words.
        biased: bool,
        exec: u32,
    },
    /// MIMG 2D texture sample with explicit user derivatives. Xenora's
    /// bounded contract derives one exact integer mip from the maximum scaled
    /// derivative component, then samples that level.
    SampleD {
        dudx: Value,
        dvdx: Value,
        dudy: Value,
        dvdy: Value,
        u: Value,
        v: Value,
        component: u8,
        exec: u32,
    },
    /// MIMG 2D single-component gather. `component` is the DMASK-selected
    /// texture channel and `gather_index` selects one of the four texels in
    /// Xenora's documented counter-clockwise result order.
    Gather4 {
        u: Value,
        v: Value,
        component: u8,
        gather_index: u8,
        exec: u32,
    },
}

include!("lib_parts/emit.rs");

include!("lib_parts/compile.rs");

include!("lib_parts/helpers.rs");

include!("lib_parts/lower.rs");

#[cfg(test)]
mod tests {
    use super::{
        KnownBits, Name, Op, Value, VectorBinary, VectorUnary, eval_unary, eval_vector_binary,
        vector_expression,
    };

    #[test]
    fn refuses_dpp_even_when_exec_is_empty() {
        // LLVM gfx1030: s_mov_b32 exec_lo, 0; v_mov_b32_dpp v0, v1
        // quad_perm:[1,0,3,2] row_mask:0xf bank_mask:0xf; s_endpgm.
        let words = [0xbefe_0380_u32, 0x7e00_02fa, 0xff00_b101, 0xbf81_0000];
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert!(matches!(
            super::compile(super::Architecture::Gfx1030, &bytes),
            Err(super::CompileError::Verify {
                offset: 4,
                reason: "DPP-modified source is unsupported in MSL",
            })
        ));
    }

    /// Every foldable vector op must keep a matching MSL template and eval arm
    /// so the fold table cannot drift from emission. Match arms in
    /// `vector_expression` / `eval_vector_binary` / unary `expression` are
    /// exhaustive; this test calls both sides for each variant.
    #[test]
    fn every_foldable_vector_op_has_matching_msl_template() {
        for operation in [
            VectorBinary::Add,
            VectorBinary::Sub,
            VectorBinary::Xnor,
            VectorBinary::MinSigned,
            VectorBinary::MinUnsigned,
            VectorBinary::MaxSigned,
            VectorBinary::MaxUnsigned,
            VectorBinary::Mul24Signed,
            VectorBinary::Mul24Unsigned,
            VectorBinary::MulHi24Signed,
            VectorBinary::MulHi24Unsigned,
            VectorBinary::And,
            VectorBinary::Or,
            VectorBinary::Xor,
            VectorBinary::ShiftLeft,
            VectorBinary::ShiftRight,
            VectorBinary::ArithmeticShiftRight,
        ] {
            let expression = vector_expression(operation, "left", "right");
            assert!(
                !expression.is_empty(),
                "missing MSL template for {operation:?}"
            );
            let _ = eval_vector_binary(operation, 0x11, 0x22);
        }
        for operation in [
            VectorUnary::Not,
            VectorUnary::ReverseBits,
            VectorUnary::FindHighUnsigned,
            VectorUnary::FindLow,
            VectorUnary::FindHighSigned,
        ] {
            let expression = Op::Unary(operation, Value(0)).expression(&|v| Name::value(v), "", "");
            assert!(
                !expression.is_empty(),
                "missing MSL template for {operation:?}"
            );
            assert!(eval_unary(operation, 0x8000_0001).is_some());
        }
        for operation in [
            VectorUnary::TruncateF32,
            VectorUnary::CeilingF32,
            VectorUnary::RoundNearestEvenF32,
            VectorUnary::FloorF32,
        ] {
            let expression = Op::Unary(operation, Value(0)).expression(&|v| Name::value(v), "", "");
            assert!(!expression.contains("as_type"), "float op in {operation:?}");
            assert!(eval_unary(operation, 0x3fc0_0000).is_none());
        }
        for operation in [
            VectorUnary::ConvertI32ToF32,
            VectorUnary::ConvertU32ToF32,
            VectorUnary::ConvertUbyte0ToF32,
            VectorUnary::ConvertUbyte1ToF32,
            VectorUnary::ConvertUbyte2ToF32,
            VectorUnary::ConvertUbyte3ToF32,
        ] {
            let expression = Op::Unary(operation, Value(0)).expression(&|v| Name::value(v), "", "");
            assert!(!expression.contains("as_type"), "float op in {operation:?}");
            assert!(!expression.contains("float"), "float op in {operation:?}");
            assert!(eval_unary(operation, 0x0100_0001).is_none());
        }
    }

    #[test]
    fn propagates_known_bits_through_integer_operators() {
        let left = KnownBits::constant(0b1100);
        let right = KnownBits::constant(0b1010);
        let and = left.and(right);
        assert_eq!((and.zero, and.one), (!0b1000, 0b1000));
        let xor = left.xor(right);
        assert_eq!((xor.zero, xor.one), (!0b0110, 0b0110));
    }

    #[test]
    fn graphics_decode_is_memoized_by_content() {
        let code: Vec<u8> = [0xbf81_0000u32]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let (first_extent, first) =
            super::decode_native_graphics(super::Architecture::Gfx1030, &code).unwrap();
        let (second_extent, second) =
            super::decode_native_graphics(super::Architecture::Gfx1030, &code).unwrap();
        assert_eq!(first_extent, second_extent);
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "identical bytes must reuse the decoded instruction stream"
        );
        // Different bytes are a different entry, not a stale reuse.
        let other: Vec<u8> = [0xbf80_0000u32, 0xbf81_0000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let (_, third) =
            super::decode_native_graphics(super::Architecture::Gfx1030, &other).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &third));
    }
}

// PHOENIX_COMPUTE_BATCH_V8: reuse the production bounded decoder. A successful
// decode proves instruction framing/branch targets, not GPU execution.
pub fn phoenix_v8_native_decode_census(bytes: &[u8]) -> Result<(usize, usize), CompileError> {
    // PHOENIX_FIRST_LIGHT_V13: admit terminal code padding in native census only.
    let mut code = bytes;
    while code.ends_with(&0xbf9f0000u32.to_le_bytes()) {
        code = &code[..code.len() - 4];
    }
    if code.len() != bytes.len() && !code.ends_with(&0xbf810000u32.to_le_bytes()) {
        code = bytes;
    }
    let decoded = decode_fixture(Architecture::Gfx1030, code)?;
    let branches = decoded
        .iter()
        .filter(|i| i.branch_target().is_some())
        .count();
    Ok((decoded.len(), branches))
}

#[cfg(test)]
#[test]
fn phoenix_v8_native_decode_census_test() {
    assert_eq!(
        phoenix_v8_native_decode_census(&0xbf810000u32.to_le_bytes()).unwrap(),
        (1, 0)
    );
    assert!(phoenix_v8_native_decode_census(&[]).is_err());
    assert!(phoenix_v8_native_decode_census(&[0; 3]).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v9_native_marker_and_padding() {
    let w = [
        0xd580_2468u32,
        255 << 18,
        0x1234_5678,
        0xbf81_0000,
        0xbf80_0000,
    ];
    let bytes: Vec<u8> = w.iter().flat_map(|v| v.to_le_bytes()).collect();
    let decoded = decode_fixture(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[1].offset, 12);
    assert_eq!(decoded[1].instruction, Instruction::EndProgram);
    // A non-NOP following ENDPGM must not be removed.
    let mut bad = bytes[..16].to_vec();
    bad.extend_from_slice(&0xbf81_0000u32.to_le_bytes());
    assert_eq!(
        decode_fixture(Architecture::Gfx1030, &bad).unwrap().len(),
        3
    );
}

#[cfg(test)]
#[test]
fn phoenix_v13_native_padding() {
    let code: Vec<u8> = [0xbf810000u32, 0xbf9f0000, 0xbf9f0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert_eq!(phoenix_v8_native_decode_census(&code).unwrap(), (1, 0));
    assert!(phoenix_v8_native_decode_census(&0xbf9f0000u32.to_le_bytes()).is_err());
}

// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17

/// Native decoder coverage is not executable Metal coverage. Inventory the
/// actual decoded instruction variants without inventing a resource ABI.
pub fn phoenix_v26_instruction_inventory(
    mut code: &[u8],
) -> Result<std::collections::BTreeMap<String, usize>, &'static str> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 {
        return Err("invalid native corpus length");
    }
    while code.ends_with(&0xbf9f0000u32.to_le_bytes()) {
        code = &code[..code.len() - 4];
    }
    if code.is_empty() {
        return Err("padding-only native code");
    }
    let decoded = xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, code)
        .map_err(|_| "native decode failed")?;
    let mut count = std::collections::BTreeMap::new();
    for item in decoded {
        let debug = format!("{:?}", item.instruction);
        let name = debug
            .split(|c: char| c == '{' || c == '(' || c.is_whitespace())
            .next()
            .ok_or("missing instruction name")?;
        if name.is_empty() {
            return Err("empty instruction name");
        }
        *count.entry(name.to_owned()).or_insert(0) += 1;
    }
    Ok(count)
}
#[cfg(test)]
#[test]
fn phoenix_v26_inventory_fixture() {
    let counts = phoenix_v26_instruction_inventory(&0xbf810000u32.to_le_bytes()).unwrap();
    assert_eq!(counts.get("EndProgram"), Some(&1));
    assert!(phoenix_v26_instruction_inventory(&[]).is_err());
}
#[cfg(test)]
#[test]
#[ignore = "local authorized shader corpus required"]
fn phoenix_v26_inventory_corpus() {
    let dir = std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR").expect("capture directory");
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let e = entry.unwrap();
        if e.file_type().unwrap().is_file() && e.path().extension().is_some_and(|x| x == "rdna") {
            assert!(paths.len() < 128);
            paths.push(e.path());
        }
    }
    paths.sort();
    assert!(!paths.is_empty());
    let mut failures = 0usize;
    for path in paths {
        let code = std::fs::read(&path).unwrap();
        match phoenix_v26_instruction_inventory(&code) {
            Ok(count) => {
                let name = path.file_name().unwrap().to_string_lossy();
                for (op, n) in count {
                    println!("[V26-ISA] {name} {op} {n}");
                }
            }
            Err(e) => {
                failures += 1;
                println!("[V26-ISA-FAIL] {} {e}", path.display());
            }
        }
    }
    assert_eq!(failures, 0);
}

// PHOENIX_FIRST_LIGHT_V26

/// Required byte extents of fixed-offset scalar pointer loads. The result is
/// usable only with the validated direct-root compiler path, not as a general
/// pointer analysis: descriptor loads, dynamic offsets and pointer mutation
/// must not be mistaken for reads from the original root.
pub fn phoenix_v27_pointer_extents(
    code: &[u8],
) -> Result<std::collections::BTreeMap<u8, u32>, &'static str> {
    phoenix_v45_stage_extents(code, false)
}

/// Descriptor-quad reads (`s_buffer_load_*`) keyed by the resource SGPR base.
///
/// These are kept separate from [`phoenix_v45_stage_extents`] because a
/// descriptor's byte extent comes from the descriptor resolved at draw time,
/// not from a static root pointer. The value is the maximum byte end the shader
/// addresses inside that descriptor, so a caller can require that the bound
/// constant buffer is at least that large.
pub fn phoenix_v45_descriptor_loads(
    code: &[u8],
) -> Result<std::collections::BTreeMap<u8, u32>, &'static str> {
    phoenix_v65_descriptor_contract(code, false).map(|(static_bytes, _)| static_bytes)
}

pub fn phoenix_v65_descriptor_contract(
    code: &[u8],
    allow_dynamic: bool,
) -> Result<
    (
        std::collections::BTreeMap<u8, u32>,
        std::collections::BTreeSet<u8>,
    ),
    &'static str,
> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 {
        return Err("V45 native shader length");
    }
    let code = phoenix_v47_graphics_extent(code)?;
    if code.is_empty() {
        return Err("V45 padding-only program");
    }
    let decoded = xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, code)
        .map_err(|_| "V45 decode")?;
    let mut loads = std::collections::BTreeMap::<u8, u32>::new();
    let mut dynamic = std::collections::BTreeSet::<u8>::new();
    let mut ended = false;
    for item in decoded {
        if ended {
            return Err("V45 instruction after end program");
        }
        match item.instruction {
            Instruction::EndProgram => ended = true,
            Instruction::ScalarBufferLoad {
                resource,
                offset,
                dwords,
                soffset,
                ..
            } => {
                if offset % 4 != 0 || !matches!(dwords, 1 | 2 | 4 | 8 | 16) {
                    return Err("V65 scalar descriptor load shape");
                }
                if resource % 4 != 0 || u16::from(resource) + 4 > 106 {
                    return Err("V45 descriptor resource quad");
                }
                if let Some(r) = soffset {
                    if !allow_dynamic || r > 105 {
                        return Err("V46 scalar descriptor extent is not static");
                    }
                    dynamic.insert(resource);
                    continue;
                }
                let end = offset
                    .checked_add(u32::from(dwords) * 4)
                    .filter(|n| *n <= 65536)
                    .ok_or("V45 descriptor load extent exceeds 64 KiB")?;
                loads
                    .entry(resource)
                    .and_modify(|n| *n = (*n).max(end))
                    .or_insert(end);
            }
            _ => {}
        }
    }
    if !ended {
        return Err("V45 missing end program");
    }
    Ok((loads, dynamic))
}

/// PHOENIX_V45_STAGE_EXTENTS: the strict V27 direct-pointer analysis, but with
/// an explicit opt-in for descriptor-table loads.
///
/// When `allow_descriptors` is true, an `s_buffer_load` (a descriptor-quad
/// read) is admitted instead of rejected. Such a load names no static byte
/// extent: its size comes from the descriptor resolved at draw time, so it
/// contributes nothing to the returned direct-root extents. A direct
/// `s_load_dword` still records the fixed offset it reads. Callers must only
/// set the flag when the stage's root signature really binds a descriptor
/// table; the flag is not a licence to treat a raw pointer as a descriptor.
pub fn phoenix_v45_stage_extents(
    code: &[u8],
    allow_descriptors: bool,
) -> Result<std::collections::BTreeMap<u8, u32>, &'static str> {
    phoenix_v66_stage_pointers(code, allow_descriptors, false).map(|(extents, _)| extents)
}

/// PHOENIX_V66_DYNAMIC_SMEM: the V45 analysis plus register-offset `s_load`.
///
/// With `allow_dynamic`, `s_load_dword* s[d], s[b:b+1], sN offset:imm` is
/// admitted only when `s[b:b+1]` still holds the stage's entry user-data pair
/// at the load, i.e. it is a root pointer the host binds directly. Such a root
/// is recorded with the full 64 KiB SMEM window and returned in the dynamic
/// set; the host snapshots only the bytes that really belong to the guest
/// resource. A base that was overwritten (a pointer loaded from memory or
/// computed) is rejected with its provenance; it is never treated as a root.
pub fn phoenix_v66_stage_pointers(
    code: &[u8],
    allow_descriptors: bool,
    allow_dynamic: bool,
) -> Result<
    (
        std::collections::BTreeMap<u8, u32>,
        std::collections::BTreeSet<u8>,
    ),
    &'static str,
> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 {
        return Err("V27 native shader length");
    }
    let code = phoenix_v47_graphics_extent(code)?;
    if code.is_empty() {
        return Err("V27 padding-only program");
    }
    let decoded = xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, code)
        .map_err(|_| "V27 decode")?;
    let mut extents = std::collections::BTreeMap::<u8, u32>::new();
    let mut dynamic = std::collections::BTreeSet::<u8>::new();
    // V77-D: per-SGPR entry origin (which entry user-data word this SGPR
    // still holds), propagated through moves and merged across forward
    // regions and loop backedges instead of clearing on any branch.
    let mut origin: [Option<u8>; 256] =
        std::array::from_fn(|r| if r <= 105 { Some(r as u8) } else { None });
    let mut zero = [false; 256];
    let mut regions: Vec<(usize, [bool; 256])> = Vec::new();
    let mut loop_written: std::collections::HashMap<usize, [bool; 256]> =
        std::collections::HashMap::new();
    for (idx, item) in decoded.iter().enumerate() {
        let Some(target) = item.branch_target() else {
            continue;
        };
        if target >= item.offset {
            continue;
        }
        let Some(header_idx) = decoded.iter().position(|n| n.offset == target) else {
            continue;
        };
        let mut written = [false; 256];
        for n in &decoded[header_idx..idx] {
            if let Some(Some((dst, m))) = phoenix_v56_sgpr_effect(n.instruction) {
                for r in usize::from(dst)..(usize::from(dst) + usize::from(m)).min(256) {
                    written[r] = true;
                }
            }
        }
        loop_written.insert(target, written);
    }
    let mut loop_snapshots: std::collections::HashMap<usize, ([Option<u8>; 256], [bool; 256])> =
        std::collections::HashMap::new();
    let mut ended = false;
    for item in decoded {
        if ended {
            return Err("V27 instruction after end program");
        }
        match item.instruction {
            Instruction::EndProgram => ended = true,
            Instruction::NativeScalarPointerLoadReg {
                base,
                offset,
                dwords,
                dst,
                soffset,
            } => {
                if !allow_dynamic {
                    return Err("V55 dynamic SMEM requires live bounded root region");
                }
                if base % 2 != 0
                    || usize::from(base) + 2 > 106
                    || offset % 4 != 0
                    || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                    || usize::from(dst) + usize::from(dwords) > 106
                    || soffset > 105
                {
                    return Err("V66 invalid dynamic SMEM shape");
                }
                if item.branch_target().is_some() {
                    return Err("V66 dynamic SMEM in control flow");
                }
                let root = origin[usize::from(base)]
                    .filter(|r| {
                        *r <= 104
                            && (zero[usize::from(base) + 1]
                                || (origin[usize::from(base) + 1] == Some(r + 1) && r % 2 == 0))
                    })
                    .ok_or("V66 dynamic SMEM base is a derived pointer, not an entry root")?;
                extents.insert(root, 65536);
                dynamic.insert(root);
            }
            Instruction::ScalarPointerLoad {
                base,
                offset,
                dwords,
                dst,
            } => {
                if base % 2 != 0
                    || usize::from(base) + 2 > 106
                    || offset % 4 != 0
                    || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                    || usize::from(dst) + usize::from(dwords) > 106
                {
                    return Err("V27 invalid direct load");
                }
                let end = offset
                    .checked_add(u32::from(dwords) * 4)
                    .filter(|n| *n <= 65536)
                    .ok_or("V27 direct root extent exceeds 64 KiB")?;
                extents
                    .entry(base)
                    .and_modify(|n| *n = (*n).max(end))
                    .or_insert(end);
            }
            // A descriptor quad is not a raw 64-bit pointer. Keep refusing a
            // mixed direct/descriptor program unless the caller has proved the
            // stage binds the descriptor table that supplies this quad.
            Instruction::ScalarBufferLoad { .. } if !allow_descriptors => {
                return Err("V27 scalar descriptor ABI required");
            }
            Instruction::ScalarBufferLoad { .. } => {}
            _ => {}
        }
        // V77-D: forward branches open regions (merge written provenance
        // away at the target); proven loop backedges merge against the
        // header snapshot; any other backward branch clears tracking.
        while regions
            .last()
            .is_some_and(|(target, _)| *target == item.offset)
        {
            let (_, written) = regions.pop().unwrap();
            for r in 0..256 {
                if written[r] {
                    origin[r] = None;
                    zero[r] = false;
                }
            }
            if let Some((_, parent)) = regions.last_mut() {
                for r in 0..256 {
                    if written[r] {
                        parent[r] = true;
                    }
                }
            }
        }
        if loop_written.contains_key(&item.offset) {
            loop_snapshots.entry(item.offset).or_insert((origin, zero));
        }
        if let Some(target) = item.branch_target() {
            if target > item.offset {
                regions.push((target, [false; 256]));
            } else if let Some(written) = loop_written.get(&target) {
                if let Some((header_origin, header_zero)) = loop_snapshots.get(&target) {
                    for r in 0..256 {
                        if written[r]
                            && (origin[r] != header_origin[r] || zero[r] != header_zero[r])
                        {
                            origin[r] = None;
                            zero[r] = false;
                        }
                    }
                } else {
                    for r in 0..256 {
                        if written[r] {
                            origin[r] = None;
                            zero[r] = false;
                        }
                    }
                }
            } else {
                origin = [None; 256];
                zero = [false; 256];
                regions.clear();
                continue;
            }
        }
        if let Instruction::ScalarNop { cycles } = item.instruction
            && cycles & 0xf000 == 0x8000
        {
            let d = usize::from((cycles & 127) as u8);
            let n = usize::from(((cycles >> 7) & 31) as u8);
            for r in d..(d + n).min(256) {
                origin[r] = None;
                zero[r] = false;
            }
        }
        let prior_origin = origin;
        let prior_zero = zero;
        match phoenix_v56_sgpr_effect(item.instruction) {
            Some(Some((dst, n))) => {
                for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                    origin[r] = None;
                    zero[r] = false;
                }
                match item.instruction {
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::MovB32,
                        dst,
                        src: ScalarSource::Register(src),
                    } if dst <= 105 && src <= 105 => {
                        origin[usize::from(dst)] = prior_origin[usize::from(src)];
                        zero[usize::from(dst)] = prior_zero[usize::from(src)];
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::MovB32,
                        dst,
                        src: ScalarSource::Immediate(0),
                    } if dst <= 105 => {
                        zero[usize::from(dst)] = true;
                    }
                    Instruction::NativeMaskPair {
                        dst,
                        src,
                        wqm: false,
                    } if dst <= 104 && src <= 104 => {
                        let (d, a) = (usize::from(dst), usize::from(src));
                        origin[d] = prior_origin[a];
                        origin[d + 1] = prior_origin[a + 1];
                        zero[d] = prior_zero[a];
                        zero[d + 1] = prior_zero[a + 1];
                    }
                    Instruction::ScalarAlu {
                        op,
                        dst,
                        src0,
                        src1,
                    } if dst <= 105
                        && matches!(
                            op,
                            xenora_decoder::ScalarAluOp::AddI32
                                | xenora_decoder::ScalarAluOp::AddU32
                        ) =>
                    {
                        let reg = match (src0, src1) {
                            (ScalarSource::Register(r), ScalarSource::Immediate(0))
                            | (ScalarSource::Immediate(0), ScalarSource::Register(r))
                                if r <= 105 =>
                            {
                                Some(r)
                            }
                            _ => None,
                        };
                        if let Some(r) = reg {
                            origin[usize::from(dst)] = prior_origin[usize::from(r)];
                            zero[usize::from(dst)] = prior_zero[usize::from(r)];
                        }
                    }
                    Instruction::ScalarImmediate {
                        op: xenora_decoder::ScalarImmediateOp::AddkI32,
                        dst,
                        simm16,
                    } if dst <= 105 && simm16 == 0 => {
                        origin[usize::from(dst)] = prior_origin[usize::from(dst)];
                        zero[usize::from(dst)] = prior_zero[usize::from(dst)];
                    }
                    _ => {}
                }
            }
            Some(None) => {}
            None => {
                origin = [None; 256];
                zero = [false; 256];
            }
        }
        if let Some((_, written)) = regions.last_mut() {
            if let Some(Some((dst, n))) = phoenix_v56_sgpr_effect(item.instruction) {
                for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                    written[r] = true;
                }
            }
        }
    }
    if !ended {
        return Err("V27 missing end program");
    }
    // A static load from a dynamic root reads inside the same 64 KiB window.
    Ok((extents, dynamic))
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_smem_root_contract() {
    let raw = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    // s_lshl_b32 s14, s2, 4 ; s_load_dwordx4 s[0:3], s[16:17], s14 ; wait ; end
    let ok = raw(&[0x8f0e8402, 0xf4080008, 0x1c000000, 0xbf8cc07f, 0xbf810000]);
    assert!(phoenix_v45_stage_extents(&ok, false).is_err());
    let (e, d) = phoenix_v66_stage_pointers(&ok, false, true).unwrap();
    assert_eq!(e.get(&16), Some(&65536));
    assert!(d.contains(&16));
    // Base overwritten by an earlier load: a derived pointer, never a root.
    let derived = raw(&[
        0xf4040400, 0xfa000000, 0xbf8cc07f, 0xf4080008, 0x1c000000, 0xbf8cc07f, 0xbf810000,
    ]);
    assert_eq!(
        phoenix_v66_stage_pointers(&derived, false, true).unwrap_err(),
        "V66 dynamic SMEM base is a derived pointer, not an entry root"
    );
    // Compact pair: s_mov_b32 s20, s16 ; s_mov_b32 s21, 0 ; index ; load from s[20:21].
    let compact = raw(&[
        0xbe80_0000 | (20 << 16) | (3 << 8) | 16,
        0xbe80_0000 | (21 << 16) | (3 << 8) | 0x80,
        0x8f0e8402,
        0xf408000a,
        0x1c000000,
        0xbf8cc07f,
        0xbf810000,
    ]);
    let (e, d) = phoenix_v66_stage_pointers(&compact, false, true).unwrap();
    assert_eq!(e.get(&16), Some(&65536));
    assert!(d.contains(&16));
    // A nonzero high word proves no zero: still a derived pointer.
    let nonzero_hi = raw(&[
        0xbe80_0000 | (20 << 16) | (3 << 8) | 16,
        0xbe80_0000 | (21 << 16) | (3 << 8) | 0x81,
        0x8f0e8402,
        0xf408000a,
        0x1c000000,
        0xbf8cc07f,
        0xbf810000,
    ]);
    assert_eq!(
        phoenix_v66_stage_pointers(&nonzero_hi, false, true).unwrap_err(),
        "V66 dynamic SMEM base is a derived pointer, not an entry root"
    );
    // s_addk_i32 s20, 0 preserves the compact pair; a nonzero addk does not.
    let addk0 = raw(&[
        0xbe80_0000 | (20 << 16) | (3 << 8) | 16,
        0xbe80_0000 | (21 << 16) | (3 << 8) | 0x80,
        0xb000_0000 | (15 << 23) | (20 << 16),
        0x8f0e8402,
        0xf408000a,
        0x1c000000,
        0xbf8cc07f,
        0xbf810000,
    ]);
    assert!(phoenix_v66_stage_pointers(&addk0, false, true).is_ok());
    let addk4 = raw(&[
        0xbe80_0000 | (20 << 16) | (3 << 8) | 16,
        0xbe80_0000 | (21 << 16) | (3 << 8) | 0x80,
        0xb000_0000 | (15 << 23) | (20 << 16) | 4,
        0x8f0e8402,
        0xf408000a,
        0x1c000000,
        0xbf8cc07f,
        0xbf810000,
    ]);
    assert_eq!(
        phoenix_v66_stage_pointers(&addk4, false, true).unwrap_err(),
        "V66 dynamic SMEM base is a derived pointer, not an entry root"
    );
    // The Wave64 gate admits the scalar load itself.
    assert!(phoenix_v33b_graphics_code(&ok, false).is_ok());
}
#[cfg(test)]
#[test]
fn phoenix_v27_pointer_extent_fixture() {
    let code: Vec<u8> = [0xf4080202u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let e = phoenix_v27_pointer_extents(&code).unwrap();
    assert_eq!(e.get(&4), Some(&80));
    assert!(phoenix_v27_pointer_extents(&code[..8]).is_err());
    assert!(phoenix_v27_pointer_extents(&[]).is_err());
}

// PHOENIX_FIRST_LIGHT_V27

// PHOENIX_FIRST_LIGHT_V33B: a Wave64 declaration does not by itself require
// lane exchange. Admit only a statically lane-independent graphics subset.
// The actual graphics compiler must still validate all inputs and linkage.
// PHOENIX_V65_SCALAR_SSA: no SCC consumers are admitted here.
pub(crate) fn phoenix_v65_scalar_op(op: xenora_decoder::ScalarAluOp) -> bool {
    use xenora_decoder::ScalarAluOp::*;
    matches!(
        op,
        LshlB32
            | LshrB32
            | AshrI32
            | AddU32
            | AddI32
            | SubU32
            | SubI32
            | AndB32
            | OrB32
            | XorB32
            | Andn2B32
            | MulI32
            | MinU32
            | MaxU32
            | MinI32
            | MaxI32
            | Lshl1AddU32
            | Lshl2AddU32
            | Lshl3AddU32
            | Lshl4AddU32
    )
}
#[test]
fn wave64_graphics_admits_compressed_high_targets() {
    // exp mrt4 v8, v9 compr vm; exp mrt7 v8, v9 compr done vm; s_endpgm
    let code: Vec<_> = [0xf800_144fu32, 0x0908, 0xf800_1c7f, 0x0908, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert_eq!(
        phoenix_v33b_graphics_code(&code, false),
        Ok(code.as_slice())
    );
}

/// True when a Gfx1030 graphics stage contains a texture-read instruction
/// (`image_sample*`, `image_gather4*` or `image_load`).
///
/// The V36 Wave64 graphics compiler does not model texture sampling: its
/// emit has no arm for those forms and rejects them as "not admitted", so a
/// pipeline whose stages contain one can never bind through that route. The
/// caller that chooses between the V36 route and the RDNA2 lifter uses this
/// predicate to pick the lifter, which does emit `texture2d<float,
/// access::sample>` reads and the matching `.sample(...)` calls.
///
/// A decode failure reports `false`: this is a routing hint, not a
/// validation, and the compile that follows must surface the real
/// diagnostic rather than be pre-empted by this check.
pub fn graphics_code_samples_image(code: &[u8]) -> bool {
    let Ok((_, decoded)) = decode_native_graphics(Architecture::Gfx1030, code) else {
        return false;
    };
    decoded.iter().any(|d| {
        matches!(
            d.instruction,
            Instruction::ImageSampleLz { .. }
                | Instruction::ImageSampleL { .. }
                | Instruction::ImageSampleB { .. }
                | Instruction::ImageSampleD { .. }
                | Instruction::ImageGather4 { .. }
                | Instruction::ImageLoad { .. }
                | Instruction::NativeImageSample2d { .. }
                | Instruction::NativeImageSample2dArray { .. }
        )
    })
}

pub fn phoenix_v33b_graphics_code(code: &[u8], wave32: bool) -> Result<&[u8], &'static str> {
    let (code, decoded) = decode_native_graphics(Architecture::Gfx1030, code)?;
    if wave32 {
        return Ok(code);
    }
    let source_ok = |s: VectorSource| {
        matches!(
            s,
            VectorSource::Register(_) | VectorSource::Immediate(_) | VectorSource::Scalar(0..=105)
        )
    };
    for d in decoded.iter() {
        let safe = match d.instruction {
            // PHOENIX_V63_INTERPOLATION: stage-specific validation remains in SSA lift.
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 124,
                src: ScalarSource::Register(10 | 12 | 14),
            } => std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v| v == "1"),
            // V88: EXEC_LO restore from an ordinary SGPR (`s_mov_b32
            // exec_lo, s9`, splash PS prologue at offset 28). The lifter
            // admits it only when no EXEC branch consumes the mask later
            // in the stage; the gate admits the shape here.
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 124,
                src: ScalarSource::Register(0..=105),
            } => true,
            // V77-D: s_and_b64 vcc, exec, cmp_pair (masklogic-to-VCC) is
            // lane-local at full EXEC; the lifter enforces that the other
            // operand is the most recent mixed compare destination.
            Instruction::NativeMaskLogic {
                dst: 106, op: 0, ..
            } => true,
            // s_andn2_b64 vcc, exec, vcc (word 0x8aea6a7e at 709-PS
            // offset 3952 / 711-PS offset 3896): the lifter inverts
            // lane_vcc at full EXEC; only this exact proven shape is
            // admitted (reversed operands stay rejected).
            Instruction::NativeMaskLogic {
                dst: 106,
                src0: 126,
                src1: 106,
                op: 3,
            } => true,
            // V77-D: exec-save s_andn2_b64 saved, exec, cmp_pair: the
            // lifter records exec-derived mask provenance for the restore
            // AND and poisons the pair as data.
            Instruction::NativeMaskLogic {
                dst,
                src0,
                src1,
                op: 3,
            } if dst <= 104 && dst % 2 == 0 && (src0 == 126 || src1 == 126) => true,
            Instruction::VectorCndmaskVop3 { src0, src1, .. } => source_ok(src0) && source_ok(src1),
            // V77-D: exact-word s_mov_b32 null, 0 form; destination is
            // discarded, so it is a no-op in the per-lane SSA lifter.
            Instruction::NativeNullMove => true,
            // PHOENIX_V62_MIXED_F32
            Instruction::NativeBinaryF32Vop3 { src0, src1, .. } => {
                source_ok(src0) && source_ok(src1)
            }
            // PHOENIX_V60_INDEXED_CBV: actual binding and bounds checked by lift.
            Instruction::BufferLoad {
                width: xenora_decoder::BufferLoadWidth::Dwordx4,
                ..
            } => true,
            // PHOENIX_V59_LANE_MASK
            Instruction::VectorCompare { op, src0, .. }
                if matches!(
                    op,
                    xenora_decoder::VectorCompareOp::CmpFF32
                        | xenora_decoder::VectorCompareOp::CmpLtF32
                        | xenora_decoder::VectorCompareOp::CmpEqF32
                        | xenora_decoder::VectorCompareOp::CmpGtF32
                        | xenora_decoder::VectorCompareOp::CmpLeF32
                        | xenora_decoder::VectorCompareOp::CmpGeF32
                        | xenora_decoder::VectorCompareOp::CmpLgF32
                        | xenora_decoder::VectorCompareOp::CmpNeqF32
                        | xenora_decoder::VectorCompareOp::CmpNgeF32
                        | xenora_decoder::VectorCompareOp::CmpNleF32
                        | xenora_decoder::VectorCompareOp::CmpNltF32
                        | xenora_decoder::VectorCompareOp::CmpNgtF32
                        | xenora_decoder::VectorCompareOp::CmpNlgF32
                        | xenora_decoder::VectorCompareOp::CmpOF32
                        | xenora_decoder::VectorCompareOp::CmpUF32
                        | xenora_decoder::VectorCompareOp::CmpEqU32
                        | xenora_decoder::VectorCompareOp::CmpNeU32
                ) =>
            {
                source_ok(src0)
            }
            Instruction::NativeCndmaskImmediate { .. } => true,
            // PHOENIX_V59_RCP
            Instruction::NativeRcpF32 { src, .. } => source_ok(src),
            Instruction::NativeSqrtF32 { src, .. } => source_ok(src),
            Instruction::NativeCosF32 { src, .. } => source_ok(src),
            Instruction::NativeSinF32 { src, .. } => source_ok(src),
            // Lane-local unary exp2 (AMD v_exp_f32 is 2^x), same class as
            // rcp/sqrt/cos/sin above; the lifter lowers it identically.
            Instruction::NativeExpF32 { src, .. } => source_ok(src),
            // Lane-local unary log2 (AMD v_log_f32), same class.
            Instruction::NativeLogF32 { src, .. } => source_ok(src),
            // PHOENIX_V70_READFIRSTLANE: admitted by the gate; the lifter
            // additionally proves the source lane-uniform (or the wave
            // compilers execute the true lane-0 read).
            Instruction::NativeReadFirstLane { src, .. } => source_ok(src),
            // PHOENIX_V70_EXEC_REGION: EXEC-setting compares and the
            // structured BranchExecZero are admitted; the lifter merges
            // the region with per-lane selects (no independent waves).
            Instruction::NativeCmpxEqU32Mixed { src0, .. } => source_ok(src0),
            // V77-D: float EXEC compare, scalar SSA compare/select, and
            // SCC branches are wave-width independent in the lifter
            // (predicate provenance is enforced there).
            Instruction::NativeCmpxF32 { src0, .. } => source_ok(src0),
            Instruction::ScalarCompare { .. } => true,
            Instruction::ScalarCselectB64 { .. } => true,
            Instruction::BranchSccZero { .. } | Instruction::BranchSccNonzero { .. } => true,
            Instruction::Branch { target } if target > d.offset => true,
            Instruction::NativeReadLane { .. } => true,
            Instruction::NativeCmpVop3Mixed { src0, src1, .. } => {
                source_ok(src0) && source_ok(src1)
            }
            Instruction::NativeCmpxEqU32 { .. } => true,
            Instruction::BranchExecZero { .. } => true,
            // Symmetric skip edge (relocation already merges it); the
            // lifter opens the same frame with an inverted predicate.
            Instruction::BranchExecNonzero { .. } => true,
            Instruction::BranchVccZero { .. } => true,
            Instruction::BranchVccNonzero { .. } => true,
            // PHOENIX_V59_LEGACY
            Instruction::VectorFloatAluVop3 {
                src0,
                src1,
                abs,
                neg,
                ..
            } => abs < 4 && neg < 4 && source_ok(src0) && source_ok(src1),
            // PHOENIX_V59_SYNCHRONOUS_WAITS
            Instruction::WaitLoad
            | Instruction::WaitStore
            | Instruction::NativeWaitCounts { .. } => true,
            Instruction::ScalarNop { .. }
            | Instruction::VectorNop
            | Instruction::InstructionPrefetch { .. }
            | Instruction::EndProgram => true,
            Instruction::MoveB32 { src, .. } | Instruction::VectorUnary { src, .. } => {
                source_ok(src)
            }
            Instruction::NativeFmaF32 { sources, .. } => sources.into_iter().all(source_ok),
            // PHOENIX_V51_MASK_RESOURCE: actual lift must prove raster mask invariance.
            Instruction::NativeMaskLogic {
                dst: 126, op: 0, ..
            } => true,
            // s_andn2_b64 exec, s[0:1], exec (word 0x8afe7e00 at
            // 709-PS offset 4048 / 711-PS offset 3992): only this
            // exact proven shape; the lifter requires saved-mask
            // provenance for s[0:1] and combines predicates.
            Instruction::NativeMaskLogic {
                dst: 126,
                src0: 0,
                src1: 126,
                op: 3,
            } => true,
            // PHOENIX_V81_GENERIC_MASKLOGIC: aligned ordinary-pair logic
            // (the measured guest PS shape is s_or_b64 s[0:1], s[0:1],
            // s[2:3] combining two saved-mask pairs). The graphics lifter
            // models both the per-half scalar data op and the saved-mask
            // predicate combination, so no separate wave executor is
            // involved. VCC/EXEC destinations stay outside this subset.
            Instruction::NativeMaskLogic {
                dst, src0, src1, ..
            } if dst <= 104
                && dst % 2 == 0
                && src0 <= 104
                && src0 % 2 == 0
                && src1 <= 104
                && src1 % 2 == 0 =>
            {
                true
            }
            Instruction::NativeMaskPair { .. } | Instruction::NativeFloatTriple { .. } => true,
            Instruction::NativeFloatTripleMixed { sources, .. } => {
                sources.into_iter().all(source_ok)
            }
            Instruction::NativeFmacF32 { src0, src1, .. } => source_ok(src0) && source_ok(src1),
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 0..=105,
                src,
            } => matches!(
                src,
                ScalarSource::Immediate(_) | ScalarSource::Register(0..=105)
            ),
            Instruction::ScalarImmediate {
                op, dst: 0..=105, ..
            } => matches!(
                op,
                xenora_decoder::ScalarImmediateOp::MovkI32
                    | xenora_decoder::ScalarImmediateOp::AddkI32
                    | xenora_decoder::ScalarImmediateOp::MulkI32
            ),
            Instruction::ScalarAlu {
                op,
                dst: 0..=105,
                src0,
                src1,
            } => {
                // V88: `s_cselect_b32` needs SCC carried in, which the
                // generic `Op::ScalarAlu` lowering does not model, so it
                // stays out of `phoenix_v65_scalar_op`. The graphics lifter
                // has a dedicated arm for it that requires SCC to be bound
                // and emits `Op::LaneSelect`, so the Wave64 gate admits it
                // here and only here. Record 80 measured 204 pipelines
                // refused with "V33B Wave64 graphics requires native wave
                // execution" solely for `s_cselect_b32 s0, -1, 0`.
                (phoenix_v65_scalar_op(op) || op == xenora_decoder::ScalarAluOp::CselectB32)
                    && [src0, src1].into_iter().all(|s| {
                        matches!(
                            s,
                            ScalarSource::Immediate(_) | ScalarSource::Register(0..=105)
                        )
                    })
            }
            // PHOENIX_V70_CNDMASK: v_cndmask_b32 selects on the lane VCC
            // produced by the preceding vector compare (lane-local).
            Instruction::VectorAlu {
                op: xenora_decoder::VectorAluOp::CndmaskB32,
                src0,
                ..
            } => source_ok(src0),
            Instruction::VectorAlu { op, src0, .. } => {
                source_ok(src0)
                    && !op.writes_vcc()
                    && matches!(op.lowering(), VectorLowering::Binary(_))
            }
            // PHOENIX_V33B_VOP3: VOP3-encoded FP32 binary forms (measured
            // v_add_f32 v5, v5, v5) share the VOP2 lifter lowering.
            Instruction::VectorAluVop3 { op, .. } => {
                let base = op.base();
                !base.writes_vcc()
                    && matches!(base.lowering(), VectorLowering::Binary(operation) if operation.is_float())
            }
            Instruction::VectorUnaryVop3 { .. } | Instruction::VectorIntegerTernaryVop3 { .. } => {
                true
            }
            // PHOENIX_V49_SIGNATURE_RECOVERY: existing per-lane packed SSA lowering.
            Instruction::VectorPackedFloatVop3 { .. }
            | Instruction::VectorPackedFloatTernaryVop3 { .. }
            | Instruction::VectorPackedVop3 { .. }
            | Instruction::VectorPackedMadVop3 { .. }
            | Instruction::VectorPackedDotVop3 { .. } => true,
            Instruction::VectorIntegerMixedVop3 {
                src0, src1, src2, ..
            } => source_ok(src0) && source_ok(src1) && source_ok(src2),
            Instruction::VectorBinaryMixedVop3 { src0, src1, .. } => {
                source_ok(src0) && source_ok(src1)
            }
            Instruction::VectorPackF16Vop3 { src0, src1, .. }
            | Instruction::VectorLdexpF16Vop3 { src0, src1, .. }
            | Instruction::VectorF16AluVop3 { src0, src1, .. } => {
                source_ok(src0) && source_ok(src1)
            }
            Instruction::VectorF16TernaryVop3 {
                src0, src1, src2, ..
            } => source_ok(src0) && source_ok(src1) && source_ok(src2),
            Instruction::ScalarPointerLoad {
                base, dst, dwords, ..
            } => base < 104 && u16::from(dst) + u16::from(dwords) <= 106,
            // PHOENIX_V66_DYNAMIC_SMEM: SMEM is scalar and therefore uniform
            // across the wave; a register offset does not make it lane-dependent.
            // Provenance of the base and the offset is verified by later stages.
            Instruction::NativeScalarPointerLoadReg {
                base,
                dst,
                dwords,
                soffset,
                ..
            } => {
                base < 104
                    && base % 2 == 0
                    && soffset <= 105
                    && u16::from(dst) + u16::from(dwords) <= 106
            }
            Instruction::ScalarBufferLoad { .. } | Instruction::WaitScalarLoad => true,
            Instruction::Interpolate { .. }
            | Instruction::InterpolateMove {
                parameter: 2,
                attribute: 0..=7,
                ..
            }
            | Instruction::ImageSampleLz { .. }
            | Instruction::ImageSampleL { .. }
            | Instruction::NativeImageSample2d { .. }
            | Instruction::NativeImageSample2dArray { .. }
            | Instruction::ImageLoad { .. }
            | Instruction::Export { .. } => true,
            // PHOENIX_V43_STAGE_ABI: V41 lowering, unchanged full EXEC.
            Instruction::NativeCompressedExport {
                target,
                valid_mask: true,
                ..
            } if target < 8 => true,
            // Unknown instructions, control flow, lane reads, LDS, masks,
            // DPP and VCC comparisons are not admitted by this subset.
            _ => false,
        };
        if !safe {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[PHOENIX-V33B-GFX-LOWER] offset={} instruction={:?}",
                    d.offset, d.instruction
                );
            }
            return Err("V33B Wave64 graphics requires native wave execution");
        }
    }
    Ok(code)
}

#[cfg(test)]
#[test]
fn phoenix_v33b_graphics_wave_gate() {
    let code: Vec<u8> = [
        0xf4080202u32,
        0xfa000040,
        0xbf8cc07f,
        0xbf810000,
        0xbf9f0000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    assert_eq!(phoenix_v33b_graphics_code(&code, false).unwrap().len(), 16);
    let compare: Vec<u8> = [0x7d841080u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    // V88: v_cmp_eq_u32 VCC feed is admitted — the lifter lowers it via
    // Op::IntEquality (u32 bit-pattern compare) into lane_vcc.
    assert!(phoenix_v33b_graphics_code(&compare, false).is_ok());
    // v_exp_f32 (2^x, lane-local): the exact words at the first exp in
    // each splash PS variant — 0x7e284b14 (`v_exp_f32 v20, v20`) at
    // offset 3116 of the 709 PS and 0x7e2c4b16 (`v_exp_f32 v22, v22`)
    // at offset 3060 of the 711 PS in the phoenix-shaders.VvD1Vk
    // capture. Both are VGPR-self sources, the shape the gate admits.
    let exp709: Vec<u8> = [0x7e28_4b14u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&exp709, false).is_ok());
    let exp711: Vec<u8> = [0x7e2c_4b16u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&exp711, false).is_ok());
    // v_log_f32 (log2, lane-local): the exact words at the first log
    // after the andn2 site in each variant — 0x7e044f02
    // (`v_log_f32 v2, v2`) at offset 4012 of the 709 PS and
    // 0x7e084f04 (`v_log_f32 v4, v4`) at offset 3956 of the 711 PS.
    let log709: Vec<u8> = [0x7e04_4f02u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&log709, false).is_ok());
    let log711: Vec<u8> = [0x7e08_4f04u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&log711, false).is_ok());
    // s_andn2_b64 vcc, exec, vcc: the exact measured words at
    // 709-PS offsets 3948/3952 (v_cmp_eq_u32 vcc, 1, v22; 0x8aea6a7e,
    // followed in the shader by s_cbranch_vccnz at 3956) — the 711 PS
    // carries the identical masklogic word at 3896. The lifter inverts
    // lane_vcc (EXEC & ~VCC at full EXEC); the reversed-operand form
    // (0x8a6a7e6a: dst vcc, src0 vcc, src1 exec) is not the proven
    // shape and stays rejected.
    let andn2_vcc: Vec<u8> = [0x7d84_16c1u32, 0x8aea_6a7e, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&andn2_vcc, false).is_ok());
    let andn2_rev: Vec<u8> = [0x8a6a_7e6au32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&andn2_rev, false).is_err());
    // s_andn2_b64 exec, s[0:1], exec: exact measured word 0x8afe7e00
    // at 709-PS offset 4048 / 711-PS offset 3992. The constructed
    // sibling 0x8afe0200 (src1 field 126 -> 2, not measured) stays
    // rejected: only the exact proven shape is admitted.
    let andn2_exec: Vec<u8> = [0x8afe_7e00u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&andn2_exec, false).is_ok());
    let andn2_exec_sibling: Vec<u8> = [0x8afe_0200u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&andn2_exec_sibling, false).is_err());
    // V77-D: masklogic-to-VCC and the null move admit under Wave64.
    let masklogic: Vec<u8> = [0x87ea007eu32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&masklogic, false).is_ok());
    let nullmove: Vec<u8> = [0xbefd0380u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&nullmove, false).is_ok());
    // PHOENIX_V81_GENERIC_MASKLOGIC: s_or_b64 s[0:1], s[0:1], s[2:3] is
    // the exact shape behind the 204 guest pipeline rejections; VCC-slot
    // generic logic has no lifter arm and stays rejected.
    let or_pair: Vec<u8> = [0x8880_0200u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&or_pair, false).is_ok());
    let or_vcc: Vec<u8> = [0x88ea_0200u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&or_vcc, false).is_err());
    // SOPK movk/addk/mulk into s0 admitted; SCC-dependent cmovk is not.
    let sopk: Vec<u8> = [0xb000_0005u32, 0xb780_0001, 0xb800_0002, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&sopk, false).is_ok());
    let cmovk: Vec<u8> = [0xb100_0001u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&cmovk, false).is_err());
    // PHOENIX_V33B_VOP3: v_add_f32 v5, v5, v5 in VOP3 encoding (opcode
    // 259 = VOP2 3 + 0x100) is the shape logged at PS offsets 952/960.
    let vop3_add: Vec<u8> = [0xd503_0005u32, 0x0002_0b05, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&vop3_add, false).is_ok());
    assert!(phoenix_v33b_graphics_code(&[], false).is_err());
    assert!(phoenix_v33b_graphics_code(&code[..8], false).is_err());
}

// PHOENIX_V66_DYNAMIC_DESCRIPTORS
pub mod phoenix_v66_dynamic;
pub use phoenix_v66_dynamic::{
    PhoenixV66DynamicTransfer, PhoenixV66Index, PhoenixV66Step,
    phoenix_v66_apply_dynamic_transfers, phoenix_v66_dynamic_table_loads, phoenix_v66_scalar_alu,
};

// PHOENIX_V34_DIVERGENT_CORE
pub mod phoenix_v34_divergent;
// PHOENIX_V36: divergent Wave64 prepass with DPP, LDS and resource access.
pub mod phoenix_v36_wave;
// PHOENIX_V36: bounded native Metal graphics compiler for the observed
// Wave64 startup vertex/pixel pair.
pub mod phoenix_v36_graphics;

// PHOENIX_V35_DECODED_WAVE
pub mod phoenix_v35_wave;

// PHOENIX_V46_FIRST_DRAW_RECOVERY
/// Census actual image sample operand pairs for the typed stage ABI. The
/// current resource upload path is a single selected mip; explicit LOD
/// (`image_sample_l`) is admitted under that same contract: the lifter
/// carries the address-tuple LOD (coord+2) into the emitted `level(...)`
/// (see `Sample2d` in graphics_parts/lift.rs and emit.rs, which clamps it
/// to the uploaded texture's mip range), and the loader still uploads
/// exactly the SRV-selected level as a one-mip texture, exactly as for
/// level-zero and implicit samples. No mip chain, base level or LOD bias
/// is invented here: the sampler LOD range stays the loader's
/// `phoenix_v46_validate_sampler` contract (bias 0, min LOD 0).
pub fn phoenix_v46_sample_pairs(code: &[u8]) -> Result<Vec<(u8, u8)>, &'static str> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 {
        return Err("V46 shader extent");
    }
    // The extent guard is the same bounded decode this census needs; reuse
    // its memoized instruction stream instead of decoding the extent again.
    let (_, decoded) = decode_native_graphics(Architecture::Gfx1030, code)?;
    let mut pairs = std::collections::BTreeSet::new();
    let mut ended = false;
    for d in decoded.iter() {
        if ended {
            return Err("V46 instruction after end program");
        }
        match d.instruction {
            Instruction::ImageSampleLz {
                resource, sampler, ..
            }
            | Instruction::ImageSampleL {
                resource, sampler, ..
            }
            | Instruction::NativeImageSample2d {
                resource, sampler, ..
            } => {
                pairs.insert((resource, sampler));
            }
            Instruction::EndProgram => ended = true,
            _ => {}
        }
    }
    if !ended || pairs.len() > 16 {
        return Err("V46 missing end or excessive sample pairs");
    }
    Ok(pairs.into_iter().collect())
}

/// PHOENIX_V70_IMAGE_LOAD: distinct resource SGPRs read by `image_load`
/// texel loads. These need texture bindings without any sampler consumer.
pub fn phoenix_v70_load_resources(code: &[u8]) -> Result<Vec<u8>, &'static str> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 {
        return Err("V70 load census extent");
    }
    // The extent guard is the same bounded decode this census needs; reuse
    // its memoized instruction stream instead of decoding the extent again.
    let (_, decoded) = decode_native_graphics(Architecture::Gfx1030, code)?;
    let mut resources = std::collections::BTreeSet::new();
    let mut ended = false;
    for d in decoded.iter() {
        if ended {
            return Err("V70 load census after end");
        }
        match d.instruction {
            Instruction::ImageLoad { resource, .. } => {
                resources.insert(resource);
            }
            Instruction::EndProgram => ended = true,
            _ => {}
        }
    }
    if !ended || resources.len() > 16 {
        return Err("V70 load census missing end or excessive loads");
    }
    Ok(resources.into_iter().collect())
}

// PHOENIX_V47_SHADER_EXECUTION
/// Normalize only instruction-boundary termination followed by known padding.
/// An end-program bit pattern inside a literal is not a terminator. A branch
/// into discarded storage is rejected by branch-target validation against
/// decoded instruction boundaries.
/// No unsupported instruction inside the executable prefix is skipped.
pub fn phoenix_v47_graphics_extent(code: &[u8]) -> Result<&[u8], &'static str> {
    decode_native_graphics(Architecture::Gfx1030, code).map(|(extent, _)| extent)
}

/// Bounded in-process memo for graphics decodes, keyed by a SHA-256 digest of
/// the architecture tag and the code bytes.
///
/// One stage is decoded repeatedly: the extent guard alone runs inside the
/// dynamic-descriptor proof, the stage-pointer proof, the descriptor contract
/// and the census, and the V33B gate decodes the same extent again. A decode
/// is a pure function of those bytes, so the first result serves the rest.
/// Only successful decodes are kept; the map is bounded by charged bytes
/// (digest, extent length and the decoded instructions) and an entry cap,
/// evicting arbitrary entries down towards the budget like
/// [`TranslationCache`].
const DECODE_CACHE_MAX_ENTRIES: usize = 4096;
const DECODE_CACHE_BYTE_BUDGET: usize = 64 * 1024 * 1024;

struct DecodeCache {
    /// `(executable extent length, charged bytes, decoded instructions)`.
    map: HashMap<[u8; 32], (usize, usize, std::sync::Arc<[DecodedInstruction]>)>,
    bytes: usize,
}

static DECODE_CACHE: std::sync::OnceLock<std::sync::Mutex<DecodeCache>> =
    std::sync::OnceLock::new();

fn decode_cache() -> &'static std::sync::Mutex<DecodeCache> {
    DECODE_CACHE.get_or_init(|| {
        std::sync::Mutex::new(DecodeCache {
            map: HashMap::new(),
            bytes: 0,
        })
    })
}

fn decode_cache_key(architecture: Architecture, code: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(translation_architecture_tag(architecture));
    hasher.update([0u8]);
    hasher.update((code.len() as u64).to_le_bytes());
    hasher.update(code);
    hasher.finalize().into()
}

fn decode_native_graphics(
    architecture: Architecture,
    code: &[u8],
) -> Result<(&[u8], std::sync::Arc<[DecodedInstruction]>), &'static str> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 {
        return Err("V47 invalid graphics code extent");
    }
    let key = decode_cache_key(architecture, code);
    {
        let cache = decode_cache();
        let cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((extent_len, _, decoded)) = cache.map.get(&key) {
            return Ok((&code[..*extent_len], std::sync::Arc::clone(decoded)));
        }
    }
    let (extent_len, decoded) = decode_native_graphics_uncached(architecture, code)?;
    let decoded: std::sync::Arc<[DecodedInstruction]> = decoded.into();
    let charge = 32usize.saturating_add(8).saturating_add(
        decoded
            .len()
            .saturating_mul(std::mem::size_of::<DecodedInstruction>()),
    );
    if charge <= DECODE_CACHE_BYTE_BUDGET {
        let cache = decode_cache();
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        while cache.bytes.saturating_add(charge) > DECODE_CACHE_BYTE_BUDGET
            || cache.map.len() >= DECODE_CACHE_MAX_ENTRIES
        {
            let Some(victim) = cache.map.keys().next().copied() else {
                break;
            };
            let (_, evicted_bytes, _) = cache
                .map
                .remove(&victim)
                .expect("victim key taken from the same map");
            cache.bytes = cache.bytes.saturating_sub(evicted_bytes);
        }
        if cache.bytes.saturating_add(charge) <= DECODE_CACHE_BYTE_BUDGET {
            cache.bytes = cache.bytes.saturating_add(charge);
            cache
                .map
                .insert(key, (extent_len, charge, std::sync::Arc::clone(&decoded)));
        }
    }
    Ok((&code[..extent_len], decoded))
}

fn decode_native_graphics_uncached(
    architecture: Architecture,
    code: &[u8],
) -> Result<(usize, Vec<DecodedInstruction>), &'static str> {
    let mut offset = 0usize;
    let mut decoded: Vec<DecodedInstruction> = Vec::new();
    while offset < code.len() {
        let node = xenora_decoder::decode_at(architecture, code, offset).map_err(|e| {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                let w0 = code
                    .get(offset..offset + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                let w1 = code
                    .get(offset + 4..offset + 8)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                eprintln!(
                    "[PHOENIX-V47-FAIL] code_len={} error={e} word0={w0:?} word1={w1:?}",
                    code.len()
                );
            }
            phoenix_v47_decode_report(&e, code.len());
            phoenix_v52_census_report("EXTENT", code);
            "V47 graphics instruction decode"
        })?;
        decoded.push(node);
        offset = offset
            .checked_add(usize::from(node.byte_len))
            .filter(|n| *n <= code.len() && *n > offset)
            .ok_or("V47 invalid instruction boundary")?;
        if matches!(node.instruction, Instruction::EndProgram) {
            let padding = code[offset..].chunks_exact(4).all(|b| {
                let w = u32::from_le_bytes(b.try_into().unwrap());
                // Zero-fill, canonical s_code_end and ordinary s_nop only.
                w == 0 || w == 0xbf9f0000 || (w & 0xffff0000) == 0xbf800000
            });
            if !padding {
                return Err("V47 nonpadding bytes after end program");
            }
            // Branch-target validation formerly performed by the second
            // full decode, in the same order over the same nodes.
            for decoded_instruction in &decoded {
                if let Some(target) = decoded_instruction.branch_target()
                    && decoded
                        .binary_search_by_key(&target, |item| item.offset)
                        .is_err()
                {
                    let error = DecodeError {
                        offset: decoded_instruction.offset,
                        kind: xenora_decoder::DecodeErrorKind::InvalidBranchTarget { target },
                    };
                    phoenix_v47_decode_report(&error, offset);
                    return Err("V47 graphics branch or decode validation");
                }
            }
            if offset != code.len() && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                phoenix_v47_report(format!(
                    "[PHOENIX-V47-EXTENT] executable={offset} allocation={} padding={}",
                    code.len(),
                    code.len() - offset
                ));
            }
            return Ok((offset, decoded));
        }
    }
    Err("V47 graphics missing end program")
}
fn phoenix_v47_report(message: String) {
    use std::collections::BTreeSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    if let Ok(mut seen) = SEEN.get_or_init(|| Mutex::new(BTreeSet::new())).lock() {
        if seen.len() < 128 && seen.insert(message.clone()) {
            eprintln!("{message}");
        }
    }
}
// PHOENIX_V52_DIAGNOSE
/// Best-effort GFX10 encoding family of one instruction word, for humans.
fn phoenix_v52_class(w: u32) -> &'static str {
    match w >> 23 {
        0x17d => return "SOP1",
        0x17e => return "SOPC",
        0x17f => return "SOPP",
        _ => {}
    }
    match w >> 26 {
        0x32 => return "VINTRP",
        0x33 => return "VOP3P",
        0x35 => return "VOP3",
        0x36 => return "DS",
        0x37 => return "FLAT",
        0x38 => return "MUBUF",
        0x3a => return "MTBUF",
        0x3c => return "MIMG",
        0x3d => return "SMEM",
        0x3e => return "EXP",
        _ => {}
    }
    if w >> 28 == 0xb {
        return "SOPK";
    }
    match w >> 25 {
        0x3e => return "VOPC",
        0x3f => return "VOP1",
        _ => {}
    }
    if w >> 30 == 2 {
        return "SOP2";
    }
    if w >> 31 == 0 {
        return "VOP2";
    }
    "UNKNOWN"
}

/// Decode a whole shader, skipping each undecodable word instead of stopping.
/// Returns the number of decoded instructions and, per undecodable position,
/// (byte offset, first word, second word, decoder message). After a skip the
/// stream may be misaligned, so the FIRST entry is authoritative and later
/// ones are leads. Capped at 32 entries.
pub fn phoenix_v52_census(code: &[u8]) -> (usize, Vec<(usize, u32, u32, String)>) {
    let mut at = 0usize;
    let mut ok = 0usize;
    let mut bad = Vec::new();
    while at + 4 <= code.len() && bad.len() < 32 {
        match xenora_decoder::decode_at(Architecture::Gfx1030, code, at) {
            Ok(node) => {
                let n = usize::from(node.byte_len);
                if n == 0 || at + n > code.len() {
                    break;
                }
                at += n;
                ok += 1;
                if matches!(node.instruction, Instruction::EndProgram) {
                    break;
                }
            }
            Err(e) => {
                let w0 = u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
                let w1 = code
                    .get(at + 4..at + 8)
                    .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
                bad.push((at, w0, w1, format!("{e}")));
                at += 4;
            }
        }
    }
    (ok, bad)
}

/// One deduplicated trace line per distinct shader.
pub fn phoenix_v52_census_report(label: &str, code: &[u8]) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    let (ok, bad) = phoenix_v52_census(code);
    let list = bad
        .iter()
        .map(|(at, w0, w1, e)| {
            format!(
                "@{at:#x} {w0:08x} {w1:08x} [{}] {e}",
                phoenix_v52_class(*w0)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    use std::collections::BTreeSet;
    use std::sync::{Mutex, OnceLock};
    static CENSUS_SEEN: OnceLock<Mutex<BTreeSet<(String, String)>>> = OnceLock::new();
    let message = format!(
        "[PHOENIX-V52-CENSUS] stage={label} bytes={} decoded={ok} undecodable={} {list}",
        code.len(),
        bad.len()
    );
    if let Ok(mut seen) = CENSUS_SEEN
        .get_or_init(|| Mutex::new(BTreeSet::new()))
        .lock()
    {
        let key = (label.to_owned(), message.clone());
        if seen.iter().filter(|(stage, _)| stage == label).count() < 128 && seen.insert(key) {
            eprintln!("{message}");
        }
    }
}

fn phoenix_v47_decode_report(e: &xenora_decoder::DecodeError, bytes: usize) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        phoenix_v47_report(format!("[PHOENIX-V47-DECODE] bytes={bytes} error={e}"));
    }
}

#[cfg(test)]
#[test]
fn phoenix_v47_extent_accepts_only_known_tail() {
    let words = |x: &[u32]| x.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    let valid = words(&[0xbf810000, 0, 0xbf800000, 0xbf9f0000]);
    assert_eq!(phoenix_v47_graphics_extent(&valid).unwrap().len(), 4);
    assert_eq!(phoenix_v33b_graphics_code(&valid, false).unwrap().len(), 4);
    assert!(phoenix_v47_graphics_extent(&words(&[0xbf810000, 0xdeadbeef])).is_err());
    assert!(phoenix_v47_graphics_extent(&words(&[0xbf800000, 0])).is_err());
    // Branch from byte 0 to byte 8, which would lie in discarded padding.
    assert!(phoenix_v47_graphics_extent(&words(&[0xbf820001, 0xbf810000, 0])).is_err());
    // Literal containing the ENDPGM bit pattern is consumed with its MOV.
    let literal = words(&[0xbe8003ff, 0xbf810000, 0xbf810000, 0]);
    // Verify the instruction shape rather than accepting a raw word search.
    let first = xenora_decoder::decode_at(Architecture::Gfx1030, &literal, 0).unwrap();
    assert_eq!(first.byte_len, 8);
    assert_eq!(phoenix_v47_graphics_extent(&literal).unwrap().len(), 12);
}

// PHOENIX_V48_VERTEX_FETCH
/// Locate the supported fetch-call form at a decoded instruction boundary.
/// This is NOT a general SWAPPC implementation. Only an independently
/// validated vertex fetch plan may consume this result.
pub fn phoenix_v48_fetch_call(code: &[u8]) -> Result<Option<usize>, &'static str> {
    const CALL: [u8; 4] = 0xbe842104u32.to_le_bytes();
    if !code.chunks_exact(4).any(|w| w == CALL) {
        return Ok(None);
    }
    if code.is_empty() || code.len() % 4 != 0 || code.len() > 1024 * 1024 {
        return Err("V48 code extent");
    }
    let mut at = 0usize;
    while at < code.len() && at <= 128 {
        if code.get(at..at + 4) == Some(&CALL[..]) {
            return Ok(Some(at));
        }
        let d = xenora_decoder::decode_at(Architecture::Gfx1030, code, at)
            .map_err(|_| "V48 fetch prefix decode")?;
        // Preloading vertex inputs at function entry is equivalent only if
        // the prefix cannot read/write VGPRs, masks or the call-address pair.
        match d.instruction {
            Instruction::ScalarNop { .. }
            | Instruction::VectorNop
            | Instruction::InstructionPrefetch { .. } => {}
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 0..=105,
                src,
            } if !matches!(d.instruction, Instruction::ScalarUnary { dst: 4 | 5, .. })
                && matches!(src,ScalarSource::Immediate(_)|ScalarSource::Register(0..=3|6..=105)) =>
                {}
            Instruction::EndProgram => return Ok(None),
            _ => return Err("V48 unsupported instruction before fetch call"),
        }
        at = at
            .checked_add(usize::from(d.byte_len))
            .filter(|n| *n > at && *n <= code.len())
            .ok_or("V48 instruction bounds")?;
    }
    Err("V48 fetch call not in a validated entry prefix")
}

/// Lower a proven, driver-generated vertex fetch to the existing Metal
/// vertex-attribute input ABI. Caller must prove the full fetch contract
/// and remap the vertex attributes BEFORE calling. Never use for arbitrary
/// indirect calls. The original byte slice is not mutated.
pub fn phoenix_v48_link_fetch(
    code: &[u8],
    at: usize,
    abi: &GraphicsAbi,
) -> Result<Vec<u8>, &'static str> {
    if phoenix_v48_fetch_call(code)? != Some(at) {
        return Err("V48 call identity");
    }
    if abi.vertex_attributes.is_empty() || abi.vertex_buffers.is_empty() {
        return Err("V48 missing fetched vertex input");
    }
    validate_graphics_abi(abi).map_err(|_| "V48 invalid vertex input")?;
    let mut out = code.to_vec();
    // Attribute loads already emitted by lift(Stage::Vertex,...) supply the
    // fetched values. Preserve byte offsets for every other instruction.
    // The unsupported link-register pair is never initialized by this API.
    out[at..at + 4].copy_from_slice(&0xbf800000u32.to_le_bytes());
    let normalized = phoenix_v47_graphics_extent(&out)?;
    let decoded = xenora_decoder::decode(Architecture::Gfx1030, normalized)
        .map_err(|_| "V48 linked decode")?;
    if decoded.iter().any(|d| d.branch_target().is_some()) {
        return Err("V48 fetch with branch requires control-flow proof");
    }
    out.truncate(normalized.len());
    Ok(out)
}

#[cfg(test)]
#[test]
fn phoenix_v48_fetch_boundary_and_contract() {
    let pack = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let code = pack(&[0xbf800000, 0xbe842104, 0xbf810000, 0]);
    assert_eq!(phoenix_v48_fetch_call(&code), Ok(Some(4)));
    let empty = GraphicsAbi::default();
    assert!(phoenix_v48_link_fetch(&code, 4, &empty).is_err());
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 8,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![VertexAttribute {
            vgpr: 2,
            buffer: 0,
            offset: 0,
            format: VertexFormat::Float32x2,
        }],
        ..Default::default()
    };
    let linked = phoenix_v48_link_fetch(&code, 4, &abi).unwrap();
    assert_eq!(linked, pack(&[0xbf800000, 0xbf800000, 0xbf810000]));
    assert_eq!(code[4..8], 0xbe842104u32.to_le_bytes());
    // A matching word inside an s_mov literal is not an indirect call.
    let literal = pack(&[0xbe8003ff, 0xbe842104, 0xbf810000]);
    assert_eq!(phoenix_v48_fetch_call(&literal), Ok(None));
    // A prior write to the call target pair or a different target is refused.
    assert!(phoenix_v48_fetch_call(&pack(&[0xbe840380, 0xbe842104, 0xbf810000])).is_err());
    assert!(phoenix_v48_link_fetch(&code, 0, &abi).is_err());
    let two = pack(&[0xbe842104, 0xbe842104, 0xbf810000]);
    assert!(phoenix_v48_link_fetch(&two, 0, &abi).is_err());
}

// PHOENIX_V50_SHADER_RESOURCE_RECOVERY
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV50DescriptorOrigin {
    pub base: u8,
    pub byte_offset: u32,
    pub words: u8,
}

/// Relocate typed descriptor loads into the explicit graphics ABI. Each
/// recognized pointer load must cover complete consecutive declared resources.
/// Restrict to a straight-line program with all such loads before any typed
/// resource consumer; ordinary scalar data loads stay in the program.
pub fn phoenix_v50_descriptor_origins(
    code: &[u8],
    origins: &[PhoenixV50DescriptorOrigin],
) -> Result<(Vec<u8>, Vec<Option<u8>>), &'static str> {
    phoenix_v57_descriptor_origins(code, origins, &[])
}

// PHOENIX_V57_COMPACT_ROOT: a one-word root is not a full pointer pair.
// Only the loader's validated kind-3, one-DWORD metadata may select this path.
pub fn phoenix_v57_descriptor_origins(
    code: &[u8],
    origins: &[PhoenixV50DescriptorOrigin],
    compact_roots: &[u8],
) -> Result<(Vec<u8>, Vec<Option<u8>>), &'static str> {
    phoenix_v58_relocate_impl(code, origins, compact_roots, false)
}
// PHOENIX_V58_DESCRIPTOR_LIFETIME: only the typed loader opts into timed transfers.
pub fn phoenix_v58_descriptor_origins(
    code: &[u8],
    origins: &[PhoenixV50DescriptorOrigin],
    compact_roots: &[u8],
) -> Result<(Vec<u8>, Vec<Option<u8>>), &'static str> {
    phoenix_v58_relocate_impl(code, origins, compact_roots, true)
}
fn phoenix_v58_relocate_impl(
    code: &[u8],
    origins: &[PhoenixV50DescriptorOrigin],
    compact_roots: &[u8],
    timed: bool,
) -> Result<(Vec<u8>, Vec<Option<u8>>), &'static str> {
    if compact_roots
        .iter()
        .any(|&r| r > 104 || r % 2 != 0 || !origins.iter().any(|o| o.base == r))
    {
        return Err("V57 invalid compact root declaration");
    }
    let mut known_zero = [false; 256];

    let code = phoenix_v47_graphics_extent(code)?;
    let specialized = phoenix_v55_specialize_smem(code)?;
    let code = specialized.as_slice();
    if origins.len() > 64 {
        return Err("V50 descriptor census limit");
    }
    for (i, o) in origins.iter().enumerate() {
        if o.base % 2 != 0 || o.base > 104 || !matches!(o.words, 4 | 8) || o.byte_offset % 4 != 0 {
            return Err("V50 malformed descriptor origin");
        }
        let end = o
            .byte_offset
            .checked_add(u32::from(o.words) * 4)
            .ok_or("V50 descriptor extent")?;
        if origins[..i].iter().any(|p| {
            p.base == o.base
                && p.byte_offset < end
                && p.byte_offset
                    .checked_add(u32::from(p.words) * 4)
                    .is_none_or(|e| o.byte_offset < e)
        }) {
            return Err("V50 overlapping descriptor origins");
        }
    }
    let decoded =
        xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|_| "V50 descriptor decode")?;
    // PHOENIX_V70_EXEC_REGION: with no descriptor origins there is nothing
    // to relocate; accept control flow as-is (the lifter judges it).
    if origins.is_empty() {
        if decoded
            .iter()
            .any(|item| matches!(item.instruction,Instruction::ScalarNop{cycles} if cycles>=0x8000))
        {
            return Err("V58 internal transfer in input");
        }
        return Ok((code.to_vec(), Vec::new()));
    }
    // V77-D loop support: index backward conditional branches by header.
    // A loop body may not contain scalar pointer loads (descriptor or
    // dynamic transfers repeat with carried state this pass cannot model),
    // nested backedges, or instructions with unknown scalar effects.
    let mut loop_headers: std::collections::HashMap<usize, [bool; 256]> =
        std::collections::HashMap::new();
    for (idx, item) in decoded.iter().enumerate() {
        let target = match item.instruction {
            Instruction::BranchVccZero { target }
            | Instruction::BranchVccNonzero { target }
            | Instruction::BranchSccZero { target }
            | Instruction::BranchSccNonzero { target }
                if target < item.offset =>
            {
                target
            }
            _ => continue,
        };
        let Some(header_idx) = decoded.iter().position(|n| n.offset == target) else {
            return Err("V50 loop header is not an instruction boundary");
        };
        let mut written = [false; 256];
        for n in &decoded[header_idx..idx] {
            // Immediate-offset table transfers repeat with carried state
            // this pass cannot model; dynamic (soffset) loads are tracked
            // by the V66 pass and stay in the stream untouched.
            if matches!(n.instruction, Instruction::ScalarPointerLoad { .. }) {
                return Err("V50 scalar pointer load inside a loop body is unsupported");
            }
            match phoenix_v56_sgpr_effect(n.instruction) {
                Some(Some((dst, m))) => {
                    for r in usize::from(dst)..(usize::from(dst) + usize::from(m)).min(256) {
                        written[r] = true;
                    }
                }
                Some(None) => {}
                None => return Err("V50 unknown scalar effect inside a loop body"),
            }
        }
        if loop_headers.insert(target, written).is_some() {
            return Err("V50 multiple loop backedges for one header");
        }
    }
    let mut loop_snapshots: std::collections::HashMap<usize, ([Option<u8>; 256], [bool; 256])> =
        std::collections::HashMap::new();
    let mut output = code.to_vec();
    let mut mapped = vec![None; origins.len()];
    let mut consumed_spans: Vec<(u8, u8)> = Vec::new();
    // PHOENIX_V70_DESC_LIFETIME: pending scalar-load tracking is per
    // register span, not global -- a transfer into one quad must not block
    // an unrelated consumer of an already-waited quad.
    let mut pending_regs = [false; 256];
    let mut transfers: Vec<(usize, u8, u8, u8)> = Vec::new();
    let mut entry_word: [Option<u8>; 256] = std::array::from_fn(|i| Some(i as u8));
    // PHOENIX_V70_EXEC_REGION: a compare + BranchExecZero pair opens a
    // structured divergent region. Transfers inside it are admitted (the
    // lifter executes tags in masked order); provenance written inside
    // merges conservatively at the target (written registers lose entry
    // identity on the skip path).
    let mut exec_region: Option<usize> = None;
    let mut branch_entry = None;
    let mut arm_pending = None;
    let mut exec_written = [false; 256];
    let mut prev_cmpx = false;
    // PHOENIX_V70_CMP_MIXED: a mixed VOP3 compare, optionally followed by a
    // masklogic-to-VCC, opens the same structured region shape as the
    // EXEC compare + BranchExecZero pair (the graphics lifter executes
    // both); provenance written inside merges conservatively at the target.
    let mut prev_mixed_cmp = false;
    let mut prev_vcc_masklogic = false;
    for item in &decoded {
        // Reserved compiler-transport encodings are never accepted as raw shader input.
        if matches!(item.instruction,Instruction::ScalarNop{cycles} if cycles>=0x8000) {
            return Err("V58 internal transfer in input");
        }
        if exec_region == Some(item.offset) {
            if let Some(pending) = arm_pending.take() {
                for (slot, other) in pending_regs.iter_mut().zip(pending) {
                    *slot |= other;
                }
            }
            branch_entry = None;
            for r in 0..256 {
                if exec_written[r] {
                    entry_word[r] = None;
                    known_zero[r] = false;
                }
            }
            exec_region = None;
        }
        if loop_headers.contains_key(&item.offset) {
            loop_snapshots
                .entry(item.offset)
                .or_insert((entry_word, known_zero));
        }
        if matches!(
            item.instruction,
            Instruction::BranchVccZero { .. } | Instruction::BranchVccNonzero { .. }
        ) && item
            .branch_target()
            .is_some_and(|target| target > item.offset)
        {
            branch_entry = if exec_region.is_none() {
                Some((entry_word, known_zero, pending_regs))
            } else {
                None
            };
        }
        let is_vcc_masklogic = matches!(
            item.instruction,
            Instruction::NativeMaskLogic { dst: 106, .. }
        );
        if let Instruction::BranchExecZero { target } = item.instruction {
            if !prev_cmpx || target <= item.offset {
                return Err("V50 relocation requires straight-line control flow");
            }
            exec_region = Some(target);
            exec_written = [false; 256];
        } else if let Instruction::BranchExecNonzero { target } = item.instruction {
            // Symmetric skip edge: the fallthrough arm executes when EXEC
            // is zero and the taken edge bypasses it, so the join merge
            // (written registers lose entry identity) is the same proof
            // obligation as for BranchExecZero.
            if !prev_cmpx || target <= item.offset {
                return Err("V50 relocation requires straight-line control flow");
            }
            exec_region = Some(target);
            exec_written = [false; 256];
        } else if matches!(item.instruction, Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } if (prev_mixed_cmp || prev_vcc_masklogic) && target > item.offset)
        {
            exec_region = Some(item.branch_target().expect("decoded VCC branch target"));
            exec_written = [false; 256];
        } else if matches!(item.instruction, Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } if target > item.offset)
        {
            // V77-D: plain e32-compare VCC regions (no masklogic step)
            // take the same structured region; the lifter requires a
            // bound lane predicate and rejects otherwise.
            exec_region = Some(item.branch_target().expect("decoded VCC branch target"));
            exec_written = [false; 256];
        } else if matches!(item.instruction, Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } | Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } if target < item.offset)
        {
            // V77-D loop support: a proven backedge merges provenance
            // conservatively: SGPRs written in the body whose entry
            // identity or known-zero state changed since the header lose
            // it for the exit path; loop-invariant provenance survives.
            let target = item.branch_target().expect("decoded loop backedge target");
            let written = loop_headers
                .get(&target)
                .ok_or("V50 loop backedge has no proven header")?;
            let (header_words, header_zero) = loop_snapshots
                .get(&target)
                .ok_or("V50 loop header not reached in relocation scan")?;
            if pending_regs.iter().any(|p| *p) {
                return Err("V50 loop backedge with pending scalar load");
            }
            for r in 0..256 {
                if written[r]
                    && (entry_word[r] != header_words[r] || known_zero[r] != header_zero[r])
                {
                    entry_word[r] = None;
                    known_zero[r] = false;
                }
            }
        } else if matches!(item.instruction, Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } if target > item.offset)
        {
            exec_region = Some(item.branch_target().expect("decoded SCC branch target"));
            exec_written = [false; 256];
        } else if let Instruction::Branch { target } = item.instruction {
            // V77-D: unconditional forward branch. Inside a structured
            // region it must jump to that region's target; outside, it
            // opens a region whose writes merge away at the target.
            if target <= item.offset {
                return Err("V50 backward unconditional branch is unsupported");
            }
            if exec_region == Some(target) {
            } else if exec_region.is_none() {
                exec_region = Some(target);
                exec_written = [false; 256];
            } else if exec_region == Some(item.offset + usize::from(item.byte_len))
                && target > item.offset + usize::from(item.byte_len)
                && arm_pending.is_none()
            {
                // A forward diamond. The alternate arm starts with the
                // pre-branch provenance. Both arms contribute writes and
                // outstanding waits at the common join.
                let (words, zero, pending) = branch_entry
                    .take()
                    .ok_or("V50 unconditional branch crosses a structured region")?;
                arm_pending = Some(pending_regs);
                entry_word = words;
                known_zero = zero;
                pending_regs = pending;
                exec_region = Some(target);
            } else {
                return Err("V50 unconditional branch crosses a structured region");
            }
        } else if item.branch_target().is_some() {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static FAIL: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if FAIL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                    eprintln!(
                        "[PHOENIX-V50-BRANCH-TRACE] at={:#x} instr={} target={:?} prev_cmpx={} prev_mixed={} prev_vcclogic={} exec_region={:?}",
                        item.offset,
                        item.instruction,
                        item.branch_target(),
                        prev_cmpx,
                        prev_mixed_cmp,
                        prev_vcc_masklogic,
                        exec_region
                    );
                }
            }
            return Err("V50 relocation requires straight-line control flow");
        }
        // V77-D: waits/nops/prefetches between a compare and its branch
        // do not disturb EXEC/VCC provenance; keep the prev flags sticky
        // across them instead of rejecting the straight-line shape.
        // PHOENIX_V58_EXEC_NEUTRAL: the same holds for any instruction with
        // no scalar-register effect that is not itself a branch or an
        // EXEC-setting compare (pure vector work such as v_log_f32_e32
        // between v_cmpx and s_cbranch_execz in the measured PS shape).
        // EXEC is a register: only instructions that write it (cmpx forms,
        // saveexec/mask pairs, scalar moves into the mask pair) disturb
        // the predicate, and every one of those has an sgpr effect here.
        // Unknown-effect instructions stay non-benign and still reject.
        // Scalar-pipe writers (s_mov/s_alu/s_load/readlane forms) execute
        // regardless of EXEC and, when their written span avoids the EXEC
        // pair (s126/s127), cannot disturb the compare result either: the
        // measured shape is v_cmpx; s_mov_b32 s2, imm; s_cbranch_exec*.
        let scalar_write_exec_neutral = matches!(
            item.instruction,
            Instruction::ScalarUnary { .. }
                | Instruction::ScalarAlu { .. }
                | Instruction::ScalarImmediate { .. }
                | Instruction::ScalarPointerLoad { .. }
                | Instruction::NativeScalarPointerLoadReg { .. }
                | Instruction::ScalarBufferLoad { .. }
                | Instruction::NativeReadLane { .. }
                | Instruction::NativeReadFirstLane { .. }
        ) && matches!(
            phoenix_v56_sgpr_effect(item.instruction),
            Some(Some((dst, span)))
                if !(usize::from(dst) < 128 && usize::from(dst) + usize::from(span) > 126)
        );
        let exec_neutral = item.branch_target().is_none()
            && !matches!(
                item.instruction,
                Instruction::NativeCmpxEqU32 { .. }
                    | Instruction::NativeCmpxEqU32Mixed { .. }
                    | Instruction::NativeCmpxF32 { .. }
            )
            && (matches!(phoenix_v56_sgpr_effect(item.instruction), Some(None))
                || scalar_write_exec_neutral);
        let benign = exec_neutral
            || matches!(
                item.instruction,
                Instruction::WaitLoad
                    | Instruction::WaitStore
                    | Instruction::WaitScalarLoad
                    | Instruction::NativeWaitCounts { .. }
                    | Instruction::VectorNop
                    | Instruction::InstructionPrefetch { .. }
            )
            || matches!(item.instruction, Instruction::ScalarNop { cycles } if cycles < 0x8000);
        if !benign {
            if prev_cmpx
                && !matches!(
                    item.instruction,
                    Instruction::BranchExecZero { .. } | Instruction::BranchExecNonzero { .. }
                )
            {
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    static FAIL: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    if FAIL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                        eprintln!(
                            "[PHOENIX-V50-CMPX-TRACE] at={:#x} instr={} prev_cmpx=1",
                            item.offset, item.instruction
                        );
                    }
                }
                return Err("V50 relocation requires straight-line control flow");
            }
            prev_cmpx = matches!(
                item.instruction,
                Instruction::NativeCmpxEqU32 { .. }
                    | Instruction::NativeCmpxEqU32Mixed { .. }
                    | Instruction::NativeCmpxF32 { .. }
            );
            // V77-D: guest schedulers interleave ordinary vector work
            // between a mixed compare, its masklogic-to-VCC, and the
            // branch. The predicate lives in the lifter's SSA state
            // (lane_vcc + last_cmp_sdst, both enforced there), so these
            // flags stay sticky instead of demanding adjacency.
            if is_vcc_masklogic && prev_mixed_cmp {
                prev_vcc_masklogic = true;
            }
            if matches!(item.instruction, Instruction::NativeCmpVop3Mixed { .. }) {
                prev_mixed_cmp = true;
            }
        }
        // PHOENIX_V55_OPERANDS: both halves must trace to the same entry pair.
        let root_of = |base: u8| -> Option<u8> {
            let lo = usize::from(base);
            if lo >= 105 {
                return None;
            }
            let origin = entry_word[lo]?;
            if origin > 104 || origin % 2 != 0 {
                return None;
            }
            // Compact roots require an actual reaching zero in the high word.
            // For full-width roots, preserve the original pair identity rule.
            if compact_roots.contains(&origin) {
                if !known_zero[lo + 1] {
                    return None;
                }
            } else if entry_word[lo + 1] != Some(origin + 1) {
                return None;
            }
            Some(origin)
        };
        match item.instruction {
            Instruction::ScalarBufferLoad { resource, .. }
            | Instruction::BufferLoad { resource, .. } => {
                if pending_regs[usize::from(resource)..usize::from(resource) + 4]
                    .iter()
                    .any(|p| *p)
                {
                    return Err("V50 descriptor consumed before scalar wait");
                }
                consumed_spans.push((resource, 4));
            }
            Instruction::ImageSampleLz {
                resource, sampler, ..
            }
            | Instruction::ImageSampleL {
                resource, sampler, ..
            }
            | Instruction::NativeImageSample2d {
                resource, sampler, ..
            } => {
                if pending_regs[usize::from(resource)..usize::from(resource) + 8]
                    .iter()
                    .any(|p| *p)
                    || pending_regs[usize::from(sampler)..usize::from(sampler) + 4]
                        .iter()
                        .any(|p| *p)
                {
                    return Err("V50 descriptor consumed before scalar wait");
                }
                consumed_spans.push((resource, 8));
                consumed_spans.push((sampler, 4));
            }
            Instruction::WaitScalarLoad | Instruction::NativeWaitCounts { lgkm: 0, .. } => {
                pending_regs = [false; 256]
            }
            Instruction::ScalarPointerLoad {
                dst,
                base,
                offset,
                dwords,
            } if origins
                .iter()
                .any(|o| o.base == base || root_of(base) == Some(o.base)) =>
            {
                // Transfers inside an EXEC region are admitted: the lifter
                // executes the timed tag in masked order and writes merged
                // at the target hold a uniform descriptor value.
                if item.byte_len != 8 || offset % 4 != 0 || u16::from(dst) + u16::from(dwords) > 106
                {
                    return Err("V53 invalid table descriptor transfer shape");
                }
                let root = match root_of(base) {
                    Some(root) => root,
                    None => {
                        phoenix_v56_pointer_trace(
                            &decoded,
                            item.offset,
                            base,
                            &entry_word,
                            origins,
                        );
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                            static FAIL: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if FAIL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                                eprintln!(
                                    "[PHOENIX-V57-ROOT-REJECT] at={:#x} base={} high_zero={} compact={:?}",
                                    item.offset,
                                    base,
                                    known_zero[usize::from(base) + 1],
                                    compact_roots
                                );
                            }
                        }
                        return Err("V57 unproved descriptor table pointer");
                    }
                };
                if !origins.iter().any(|o| o.base == root) {
                    return Err("V55 pointer aliases an undeclared table");
                }
                let end = offset
                    .checked_add(u32::from(dwords) * 4)
                    .ok_or("V50 descriptor transfer extent")?;
                let mut cursor = offset;
                let mut transfer = Vec::new();
                while cursor < end {
                    let (i, o) = origins
                        .iter()
                        .enumerate()
                        .find(|(_, o)| o.base == root && o.byte_offset == cursor)
                        .ok_or("V50 raw table load includes unknown data")?;
                    let target = u32::from(dst) + (cursor - offset) / 4;
                    cursor = cursor
                        .checked_add(u32::from(o.words) * 4)
                        .ok_or("V50 descriptor extent")?;
                    if cursor > end || target % 4 != 0 || target + u32::from(o.words) > 106 {
                        return Err("V50 partial or unaligned descriptor transfer");
                    }
                    let target = target as u8;
                    // PHOENIX_V70_DESC_LIFETIME: sequential rematerialization
                    // is legal in every overlap shape (the guest reloads a
                    // quad after its last consumer, reloads the same origin
                    // to a second destination, or overwrites half a quad
                    // with a narrower descriptor). Consumers already
                    // processed precede this transfer in stream order, and
                    // the timed tag (with its origin code) rebinds every
                    // consumer after it; partial overlaps are resolved by
                    // the lifter's origin-aware tag segments.
                    transfer.push((i, target));
                }
                if compact_roots.contains(&root)
                    && std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                {
                    static ACCEPT: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    if ACCEPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                        eprintln!(
                            "[PHOENIX-V57-COMPACT-ROOT] at={:#x} root=s{} base=s{} byte_offset={} dwords={}",
                            item.offset, root, base, offset, dwords
                        );
                    }
                }
                let first_origin = transfer.first().map(|(i, _)| *i as u8).unwrap_or(0);
                // PHOENIX_V70_DESC_LIFETIME: the tag code rides in the s_nop
                // delay field (cycles 0..=7 static, 8+ dynamic); origins
                // beyond the code space are refused, never misbound.
                if first_origin > 7 {
                    return Err("V50 descriptor origin code space exceeded");
                }
                for (i, target) in transfer {
                    mapped[i] = Some(target);
                }
                for r in usize::from(dst)..usize::from(dst) + usize::from(dwords) {
                    pending_regs[r] = true;
                }
                transfers.push((item.offset, dst, dwords, first_origin));
                // No guest bytes are modified. These two dwords are a lowered
                // IR transport for an operation represented by typed ABI state.
                // All actual resource data is still obtained at draw time.
                output[item.offset..item.offset + 4].copy_from_slice(&0xbf800000u32.to_le_bytes());
                output[item.offset + 4..item.offset + 8]
                    .copy_from_slice(&(0xbf800000u32 | u32::from(first_origin)).to_le_bytes());
            }
            _ => {}
        }
        // Detect modifications to an entry root pointer before its use.
        // Capture sources before overwriting destinations (including overlapping moves).
        let prior = entry_word;
        let prior_zero = known_zero;
        match phoenix_v56_sgpr_effect(item.instruction) {
            Some(Some((dst, n))) => {
                if exec_region.is_some() {
                    for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                        exec_written[r] = true;
                    }
                }
                for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                    entry_word[r] = None;
                    known_zero[r] = false;
                }
                match item.instruction {
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::MovB32,
                        dst,
                        src: ScalarSource::Register(src),
                    } if dst <= 105 && src <= 105 => {
                        entry_word[usize::from(dst)] = prior[usize::from(src)];
                        known_zero[usize::from(dst)] = prior_zero[usize::from(src)];
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::MovB32,
                        dst,
                        src: ScalarSource::Immediate(0),
                    } if dst <= 105 => known_zero[usize::from(dst)] = true,
                    Instruction::NativeMaskPair {
                        dst,
                        src,
                        wqm: false,
                    } if dst <= 104 && src <= 104 => {
                        let (d, a) = (usize::from(dst), usize::from(src));
                        entry_word[d] = prior[a];
                        entry_word[d + 1] = prior[a + 1];
                        known_zero[d] = prior_zero[a];
                        known_zero[d + 1] = prior_zero[a + 1];
                    }
                    _ => {}
                }
            }
            Some(None) => {}
            None => {
                if exec_region.is_some() {
                    exec_written = [true; 256];
                }
                entry_word.fill(None);
                known_zero.fill(false);
            }
        }
    }
    if mapped.iter().any(Option::is_some) {
        if pending_regs.iter().any(|p| *p) {
            return Err("V50 descriptor transfer without scalar wait");
        }
        // Initial descriptor ABI cannot model delayed overwrites of ordinary
        // scalar values. Reject any instruction that writes one of the mapped
        // destinations outside the recognized descriptor transfer itself.
        let normalized = xenora_decoder::decode(Architecture::Gfx1030, &output)
            .map_err(|_| "V50 relocation output decode")?;
        let overlaps = |dst: u8, words: u8| {
            origins.iter().enumerate().any(|(i, o)| {
                mapped[i].is_some_and(|r| {
                    u16::from(dst) < u16::from(r) + u16::from(o.words)
                        && u16::from(r) < u16::from(dst) + u16::from(words)
                })
            })
        };
        let mut needs_timing = false;
        for item in &normalized {
            match phoenix_v56_sgpr_effect(item.instruction) {
                Some(Some((dst, n))) if overlaps(dst, n) => {
                    if !timed {
                        return Err("V56 preloaded descriptor destination overwritten");
                    }
                    needs_timing = true;
                }
                None => return Err("V56 unknown scalar effect during descriptor relocation"),
                _ => {}
            }
        }
        if needs_timing {
            // Preserve the original byte extent. The reserved s_nop transport
            // denotes a proven descriptor transfer, not an actual guest NOP.
            // All real descriptor bytes still come from the typed draw binding.
            for &(at, dst, dwords, origin_idx) in &transfers {
                if !matches!(dwords, 4 | 8 | 16) || u16::from(dst) + u16::from(dwords) > 106 {
                    return Err("V58 invalid timed transfer");
                }
                let tag = 0xbf808000u32 | (u32::from(dwords) << 7) | u32::from(dst);
                output[at..at + 4].copy_from_slice(&tag.to_le_bytes());
                output[at + 4..at + 8]
                    .copy_from_slice(&(0xbf800000u32 | u32::from(origin_idx)).to_le_bytes());
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    static COUNT: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                        eprintln!(
                            "[PHOENIX-V58-TIMED-TRANSFER] at={at:#x} dst=s{dst} dwords={dwords}"
                        );
                    }
                }
            }
        }
    }
    Ok((output, mapped))
}
#[cfg(test)]
#[test]
fn phoenix_v50_descriptor_provenance() {
    let words = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    let origins = [
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 0,
            words: 4,
        },
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 16,
            words: 4,
        },
    ];
    let code = words(&[0xf40c0004, 0xfa000000, 0xbf8cc07f, 0xbf810000]);
    let (out, mapped) = phoenix_v50_descriptor_origins(&code, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    assert_eq!(&out[..8], &words(&[0xbf800000, 0xbf800000]));
    assert!(phoenix_v50_descriptor_origins(&code, &origins[..1]).is_err());
    let bad = words(&[
        0xf40c0004, 0xfa000000, 0xf4000006, 0xfa000000, 0xbf8cc07f, 0xbf810000,
    ]);
    assert!(phoenix_v50_descriptor_origins(&bad, &origins).is_err());
    let plain = words(&[0xf4000306, 0xfa000000, 0xbf8cc07f, 0xbf810000]);
    let (out, mapped) = phoenix_v50_descriptor_origins(&plain, &origins).unwrap();
    assert_eq!(out, plain);
    assert_eq!(mapped, [None, None]);
}

#[cfg(test)]
#[test]
fn phoenix_v70_relocation_exec_region() {
    let words = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    let origins = [
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 0,
            words: 4,
        },
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 16,
            words: 4,
        },
    ];
    // Transfer + wait, then compare/branch over two nops: relocation succeeds
    // and the straight-line transfer mapping is unchanged.
    let code = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0x7da40f08, 0xbf880002, 0xbf800000, 0xbf800000,
        0xbf810000,
    ]);
    let (_, mapped) = phoenix_v50_descriptor_origins(&code, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    // VCC branches to the alternate arm. The first arm jumps over
    // exactly one instruction to the common join.
    let diamond = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0xbf860002, 0xbf800000, 0xbf820001, 0xbf800000,
        0xbf810000,
    ]);
    let (_, mapped) = phoenix_v50_descriptor_origins(&diamond, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    // The same transfer inside the divergent region is refused.
    let inside = words(&[0x7da40f08, 0xbf880002, 0xf40c0004, 0xfa000000, 0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&inside, &origins).is_err());
    // A branch with no preceding EXEC compare is refused.
    let bare = words(&[0xbf880002, 0xbf800000, 0xbf800000, 0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&bare, &origins).is_err());
}

// PHOENIX_V58_EXEC_NEUTRAL: measured PS shape (576-byte PS, six pipelines)
// is v_cmpx -> v_log_f32_e32 v2, v2 -> s_cbranch_execz. The vector op has
// no scalar-register effect and cannot write EXEC, so the compare stays
// live across it; an intervening scalar-register writer still rejects.
#[cfg(test)]
#[test]
fn phoenix_v58_relocation_exec_neutral_interleave() {
    let words = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    let origins = [
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 0,
            words: 4,
        },
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 16,
            words: 4,
        },
    ];
    // Transfer + wait, cmpx, v_log_f32_e32 v2, v2 (0x7e044f02), then
    // s_cbranch_execz over two nops to the join.
    let code = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0x7da40f08, 0x7e044f02, 0xbf880002, 0xbf800000,
        0xbf800000, 0xbf810000,
    ]);
    let (_, mapped) = phoenix_v50_descriptor_origins(&code, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    // The symmetric nonzero form consumes the same sticky predicate.
    let nonzero = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0x7da40f08, 0x7e044f02, 0xbf890002, 0xbf800000,
        0xbf800000, 0xbf810000,
    ]);
    let (_, mapped) = phoenix_v50_descriptor_origins(&nonzero, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    // A scalar-pipe writer to a non-EXEC SGPR (s_mov_b32 s8, 0) executes
    // regardless of EXEC and cannot disturb the compare result; the
    // provenance loss for s8 itself is handled by the ordinary SGPR
    // effect tracking below.
    let scalar_between = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0x7da40f08, 0xbe880380, 0xbf880002, 0xbf800000,
        0xbf800000, 0xbf810000,
    ]);
    let _ = phoenix_v50_descriptor_origins(&scalar_between, &origins).unwrap();
    // A writer into the EXEC pair itself (s_mov_b32 s126, 0) destroys
    // the compare result, so the branch no longer proves.
    let disturbed = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0x7da40f08, 0xbefe0380, 0xbf880002, 0xbf800000,
        0xbf800000, 0xbf810000,
    ]);
    assert!(phoenix_v50_descriptor_origins(&disturbed, &origins).is_err());
}

// Logged residual shape (predicate-20261212-191209.log, six pipelines):
// [PHOENIX-V50-CMPX-TRACE] instr=s_mov_b32 s2, 0x3f870a3d prev_cmpx=1
// between an EXEC compare and its branch, at PS offsets 0xb4 / 0xec in
// 576-byte pixel shaders. The scalar move writes neither EXEC nor VCC;
// both branch senses consume the sticky predicate.
#[cfg(test)]
#[test]
fn phoenix_v58_relocation_scalar_mov_between_cmpx_and_branch() {
    let words = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    let origins = [
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 0,
            words: 4,
        },
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 16,
            words: 4,
        },
    ];
    // s_mov_b32 s16, 0x3f870a3d: SOP1 dst=16 (0x90), src=0xff literal
    // follows. The logged guest shape writes s2, but in this fixture the
    // relocated descriptors occupy s0..s8, so the literal move must target
    // a free non-EXEC SGPR or the post-pass rightly reports a preloaded
    // descriptor destination overwritten.
    let mov_s16_imm = [0xbe9003ff, 0x3f870a3d];
    for branch in [0xbf880002u32, 0xbf890002] {
        let mut ws = vec![0xf40c0004, 0xfa000000, 0xbf8cc07f, 0x7da40f08];
        ws.extend(mov_s16_imm);
        ws.extend([branch, 0xbf800000, 0xbf800000, 0xbf810000]);
        let code = words(&ws);
        let (_, mapped) = phoenix_v50_descriptor_origins(&code, &origins).unwrap();
        assert_eq!(mapped, [Some(0), Some(4)]);
    }
}

#[cfg(test)]
#[test]
fn phoenix_v77_relocation_loop_backedge() {
    let words = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    let origins = [
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 0,
            words: 4,
        },
        PhoenixV50DescriptorOrigin {
            base: 8,
            byte_offset: 16,
            words: 4,
        },
    ];
    // Transfer + wait, then a one-instruction loop (header nop at 0xc,
    // s_cbranch_vccz at 0x10 back to 0xc: imm = (0xc-(0x10+4))/4 = -2).
    let code = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0xbf800000, 0xbf86fffe, 0xbf810000,
    ]);
    let (_, mapped) = phoenix_v50_descriptor_origins(&code, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    // A dynamic (soffset) pointer load inside the loop body stays in the
    // stream for the V66 pass: relocation admits it.
    let dynload = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0xf4080314, 0x00000000, 0xbf86fffd, 0xbf810000,
    ]);
    let (_, mapped) = phoenix_v50_descriptor_origins(&dynload, &origins).unwrap();
    assert_eq!(mapped, [Some(0), Some(4)]);
    // An immediate-offset table transfer inside the loop body is refused.
    let bad = words(&[
        0xf40c0004, 0xfa000000, 0xbf8cc07f, 0xf4000306, 0xfa000000, 0xbf86fffd, 0xbf810000,
    ]);
    assert!(phoenix_v50_descriptor_origins(&bad, &origins).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_descriptor_independent_consumer() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let o = [PhoenixV50DescriptorOrigin {
        base: 8,
        byte_offset: 0,
        words: 4,
    }];
    // First read is from s[0:3]. A later table transfer fills s[16:19],
    // not the already-consumed descriptor. No earlier write overlaps it.
    let code = raw(&[
        0xf4200500, 0xfa000000, 0xbf8cc07f, 0xf4080404, 0xfa000000, 0xbf8cc07f, 0xbf810000,
    ]);
    let (_, m) = phoenix_v50_descriptor_origins(&code, &o).unwrap();
    assert_eq!(m, [Some(16)]);
    // PHOENIX_V70_DESC_LIFETIME: the same quad fully rematerialized after
    // its consumer executed is sequential reuse, admitted and rebound by
    // the timed transfer tag (the former blanket V51 rejection is gone).
    let code = raw(&[
        0xf4200508, 0xfa000000, 0xbf8cc07f, 0xf4080404, 0xfa000000, 0xbf8cc07f, 0xbf810000,
    ]);
    let (_, m) = phoenix_v50_descriptor_origins(&code, &o).unwrap();
    assert_eq!(m, [Some(16)]);
}

#[cfg(test)]
#[test]
fn phoenix_v52_census_lists_every_bad_word() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    // 0xbe8f047e is an unaligned SGPR pair, which V51 deliberately rejects.
    let (ok, bad) = phoenix_v52_census(&raw(&[0xbf800000, 0xbe8f047e, 0xbf810000]));
    assert_eq!(ok, 2);
    assert_eq!(bad.len(), 1);
    assert_eq!((bad[0].0, bad[0].1), (4, 0xbe8f047e));
    let (ok, bad) = phoenix_v52_census(&raw(&[0xbf800000, 0xbf810000]));
    assert_eq!((ok, bad.len()), (2, 0));
    assert!(phoenix_v52_census(&[]).1.is_empty());
    // A truncated trailing word must not panic or loop.
    let _ = phoenix_v52_census(&[0x00, 0x00, 0x80]);
    for (w, c) in [
        (0xbe8f047eu32, "SOP1"),
        (0xf4080404, "SMEM"),
        (0xd5510108, "VOP3"),
        (0xf8001c0f, "EXP"),
        (0xbf810000, "SOPP"),
    ] {
        assert_eq!(phoenix_v52_class(w), c);
    }
}

// PHOENIX_V55_OPERANDS: only fold an offset if the precise reaching value
// was established by a scalar MOV in this straight-line instruction stream.
// A loaded scalar, a nonuniform/control-flow value, or an unknown write is
// not substituted. The dynamic instruction stays in the stream in that case.
fn phoenix_v55_specialize_smem(code: &[u8]) -> Result<Vec<u8>, &'static str> {
    let nodes =
        xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|_| "V55 SMEM decode")?;
    let mut output = code.to_vec();
    if nodes.iter().any(|n| n.branch_target().is_some()) {
        return Ok(output);
    }
    let mut known: [Option<u32>; 128] = [None; 128];
    for n in nodes {
        match n.instruction {
            Instruction::NativeScalarPointerLoadReg {
                dst,
                offset,
                soffset,
                dwords,
                ..
            } => {
                if let Some(total) = known[usize::from(soffset)]
                    .and_then(|x| x.checked_add(offset))
                    .filter(|x| x % 4 == 0 && *x < 0x100000)
                {
                    output[n.offset + 4..n.offset + 8]
                        .copy_from_slice(&(0xfa000000u32 | total).to_le_bytes());
                }
                for r in usize::from(dst)..usize::from(dst) + usize::from(dwords) {
                    known[r] = None;
                }
            }
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst,
                src,
            } if dst <= 105 => {
                let value = match src {
                    ScalarSource::Immediate(v) => Some(v),
                    ScalarSource::Register(r) if r <= 105 => known[usize::from(r)],
                    _ => None,
                };
                known[usize::from(dst)] = value;
            }
            Instruction::ScalarPointerLoad { dst, dwords, .. }
            | Instruction::ScalarBufferLoad { dst, dwords, .. } => {
                for r in usize::from(dst)..(usize::from(dst) + usize::from(dwords)).min(128) {
                    known[r] = None;
                }
            }
            Instruction::ScalarNop { .. }
            | Instruction::InstructionPrefetch { .. }
            | Instruction::VectorNop
            | Instruction::WaitScalarLoad
            | Instruction::NativeWaitCounts { .. }
            | Instruction::EndProgram => {}
            _ => match phoenix_v56_sgpr_effect(n.instruction) {
                Some(None) => {}
                Some(Some((dst, n))) => {
                    for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(128) {
                        known[r] = None;
                    }
                }
                None => known.fill(None),
            },
        }
    }
    Ok(output)
}
#[cfg(test)]
#[test]
fn phoenix_v55_smem_static_reaching_value() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    // s_mov_b32 s0, 16; s_load_dwordx4 s[12:15], s[40:41], s0
    let before = raw(&[0xbe800390, 0xf4080314, 0, 0xbf8cc07f, 0xbf810000]);
    let after = phoenix_v55_specialize_smem(&before).unwrap();
    assert_eq!(&after[8..12], &0xfa000010u32.to_le_bytes());
    assert_eq!(after.len(), before.len());
    let dynamic = raw(&[0xf4080314, 0, 0xbf8cc07f, 0xbf810000]);
    assert_eq!(phoenix_v55_specialize_smem(&dynamic).unwrap(), dynamic);
}

#[cfg(test)]
#[test]
fn phoenix_v55_descriptor_alias() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let o = [PhoenixV50DescriptorOrigin {
        base: 8,
        byte_offset: 0,
        words: 4,
    }];
    // Copy s[8:9] to s[12:13], then load s[0:3] using the alias.
    let code = raw(&[
        0xbe8c0308, 0xbe8d0309, 0xf4080006, 0xfa000000, 0xbf8cc07f, 0xbf810000,
    ]);
    assert_eq!(
        phoenix_v50_descriptor_origins(&code, &o).unwrap().1,
        [Some(0)]
    );
    let bad = raw(&[
        0xbe8c0308, 0xbe8d030a, 0xf4080004, 0xfa000000, 0xbe880380, 0xf4080004, 0xfa000000,
        0xbf8cc07f, 0xbf810000,
    ]);
    assert!(phoenix_v50_descriptor_origins(&bad, &o).is_err());
}

// PHOENIX_V56_SGPR_EFFECTS
// Some(None): no ordinary SGPR write. Some(Some): explicit destination span.
// None: unclassified effects, never use a guessed entry-root identity.
fn phoenix_v56_sgpr_effect(ins: Instruction) -> Option<Option<(u8, u8)>> {
    match ins {
        Instruction::ScalarPointerLoad { dst, dwords, .. }
        | Instruction::NativeScalarPointerLoadReg { dst, dwords, .. }
        | Instruction::ScalarBufferLoad { dst, dwords, .. } => Some(Some((dst, dwords))),
        Instruction::NativeMaskPair { dst, .. } | Instruction::NativeMaskLogic { dst, .. } => {
            Some(Some((dst, 2)))
        }
        Instruction::NativeReadLane { dst, .. }
        | Instruction::NativeReadFirstLane { dst, .. }
        | Instruction::ScalarUnary { dst, .. }
        | Instruction::ScalarAlu { dst, .. }
        | Instruction::ScalarImmediate { dst, .. } => Some(Some((dst, 1))),
        Instruction::VectorCarryVop3 { sdst, .. }
        | Instruction::VectorCompareVop3 { sdst, .. }
        | Instruction::VectorCompareVop3Pair { sdst, .. } => Some(Some((sdst, 2))),
        Instruction::NativeCmpVop3Mixed { sdst, .. } => Some(Some((sdst, 2))),
        Instruction::ScalarNop { .. }
        | Instruction::VectorNop
        | Instruction::InstructionPrefetch { .. }
        | Instruction::EndProgram
        | Instruction::WaitLoad
        | Instruction::WaitStore
        | Instruction::WaitScalarLoad
        | Instruction::NativeWaitCounts { .. }
        | Instruction::MoveB32 { .. }
        | Instruction::VectorUnary { .. }
        | Instruction::VectorSwap { .. }
        | Instruction::VectorUnaryVop3 { .. }
        | Instruction::VectorIntegerMixedVop3 { .. }
        | Instruction::VectorIntegerTernaryVop3 { .. }
        | Instruction::VectorAluVop3 { .. }
        | Instruction::VectorBinaryMixedVop3 { .. }
        | Instruction::VectorBinaryVop3 { .. }
        | Instruction::VectorCndmaskVop3 { .. }
        | Instruction::VectorFloatAluVop3 { .. }
        | Instruction::NativeBinaryF32Vop3 { .. }
        | Instruction::VectorF16AluVop3 { .. }
        | Instruction::VectorLdexpF16Vop3 { .. }
        | Instruction::VectorPackF16Vop3 { .. }
        | Instruction::VectorF16TernaryVop3 { .. }
        | Instruction::VectorTernaryVop3 { .. }
        | Instruction::VectorPackedVop3 { .. }
        | Instruction::VectorPackedMadVop3 { .. }
        | Instruction::VectorPackedDotVop3 { .. }
        | Instruction::VectorPackedFloatVop3 { .. }
        | Instruction::VectorPackedFloatTernaryVop3 { .. }
        | Instruction::VectorAlu { .. }
        | Instruction::VectorCompare { .. }
        | Instruction::ScalarCompare { .. }
        | Instruction::ScalarBitTest { .. }
        | Instruction::ScalarImmediateCompare { .. }
        | Instruction::NativeScalarAddF32 { .. }
        | Instruction::NativeCndmaskImmediate { .. }
        | Instruction::NativeCmpxEqU32 { .. }
        | Instruction::NativeCmpxEqU32Mixed { .. }
        | Instruction::BranchSccZero { .. }
        | Instruction::BranchSccNonzero { .. }
        | Instruction::BranchExecZero { .. }
        | Instruction::BranchExecNonzero { .. }
        | Instruction::BranchVccZero { .. }
        | Instruction::BranchVccNonzero { .. }
        | Instruction::Branch { .. }
        | Instruction::NativeNullMove
        | Instruction::NativeFmacF32 { .. }
        | Instruction::NativeFmaF32 { .. }
        | Instruction::NativeFloatTriple { .. }
        | Instruction::NativeFloatTripleMixed { .. }
        | Instruction::NativeExpF32 { .. }
        | Instruction::NativeLogF32 { .. }
        | Instruction::NativeBufferLoad4Offset { .. }
        | Instruction::NativeBufferLoad3 { .. }
        | Instruction::NativeImageStore { .. }
        | Instruction::NativeSampleArrayL { .. }
        | Instruction::NativeGather4Lz { .. }
        | Instruction::NativeCompressedExport { .. }
        | Instruction::NativeImageSample2d { .. }
        | Instruction::BufferLoad { .. }
        | Instruction::BufferStore { .. }
        | Instruction::TypedBufferLoad { .. }
        | Instruction::TypedBufferStore { .. }
        | Instruction::BufferAtomicAdd { .. }
        | Instruction::BufferAtomicCmpSwap { .. }
        | Instruction::FlatLoadDword { .. }
        | Instruction::FlatLoadDwordx4 { .. }
        | Instruction::FlatStoreDword { .. }
        | Instruction::FlatStoreDwordx4 { .. }
        | Instruction::GlobalLoadDword { .. }
        | Instruction::GlobalLoadDwordx4 { .. }
        | Instruction::GlobalStoreDword { .. }
        | Instruction::GlobalStoreDwordx4 { .. }
        | Instruction::ScratchLoadUbyte { .. }
        | Instruction::ScratchLoadSbyte { .. }
        | Instruction::ScratchLoadUshort { .. }
        | Instruction::ScratchLoadSshort { .. }
        | Instruction::ScratchLoadDword { .. }
        | Instruction::ScratchLoadDwordx2 { .. }
        | Instruction::ScratchLoadDwordx3 { .. }
        | Instruction::ScratchLoadDwordx4 { .. }
        | Instruction::ScratchStoreByte { .. }
        | Instruction::ScratchStoreShort { .. }
        | Instruction::ScratchStoreDword { .. }
        | Instruction::ScratchStoreDwordx2 { .. }
        | Instruction::ScratchStoreDwordx3 { .. }
        | Instruction::ScratchStoreDwordx4 { .. }
        | Instruction::Interpolate { .. }
        | Instruction::InterpolateMove { .. }
        | Instruction::Export { .. }
        | Instruction::ImageLoad { .. }
        | Instruction::ImageLoadMip { .. }
        | Instruction::ImageStore { .. }
        | Instruction::ImageStoreMip { .. }
        | Instruction::ImageGetResInfo { .. }
        | Instruction::ImageSampleLz { .. }
        | Instruction::ImageSampleL { .. }
        | Instruction::ImageSampleB { .. }
        | Instruction::ImageSampleD { .. }
        | Instruction::ImageGather4 { .. }
        | Instruction::DataShareWrite { .. }
        | Instruction::DataShareSwizzle { .. }
        | Instruction::DataSharePermute { .. }
        | Instruction::DataShareWriteAddTid { .. }
        | Instruction::DataShareReadAddTid { .. }
        | Instruction::DataShareWriteNarrow { .. }
        | Instruction::DataShareWriteD16High { .. }
        | Instruction::DataShareWriteWide { .. }
        | Instruction::DataShareWrite2 { .. }
        | Instruction::DataShareWrite2Wide { .. }
        | Instruction::DataShareRead { .. }
        | Instruction::DataShareReadNarrow { .. }
        | Instruction::DataShareReadD16 { .. }
        | Instruction::DataShareReadWide { .. }
        | Instruction::DataShareRead2 { .. }
        | Instruction::DataShareRead2Wide { .. }
        | Instruction::DataShareAtomicAdd { .. }
        | Instruction::DataShareAtomicAddReturn { .. }
        | Instruction::DataShareAtomicAddF32 { .. }
        | Instruction::DataShareAtomicBitwise { .. }
        | Instruction::DataShareAtomicMinMax { .. }
        | Instruction::DataShareAtomicArithmetic { .. }
        | Instruction::DataShareAtomicExchange { .. }
        | Instruction::DataShareAtomicExchange2 { .. }
        | Instruction::Barrier
        | Instruction::NativeRcpF32 { .. }
        | Instruction::NativeSqrtF32 { .. }
        | Instruction::NativeCosF32 { .. }
        | Instruction::NativeSinF32 { .. } => Some(None),
        _ => None,
    }
}

// Limit evidence to 16 sites per process; thousands of identical PSO attempts
// must not generate an unbounded amount of output.
fn phoenix_v56_pointer_trace(
    nodes: &[xenora_decoder::DecodedInstruction],
    at: usize,
    base: u8,
    words: &[Option<u8>; 256],
    origins: &[PhoenixV50DescriptorOrigin],
) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 16 {
        return;
    }
    let b = usize::from(base);
    eprintln!(
        "[PHOENIX-V56-PROVENANCE] at={at:#x} base=s{base} identity={:?}/{:?} origins={origins:?}",
        words[b],
        words[b + 1]
    );
    for n in nodes
        .iter()
        .filter(|n| n.offset < at)
        .rev()
        .take(32)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        eprintln!(
            "[PHOENIX-V56-PREFIX] at={:#x} {:?}",
            n.offset, n.instruction
        );
    }
}

// PHOENIX_V70_READFIRSTLANE: the destination is an SGPR (like
// NativeReadLane), so overwriting it invalidates any descriptor identity
// tracked for that SGPR rather than for a VGPR of the same number.
#[cfg(test)]
#[test]
fn phoenix_v56_readfirstlane_is_sgpr_write() {
    assert_eq!(
        phoenix_v56_sgpr_effect(Instruction::NativeReadFirstLane {
            dst: 1,
            src: VectorSource::Register(6)
        }),
        Some(Some((1, 1)))
    );
}

#[cfg(test)]
#[test]
fn phoenix_v56_descriptor_survives_vector_work() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let roots = [PhoenixV50DescriptorOrigin {
        base: 8,
        byte_offset: 0,
        words: 4,
    }];
    // Copy the table pointer pair to s12:s13; unrelated v_mov must not erase it.
    let code = raw(&[
        0xbe8c0308, 0xbe8d0309, 0x7e040280, 0xf4080006, 0xfa000000, 0xbf8cc07f, 0xbf810000,
    ]);
    assert_eq!(
        phoenix_v50_descriptor_origins(&code, &roots).unwrap().1,
        [Some(0)]
    );
    // A real modification to the low half is still rejected.
    let bad = raw(&[
        0xbe880380, 0x7e040280, 0xf4080004, 0xfa000000, 0xbf8cc07f, 0xbf810000,
    ]);
    assert!(phoenix_v50_descriptor_origins(&bad, &roots).is_err());
}
#[cfg(test)]
#[test]
fn phoenix_v56_smem_constant_survives_vector_work() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let code = raw(&[
        0xbe800390, 0x7e040280, 0xf4080314, 0, 0xbf8cc07f, 0xbf810000,
    ]);
    let specialized = phoenix_v55_specialize_smem(&code).unwrap();
    assert_eq!(&specialized[12..16], &0xfa000010u32.to_le_bytes());
    assert_eq!(specialized.len(), code.len());
}

#[cfg(test)]
#[test]
fn phoenix_v57_compact_root_zero_extension() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let o = [PhoenixV50DescriptorOrigin {
        base: 8,
        byte_offset: 32,
        words: 4,
    }];
    let code = raw(&[0xbe890380, 0xf4080004, 0xfa000020, 0xbf8cc07f, 0xbf810000]);
    let (out, map) = phoenix_v57_descriptor_origins(&code, &o, &[8]).unwrap();
    assert_eq!(map, [Some(0)]);
    assert_eq!(&out[4..12], &raw(&[0xbf800000, 0xbf800000]));
    assert_eq!(&out[..4], &code[..4]);
    // Never reinterpret a full-width pointer as a compact one.
    assert!(phoenix_v50_descriptor_origins(&code, &o).is_err());
    let nonzero = raw(&[0xbe890381, 0xf4080004, 0xfa000020, 0xbf8cc07f, 0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&nonzero, &o, &[8]).is_err());
    let low_overwritten = raw(&[
        0xbe880380, 0xbe890380, 0xf4080004, 0xfa000020, 0xbf8cc07f, 0xbf810000,
    ]);
    assert!(phoenix_v57_descriptor_origins(&low_overwritten, &o, &[8]).is_err());
    let high_unknown = raw(&[0xf4080004, 0xfa000020, 0xbf8cc07f, 0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&high_unknown, &o, &[8]).is_err());
    assert!(phoenix_v50_descriptor_origins(&high_unknown, &o).is_ok());
    assert!(phoenix_v57_descriptor_origins(&code, &o, &[10]).is_err());
}
#[cfg(test)]
#[test]
fn phoenix_v57_compact_root_copy() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let o = [PhoenixV50DescriptorOrigin {
        base: 8,
        byte_offset: 64,
        words: 4,
    }];
    let code = raw(&[
        0xbe890380, 0xbe8c0308, 0xbe8d0309, 0x7e040280, 0xf4080006, 0xfa000040, 0xbf8cc07f,
        0xbf810000,
    ]);
    assert_eq!(
        phoenix_v57_descriptor_origins(&code, &o, &[8]).unwrap().1,
        [Some(0)]
    );
}

#[cfg(test)]
#[test]
fn phoenix_v58_timed_descriptor_overlap() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let origins = [PhoenixV50DescriptorOrigin {
        base: 8,
        byte_offset: 32,
        words: 4,
    }];
    // s9=0 is needed for the compact root; the load then writes s8:s11.
    let code = raw(&[0xbe890380, 0xf4080204, 0xfa000020, 0xbf8cc07f, 0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&code, &origins, &[8]).is_err());
    let (out, map) = phoenix_v58_descriptor_origins(&code, &origins, &[8]).unwrap();
    assert_eq!(map, [Some(8)]);
    assert_eq!(out.len(), code.len());
    assert_eq!(&out[..4], &code[..4]);
    assert_eq!(&out[4..8], &0xbf808208u32.to_le_bytes());
    assert!(phoenix_v58_descriptor_origins(&out, &origins, &[8]).is_err());
    let bad = raw(&[0xbe890381, 0xf4080204, 0xfa000020, 0xbf8cc07f, 0xbf810000]);
    assert!(phoenix_v58_descriptor_origins(&bad, &origins, &[8]).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_wait_gate() {
    let code: Vec<u8> = [0xbf8c3f70u32, 0xbf8cff0f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_v33b_graphics_code(&code, false).is_ok());
}

/// V60: collect actual indexed CBV consumer quads. No resource kind or stride
/// is inferred here; the loader must validate both against the used record.
pub fn phoenix_v60_indexed_resources(
    code: &[u8],
) -> Result<std::collections::BTreeSet<u8>, &'static str> {
    let code = phoenix_v47_graphics_extent(code)?;
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|_| "V60 indexed load decode")?;
    let mut out = std::collections::BTreeSet::new();
    for node in nodes {
        match node.instruction {
            Instruction::BufferLoad {
                resource,
                width: xenora_decoder::BufferLoadWidth::Dwordx4,
                ..
            } if resource % 4 == 0 && resource <= 100 => {
                out.insert(resource);
            }
            Instruction::BufferLoad { .. } => {
                return Err("V60 unsupported indexed buffer width/resource");
            }
            _ => {}
        }
    }
    Ok(out)
}
#[cfg(test)]
#[test]
fn phoenix_v60_indexed_census() {
    let code: Vec<u8> = [0xe0382000u32, 0x80000a00, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert_eq!(
        phoenix_v60_indexed_resources(&code)
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![0]
    );
    assert!(phoenix_v33b_graphics_code(&code, false).is_ok());
}

// Verify that a typed resource lifetime actually starts at a V58 transfer.
// A scalar constant may share physical SGPRs only when the decoded shader
// reaches a full descriptor replacement BEFORE any corresponding sample.
pub fn phoenix_v63_timed_sample_span(
    code: &[u8],
    base: u8,
    words: u8,
) -> Result<bool, &'static str> {
    if !matches!(words, 4 | 8) || u16::from(base) + u16::from(words) > 106 {
        return Err("V63 descriptor span");
    }
    let end = u16::from(base) + u16::from(words);
    let mut ready = false;
    let mut sampled = false;
    let nodes =
        xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|_| "V63 lifetime decode")?;
    for n in nodes {
        match n.instruction {
            Instruction::ScalarNop { cycles } if cycles & 0xf000 == 0x8000 => {
                let first = cycles & 127;
                let count = (cycles >> 7) & 31;
                if first < end && u16::from(base) < first + count {
                    ready = first <= u16::from(base) && first + count >= end;
                }
            }
            Instruction::ImageSampleLz {
                resource, sampler, ..
            }
            | Instruction::ImageSampleL {
                resource, sampler, ..
            }
            | Instruction::NativeImageSample2d {
                resource, sampler, ..
            } => {
                if (words == 8 && resource == base) || (words == 4 && sampler == base) {
                    if !ready {
                        return Ok(false);
                    }
                    sampled = true;
                }
            }
            _ => {}
        }
    }
    Ok(sampled)
}

/// PHOENIX_XBOX_IMMEDIATE_SAMPLER: proven immediate sampler quads. Xbox
/// root-kind-4 samplers carry their four SQ_IMG_SAMP words as immediate
/// `s_mov_b32` writes in the shader code, not as host-bound descriptors.
/// A quad is reported only when all four dwords are known at an image
/// sample instruction: straight-line `s_mov_b32` immediates (or copies of
/// proven SGPRs) since the last control-flow instruction or transport
/// tag. Any other SGPR write clears provenance; two different proven
/// quads for the same sampler base poison the entry (mutually exclusive
/// arms would need two slots, which the texture plan does not model).
pub fn phoenix_immediate_sampler_words(code: &[u8]) -> Result<Vec<(u8, [u32; 4])>, &'static str> {
    let mut values: [Option<u32>; 106] = [None; 106];
    let mut out: Vec<(u8, [u32; 4])> = Vec::new();
    let mut poisoned: Vec<u8> = Vec::new();
    // Streamed decode like the lifter: guest code carries undecodable
    // padding after s_endpgm (0xbf9f0000 runs), so whole-stream decode
    // would refuse programs the lifter accepts.
    let mut offset = 0;
    while offset < code.len() {
        let n = xenora_decoder::decode_at(Architecture::Gfx1030, code, offset)
            .map_err(|_| "immediate sampler decode")?;
        offset += usize::from(n.byte_len);
        if matches!(n.instruction, Instruction::EndProgram) {
            break;
        }
        match n.instruction {
            Instruction::ImageSampleLz { sampler, .. }
            | Instruction::ImageSampleL { sampler, .. }
            | Instruction::ImageSampleB { sampler, .. }
            | Instruction::ImageSampleD { sampler, .. }
            | Instruction::ImageGather4 { sampler, .. }
            | Instruction::NativeImageSample2d { sampler, .. }
            | Instruction::NativeImageSample2dArray { sampler, .. } => {
                let base = usize::from(sampler);
                if base + 4 <= 106 && !poisoned.contains(&sampler) {
                    if let [Some(a), Some(b), Some(c), Some(d)] = values[base..base + 4] {
                        let words = [a, b, c, d];
                        match out.iter().find(|(s, _)| *s == sampler) {
                            Some((_, existing)) if *existing != words => {
                                poisoned.push(sampler);
                            }
                            Some(_) => {}
                            None => out.push((sampler, words)),
                        }
                    }
                }
                continue;
            }
            Instruction::Branch { .. }
            | Instruction::BranchSccZero { .. }
            | Instruction::BranchSccNonzero { .. }
            | Instruction::BranchExecZero { .. }
            | Instruction::BranchExecNonzero { .. }
            | Instruction::BranchVccZero { .. }
            | Instruction::BranchVccNonzero { .. } => {
                values = [None; 106];
                continue;
            }
            _ => {}
        }
        let prior = values;
        match phoenix_v56_sgpr_effect(n.instruction) {
            Some(Some((dst, count))) => {
                let lo = usize::from(dst).min(106);
                let hi = (lo + usize::from(count)).min(106);
                for slot in &mut values[lo..hi] {
                    *slot = None;
                }
                if let Instruction::ScalarUnary {
                    op: ScalarUnaryOp::MovB32,
                    dst,
                    src,
                } = n.instruction
                {
                    if dst <= 105 {
                        values[usize::from(dst)] = match src {
                            ScalarSource::Immediate(bits) => Some(bits),
                            ScalarSource::Register(r) if r <= 105 => prior[usize::from(r)],
                            _ => None,
                        };
                    }
                }
                if let Instruction::ScalarImmediate {
                    op: xenora_decoder::ScalarImmediateOp::MovkI32,
                    dst,
                    simm16,
                } = n.instruction
                {
                    if dst <= 105 {
                        values[usize::from(dst)] = Some(i32::from(simm16 as i16) as u32);
                    }
                }
            }
            Some(None) => {
                if let Instruction::ScalarNop { cycles } = n.instruction {
                    if cycles & 0xf000 == 0x8000 {
                        let lo = usize::from((cycles & 127) as u8).min(106);
                        let hi = (lo + usize::from(((cycles >> 7) & 31) as u8)).min(106);
                        for slot in &mut values[lo..hi] {
                            *slot = None;
                        }
                    }
                }
            }
            None => {}
        }
    }
    out.retain(|(s, _)| !poisoned.contains(s));
    Ok(out)
}

#[cfg(test)]
#[test]
fn phoenix_immediate_sampler_words_scan() {
    // s_mov_b32 s8, 0x92; s_mov_b32 s9, 0; s_mov_b32 s10, 0; s_mov_b32 s11, 0;
    // image_sample_lz v[12:15], v[2:3], s[12:19], s[8:11]; s_endpgm
    let words = [
        0xbe8803ffu32,
        0x00000092,
        0xbe890380,
        0xbe8a0380,
        0xbe8b0380,
        0xf09c0f08,
        0x00430c02,
        0xbf810000,
    ];
    let code: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    assert_eq!(
        phoenix_immediate_sampler_words(&code).unwrap(),
        vec![(8, [0x92, 0, 0, 0])]
    );
    // A branch between the movs and the sample clears provenance.
    let mut branched = words[..5].to_vec();
    branched.push(0xbf880002); // s_cbranch_execz
    branched.extend_from_slice(&words[5..]);
    let code: Vec<u8> = branched.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_immediate_sampler_words(&code).unwrap().is_empty());
    // A sample before any proving mov reports nothing.
    let code: Vec<u8> = words[5..]
        .iter()
        .copied()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(phoenix_immediate_sampler_words(&code).unwrap().is_empty());
}

#[cfg(test)]
#[test]
#[ignore = "local rdna decode helper: set XENORA_DEBUG_RDNA to a capture .rdna path"]
fn phoenix_debug_dump_rdna() {
    let path = std::env::var("XENORA_DEBUG_RDNA").expect("XENORA_DEBUG_RDNA set");
    let code = std::fs::read(&path).expect("rdna readable");
    eprintln!("file={path} bytes={}", code.len());
    eprintln!(
        "immediate samplers: {:?}",
        phoenix_immediate_sampler_words(&code)
    );
    let mut offset = 0;
    while offset < code.len() {
        match xenora_decoder::decode_at(Architecture::Gfx1030, &code, offset) {
            Ok(n) => {
                eprintln!("{:#06x}: {}", n.offset, n.instruction);
                offset += usize::from(n.byte_len);
            }
            Err(e) => {
                eprintln!("decode error at {:#x}: {e}", e.offset);
                break;
            }
        }
    }
}

#[cfg(test)]
#[test]
fn phoenix_v65_descriptor_census() {
    // s_buffer_load_dwordx4 s[8:11],s[0:3],s14; s_waitcnt; s_endpgm.
    let code: Vec<u8> = [0xf4280200u32, 0x1c000000, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let (fixed, dynamic) = phoenix_v65_descriptor_contract(&code, true).unwrap();
    assert!(fixed.is_empty());
    assert_eq!(dynamic.into_iter().collect::<Vec<_>>(), vec![0]);
    assert!(phoenix_v45_descriptor_loads(&code).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v46_sample_pairs_admit_explicit_lod() {
    // image_sample_l v[12:15], v[2:4], s[4:11], s[0:3] dmask:0xf (the
    // slot86 splash/UI PS encoding); s_endpgm. The census must return the
    // (resource, sampler) pair exactly as for level-zero samples: the
    // lifter carries coord+2 as the LOD operand and the emitter clamps it
    // to the uploaded texture's mip range.
    let explicit: Vec<u8> = [0xf090_0f08u32, 0x0001_0c02, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert_eq!(phoenix_v46_sample_pairs(&explicit).unwrap(), vec![(4, 0)]);
    // image_sample_lz v[12:15], v[2:3], s[4:11], s[0:3] dmask:0xf; s_endpgm
    // keeps the same pair admission.
    let level_zero: Vec<u8> = [0xf09c_0f08u32, 0x0001_0c02, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert_eq!(phoenix_v46_sample_pairs(&level_zero).unwrap(), vec![(4, 0)]);
    // The implicit NSA form of the sibling splash PS (image_sample
    // v11, [2, 3], s4, s0 dmask:0xf) keeps the same admission.
    let implicit: Vec<u8> = [0xf080_0f08u32, 0x0001_0b02, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert_eq!(phoenix_v46_sample_pairs(&implicit).unwrap(), vec![(4, 0)]);
    // The extent/end contract is unchanged: instruction bytes after the
    // terminator padding rule still reject.
    let mut unterminated = explicit.clone();
    unterminated.truncate(8);
    assert!(phoenix_v46_sample_pairs(&unterminated).is_err());
}

#[cfg(test)]
#[test]
fn censuses_accept_a_long_stream_ending_in_endpgm() {
    // 512 s_nop then s_endpgm: the extent guard decodes the whole stream and
    // both censuses consume that decode without re-parsing the extent.
    let mut code = Vec::new();
    for _ in 0..512 {
        code.extend_from_slice(&0xbf80_0000u32.to_le_bytes());
    }
    code.extend_from_slice(&0xbf81_0000u32.to_le_bytes());
    assert!(phoenix_v46_sample_pairs(&code).unwrap().is_empty());
    assert!(phoenix_v70_load_resources(&code).unwrap().is_empty());
}

#[cfg(test)]
fn test_translation(text: &str) -> CompiledShader {
    CompiledShader {
        disassembly: format!("disassembly {text}").into(),
        ir: format!("ir {text}").into(),
        msl: format!("msl {text}").into(),
        compute_output: None,
        used_sampler_slots: Vec::new(),
    }
}

#[cfg(test)]
#[test]
fn translation_flight_compiles_a_shared_key_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    let key = [0xa1; 32];
    let calls = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let calls = Arc::clone(&calls);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                cached_translation(key, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // Keep the translation in flight long enough for the
                    // sibling thread to join it as a follower.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    Ok(test_translation("shared"))
                })
            })
        })
        .collect();
    let results: Vec<CompiledShader> = threads
        .into_iter()
        .map(|thread| {
            thread
                .join()
                .expect("thread joined")
                .expect("translation ok")
        })
        .collect();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the key compiled once");
    assert_eq!(results[0].msl, results[1].msl);
    assert_eq!(results[0].ir, results[1].ir);
    assert_eq!(results[0].disassembly, results[1].disassembly);
}

#[cfg(test)]
#[test]
fn translation_flights_for_distinct_keys_overlap() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};

    let entered = Arc::new((Mutex::new(0usize), Condvar::new()));
    let start = Arc::new(Barrier::new(2));
    let overlapped = [
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    ];
    let threads: Vec<_> = (0..2)
        .map(|index| {
            let entered = Arc::clone(&entered);
            let start = Arc::clone(&start);
            let overlapped = Arc::clone(&overlapped[index]);
            std::thread::spawn(move || {
                start.wait();
                cached_translation([0xb0 + index as u8; 32], || {
                    // Both closures must be running at the same time: a
                    // shared compile lock would leave the first one
                    // waiting alone until the timeout below.
                    let (lock, wake) = &*entered;
                    let mut count = lock.lock().unwrap();
                    *count += 1;
                    wake.notify_all();
                    let timeout = std::time::Duration::from_secs(5);
                    while *count < 2 {
                        let (guard, elapsed) = wake.wait_timeout(count, timeout).unwrap();
                        count = guard;
                        if elapsed.timed_out() {
                            break;
                        }
                    }
                    overlapped.store(*count >= 2, Ordering::SeqCst);
                    Ok(test_translation("distinct"))
                })
                .expect("translation ok")
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("thread joined");
    }
    assert!(
        overlapped[0].load(Ordering::SeqCst),
        "first key saw the second compiling"
    );
    assert!(
        overlapped[1].load(Ordering::SeqCst),
        "second key saw the first compiling"
    );
}

#[cfg(test)]
#[test]
fn failed_translation_flight_shares_the_error_and_retries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    let key = [0xc3; 32];
    let attempts = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let attempts = Arc::clone(&attempts);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                cached_translation(key, || {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    // Give the sibling thread time to join this flight,
                    // so a shared failure is distinguishable from two
                    // independent compiles.
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    Err(CompileError::InvalidLength { bytes: 6 })
                })
            })
        })
        .collect();
    for thread in threads {
        let error = thread
            .join()
            .expect("thread joined")
            .expect_err("translation failed");
        assert!(matches!(error, CompileError::InvalidLength { bytes: 6 }));
    }
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "the shared failure compiled once"
    );
    // A failed flight leaves no entry: the next request compiles again.
    let retried = cached_translation(key, || {
        attempts.fetch_add(1, Ordering::SeqCst);
        Ok(test_translation("retried"))
    })
    .expect("retry succeeds");
    assert_eq!(retried.msl.as_ref(), "msl retried");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}
