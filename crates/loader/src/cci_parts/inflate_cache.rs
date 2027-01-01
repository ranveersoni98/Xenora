// SPDX-License-Identifier: GPL-3.0-or-later

//! Optional persistent cache shared by XBCH census, extraction and fetch parsing.
//! Only exact, checksum-verified inflations are signed. All FSSM parsing and
//! aggregate limits still apply. Bump the domain if inflation semantics change.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const DOMAIN: &[u8] = b"xenora/xbch3/exact-zlib/v1";
const MAX_ENTRY: usize = 512 * 1024;
static CACHE: OnceLock<Cache> = OnceLock::new();

/// Configure the optional cache from private host files. Never pass key bytes
/// through the guest environment or command line.
pub fn enable_from_key_file(directory: &Path, key: &Path) -> io::Result<()> {
    if !key.is_absolute() || key.canonicalize()?.starts_with(directory.canonicalize()?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute key path outside the cache",
        ));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(key)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.len() != 32 || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a private 32-byte key file",
        ));
    }
    let mut secret = [0; 32];
    file.read_exact(&mut secret)?;
    enable(directory, secret)
}

struct Cache {
    directory: PathBuf,
    secret: [u8; 32],
}

/// Enable once per process. Supply an existing, dedicated private directory
/// under trusted parents and a random, persistent host-only key kept outside
/// the cache and guest environment. Contents include plaintext shader bytes.
/// The 256 direct-mapped slots hold at most 128 MiB plus authentication tags.
pub fn enable(directory: &Path, secret: [u8; 32]) -> io::Result<()> {
    let meta = directory.symlink_metadata()?;
    if !directory.is_absolute() || !meta.is_dir() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute private shader cache directory",
        ));
    }
    CACHE
        .set(Cache {
            directory: directory.to_owned(),
            secret,
        })
        .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))
}

pub(super) fn unpack(input: &[u8], size: usize) -> Result<Vec<u8>, &'static str> {
    unpack_with(CACHE.get(), input, size)
}

fn unpack_with(cache: Option<&Cache>, input: &[u8], size: usize) -> Result<Vec<u8>, &'static str> {
    let inflate = || {
        crate::zlib::decompress_zlib_exact(input, size, super::V2_NATIVE_MAX)
            .map_err(|_| "XBCH inflate failed")
    };
    let Some(cache) = cache.filter(|_| (16384..=MAX_ENTRY).contains(&size)) else {
        return inflate();
    };
    let digest = Sha256::digest(input);
    let path = cache.directory.join(format!("xbch-{:02x}", digest[0]));
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&cache.secret) else {
        return inflate();
    };
    mac.update(DOMAIN);
    mac.update(&digest);
    mac.update(&(size as u64).to_le_bytes());
    if let Some(bytes) = load(&path, size, mac.clone()) {
        return Ok(bytes);
    }
    let bytes = inflate()?;
    mac.update(&bytes);
    // Cache I/O is optional. Concurrent readers reject incomplete records;
    // create_new prevents following links or overwriting an existing inode.
    let _ = fs::remove_file(&path);
    if let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        let _ = file
            .write_all(&mac.finalize().into_bytes())
            .and_then(|()| file.write_all(&bytes));
    }
    Ok(bytes)
}

fn load(path: &Path, size: usize, mut mac: Hmac<Sha256>) -> Option<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() != size as u64 + 32 {
        return None;
    }
    let mut tag = [0; 32];
    file.read_exact(&mut tag).ok()?;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes).ok()?;
    mac.update(&bytes);
    mac.verify_slice(&tag).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopened_cache_authenticates_input_and_output() {
        let directory = std::env::temp_dir().join(format!("xbch-test-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let reopen = || Cache {
            directory: directory.clone(),
            secret: [17; 32],
        };
        let raw = vec![3; 16384];
        let packed = crate::zlib::compress_zlib_stored(&raw);
        let run = |input: &[u8]| unpack_with(Some(&reopen()), input, raw.len());
        assert_eq!(run(&packed).unwrap(), raw);
        let path = directory.join(format!("xbch-{:02x}", Sha256::digest(&packed)[0]));
        let original = fs::read(&path).unwrap();
        let witness = directory.join("witness");
        fs::hard_link(&path, &witness).unwrap();
        assert_eq!(run(&packed).unwrap(), raw);
        assert_eq!(fs::metadata(&witness).unwrap().nlink(), 2);
        fs::remove_file(witness).unwrap();
        let mut damaged = original.clone();
        damaged[32] ^= 1;
        fs::write(&path, damaged).unwrap();
        assert_eq!(run(&packed).unwrap(), raw);
        assert_eq!(fs::read(&path).unwrap(), original);
        let mut invalid = packed.clone();
        invalid.push(0);
        let other = directory.join(format!("xbch-{:02x}", Sha256::digest(&invalid)[0]));
        fs::write(other, original).unwrap();
        assert_eq!(run(&invalid), Err("XBCH inflate failed"));
        fs::remove_dir_all(directory).unwrap();
    }
}
