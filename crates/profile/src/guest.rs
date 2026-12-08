// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent local guest profile with bounded settings and preferences.
//!
//! This original host-side model stores one guest profile per dedicated host
//! directory. A profile is a bounded UTF-8 display name plus a bounded set of
//! typed settings and preferences, serialized as one original
//! integrity-checked file and replaced atomically on save. It is not the
//! guest `XUser` ABI, no Xbox Live identity is involved, and the guest
//! concept is informed only by the public signed-in-guest vocabulary.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{
    LocalUserFixture, MAX_GAMERTAG_COMPONENT_BYTES, ProfileError, Result, valid_component,
    valid_fixture_key,
};

/// Maximum number of settings in one guest profile.
pub const MAX_PROFILE_KEYS: usize = 256;
/// Maximum bytes of one string or byte-array setting value.
pub const MAX_PROFILE_VALUE_BYTES: usize = 64 * 1024;
/// Maximum serialized size of one guest profile file.
pub const MAX_PROFILE_FILE_BYTES: usize = 1024 * 1024;
/// Default display name of a fresh guest profile.
pub const DEFAULT_GUEST_DISPLAY_NAME: &str = "Guest";

const PROFILE_MAGIC: &[u8; 8] = b"XNPROF01";
const PROFILE_VERSION: u32 = 1;
const PROFILE_FILE: &str = "guest-profile.xnpr";
const DEFAULT_FIXTURE_KEY: &str = "local-fixture-user";
const LOCALE_SETTING: &str = "locale";
const REGION_SETTING: &str = "region";
const TEMPORARY_PREFIX: &str = ".guest-profile-";
const TEMPORARY_SUFFIX: &str = ".tmp";

/// One typed setting or preference value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileValue {
    /// Boolean preference.
    Bool(bool),
    /// 32-bit unsigned setting.
    U32(u32),
    /// 64-bit unsigned setting.
    U64(u64),
    /// 64-bit signed setting.
    I64(i64),
    /// UTF-8 text preference.
    Utf8(String),
    /// Opaque byte-array setting.
    Bytes(Vec<u8>),
}

impl ProfileValue {
    fn tag(&self) -> u8 {
        match self {
            Self::Bool(_) => 1,
            Self::U32(_) => 2,
            Self::U64(_) => 3,
            Self::I64(_) => 4,
            Self::Utf8(_) => 5,
            Self::Bytes(_) => 6,
        }
    }
}

