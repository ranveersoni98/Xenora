// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure planning for reusable Metal dynamic shader libraries.
//!
//! A Metal *dynamic library* (`MTLDynamicLibrary`) is a separately compiled,
//! dynamically linkable bag of unqualified MSL functions and variables. An
//! executable `MTLLibrary` links against it, either automatically through the
//! install name embedded at compile time or explicitly through
//! `MTLCompileOptions.libraries` / `MTLRenderPipelineDescriptor.preloadedLibraries`.
//! Because a dynamic library can be serialized to disk and loaded again on a
//! later launch, it is the unit Apple recommends for avoiding a recompile of
//! shader code that several pipelines share.
//!
//! This module is the *planning* half only: it decides names, deduplicates
//! requests and describes what a serialized library is. It deliberately does
//! not create Metal objects. `objc2-metal`'s `MTLDynamicLibrary` feature is not
//! enabled in this crate's `Cargo.toml`, and no GPU work happens here.
//!
//! # Install-name convention
//!
//! A dynamic library's install name is its identity. It is embedded into every
//! library that links against it, and Metal resolves it when a pipeline state
//! is created. Xenora uses one deterministic layout:
//!
//! ```text
//! <root>/xenora-shaders/v1/<32-lowercase-hex>.metallib
//! ```
//!
//! `<root>` is one of `@loader_path`, `@executable_path` or an absolute
//! directory ([`InstallRoot`]). The hex component is the content key
//! ([`ShaderLibraryKey`]) of the MSL source and the compile options, so the
//! file name, the install name and the dedup identity can never disagree.
//! `v1` is [`INSTALL_NAME_SCHEMA`]; a change to the key encoding or the path
//! layout must bump it so old serialized libraries are never loaded under a
//! new interpretation.
//!
//! The install name is a property of the *compiled* library: reusing a loaded
//! dynamic library under a different root would contradict the name embedded in
//! it, so the registry refuses a second plan for one key with a different
//! install name ([`RegistryError::InstallNameConflict`]).
//!
//! # Dedup key
//!
//! [`ShaderLibraryKey`] is a 128-bit FNV-1a digest of a canonical, tagged
//! encoding of the MSL source text and every compile-option field that can
//! change the generated code. It is a cache identity, not a security boundary:
//! a collision between two different sources would make them share one
//! install name, so callers must not treat it as authentication. Equal keys
//! mean equal inputs for every field captured by [`CompileOptionsKey`].
//!
//! The install name is intentionally *not* part of the key. It is derived from
//! the key, which keeps the mapping one-way and lets a serialized file be
//! validated against the key that names it.
//!
//! # What the GPU-side load/link would require
//!
//! The following is the Metal contract these plans describe, from Apple's
//! documentation and the `MTLCompileOptions` header comments. None of it is
//! implemented or exercised in this tree yet.
//!
//! 1. **Compile the dynamic library.** Create `MTLCompileOptions`, set
//!    `libraryType = MTLLibraryTypeDynamic` and a non-null `installName` (a
//!    dynamic compile fails without one), then call
//!    `-[MTLDevice newLibraryWithSource:options:error:]`. The result is an
//!    `MTLLibrary` of type dynamic.
//! 2. **Turn it into a dynamic library.** Call
//!    `-[MTLDevice newDynamicLibrary:error:]` with that library. The resulting
//!    `MTLDynamicLibrary` exposes its `installName`, a debugging `label` and
//!    its `device`.
//! 3. **Serialize it.** `-[MTLDynamicLibrary serializeToURL:error:]` writes a
//!    representation for the *current* device. A file that holds code for
//!    several devices (produced with offline tools) is narrowed to the current
//!    device on save. Xenora should persist through a temp file, `sync`, then
//!    rename, the same discipline `archive` uses for binary-archive shards.
//! 4. **Load it again.** `-[MTLDevice newDynamicLibraryWithURL:error:]` loads a
//!    serialized file. Verify the loaded library's `installName` against the
//!    expected name before use; the URL alone is not authority.
//! 5. **Link consumers.** Either compile the executable library with
//!    `MTLCompileOptions.libraries = @[dynamicLibrary]` (the install name is
//!    embedded into the result) or pass the libraries through
//!    `preloadedLibraries` when the pipeline state is created. At pipeline
//!    creation Metal loads unresolved install names from the file system, so
//!    the serialized file must exist at that path.
//! 6. **Lifecycle.** Dynamic libraries are retained by the pipelines that use
//!    them; a Xenora registry entry therefore tracks loaded libraries for the
//!    lifetime of the process, and eviction is only safe when no pipeline
//!    created from them is still alive.
//!
//! Apple's documentation:
//! <https://developer.apple.com/documentation/metal/mtldynamiclibrary>,
//! <https://developer.apple.com/documentation/metal/mtlcompileoptions>,
//! <https://developer.apple.com/documentation/metal/mtlcompileoptions/installname>
//! and
//! <https://developer.apple.com/documentation/metal/mtldynamiclibrary/serialize(to:)>.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use crate::archive::sanitize_device_slug;

/// Version of the install-name layout and of the key encoding that names it.
///
/// Bump when a change would make an existing serialized library be loaded
/// under a different interpretation. It appears literally in every install
/// name (`xenora-shaders/v1/...`).
pub const INSTALL_NAME_SCHEMA: u32 = 1;

/// Directory, below the install root, that holds generated shader libraries.
pub const INSTALL_NAME_DIR: &str = "xenora-shaders";

/// Maximum number of keys one [`DynamicLibraryRegistry`] tracks.
pub const MAX_REGISTRY_ENTRIES: usize = 4096;

