// SPDX-License-Identifier: GPL-3.0-or-later

//! Coordination policy for Xenora's user-data files.
//!
//! Apple's `NSFileCoordinator` is a *cooperative* protocol: it serialises
//! access between processes that opt in and talks to the system's document
//! providers (`NSFilePresenter`, iCloud Drive and File Provider extensions).
//! It is not a lock and it does not exclude a process that never
//! coordinates. `flock` is the mirror image: it excludes every cooperating
//! Xenora process but is invisible to Finder, iCloud Drive and other apps.
//! The two compose, they do not replace each other.
//!
//! Reference: <https://developer.apple.com/documentation/foundation/nsfilecoordinator>
//! and `Foundation/NSFileCoordinator.h` in the macOS SDK.
//!
//! # Verdict: where coordination matters, and where the advisory lock is enough
//!
//! Coordinate (user-visible documents):
//!
//! - Saves, achievements, `config.json`, `state.json` and `game.json` under
//!   `~/Documents/Xenora` (`crates/userdata/src/paths.rs:77`): Finder, a text
//!   editor, a backup tool or iCloud Drive may present those files. If
//!   "Desktop & Documents Folders" sync is enabled, that tree is managed by
//!   iCloud Drive and a coordinated read can block on download, which is
//!   exactly what the bounded timeout below is for.
//! - User-supplied backup and restore paths in the `xenora saves` commands
//!   (`crates/cli/src/saves.rs:106`): the user can point `--file` at any
//!   document they own.
//!
//! Advisory lock only (private data):
//!
//! - `~/Library/Application Support/Xenora/config.json`
//!   (`crates/userdata/src/paths.rs:78`), the cache tree and the `.locks/`
//!   directory: no other application presents them. Coordinating a lock file
//!   is pointless and invites deadlock, so `.locks` is classified
//!   [`Location::Elsewhere`].
//! - Xenora-to-Xenora exclusion always stays with `FileLock`
//!   (`crates/userdata/src/lock.rs:29`, used at
//!   `crates/userdata/src/identity.rs:1071` and
//!   `crates/userdata/src/achievements.rs:946`): coordination only excludes
//!   participants.
//! - The fallback when coordination is denied, unavailable or too slow.
//!
//! Atomic replacement (`crates/userdata/src/atomic.rs:21`) already keeps a
//! lock-free reader on a complete file, so coordination buys interoperability,
//! not reader safety.
//!
//! # Ordering
//!
//! When both are used, take coordination first and the flock *inside* the
//! accessor, then release the flock before returning from the accessor. Every
//! Xenora process must use that order; taking the flock first would deadlock
//! against a process that already coordinates the same file.
//!
//! # What is implemented here
//!
//! This module is the CPU-testable policy and operation model: which access
//! intent maps to which `NSFileCoordinator` options, which locations need
//! coordination, the bounded wait and the fallback decision. The actual
//! `NSFileCoordinator` call lives behind [`PlatformCoordinator`] in the
//! `platform` submodule and is not bound yet (see its comment for why and
//! what it needs).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default bounded wait for platform coordination.
///
/// Deliberately shorter than the 2 s flock timeout
/// (`crates/userdata/src/lock.rs:17`): a frame or a save must not stall on a
/// document that another application is holding open. On expiry the policy
/// falls back to the advisory lock, which still serialises Xenora's own
/// writers.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(250);

/// How Xenora intends to touch one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessIntent {
    /// Read the item, optionally as a snapshot.
    Read(ReadIntent),
    /// Change the item's contents, metadata or existence.
    Write(WriteIntent),
}

impl AccessIntent {
    /// A plain read: waits for other presenters to save their changes first.
    pub fn read() -> Self {
        Self::Read(ReadIntent::default())
    }

    /// A read that does not ask other presenters to save first.
    pub fn read_snapshot() -> Self {
        Self::Read(ReadIntent {
            without_changes: true,
            immediately_available_metadata_only: false,
        })
    }

    pub fn is_write(self) -> bool {
        matches!(self, Self::Write(_))
    }