fn io_error(error: io::Error) -> ProfileError {
    ProfileError::Io(error.kind())
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    const fn table() -> [u32; 256] {
        let mut table = [0u32; 256];
        let mut index = 0;
        while index < 256 {
            let mut value = index as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 != 0 {
                    (value >> 1) ^ 0xedb8_8320
                } else {
                    value >> 1
                };
                bit += 1;
            }
            table[index] = value;
            index += 1;
        }
        table
    }
    const TABLE: [u32; 256] = table();
    for &byte in bytes {
        crc = TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

#[derive(Clone, Debug, Default)]
struct ProfileState {
    display_name: String,
    settings: BTreeMap<String, ProfileValue>,
}

impl ProfileState {
    fn validate_display_name(name: &str) -> Result<()> {
        if valid_component(name) && name.len() <= MAX_GAMERTAG_COMPONENT_BYTES {
            Ok(())
        } else {
            Err(ProfileError::InvalidStore(
                "display name must be non-empty bounded UTF-8 without control characters",
            ))
        }
    }

    fn local_user_fixture(&self, key: &str) -> Result<LocalUserFixture> {
        fn locale_or_region(state: &ProfileState, key: &str, fallback: String) -> Result<String> {
            match state.settings.get(key) {
                Some(ProfileValue::Utf8(value)) => Ok(value.clone()),
                None => Ok(fallback),
                _ => Err(ProfileError::InvalidStore(
                    "profile locale and region settings must be UTF-8 text",
                )),
            }
        }

        let mut fixture = LocalUserFixture::default_fixture();
        fixture.fixture_key = key.to_owned();
        fixture.classic_gamertag = self.display_name.clone();
        fixture.modern_gamertag = self.display_name.clone();
        fixture.locale = locale_or_region(self, LOCALE_SETTING, fixture.locale)?;
        fixture.region = locale_or_region(self, REGION_SETTING, fixture.region)?;
        fixture.validate()?;
        Ok(fixture)
    }
}

fn serialize_profile(state: &ProfileState) -> Result<Vec<u8>> {
    if state.settings.len() > MAX_PROFILE_KEYS {
        return Err(ProfileError::InvalidStore("too many settings"));
    }
    let mut body = Vec::new();
    body.extend_from_slice(&(state.display_name.len() as u16).to_le_bytes());
    body.extend_from_slice(state.display_name.as_bytes());
    body.extend_from_slice(&(state.settings.len() as u32).to_le_bytes());
    for (key, value) in &state.settings {
        body.extend_from_slice(&(key.len() as u16).to_le_bytes());
        body.extend_from_slice(key.as_bytes());
        body.push(value.tag());
        match value {
            ProfileValue::Bool(flag) => body.push(u8::from(*flag)),
            ProfileValue::U32(number) => body.extend_from_slice(&number.to_le_bytes()),
            ProfileValue::U64(number) => body.extend_from_slice(&number.to_le_bytes()),
            ProfileValue::I64(number) => body.extend_from_slice(&number.to_le_bytes()),
            ProfileValue::Utf8(text) => {
                body.extend_from_slice(&(text.len() as u32).to_le_bytes());
                body.extend_from_slice(text.as_bytes());
            }
            ProfileValue::Bytes(bytes) => {
                body.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                body.extend_from_slice(bytes);
            }
        }
    }
    let total = 16 + body.len();
    if total > MAX_PROFILE_FILE_BYTES {
        return Err(ProfileError::InvalidStore("profile exceeds its bound"));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(PROFILE_MAGIC);
    out.extend_from_slice(&PROFILE_VERSION.to_le_bytes());
    let checksum = !crc32_update(crc32_update(!0, &PROFILE_VERSION.to_le_bytes()), &body);
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Option<&'a [u8]> {
    if bytes.len() < count {
        return None;
    }
    let (head, tail) = bytes.split_at(count);
    *bytes = tail;
    Some(head)
}

fn parse_profile(bytes: &[u8]) -> Result<ProfileState> {
    let invalid = || ProfileError::InvalidStore("guest profile data is corrupt");
    if bytes.len() < 16 || bytes.len() > MAX_PROFILE_FILE_BYTES {
        return Err(invalid());
    }
    if bytes[..8] != PROFILE_MAGIC[..]
        || u32::from_le_bytes(bytes[8..12].try_into().unwrap()) != PROFILE_VERSION
    {
        return Err(invalid());
    }
    let expected = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let checksum = !crc32_update(crc32_update(!0, &bytes[8..12]), &bytes[16..]);
    if checksum != expected {
        return Err(invalid());
    }
    let mut body = &bytes[16..];
    let name_len = take(&mut body, 2)
        .map(|x| u16::from_le_bytes(x.try_into().unwrap()) as usize)
        .ok_or_else(invalid)?;
    let name_bytes = take(&mut body, name_len).ok_or_else(invalid)?;
    let display_name = std::str::from_utf8(name_bytes)
        .map_err(|_| invalid())?
        .to_owned();
    ProfileState::validate_display_name(&display_name)?;
    let count = take(&mut body, 4)
        .map(|x| u32::from_le_bytes(x.try_into().unwrap()) as usize)
        .ok_or_else(invalid)?;
    if count > MAX_PROFILE_KEYS {
        return Err(invalid());
    }
    let mut settings = BTreeMap::new();
    for _ in 0..count {
        let key_len = take(&mut body, 2)
            .map(|x| u16::from_le_bytes(x.try_into().unwrap()) as usize)
            .ok_or_else(invalid)?;
        let key_bytes = take(&mut body, key_len).ok_or_else(invalid)?;
        let key = std::str::from_utf8(key_bytes)
            .map_err(|_| invalid())?
            .to_owned();
        if !valid_fixture_key(&key) {
            return Err(invalid());
        }
        let tag = *take(&mut body, 1)
            .and_then(|x| x.first())
            .ok_or_else(invalid)?;
        let value = match tag {
            1 => ProfileValue::Bool(
                take(&mut body, 1)
                    .and_then(|x| x.first().copied())
                    .ok_or_else(invalid)?
                    != 0,
            ),
            2 => ProfileValue::U32(
                take(&mut body, 4)
                    .map(|x| u32::from_le_bytes(x.try_into().unwrap()))
                    .ok_or_else(invalid)?,
            ),
            3 => ProfileValue::U64(
                take(&mut body, 8)
                    .map(|x| u64::from_le_bytes(x.try_into().unwrap()))
                    .ok_or_else(invalid)?,
            ),
            4 => ProfileValue::I64(
                take(&mut body, 8)
                    .map(|x| i64::from_le_bytes(x.try_into().unwrap()))
                    .ok_or_else(invalid)?,
            ),
            5 | 6 => {
                let len = take(&mut body, 4)
                    .map(|x| u32::from_le_bytes(x.try_into().unwrap()) as usize)
                    .ok_or_else(invalid)?;
                let data = take(&mut body, len).ok_or_else(invalid)?;
                if len > MAX_PROFILE_VALUE_BYTES {
                    return Err(invalid());
                }
                if tag == 5 {
                    ProfileValue::Utf8(std::str::from_utf8(data).map_err(|_| invalid())?.to_owned())
                } else {
                    ProfileValue::Bytes(data.to_vec())
                }
            }
            _ => return Err(invalid()),
        };
        if settings.insert(key, value).is_some() {
            return Err(invalid());
        }
    }
    if !body.is_empty() {
        return Err(invalid());
    }
    Ok(ProfileState {
        display_name,
        settings,
    })
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(ProfileError::InvalidStore("symlinked profile storage"))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn reject_symlink_tree(root: &Path) -> Result<()> {
    reject_symlink(root)?;
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(error)),
    };
    for entry in entries {
        reject_symlink(&entry.map_err(io_error)?.path())?;
    }
    Ok(())
}

fn read_profile(root: &Path) -> Result<Option<ProfileState>> {
    let path = root.join(PROFILE_FILE);
    let invalid = || ProfileError::InvalidStore("stored profile is not a bounded regular file");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    if !metadata.is_file() || metadata.len() > MAX_PROFILE_FILE_BYTES as u64 {
        return Err(invalid());
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let mut file = options.open(&path).map_err(io_error)?;
    let opened = file.metadata().map_err(io_error)?;
    if !opened.is_file() || opened.len() > MAX_PROFILE_FILE_BYTES as u64 {
        return Err(invalid());
    }

    let length = opened.len() as usize;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| ProfileError::Io(io::ErrorKind::OutOfMemory))?;
    bytes.resize(length, 0);
    file.read_exact(&mut bytes).map_err(io_error)?;
    if file.read(&mut [0]).map_err(io_error)? != 0 {
        return Err(invalid());
    }
    parse_profile(&bytes).map(Some)
}

fn valid_local_key(key: &str) -> bool {
    valid_fixture_key(key)
        && key != DEFAULT_FIXTURE_KEY
        && key.bytes().all(|byte| !byte.is_ascii_uppercase())
}

fn validate_local_key(key: &str) -> Result<()> {
    if !valid_local_key(key) {
        return Err(ProfileError::InvalidStore(
            "profile key must be 1..=64 lowercase ASCII letters, digits, `_` or `-`, and not reserved",
        ));
    }
    Ok(())
}

fn local_root_path(root: &Path) -> Result<PathBuf> {
    if !root.is_absolute() {
        return Err(ProfileError::InvalidStore("profile root must be absolute"));
    }
    // A trailing slash or dot must not hide a symlink at the root itself.
    let root: PathBuf = root.components().collect();
    reject_symlink(&root)?;
    Ok(root)
}

fn require_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path).map_err(io_error)?;
    if !metadata.is_dir() {
        return Err(ProfileError::InvalidStore(
            "profile path is not a regular directory",
        ));
    }
    Ok(())
}

