// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic local user-profile fixtures.
//!
//! This original host-side model is informed by public Microsoft XUser
//! documentation only in its separation of a session-local user identifier
//! from Xbox services identity and in its gamertag component vocabulary. It is
//! not the guest `xgameruntime` ABI and contains no real Microsoft account,
//! Xbox Live, UI, token, network or privilege capability.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub mod config;
mod guest;

pub use guest::{
    DEFAULT_GUEST_DISPLAY_NAME, GuestProfileStore, MAX_PROFILE_FILE_BYTES, MAX_PROFILE_KEYS,
    MAX_PROFILE_VALUE_BYTES, ProfileValue,
};

/// Maximum number of local fixture users in one directory.
pub const MAX_USERS: usize = 16;
/// Maximum bytes of one fixture key.
pub const MAX_FIXTURE_KEY_BYTES: usize = 64;
/// Maximum UTF-8 bytes of one modern or classic gamertag component.
pub const MAX_GAMERTAG_COMPONENT_BYTES: usize = 64;
/// Maximum bytes of one modern gamertag suffix.
pub const MAX_GAMERTAG_SUFFIX_BYTES: usize = 16;
/// Maximum bytes of a locale or region tag in this fixture model.
pub const MAX_LOCALE_BYTES: usize = 35;
/// Maximum live user handles derived from one directory.
pub const MAX_USER_HANDLES: usize = 256;

/// Errors reported by the deterministic profile model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileError {
    /// The fixture data violates a documented host bound.
    InvalidFixture(&'static str),
    /// The requested local user does not exist.
    NoSuchUser,
    /// A caller-provided output buffer is too small.
    InsufficientBuffer {
        /// Bytes required for the complete UTF-8 component.
        required: usize,
        /// Bytes supplied by the caller.
        capacity: usize,
    },
    /// The directory or user handle has been closed.
    HandleExpired,
    /// The bounded handle table is full.
    TooManyHandles,
    /// The requested capability is intentionally absent from this host model.
    Unsupported(&'static str),
    /// Persistent guest-profile storage is invalid, out of bounds or corrupt.
    InvalidStore(&'static str),
    /// Persistent guest-profile host I/O failed; only the kind is retained.
    Io(std::io::ErrorKind),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFixture(reason) => write!(f, "invalid local user fixture: {reason}"),
            Self::NoSuchUser => f.write_str("local user does not exist"),
            Self::InsufficientBuffer { required, capacity } => write!(
                f,
                "gamertag buffer has {capacity} bytes but {required} are required"
            ),
            Self::HandleExpired => f.write_str("profile directory or user handle has expired"),
            Self::TooManyHandles => f.write_str("local user handle limit reached"),
            Self::Unsupported(capability) => {
                write!(f, "unsupported profile capability: {capability}")
            }
            Self::InvalidStore(reason) => {
                write!(f, "invalid persistent guest profile: {reason}")
            }
            Self::Io(kind) => write!(f, "guest profile I/O error: {kind:?}"),
        }
    }
}
impl std::error::Error for ProfileError {}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, ProfileError>;

fn valid_fixture_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_FIXTURE_KEY_BYTES
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_component(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_GAMERTAG_COMPONENT_BYTES
        && text.chars().all(|character| !character.is_control())
}