    /// Whether the coordinator asks other presenters to save their changes.
    ///
    /// From `NSFileCoordinator.h`: a coordinated read does this unless
    /// `NSFileCoordinatorReadingWithoutChanges` is given, and a coordinated
    /// write only for `NSFileCoordinatorWritingForMerging`.
    pub fn requests_presenter_save(self) -> bool {
        match self {
            Self::Read(read) => !read.without_changes,
            Self::Write(write) => write == WriteIntent::Merging,
        }
    }

    /// Whether the coordinator waits for accessors of contained items.
    ///
    /// From `NSFileCoordinator.h`: only writing a directory with the
    /// deleting, moving or replacing option does this.
    pub fn needs_contained_item_quiescence(self) -> bool {
        matches!(
            self,
            Self::Write(WriteIntent::Delete | WriteIntent::Move | WriteIntent::Replace)
        )
    }

    /// Whether presenters are told the item will disappear.
    ///
    /// From `NSFileCoordinator.h`: the deleting and replacing options send
    /// `-accommodatePresentedItemDeletionWithCompletionHandler:`.
    pub fn announces_deletion(self) -> bool {
        matches!(
            self,
            Self::Write(WriteIntent::Delete | WriteIntent::Replace)
        )
    }
}

/// Options for a coordinated read (`NSFileCoordinatorReadingOptions`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadIntent {
    /// Do not wait for other presenters to save. Use only for a snapshot
    /// whose staleness is acceptable.
    pub without_changes: bool,
    /// Ask for metadata that is already local instead of waiting for a
    /// download (iCloud Drive). Contents read afterwards may be incomplete.
    pub immediately_available_metadata_only: bool,
}

impl ReadIntent {
    /// `NSFileCoordinatorReadingWithoutChanges`.
    pub const WITHOUT_CHANGES: usize = 1 << 0;
    /// `NSFileCoordinatorReadingImmediatelyAvailableMetadataOnly`.
    pub const IMMEDIATELY_AVAILABLE_METADATA_ONLY: usize = 1 << 2;

    /// The `NSFileCoordinatorReadingOptions` value for this intent.
    pub fn options(self) -> usize {
        let mut bits = 0;
        if self.without_changes {
            bits |= Self::WITHOUT_CHANGES;
        }
        if self.immediately_available_metadata_only {
            bits |= Self::IMMEDIATELY_AVAILABLE_METADATA_ONLY;
        }
        bits
    }
}

/// Options for a coordinated write (`NSFileCoordinatorWritingOptions`).
///
/// The header requires at most one of these constants per write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WriteIntent {
    /// Update an existing item in place (no writing option).
    #[default]
    Update,
    /// The item is replaced by a different item.
    Replace,
    /// The item is deleted.
    Delete,
    /// The item is moved or renamed.
    Move,
    /// Save pending presenter changes before writing.
    Merging,
    /// Only metadata changes; contents are untouched.
    MetadataOnly,
}

impl WriteIntent {
    /// `NSFileCoordinatorWritingForDeleting`.
    pub const FOR_DELETING: usize = 1 << 0;
    /// `NSFileCoordinatorWritingForMoving`.
    pub const FOR_MOVING: usize = 1 << 1;
    /// `NSFileCoordinatorWritingForMerging`.
    pub const FOR_MERGING: usize = 1 << 2;
    /// `NSFileCoordinatorWritingForReplacing`.
    pub const FOR_REPLACING: usize = 1 << 3;
    /// `NSFileCoordinatorWritingContentIndependentMetadataOnly`.
    pub const CONTENT_INDEPENDENT_METADATA_ONLY: usize = 1 << 4;

    /// The `NSFileCoordinatorWritingOptions` value for this intent.
    pub fn options(self) -> usize {
        match self {
            Self::Update => 0,
            Self::Delete => Self::FOR_DELETING,
            Self::Move => Self::FOR_MOVING,
            Self::Merging => Self::FOR_MERGING,
            Self::Replace => Self::FOR_REPLACING,
            Self::MetadataOnly => Self::CONTENT_INDEPENDENT_METADATA_ONLY,
        }
    }
}