/// Maximum number of function names one [`LibraryMetadata`] record lists.
pub const MAX_METADATA_FUNCTIONS: usize = 256;

/// Maximum byte length of one text metadata record.
pub const MAX_METADATA_BYTES: usize = 16 * 1024;

/// Maximum byte length of one function name.
pub const MAX_FUNCTION_NAME_BYTES: usize = 128;

/// Maximum byte length of one install name.
pub const MAX_INSTALL_NAME_BYTES: usize = 1024;

/// Upper bound on one serialized dynamic library, matching the binary-archive
/// shard bound. A local policy limit, not an Apple number.
pub const MAX_SERIALIZED_LIBRARY_BYTES: u64 = 64 * 1024 * 1024;

// ---- Content key --------------------------------------------------------

/// Domain separator so a key can never equal a digest of bare source bytes
/// computed by another subsystem.
const KEY_DOMAIN: &[u8] = b"xenora-metal-dynamic-library-key-v1\0";

/// 128-bit content identity of one MSL source plus its compile options.
///
/// Built by [`ShaderLibraryKey::of`]; rendered as 32 lowercase hex digits for
/// file names and install names.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShaderLibraryKey(u128);

impl ShaderLibraryKey {
    /// Key for `source` compiled with `options`.
    pub fn of(source: &str, options: &CompileOptionsKey) -> Self {
        let mut encoded = Vec::with_capacity(source.len() + 256);
        encoded.extend_from_slice(KEY_DOMAIN);
        field(&mut encoded, source.as_bytes());
        options.absorb(&mut encoded);
        Self(fnv1a_128(&encoded))
    }

    /// 32 lowercase hex digits.
    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }

    /// Parses exactly 32 lowercase hex digits. Uppercase, shorter and longer
    /// forms are rejected so one key has exactly one spelling.
    pub fn from_hex(text: &str) -> Option<Self> {
        let canonical = text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if text.len() != 32 || !canonical {
            return None;
        }
        u128::from_str_radix(text, 16).ok().map(Self)
    }
}

impl fmt::Debug for ShaderLibraryKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ShaderLibraryKey({})", self.to_hex())
    }
}

impl fmt::Display for ShaderLibraryKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

/// FNV-1a with the standard 128-bit parameters.
///
/// Non-cryptographic: it is a cache identity over trusted MSL, not a security
/// boundary. The constants are the published FNV-1a 128-bit offset basis and
/// prime.
fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    bytes.iter().fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u128::from(*byte)).wrapping_mul(PRIME)
    })
}

/// Length-prefixed field, so concatenation is unambiguous.
fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// NUL-terminated tag plus a fixed-width little-endian value.
fn scalar(out: &mut Vec<u8>, tag: &[u8], value: u64) {
    out.extend_from_slice(tag);
    out.push(0);
    out.extend_from_slice(&value.to_le_bytes());
}

// ---- Compile options ----------------------------------------------------

/// One Metal language version, as the `(major << 16) | minor` raw value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LanguageVersion(pub u32);

impl LanguageVersion {
    /// Metal 2.4.
    pub const VERSION_2_4: Self = Self((2 << 16) | 4);
    /// Metal 3.0.
    pub const VERSION_3_0: Self = Self((3 << 16) | 0);
    /// Metal 3.1.
    pub const VERSION_3_1: Self = Self((3 << 16) | 1);
    /// Metal 3.2.
    pub const VERSION_3_2: Self = Self((3 << 16) | 2);
    /// Metal 4.0.
    pub const VERSION_4_0: Self = Self((4 << 16) | 0);

    /// The raw `MTLLanguageVersion` value.
    pub fn raw(self) -> u32 {
        self.0
    }
}

/// Mirror of `MTLMathMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MathMode {
    /// `MTLMathModeSafe`.
    Safe,
    /// `MTLMathModeRelaxed`.
    Relaxed,
    /// `MTLMathModeFast`.
    Fast,
}

impl MathMode {
    fn raw(self) -> i64 {
        match self {
            Self::Safe => 0,
            Self::Relaxed => 1,
            Self::Fast => 2,
        }
    }
}

/// Mirror of `MTLMathFloatingPointFunctions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MathFloatingPointFunctions {
    /// `MTLMathFloatingPointFunctionsFast`.
    Fast,
    /// `MTLMathFloatingPointFunctionsPrecise`.
    Precise,
}

impl MathFloatingPointFunctions {
    fn raw(self) -> i64 {
        match self {
            Self::Fast => 0,
            Self::Precise => 1,
        }
    }
}

/// Mirror of `MTLLibraryType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LibraryType {
    /// `MTLLibraryTypeExecutable`, which may declare kernel/vertex/fragment
    /// functions.
    Executable,
    /// `MTLLibraryTypeDynamic`, the input to `MTLDynamicLibrary`.
    Dynamic,
}

impl LibraryType {
    fn raw(self) -> i64 {
        match self {
            Self::Executable => 0,
            Self::Dynamic => 1,
        }
    }
}

/// Mirror of `MTLLibraryOptimizationLevel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OptimizationLevel {
    /// `MTLLibraryOptimizationLevelDefault`.
    Default,
    /// `MTLLibraryOptimizationLevelSize`.
    Size,
}

impl OptimizationLevel {
    fn raw(self) -> i64 {
        match self {
            Self::Default => 0,
            Self::Size => 1,
        }
    }
}

/// Mirror of `MTLCompileSymbolVisibility`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompileSymbolVisibility {
    /// `MTLCompileSymbolVisibilityDefault`.
    Default,
    /// `MTLCompileSymbolVisibilityHidden`.
    Hidden,
}