fn private_directory(path: &Path, recursive: bool) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).map_err(io_error)
}

struct StoreInner {
    root: PathBuf,
    named_key: Option<String>,
    active: AtomicBool,
    state: Mutex<ProfileState>,
    temporary_sequence: AtomicU64,
}

impl StoreInner {
    fn active(&self) -> Result<()> {
        if self.active.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(ProfileError::HandleExpired)
        }
    }
}

/// A persistent local guest profile in one dedicated host directory.
///
/// Changes accumulate in memory and are published by [`GuestProfileStore::save`],
/// which replaces the stored profile atomically. External concurrent
/// modification of the directory is outside the supported model.
pub struct GuestProfileStore {
    inner: Arc<StoreInner>,
}

impl GuestProfileStore {
    /// Opens the guest profile below a dedicated host directory, creating the
    /// directory and a default profile when absent. Symlinks anywhere in the
    /// stored profile are refused, and corrupt profile data fails closed.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let requested = root.as_ref();
        reject_symlink(requested)?;
        fs::create_dir_all(requested).map_err(io_error)?;
        let root = requested.canonicalize().map_err(io_error)?;
        if !root.is_dir() {
            return Err(ProfileError::InvalidStore(
                "profile root is not a directory",
            ));
        }
        reject_symlink(&root)?;
        reject_symlink_tree(&root)?;
        let state = read_profile(&root)?.unwrap_or_else(|| ProfileState {
            display_name: DEFAULT_GUEST_DISPLAY_NAME.to_owned(),
            settings: BTreeMap::new(),
        });
        remove_stale_temporary_files(&root)?;
        Ok(Self::from_state(root, None, state))
    }

    /// Create a new named local profile beneath an absolute host root.
    ///
    /// The key must use lowercase ASCII letters, digits, underscores or
    /// hyphens, and cannot be the built-in fixture key. An existing name is
    /// refused. The supplied locale and region are persisted as UTF-8 settings.
    pub fn create_local(
        root: impl AsRef<Path>,
        key: &str,
        display_name: &str,
        locale: Option<&str>,
        region: Option<&str>,
    ) -> Result<Self> {
        validate_local_key(key)?;
        let state = ProfileState {
            display_name: display_name.to_owned(),
            settings: [(LOCALE_SETTING, locale), (REGION_SETTING, region)]
                .into_iter()
                .filter_map(|(key, value)| {
                    value.map(|value| (key.to_owned(), ProfileValue::Utf8(value.to_owned())))
                })
                .collect(),
        };
        state.local_user_fixture(key)?;
        let root = local_root_path(root.as_ref())?;
        private_directory(&root, true)?;
        require_directory(&root)?;
        let directory = root.canonicalize().map_err(io_error)?.join(key);
        private_directory(&directory, false)?;
        let store = Self::from_state(directory.clone(), Some(key.to_owned()), state);
        if let Err(error) = store.publish(true) {
            // The child was created by this call. Remove it only if empty.
            let _ = fs::remove_dir(&directory);
            return Err(error);
        }
        Ok(store)
    }

    /// Read one existing named local profile without changing its directory.
    pub fn open_local(root: impl AsRef<Path>, key: &str) -> Result<Self> {
        validate_local_key(key)?;
        let root = local_root_path(root.as_ref())?;
        require_directory(&root)?;
        Self::open_named(root.canonicalize().map_err(io_error)?.join(key), key)
    }

    /// List provisioned named profiles in key order without changing storage.
    ///
    /// A missing root is empty. Entries outside the local-key grammar are
    /// ignored. A matching entry that cannot open as a profile is an error.
    pub fn list_local_profiles(root: impl AsRef<Path>) -> Result<Vec<String>> {
        let root = local_root_path(root.as_ref())?;
        match require_directory(&root) {
            Ok(()) => {}
            Err(ProfileError::Io(io::ErrorKind::NotFound)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
        let root = root.canonicalize().map_err(io_error)?;
        let mut keys = Vec::new();
        for entry in fs::read_dir(&root).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            if let Some(key) = name.to_str().filter(|key| valid_local_key(key)) {
                Self::open_named(entry.path(), key)?;
                keys.push(key.to_owned());
            }
        }
        keys.sort();
        Ok(keys)
    }

    /// Convert this profile snapshot to a validated synthetic local user.
    ///
    /// Both gamertags use the profile display name. Missing locale and region
    /// settings retain the built-in fixture defaults. The key stays separate
    /// from the display name and is suitable for local save ownership.
    pub fn local_user_fixture(&self, key: &str) -> Result<LocalUserFixture> {
        validate_local_key(key)?;
        if self
            .inner
            .named_key
            .as_deref()
            .is_some_and(|bound| bound != key)
        {
            return Err(ProfileError::InvalidStore(
                "requested key differs from the opened profile key",
            ));
        }
        self.state(|state| state.local_user_fixture(key))
    }

    fn open_named(directory: PathBuf, key: &str) -> Result<Self> {
        require_directory(&directory)?;
        let state = read_profile(&directory)?.ok_or(ProfileError::Io(io::ErrorKind::NotFound))?;
        state.local_user_fixture(key)?;
        Ok(Self::from_state(directory, Some(key.to_owned()), state))
    }

    fn from_state(root: PathBuf, named_key: Option<String>, state: ProfileState) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                root,
                named_key,
                active: AtomicBool::new(true),
                state: Mutex::new(state),
                temporary_sequence: AtomicU64::new(0),
            }),
        }
    }

    /// Closes the store. Unsaved changes are lost.
    pub fn close(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
    }

    fn state<R>(&self, action: impl FnOnce(&mut ProfileState) -> Result<R>) -> Result<R> {
        self.inner.active()?;
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ProfileError::InvalidStore("profile lock is poisoned"))?;
        action(&mut state)
    }

    /// The persisted display name. A fresh profile reports `Guest`.
    pub fn display_name(&self) -> Result<String> {
        self.state(|state| Ok(state.display_name.clone()))
    }

    /// Sets the bounded UTF-8 display name. It becomes persistent with the
    /// next [`GuestProfileStore::save`].
    pub fn set_display_name(&self, name: &str) -> Result<()> {
        self.state(|state| {
            ProfileState::validate_display_name(name)?;
            state.display_name = name.to_owned();
            Ok(())
        })
    }

    /// Lists every stored setting key in deterministic order.
    pub fn setting_keys(&self) -> Result<Vec<String>> {
        self.state(|state| Ok(state.settings.keys().cloned().collect()))
    }

    /// Returns one stored setting, or `None` when the key is absent.
    pub fn setting(&self, key: &str) -> Result<Option<ProfileValue>> {
        self.state(|state| Ok(state.settings.get(key).cloned()))
    }

    /// Sets one typed setting, replacing any earlier value for the key. The
    /// value becomes persistent with the next [`GuestProfileStore::save`].
    pub fn set_setting(&self, key: &str, value: ProfileValue) -> Result<()> {
        self.state(|state| {
            if !valid_fixture_key(key) {
                return Err(ProfileError::InvalidStore(
                    "setting key must be 1..=64 bytes of ASCII letters, digits, `_` or `-`",
                ));
            }
            match &value {
                ProfileValue::Utf8(text) if text.len() > MAX_PROFILE_VALUE_BYTES => {
                    return Err(ProfileError::InvalidStore(
                        "setting value exceeds the 64 KiB bound",
                    ));
                }
                ProfileValue::Bytes(bytes) if bytes.len() > MAX_PROFILE_VALUE_BYTES => {
                    return Err(ProfileError::InvalidStore(
                        "setting value exceeds the 64 KiB bound",
                    ));
                }
                _ => {}
            }
            if !state.settings.contains_key(key) && state.settings.len() >= MAX_PROFILE_KEYS {
                return Err(ProfileError::InvalidStore("too many settings"));
            }
            state.settings.insert(key.to_owned(), value);
            Ok(())
        })
    }

    /// Deletes one stored setting. Deleting an absent key succeeds.
    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.state(|state| {
            state.settings.remove(key);
            Ok(())
        })
    }

    /// Publishes the current display name and settings atomically. A failed
    /// save leaves the previously stored profile intact. Named stores also
    /// validate the local user fixture before publishing.
    pub fn save(&self) -> Result<()> {
        self.publish(false)
    }

    fn publish(&self, create_only: bool) -> Result<()> {
        self.inner.active()?;
        let bytes = self.state(|state| {
            if let Some(key) = &self.inner.named_key {
                state.local_user_fixture(key)?;
            }
            serialize_profile(state)
        })?;
        let sequence = self.inner.temporary_sequence.fetch_add(1, Ordering::SeqCst);
        let temporary = self.inner.root.join(format!(
            "{TEMPORARY_PREFIX}{}-{sequence}.{TEMPORARY_SUFFIX}",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).map_err(io_error)?;
        let outcome = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        let destination = self.inner.root.join(PROFILE_FILE);
        let outcome = outcome.and_then(|()| {
            if create_only {
                fs::hard_link(&temporary, destination)
            } else {
                fs::rename(&temporary, destination)
            }
        });
        if create_only || outcome.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        outcome.map_err(io_error)
    }
}

fn remove_stale_temporary_files(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(error)),
    };
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        if entry.file_type().map_err(io_error)?.is_file()
            && entry.file_name().to_str().is_some_and(|name| {
                name.starts_with(TEMPORARY_PREFIX) && name.ends_with(TEMPORARY_SUFFIX)
            })
        {
            fs::remove_file(entry.path()).map_err(io_error)?;
        }
    }
    Ok(())
}
