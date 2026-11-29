// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read};
use std::path::Path;

use super::wire::{MAX_FRAMES, Request};

const MAX_INPUT_LINE: u64 = 12;
const MAX_REPLAY_BYTES: u64 = MAX_FRAMES as u64 * MAX_INPUT_LINE;

pub(super) fn read_request(reader: &mut impl BufRead) -> io::Result<Request> {
    let mut line = Vec::new();
    reader
        .take(MAX_INPUT_LINE + 1)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(Request::Stop);
    }
    let value = line
        .strip_suffix(b"\n")
        .and_then(|line| {
            let digits = line.strip_suffix(b"\r").unwrap_or(line);
            if !(1..=10).contains(&digits.len()) || !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(digits).ok()?.parse().ok()
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected one unsigned 32-bit decimal value followed by a newline",
            )
        })?;
    Ok(Request::Input(value))
}

pub(super) fn read_replay(path: &Path) -> Result<Vec<u32>, String> {
    let prefix = || format!("replay file {}", path.display());
    let bytes = replay_bytes(path).map_err(|error| format!("{}: {error}", prefix()))?;
    let mut reader = bytes.as_slice();
    let mut inputs = Vec::new();
    loop {
        let line = inputs.len() + 1;
        let request = read_request(&mut reader)
            .map_err(|error| format!("{}: line {line}: {error}", prefix()))?;
        match request {
            Request::Stop => return Ok(inputs),
            Request::Input(_) if inputs.len() == MAX_FRAMES => {
                return Err(format!(
                    "{}: line {line}: at most {MAX_FRAMES} inputs",
                    prefix()
                ));
            }
            Request::Input(value) => inputs.push(value),
        }
    }
}

fn replay_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let not_regular = || io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file");
    let oversized = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("exceeds {MAX_REPLAY_BYTES} bytes"),
        )
    };

    // Follow symlinks to regular files while rejecting special files.
    if !fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;

        // Darwin sys/fcntl.h. The path could have become a FIFO since stat.
        const O_NONBLOCK: i32 = 0x00000004;
        options.custom_flags(O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    if metadata.len() > MAX_REPLAY_BYTES {
        return Err(oversized());
    }
    let mut bytes = Vec::new();
    file.take(MAX_REPLAY_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_REPLAY_BYTES {
        return Err(oversized());
    }
    Ok(bytes)
}