impl CompileSymbolVisibility {
    fn raw(self) -> i64 {
        match self {
            Self::Default => 0,
            Self::Hidden => 1,
        }
    }
}

/// One preprocessor macro value: an `NSString` or an `NSNumber`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MacroValue {
    /// The macro's text, as an `NSString` value would be.
    Text(String),
    /// A signed integer value that fits an `NSNumber`'s `long long`.
    Integer(i64),
}

/// Every `MTLCompileOptions` field that can change generated code.
///
/// Built from the real options object at the call site: [`Self::new`] takes the
/// language version because it must be read back from `MTLCompileOptions`
/// rather than assumed, and every other field is public for the same reason.
///
/// `preprocessor_macros` is a sorted map, so insertion order cannot change the
/// key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileOptionsKey {
    /// `MTLCompileOptions.mathMode`.
    pub math_mode: MathMode,
    /// `MTLCompileOptions.mathFloatingPointFunctions`.
    pub math_floating_point_functions: MathFloatingPointFunctions,
    /// `MTLCompileOptions.languageVersion`.
    pub language_version: LanguageVersion,
    /// `MTLCompileOptions.libraryType`.
    pub library_type: LibraryType,
    /// `MTLCompileOptions.optimizationLevel`.
    pub optimization_level: OptimizationLevel,
    /// `MTLCompileOptions.compileSymbolVisibility`.
    pub compile_symbol_visibility: CompileSymbolVisibility,
    /// `MTLCompileOptions.preserveInvariance`.
    pub preserve_invariance: bool,
    /// The latched `MTL_SHADER_VALIDATION` mode.
    ///
    /// It is not a compile option, but a library serialized under one
    /// validation mode must not be served under the other, so it is part of
    /// the identity (the same rule `archive` applies to its cache ids).
    pub shader_validation: bool,
    /// `MTLCompileOptions.preprocessorMacros`, sorted by name.
    pub preprocessor_macros: BTreeMap<String, MacroValue>,
}

impl CompileOptionsKey {
    /// The baseline this repository compiles with: `MTLMathModeSafe` and
    /// `MTLMathFloatingPointFunctionsPrecise` (as `compile_options` sets),
    /// executable library type, default optimization and symbol visibility, no
    /// invariance preservation, no macros, and shader validation off.
    ///
    /// The language version has no assumed default; the caller passes the value
    /// read from the real options object.
    pub fn new(language_version: LanguageVersion) -> Self {
        Self {
            math_mode: MathMode::Safe,
            math_floating_point_functions: MathFloatingPointFunctions::Precise,
            language_version,
            library_type: LibraryType::Executable,
            optimization_level: OptimizationLevel::Default,
            compile_symbol_visibility: CompileSymbolVisibility::Default,
            preserve_invariance: false,
            shader_validation: false,
            preprocessor_macros: BTreeMap::new(),
        }
    }

    /// The same baseline, but compiling a dynamic library, which is the input
    /// to `MTLDynamicLibrary`.
    pub fn dynamic(language_version: LanguageVersion) -> Self {
        Self {
            library_type: LibraryType::Dynamic,
            ..Self::new(language_version)
        }
    }

    /// Adds one macro value.
    pub fn with_macro(mut self, name: impl Into<String>, value: MacroValue) -> Self {
        self.preprocessor_macros.insert(name.into(), value);
        self
    }

    fn absorb(&self, out: &mut Vec<u8>) {
        scalar(out, b"math-mode", self.math_mode.raw() as u64);
        scalar(
            out,
            b"math-fp-functions",
            self.math_floating_point_functions.raw() as u64,
        );
        scalar(
            out,
            b"language-version",
            u64::from(self.language_version.raw()),
        );
        scalar(out, b"library-type", self.library_type.raw() as u64);
        scalar(
            out,
            b"optimization-level",
            self.optimization_level.raw() as u64,
        );
        scalar(
            out,
            b"symbol-visibility",
            self.compile_symbol_visibility.raw() as u64,
        );
        scalar(
            out,
            b"preserve-invariance",
            u64::from(self.preserve_invariance),
        );
        scalar(out, b"shader-validation", u64::from(self.shader_validation));
        scalar(out, b"macro-count", self.preprocessor_macros.len() as u64);
        for (name, value) in &self.preprocessor_macros {
            field(out, name.as_bytes());
            match value {
                MacroValue::Text(text) => {
                    out.push(0);
                    field(out, text.as_bytes());
                }
                MacroValue::Integer(number) => {
                    out.push(1);
                    out.extend_from_slice(&number.to_le_bytes());
                }
            }
        }
    }
}

// ---- Install names ------------------------------------------------------

/// The root of an install name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallRoot {
    /// `@loader_path`: the directory of the `MTLLibrary` that embeds the
    /// reference.
    LoaderPath,
    /// `@executable_path`: the directory of the running executable.
    ExecutablePath,
    /// An absolute directory.
    Absolute(PathBuf),
}

impl InstallRoot {
    /// The install name for `key` under this root.
    ///
    /// A non-UTF-8 absolute directory is rendered lossily; install names are
    /// strings anyway, so callers that care must supply a UTF-8 path.
    pub fn install_name(&self, key: ShaderLibraryKey) -> String {
        let relative = relative_install_path(key);
        match self {
            Self::LoaderPath => format!("@loader_path/{relative}"),
            Self::ExecutablePath => format!("@executable_path/{relative}"),
            Self::Absolute(base) => base.join(relative).to_string_lossy().into_owned(),
        }
    }
}

impl Default for InstallRoot {
    fn default() -> Self {
        Self::LoaderPath
    }
}

