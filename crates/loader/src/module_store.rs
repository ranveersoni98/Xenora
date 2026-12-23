// SPDX-License-Identifier: GPL-3.0-or-later

//! Closed-world provisioning and non-executing runtime load preparation.
//!
//! The store holds authorized module images under bounded logical names. It is
//! populated by the host before execution; a prepared load can only name one
//! of those images and never turns a guest string into a host path. Registering
//! an ordinary module whose canonical name is already a service-registry key
//! is refused. An identity-checked runtime image may claim that name for an
//! explicit dynamic load; the image then owns its exports within that load.
//!
//! `prepare_runtime_load` collects a root's transitive package dependencies,
//! checks their identities against the active registry, lays them out in a
//! caller-supplied arena and composes the transactional mapping, relocation,
//! exception, IAT and TLS seams. Package exports resolve before service
//! registry keys. Every import is inspected before a guest byte is written. Any
//! later failure restores the caller's whole `GuestMemory` snapshot. The
//! preparation records TLS callbacks for the later lifecycle layer.
//! Package exports resolve before host services, exactly as in package
//! startup: a service may only satisfy a slot the graph could not resolve
//! inside the package (see `package::may_fall_back_to_service`).
//!
//! One bounded exception to the closed world: when the host records the
//! directory beside the main executable ([`ProvisionedModuleStore::set_beside_exe_dir`]),
//! a runtime `LoadLibrary` for a name absent from the store may admit that
//! flat file name from that directory alone (see
//! [`ProvisionedModuleStore::admit_beside_exe`]). The admission reads through
//! the same bounded snapshot, graph and budget checks as a provisioned
//! `--module` image, never escapes the recorded directory, and never admits
//! a name the caller reports as host-provided. Admission happens on the
//! caller's cloned store for that one load; the shared provisioned store is
//! unchanged.
//!
//! Admission also detects a real guest `Bink2Scarlett.dll` (the
//! package-preferred module above) exporting `BinkOpen` or
//! `BinkOpenWithOptions`: the first such admission per store emits one
//! `[bink-real]` log line and raises
//! [`ProvisionedModuleStore::bink_real_admissions`], so a run log proves the
//! real DLL path was taken even though the fixture-only `bink_open_calls`
//! milestone counter never observes guest `BinkOpen` calls. Detection is
//! observational only and never changes an admission outcome. Admission
//! also registers each `BinkOpen`/`BinkOpenWithOptions` entry RIP in the
//! DBT watch-RIP set (at the image's preferred base; the live load paths
//! re-register at the actual mapped base), so real guest entries into
//! those exports are counted by the same `[watch-rip]` log merged with
//! `XENORA_WATCH_RIPS`. The wider watched set ([`BINK_WATCH_EXPORTS`]
//! plus the DLL entry point, RVAs derived from the admitted image itself
//! by [`bink_watch_rvas`]) is registered in the DBT set only, at the same
//! bases, so per-frame entries into `BinkDoFrame` and friends log
//! `[watch-rip]` first hits without counting as opens. The open RIPs are
//! mirrored in this module's own
//! real-path registry ([`bink_real_open_hits`]): the DBT per-RIP counters
//! are private to `dbt.rs` (only the test-only registered seam is
//! exposed), so the DBT watch loop calls [`note_bink_real_open_hit`] on a
//! hit and the one-shot `[bink-open]` (fixture) and `[bink-binding]`
//! lines report a real-path `BinkOpen` hit count beside the fixture
//! counter. The interpreter engine does not consult the watch-RIP
//! registry, so hits under it are uncounted by either mechanism. The
//! first binding outcome per store family — real image admitted, or a
//! beside-executable probe for the Bink name finding no real image so
//! the fallback fixture is the only provider — emits one grep-able
//! `[bink-binding]` line (winner=real-image / winner=fixture).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::export_table::{ExportTable, ExportTableError, ExportTarget};
use crate::import_table::ImportTableError;
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use crate::module_binding::{BindingOutcome, ModuleBindingError, ModuleBindingPlan};
use crate::module_exceptions::{
    ModuleExceptionError, ModuleExceptionReport, register_module_exception_directories,
};
use crate::module_graph::{
    FileNameError, ModuleGraph, ModuleGraphError, PackageModule, normalize_module_reference,
    validate_file_name,
};
use crate::module_iat::{ModuleIatError, ModuleIatReport, bind_module_iat};
use crate::module_layout::{
    AddressInterval, ImageLayoutFailure, ModuleImageDescriptor, ModuleLayoutArena,
    ModuleLayoutError, ModuleLayoutPlan,
};
use crate::module_memory::{
    ExplicitModuleImage, ModuleMemoryError, ModuleRelocationError, ModuleReservation,
    map_module_batch_without_snapshot, relocate_module_batch_without_snapshot,
};
use crate::module_tls::{ModuleTlsError, ModuleTlsReport, prepare_module_tls};
use crate::package::{
    ImportDisposition, StartupDiagnostics, classify_unresolved, may_fall_back_to_service,
    module_diagnostics, resolve_service,
};
use crate::pe::{ParsedPe, PeError};
use crate::reloc::RelocationReport;

/// Most modules accepted by one provisioned store. This reuses the package
/// graph's Xenora policy bound.
pub const MAX_PROVISIONED_MODULES: usize = crate::module_graph::MAX_PACKAGE_MODULES;
/// Aggregate bytes held by one store. This is a Xenora policy bound and is
/// checked before a new snapshot is inserted.
pub const MAX_PROVISIONED_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Canonical names Xenora registers only as fallback host fixtures for a
/// title-provided DLL of the same name. A real image carrying such a name
/// beside the executable is package-preferred: it wins over the fixture
/// (package-first binding, as in package startup), while the fixture serves
/// runs where no such image is present. Membership is by canonical
/// (ASCII-lowercase) name only; every other service-registry name remains
/// host-owned and is never admitted over the fixture.
pub(crate) const PACKAGE_PREFERRED_MODULES: &[&str] = &["bink2scarlett.dll"];

/// Whether `canonical_name` names a package-preferred fallback-fixture
/// module (see [`PACKAGE_PREFERRED_MODULES`]).
pub(crate) fn is_package_preferred_module(canonical_name: &str) -> bool {
    PACKAGE_PREFERRED_MODULES
        .iter()
        .any(|name| name.eq_ignore_ascii_case(canonical_name))
}

/// Canonical name of the real, title-provided Bink video DLL. Mocking it is
/// not the point: when this image is admitted as a guest module its movie
/// path runs guest code, so the fixture-only `bink_open_calls` milestone
/// counter (see `ServicesState`) never observes it. Admission therefore
/// records this image separately — see
/// [`ProvisionedModuleStore::bink_real_admissions`].
pub(crate) const BINK_REAL_MODULE: &str = "bink2scarlett.dll";

/// Export names whose presence marks an admitted `Bink2Scarlett.dll` image
/// as the real movie-opening surface rather than some other DLL that
/// happens to carry the same file name.
const BINK_OPEN_EXPORTS: [&str; 2] = ["BinkOpen", "BinkOpenWithOptions"];

/// One scan of the already-parsed export table collecting both
/// admission outputs: the `BinkOpen`/`BinkOpenWithOptions` names present
/// (in [`BINK_OPEN_EXPORTS`] order, without duplicates; export names are
/// case-sensitive in PE, so the match is exact, and a name counts on any
/// entry whatever its target) and the deduplicated RVAs of those entries
/// in entry order. Plain `ExportRva` targets only contribute an RVA: a
/// forwarder or empty slot has no guest entry point in this image whose
/// entries could be counted. Deriving both from a single pass keeps
/// admission to one scan of the table the graph already parsed.
pub(crate) fn bink_open_scan(exports: Option<&ExportTable>) -> (Vec<&'static str>, Vec<u32>) {
    let Some(exports) = exports else {
        return (Vec::new(), Vec::new());
    };
    let mut present = [false; BINK_OPEN_EXPORTS.len()];
    let mut rvas = Vec::new();
    for entry in &exports.entries {
        let mut is_open = false;
        for name in &entry.names {
            for (slot, wanted) in BINK_OPEN_EXPORTS.iter().enumerate() {
                if name == wanted {
                    present[slot] = true;
                    is_open = true;
                }
            }
        }
        if is_open
            && let ExportTarget::ExportRva(rva) = entry.target
            && !rvas.contains(&rva)
        {
            rvas.push(rva);
        }
    }
    let names = BINK_OPEN_EXPORTS
        .iter()
        .copied()
        .zip(present)
        .filter_map(|(name, seen)| seen.then_some(name))
        .collect();
    (names, rvas)
}

/// Export names whose entry RIPs are watch-registered in the DBT watch-RIP
/// set (see [`bink_watch_rvas`]) when a real `Bink2Scarlett.dll` is placed
/// at its actual mapped base: the movie-open pair plus the per-frame and
/// frame-buffer surface the guest calls every frame, so a run log shows
/// real guest entries into each of them (`[watch-rip]` first-hit lines),
/// not only into the opens. The set beyond the original seven is every
/// other export the title's main image imports from `Bink2Scarlett.dll`
/// (23 imports in its import table, verified offline against the admitted
/// executable: `BinkStartAsyncThread`, `BinkSetOSFileCallbacks`,
/// `BinkNextFrame`/`BinkWait`/`BinkShouldSkip`, the stop pair, and the
/// setup/teardown calls), so the whole movie sequence is traced by first
/// hits rather than only its opens and frame submits. `BinkDoFrameAsync`
/// (without `Multi`) is in the fallback fixture's inventory but is not
/// imported by the main image, so it is deliberately not watched here.
const BINK_WATCH_EXPORTS: [&str; 24] = [
    "BinkOpen",
    "BinkOpenWithOptions",
    "BinkDoFrame",
    "BinkDoFrameAsyncMulti",
    "BinkDoFrameAsyncWait",
    "BinkRegisterFrameBuffers",
    "BinkGetFrameBuffersInfo",
    "BinkClose",
    "BinkFreeGlobals",
    "BinkGetKeyFrame",
    "BinkGetPlatformInfo",
    "BinkGoto",
    "BinkNextFrame",
    "BinkPause",
    "BinkRequestStopAsyncThreadsMulti",
    "BinkSetMemory",
    "BinkSetOSFileCallbacks",
    "BinkSetSoundSystem",
    "BinkSetVolume",
    "BinkSetWillLoop",
    "BinkShouldSkip",
    "BinkStartAsyncThread",
    "BinkWait",
    "BinkWaitStopAsyncThreadsMulti",
];

/// Deduplicated entry RVAs to watch for an admitted real Bink image: the
/// plain `ExportRva` targets of every [`BINK_WATCH_EXPORTS`] entry in the
/// image's own export table (in table order), plus the DLL entry-point
/// RVA when nonzero. Derived from the placed image at load time, never
/// hardcoded: a different DLL build watches its own entries, and the
/// audit-recorded RVAs for the title's DLL (BinkOpen 0x4470,
/// BinkDoFrame 0x2ed0, entry 0x2ac1c, ...) are not recorded anywhere in
/// this repo as verified DLL facts, so the table and PE header of the
/// admitted bytes are the only source trusted here (the unit test below
/// uses those numbers merely as synthetic table values). Forwarders
/// contribute nothing.
pub(crate) fn bink_watch_rvas(exports: Option<&ExportTable>, entry_point_rva: u32) -> Vec<u32> {
    let mut rvas = Vec::new();
    if let Some(exports) = exports {
        for entry in &exports.entries {
            let watched = entry
                .names
                .iter()
                .any(|name| BINK_WATCH_EXPORTS.contains(&name.as_str()));
            if watched
                && let ExportTarget::ExportRva(rva) = entry.target
                && !rvas.contains(&rva)
            {
                rvas.push(rva);
            }
        }
    }
    if entry_point_rva != 0 && !rvas.contains(&entry_point_rva) {
        rvas.push(entry_point_rva);
    }
    rvas
}

