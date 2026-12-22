// SPDX-License-Identifier: GPL-3.0-or-later

//! Paths, environment overrides and private file creation.
//!
//! Every file is opened with `O_NOFOLLOW` and every directory is created with
//! mode 0700, files with 0600. Paths are assembled from validated components,
//! never by joining an unchecked guest string.

use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// Relocates the whole `~/Documents/Xenora` tree.
pub const USERDATA_ROOT_ENV: &str = "XENORA_USERDATA_ROOT";
/// Overrides the resolved per-game directory.
pub const GAME_DIR_ENV: &str = "XENORA_GAME_DIR";
/// Overrides the per-game `config.json`.
pub const GAME_CONFIG_ENV: &str = "XENORA_GAME_CONFIG";
/// Overrides the global `config.json`.
pub const GLOBAL_CONFIG_ENV: &str = "XENORA_GLOBAL_CONFIG";
/// Disables configuration files (environment and CLI still work).
pub const NO_CONFIG_ENV: &str = "XENORA_NO_CONFIG";
/// Disables achievement recording and notifications.
pub const NO_ACHIEVEMENTS_ENV: &str = "XENORA_NO_ACHIEVEMENTS";

pub const USERDATA_DIRECTORY: &str = "Xenora";
pub const GLOBAL_CONFIG_DIRECTORY: &str = "Xenora";

#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;
#[cfg(target_os = "linux")]
pub(crate) const O_NOFOLLOW: i32 = 0o400000;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;

/// Why a user-data path could not be derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    /// `HOME` is unset, empty or relative.
    HomeUnavailable,
    /// An override or component is not an absolute path, or contains `..`.
    NotAbsolute(&'static str),
    /// A game directory component is empty, `..`, `.` or contains a separator.
    InvalidComponent,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HomeUnavailable => {
                f.write_str("HOME is not an absolute path; user-data persistence is disabled")
            }
            Self::NotAbsolute(name) => write!(f, "{name} must be an absolute path without '..'"),
            Self::InvalidComponent => f.write_str("invalid game directory component"),
        }
    }
}

impl std::error::Error for PathError {}

/// The user-data and global-config locations for this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserDataPaths {
    root: PathBuf,
    global_config: PathBuf,
}

impl UserDataPaths {
    /// Resolve from `HOME` and the documented environment overrides.
    pub fn from_env() -> Result<Self, PathError> {
        let home = absolute_home()?;
        let root = override_path(USERDATA_ROOT_ENV)?
            .unwrap_or_else(|| home.join("Documents").join(USERDATA_DIRECTORY));
        let global_config = override_path(GLOBAL_CONFIG_ENV)?.unwrap_or_else(|| {
            home.join("Library")
                .join("Application Support")
                .join(GLOBAL_CONFIG_DIRECTORY)
                .join("config.json")
        });
        Ok(Self {
            root,
            global_config,
        })
    }