/// `xenora-shaders/v1/<key>.metallib`, the part below any install root.
pub fn relative_install_path(key: ShaderLibraryKey) -> String {
    format!(
        "{INSTALL_NAME_DIR}/v{INSTALL_NAME_SCHEMA}/{}.metallib",
        key.to_hex()
    )
}

/// Whether `install_name` is a well-formed name for `key`: the exact relative
/// layout below `@loader_path`, `@executable_path` or an absolute directory.
pub fn install_name_matches_key(install_name: &str, key: ShaderLibraryKey) -> bool {
    if install_name.len() > MAX_INSTALL_NAME_BYTES
        || install_name.chars().any(|ch| ch.is_control() || ch == '\0')
    {
        return false;
    }
    let relative = relative_install_path(key);
    let Some(prefix) = install_name.strip_suffix(&relative) else {
        return false;
    };
    let Some(prefix) = prefix.strip_suffix('/') else {
        return false;
    };
    prefix == "@loader_path" || prefix == "@executable_path" || prefix.starts_with('/')
}

// ---- Registry -----------------------------------------------------------

/// Lifecycle of one key in a [`DynamicLibraryRegistry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryState {
    /// A compile is underway; identical requests join it.
    Compiling,
    /// The `MTLDynamicLibrary` is resident in memory.
    Loaded,
    /// A serialized file exists at this path but is not loaded yet.
    Serialized(PathBuf),
    /// The last compile or load failed; the next plan compiles again.
    Failed,
}

/// What a caller should do for one plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryDecision {
    /// Use the resident dynamic library.
    ReuseLoaded,
    /// Wait for the compile already in flight for this key.
    JoinInFlight,
    /// Load the serialized library at this path.
    LoadSerialized(PathBuf),
    /// Compile the library.
    Compile,
}

/// One planned request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryPlan {
    /// Content identity.
    pub key: ShaderLibraryKey,
    /// Install name embedded at compile time.
    pub install_name: String,
    /// What the caller should do.
    pub decision: RegistryDecision,
}

/// Why a plan could not be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// The registry already tracks [`MAX_REGISTRY_ENTRIES`] keys.
    Full {
        /// The registry's capacity.
        capacity: usize,
    },
    /// One key was planned under two different install names. The first name
    /// is already embedded in a compiled library, so it cannot be replaced.
    InstallNameConflict {
        /// The install name already recorded.
        existing: String,
        /// The install name this plan asked for.
        requested: String,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full { capacity } => {
                write!(
                    formatter,
                    "dynamic-library registry is full ({capacity} entries)"
                )
            }
            Self::InstallNameConflict {
                existing,
                requested,
            } => write!(
                formatter,
                "dynamic-library install-name conflict: {existing} is already embedded, {requested} was requested"
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

/// One tracked key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryEntry {
    /// Current lifecycle state.
    pub state: LibraryState,
    /// Install name this key was first planned with.
    pub install_name: String,
    /// Number of plans that resolved to this key.
    pub uses: u64,
}

/// Deduplicates dynamic-library work by content key.
///
/// The registry is a pure state machine: [`Self::plan`] returns a decision and
/// records an in-flight compile, and the caller reports the outcome with
/// [`Self::mark_loaded`], [`Self::mark_serialized`] or [`Self::mark_failed`].
/// Entries are kept in a `BTreeMap` so iteration and test output are
/// deterministic.
#[derive(Clone, Debug)]
pub struct DynamicLibraryRegistry {
    entries: BTreeMap<ShaderLibraryKey, RegistryEntry>,
    capacity: usize,
}

impl Default for DynamicLibraryRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DynamicLibraryRegistry {
    /// A registry bounded by [`MAX_REGISTRY_ENTRIES`].
    pub fn new() -> Self {
        Self::with_capacity(MAX_REGISTRY_ENTRIES)
    }

    /// A registry bounded by `capacity` keys.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            capacity,
        }
    }

    /// Number of tracked keys.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no key is tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry for `key`, if tracked.
    pub fn entry(&self, key: ShaderLibraryKey) -> Option<&RegistryEntry> {
        self.entries.get(&key)
    }

    /// Plans `source` compiled with `options` and installed under `root`.
    ///
    /// * An unknown key is recorded as [`LibraryState::Compiling`] and yields
    ///   [`RegistryDecision::Compile`].
    /// * A key already compiling yields [`RegistryDecision::JoinInFlight`].
    /// * A loaded key yields [`RegistryDecision::ReuseLoaded`].
    /// * A serialized key yields [`RegistryDecision::LoadSerialized`].
    /// * A failed key is reset to compiling and yields
    ///   [`RegistryDecision::Compile`].
    ///
    /// Planning the same key under a different root is an error because the
    /// first install name is already embedded in the compiled library.
    pub fn plan(
        &mut self,
        source: &str,
        options: &CompileOptionsKey,
        root: &InstallRoot,
    ) -> Result<LibraryPlan, RegistryError> {
        let key = ShaderLibraryKey::of(source, options);
        let install_name = root.install_name(key);
        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.install_name != install_name {
                return Err(RegistryError::InstallNameConflict {
                    existing: entry.install_name.clone(),
                    requested: install_name,
                });
            }
            entry.uses = entry.uses.saturating_add(1);
            let decision = match &entry.state {
                LibraryState::Loaded => RegistryDecision::ReuseLoaded,
                LibraryState::Compiling => RegistryDecision::JoinInFlight,
                LibraryState::Serialized(path) => RegistryDecision::LoadSerialized(path.clone()),
                LibraryState::Failed => {
                    entry.state = LibraryState::Compiling;
                    RegistryDecision::Compile
                }
            };
            return Ok(LibraryPlan {
                key,
                install_name: entry.install_name.clone(),
                decision,
            });
        }
        if self.entries.len() >= self.capacity {
            return Err(RegistryError::Full {
                capacity: self.capacity,
            });
        }
        self.entries.insert(
            key,
            RegistryEntry {
                state: LibraryState::Compiling,
                install_name: install_name.clone(),
                uses: 1,
            },
        );
        Ok(LibraryPlan {
            key,
            install_name,
            decision: RegistryDecision::Compile,
        })
    }

    /// Records that the compile or load for `key` produced a resident library.
    /// Returns false when the key is not tracked.
    pub fn mark_loaded(&mut self, key: ShaderLibraryKey) -> bool {
        match self.entries.get_mut(&key) {
            Some(entry) => {
                entry.state = LibraryState::Loaded;
                true
            }
            None => false,
        }
    }

    /// Records that `key`'s library was serialized to `path` and is not loaded.
    /// A loaded entry keeps its loaded state. Returns false when the key is not
    /// tracked or already loaded.
    pub fn mark_serialized(&mut self, key: ShaderLibraryKey, path: PathBuf) -> bool {
        match self.entries.get_mut(&key) {
            Some(entry) if entry.state != LibraryState::Loaded => {
                entry.state = LibraryState::Serialized(path);
                true
            }
            _ => false,
        }
    }

    /// Records that the last compile or load for `key` failed, so the next plan
    /// compiles again. A loaded entry is unaffected. Returns false when the key
    /// is not tracked or already loaded.
    pub fn mark_failed(&mut self, key: ShaderLibraryKey) -> bool {
        match self.entries.get_mut(&key) {
            Some(entry) if entry.state != LibraryState::Loaded => {
                entry.state = LibraryState::Failed;
                true
            }
            _ => false,
        }
    }

    /// Drops `key` entirely, for example after eviction. Returns whether it was
    /// tracked.
    pub fn forget(&mut self, key: ShaderLibraryKey) -> bool {
        self.entries.remove(&key).is_some()
    }
}