/// What to do when coordination does not complete within the timeout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Fallback {
    /// Continue under Xenora's own advisory lock.
    #[default]
    AdvisoryLock,
    /// Do not touch the file at all.
    Fail,
}

/// The bounded wait and the fallback for one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoordinationPolicy {
    pub timeout: Duration,
    pub fallback: Fallback,
}

impl Default for CoordinationPolicy {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            fallback: Fallback::AdvisoryLock,
        }
    }
}

/// Where an item lives, which decides whether coordination is meaningful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// A user-visible document tree, `~/Documents/Xenora` by default.
    UserDocuments,
    /// Private application support, `~/Library/Application Support/Xenora`.
    ApplicationSupport,
    /// Anything else: lock files, caches, temporary test roots, or an
    /// environment override. A caller that overrides the root into a
    /// user-visible tree must classify it as [`Location::UserDocuments`]
    /// itself; this module cannot tell from the path alone.
    Elsewhere,
}

impl Location {
    /// Whether items here need platform coordination.
    pub fn needs_coordination(self) -> bool {
        matches!(self, Self::UserDocuments)
    }
}

/// One planned file access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    path: PathBuf,
    intent: AccessIntent,
    location: Location,
    policy: CoordinationPolicy,
}

impl Operation {
    pub fn new(path: impl Into<PathBuf>, intent: AccessIntent, location: Location) -> Self {
        Self {
            path: path.into(),
            intent,
            location,
            policy: CoordinationPolicy::default(),
        }
    }

    pub fn with_policy(mut self, policy: CoordinationPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn intent(&self) -> AccessIntent {
        self.intent
    }

    pub fn location(&self) -> Location {
        self.location
    }

    pub fn policy(&self) -> CoordinationPolicy {
        self.policy
    }

    /// Decide how this access should be serialised.
    ///
    /// A path that is not a named absolute path is refused: a coordinated URL
    /// must identify one item, and every user-data path is absolute
    /// (`crates/userdata/src/paths.rs:171`).
    pub fn plan(&self) -> Plan {
        let strategy = if !self.path.is_absolute() || self.path.file_name().is_none() {
            Strategy::Refuse
        } else if self.location.needs_coordination() {
            Strategy::Coordinate
        } else {
            Strategy::AdvisoryLock
        };
        Plan {
            strategy,
            timeout: self.policy.timeout,
            fallback: self.policy.fallback,
        }
    }
}

/// How to serialise one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// Wait for `NSFileCoordinator`, then continue.
    Coordinate,
    /// Take the `flock`-style lock in `xenora-userdata` and continue.
    AdvisoryLock,
    /// Leave the item untouched.
    Refuse,
}

/// The decision for one [`Operation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    strategy: Strategy,
    timeout: Duration,
    fallback: Fallback,
}

impl Plan {
    pub fn strategy(self) -> Strategy {
        self.strategy
    }

    pub fn timeout(self) -> Duration {
        self.timeout
    }

    pub fn fallback(self) -> Fallback {
        self.fallback
    }

    /// The strategy to use after coordination did not complete in time.
    ///
    /// A denied coordination is not automatically retried under the flock;
    /// the platform layer reports that separately as
    /// [`CoordinationError::Denied`].
    pub fn after_timeout(self) -> Strategy {
        match (self.strategy, self.fallback) {
            (Strategy::Coordinate, Fallback::AdvisoryLock) => Strategy::AdvisoryLock,
            (Strategy::Coordinate, Fallback::Fail) => Strategy::Refuse,
            (other, _) => other,
        }
    }
}