/// RIPs of admitted real `BinkOpen`/`BinkOpenWithOptions` entries,
/// mirrored from [`register_bink_open_watch_rips`] so real-path hits can
/// be counted in this module (see [`note_bink_real_open_hit`]). Process
/// lifetime, like the DBT watch registry it mirrors: a watch set only
/// grows within a process.
static BINK_REAL_OPEN_WATCH_RIPS: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
/// Guest entries into the RIPs in [`BINK_REAL_OPEN_WATCH_RIPS`], reported
/// via [`note_bink_real_open_hit`]. Distinct from the DBT `[watch-rip]`
/// per-RIP counters (private to `dbt.rs`, hence not readable here) and
/// from the fixture-only `bink_open_calls` in `ServicesState`: this is
/// the real-image counterpart the scheduler milestone line can print
/// alongside the fixture counter.
static BINK_REAL_OPEN_HITS: AtomicU64 = AtomicU64::new(0);
/// Serializes tests that assert deltas of the process-global
/// [`BINK_REAL_OPEN_HITS`] counter. Rust tests run in parallel, and
/// another test's increment between a test's `before` snapshot and its
/// assertion would make the delta nondeterministic; the counter itself
/// stays lock-free for guest execution.
#[cfg(test)]
pub(crate) static BINK_HITS_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Record one guest entry into a registered real `BinkOpen` /
/// `BinkOpenWithOptions` RIP: increments [`bink_real_open_hits`] and
/// returns `true` only when `rip` is in the mirrored registry.
///
/// Caller: the DBT watch-RIP loop in `dbt.rs`, on the same hit that
/// increments its own per-RIP counter (that counter is not exposed
/// outside `dbt.rs` — only the test-only `watch_rip_registered` seam —
/// so it cannot be reused from here). The interpreter engine does not
/// consult the watch-RIP registry at all (pre-existing), so hits under
/// it are uncounted by either mechanism.
pub(crate) fn note_bink_real_open_hit(rip: u64) -> bool {
    let registered = BINK_REAL_OPEN_WATCH_RIPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&rip);
    if registered {
        BINK_REAL_OPEN_HITS.fetch_add(1, Ordering::Relaxed);
    }
    registered
}

/// Guest entries into real `BinkOpen`/`BinkOpenWithOptions` RIPs reported
/// through [`note_bink_real_open_hit`]. Zero on a fixture-only run. Read
/// by the one-shot `[bink-open]` and `[bink-binding]` lines alongside the
/// fixture `bink_open_calls` so a real-path run is no longer
/// indistinguishable from a fixture run that never opened a movie.
pub(crate) fn bink_real_open_hits() -> u64 {
    BINK_REAL_OPEN_HITS.load(Ordering::Relaxed)
}

/// Whether `rip` is in the mirrored real-Bink watch registry (test seam,
/// mirroring `dbt::watch_rip_registered`).
#[cfg(test)]
pub(crate) fn bink_real_open_watch_rip_registered(rip: u64) -> bool {
    BINK_REAL_OPEN_WATCH_RIPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&rip)
}

/// Register `base + rva` for each RVA in the DBT watch-RIP set, so guest
/// entries into the real `BinkOpen`/`BinkOpenWithOptions` are counted by
/// the same `[watch-rip]` counter/log as `XENORA_WATCH_RIPS` entries,
/// and mirror the same RIPs in [`BINK_REAL_OPEN_WATCH_RIPS`] for
/// [`bink_real_open_hits`]. Observational only: an overflowing address
/// registers nothing.
pub(crate) fn register_bink_open_watch_rips(base: u64, rvas: &[u32]) {
    for &rva in rvas {
        if let Some(rip) = base.checked_add(u64::from(rva)) {
            BINK_REAL_OPEN_WATCH_RIPS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(rip);
            crate::dbt::register_watch_rip(rip);
        }
    }
}

/// Register `base + rva` for each RVA in the DBT watch-RIP set only (no
/// mirror in [`BINK_REAL_OPEN_WATCH_RIPS`]): the watched non-open Bink
/// exports and the DLL entry point from [`bink_watch_rvas`], so their
/// first hits log `[watch-rip]`/`[watch-rip-regs]` (registers free) like
/// `XENORA_WATCH_RIPS` entries without inflating the real-open hit
/// counter, which counts open entries only. Observational only: an
/// overflowing address registers nothing.
pub(crate) fn register_bink_watch_rips(base: u64, rvas: &[u32]) {
    for &rva in rvas {
        if let Some(rip) = base.checked_add(u64::from(rva)) {
            crate::dbt::register_watch_rip(rip);
        }
    }
}

/// The one-shot run-log line proving the real guest DLL path was taken.
fn bink_real_log_line(exports: &[&str]) -> String {
    format!(
        "[bink-real] guest Bink2Scarlett.dll admitted exports={}",
        exports.join(",")
    )
}

/// The one-shot run-log line naming the binding winner when a real
/// `Bink2Scarlett.dll` image owns the module name (package-first
/// binding over the fallback fixture). Grep `[bink-binding]`.
fn bink_binding_real_log_line(exports: &[&str]) -> String {
    format!(
        "[bink-binding] winner=real-image module={BINK_REAL_MODULE} \
         exports={} real_open_hits={}",
        exports.join(","),
        bink_real_open_hits()
    )
}

/// The one-shot run-log line naming the binding winner when no real
/// `Bink2Scarlett.dll` image was admitted for a load, so the fallback
/// fixture is the only provider. `reason` is a fixed diagnostic token
/// from the call sites in `admit_beside_exe`. Grep `[bink-binding]`.
fn bink_binding_fixture_log_line(reason: &str) -> String {
    format!(
        "[bink-binding] winner=fixture module={BINK_REAL_MODULE} \
         reason={reason} real_open_hits={}",
        bink_real_open_hits()
    )
}

/// One-shot proof that a real `Bink2Scarlett.dll` was placed by the
/// package-startup path (which never passes through the provisioned
/// store, so the admission `[bink-real]` line above never fires there):
/// the mapped base, the open exports found in its table, and how many
/// entry RIPs the wider watch set registered at that base. Called from
/// the package watch-registration site only; observational.
pub(crate) fn log_bink_real_placed_once(base: u64, exports: &[&str], watched_rvas: usize) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[bink-real] guest Bink2Scarlett.dll placed-at-startup base={base:#x} \
             exports={} watched_entry_rips={watched_rvas}",
            exports.join(",")
        );
    }
}

/// Caller-assigned synthetic search location. Provisioning never reads a host
/// system directory; ordinary insertions belong to the application location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProvisionedModuleLocation {
    Application,
    System,
}

/// One authorized module snapshot. The logical name is the closed-world key;
/// the exported DLL name inside the image is only PE metadata.
#[derive(Clone, Debug)]
pub struct ProvisionedModule {
    name: String,
    canonical_name: String,
    bytes: Arc<[u8]>,
    location: ProvisionedModuleLocation,
}

impl ProvisionedModule {
    /// Caller-supplied logical name, preserved for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// ASCII-lowercase lookup identity.
    pub fn canonical_name(&self) -> &str {
        &self.canonical_name
    }

    pub fn location(&self) -> ProvisionedModuleLocation {
        self.location
    }

    /// Immutable image bytes admitted for this module.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Why a module snapshot was not admitted to the store.
#[derive(Debug)]
pub enum ModuleStoreError {
    TooManyModules {
        count: usize,
        max: usize,
    },
    InvalidName {
        name: String,
        reason: FileNameError,
    },
    DuplicateModule {
        name: String,
        canonical_name: String,
    },
    ServiceNameCollision {
        name: String,
        canonical_name: String,
    },
    AggregateBudgetExceeded {
        bytes: u64,
        max: u64,
        remaining: u64,
    },
    InvalidImage {
        name: String,
        source: ModuleGraphError,
    },
    InvalidImportTable {
        name: String,
        source: ImportTableError,
    },
    InvalidExportTable {
        name: String,
        source: ExportTableError,
    },
    /// A contained beside-executable candidate existed but could not be
    /// read as a bounded snapshot (permissions, a race with removal, or a
    /// read failure). Distinguished from absence so a load failure is not
    /// misreported as module-not-found.
    BesideImageUnreadable {
        name: String,
    },
}

impl fmt::Display for ModuleStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyModules { count, max } => {
                write!(
                    f,
                    "the provisioned store already holds {count} of {max} modules"
                )
            }
            Self::InvalidName { name, reason } => {
                write!(f, "module name {name:?} is invalid: {reason}")
            }
            Self::DuplicateModule {
                name,
                canonical_name,
            } => write!(
                f,
                "module name {name:?} duplicates provisioned identity {canonical_name:?}"
            ),
            Self::ServiceNameCollision {
                name,
                canonical_name,
            } => write!(
                f,
                "module name {name:?} collides with service module {canonical_name:?}"
            ),
            Self::AggregateBudgetExceeded {
                bytes,
                max,
                remaining,
            } => write!(
                f,
                "module needs {bytes} bytes but only {remaining} remain in the {max}-byte store budget"
            ),
            Self::InvalidImage { name, source } => {
                write!(f, "module image {name:?} is invalid: {source}")
            }
            Self::InvalidImportTable { name, source } => {
                write!(
                    f,
                    "module image {name:?} has an invalid import table: {source}"
                )
            }
            Self::InvalidExportTable { name, source } => {
                write!(
                    f,
                    "module image {name:?} has an invalid export table: {source}"
                )
            }
            Self::BesideImageUnreadable { name } => {
                write!(
                    f,
                    "beside-executable module image {name:?} could not be read"
                )
            }
        }
    }
}