// ---- Serialization metadata --------------------------------------------

/// Header line of a [`LibraryMetadata`] record.
const METADATA_HEADER: &str = "xenora-dynamic-library-metadata";

/// Metadata about one serialized dynamic library.
///
/// This describes the serialized file; it is not the file. The text form is
/// line-oriented and strict so a truncated or edited record is rejected rather
/// than half-trusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryMetadata {
    /// Content identity; the install name must agree with it.
    pub key: ShaderLibraryKey,
    /// Install name embedded in the library.
    pub install_name: String,
    /// Sanitized device name the file was serialized on.
    pub device_slug: String,
    /// Size of the serialized file in bytes.
    pub serialized_bytes: u64,
    /// Function names the library provides, sorted and unique.
    pub functions: Vec<String>,
}

impl LibraryMetadata {
    /// Builds a record for `key`, validating the byte count and function names
    /// and canonicalizing the device name and function list.
    pub fn new(
        key: ShaderLibraryKey,
        root: &InstallRoot,
        device_name: &str,
        serialized_bytes: u64,
        functions: impl IntoIterator<Item = String>,
    ) -> Result<Self, MetadataError> {
        if serialized_bytes == 0 || serialized_bytes > MAX_SERIALIZED_LIBRARY_BYTES {
            return Err(MetadataError::InvalidByteCount {
                line: 0,
                value: serialized_bytes,
            });
        }
        let mut functions: Vec<String> = functions.into_iter().collect();
        functions.sort();
        functions.dedup();
        if functions.len() > MAX_METADATA_FUNCTIONS {
            return Err(MetadataError::TooManyFunctions {
                count: functions.len(),
                limit: MAX_METADATA_FUNCTIONS,
            });
        }
        if let Some(name) = functions.iter().find(|name| !is_valid_function_name(name)) {
            return Err(MetadataError::InvalidFunction {
                line: 0,
                name: name.clone(),
            });
        }
        Ok(Self {
            key,
            install_name: root.install_name(key),
            device_slug: sanitize_device_slug(device_name),
            serialized_bytes,
            functions,
        })
    }

    /// Deterministic text form, one field per line.
    pub fn to_text(&self) -> String {
        use std::fmt::Write as _;
        let mut text = String::new();
        let _ = writeln!(text, "{METADATA_HEADER} v{INSTALL_NAME_SCHEMA}");
        let _ = writeln!(text, "key {}", self.key.to_hex());
        let _ = writeln!(text, "install-name {}", self.install_name);
        let _ = writeln!(text, "device {}", self.device_slug);
        let _ = writeln!(text, "bytes {}", self.serialized_bytes);
        for function in &self.functions {
            let _ = writeln!(text, "function {function}");
        }
        text
    }