fn valid_suffix(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_GAMERTAG_SUFFIX_BYTES
        && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_locale(text: &str) -> bool {
    (2..=MAX_LOCALE_BYTES).contains(&text.len())
        && text
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn valid_region(text: &str) -> bool {
    (text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_uppercase()))
        || (text.len() == 3 && text.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Immutable fixture data for one synthetic local user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalUserFixture {
    /// Stable fixture-local identity key. This is not an XUID or account ID.
    pub fixture_key: String,
    /// Modern gamertag component.
    pub modern_gamertag: String,
    /// Optional decimal suffix used by a unique modern gamertag.
    pub modern_suffix: Option<String>,
    /// Classic gamertag component.
    pub classic_gamertag: String,
    /// Fixture locale tag, normally a BCP-47-style tag such as `en-US`.
    pub locale: String,
    /// Fixture region: two uppercase ASCII letters or three digits.
    pub region: String,
}

impl LocalUserFixture {
    fn validate(&self) -> Result<()> {
        if !valid_fixture_key(&self.fixture_key) {
            return Err(ProfileError::InvalidFixture(
                "fixture key must be 1..=64 bytes of ASCII letters, digits, `_` or `-`",
            ));
        }
        if !valid_component(&self.modern_gamertag) {
            return Err(ProfileError::InvalidFixture(
                "modern gamertag must be non-empty bounded UTF-8 without control characters",
            ));
        }
        if !valid_component(&self.classic_gamertag) {
            return Err(ProfileError::InvalidFixture(
                "classic gamertag must be non-empty bounded UTF-8 without control characters",
            ));
        }
        if self
            .modern_suffix
            .as_deref()
            .is_some_and(|x| !valid_suffix(x))
        {
            return Err(ProfileError::InvalidFixture(
                "modern gamertag suffix must be at most 16 ASCII digits",
            ));
        }
        if !valid_locale(&self.locale) {
            return Err(ProfileError::InvalidFixture(
                "locale must be 2..=35 ASCII alphanumeric or hyphen bytes",
            ));
        }
        if !valid_region(&self.region) {
            return Err(ProfileError::InvalidFixture(
                "region must be two uppercase ASCII letters or three digits",
            ));
        }
        Ok(())
    }

    /// Deterministic local fixture used when no title-specific data is needed.
    pub fn default_fixture() -> Self {
        Self {
            fixture_key: "local-fixture-user".to_owned(),
            modern_gamertag: "XenoraLocal".to_owned(),
            modern_suffix: None,
            classic_gamertag: "XenoraLocal".to_owned(),
            locale: "en-US".to_owned(),
            region: "US".to_owned(),
        }
    }
}

/// Public gamertag components modelled after the documented vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamertagComponent {
    /// Modern gamertag without a suffix.
    Modern,
    /// Decimal suffix alone. It is empty when the fixture has no suffix.
    ModernSuffix,
    /// Modern gamertag plus `#suffix` when a suffix exists.
    UniqueModern,
    /// Classic gamertag.
    Classic,
}

/// Network-facing privilege names recognized only to fail explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privilege {
    /// Xbox Live authentication or sign-in elevation.
    XboxLiveAuthentication,
    /// Multiplayer participation.
    Multiplayer,
    /// Real-time communication.
    Communications,
    /// User-generated content sharing.
    UserGeneratedContent,
}

struct UserRecord {
    local_id: u64,
    fixture: LocalUserFixture,
}

struct DirectoryInner {
    users: Vec<UserRecord>,
    active: AtomicBool,
    open_handles: AtomicUsize,
}

impl DirectoryInner {
    fn active(&self) -> Result<()> {
        if self.active.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(ProfileError::HandleExpired)
        }
    }

    fn acquire_handle(&self) -> Result<()> {
        self.active()?;
        let mut count = self.open_handles.load(Ordering::SeqCst);
        loop {
            if count >= MAX_USER_HANDLES {
                return Err(ProfileError::TooManyHandles);
            }
            match self.open_handles.compare_exchange_weak(
                count,
                count + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => count = actual,
            }
        }
    }

    fn release_handle(&self) {
        self.open_handles.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One deterministic local-profile directory. A directory represents one host
/// game-session fixture; its local IDs must not be persisted across sessions.
pub struct LocalUserDirectory {
    inner: Arc<DirectoryInner>,
}

impl LocalUserDirectory {
    /// Builds a validated directory. User order defines deterministic local IDs
    /// beginning at one.
    pub fn new(users: Vec<LocalUserFixture>) -> Result<Self> {
        if users.is_empty() {
            return Err(ProfileError::InvalidFixture(
                "at least one local user is required",
            ));
        }
        if users.len() > MAX_USERS {
            return Err(ProfileError::InvalidFixture("too many local users"));
        }
        for (index, user) in users.iter().enumerate() {
            user.validate()?;
            if users[..index]
                .iter()
                .any(|prior| prior.fixture_key == user.fixture_key)
            {
                return Err(ProfileError::InvalidFixture("duplicate fixture key"));
            }
        }
        Ok(Self {
            inner: Arc::new(DirectoryInner {
                users: users
                    .into_iter()
                    .enumerate()
                    .map(|(index, fixture)| UserRecord {
                        local_id: index as u64 + 1,
                        fixture,
                    })
                    .collect(),
                active: AtomicBool::new(true),
                open_handles: AtomicUsize::new(0),
            }),
        })
    }

    /// Builds the deterministic one-user local fixture.
    pub fn with_default_fixture() -> Self {
        Self::new(vec![LocalUserFixture::default_fixture()]).unwrap()
    }

    /// Closes the directory and expires all handles derived from it.
    pub fn close(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
    }

    /// Lists the session-local IDs of fixture users in deterministic order.
    pub fn local_user_ids(&self) -> Result<Vec<u64>> {
        self.inner.active()?;
        Ok(self.inner.users.iter().map(|user| user.local_id).collect())
    }

    /// Opens a handle for a session-local user ID.
    pub fn user_handle(&self, local_id: u64) -> Result<UserHandle> {
        self.inner.active()?;
        let index = self
            .inner
            .users
            .iter()
            .position(|user| user.local_id == local_id)
            .ok_or(ProfileError::NoSuchUser)?;
        self.inner.acquire_handle()?;
        Ok(UserHandle {
            directory: Arc::clone(&self.inner),
            index,
            active: AtomicBool::new(true),
        })
    }

    /// UI-mediated user addition is intentionally unavailable.
    pub fn add_user_with_ui(&self) -> Result<UserHandle> {
        self.inner.active()?;
        Err(ProfileError::Unsupported("account-picker or sign-in UI"))
    }

    /// Xbox Live network authentication is intentionally unavailable.
    pub fn authenticate_with_xbox_live(&self) -> Result<()> {
        Err(ProfileError::Unsupported(
            "Xbox Live network authentication",
        ))
    }
}

/// A closeable handle to one fixture user.
pub struct UserHandle {
    directory: Arc<DirectoryInner>,
    index: usize,
    active: AtomicBool,
}

impl UserHandle {
    fn check_active(&self) -> Result<&UserRecord> {
        self.directory.active()?;
        if !self.active.load(Ordering::SeqCst) {
            return Err(ProfileError::HandleExpired);
        }
        Ok(&self.directory.users[self.index])
    }

    /// Closes this handle. Closing is idempotent.
    pub fn close(&self) {
        if self.active.swap(false, Ordering::SeqCst) {
            self.directory.release_handle();
        }
    }

    /// Duplicates the handle. Both handles refer to the same user and local ID.
    pub fn duplicate(&self) -> Result<Self> {
        self.check_active()?;
        self.directory.acquire_handle()?;
        Ok(Self {
            directory: Arc::clone(&self.directory),
            index: self.index,
            active: AtomicBool::new(true),
        })
    }

    /// Compares whether two live handles refer to the same user, matching the
    /// public handle-comparison concept without exposing handle addresses.
    pub fn same_user(&self, other: &Self) -> Result<bool> {
        let left = self.check_active()?;
        let right = other.check_active()?;
        Ok(Arc::ptr_eq(&self.directory, &other.directory) && left.local_id == right.local_id)
    }

    /// Returns the session-local ID. It is not stable across sessions.
    pub fn local_id(&self) -> Result<u64> {
        Ok(self.check_active()?.local_id)
    }

    /// Returns the synthetic fixture key. This is not an Xbox services XUID.
    pub fn fixture_key(&self) -> Result<String> {
        Ok(self.check_active()?.fixture.fixture_key.clone())
    }

    /// Returns the fixture locale tag.
    pub fn locale(&self) -> Result<String> {
        Ok(self.check_active()?.fixture.locale.clone())
    }

    /// Returns the fixture region tag.
    pub fn region(&self) -> Result<String> {
        Ok(self.check_active()?.fixture.region.clone())
    }

    fn gamertag(&self, component: GamertagComponent) -> Result<String> {
        let fixture = &self.check_active()?.fixture;
        Ok(match component {
            GamertagComponent::Modern => fixture.modern_gamertag.clone(),
            GamertagComponent::ModernSuffix => fixture.modern_suffix.clone().unwrap_or_default(),
            GamertagComponent::UniqueModern => match &fixture.modern_suffix {
                Some(suffix) if !suffix.is_empty() => {
                    format!("{}#{suffix}", fixture.modern_gamertag)
                }
                _ => fixture.modern_gamertag.clone(),
            },
            GamertagComponent::Classic => fixture.classic_gamertag.clone(),
        })
    }

    /// Returns the exact UTF-8 byte count required for a gamertag component.
    pub fn gamertag_required_bytes(&self, component: GamertagComponent) -> Result<usize> {
        Ok(self.gamertag(component)?.len())
    }

    /// Returns one gamertag component as UTF-8 text.
    pub fn gamertag_string(&self, component: GamertagComponent) -> Result<String> {
        self.gamertag(component)
    }

    /// Copies one UTF-8 gamertag component into `output`. Nothing is written
    /// when the buffer is too small. No terminator is added because this Rust
    /// API reports byte strings rather than the guest C ABI.
    pub fn copy_gamertag_utf8(
        &self,
        component: GamertagComponent,
        output: &mut [u8],
    ) -> Result<usize> {
        let text = self.gamertag(component)?;
        if output.len() < text.len() {
            return Err(ProfileError::InsufficientBuffer {
                required: text.len(),
                capacity: output.len(),
            });
        }
        output[..text.len()].copy_from_slice(text.as_bytes());
        Ok(text.len())
    }

    /// Network or UI privilege checks fail explicitly rather than fabricating
    /// consent, entitlement or enforcement capability.
    pub fn check_privilege(&self, privilege: Privilege) -> Result<()> {
        self.check_active()?;
        Err(ProfileError::Unsupported(match privilege {
            Privilege::XboxLiveAuthentication => "Xbox Live authentication privilege",
            Privilege::Multiplayer => "multiplayer privilege",
            Privilege::Communications => "communications privilege",
            Privilege::UserGeneratedContent => "user-generated-content privilege",
        }))
    }

    /// Authenticated Xbox services tokens are intentionally unavailable.
    pub fn xbox_live_token(&self) -> Result<Vec<u8>> {
        self.check_active()?;
        Err(ProfileError::Unsupported("Xbox Live authentication token"))
    }

    /// UI-based account issue resolution is intentionally unavailable.
    pub fn resolve_issue_with_ui(&self) -> Result<()> {
        self.check_active()?;
        Err(ProfileError::Unsupported("account issue resolution UI"))
    }
}

impl Drop for UserHandle {
    fn drop(&mut self) {
        self.close();
    }
}