impl std::error::Error for ModuleStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidImage { source, .. } => Some(source),
            Self::InvalidImportTable { source, .. } => Some(source),
            Self::InvalidExportTable { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Bounded cap on entries held in one beside-executable listing snapshot
/// (see `beside_exe_listing`). A directory larger than this is rescanned
/// per probe instead of cached, so the snapshot stays bounded.
const BESIDE_EXE_LISTING_MAX_ENTRIES: usize = 4096;

/// One scan of the recorded beside-executable directory: its canonical
/// form plus every entry keyed by ASCII-lowercase file name, in directory
/// order. Containment is still re-checked per candidate at lookup time.
#[derive(Clone, Debug)]
struct BesideExeListing {
    /// The recorded directory this snapshot was taken from.
    dir: PathBuf,
    canonical_dir: PathBuf,
    entries: BTreeMap<String, Vec<PathBuf>>,
}

/// A bounded map from logical module names to authorized image snapshots.
#[derive(Clone, Debug, Default)]
pub struct ProvisionedModuleStore {
    modules: Vec<ProvisionedModule>,
    index: BTreeMap<String, usize>,
    total_bytes: u64,
    runtime_images: BTreeSet<String>,
    /// Host directory beside the main executable, consulted only by
    /// [`Self::admit_beside_exe`]. `None` keeps the closed world exact.
    beside_exe_dir: Option<PathBuf>,
    /// Admissions of a guest `Bink2Scarlett.dll` exporting
    /// `BinkOpen`/`BinkOpenWithOptions` (see [`BINK_REAL_MODULE`]). Shared
    /// across clones of this store, so an admission on a cloned store (the
    /// beside-executable `LoadLibrary` path) is still visible to the holder
    /// of the original. This counts real-image admissions only; it is
    /// distinct from the fixture `bink_open_calls` counter in
    /// `ServicesState`, which counts invocations of the fallback host
    /// fixture and never sees guest code run from the real DLL.
    bink_real_admissions: Arc<AtomicU64>,
    /// Whether the one-shot `[bink-binding]` winner line has been
    /// emitted for this store family. Shared across clones like
    /// `bink_real_admissions`: the first binding outcome logged — a
    /// real image admission, or a beside-executable Bink probe finding
    /// no real image — wins, and the other outcome is not relogged.
    bink_binding_logged: Arc<AtomicBool>,
    /// Canonical beside-executable names already checked this run and
    /// found absent (or present but not an admissible DLL; see
    /// `admit_beside_file`). Post-opening guest code repeatedly probes
    /// optional modules with `LoadLibrary`; without this memo every
    /// probe re-canonicalizes and re-lists the beside-executable
    /// directory (and re-parses a present non-DLL). Shared across
    /// clones, like `bink_real_admissions`, because the `LoadLibrary`
    /// path admits on a fresh clone of the provisioned store each
    /// time. Mirrors the Mandy loader's list-the-folder-once rule: a
    /// file that appears after its name was memoized is not seen
    /// until the recorded beside-executable directory changes
    /// ([`Self::set_beside_exe_dir`]), which clears the memo. Only
    /// checked absences are recorded: unreadable, invalid and
    /// over-budget candidates stay errors and remain retryable.
    /// Bounded by [`MAX_PROVISIONED_MODULES`] entries.
    beside_exe_misses: Arc<Mutex<BTreeSet<String>>>,
    /// Lazily built snapshot of the recorded beside-executable directory
    /// listing (see [`BesideExeListing`]), shared across clones like
    /// `beside_exe_misses`. Post-opening guest code probes many *distinct*
    /// optional module names; the miss memo only helps repeats of one
    /// name, so without this every new probe re-canonicalized the
    /// directory and re-listed it. The first probe for a recorded
    /// directory scans it once (bounded by
    /// [`BESIDE_EXE_LISTING_MAX_ENTRIES`]) and later probes answer from
    /// the snapshot, re-checking containment per candidate. This mirrors
    /// an upstream RPF toolkit (`an upstream RPF toolkit/src/archive.rs`): `Archive::open` scans a
    /// bounded prefix once (`MAGIC_PROBE_BYTES`) for the RPF9 bases and
    /// shares the resulting map via `Arc` instead of rescanning per use.
    /// A file appearing after the snapshot is not seen until the recorded
    /// directory changes ([`Self::set_beside_exe_dir`]), which clears the
    /// snapshot — the same window the miss memo already documents. If the
    /// directory cannot be listed or exceeds the bound, no snapshot is
    /// kept and lookups fall back to a fresh scan per probe.
    beside_exe_listing: Arc<Mutex<Option<BesideExeListing>>>,
}

impl ProvisionedModuleStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.modules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Number of guest `Bink2Scarlett.dll` images exporting
    /// `BinkOpen`/`BinkOpenWithOptions` admitted to this store (including
    /// admissions made on a clone of it). Zero when only the fallback host
    /// fixture would serve Bink calls. Unlike the fixture's
    /// `bink_open_calls`, this rises at admission time, before any guest
    /// `BinkOpen` runs.
    pub fn bink_real_admissions(&self) -> u64 {
        self.bink_real_admissions.load(Ordering::Relaxed)
    }

    /// Record one admitted real Bink image and emit the one-shot
    /// `[bink-real]` log line on the first such admission per store family.
    fn note_bink_real_admission(&self, matched_exports: &[&str]) {
        if self.bink_real_admissions.fetch_add(1, Ordering::Relaxed) == 0 {
            eprintln!("{}", bink_real_log_line(matched_exports));
        }
        self.note_bink_binding_real(matched_exports);
    }

    /// Emit the one-shot `[bink-binding] winner=real-image` line. Called
    /// at admission and again from `prepare_runtime_load` when the image
    /// is actually placed; the shared flag keeps it to one line per
    /// store family, normally the admission one.
    fn note_bink_binding_real(&self, matched_exports: &[&str]) {
        if !self.bink_binding_logged.swap(true, Ordering::Relaxed) {
            eprintln!("{}", bink_binding_real_log_line(matched_exports));
        }
    }

    /// Emit the one-shot `[bink-binding] winner=fixture` line for a
    /// beside-executable probe of the Bink name that found no real
    /// image, when no real Bink image is in the store and none was ever
    /// admitted to this store family. No-op for other names, when a
    /// Bink-named image is already stored (its own admission decided
    /// the binding), and once a binding line was logged.
    fn note_bink_binding_fixture_fallback(&self, canonical_name: &str, reason: &str) {
        if !canonical_name.eq_ignore_ascii_case(BINK_REAL_MODULE)
            || self.get(canonical_name).is_some()
            || self.bink_real_admissions.load(Ordering::Relaxed) > 0
        {
            return;
        }
        if !self.bink_binding_logged.swap(true, Ordering::Relaxed) {
            eprintln!("{}", bink_binding_fixture_log_line(reason));
        }
    }

    /// Remaining aggregate budget, for callers admitting files incrementally.
    pub fn remaining_budget(&self) -> u64 {
        MAX_PROVISIONED_TOTAL_BYTES.saturating_sub(self.total_bytes)
    }

    pub fn modules(&self) -> impl Iterator<Item = &ProvisionedModule> {
        self.modules.iter()
    }

    pub fn get(&self, canonical_name: &str) -> Option<&ProvisionedModule> {
        self.index
            .get(&canonical_name.to_ascii_lowercase())
            .map(|index| &self.modules[*index])
    }

    /// Restrict a search to snapshots selected by the caller. Existing
    /// resident providers may remain eligible independent of location.
    pub(crate) fn selected(&self, mut include: impl FnMut(&ProvisionedModule) -> bool) -> Self {
        let mut selected = Self::new();
        for module in self.modules.iter().filter(|module| include(module)) {
            selected
                .index
                .insert(module.canonical_name.clone(), selected.modules.len());
            selected.total_bytes += module.bytes.len() as u64;
            if self.runtime_images.contains(&module.canonical_name) {
                selected
                    .runtime_images
                    .insert(module.canonical_name.clone());
            }
            selected.modules.push(module.clone());
        }
        selected.beside_exe_dir.clone_from(&self.beside_exe_dir);
        selected.bink_real_admissions = Arc::clone(&self.bink_real_admissions);
        selected.bink_binding_logged = Arc::clone(&self.bink_binding_logged);
        selected.beside_exe_misses = Arc::clone(&self.beside_exe_misses);
        selected.beside_exe_listing = Arc::clone(&self.beside_exe_listing);
        selected
    }

    /// Record the host directory beside the main executable. This is the
    /// only host path a runtime load may ever read, and only for a flat
    /// non-host-provided file name absent from the store; see
    /// [`Self::admit_beside_exe`]. The directory is not canonicalized here:
    /// containment is re-checked at admission time.
    pub fn set_beside_exe_dir(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        // A different directory may contain a name memoized as absent
        // from the previous one. Re-setting the same directory (the
        // `LoadLibrary` path does this on each clone when the host did
        // not record one) must not defeat the memo.
        if self.beside_exe_dir.as_deref() != Some(dir.as_path()) {
            self.beside_exe_misses_lock().clear();
            self.beside_exe_listing_lock().take();
        }
        self.beside_exe_dir = Some(dir);
    }

    fn beside_exe_misses_lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        match self.beside_exe_misses.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Whether `canonical_name` was already checked beside the
    /// executable this run and found absent (see the field docs on
    /// `beside_exe_misses`).
    fn beside_exe_miss_known(&self, canonical_name: &str) -> bool {
        self.beside_exe_misses_lock()
            .contains(&canonical_name.to_ascii_lowercase())
    }

    fn note_beside_exe_miss(&self, canonical_name: &str) {
        let mut misses = self.beside_exe_misses_lock();
        if misses.len() < MAX_PROVISIONED_MODULES {
            misses.insert(canonical_name.to_ascii_lowercase());
        }
    }

    fn forget_beside_exe_miss(&self, canonical_name: &str) {
        self.beside_exe_misses_lock()
            .remove(&canonical_name.to_ascii_lowercase());
    }

    fn beside_exe_listing_lock(&self) -> std::sync::MutexGuard<'_, Option<BesideExeListing>> {
        match self.beside_exe_listing.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// The contained regular file carrying flat `canonical_name` beside
    /// the executable, answered from the shared listing snapshot when one
    /// is available (see the `beside_exe_listing` field docs). Containment
    /// and regular-file checks run per candidate at lookup, exactly as in
    /// the fresh-scan fallback ([`beside_exe_candidate`]), which is used
    /// when the directory cannot be snapshotted within its bound.
    fn beside_exe_candidate(&self, dir: &Path, canonical_name: &str) -> Option<PathBuf> {
        let lower = canonical_name.to_ascii_lowercase();
        let cached = {
            let slot = self.beside_exe_listing_lock();
            match slot.as_ref() {
                Some(listing) if listing.dir == dir => Some((
                    listing.canonical_dir.clone(),
                    listing.entries.get(&lower).cloned().unwrap_or_default(),
                )),
                _ => None,
            }
        };
        let (canonical_dir, candidates) = match cached {
            Some(hit) => hit,
            None => {
                let Some(listing) = scan_beside_exe_listing(dir) else {
                    return beside_exe_candidate(dir, canonical_name);
                };
                let hit = (
                    listing.canonical_dir.clone(),
                    listing.entries.get(&lower).cloned().unwrap_or_default(),
                );
                *self.beside_exe_listing_lock() = Some(listing);
                hit
            }
        };
        for candidate in candidates {
            if let Ok(canonical) = std::fs::canonicalize(&candidate)
                && canonical.starts_with(&canonical_dir)
                && canonical.is_file()
            {
                return Some(candidate);
            }
        }
        None
    }

    /// The recorded beside-executable directory, when the host set one.
    pub fn beside_exe_dir(&self) -> Option<&Path> {
        self.beside_exe_dir.as_deref()
    }

    /// Explicit snapshot admission into the synthetic system location.
    pub fn insert_system_fixture(
        &mut self,
        name: impl Into<String>,
        bytes: impl Into<Arc<[u8]>>,
        services: &ImportRegistry,
    ) -> Result<(), ModuleStoreError> {
        self.insert_at(ProvisionedModuleLocation::System, name, bytes, services)
    }

    /// A normal application admission does not confer system-scope eligibility.
    pub fn insert_runtime_image(
        &mut self,
        name: String,
        bytes: Vec<u8>,
        services: &ImportRegistry,
    ) -> Result<(), String> {
        let canonical = name.to_ascii_lowercase();

        {
            let graph = ModuleGraph::build(&[PackageModule {
                file_name: &name,
                bytes: &bytes,
            }])
            .map_err(|error| error.to_string())?;

            let module = &graph.modules()[0];

            if !module.is_dll {
                return Err(format!("Runtime image {name} is not a DLL"));
            }

            let exports = module
                .exports
                .as_ref()
                .ok_or_else(|| format!("Runtime image {name} has no export table"))?;

            if !exports.module.eq_ignore_ascii_case(&name) {
                return Err(format!(
                    "Runtime image identity mismatch: requested {:?}, exported {:?}",
                    name, exports.module
                ));
            }
        }

        self.insert_at_checked(
            ProvisionedModuleLocation::System,
            name,
            bytes,
            Some(services),
            true,
        )
        .map_err(|error| error.to_string())?;

        self.runtime_images.insert(canonical);
        Ok(())
    }

    pub fn is_runtime_image(&self, name: &str) -> bool {
        self.runtime_images.contains(&name.to_ascii_lowercase())
    }

    pub fn is_system_fixture(&self, name: &str) -> bool {
        self.get(name).is_some_and(|module| {
            module.location == ProvisionedModuleLocation::System && !self.is_runtime_image(name)
        })
    }

    /// Admit one immutable image snapshot under a bounded logical name.
    ///
    /// The registry is consulted for collision detection. Ordinary modules
    /// cannot claim service names; `insert_runtime_image` is the explicit,
    /// identity-checked exception.
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        bytes: impl Into<Arc<[u8]>>,
        services: &ImportRegistry,
    ) -> Result<(), ModuleStoreError> {
        self.insert_at(
            ProvisionedModuleLocation::Application,
            name,
            bytes,
            services,
        )
    }

    /// Admit an authorized snapshot at an explicit synthetic search location.
    pub fn insert_at(
        &mut self,
        location: ProvisionedModuleLocation,
        name: impl Into<String>,
        bytes: impl Into<Arc<[u8]>>,
        services: &ImportRegistry,
    ) -> Result<(), ModuleStoreError> {
        self.insert_at_checked(location, name, bytes, Some(services), false)
    }

    fn insert_at_checked(
        &mut self,
        location: ProvisionedModuleLocation,
        name: impl Into<String>,
        bytes: impl Into<Arc<[u8]>>,
        // `None` is the beside-executable admission, where the caller has
        // already excluded every host-provided name against the live
        // registry snapshot (see `admit_beside_exe`); no registry exists at
        // runtime to consult again.
        services: Option<&ImportRegistry>,
        explicit_runtime_image: bool,
    ) -> Result<(), ModuleStoreError> {
        let name = name.into();
        if let Err(reason) = validate_file_name(&name) {
            return Err(ModuleStoreError::InvalidName { name, reason });
        }
        let canonical_name = name.to_ascii_lowercase();
        if self.index.contains_key(&canonical_name) {
            return Err(ModuleStoreError::DuplicateModule {
                name,
                canonical_name,
            });
        }
        if !explicit_runtime_image
            && services.is_some_and(|services| {
                services
                    .iter_resolution_keys()
                    .any(|(module, _, _)| module.eq_ignore_ascii_case(&canonical_name))
            })
        {
            return Err(ModuleStoreError::ServiceNameCollision {
                name,
                canonical_name,
            });
        }
        if self.modules.len() >= MAX_PROVISIONED_MODULES {
            return Err(ModuleStoreError::TooManyModules {
                count: self.modules.len(),
                max: MAX_PROVISIONED_MODULES,
            });
        }

        let bytes = bytes.into();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let remaining = self.remaining_budget();
        if size > remaining {
            return Err(ModuleStoreError::AggregateBudgetExceeded {
                bytes: size,
                max: MAX_PROVISIONED_TOTAL_BYTES,
                remaining,
            });
        }

        // Static inspection can report a partial table, but admission needs
        // a complete view of the ordinary imports and exports.
        let package = [PackageModule {
            file_name: name.as_str(),
            bytes: &bytes,
        }];
        let graph =
            ModuleGraph::build(&package).map_err(|source| ModuleStoreError::InvalidImage {
                name: name.clone(),
                source,
            })?;
        let module = &graph.modules()[0];
        if let Some(source) = module.import_error {
            return Err(ModuleStoreError::InvalidImportTable { name, source });
        }
        if let Some(source) = module.export_error {
            return Err(ModuleStoreError::InvalidExportTable { name, source });
        }

        // One scan of the already-parsed export table for the real-Bink
        // marker before the module is moved into the store. Log/counter
        // only: admission succeeds or fails exactly as before.
        // Runtime entry RIPs for the DBT watch set come from that same
        // scan, based at the image's preferred base (the first base the
        // layout planner tries). The live load paths re-register at the
        // actual mapped base when they place the image.
        let (bink_exports, bink_open_rvas) =
            if canonical_name.eq_ignore_ascii_case(BINK_REAL_MODULE) {
                bink_open_scan(module.exports.as_ref())
            } else {
                (Vec::new(), Vec::new())
            };
        let bink_preferred_pe = (!bink_open_rvas.is_empty())
            .then(|| ParsedPe::parse(&bytes).ok())
            .flatten();

        let index = self.modules.len();
        self.index.insert(canonical_name.clone(), index);
        self.forget_beside_exe_miss(&canonical_name);
        self.modules.push(ProvisionedModule {
            name,
            canonical_name,
            bytes,
            location,
        });
        self.total_bytes = self.total_bytes.saturating_add(size);
        if !bink_exports.is_empty() {
            self.note_bink_real_admission(&bink_exports);
            if let Some(pe) = &bink_preferred_pe {
                register_bink_open_watch_rips(pe.image_base, &bink_open_rvas);
                register_bink_watch_rips(
                    pe.image_base,
                    &bink_watch_rvas(module.exports.as_ref(), pe.entry_point_rva),
                );
            }
        }
        Ok(())
    }

    /// Admit the flat file `canonical_name` (already normalized: ASCII
    /// lowercase, `.dll` appended exactly as `LoadLibrary` normalization
    /// dictates) from the recorded beside-executable directory, together
    /// with any still-missing beside-executable dependencies it then
    /// reveals. Returns `true` when the root was admitted.
    ///
    /// This is the runtime counterpart of a provisioned `--module`
    /// admission: the snapshot is read under the store's remaining
    /// aggregate budget, validated as a complete PE/graph image, and held
    /// at the application location, so the existing
    /// `prepare_runtime_module_load` machinery maps, relocates, binds and
    /// initializes it (dependencies first) exactly like a provisioned
    /// load. It refuses, returning `Ok(false)`, when no directory is
    /// recorded, the name is already stored, `host_provided` claims the
    /// canonical name, no contained regular file carries that flat name,
    /// or the contained file is not a DLL. A name carrying a separator or
    /// a drive colon is rejected by [`validate_file_name`] before any
    /// path is formed, and a candidate whose canonical path escapes the
    /// canonical recorded directory (for example through a symlink) is
    /// treated as absent. Invalid or over-budget contained images are
    /// errors, not silent absences.
    ///
    /// Checked absences are memoized across calls on this store family
    /// (see `beside_exe_misses`): a repeated probe is answered without
    /// touching the directory again, and a file appearing later is
    /// seen only after the recorded directory changes.
    ///
    /// `host_provided` is consulted with the canonical name for the root
    /// and every transitive candidate; the caller owns the live registry
    /// snapshot (built-in identities, runtime service keys and the main
    /// image name), so a host/HLE DLL is never shadowed by a title file.
    /// The one exception is a package-preferred name
    /// ([`is_package_preferred_module`], currently the real
    /// `Bink2Scarlett.dll` over its fallback fixture): when the caller does
    /// not report it host-provided and the contained file's export identity
    /// matches the requested name, admission marks it as an identity-checked
    /// runtime image, so load preparation lets its own exports own the
    /// service-registry name within that load instead of refusing the
    /// collision or falling back to the fixture. Admission mutates only
    /// this (cloned) store, never a shared one.
    pub fn admit_beside_exe(
        &mut self,
        canonical_name: &str,
        host_provided: impl Fn(&str) -> bool,
    ) -> Result<bool, ModuleStoreError> {
        if let Err(reason) = validate_file_name(canonical_name) {
            return Err(ModuleStoreError::InvalidName {
                name: canonical_name.to_owned(),
                reason,
            });
        }
        if self.get(canonical_name).is_some() || host_provided(canonical_name) {
            self.note_bink_binding_fixture_fallback(canonical_name, "host-provided");
            return Ok(false);
        }
        let Some(dir) = self.beside_exe_dir.clone() else {
            self.note_bink_binding_fixture_fallback(canonical_name, "no-beside-exe-dir");
            return Ok(false);
        };
        if !self.admit_beside_file(&dir, canonical_name)? {
            self.note_bink_binding_fixture_fallback(canonical_name, "no-real-image-beside-exe");
            return Ok(false);
        }
        // Transitive beside-executable dependencies, admitted through the
        // same path until a full graph pass reveals nothing new. Each pass
        // either admits at least one module (bounded by the store count
        // and budget checks in `insert_at_checked`) or stops.
        loop {
            let mut candidates = BTreeSet::new();
            let package: Vec<PackageModule<'_>> = self
                .modules
                .iter()
                .map(|module| PackageModule {
                    file_name: module.name(),
                    bytes: module.bytes(),
                })
                .collect();
            let graph =
                ModuleGraph::build(&package).map_err(|source| ModuleStoreError::InvalidImage {
                    name: canonical_name.to_owned(),
                    source,
                })?;
            for node in graph.modules() {
                let referenced = node
                    .imports
                    .iter()
                    .chain(node.delay_imports.iter())
                    .map(|entry| normalize_module_reference(&entry.module));
                for normalized in referenced {
                    if normalized != node.canonical_file_name
                        && self.get(&normalized).is_none()
                        && validate_file_name(&normalized).is_ok()
                        && !host_provided(&normalized)
                    {
                        candidates.insert(normalized);
                    }
                }
            }
            let mut admitted_any = false;
            for candidate in candidates {
                let admitted = self.admit_beside_file(&dir, &candidate)?;
                if !admitted {
                    self.note_bink_binding_fixture_fallback(&candidate, "no-real-image-beside-exe");
                }
                admitted_any |= admitted;
            }
            if !admitted_any {
                return Ok(true);
            }
        }
    }

    /// Read and admit one contained beside-executable file. `false` means
    /// no contained regular DLL file carries the flat name. A checked
    /// absence is memoized (see `beside_exe_misses`) so repeated
    /// post-opening probes and later transitive-dependency passes of
    /// this same admission do not re-scan the directory; errors are
    /// never memoized.
    fn admit_beside_file(
        &mut self,
        dir: &Path,
        canonical_name: &str,
    ) -> Result<bool, ModuleStoreError> {
        if self.beside_exe_miss_known(canonical_name) {
            return Ok(false);
        }
        let Some(path) = self.beside_exe_candidate(dir, canonical_name) else {
            self.note_beside_exe_miss(canonical_name);
            return Ok(false);
        };
        let remaining = self.remaining_budget();
        let mut file =
            std::fs::File::open(&path).map_err(|_| ModuleStoreError::BesideImageUnreadable {
                name: canonical_name.to_owned(),
            })?;
        let mut bytes = Vec::new();
        // One byte past the remaining budget proves excess without ever
        // holding more than the store could admit anyway.
        let limit = remaining.saturating_add(1);
        file.by_ref()
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(|_| ModuleStoreError::BesideImageUnreadable {
                name: canonical_name.to_owned(),
            })?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > remaining {
            return Err(ModuleStoreError::AggregateBudgetExceeded {
                bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                max: MAX_PROVISIONED_TOTAL_BYTES,
                remaining,
            });
        }
        // Only a DLL may enter through `LoadLibrary`; an executable image
        // beside the title executable is not a loadable module here.
        let package = [PackageModule {
            file_name: canonical_name,
            bytes: &bytes,
        }];
        let graph =
            ModuleGraph::build(&package).map_err(|source| ModuleStoreError::InvalidImage {
                name: canonical_name.to_owned(),
                source,
            })?;
        if !graph.modules()[0].is_dll {
            self.note_beside_exe_miss(canonical_name);
            return Ok(false);
        }
        // A package-preferred title image (the real `Bink2Scarlett.dll`
        // beside the executable) must win over the fallback fixture
        // registered under the same name. Admit it only under the same
        // identity check as an explicit runtime image — its export table
        // must name the requested module — and mark it as a runtime image
        // so both load-preparation paths (`prepare_runtime_load` here and
        // the runtime `LoadLibrary` preparation) let its exports own the
        // name for this load. A file whose identity does not match is not
        // the title DLL it claims to be and is treated as absent, leaving
        // the fixture as the only provider.
        let package_preferred = is_package_preferred_module(canonical_name);
        if package_preferred
            && !graph.modules()[0]
                .exports
                .as_ref()
                .is_some_and(|exports| exports.module.eq_ignore_ascii_case(canonical_name))
        {
            self.note_beside_exe_miss(canonical_name);
            return Ok(false);
        }
        self.insert_at_checked(
            ProvisionedModuleLocation::Application,
            canonical_name.to_owned(),
            bytes,
            None,
            false,
        )?;
        if package_preferred {
            self.runtime_images
                .insert(canonical_name.to_ascii_lowercase());
        }
        Ok(true)
    }
}