    /// Parses [`Self::to_text`] output strictly.
    pub fn parse(text: &str) -> Result<Self, MetadataError> {
        if text.len() > MAX_METADATA_BYTES {
            return Err(MetadataError::TooLarge {
                bytes: text.len(),
                limit: MAX_METADATA_BYTES,
            });
        }
        let mut lines = text.lines().enumerate();
        let Some((_, header)) = lines.next() else {
            return Err(MetadataError::MissingHeader);
        };
        let expected_header = format!("{METADATA_HEADER} v{INSTALL_NAME_SCHEMA}");
        if header != expected_header {
            return Err(MetadataError::UnsupportedHeader(header.to_string()));
        }

        let mut key = None;
        let mut install_name = None;
        let mut device_slug = None;
        let mut serialized_bytes = None;
        let mut functions = Vec::new();

        for (index, line) in lines {
            let line_number = index + 1;
            if line.is_empty() {
                return Err(MetadataError::MalformedLine { line: line_number });
            }
            let Some((name, value)) = line.split_once(' ') else {
                return Err(MetadataError::MalformedLine { line: line_number });
            };
            match name {
                "key" => {
                    let parsed = ShaderLibraryKey::from_hex(value)
                        .ok_or(MetadataError::InvalidKey { line: line_number })?;
                    set_once(&mut key, parsed, line_number, "key")?;
                }
                "install-name" => {
                    set_once(
                        &mut install_name,
                        value.to_string(),
                        line_number,
                        "install-name",
                    )?;
                }
                "device" => {
                    if sanitize_device_slug(value) != value {
                        return Err(MetadataError::InvalidDeviceSlug { line: line_number });
                    }
                    set_once(&mut device_slug, value.to_string(), line_number, "device")?;
                }
                "bytes" => {
                    let parsed = value
                        .parse::<u64>()
                        .ok()
                        .filter(|bytes| *bytes > 0 && *bytes <= MAX_SERIALIZED_LIBRARY_BYTES)
                        .ok_or(MetadataError::InvalidByteCount {
                            line: line_number,
                            value: 0,
                        })?;
                    set_once(&mut serialized_bytes, parsed, line_number, "bytes")?;
                }
                "function" => {
                    if !is_valid_function_name(value) {
                        return Err(MetadataError::InvalidFunction {
                            line: line_number,
                            name: value.to_string(),
                        });
                    }
                    if functions.len() >= MAX_METADATA_FUNCTIONS {
                        return Err(MetadataError::TooManyFunctions {
                            count: functions.len() + 1,
                            limit: MAX_METADATA_FUNCTIONS,
                        });
                    }
                    functions.push(value.to_string());
                }
                other => {
                    return Err(MetadataError::UnknownField {
                        line: line_number,
                        field: other.to_string(),
                    });
                }
            }
        }

        let key = key.ok_or(MetadataError::MissingField { field: "key" })?;
        let install_name = install_name.ok_or(MetadataError::MissingField {
            field: "install-name",
        })?;
        let device_slug = device_slug.ok_or(MetadataError::MissingField { field: "device" })?;
        let serialized_bytes =
            serialized_bytes.ok_or(MetadataError::MissingField { field: "bytes" })?;
        if !install_name_matches_key(&install_name, key) {
            return Err(MetadataError::InstallNameMismatch { key });
        }
        functions.sort();
        functions.dedup();
        Ok(Self {
            key,
            install_name,
            device_slug,
            serialized_bytes,
            functions,
        })
    }
}

fn set_once<T>(
    slot: &mut Option<T>,
    value: T,
    line: usize,
    field: &'static str,
) -> Result<(), MetadataError> {
    if slot.is_some() {
        return Err(MetadataError::DuplicateField {
            line,
            field: field.to_string(),
        });
    }
    *slot = Some(value);
    Ok(())
}

fn is_valid_function_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FUNCTION_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Why a metadata record was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataError {
    /// The record exceeds [`MAX_METADATA_BYTES`].
    TooLarge {
        /// Observed length.
        bytes: usize,
        /// The limit.
        limit: usize,
    },
    /// The record is empty.
    MissingHeader,
    /// The first line is not the expected header and schema version.
    UnsupportedHeader(String),
    /// A line is empty or has no space-separated value.
    MalformedLine {
        /// 1-based line number.
        line: usize,
    },
    /// A field name is not part of the format.
    UnknownField {
        /// 1-based line number.
        line: usize,
        /// The field name.
        field: String,
    },
    /// A singleton field appeared twice.
    DuplicateField {
        /// 1-based line number.
        line: usize,
        /// The field name.
        field: String,
    },
    /// A required field is absent.
    MissingField {
        /// The field name.
        field: &'static str,
    },
    /// The key is not 32 lowercase hex digits.
    InvalidKey {
        /// 1-based line number.
        line: usize,
    },
    /// The install name does not follow the convention for the key.
    InstallNameMismatch {
        /// The key the name must match.
        key: ShaderLibraryKey,
    },
    /// The device name is not already a canonical slug.
    InvalidDeviceSlug {
        /// 1-based line number.
        line: usize,
    },
    /// The byte count is zero, unparseable or above the bound.
    InvalidByteCount {
        /// 1-based line number, or 0 when no line is involved.
        line: usize,
        /// The rejected value, or 0 when it did not parse.
        value: u64,
    },
    /// A function name is empty, too long or has unsupported characters.
    InvalidFunction {
        /// 1-based line number, or 0 when no line is involved.
        line: usize,
        /// The rejected name.
        name: String,
    },
    /// More than [`MAX_METADATA_FUNCTIONS`] function names.
    TooManyFunctions {
        /// Observed count.
        count: usize,
        /// The limit.
        limit: usize,
    },
}

impl fmt::Display for MetadataError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes, limit } => {
                write!(formatter, "metadata record is {bytes} bytes, limit {limit}")
            }
            Self::MissingHeader => formatter.write_str("metadata record is empty"),
            Self::UnsupportedHeader(header) => {
                write!(formatter, "unsupported metadata header: {header}")
            }
            Self::MalformedLine { line } => write!(formatter, "line {line}: malformed"),
            Self::UnknownField { line, field } => {
                write!(formatter, "line {line}: unknown field {field}")
            }
            Self::DuplicateField { line, field } => {
                write!(formatter, "line {line}: duplicate field {field}")
            }
            Self::MissingField { field } => write!(formatter, "missing field {field}"),
            Self::InvalidKey { line } => write!(formatter, "line {line}: invalid key"),
            Self::InstallNameMismatch { key } => {
                write!(formatter, "install name does not match key {key}")
            }
            Self::InvalidDeviceSlug { line } => {
                write!(formatter, "line {line}: device slug is not canonical")
            }
            Self::InvalidByteCount { line, value } => {
                write!(formatter, "line {line}: invalid byte count {value}")
            }
            Self::InvalidFunction { line, name } => {
                write!(formatter, "line {line}: invalid function name {name}")
            }
            Self::TooManyFunctions { count, limit } => {
                write!(formatter, "too many functions: {count}, limit {limit}")
            }
        }
    }
}