    /// Explicit locations, used by tests and by callers that resolved paths
    /// elsewhere.
    pub fn with_root(root: PathBuf, global_config: PathBuf) -> Self {
        Self {
            root,
            global_config,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn global_config(&self) -> &Path {
        &self.global_config
    }

    pub fn game_dir(&self, directory: &str) -> Result<PathBuf, PathError> {
        validate_component(directory)?;
        Ok(self.root.join(directory))
    }

    pub fn game_config(&self, directory: &str) -> Result<PathBuf, PathError> {
        Ok(self.game_dir(directory)?.join("config.json"))
    }

    pub fn achievements_file(&self, directory: &str) -> Result<PathBuf, PathError> {
        Ok(self.game_dir(directory)?.join("achievements.json"))
    }

    pub fn state_file(&self, directory: &str) -> Result<PathBuf, PathError> {
        Ok(self.game_dir(directory)?.join(crate::state::STATE_FILE))
    }

    pub fn state_lock(&self, directory: &str) -> Result<PathBuf, PathError> {
        Ok(self.locks_dir(directory)?.join("state.lock"))
    }

    pub fn game_record(&self, directory: &str) -> Result<PathBuf, PathError> {
        Ok(self.game_dir(directory)?.join("game.json"))
    }

    pub fn locks_dir(&self, directory: &str) -> Result<PathBuf, PathError> {
        Ok(self.game_dir(directory)?.join(".locks"))
    }

    pub fn game_directories_lock(&self) -> PathBuf {
        self.root.join(".game-directories.lock")
    }
}

/// One directory component: non-empty, not `.`/`..`, no separators or NUL.
pub fn validate_component(component: &str) -> Result<(), PathError> {
    if component.is_empty()
        || component == "."
        || component == ".."
        || component.contains(['/', '\\', '\0'])
    {
        return Err(PathError::InvalidComponent);
    }
    Ok(())
}

/// `HOME`, required to be absolute and free of `..`.
pub fn absolute_home() -> Result<PathBuf, PathError> {
    let home = env::var_os("HOME").ok_or(PathError::HomeUnavailable)?;
    let path = PathBuf::from(home);
    if path.as_os_str().is_empty() || !is_clean_absolute(&path) {
        return Err(PathError::HomeUnavailable);
    }
    Ok(path)
}

fn override_path(variable: &'static str) -> Result<Option<PathBuf>, PathError> {
    let Some(value) = env::var_os(variable) else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(value);
    if !is_clean_absolute(&path) {
        return Err(PathError::NotAbsolute(variable));
    }
    Ok(Some(path))
}

fn is_clean_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// Create `path` and every missing parent with mode 0700.
///
/// Existing directories are left exactly as they are: this function never
/// changes the mode of a directory it did not create.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Refuse a path whose final component or any existing ancestor is a symlink.
///
/// The open itself also uses `O_NOFOLLOW`; this walk catches symlinked parent
/// components, which `O_NOFOLLOW` alone does not.
pub fn ensure_no_symlink_components(path: &Path) -> io::Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("refusing symlinked user-data path {}", current.display()),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Open an existing file for reading without following a final symlink.
pub fn open_private_read(path: &Path) -> io::Result<File> {
    ensure_no_symlink_components(path)?;
    OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

/// Open or create a file for reading and writing with mode 0600.
pub fn open_private_rw(path: &Path) -> io::Result<File> {
    ensure_no_symlink_components(path)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

/// Read at most `max` bytes from `path`.
///
/// A file that is longer than `max` is refused instead of truncated, so a
/// caller never validates half a document.
pub fn read_bounded(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let mut file = open_private_read(path)?;
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    file.by_ref().take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds the {max}-byte limit", path.display()),
        ));
    }
    Ok(bytes)
}

/// Read a bounded UTF-8 document.
pub fn read_bounded_string(path: &Path, max: usize) -> io::Result<String> {
    let bytes = read_bounded(path, max)?;
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "user-data file is not UTF-8"))
}

/// The first environment variable in `names` that is set and non-empty.
pub fn first_env(names: &[&str]) -> Option<(String, String)> {
    for name in names {
        if let Some(value) = env::var_os(name)
            && !value.is_empty()
        {
            return Some(((*name).to_owned(), value.to_string_lossy().into_owned()));
        }
    }
    None
}

/// `true` when a variable is set to a non-empty value other than `0`/`false`.
pub fn env_flag(name: &str) -> bool {
    env::var_os(name)
        .map(|value| !value.is_empty() && value != OsStr::new("0") && value != OsStr::new("false"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().canonicalize().unwrap().join(format!(
                "xenora-userdata-paths-{tag}-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn explicit_paths_build_only_validated_components() {
        let paths = UserDataPaths::with_root(
            PathBuf::from("/tmp/xenora-root"),
            PathBuf::from("/tmp/xenora-global/config.json"),
        );
        assert_eq!(
            paths.game_config("Grand-Theft-Auto-VI").unwrap(),
            PathBuf::from("/tmp/xenora-root/Grand-Theft-Auto-VI/config.json")
        );
        assert_eq!(
            paths.achievements_file("Unknown Game").unwrap(),
            PathBuf::from("/tmp/xenora-root/Unknown Game/achievements.json")
        );
        for bad in ["", ".", "..", "a/b", "a\\b", "nul\0"] {
            assert_eq!(
                paths.game_dir(bad).unwrap_err(),
                PathError::InvalidComponent,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn private_directory_and_file_modes() {
        let temp = TempDir::new("modes");
        let directory = temp.0.join("nested").join("game");
        create_private_dir(&directory).unwrap();
        for path in [&temp.0.join("nested"), &directory] {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", path.display());
        }
        let file = directory.join("config.json");
        {
            let mut handle = open_private_rw(&file).unwrap();
            use std::io::Write;
            handle.write_all(b"{}").unwrap();
        }
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(read_bounded(&file, 16).unwrap(), b"{}");
        assert!(read_bounded(&file, 1).is_err());
    }

    #[test]
    fn symlinked_components_are_refused() {
        let temp = TempDir::new("symlink");
        let real = temp.0.join("real");
        create_private_dir(&real).unwrap();
        let target = real.join("config.json");
        fs::write(&target, b"{}").unwrap();
        let link = temp.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let through_parent = link.join("config.json");
        assert_eq!(
            open_private_read(&through_parent).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let final_link = temp.0.join("final.json");
        std::os::unix::fs::symlink(&target, &final_link).unwrap();
        assert!(open_private_read(&final_link).is_err());
    }
}