/// Scan `dir` once into a [`BesideExeListing`]. `None` when the directory
/// cannot be canonicalized or listed, or holds more than
/// [`BESIDE_EXE_LISTING_MAX_ENTRIES`] entries; callers then fall back to a
/// fresh scan per probe and nothing is cached.
fn scan_beside_exe_listing(dir: &Path) -> Option<BesideExeListing> {
    let canonical_dir = std::fs::canonicalize(dir).ok()?;
    let mut entries: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir).ok()? {
        count += 1;
        if count > BESIDE_EXE_LISTING_MAX_ENTRIES {
            return None;
        }
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        entries
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(entry.path());
    }
    Some(BesideExeListing {
        dir: dir.to_path_buf(),
        canonical_dir,
        entries,
    })
}

/// Fresh-scan fallback used when no listing snapshot is available: the
/// contained regular file carrying flat `canonical_name` beside an
/// executable: an exact join first, then a case-insensitive directory
/// entry scan (title trees are routinely authored with mixed case). The
/// canonical candidate must stay inside the canonical directory, so a
/// symlink cannot smuggle a file in from elsewhere.
fn beside_exe_candidate(dir: &Path, canonical_name: &str) -> Option<PathBuf> {
    let canonical_dir = std::fs::canonicalize(dir).ok()?;
    let contained = |candidate: &Path| -> Option<PathBuf> {
        let canonical = std::fs::canonicalize(candidate).ok()?;
        (canonical.starts_with(&canonical_dir) && canonical.is_file())
            .then(|| candidate.to_path_buf())
    };
    if let Some(candidate) = contained(&dir.join(canonical_name)) {
        return Some(candidate);
    }
    for entry in std::fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.eq_ignore_ascii_case(canonical_name) {
            if let Some(candidate) = contained(&entry.path()) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Why a runtime load could not be prepared.
#[derive(Debug)]
pub enum RuntimeLoadPreparationError {
    EmptyRoots,
    UnknownRoot {
        root: String,
    },
    ServiceNameCollision {
        name: String,
        canonical_name: String,
    },
    Graph(ModuleGraphError),
    Pe(PeError),
    Layout(ModuleLayoutError),
    ImageNotPlaced {
        image_index: usize,
        reason: ImageLayoutFailure,
    },
    BindingPlan(ModuleBindingError),
    Map(ModuleMemoryError),
    Relocate(ModuleRelocationError),
    Exceptions(ModuleExceptionError),
    Bind(ModuleIatError),
    Tls(ModuleTlsError),
    /// All imports were inspected and at least one has no honest binding.
    /// The caller's memory is unchanged.
    UnresolvedImports(Box<StartupDiagnostics>),
    ImportBinding {
        detail: String,
        diagnostics: Box<StartupDiagnostics>,
    },
}

impl fmt::Display for RuntimeLoadPreparationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRoots => f.write_str("a runtime load needs at least one root module"),
            Self::UnknownRoot { root } => write!(f, "no provisioned module is named {root:?}"),
            Self::ServiceNameCollision {
                name,
                canonical_name,
            } => write!(
                f,
                "module name {name:?} collides with active service module {canonical_name:?}"
            ),
            Self::Graph(error) => write!(f, "module graph rejected: {error}"),
            Self::Pe(error) => write!(f, "image parse failed: {error}"),
            Self::Layout(error) => write!(f, "module layout rejected: {error}"),
            Self::ImageNotPlaced {
                image_index,
                reason,
            } => write!(f, "image {image_index} was not placed: {reason}"),
            Self::BindingPlan(error) => write!(f, "binding plan rejected: {error}"),
            Self::Map(error) => write!(f, "module mapping failed: {error}"),
            Self::Relocate(error) => write!(f, "module relocation failed: {error}"),
            Self::Exceptions(error) => write!(f, "exception registration failed: {error}"),
            Self::Bind(error) => write!(f, "import binding failed: {error}"),
            Self::Tls(error) => write!(f, "TLS preparation failed: {error}"),
            Self::UnresolvedImports(diagnostics) => write!(
                f,
                "{} required imports are unresolved",
                diagnostics.unresolved_imports().count()
            ),
            Self::ImportBinding { detail, .. } => write!(f, "import binding failed: {detail}"),
        }
    }
}