impl std::error::Error for MetadataError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> CompileOptionsKey {
        CompileOptionsKey::dynamic(LanguageVersion::VERSION_3_1)
    }

    fn key(source: &str) -> ShaderLibraryKey {
        ShaderLibraryKey::of(source, &options())
    }

    #[test]
    fn same_source_and_options_give_the_same_key() {
        assert_eq!(key("kernel void k() {}"), key("kernel void k() {}"));
    }

    #[test]
    fn source_change_changes_the_key() {
        assert_ne!(key("kernel void k() {}"), key("kernel void k() { }"));
    }

    #[test]
    fn every_option_field_changes_the_key() {
        let base = options();
        let base_key = ShaderLibraryKey::of("kernel void k() {}", &base);
        let variants = [
            CompileOptionsKey {
                math_mode: MathMode::Fast,
                ..base.clone()
            },
            CompileOptionsKey {
                math_floating_point_functions: MathFloatingPointFunctions::Fast,
                ..base.clone()
            },
            CompileOptionsKey {
                language_version: LanguageVersion::VERSION_4_0,
                ..base.clone()
            },
            CompileOptionsKey {
                library_type: LibraryType::Executable,
                ..base.clone()
            },
            CompileOptionsKey {
                optimization_level: OptimizationLevel::Size,
                ..base.clone()
            },
            CompileOptionsKey {
                compile_symbol_visibility: CompileSymbolVisibility::Hidden,
                ..base.clone()
            },
            CompileOptionsKey {
                preserve_invariance: true,
                ..base.clone()
            },
            CompileOptionsKey {
                shader_validation: true,
                ..base.clone()
            },
        ];
        for variant in variants {
            assert_ne!(
                base_key,
                ShaderLibraryKey::of("kernel void k() {}", &variant),
                "an option field did not change the key: {variant:?}"
            );
        }
    }

    #[test]
    fn macro_order_is_irrelevant_but_values_are_not() {
        let a = options()
            .with_macro("A", MacroValue::Integer(1))
            .with_macro("B", MacroValue::Text("two".into()));
        let b = options()
            .with_macro("B", MacroValue::Text("two".into()))
            .with_macro("A", MacroValue::Integer(1));
        assert_eq!(ShaderLibraryKey::of("x", &a), ShaderLibraryKey::of("x", &b));
        let c = options()
            .with_macro("A", MacroValue::Integer(2))
            .with_macro("B", MacroValue::Text("two".into()));
        assert_ne!(ShaderLibraryKey::of("x", &a), ShaderLibraryKey::of("x", &c));
        let d = options()
            .with_macro("A", MacroValue::Text("1".into()))
            .with_macro("B", MacroValue::Text("two".into()));
        assert_ne!(ShaderLibraryKey::of("x", &a), ShaderLibraryKey::of("x", &d));
    }

    #[test]
    fn key_hex_is_canonical_and_round_trips() {
        let key = key("kernel void k() {}");
        let hex = key.to_hex();
        assert_eq!(hex.len(), 32);
        assert!(
            hex.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_eq!(ShaderLibraryKey::from_hex(&hex), Some(key));
        assert_eq!(ShaderLibraryKey::from_hex(&hex.to_uppercase()), None);
        assert_eq!(ShaderLibraryKey::from_hex(&hex[1..]), None);
    }

    #[test]
    fn key_encoding_is_pinned() {
        // A change here invalidates every serialized library on disk, so the
        // exact value is pinned deliberately.
        assert_eq!(
            key("kernel void k() {}").to_hex(),
            "fb0bde890ffd892e74425d582220d938"
        );
    }

    #[test]
    fn install_names_follow_one_layout() {
        let key = key("kernel void k() {}");
        let relative = relative_install_path(key);
        assert!(relative.starts_with("xenora-shaders/v1/"));
        assert!(relative.ends_with(".metallib"));
        assert_eq!(
            InstallRoot::LoaderPath.install_name(key),
            format!("@loader_path/{relative}")
        );
        assert_eq!(
            InstallRoot::ExecutablePath.install_name(key),
            format!("@executable_path/{relative}")
        );
        assert_eq!(
            InstallRoot::Absolute(PathBuf::from("/tmp/xenora")).install_name(key),
            format!("/tmp/xenora/{relative}")
        );
        for root in [
            InstallRoot::LoaderPath,
            InstallRoot::ExecutablePath,
            InstallRoot::Absolute(PathBuf::from("/tmp/xenora")),
        ] {
            assert!(install_name_matches_key(&root.install_name(key), key));
        }
        assert!(!install_name_matches_key(
            "@loader_path/xenora-shaders/v1/00000000000000000000000000000000.metallib",
            key
        ));
        assert!(!install_name_matches_key(
            "@bogus_path/xenora-shaders/v1/c6864c1b4a3b53d7b06de9d5e0ba9e3f.metallib",
            key
        ));
    }

    #[test]
    fn registry_compiles_once_then_reuses() {
        let mut registry = DynamicLibraryRegistry::new();
        let root = InstallRoot::LoaderPath;
        let first = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        assert_eq!(first.decision, RegistryDecision::Compile);
        // A second identical request joins the in-flight compile.
        let second = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        assert_eq!(second.key, first.key);
        assert_eq!(second.decision, RegistryDecision::JoinInFlight);
        assert!(registry.mark_loaded(first.key));
        let third = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        assert_eq!(third.decision, RegistryDecision::ReuseLoaded);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.entry(first.key).unwrap().uses, 3);
    }

    #[test]
    fn registry_loads_a_serialized_library() {
        let mut registry = DynamicLibraryRegistry::new();
        let root = InstallRoot::LoaderPath;
        let plan = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        let path = PathBuf::from("/tmp/xenora/xenora-shaders/v1/lib.metallib");
        assert!(registry.mark_serialized(plan.key, path.clone()));
        let next = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        assert_eq!(next.decision, RegistryDecision::LoadSerialized(path));
    }

    #[test]
    fn registry_failure_recompiles() {
        let mut registry = DynamicLibraryRegistry::new();
        let root = InstallRoot::LoaderPath;
        let plan = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        assert!(registry.mark_failed(plan.key));
        let next = registry
            .plan("kernel void k() {}", &options(), &root)
            .unwrap();
        assert_eq!(next.decision, RegistryDecision::Compile);
        assert_eq!(
            registry.entry(plan.key).unwrap().state,
            LibraryState::Compiling
        );
    }

    #[test]
    fn registry_refuses_a_second_install_name() {
        let mut registry = DynamicLibraryRegistry::new();
        let plan = registry
            .plan("kernel void k() {}", &options(), &InstallRoot::LoaderPath)
            .unwrap();
        let error = registry
            .plan(
                "kernel void k() {}",
                &options(),
                &InstallRoot::ExecutablePath,
            )
            .unwrap_err();
        match error {
            RegistryError::InstallNameConflict {
                existing,
                requested,
            } => {
                assert_eq!(existing, plan.install_name);
                assert!(requested.starts_with("@executable_path/"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn registry_is_bounded() {
        let mut registry = DynamicLibraryRegistry::with_capacity(1);
        registry
            .plan("kernel void a() {}", &options(), &InstallRoot::LoaderPath)
            .unwrap();
        let error = registry
            .plan("kernel void b() {}", &options(), &InstallRoot::LoaderPath)
            .unwrap_err();
        assert_eq!(error, RegistryError::Full { capacity: 1 });
    }

    #[test]
    fn registry_forgets_a_key() {
        let mut registry = DynamicLibraryRegistry::new();
        let plan = registry
            .plan("kernel void k() {}", &options(), &InstallRoot::LoaderPath)
            .unwrap();
        assert!(registry.forget(plan.key));
        assert!(registry.is_empty());
        assert!(!registry.forget(plan.key));
    }

    #[test]
    fn metadata_round_trips() {
        let key = key("kernel void k() {}");
        let metadata = LibraryMetadata::new(
            key,
            &InstallRoot::LoaderPath,
            "Apple M5",
            2048,
            [
                "xenora_present_vertex".to_string(),
                "xenora_present_fragment".to_string(),
                "xenora_present_vertex".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(metadata.device_slug, "apple-m5");
        assert_eq!(metadata.functions.len(), 2);
        let text = metadata.to_text();
        assert_eq!(LibraryMetadata::parse(&text).unwrap(), metadata);
    }

    #[test]
    fn metadata_rejects_bad_records() {
        let key = key("kernel void k() {}");
        let metadata = LibraryMetadata::new(
            key,
            &InstallRoot::LoaderPath,
            "Apple M5",
            2048,
            ["kernel_main".to_string()],
        )
        .unwrap();
        let good = metadata.to_text();

        assert_eq!(
            LibraryMetadata::parse("").unwrap_err(),
            MetadataError::MissingHeader
        );
        assert!(matches!(
            LibraryMetadata::parse("xenora-dynamic-library-metadata v2\n").unwrap_err(),
            MetadataError::UnsupportedHeader(_)
        ));
        assert!(matches!(
            LibraryMetadata::parse(&good.replace("bytes 2048", "bytes 0")).unwrap_err(),
            MetadataError::InvalidByteCount { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&good.replace("device apple-m5", "device Apple M5"))
                .unwrap_err(),
            MetadataError::InvalidDeviceSlug { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&good.replace("function kernel_main", "function bad-name"))
                .unwrap_err(),
            MetadataError::InvalidFunction { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&format!("{good}extra 1\n")).unwrap_err(),
            MetadataError::UnknownField { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&format!("{good}key {}\n", key.to_hex())).unwrap_err(),
            MetadataError::DuplicateField { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&good.replace(
                &format!("key {}", key.to_hex()),
                "key 00000000000000000000000000000000"
            ))
            .unwrap_err(),
            MetadataError::InstallNameMismatch { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&good.replace("install-name ", "install-name x")).unwrap_err(),
            MetadataError::InstallNameMismatch { .. }
        ));
        assert!(matches!(
            LibraryMetadata::parse(&good.replace("key ", "key g")).unwrap_err(),
            MetadataError::InvalidKey { .. }
        ));
    }

    #[test]
    fn metadata_rejects_oversized_and_missing_fields() {
        let key = key("kernel void k() {}");
        let metadata =
            LibraryMetadata::new(key, &InstallRoot::LoaderPath, "Apple M5", 1, []).unwrap();
        let good = metadata.to_text();
        assert!(matches!(
            LibraryMetadata::parse(&good.replace("device apple-m5\n", "")).unwrap_err(),
            MetadataError::MissingField { field: "device" }
        ));
        let huge = format!("{good}{}", "x".repeat(MAX_METADATA_BYTES));
        assert!(matches!(
            LibraryMetadata::parse(&huge).unwrap_err(),
            MetadataError::TooLarge { .. }
        ));
    }
}