/// The platform layer: the only place that talks to `NSFileCoordinator`.
///
/// `access` runs the caller's file work while the coordination claim is held;
/// its `path` argument is the coordinator's possibly updated URL (the item may
/// have moved while waiting). The implementation must not return until
/// `access` has finished, and the caller must not use the item after the
/// accessor returns.
pub trait PlatformCoordinator {
    fn coordinate(
        &self,
        operation: &Operation,
        access: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<(), CoordinationError>;
}

/// Why coordination did not happen.
#[derive(Debug)]
pub enum CoordinationError {
    /// The platform has no coordinator, or this build did not bind it.
    Unavailable(&'static str),
    /// The bounded wait expired before the accessor could run.
    TimedOut,
    /// The coordinator or a presenter refused; mirrors `NSError`.
    Denied { domain: String, code: isize },
    /// The accessor itself failed.
    Access(io::Error),
}

impl CoordinationError {
    /// Whether the policy's fallback applies.
    ///
    /// Unavailability and timeout fall back; a denial does not, because it
    /// may mean the user or a presenter explicitly refused access.
    pub fn falls_back(&self) -> bool {
        matches!(self, Self::Unavailable(_) | Self::TimedOut)
    }
}

impl fmt::Display for CoordinationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(f, "file coordination unavailable: {reason}"),
            Self::TimedOut => f.write_str("file coordination timed out"),
            Self::Denied { domain, code } => {
                write!(f, "file coordination denied by {domain} ({code})")
            }
            Self::Access(error) => write!(f, "coordinated access failed: {error}"),
        }
    }
}

impl std::error::Error for CoordinationError {}

/// The process-wide coordinator selected for this platform.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCoordinator;