impl std::error::Error for RuntimeLoadPreparationError {}

impl RuntimeLoadPreparationError {
    pub fn diagnostics(&self) -> Option<&StartupDiagnostics> {
        match self {
            Self::UnresolvedImports(diagnostics) | Self::ImportBinding { diagnostics, .. } => {
                Some(diagnostics)
            }
            _ => None,
        }
    }
}

/// Successfully prepared modules. The images are mapped into the caller's
/// memory and ready for a later lifecycle layer to initialize; nothing here
/// has executed guest code.
#[derive(Debug)]
pub struct PreparedModuleLoad {
    pub roots: Vec<String>,
    pub graph: ModuleGraph,
    pub layout: ModuleLayoutPlan,
    pub reservations: Vec<ModuleReservation>,
    pub relocations: Vec<RelocationReport>,
    pub exceptions: Vec<ModuleExceptionReport>,
    pub tls: Vec<ModuleTlsReport>,
    pub imports: ModuleIatReport,
    /// Number of IAT slots bound to service trampolines or service data cells.
    pub service_bindings: usize,
    pub diagnostics: StartupDiagnostics,
}

/// Collect the roots' transitive in-package dependencies and prepare all
/// selected images as one transaction.
///
/// `occupied` must describe every region in the arena that must not be reused,
/// including the thread TLS array. The active registry owns all its named and
/// ordinal resolution keys. If it owns a selected name, preparation fails
/// before mapping, even if a different registry admitted the module.
/// Any error after the first guest write restores `memory` to its entry state.
#[allow(clippy::too_many_arguments)]
pub fn prepare_runtime_load(
    store: &ProvisionedModuleStore,
    roots: &[&str],
    layout: ModuleLayoutArena,
    occupied: &[AddressInterval],
    services: &mut ImportRegistry,
    thread_tls_base: u64,
    memory: &mut GuestMemory,
) -> Result<PreparedModuleLoad, RuntimeLoadPreparationError> {
    if roots.is_empty() {
        return Err(RuntimeLoadPreparationError::EmptyRoots);
    }

    let all_modules: Vec<&ProvisionedModule> = store.modules().collect();
    let all_package: Vec<PackageModule<'_>> = all_modules
        .iter()
        .map(|module| PackageModule {
            file_name: module.name(),
            bytes: module.bytes(),
        })
        .collect();
    let all_graph = ModuleGraph::build(&all_package).map_err(RuntimeLoadPreparationError::Graph)?;

    let mut selected = BTreeSet::new();
    let mut queue = VecDeque::new();
    for root in roots {
        let canonical = root.to_ascii_lowercase();
        let index = store
            .get(&canonical)
            .and_then(|module| {
                all_graph
                    .modules()
                    .iter()
                    .position(|node| node.canonical_file_name == module.canonical_name())
            })
            .ok_or_else(|| RuntimeLoadPreparationError::UnknownRoot {
                root: (*root).to_owned(),
            })?;
        if selected.insert(index) {
            queue.push_back(index);
        }
    }
    while let Some(consumer) = queue.pop_front() {
        for edge in all_graph
            .dependency_edges()
            .iter()
            .filter(|edge| edge.consumer == consumer)
        {
            if selected.insert(edge.provider) {
                queue.push_back(edge.provider);
            }
        }
    }

    let known_service_modules: BTreeSet<String> = services
        .iter_resolution_keys()
        .map(|(module, _, _)| module.to_ascii_lowercase())
        .collect();
    // An identity-checked runtime image may own a service-registry name for
    // an explicit load, mirroring admission and the live LoadLibrary path:
    // within that load its own exports are authoritative (see the binding
    // loop below). Ordinary admissions still refuse the collision.
    if let Some(module) = selected
        .iter()
        .map(|&index| all_modules[index])
        .find(|module| {
            known_service_modules.contains(module.canonical_name())
                && !store.is_runtime_image(module.canonical_name())
        })
    {
        return Err(RuntimeLoadPreparationError::ServiceNameCollision {
            name: module.name().to_owned(),
            canonical_name: module.canonical_name().to_owned(),
        });
    }

    let selected_package: Vec<PackageModule<'_>> = selected
        .iter()
        .map(|&index| PackageModule {
            file_name: all_modules[index].name(),
            bytes: all_modules[index].bytes(),
        })
        .collect();
    let graph =
        ModuleGraph::build(&selected_package).map_err(RuntimeLoadPreparationError::Graph)?;

    let parsed: Vec<ParsedPe> = selected_package
        .iter()
        .map(|module| ParsedPe::parse(module.bytes))
        .collect::<Result<_, PeError>>()
        .map_err(RuntimeLoadPreparationError::Pe)?;
    let images: Vec<ExplicitModuleImage<'_>> = parsed
        .iter()
        .zip(selected_package.iter())
        .map(|(pe, module)| ExplicitModuleImage {
            pe,
            bytes: module.bytes,
        })
        .collect();
    let descriptors: Vec<ModuleImageDescriptor> = parsed
        .iter()
        .map(ModuleImageDescriptor::from_parsed_pe)
        .collect();
    let plan = ModuleLayoutPlan::build(layout, occupied, &descriptors)
        .map_err(RuntimeLoadPreparationError::Layout)?;
    for image in plan.images() {
        if let crate::module_layout::ImageLayoutOutcome::Failed(reason) = image.outcome {
            return Err(RuntimeLoadPreparationError::ImageNotPlaced {
                image_index: image.index,
                reason,
            });
        }
    }
    let bases = plan
        .base_addresses()
        .ok_or(RuntimeLoadPreparationError::ImageNotPlaced {
            image_index: 0,
            reason: ImageLayoutFailure::ZeroImageSize,
        })?;
    let binding_plan = ModuleBindingPlan::build(&graph, &bases)
        .map_err(RuntimeLoadPreparationError::BindingPlan)?;

    // Resolve every import before mapping, checking package exports first,
    // exactly as package startup does: a host service may only satisfy a
    // slot the graph could not resolve inside the package. A package image
    // that is present but lacks the export is a packaging error, not a
    // reason to bind a same-named host service — so a title-provided DLL
    // (for example the real `Bink2Scarlett.dll` admitted as a runtime
    // image) always wins over a fallback service registered under its name.
    let mut diagnostics = StartupDiagnostics::default();
    let mut service_bindings = Vec::new();
    let mut unresolved = 0usize;
    for resolution in binding_plan.slots() {
        let image_index = resolution.consumer.index;
        let slot_address = bases[image_index]
            .checked_add(u64::from(resolution.slot_rva))
            .ok_or_else(|| RuntimeLoadPreparationError::ImportBinding {
                detail: "IAT slot address overflow".to_owned(),
                diagnostics: Box::new(diagnostics.clone()),
            })?;
        let disposition = match &resolution.outcome {
            BindingOutcome::Resolved(resolved) => ImportDisposition::Package {
                provider_index: resolved.provider.index,
                provider: resolved.provider.file_name.clone(),
                export: resolved.export.clone(),
                target_address: resolved.target_address,
            },
            BindingOutcome::Unresolved(reason) => {
                let fallback = may_fall_back_to_service(reason);
                let resolved_service = if fallback {
                    resolve_service(
                        services,
                        &resolution.requested_module,
                        &resolution.requested_symbol,
                        &resolution.forwarder_chain,
                        slot_address,
                        resolution.slot_rva,
                    )
                } else {
                    Ok(None)
                };
                match resolved_service {
                    Ok(Some(mut binding)) => {
                        binding.image_index = image_index;
                        service_bindings.push(binding.clone());
                        ImportDisposition::Service {
                            module: binding.module.clone(),
                            symbol: binding.symbol.clone(),
                            status: binding.status,
                            data: binding.data,
                            address: 0,
                        }
                    }
                    Ok(None) => {
                        unresolved += 1;
                        ImportDisposition::Unresolved(classify_unresolved(
                            &graph,
                            image_index,
                            &resolution.requested_module,
                            &resolution.requested_symbol,
                            reason,
                            &known_service_modules,
                        ))
                    }
                    Err(failure) => {
                        unresolved += 1;
                        ImportDisposition::Unresolved(failure)
                    }
                }
            }
        };
        diagnostics.imports.push(crate::package::ImportDiagnostic {
            image_index,
            file_name: graph.modules()[image_index].file_name.clone(),
            requested_module: resolution.requested_module.clone(),
            symbol: resolution.requested_symbol.clone(),
            iat_rva: resolution.slot_rva,
            disposition,
        });
    }
    diagnostics.modules =
        module_diagnostics(&graph, &bases, &plan, &diagnostics.imports, None, None);
    if unresolved != 0 {
        return Err(RuntimeLoadPreparationError::UnresolvedImports(Box::new(
            diagnostics,
        )));
    }

    // The one rollback snapshot for this preparation: mapping, relocation,
    // exception registration, IAT binding, TLS allocation and service data
    // bindings all mutate memory and loader metadata here, and there is no
    // targeted undo for the allocation/metadata portion. Inner steps run
    // without their own snapshots and rely on this restore on error.
    let before = memory.clone();
    let prepared = (|| -> Result<PreparedModuleLoad, RuntimeLoadPreparationError> {
        let reservations = map_module_batch_without_snapshot(&images, &plan, memory)
            .map_err(RuntimeLoadPreparationError::Map)?;
        let relocations = relocate_module_batch_without_snapshot(&images, &reservations, memory)
            .map_err(RuntimeLoadPreparationError::Relocate)?;
        let exceptions = register_module_exception_directories(&images, &reservations, memory)
            .map_err(RuntimeLoadPreparationError::Exceptions)?;
        let imports = bind_module_iat(&images, &reservations, &graph, &binding_plan, memory)
            .map_err(RuntimeLoadPreparationError::Bind)?;
        // Data providers can cache guest addresses outside the memory snapshot.
        // Finish TLS preparation before those providers can retain new addresses.
        let tls = prepare_module_tls(&images, &reservations, memory, thread_tls_base)
            .map_err(RuntimeLoadPreparationError::Tls)?;

        for binding in &service_bindings {
            let slot = services
                .bind_slot(
                    &binding.module,
                    &binding.import_name,
                    binding.slot_address,
                    memory,
                )
                .map_err(|error| RuntimeLoadPreparationError::ImportBinding {
                    detail: error.to_string(),
                    diagnostics: Box::new(diagnostics.clone()),
                })?;
            if let Some(import) = diagnostics.imports.iter_mut().find(|import| {
                import.image_index == binding.image_index && import.iat_rva == binding.slot_rva
            }) && let ImportDisposition::Service { address, .. } = &mut import.disposition
            {
                *address = slot.address();
            }
        }
        let written = imports.written_slot_count() + service_bindings.len();
        if written != binding_plan.slots().len() {
            return Err(RuntimeLoadPreparationError::ImportBinding {
                detail: format!(
                    "{written} of {} import slots were written",
                    binding_plan.slots().len()
                ),
                diagnostics: Box::new(diagnostics.clone()),
            });
        }

        diagnostics.modules = module_diagnostics(
            &graph,
            &bases,
            &plan,
            &diagnostics.imports,
            Some(&reservations),
            Some(&tls),
        );

        // Placed at `bases` (the same bases this load maps at): register
        // the actual mapped entry RIPs of a real Bink image, deduplicated
        // against the admission-time preferred-base watch. Nothing after
        // this point can fail, so a rolled-back load registers nothing.
        for (index, node) in graph.modules().iter().enumerate() {
            if node
                .canonical_file_name
                .eq_ignore_ascii_case(BINK_REAL_MODULE)
            {
                let (bink_exports, bink_rvas) = bink_open_scan(node.exports.as_ref());
                register_bink_open_watch_rips(bases[index], &bink_rvas);
                register_bink_watch_rips(
                    bases[index],
                    &bink_watch_rvas(node.exports.as_ref(), images[index].pe.entry_point_rva),
                );
                if !bink_exports.is_empty() {
                    store.note_bink_binding_real(&bink_exports);
                }
            }
        }

        Ok(PreparedModuleLoad {
            roots: roots.iter().map(|root| (*root).to_owned()).collect(),
            graph,
            layout: plan,
            reservations,
            relocations,
            exceptions,
            tls,
            imports,
            service_bindings: service_bindings.len(),
            diagnostics,
        })
    })();

    if prepared.is_err() {
        *memory = before;
    } else {
        // Release the snapshot before returning the preparation.
        drop(before);
    }
    prepared
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal byte-built synthetic PE32+ DLL with named exports, following
    // the fixture pattern in `services::modules_parts::tests` but reduced
    // to plain (non-forwarder) exports. No fixture code is executed.

    const OPTIONAL: usize = 0x98;
    const CODE_RVA: u32 = 0x1000;
    const DATA_RVA: u32 = 0x2000;
    const DATA_RAW: usize = 0x400;
    const DATA_LEN: usize = 0x4000;
    const EXPORT_RVA: u32 = DATA_RVA;
    const EXPORT_LEN: u32 = 0x1000;
    const EXPORT_END: u32 = EXPORT_RVA + EXPORT_LEN;
    const EAT_RVA: u32 = EXPORT_RVA + 0x100;
    const NPT_RVA: u32 = EXPORT_RVA + 0x200;
    const EOT_RVA: u32 = EXPORT_RVA + 0x280;
    const EXPORT_STRINGS: u32 = EXPORT_RVA + 0x300;

    fn put(pe: &mut [u8], at: usize, bytes: &[u8]) {
        pe[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn put16(pe: &mut [u8], at: usize, value: u16) {
        put(pe, at, &value.to_le_bytes());
    }

    fn put32(pe: &mut [u8], at: usize, value: u32) {
        put(pe, at, &value.to_le_bytes());
    }

    fn data_offset(rva: u32) -> usize {
        DATA_RAW + (rva - DATA_RVA) as usize
    }

    fn put32_rva(pe: &mut [u8], rva: u32, value: u32) {
        put32(pe, data_offset(rva), value);
    }

    fn allocate(cursor: &mut u32, len: usize) -> u32 {
        let start = *cursor;
        let next = start + u32::try_from(len).unwrap();
        *cursor = next.next_multiple_of(8);
        assert!(*cursor <= EXPORT_END);
        start
    }

    fn write_string(pe: &mut [u8], cursor: &mut u32, text: &str) -> u32 {
        let rva = allocate(cursor, text.len() + 1);
        put(pe, data_offset(rva), text.as_bytes());
        rva
    }

    fn build_image(module_name: &str, export_names: &[&str]) -> Vec<u8> {
        let mut pe = vec![0; DATA_RAW + DATA_LEN];
        put(&mut pe, 0, b"MZ");
        put32(&mut pe, 0x3c, 0x80);
        put(&mut pe, 0x80, b"PE\0\0");
        put16(&mut pe, 0x84, 0x8664);
        put16(&mut pe, 0x86, 2);
        put16(&mut pe, 0x94, 240);
        put16(&mut pe, 0x96, 0x2000);
        put16(&mut pe, OPTIONAL, 0x20b);
        put32(&mut pe, OPTIONAL + 32, 0x1000);
        put32(&mut pe, OPTIONAL + 36, 0x200);
        put32(&mut pe, OPTIONAL + 56, DATA_RVA + DATA_LEN as u32);
        put32(&mut pe, OPTIONAL + 60, 0x200);
        put32(&mut pe, OPTIONAL + 108, 16);
        for (index, (name, rva, raw, len, flags)) in [
            (
                b".text".as_slice(),
                CODE_RVA,
                0x200usize,
                0x200usize,
                0x6000_0020u32,
            ),
            (
                b".data".as_slice(),
                DATA_RVA,
                DATA_RAW,
                DATA_LEN,
                0xc000_0040u32,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let section = OPTIONAL + 240 + 40 * index;
            put(&mut pe, section, name);
            put32(&mut pe, section + 8, len as u32);
            put32(&mut pe, section + 12, rva);
            put32(&mut pe, section + 16, len as u32);
            put32(&mut pe, section + 20, raw as u32);
            put32(&mut pe, section + 36, flags);
        }
        put32(&mut pe, OPTIONAL + 112, EXPORT_RVA);
        put32(&mut pe, OPTIONAL + 116, EXPORT_LEN);
        let mut cursor = EXPORT_STRINGS;
        let module = write_string(&mut pe, &mut cursor, module_name);
        let mut named: Vec<(&str, usize)> = export_names
            .iter()
            .enumerate()
            .map(|(index, name)| (*name, index))
            .collect();
        named.sort();
        for (position, (name, index)) in named.iter().enumerate() {
            let name_rva = write_string(&mut pe, &mut cursor, name);
            put32_rva(&mut pe, NPT_RVA + 4 * position as u32, name_rva);
            put16(
                &mut pe,
                data_offset(EOT_RVA) + 2 * position,
                u16::try_from(*index).unwrap(),
            );
        }
        for index in 0..export_names.len() {
            put32_rva(
                &mut pe,
                EAT_RVA + 4 * index as u32,
                CODE_RVA + 4 * index as u32,
            );
        }
        put32_rva(&mut pe, EXPORT_RVA + 12, module);
        put32_rva(&mut pe, EXPORT_RVA + 16, 1);
        put32_rva(&mut pe, EXPORT_RVA + 20, export_names.len() as u32);
        put32_rva(&mut pe, EXPORT_RVA + 24, export_names.len() as u32);
        put32_rva(&mut pe, EXPORT_RVA + 28, EAT_RVA);
        put32_rva(&mut pe, EXPORT_RVA + 32, NPT_RVA);
        put32_rva(&mut pe, EXPORT_RVA + 36, EOT_RVA);
        pe
    }

    #[test]
    fn guest_bink_image_counts_once_and_formats_the_real_path_log_line() {
        let services = ImportRegistry::new();
        // Names deliberately not in `BINK_OPEN_EXPORTS` order in the image.
        let image = build_image("Bink2Scarlett.dll", &["BinkOpenWithOptions", "BinkOpen"]);
        let mut store = ProvisionedModuleStore::new();
        assert_eq!(store.bink_real_admissions(), 0);

        store
            .insert_runtime_image("Bink2Scarlett.dll".to_owned(), image.clone(), &services)
            .expect("identity-checked guest Bink image admission");
        assert_eq!(store.bink_real_admissions(), 1);

        // The same export scan admission performs identifies both names and
        // formats the exact one-shot line the run log shows.
        let graph = ModuleGraph::build(&[PackageModule {
            file_name: "Bink2Scarlett.dll",
            bytes: &image,
        }])
        .expect("synthetic image parses");
        let matched = bink_open_scan(graph.modules()[0].exports.as_ref()).0;
        assert_eq!(matched, ["BinkOpen", "BinkOpenWithOptions"]);
        assert_eq!(
            bink_real_log_line(&matched),
            "[bink-real] guest Bink2Scarlett.dll admitted \
             exports=BinkOpen,BinkOpenWithOptions"
        );

        // A refused duplicate neither recounts nor relogs.
        assert!(
            store
                .insert_runtime_image("Bink2Scarlett.dll".to_owned(), image, &services)
                .is_err()
        );
        assert_eq!(store.bink_real_admissions(), 1);
    }

    #[test]
    fn bink_open_scan_collects_names_once_and_dedupes_plain_rvas() {
        use crate::export_table::ExportEntry;
        let entry = |index: u32, names: &[&str], target: ExportTarget| ExportEntry {
            ordinal: 1 + index,
            index,
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            target,
            address_table_rva: EAT_RVA + 4 * index,
        };
        let table = ExportTable {
            time_date_stamp: 0,
            major_version: 0,
            minor_version: 0,
            module: "Bink2Scarlett.dll".to_owned(),
            ordinal_base: 1,
            address_table_entries: 5,
            name_pointers: 5,
            entries: vec![
                // Out of `BINK_OPEN_EXPORTS` order in the table.
                entry(0, &["BinkOpenWithOptions"], ExportTarget::ExportRva(0x2000)),
                entry(1, &["BinkOpen"], ExportTarget::ExportRva(0x1000)),
                // Alias of the first entry: same RVA, counted once.
                entry(2, &["BinkOpenWithOptions"], ExportTarget::ExportRva(0x2000)),
                // Name counts on a forwarder/empty entry; no RVA does.
                entry(
                    3,
                    &["BinkOpen"],
                    ExportTarget::Forwarder {
                        rva: EXPORT_STRINGS,
                        target: "Other.BinkOpen".to_owned(),
                    },
                ),
                entry(4, &["Unrelated"], ExportTarget::ExportRva(0x3000)),
            ],
        };
        let (names, rvas) = bink_open_scan(Some(&table));
        assert_eq!(names, ["BinkOpen", "BinkOpenWithOptions"]);
        assert_eq!(rvas, [0x2000, 0x1000]);
        assert_eq!(bink_open_scan(None), (Vec::new(), Vec::new()));
    }

    #[test]
    fn bink_watch_rvas_cover_watched_exports_and_entry_and_register_at_base() {
        use crate::export_table::ExportEntry;
        let entry = |index: u32, names: &[&str], target: ExportTarget| ExportEntry {
            ordinal: 1 + index,
            index,
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            target,
            address_table_rva: EAT_RVA + 4 * index,
        };
        // Synthetic table values (the audit-recorded RVAs for the title's
        // DLL), deliberately out of order, with a duplicate alias, a
        // forwarder and an unrelated export mixed in.
        let table = ExportTable {
            time_date_stamp: 0,
            major_version: 0,
            minor_version: 0,
            module: "Bink2Scarlett.dll".to_owned(),
            ordinal_base: 1,
            address_table_entries: 10,
            name_pointers: 10,
            entries: vec![
                entry(0, &["BinkDoFrame"], ExportTarget::ExportRva(0x2ed0)),
                entry(1, &["BinkOpen"], ExportTarget::ExportRva(0x4470)),
                entry(2, &["BinkOpenWithOptions"], ExportTarget::ExportRva(0x4710)),
                entry(
                    3,
                    &["BinkDoFrameAsyncMulti"],
                    ExportTarget::ExportRva(0xa660),
                ),
                entry(
                    4,
                    &["BinkDoFrameAsyncWait"],
                    ExportTarget::ExportRva(0xa890),
                ),
                entry(
                    5,
                    &["BinkRegisterFrameBuffers"],
                    ExportTarget::ExportRva(0x48e0),
                ),
                entry(
                    6,
                    &["BinkGetFrameBuffersInfo"],
                    ExportTarget::ExportRva(0x3140),
                ),
                // Alias of BinkDoFrame: same RVA, counted once.
                entry(7, &["BinkDoFrame"], ExportTarget::ExportRva(0x2ed0)),
                // Forwarder: no guest entry in this image, never watched.
                entry(
                    8,
                    &["BinkDoFrameAsyncWait"],
                    ExportTarget::Forwarder {
                        rva: EXPORT_STRINGS,
                        target: "Other.BinkDoFrameAsyncWait".to_owned(),
                    },
                ),
                entry(9, &["Unrelated"], ExportTarget::ExportRva(0x9000)),
                // Main-image-imported movie-sequence exports added to the
                // watch set (synthetic RVAs, table order only).
                entry(
                    10,
                    &["BinkStartAsyncThread"],
                    ExportTarget::ExportRva(0xaa60),
                ),
                entry(
                    11,
                    &["BinkSetOSFileCallbacks"],
                    ExportTarget::ExportRva(0x4a60),
                ),
                entry(12, &["BinkNextFrame"], ExportTarget::ExportRva(0x42d0)),
                entry(13, &["BinkClose"], ExportTarget::ExportRva(0x2400)),
            ],
        };
        let rvas = bink_watch_rvas(Some(&table), 0x2ac1c);
        let mut got = rvas.clone();
        got.sort_unstable();
        let mut want = vec![
            0x2ac1cu32, 0x2ed0, 0x3140, 0x2400, 0x42d0, 0x4470, 0x4710, 0x48e0, 0x4a60, 0xa660,
            0xa890, 0xaa60,
        ];
        want.sort_unstable();
        assert_eq!(got, want);
        // No entry point (zero RVA) watches nothing extra; no table at all
        // still watches the entry point alone.
        assert!(!bink_watch_rvas(Some(&table), 0).contains(&0x2ac1c));
        assert_eq!(bink_watch_rvas(None, 0x2ac1c), [0x2ac1c]);

        // Registration lands at base + RVA in the DBT set only: the
        // mirrored real-open registry (open entries) stays untouched, so
        // per-frame hits cannot inflate the open counter. Unique base so
        // parallel tests registering other RIPs cannot collide.
        const BASE: u64 = 0xb170_0000;
        register_bink_watch_rips(BASE, &rvas);
        for rva in &want {
            let rip = BASE + u64::from(*rva);
            assert!(
                crate::dbt::watch_rip_registered(rip),
                "watched Bink RVA {rva:#x} not registered at mapped base {rip:#x}"
            );
            assert!(
                !bink_real_open_watch_rip_registered(rip),
                "non-open watch {rip:#x} leaked into the real-open mirror"
            );
        }
    }

    #[test]
    fn admitted_bink_image_registers_bink_open_watch_rip() {
        let services = ImportRegistry::new();
        let image = build_image("Bink2Scarlett.dll", &["BinkOpen"]);
        let graph = ModuleGraph::build(&[PackageModule {
            file_name: "Bink2Scarlett.dll",
            bytes: &image,
        }])
        .expect("synthetic image parses");
        assert_eq!(
            bink_open_scan(graph.modules()[0].exports.as_ref()).1,
            [CODE_RVA]
        );

        let mut store = ProvisionedModuleStore::new();
        store
            .insert_runtime_image("Bink2Scarlett.dll".to_owned(), image, &services)
            .expect("identity-checked guest Bink image admission");
        // The synthetic builder writes no preferred base, so the sole
        // `BinkOpen` export (at `CODE_RVA`) is registered at `CODE_RVA`.
        assert!(crate::dbt::watch_rip_registered(u64::from(CODE_RVA)));
    }

    #[test]
    fn package_startup_registers_bink_open_watch_at_actual_base_off_preferred() {
        // Preferred base outside the startup arena below, so the layout
        // planner must fall back to an arena base; the watch must be
        // registered at that actual base, not the preferred one.
        const PREFERRED_BASE: u64 = 0x7_0000_0000;
        let mut bink = build_image("Bink2Scarlett.dll", &["BinkOpen"]);
        // PE32+ ImageBase (optional header + 24), and a DllMain returning
        // TRUE (`mov eax, 1; ret`) at the .text entry (CODE_RVA, whose
        // raw file offset is 0x200 in the synthetic builder).
        bink[OPTIONAL + 24..OPTIONAL + 32].copy_from_slice(&PREFERRED_BASE.to_le_bytes());
        bink[0x200..0x206].copy_from_slice(&[0xb8, 1, 0, 0, 0, 0xc3]);

        let consumer: &[u8] = include_bytes!("../../../fixtures/pe/multidll/multidll-consumer.exe");
        let chain: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_chain.dll");
        let math: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll");
        let package = [
            PackageModule {
                file_name: "multidll-consumer.exe",
                bytes: consumer,
            },
            PackageModule {
                file_name: "xenora_chain.dll",
                bytes: chain,
            },
            PackageModule {
                file_name: "xenora_math.dll",
                bytes: math,
            },
            PackageModule {
                file_name: "Bink2Scarlett.dll",
                bytes: &bink,
            },
        ];
        let layout = crate::package::PackageStartupLayout {
            arena: crate::module_layout::ModuleLayoutArena {
                base: 0x1_0000_0000,
                size: 0x1000_0000,
            },
            stack_top: 0x2_0001_0000,
            thread_tls_base: 0x3_0000_0000,
        };
        let state = std::sync::Arc::new(crate::services::ServicesState::new(std::sync::Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut registry = ImportRegistry::new();
        crate::services::register_standard_services(&mut registry, std::sync::Arc::clone(&state));
        let result =
            crate::package::run_package_startup(&package, layout, 0, registry, 2_000_000, None)
                .expect("package with synthetic Bink DLL starts");
        assert_eq!(
            result.execution.exit_reason,
            crate::cpu::ExitReason::ProcessExit(70)
        );

        let bink_module = result
            .diagnostics
            .modules
            .iter()
            .find(|module| module.file_name == "Bink2Scarlett.dll")
            .expect("Bink module report");
        assert_ne!(bink_module.base, PREFERRED_BASE);
        let rip = bink_module.base + u64::from(CODE_RVA);
        assert!(
            crate::dbt::watch_rip_registered(rip),
            "BinkOpen watch not registered at actual base {rip:#x}"
        );
        assert!(bink_real_open_watch_rip_registered(rip));
        assert!(
            !crate::dbt::watch_rip_registered(PREFERRED_BASE + u64::from(CODE_RVA)),
            "BinkOpen watch registered at preferred base instead of actual base"
        );
    }

    #[test]
    fn bink_real_open_hit_counter_counts_only_registered_rips() {
        let _guard = BINK_HITS_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Unique base so parallel tests registering other RIPs (and the
        // process-global counter) cannot perturb the deltas.
        let rip = 0xb160_0000u64 + u64::from(CODE_RVA);
        register_bink_open_watch_rips(0xb160_0000, &[CODE_RVA]);
        assert!(bink_real_open_watch_rip_registered(rip));
        assert!(crate::dbt::watch_rip_registered(rip));

        let before = bink_real_open_hits();
        assert!(note_bink_real_open_hit(rip));
        assert!(note_bink_real_open_hit(rip));
        assert_eq!(bink_real_open_hits(), before + 2);

        // An unregistered RIP is not a real-path BinkOpen entry.
        assert!(!note_bink_real_open_hit(rip + 0x1000));
        assert_eq!(bink_real_open_hits(), before + 2);
    }

    /// Import census for the real title `Bink2Scarlett.dll` (255,488 bytes,
    /// 74 exports, entry RVA 0x2ac1c): its ordinary import table has 60
    /// slots across 20 modules and no delay imports. Package startup and
    /// runtime-load preparation refuse the whole load when any slot is
    /// unresolved or an explicit stub, so every slot below must resolve in
    /// the standard registry through `binding_key` (the same lookup
    /// `package::resolve_service` uses after the package graph misses) —
    /// including `XAudio2_9.dll!Ordinal#1`, the DLL's only ordinal import,
    /// which must land on the `XAudio2Create` handler. A slot that flips to
    /// missing or stub fails here with the full census printed, before a
    /// guest run can fault on an unbound IAT entry inside `DllMain` or
    /// `BinkOpenWithOptions`.
    #[test]
    fn bink_import_census_resolves_in_standard_registry() {
        use crate::import_table::ImportName;

        fn named(symbol: &str) -> ImportName {
            ImportName::Name(symbol.to_owned())
        }
        let census: [(&str, ImportName); 60] = [
            ("VCRUNTIME140.dll", named("memcpy")),
            ("VCRUNTIME140.dll", named("memmove")),
            ("VCRUNTIME140.dll", named("memset")),
            ("VCRUNTIME140.dll", named("__std_type_info_destroy_list")),
            ("VCRUNTIME140.dll", named("__C_specific_handler")),
            (
                "api-ms-win-crt-runtime-l1-1-0.dll",
                named("_configure_narrow_argv"),
            ),
            (
                "api-ms-win-crt-runtime-l1-1-0.dll",
                named("_initialize_narrow_environment"),
            ),
            ("api-ms-win-crt-runtime-l1-1-0.dll", named("_initterm")),
            ("api-ms-win-crt-runtime-l1-1-0.dll", named("_cexit")),
            ("api-ms-win-crt-runtime-l1-1-0.dll", named("_initterm_e")),
            (
                "api-ms-win-crt-runtime-l1-1-0.dll",
                named("_seh_filter_dll"),
            ),
            (
                "api-ms-win-crt-runtime-l1-1-0.dll",
                named("_execute_onexit_table"),
            ),
            (
                "api-ms-win-crt-runtime-l1-1-0.dll",
                named("_initialize_onexit_table"),
            ),
            ("xmem.dll", named("XMemFree")),
            ("xmem.dll", named("XMemAlloc")),
            ("api-ms-win-core-file-l1-1-0.dll", named("GetFileSizeEx")),
            ("api-ms-win-core-file-l1-1-0.dll", named("SetFilePointerEx")),
            ("api-ms-win-core-file-l1-1-0.dll", named("ReadFile")),
            ("api-ms-win-core-file-l1-2-0.dll", named("CreateFile2")),
            ("api-ms-win-core-handle-l1-1-0.dll", named("CloseHandle")),
            (
                "api-ms-win-core-profile-l1-1-0.dll",
                named("QueryPerformanceCounter"),
            ),
            (
                "api-ms-win-core-profile-l1-1-0.dll",
                named("QueryPerformanceFrequency"),
            ),
            (
                "api-ms-win-core-synch-l1-2-0.dll",
                named("SleepConditionVariableCS"),
            ),
            (
                "api-ms-win-core-synch-l1-2-0.dll",
                named("InitializeConditionVariable"),
            ),
            (
                "api-ms-win-core-synch-l1-2-0.dll",
                named("WakeAllConditionVariable"),
            ),
            ("api-ms-win-core-synch-l1-2-0.dll", named("Sleep")),
            (
                "api-ms-win-core-synch-l1-2-0.dll",
                named("WakeConditionVariable"),
            ),
            ("api-ms-win-core-com-l1-1-0.dll", named("CoTaskMemFree")),
            ("api-ms-win-core-com-l1-1-0.dll", named("PropVariantClear")),
            ("api-ms-win-core-com-l1-1-0.dll", named("CoCreateInstance")),
            ("XAudio2_9.dll", ImportName::Ordinal(1)),
            (
                "api-ms-win-core-errorhandling-l1-1-0.dll",
                named("SetUnhandledExceptionFilter"),
            ),
            (
                "api-ms-win-core-errorhandling-l1-1-0.dll",
                named("RaiseException"),
            ),
            (
                "api-ms-win-core-errorhandling-l1-1-0.dll",
                named("GetLastError"),
            ),
            (
                "api-ms-win-core-errorhandling-l1-1-0.dll",
                named("UnhandledExceptionFilter"),
            ),
            (
                "api-ms-win-core-errorhandling-l1-1-1.dll",
                named("RemoveVectoredExceptionHandler"),
            ),
            (
                "api-ms-win-core-errorhandling-l1-1-1.dll",
                named("AddVectoredExceptionHandler"),
            ),
            (
                "api-ms-win-core-synch-l1-1-0.dll",
                named("LeaveCriticalSection"),
            ),
            (
                "api-ms-win-core-synch-l1-1-0.dll",
                named("EnterCriticalSection"),
            ),
            (
                "api-ms-win-core-synch-l1-1-0.dll",
                named("WaitForSingleObject"),
            ),
            (
                "api-ms-win-core-synch-l1-1-0.dll",
                named("InitializeCriticalSection"),
            ),
            (
                "api-ms-win-core-synch-l1-1-0.dll",
                named("DeleteCriticalSection"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("TerminateProcess"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("GetCurrentProcess"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("GetCurrentProcessId"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("SetThreadPriority"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("ResumeThread"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("GetThreadPriority"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("CreateThread"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("GetCurrentThreadId"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                named("GetCurrentThread"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-1.dll",
                named("SetThreadIdealProcessorEx"),
            ),
            (
                "api-ms-win-core-processthreads-l1-1-1.dll",
                named("IsProcessorFeaturePresent"),
            ),
            (
                "api-ms-win-core-processtopology-obsolete-l1-1-0.dll",
                named("SetThreadAffinityMask"),
            ),
            (
                "api-ms-win-core-sysinfo-l1-1-0.dll",
                named("GetSystemTimeAsFileTime"),
            ),
            (
                "api-ms-win-core-rtlsupport-l1-1-0.dll",
                named("RtlVirtualUnwind"),
            ),
            (
                "api-ms-win-core-rtlsupport-l1-1-0.dll",
                named("RtlLookupFunctionEntry"),
            ),
            (
                "api-ms-win-core-rtlsupport-l1-1-0.dll",
                named("RtlCaptureContext"),
            ),
            (
                "api-ms-win-core-interlocked-l1-1-0.dll",
                named("InitializeSListHead"),
            ),
            (
                "api-ms-win-core-debug-l1-1-0.dll",
                named("IsDebuggerPresent"),
            ),
        ];
        assert_eq!(census.len(), 60);

        let state = std::sync::Arc::new(crate::services::ServicesState::new(std::sync::Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut registry = ImportRegistry::new();
        crate::services::register_standard_services(&mut registry, std::sync::Arc::clone(&state));

        let mut failures = Vec::new();
        for (module, symbol) in &census {
            match registry.binding_key(module, symbol) {
                Some(descriptor) => {
                    eprintln!(
                        "[bink-census] {module}!{symbol} -> {}!{} status={} data={}",
                        descriptor.module,
                        descriptor.symbol,
                        descriptor.status.as_str(),
                        descriptor.data_import,
                    );
                    if descriptor.status == crate::imports::ServiceStatus::Stub {
                        failures.push(format!("{module}!{symbol} is an explicit stub"));
                    }
                    if descriptor.data_import {
                        failures.push(format!("{module}!{symbol} resolved as data import"));
                    }
                    if *module == "XAudio2_9.dll" {
                        assert_eq!(
                            (descriptor.module.as_str(), descriptor.symbol.as_str()),
                            ("xaudio2_9.dll", "XAudio2Create"),
                            "XAudio2_9 ordinal 1 must resolve to XAudio2Create"
                        );
                    }
                }
                None => failures.push(format!("{module}!{symbol} missing")),
            }
        }
        assert!(
            failures.is_empty(),
            "Bink2Scarlett.dll import census failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn bink_binding_log_lines_name_the_winner() {
        let _guard = BINK_HITS_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            bink_binding_real_log_line(&["BinkOpen", "BinkOpenWithOptions"]),
            format!(
                "[bink-binding] winner=real-image \
                 module=bink2scarlett.dll exports=BinkOpen,BinkOpenWithOptions \
                 real_open_hits={}",
                bink_real_open_hits()
            )
        );
        assert_eq!(
            bink_binding_fixture_log_line("no-real-image-beside-exe"),
            format!(
                "[bink-binding] winner=fixture module=bink2scarlett.dll \
                 reason=no-real-image-beside-exe real_open_hits={}",
                bink_real_open_hits()
            )
        );
    }

    #[test]
    fn bink_binding_is_logged_once_and_real_admission_suppresses_fixture() {
        let services = ImportRegistry::new();
        let store = ProvisionedModuleStore::new();
        store.note_bink_binding_fixture_fallback(BINK_REAL_MODULE, "no-beside-exe-dir");
        assert!(store.bink_binding_logged.load(Ordering::Relaxed));
        // Second outcome for the same store family does not relog (flag
        // already set), and non-Bink names never log.
        store.note_bink_binding_real(&["BinkOpen"]);
        let other = ProvisionedModuleStore::new();
        other.note_bink_binding_fixture_fallback("other.dll", "no-beside-exe-dir");
        assert!(!other.bink_binding_logged.load(Ordering::Relaxed));

        // A real admission binds the module to the image, so a later
        // fixture fallback note is a no-op (flag set by admission).
        let mut real = ProvisionedModuleStore::new();
        real.insert_runtime_image(
            "Bink2Scarlett.dll".to_owned(),
            build_image("Bink2Scarlett.dll", &["BinkOpen"]),
            &services,
        )
        .expect("identity-checked guest Bink image admission");
        assert!(real.bink_binding_logged.load(Ordering::Relaxed));
    }

    #[test]
    fn beside_exe_bink_absence_logs_fixture_binding() {
        let dir =
            std::env::temp_dir().join(format!("xenora-bink-fixture-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture directory");

        let mut store = ProvisionedModuleStore::new();
        store.set_beside_exe_dir(&dir);
        let admitted = store
            .admit_beside_exe(BINK_REAL_MODULE, |_| false)
            .expect("beside-executable absence is not an error");
        assert!(!admitted);
        assert_eq!(store.bink_real_admissions(), 0);
        assert!(store.bink_binding_logged.load(Ordering::Relaxed));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_bink_or_openless_images_do_not_count_as_real_bink() {
        let services = ImportRegistry::new();
        let mut store = ProvisionedModuleStore::new();

        // A BinkOpen export under another module name is not the real DLL.
        store
            .insert_runtime_image(
                "Other.dll".to_owned(),
                build_image("Other.dll", &["BinkOpen"]),
                &services,
            )
            .expect("ordinary runtime image admission");
        // The real file name without a BinkOpen export is not it either.
        store
            .insert_runtime_image(
                "Bink2Scarlett.dll".to_owned(),
                build_image("Bink2Scarlett.dll", &["BinkClose"]),
                &services,
            )
            .expect("identity-checked runtime image admission");

        assert_eq!(store.bink_real_admissions(), 0);
    }

    #[test]
    fn beside_exe_guest_bink_admission_counts_as_real_bink() {
        let dir =
            std::env::temp_dir().join(format!("xenora-bink-real-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture directory");
        std::fs::write(
            dir.join("Bink2Scarlett.dll"),
            build_image("Bink2Scarlett.dll", &["BinkOpenWithOptions"]),
        )
        .expect("fixture image");

        let mut store = ProvisionedModuleStore::new();
        store.set_beside_exe_dir(&dir);
        let admitted = store
            .admit_beside_exe(BINK_REAL_MODULE, |_| false)
            .expect("beside-executable admission succeeds");
        assert!(admitted);
        assert_eq!(store.bink_real_admissions(), 1);
        // Clones share the counter, as the LoadLibrary path clones the store.
        assert_eq!(store.clone().bink_real_admissions(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn beside_exe_absence_is_memoized_until_the_directory_changes() {
        let dir = std::env::temp_dir().join(format!(
            "xenora-beside-miss-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let other = dir.with_extension("other");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&dir).expect("fixture directory");
        std::fs::create_dir_all(&other).expect("other fixture directory");

        let mut store = ProvisionedModuleStore::new();
        store.set_beside_exe_dir(&dir);
        // Absent on the first probe: checked once and memoized.
        assert!(
            !store
                .admit_beside_exe("later.dll", |_| false)
                .expect("absent beside-executable name is not an error")
        );
        assert!(store.beside_exe_miss_known("later.dll"));

        // The memo is shared with clones, as the per-`LoadLibrary`
        // clone in the runtime path relies on.
        let mut clone = store.clone();
        assert!(clone.beside_exe_miss_known("LATER.DLL"));

        // A file appearing afterwards is not seen while the same
        // directory stays recorded, even on the clone.
        std::fs::write(dir.join("later.dll"), build_image("later.dll", &["Later"]))
            .expect("fixture image");
        assert!(
            !clone
                .admit_beside_exe("later.dll", |_| false)
                .expect("memoized absence is not an error")
        );

        // Re-setting the same directory keeps the memo; changing it
        // clears it, and the now-checked name is admitted.
        clone.set_beside_exe_dir(&dir);
        assert!(clone.beside_exe_miss_known("later.dll"));
        clone.set_beside_exe_dir(&other);
        assert!(!clone.beside_exe_miss_known("later.dll"));
        clone.set_beside_exe_dir(&dir);
        assert!(
            clone
                .admit_beside_exe("later.dll", |_| false)
                .expect("beside-executable admission succeeds after dir change")
        );
        assert!(clone.get("later.dll").is_some());
        assert!(!clone.beside_exe_miss_known("later.dll"));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn beside_exe_listing_snapshot_serves_distinct_probes_until_dir_changes() {
        let dir = std::env::temp_dir().join(format!(
            "xenora-beside-listing-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let other = dir.with_extension("other");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&dir).expect("fixture directory");
        std::fs::create_dir_all(&other).expect("other fixture directory");
        // Mixed case on disk, probed by distinct lowercase names: the
        // first probe builds the listing snapshot, later distinct probes
        // are answered from it without rescanning the directory.
        std::fs::write(dir.join("Later.DLL"), build_image("Later.DLL", &["Later"]))
            .expect("fixture image");
        std::fs::write(dir.join("Other.dll"), build_image("Other.dll", &["Other"]))
            .expect("fixture image");

        let mut store = ProvisionedModuleStore::new();
        store.set_beside_exe_dir(&dir);
        assert!(
            !store
                .admit_beside_exe("absent.dll", |_| false)
                .expect("absent beside-executable name is not an error")
        );
        assert!(store.beside_exe_listing_lock().is_some());
        assert!(
            store
                .admit_beside_exe("later.dll", |_| false)
                .expect("mixed-case beside-executable admission succeeds")
        );
        assert!(
            store
                .admit_beside_exe("other.dll", |_| false)
                .expect("distinct-name admission succeeds from the snapshot")
        );
        assert!(store.get("later.dll").is_some());
        assert!(store.get("other.dll").is_some());

        // A file appearing after the snapshot is not seen while the same
        // directory stays recorded; changing the directory clears the
        // snapshot (and the miss memo), after which it is admitted.
        std::fs::write(dir.join("third.dll"), build_image("third.dll", &["Third"]))
            .expect("fixture image");
        assert!(
            !store
                .admit_beside_exe("third.dll", |_| false)
                .expect("snapshotted absence is not an error")
        );
        store.set_beside_exe_dir(&other);
        assert!(store.beside_exe_listing_lock().is_none());
        store.set_beside_exe_dir(&dir);
        assert!(
            store
                .admit_beside_exe("third.dll", |_| false)
                .expect("beside-executable admission succeeds after dir change")
        );
        assert!(store.get("third.dll").is_some());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }
}