impl PlatformCoordinator for SystemCoordinator {
    fn coordinate(
        &self,
        operation: &Operation,
        access: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<(), CoordinationError> {
        platform::coordinate(operation, access)
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod platform {
    //! The macOS platform layer.
    //!
    //! The `NSFileCoordinator` call goes here and nowhere else. It is not
    //! bound yet: both the synchronous
    //! `-coordinateReadingItemAtURL:options:error:byAccessor:` family and
    //! `-coordinateAccessWithIntents:queue:byAccessor:` take an Objective-C
    //! block, and this crate enables neither `block2` nor the
    //! `objc2-foundation` `NSFileCoordinator` feature
    //! (`crates/cli/Cargo.toml:30`).
    //!
    //! The intended binding, once those are available:
    //!
    //! 1. Map [`Operation::intent`](super::Operation::intent) to
    //!    `NSFileAccessIntent.readingIntentWithURL:options:` or
    //!    `writingIntentWithURL:options:` using
    //!    [`ReadIntent::options`](super::ReadIntent::options) and
    //!    [`WriteIntent::options`](super::WriteIntent::options).
    //! 2. Call `-coordinateAccessWithIntents:queue:byAccessor:` on a private
    //!    `NSOperationQueue`, wait on a channel for at most
    //!    [`Plan::timeout`](super::Plan::timeout), and on expiry call
    //!    `-cancel` (the header: a pending call then returns
    //!    `NSUserCancelledError`; a call whose accessor already started is not
    //!    interrupted, so the wait must continue until the accessor signals).
    //! 3. Run `access` with the intent's `URL` inside the accessor, then
    //!    return.
    //!
    //! Until then, macOS reports [`CoordinationError::Unavailable`] and the
    //! caller uses the advisory lock, exactly as on other platforms.
    pub(super) fn coordinate(
        operation: &super::Operation,
        _access: &mut dyn FnMut(&std::path::Path) -> std::io::Result<()>,
    ) -> Result<(), super::CoordinationError> {
        let _ = operation;
        Err(super::CoordinationError::Unavailable(
            "NSFileCoordinator is not bound in this build",
        ))
    }
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
mod platform {
    //! Non-Apple platforms have no `NSFileCoordinator`; the advisory lock is
    //! the only cross-process serialisation.
    pub(super) fn coordinate(
        _operation: &super::Operation,
        _access: &mut dyn FnMut(&std::path::Path) -> std::io::Result<()>,
    ) -> Result<(), super::CoordinationError> {
        Err(super::CoordinationError::Unavailable(
            "file coordination is only available on macOS",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_bits_match_the_foundation_header() {
        assert_eq!(ReadIntent::default().options(), 0);
        let snapshot = ReadIntent {
            without_changes: true,
            immediately_available_metadata_only: true,
        };
        assert_eq!(
            snapshot.options(),
            ReadIntent::WITHOUT_CHANGES | ReadIntent::IMMEDIATELY_AVAILABLE_METADATA_ONLY
        );
        assert_eq!(WriteIntent::default().options(), 0);
        assert_eq!(WriteIntent::Delete.options(), WriteIntent::FOR_DELETING);
        assert_eq!(WriteIntent::Move.options(), WriteIntent::FOR_MOVING);
        assert_eq!(WriteIntent::Merging.options(), WriteIntent::FOR_MERGING);
        assert_eq!(WriteIntent::Replace.options(), WriteIntent::FOR_REPLACING);
        assert_eq!(
            WriteIntent::MetadataOnly.options(),
            WriteIntent::CONTENT_INDEPENDENT_METADATA_ONLY
        );
    }

    #[test]
    fn intent_semantics_follow_the_header() {
        assert!(AccessIntent::read().requests_presenter_save());
        assert!(!AccessIntent::read_snapshot().requests_presenter_save());
        assert!(AccessIntent::Write(WriteIntent::Merging).requests_presenter_save());
        assert!(!AccessIntent::Write(WriteIntent::Update).requests_presenter_save());

        for intent in [WriteIntent::Delete, WriteIntent::Move, WriteIntent::Replace] {
            assert!(
                AccessIntent::Write(intent).needs_contained_item_quiescence(),
                "{intent:?}"
            );
        }
        for intent in [
            WriteIntent::Update,
            WriteIntent::Merging,
            WriteIntent::MetadataOnly,
        ] {
            assert!(
                !AccessIntent::Write(intent).needs_contained_item_quiescence(),
                "{intent:?}"
            );
        }
        assert!(!AccessIntent::read().needs_contained_item_quiescence());

        assert!(AccessIntent::Write(WriteIntent::Delete).announces_deletion());
        assert!(AccessIntent::Write(WriteIntent::Replace).announces_deletion());
        assert!(!AccessIntent::Write(WriteIntent::Move).announces_deletion());
        assert!(!AccessIntent::read().announces_deletion());
    }

    #[test]
    fn documents_access_coordinates_then_falls_back_to_flock() {
        let operation = Operation::new(
            "/Users/example/Documents/Xenora/Grand-Theft-Auto-VI/achievements.json",
            AccessIntent::Write(WriteIntent::Replace),
            Location::UserDocuments,
        );
        let plan = operation.plan();
        assert_eq!(plan.strategy(), Strategy::Coordinate);
        assert_eq!(plan.timeout(), DEFAULT_TIMEOUT);
        assert_eq!(plan.fallback(), Fallback::AdvisoryLock);
        assert_eq!(plan.after_timeout(), Strategy::AdvisoryLock);

        let strict = operation.with_policy(CoordinationPolicy {
            timeout: Duration::from_millis(5),
            fallback: Fallback::Fail,
        });
        assert_eq!(strict.plan().after_timeout(), Strategy::Refuse);
    }

    #[test]
    fn private_support_and_lock_files_use_the_advisory_lock() {
        let support = Operation::new(
            "/Users/example/Library/Application Support/Xenora/config.json",
            AccessIntent::read(),
            Location::ApplicationSupport,
        );
        assert_eq!(support.plan().strategy(), Strategy::AdvisoryLock);
        assert_eq!(support.plan().after_timeout(), Strategy::AdvisoryLock);

        let lock = Operation::new(
            "/Users/example/Documents/Xenora/Grand-Theft-Auto-VI/.locks/state.lock",
            AccessIntent::Write(WriteIntent::Update),
            Location::Elsewhere,
        );
        assert_eq!(lock.plan().strategy(), Strategy::AdvisoryLock);
    }

    #[test]
    fn a_path_that_does_not_name_an_item_is_refused() {
        for path in ["relative/config.json", "", "/"] {
            let operation = Operation::new(path, AccessIntent::read(), Location::UserDocuments);
            assert_eq!(operation.plan().strategy(), Strategy::Refuse, "{path:?}");
            assert_eq!(operation.plan().after_timeout(), Strategy::Refuse);
        }
    }
}
